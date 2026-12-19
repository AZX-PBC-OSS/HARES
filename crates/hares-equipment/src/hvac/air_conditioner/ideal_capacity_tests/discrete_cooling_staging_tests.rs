//! Behavioral coverage of discrete multi-stage DX cooling on the ideal-mode
//! path: curve-corrected bracket selection, extensive stage blending, the
//! duration independence of the solve, preview/commit/refresh agreement, and
//! the off-path speed-fraction reset.

use std::time::Duration;

use hares_types::{
    ControlSignal, DRLevel, EnvironmentState, OperatingMode, PortSlots, telemetry_keys as tk,
};

use super::super::{AirConditioner, CoolingCore, PerformanceResult, SpeedControlMode};
use super::{ac_config, make_env, make_ports};
use crate::{CentralAirConditionerConfig, DuctConfig, Equipment, EquipmentConfig};

const TOP_FAN_POWER_W: f64 = 150.0;

/// The custom PLF curve: 0.9 at PLR 1.0 (away from unity) and 0.75 at
/// PLR 0.5, so a full-on discrete bracket that wrongly evaluated the curve
/// would show both a non-unity PLF and a skewed compressor draw.
const NON_UNITY_PLF_CURVE: [f64; 3] = [0.6, 0.3, 0.0];

/// A standard normalized PLF curve (`PLF(1.0) = 1.0`, `PLF(0.5) = 0.875`)
/// representing `1 - 0.25 * (1 - PLR)`.
const NORMALIZED_PLF_CURVE: [f64; 3] = [0.75, 0.25, 0.0];

const DISCRETE_MODES: [SpeedControlMode; 4] = [
    SpeedControlMode::TwoSpeedSetpoint,
    SpeedControlMode::TwoSpeedTime,
    SpeedControlMode::TwoSpeedAlternating,
    SpeedControlMode::MultiSpeedInterpolated,
];

fn central_ac_config(mutator: impl FnOnce(&mut CentralAirConditionerConfig)) -> EquipmentConfig {
    let mut typed = ac_config().typed::<CentralAirConditionerConfig>().unwrap();
    mutator(&mut typed);
    EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), typed).unwrap()
}

fn configure_stage_table(
    typed: &mut CentralAirConditionerConfig,
    mode: SpeedControlMode,
    capacities_w: &[f64],
    eirs: &[f64],
    shrs: &[f64],
    plf_curve: Option<[f64; 3]>,
    curve_ratios: &[(f64, f64)],
) {
    typed.speed_control_mode = Some(mode);
    typed.number_of_speeds = capacities_w.len() as u8;
    typed.capacity_w = *capacities_w.last().expect("the ladder is non-empty");
    typed.eir = *eirs.last().expect("the EIR ladder is non-empty");
    typed.stage_capacities_w = Some(capacities_w.to_vec());
    typed.stage_eirs = Some(eirs.to_vec());
    typed.stage_shrs = Some(shrs.to_vec());
    typed.fan_power_w = Some(TOP_FAN_POWER_W);
    typed.startup_cd = Some(0.0);
    typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
    typed.plf_min = Some(0.7);
    typed.plf_max = Some(1.0);
    let capacity_curves: Vec<[f64; 6]> = curve_ratios
        .iter()
        .map(|&(capacity_ratio, _)| [capacity_ratio, 0.0, 0.0, 0.0, 0.0, 0.0])
        .collect();
    let eir_curves: Vec<[f64; 6]> = curve_ratios
        .iter()
        .map(|&(_, eir_ratio)| [eir_ratio, 0.0, 0.0, 0.0, 0.0, 0.0])
        .collect();
    typed.capacity_biquadratic_coeffs =
        Some(serde_json::to_string(&capacity_curves).expect("capacity curves serialize"));
    typed.eir_biquadratic_coeffs =
        Some(serde_json::to_string(&eir_curves).expect("EIR curves serialize"));
    typed.eir_plr_coefficients =
        plf_curve.map(|curve| serde_json::to_string(&vec![curve]).expect("PLF curve serializes"));
}

fn discrete_stage_config_with_curves(
    mode: SpeedControlMode,
    capacities_w: &[f64],
    eirs: &[f64],
    shrs: &[f64],
    plf_curve: Option<[f64; 3]>,
    curve_ratios: &[(f64, f64)],
) -> EquipmentConfig {
    central_ac_config(|typed| {
        configure_stage_table(
            typed,
            mode,
            capacities_w,
            eirs,
            shrs,
            plf_curve,
            curve_ratios,
        );
    })
}

fn discrete_stage_config(
    mode: SpeedControlMode,
    capacities_w: &[f64],
    eirs: &[f64],
    shrs: &[f64],
    plf_curve: Option<[f64; 3]>,
) -> EquipmentConfig {
    let identity = vec![(1.0, 1.0); capacities_w.len()];
    discrete_stage_config_with_curves(mode, capacities_w, eirs, shrs, plf_curve, &identity)
}

fn prepare_ideal_core(mut core: CoolingCore, request_w: f64) -> CoolingCore {
    core.operating_mode = OperatingMode::Cooling;
    core.use_ideal = true;
    core.ideal_capacity_w = -request_w;
    core.ideal_capacity_signal_arrived = true;
    core.hvac.runtime.duty_cycle = 1.0;
    core.hvac.runtime.last_speed_index = 0;
    core.hvac.runtime.last_speed_frac = 0.0;
    core
}

fn run_ideal_request(
    cfg: &EquipmentConfig,
    env: &EnvironmentState,
    request_w: f64,
    dt_min: f64,
) -> (CoolingCore, PerformanceResult) {
    let mut core = CoolingCore::new(cfg.clone(), false);
    core.init(cfg, env).expect("the cooling core initialises");
    let mut core = prepare_ideal_core(core, request_w);
    let perf = core
        .calculate_performance(env, dt_min)
        .expect("the cooling performance solves");
    (core, perf)
}

fn stage_fan_power_w(stage_capacity_w: f64, top_capacity_w: f64) -> f64 {
    let ratio = stage_capacity_w / top_capacity_w;
    TOP_FAN_POWER_W * ratio * ratio * ratio
}

fn delivered_cooling_w(perf: &PerformanceResult) -> f64 {
    perf.sensible_cooling_w + perf.latent_cooling_w
}

struct BracketAirflows {
    nominal_low_w: f64,
    nominal_high_w: f64,
    corrected_low_w: f64,
    corrected_high_w: f64,
}

/// The capacity-weighted stage SHR the bracket must produce at its blended
/// entering air. The cubic fan affinity law makes the fan shaft-heat rise
/// depend on the metered stage-blended fan power at the bracket's blended
/// airflow, so the two stage coils share that entering dry-bulb rather than
/// the endpoint stages' own.
fn expected_blended_shr(
    core: &CoolingCore,
    env: &EnvironmentState,
    stage_index: usize,
    flows: BracketAirflows,
    speed_frac: f64,
) -> f64 {
    use hares_physics::{
        air_properties::moist_air_density_kg_m3, psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K,
    };

    let zone = &env.zones[0];
    let blended_nominal_w = if speed_frac > 0.0 {
        flows.nominal_low_w * (1.0 - speed_frac) + flows.nominal_high_w * speed_frac
    } else {
        flows.nominal_low_w
    };
    let top_capacity_w = core
        .hvac
        .config
        .cooling_capacities_w
        .iter()
        .copied()
        .fold(0.0, f64::max);
    let blended_fan_power_w = (1.0 - speed_frac)
        * stage_fan_power_w(flows.nominal_low_w, top_capacity_w)
        + speed_frac * stage_fan_power_w(flows.nominal_high_w, top_capacity_w);
    let blended_flow_m3_s = core.hvac.airflow_m3_s_for_capacity_w(blended_nominal_w);
    let rho = moist_air_density_kg_m3(
        env.weather.pressure_kpa * 1000.0,
        zone.temperature_c,
        zone.humidity_ratio,
    );
    let entering_db_c = zone.temperature_c
        + blended_fan_power_w / (blended_flow_m3_s * rho * SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0);
    let stage_shr = |stage: usize, capacity_w: f64, nominal_w: f64| -> f64 {
        super::super::calculate_shr(
            entering_db_c,
            zone.humidity_ratio,
            env.weather.pressure_kpa,
            capacity_w,
            core.hvac.airflow_m3_s_for_capacity_w(nominal_w),
            core.ao_for_speed(stage),
        )
        .expect("the stage coil solve succeeds")
        .shr
    };
    let shr_low = stage_shr(stage_index, flows.corrected_low_w, flows.nominal_low_w);
    let shr_high = stage_shr(
        stage_index + 1,
        flows.corrected_high_w,
        flows.nominal_high_w,
    );
    (flows.corrected_low_w * (1.0 - speed_frac) * shr_low
        + flows.corrected_high_w * speed_frac * shr_high)
        / (flows.corrected_low_w * (1.0 - speed_frac) + flows.corrected_high_w * speed_frac)
}

/// Two-stage discrete modes blend adjacent stages extensively at mid-bracket:
/// full-on PLF/RTF, the capacity-weighted EIR and SHR, and the blended stage
/// fan power, identically at the 300 s, 900 s and 3600 s steps.
#[test]
fn discrete_two_stage_modes_blend_mid_bracket_extensively_across_timesteps() {
    let env = make_env(26.0, 900);
    let capacities_w = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    let request_w = 6_000.0;
    let low_request_w = capacities_w[0];
    let high_request_w = capacities_w[1];

    for mode in DISCRETE_MODES {
        let cfg =
            discrete_stage_config(mode, &capacities_w, &eirs, &shrs, Some(NON_UNITY_PLF_CURVE));

        // The bracket's full-on stage SHRs are observable at the two stage
        // endpoints; the mid-bracket SHR must be their capacity-weighted
        // combination rather than their intensive mean.
        let (_, low_perf) = run_ideal_request(&cfg, &env, low_request_w, 15.0);
        let (_, high_perf) = run_ideal_request(&cfg, &env, high_request_w, 15.0);
        let shr_lo = low_perf.shr;
        let shr_hi = high_perf.shr;
        assert!(
            (shr_hi - shr_lo).abs() > 0.05,
            "{mode:?}: fixture stages must differ for the extensive blend to be observable: \
             shr_lo={shr_lo}, shr_hi={shr_hi}"
        );
        let intensive_shr = 0.5 * (shr_lo + shr_hi);

        let expected_compressor_w =
            0.5 * capacities_w[0] * eirs[0] + 0.5 * capacities_w[1] * eirs[1];
        let expected_fan_w = 0.5
            * (stage_fan_power_w(capacities_w[0], capacities_w[1])
                + stage_fan_power_w(capacities_w[1], capacities_w[1]));

        for dt_min in [5.0, 15.0, 60.0] {
            let (core, perf) = run_ideal_request(&cfg, &env, request_w, dt_min);
            let weighted_shr = expected_blended_shr(
                &core,
                &env,
                0,
                BracketAirflows {
                    nominal_low_w: capacities_w[0],
                    nominal_high_w: capacities_w[1],
                    corrected_low_w: capacities_w[0],
                    corrected_high_w: capacities_w[1],
                },
                0.5,
            );
            assert!(
                (weighted_shr - intensive_shr).abs() > 1e-3,
                "{mode:?}: the fixture must distinguish capacity-weighted from intensive SHR"
            );
            assert_eq!(
                core.hvac.runtime.last_speed_index, 0,
                "{mode:?} dt={dt_min}min: a 6000 W request on [4000, 8000] W brackets at stage 0"
            );
            assert!(
                (core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: expected bracket weight 0.5, got {}",
                core.hvac.runtime.last_speed_frac
            );
            assert!(
                (core.hvac.runtime.duty_cycle - 1.0).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: mid-bracket PLR must be 1.0, got {}",
                core.hvac.runtime.duty_cycle
            );
            assert_eq!(
                core.hvac.runtime.plf_state, 1.0,
                "{mode:?} dt={dt_min}min: full-on discrete stage switching must hold PLF at 1.0 \
                 even when the resolved PLR curve evaluates to 0.9 at PLR 1.0"
            );
            assert!(
                (perf.rtf - 1.0).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: mid-bracket RTF must be 1.0, got {}",
                perf.rtf
            );
            let delivered_w = delivered_cooling_w(&perf);
            assert!(
                (delivered_w - request_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: extensive delivery must equal the 6000 W request, \
                 got {delivered_w}"
            );
            assert!(
                (perf.compressor_w - expected_compressor_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: extensive compressor power must be \
                 {expected_compressor_w} W, got {}",
                perf.compressor_w
            );
            assert!(
                (perf.fan_w - expected_fan_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: blended stage fan power must be {expected_fan_w} W, \
                 got {}",
                perf.fan_w
            );
            assert!(
                (perf.shr - weighted_shr).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: capacity-weighted SHR must be {weighted_shr}, \
                 got {}",
                perf.shr
            );
            assert!(
                (perf.sensible_cooling_w - delivered_w * weighted_shr).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: sensible delivery must be the extensive stage sum"
            );
            assert!(
                (perf.latent_cooling_w - delivered_w * (1.0 - weighted_shr)).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: latent delivery must be the extensive stage sum"
            );
        }
    }
}

/// Below Stage 0 the discrete ideal bracket cycles on its low stage: PLR is
/// the request over the Stage 0 corrected capacity, the Stage 0 PLF curve
/// applies, and the fan draw is Stage 0 full-on fan times PLR.
#[test]
fn discrete_modes_cycle_below_stage_zero_across_timesteps() {
    let env = make_env(26.0, 900);
    let capacities_w = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    let request_w = 2_000.0;

    for mode in DISCRETE_MODES {
        let cfg =
            discrete_stage_config(mode, &capacities_w, &eirs, &shrs, Some(NON_UNITY_PLF_CURVE));
        let (_, stage_zero_perf) = run_ideal_request(&cfg, &env, capacities_w[0], 15.0);
        let expected_shr = stage_zero_perf.shr;
        let expected_plf = 0.75;
        let expected_plr = request_w / capacities_w[0];
        let expected_fan_w = stage_fan_power_w(capacities_w[0], capacities_w[1]) * expected_plr;

        for dt_min in [5.0, 15.0, 60.0] {
            let (core, perf) = run_ideal_request(&cfg, &env, request_w, dt_min);
            assert_eq!(
                core.hvac.runtime.last_speed_index, 0,
                "{mode:?} dt={dt_min}min: below Stage 0 must hold stage 0"
            );
            assert_eq!(
                core.hvac.runtime.last_speed_frac, 0.0,
                "{mode:?} dt={dt_min}min: below Stage 0 must hold bracket weight 0.0"
            );
            assert!(
                (core.hvac.runtime.duty_cycle - expected_plr).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: PLR must be request / C0 = {expected_plr}, got {}",
                core.hvac.runtime.duty_cycle
            );
            assert!(
                (core.hvac.runtime.plf_state - expected_plf).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: Stage 0 PLF curve at PLR 0.5 must be \
                 {expected_plf}, got {}",
                core.hvac.runtime.plf_state
            );
            assert!(
                (perf.rtf - expected_plr / expected_plf).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: RTF must be PLR / PLF, got {}",
                perf.rtf
            );
            let delivered_w = delivered_cooling_w(&perf);
            assert!(
                (delivered_w - request_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: cycling delivery must equal the 2000 W request, \
                 got {delivered_w}"
            );
            let expected_compressor_w = delivered_w * eirs[0] / expected_plf;
            assert!(
                (perf.compressor_w - expected_compressor_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: cycling compressor power must be \
                 {expected_compressor_w} W, got {}",
                perf.compressor_w
            );
            assert!(
                (perf.fan_w - expected_fan_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: fan draw must be F0 * PLR = {expected_fan_w} W, \
                 got {}",
                perf.fan_w
            );
            assert!(
                (perf.shr - expected_shr).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: below Stage 0 must evaluate the Stage 0 coil SHR"
            );
        }
    }
}

/// The exact Stage-0 ceiling (`Q == C_0`, `PLR == 1.0`) runs Stage 0 full-on
/// with unity PLF (`PLF = 1.0`, `RTF = 1.0`) so crossing `[C_0, C_max]` has
/// no downward power step even for a non-normalized synthetic curve
/// (`PLF(1.0) != 1.0`), and power is two-sided continuous across
/// `C_0 - eps`, `C_0`, and `C_0 + eps` for a normalized PLF curve
/// (`PLF(1.0) = 1.0`).
#[test]
fn discrete_stage_zero_boundary_runs_full_on_without_power_step() {
    let env = make_env(26.0, 900);
    let cfg = discrete_stage_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        Some(NON_UNITY_PLF_CURVE),
    );

    let (core, perf) = run_ideal_request(&cfg, &env, 4_000.0, 15.0);

    assert_eq!(core.hvac.runtime.last_speed_index, 0);
    assert_eq!(core.hvac.runtime.last_speed_frac, 0.0);
    assert_eq!(core.hvac.runtime.duty_cycle, 1.0);
    assert_eq!(core.hvac.runtime.plf_state, 1.0);
    assert_eq!(perf.rtf, 1.0);
    assert!((delivered_cooling_w(&perf) - 4_000.0).abs() < 1e-9);
    assert!((perf.compressor_w - 4_000.0 * 0.25).abs() < 1e-9);
    assert!((perf.fan_w - stage_fan_power_w(4_000.0, 8_000.0)).abs() < 1e-9);

    let (above_core, above_perf) = run_ideal_request(&cfg, &env, 4_000.001, 15.0);
    assert_eq!(above_core.hvac.runtime.plf_state, 1.0);
    assert!(
        above_perf.compressor_w >= perf.compressor_w
            && (above_perf.compressor_w - perf.compressor_w).abs() < 1e-2,
        "full-on operation across [C_0, C_max] must have no downward power step: \
         at={} W, above={} W",
        perf.compressor_w,
        above_perf.compressor_w
    );

    let norm_cfg = discrete_stage_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        Some(NORMALIZED_PLF_CURVE),
    );
    let (_, norm_below) = run_ideal_request(&norm_cfg, &env, 4_000.0 - 0.001, 15.0);
    let (_, norm_at) = run_ideal_request(&norm_cfg, &env, 4_000.0, 15.0);
    let (_, norm_above) = run_ideal_request(&norm_cfg, &env, 4_000.0 + 0.001, 15.0);
    assert!(
        norm_below.compressor_w <= norm_at.compressor_w
            && norm_at.compressor_w <= norm_above.compressor_w
            && (norm_at.compressor_w - norm_below.compressor_w).abs() < 1e-2
            && (norm_above.compressor_w - norm_at.compressor_w).abs() < 1e-2,
        "normalized PLF curve must be continuous across C_0 - eps, C_0, C_0 + eps: \
         below={} W, at={} W, above={} W",
        norm_below.compressor_w,
        norm_at.compressor_w,
        norm_above.compressor_w
    );
}

/// An external capacity limit below Stage 0 clips the solver request once.
/// The low-stage PLR must not then apply the same fraction a second time.
#[test]
fn discrete_ideal_capacity_limit_below_stage_zero_applies_once() {
    let env = make_env(26.0, 900);
    let cfg = discrete_stage_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        Some(NON_UNITY_PLF_CURVE),
    );
    let mut core = CoolingCore::new(cfg.clone(), false);
    core.init(&cfg, &env).expect("the cooling core initialises");
    core.hvac.control.max_capacity_fraction = 0.25;
    let mut core = prepare_ideal_core(core, 8_000.0);

    let perf = core
        .calculate_performance(&env, 15.0)
        .expect("the cooling performance solves");

    assert_eq!(core.hvac.runtime.last_speed_index, 0);
    assert_eq!(core.hvac.runtime.last_speed_frac, 0.0);
    assert_eq!(core.hvac.runtime.duty_cycle, 0.5);
    assert!((core.hvac.runtime.plf_state - 0.75).abs() < 1e-12);
    assert!(
        (delivered_cooling_w(&perf) - 2_000.0).abs() < 1e-9,
        "25% of the 8000 W ladder maximum must deliver 2000 W, got {} W",
        delivered_cooling_w(&perf)
    );
    assert!((perf.compressor_w - (2_000.0 * 0.25 / 0.75)).abs() < 1e-9);
    assert!((perf.fan_w - stage_fan_power_w(4_000.0, 8_000.0) * 0.5).abs() < 1e-9);
}

/// At or above the top stage the discrete ideal bracket holds the top stage
/// full on, caps delivery at the top-stage available capacity, and keeps
/// PLF and RTF at 1.0.
#[test]
fn discrete_modes_cap_at_top_stage_across_timesteps() {
    let env = make_env(26.0, 900);
    let capacities_w = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    let request_w = 10_000.0;

    for mode in DISCRETE_MODES {
        let cfg =
            discrete_stage_config(mode, &capacities_w, &eirs, &shrs, Some(NON_UNITY_PLF_CURVE));
        let (_, top_perf) = run_ideal_request(&cfg, &env, capacities_w[1], 15.0);
        let expected_shr = top_perf.shr;

        for dt_min in [5.0, 15.0, 60.0] {
            let (core, perf) = run_ideal_request(&cfg, &env, request_w, dt_min);
            assert_eq!(
                core.hvac.runtime.last_speed_index, 1,
                "{mode:?} dt={dt_min}min: above top must select the top stage"
            );
            assert_eq!(
                core.hvac.runtime.last_speed_frac, 0.0,
                "{mode:?} dt={dt_min}min: above top must hold bracket weight 0.0"
            );
            assert!(
                (core.hvac.runtime.duty_cycle - 1.0).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: top stage must hold PLR 1.0"
            );
            assert_eq!(
                core.hvac.runtime.plf_state, 1.0,
                "{mode:?} dt={dt_min}min: top-stage full-on must hold PLF at 1.0"
            );
            assert!(
                (perf.rtf - 1.0).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: top-stage RTF must be 1.0, got {}",
                perf.rtf
            );
            let delivered_w = delivered_cooling_w(&perf);
            assert!(
                (delivered_w - capacities_w[1]).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: delivery must cap at the top-stage capacity \
                 {:.0} W, got {delivered_w}",
                capacities_w[1]
            );
            let expected_compressor_w = capacities_w[1] * eirs[1];
            assert!(
                (perf.compressor_w - expected_compressor_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: top-stage compressor power must be \
                 {expected_compressor_w} W, got {}",
                perf.compressor_w
            );
            let expected_fan_w = stage_fan_power_w(capacities_w[1], capacities_w[1]);
            assert!(
                (perf.fan_w - expected_fan_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: top-stage fan power must be {expected_fan_w} W, \
                 got {}",
                perf.fan_w
            );
            assert!(
                (perf.shr - expected_shr).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: top stage must evaluate the stage 1 coil SHR"
            );
        }
    }
}

/// Four-stage `MultiSpeedInterpolated` brackets blend interior adjacent stages
/// with the same extensive rules and timestep invariance.
#[test]
fn multi_speed_four_stage_blends_interior_brackets_across_timesteps() {
    let env = make_env(26.0, 900);
    let capacities_w = [2_000.0, 4_000.0, 6_000.0, 8_000.0];
    let eirs = [0.20, 0.25, 0.35, 0.50];
    let shrs = [0.82, 0.76, 0.70, 0.64];
    let four_stage = discrete_stage_config(
        SpeedControlMode::MultiSpeedInterpolated,
        &capacities_w,
        &eirs,
        &shrs,
        Some(NON_UNITY_PLF_CURVE),
    );
    let top_capacity_w = *capacities_w.last().expect("non-empty ladder");

    for (label, request_w, expected_index, cap_lo_w, cap_hi_w) in [
        ("stage 1-2", 5_000.0, 1usize, 4_000.0, 6_000.0),
        ("stage 2-3", 7_000.0, 2usize, 6_000.0, 8_000.0),
    ] {
        // The stage SHRs at the two bracket endpoints are observable at their
        // own full-on capacities.
        let eir_lo = eirs[expected_index];
        let eir_hi = eirs[expected_index + 1];
        let expected_compressor_w = 0.5 * cap_lo_w * eir_lo + 0.5 * cap_hi_w * eir_hi;
        let expected_fan_w = 0.5
            * (stage_fan_power_w(cap_lo_w, top_capacity_w)
                + stage_fan_power_w(cap_hi_w, top_capacity_w));

        for dt_min in [5.0, 15.0, 60.0] {
            let (core, perf) = run_ideal_request(&four_stage, &env, request_w, dt_min);
            let weighted_shr = expected_blended_shr(
                &core,
                &env,
                expected_index,
                BracketAirflows {
                    nominal_low_w: cap_lo_w,
                    nominal_high_w: cap_hi_w,
                    corrected_low_w: cap_lo_w,
                    corrected_high_w: cap_hi_w,
                },
                0.5,
            );
            assert_eq!(
                core.hvac.runtime.last_speed_index, expected_index,
                "{label} dt={dt_min}min: wrong bracket stage"
            );
            assert!(
                (core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12,
                "{label} dt={dt_min}min: expected bracket weight 0.5, got {}",
                core.hvac.runtime.last_speed_frac
            );
            assert_eq!(
                core.hvac.runtime.plf_state, 1.0,
                "{label} dt={dt_min}min: mid-bracket PLF must be 1.0"
            );
            assert!(
                (perf.rtf - 1.0).abs() < 1e-12,
                "{label} dt={dt_min}min: mid-bracket RTF must be 1.0"
            );
            let delivered_w = delivered_cooling_w(&perf);
            assert!(
                (delivered_w - request_w).abs() < 1e-9,
                "{label} dt={dt_min}min: delivery must equal the request {request_w} W, \
                 got {delivered_w}"
            );
            assert!(
                (perf.compressor_w - expected_compressor_w).abs() < 1e-9,
                "{label} dt={dt_min}min: compressor power must be {expected_compressor_w} W, \
                 got {}",
                perf.compressor_w
            );
            assert!(
                (perf.fan_w - expected_fan_w).abs() < 1e-9,
                "{label} dt={dt_min}min: fan power must be {expected_fan_w} W, got {}",
                perf.fan_w
            );
            assert!(
                (perf.shr - weighted_shr).abs() < 1e-12,
                "{label} dt={dt_min}min: capacity-weighted SHR must be {weighted_shr}, got {}",
                perf.shr
            );
        }
    }
}

/// An exact interior-stage request runs that stage full on rather than
/// applying the below-Stage-0 cycling curve at PLR 1.0.
#[test]
fn multi_speed_exact_interior_stage_runs_full_on_without_cycling_penalty() {
    let env = make_env(26.0, 900);
    let cfg = discrete_stage_config(
        SpeedControlMode::MultiSpeedInterpolated,
        &[2_000.0, 4_000.0, 6_000.0, 8_000.0],
        &[0.20, 0.25, 0.35, 0.50],
        &[0.82, 0.76, 0.70, 0.64],
        Some(NON_UNITY_PLF_CURVE),
    );

    let (core, perf) = run_ideal_request(&cfg, &env, 4_000.0, 15.0);

    assert_eq!(core.hvac.runtime.duty_cycle, 1.0);
    assert_eq!(
        core.hvac.runtime.plf_state, 1.0,
        "an exact interior stage is full on and must not use the cycling PLF curve"
    );
    assert_eq!(perf.rtf, 1.0);
    assert!((delivered_cooling_w(&perf) - 4_000.0).abs() < 1e-9);
    assert!(
        (perf.compressor_w - 1_000.0).abs() < 1e-9,
        "4000 W at the stage-1 EIR of 0.25 must draw 1000 W, got {} W",
        perf.compressor_w
    );
    assert!((perf.fan_w - stage_fan_power_w(4_000.0, 8_000.0)).abs() < 1e-9);
}

/// Ideal discrete brackets interpolate the per-stage capacity and EIR curves
/// by the bracket weight directly, so a bracket whose stages carry distinct
/// curve ratios selects and blends against the curve-corrected ladder for
/// every discrete mode, including the two-speed modes whose non-ideal
/// `speed_frac` is not a bracket weight.
#[test]
fn discrete_ideal_brackets_blend_curve_corrected_stages_for_all_modes() {
    let env = make_env(26.0, 900);
    let capacities_w = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    // Corrected ladder: [4000 * 0.5, 8000 * 1.0] = [2000, 8000] W.
    // Corrected stage EIRs: [0.25 * 2.0, 0.40 * 3.0] = [0.50, 1.20].
    let curve_ratios = [(0.5, 2.0), (1.0, 3.0)];
    let request_w = 5_000.0;
    let corrected_lo_cap_w = capacities_w[0] * curve_ratios[0].0;
    let corrected_hi_cap_w = capacities_w[1] * curve_ratios[1].0;
    let eir_lo = eirs[0] * curve_ratios[0].1;
    let eir_hi = eirs[1] * curve_ratios[1].1;

    for mode in DISCRETE_MODES {
        let cfg = discrete_stage_config_with_curves(
            mode,
            &capacities_w,
            &eirs,
            &shrs,
            Some(NON_UNITY_PLF_CURVE),
            &curve_ratios,
        );
        let expected_compressor_w =
            0.5 * corrected_lo_cap_w * eir_lo + 0.5 * corrected_hi_cap_w * eir_hi;
        let expected_fan_w = 0.5
            * (stage_fan_power_w(capacities_w[0], capacities_w[1])
                + stage_fan_power_w(capacities_w[1], capacities_w[1]));

        for dt_min in [5.0, 15.0, 60.0] {
            let (core, perf) = run_ideal_request(&cfg, &env, request_w, dt_min);
            let weighted_shr = expected_blended_shr(
                &core,
                &env,
                0,
                BracketAirflows {
                    nominal_low_w: capacities_w[0],
                    nominal_high_w: capacities_w[1],
                    corrected_low_w: corrected_lo_cap_w,
                    corrected_high_w: corrected_hi_cap_w,
                },
                0.5,
            );
            assert_eq!(
                core.hvac.runtime.last_speed_index, 0,
                "{mode:?} dt={dt_min}min: the corrected ladder [2000, 8000] W brackets 5000 W \
                 at stage 0"
            );
            assert!(
                (core.hvac.runtime.last_speed_frac - 0.5).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: expected bracket weight 0.5, got {}",
                core.hvac.runtime.last_speed_frac
            );
            let delivered_w = delivered_cooling_w(&perf);
            assert!(
                (delivered_w - request_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: curve-corrected extensive delivery must equal the \
                 5000 W request, got {delivered_w}"
            );
            assert!(
                (perf.compressor_w - expected_compressor_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: curve-corrected extensive compressor power must be \
                 {expected_compressor_w} W, got {}",
                perf.compressor_w
            );
            assert!(
                (perf.fan_w - expected_fan_w).abs() < 1e-9,
                "{mode:?} dt={dt_min}min: fan power must blend the nominal stage draws \
                 {expected_fan_w} W, got {}",
                perf.fan_w
            );
            assert!(
                (perf.shr - weighted_shr).abs() < 1e-12,
                "{mode:?} dt={dt_min}min: capacity-weighted SHR must be {weighted_shr}, got {}",
                perf.shr
            );
        }
    }
}

/// Preview, commit and refresh agree on bracket selection and delivery: a
/// stale bracket clamped to zero capacity still previews delivery through the
/// correct ladder fallback, the commit selects the correct bracket, and a
/// zero-DSE request fails closed across preview, commit and refresh.
#[test]
fn discrete_ideal_preview_commit_and_refresh_agree() {
    let env = make_env(26.0, 900);
    let base_caps = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    let request_w = 6_000.0;

    // The stale low-stage curve clamps to zero while the top stage delivers.
    let cfg = discrete_stage_config_with_curves(
        SpeedControlMode::TwoSpeedSetpoint,
        &base_caps,
        &eirs,
        &shrs,
        Some(NON_UNITY_PLF_CURVE),
        &[(0.0, 1.0), (1.0, 1.0)],
    );
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "a previous bracket clamped to zero capacity must still preview delivery through \
         the ladder maximum"
    );

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -request_w,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    // The refresh pass leaves an active ideal request's staging alone.
    eq.refresh_ideal_capacity_staging(&env);
    assert_eq!(eq.core.operating_mode, OperatingMode::Cooling);
    assert_eq!(eq.core.hvac.runtime.duty_cycle, 1.0);

    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();
    let delivered_w = eq
        .telemetry()
        .get(tk::COIL_SENSIBLE_COOLING_W)
        .unwrap_or(0.0)
        + eq.telemetry().get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0);
    assert!(
        (delivered_w - request_w).abs() < 1e-6,
        "the committed bracket must deliver the 6000 W request, got {delivered_w}"
    );
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
    assert!(
        (eq.core.hvac.runtime.last_speed_frac - 0.75).abs() < 1e-12,
        "the corrected ladder [0, 8000] W brackets the 6000 W request at weight 0.75, got {}",
        eq.core.hvac.runtime.last_speed_frac
    );
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 24.0, -request_w));

    // Zero DSE fails closed: preview and the delivery predicate agree on no
    // delivery, refresh rests the staging, and the commit delivers nothing.
    let zero_dse_cfg = central_ac_config(|typed| {
        configure_stage_table(
            typed,
            SpeedControlMode::TwoSpeedSetpoint,
            &base_caps,
            &eirs,
            &shrs,
            Some(NON_UNITY_PLF_CURVE),
            &[(1.0, 1.0), (1.0, 1.0)],
        );
        typed.duct = DuctConfig {
            dse_cool: Some(0.0),
            duct_zone_id: Some(2),
            ..DuctConfig::default()
        };
    });
    let mut zero_dse = AirConditioner::new(zero_dse_cfg.clone());
    zero_dse.init(&zero_dse_cfg, &env).unwrap();
    zero_dse
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -request_w,
            degraded: false,
        })
        .unwrap();
    assert_eq!(zero_dse.update_control(&env), OperatingMode::Cooling);
    assert!(
        !zero_dse.preview_hvac_call(&env),
        "a zero-DSE unit has no served delivery to preview"
    );
    assert!(
        !zero_dse.ideal_capacity_has_delivery(&env, 24.0, -request_w),
        "a zero-DSE unit must fail the ideal delivery predicate closed"
    );
    zero_dse.refresh_ideal_capacity_staging(&env);
    assert_eq!(zero_dse.core.operating_mode, OperatingMode::Off);
    assert_eq!(zero_dse.core.hvac.runtime.last_speed_index, 0);
    assert_eq!(zero_dse.core.hvac.runtime.last_speed_frac, 0.0);
    assert_eq!(zero_dse.core.hvac.runtime.duty_cycle, 0.0);
    let mut zero_dse_ports = PortSlots::from_declarations(zero_dse.ports());
    zero_dse
        .step(&env, Duration::from_secs(900), &mut zero_dse_ports)
        .unwrap();
    for key in [tk::COIL_SENSIBLE_COOLING_W, tk::COIL_LATENT_COOLING_W] {
        assert_eq!(
            zero_dse.telemetry().get(key).unwrap_or(f64::NAN),
            0.0,
            "a zero-DSE unit must hold {key} at zero after refresh"
        );
    }
    assert_eq!(
        zero_dse_ports.electrical.load_power_w, 0.0,
        "a zero-DSE unit must draw no compressor or fan power after refresh"
    );

    // The commit's own PLR path also fails closed on a zero-DSE request
    // without waiting for the refresh pass.
    let mut unrefreshed = AirConditioner::new(zero_dse_cfg.clone());
    unrefreshed.init(&zero_dse_cfg, &env).unwrap();
    unrefreshed
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -request_w,
            degraded: false,
        })
        .unwrap();
    assert_eq!(unrefreshed.update_control(&env), OperatingMode::Cooling);
    let mut unrefreshed_ports = PortSlots::from_declarations(unrefreshed.ports());
    unrefreshed
        .step(&env, Duration::from_secs(900), &mut unrefreshed_ports)
        .unwrap();
    for key in [tk::COIL_SENSIBLE_COOLING_W, tk::COIL_LATENT_COOLING_W] {
        assert_eq!(
            unrefreshed.telemetry().get(key).unwrap_or(f64::NAN),
            0.0,
            "a zero-DSE commit must hold {key} at zero through the dual gate"
        );
    }
    assert_eq!(
        unrefreshed_ports.electrical.load_power_w, 0.0,
        "a zero-DSE commit must draw no compressor or fan power through the dual gate"
    );
}

/// Every off, outage and reset exit clears the persisted bracket weight so a
/// stale fractional weight cannot leak into the next on-cycle.
#[test]
fn cooling_off_outage_and_reset_exits_clear_last_speed_frac() {
    let normal_env = make_env(26.0, 900);
    let cfg = discrete_stage_config(
        SpeedControlMode::MultiSpeedInterpolated,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        Some(NON_UNITY_PLF_CURVE),
    );

    let mut outage_env = normal_env.clone();
    outage_env.grid.main_energized_fraction = 0.0;
    let mut unavailable_env = normal_env.clone();
    unavailable_env.unavailable_periods.no_space_cooling = true;
    let mut lockout_env = normal_env.clone();
    lockout_env.weather.outdoor_temp_c = -30.0;
    let mut idle_env = normal_env.clone();
    idle_env.zones[0].temperature_c = 20.0;

    let cases: [(&str, EnvironmentState, Option<ControlSignal>); 6] = [
        ("outage", outage_env, None),
        ("unavailable cooling period", unavailable_env, None),
        ("minimum OAT lockout", lockout_env, None),
        (
            "forced off override",
            normal_env.clone(),
            Some(ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            }),
        ),
        (
            "demand-response shed",
            normal_env.clone(),
            Some(ControlSignal::DemandResponse {
                level: DRLevel::GridEmergency,
                duration_s: Some(900.0),
            }),
        ),
        ("no cooling call", idle_env, None),
    ];

    for (label, env, signal) in cases {
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(&cfg, &normal_env).unwrap();
        eq.core.hvac.runtime.last_speed_index = 1;
        eq.core.hvac.runtime.last_speed_frac = 0.5;
        if let Some(signal) = signal {
            eq.apply_control(&signal).unwrap();
        }
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            OperatingMode::Off,
            "{label}: the off-path gate must resolve Off"
        );
        assert_eq!(
            eq.core.hvac.runtime.last_speed_index, 0,
            "{label}: the off exit must clear last_speed_index"
        );
        assert_eq!(
            eq.core.hvac.runtime.last_speed_frac, 0.0,
            "{label}: the off exit must clear last_speed_frac"
        );
    }

    // The post-dispatch refresh holds a zero-request step off and resets the
    // staged bracket weight.
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &normal_env).unwrap();
    eq.core.hvac.runtime.last_speed_index = 1;
    eq.core.hvac.runtime.last_speed_frac = 0.5;
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&normal_env), OperatingMode::Cooling);
    eq.refresh_ideal_capacity_staging(&normal_env);
    assert_eq!(eq.core.operating_mode, OperatingMode::Off);
    assert_eq!(eq.core.hvac.runtime.last_speed_index, 0);
    assert_eq!(eq.core.hvac.runtime.last_speed_frac, 0.0);
    assert_eq!(eq.core.hvac.runtime.duty_cycle, 0.0);
}

#[test]
fn explicit_cooling_modes_select_matching_no_curve_plf_cd_and_respect_override() {
    let env = make_env(26.0, 900);

    let variable_cfg = discrete_stage_config(
        SpeedControlMode::VariableSpeedIdeal,
        &[2_500.0, 5_000.0, 7_500.0, 10_000.0],
        &[0.25, 0.28, 0.31, 0.34],
        &[0.80, 0.78, 0.76, 0.74],
        None,
    );
    let (var_core, _) = run_ideal_request(&variable_cfg, &env, 1_250.0, 15.0);
    assert!(
        var_core.hvac.runtime.duty_cycle < 1.0,
        "request must land below Stage 0"
    );
    assert_eq!(
        var_core.hvac.runtime.plf_state, 1.0,
        "VariableSpeedIdeal without a PLF curve must cycle with Cd = 0.0"
    );

    let two_speed_cfg = discrete_stage_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        None,
    );
    let (two_core, _) = run_ideal_request(&two_speed_cfg, &env, 2_000.0, 15.0);
    let two_plr = two_core.hvac.runtime.duty_cycle;
    let expected_two_plf = 1.0 - 0.11 * (1.0 - two_plr);
    assert!(
        (two_core.hvac.runtime.plf_state - expected_two_plf).abs() < 1e-12,
        "TwoSpeedSetpoint without a PLF curve must cycle with Cd = 0.11: expected {expected_two_plf}, got {}",
        two_core.hvac.runtime.plf_state
    );

    let override_cfg = central_ac_config(|typed| {
        configure_stage_table(
            typed,
            SpeedControlMode::TwoSpeedSetpoint,
            &[4_000.0, 8_000.0],
            &[0.25, 0.40],
            &[0.80, 0.60],
            None,
            &[(1.0, 1.0); 2],
        );
        typed.plf_cd = Some(0.18);
    });
    let (override_core, _) = run_ideal_request(&override_cfg, &env, 2_000.0, 15.0);
    let expected_override_plf = 1.0 - 0.18 * (1.0 - override_core.hvac.runtime.duty_cycle);
    assert!(
        (override_core.hvac.runtime.plf_state - expected_override_plf).abs() < 1e-12,
        "explicit plf_cd override must win over mode default: expected {expected_override_plf}, got {}",
        override_core.hvac.runtime.plf_state
    );
}

#[test]
fn discrete_ideal_cooling_checkpoint_restores_instant_speed_frac_and_plf() {
    let env = make_env(26.0, 900);
    let cfg = discrete_stage_config(
        SpeedControlMode::TwoSpeedSetpoint,
        &[4_000.0, 8_000.0],
        &[0.25, 0.40],
        &[0.80, 0.60],
        Some(NON_UNITY_PLF_CURVE),
    );
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -6_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    eq.step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();

    let pre = eq.telemetry();
    assert_eq!(pre.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(pre.get(tk::SPEED_FRAC), Some(0.5));
    assert_eq!(pre.get(tk::PART_LOAD_FACTOR), Some(1.0));

    let blob = eq.save_state().unwrap();
    let mut restored = AirConditioner::new(cfg.clone());
    restored.init(&cfg, &env).unwrap();
    restored.load_state(&blob).unwrap();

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

    // Top-stage restore: SPEED_INDEX must be 1.0, SPEED_FRAC 0.0, PLF 1.0.
    let mut top_eq = AirConditioner::new(cfg.clone());
    top_eq.init(&cfg, &env).unwrap();
    top_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -10_000.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(top_eq.update_control(&env), OperatingMode::Cooling);
    top_eq
        .step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();
    let top_pre = top_eq.telemetry();
    assert_eq!(top_pre.get(tk::SPEED_INDEX), Some(1.0));
    assert_eq!(top_pre.get(tk::SPEED_FRAC), Some(0.0));
    assert_eq!(top_pre.get(tk::PART_LOAD_FACTOR), Some(1.0));

    let top_blob = top_eq.save_state().unwrap();
    let mut top_restored = AirConditioner::new(cfg.clone());
    top_restored.init(&cfg, &env).unwrap();
    top_restored.load_state(&top_blob).unwrap();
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

    // Below Stage 0 cycling restore: PLF must preserve the custom cycling
    // value (0.75 at PLR 0.5) at the restore instant.
    let mut low_eq = AirConditioner::new(cfg.clone());
    low_eq.init(&cfg, &env).unwrap();
    low_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -2_000.0,
            degraded: false,
        })
        .unwrap();
    assert_eq!(low_eq.update_control(&env), OperatingMode::Cooling);
    low_eq
        .step(&env, Duration::from_secs(900), &mut make_ports())
        .unwrap();
    let low_pre = low_eq.telemetry();
    let low_pre_plf = low_pre.get(tk::PART_LOAD_FACTOR).unwrap();
    assert_eq!(low_pre.get(tk::SPEED_INDEX), Some(0.0));
    assert_eq!(low_pre.get(tk::SPEED_FRAC), Some(0.0));
    assert!(
        (low_pre_plf - 0.75).abs() < 1e-12,
        "below-Stage-0 cooling step must commit custom PLF 0.75 at PLR 0.5, got {low_pre_plf}"
    );

    let low_blob = low_eq.save_state().unwrap();
    let mut low_restored = AirConditioner::new(cfg.clone());
    low_restored.init(&cfg, &env).unwrap();
    low_restored.load_state(&low_blob).unwrap();
    let low_post = low_restored.telemetry();
    assert_eq!(
        low_post.get(tk::SPEED_INDEX),
        Some(0.0),
        "below-Stage-0 restore-instant SPEED_INDEX must match stage 0"
    );
    assert_eq!(
        low_post.get(tk::SPEED_FRAC),
        Some(0.0),
        "below-Stage-0 restore-instant SPEED_FRAC must match 0.0"
    );
    assert!(
        (low_post.get(tk::PART_LOAD_FACTOR).unwrap() - 0.75).abs() < 1e-12,
        "below-Stage-0 restore-instant PART_LOAD_FACTOR must match custom cycling PLF 0.75, got {:?}",
        low_post.get(tk::PART_LOAD_FACTOR)
    );
}

/// Ideal discrete mid-bracket cooling must use the same stage-blended fan
/// shaft heat for coil entering air as it meters for fan electric power.
#[test]
fn discrete_mid_bracket_entering_air_uses_blended_stage_fan_shaft_heat() {
    use hares_physics::{
        air_properties::moist_air_density_kg_m3, psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K,
    };

    let env = make_env(26.0, 900);
    let capacities_w = [4_000.0, 8_000.0];
    let eirs = [0.25, 0.40];
    let shrs = [0.80, 0.60];
    let request_w = 6_000.0;
    let zone = &env.zones[0];

    let blended_fan_power_w = 0.5
        * (stage_fan_power_w(capacities_w[0], capacities_w[1])
            + stage_fan_power_w(capacities_w[1], capacities_w[1]));
    let rho = moist_air_density_kg_m3(
        env.weather.pressure_kpa * 1000.0,
        zone.temperature_c,
        zone.humidity_ratio,
    );

    for mode in DISCRETE_MODES {
        let cfg = discrete_stage_config(mode, &capacities_w, &eirs, &shrs, None);
        let (core, perf) = run_ideal_request(&cfg, &env, request_w, 15.0);
        assert!(
            (perf.fan_w - blended_fan_power_w).abs() < 1e-9,
            "{mode:?}: metered fan power must match the stage-blended cubic draw"
        );
        let blended_flow_m3_s = core.hvac.airflow_m3_s_for_capacity_w(request_w);
        let expected_entering_db_c = zone.temperature_c
            + blended_fan_power_w
                / (blended_flow_m3_s * rho * SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0);

        let stage_shr = |stage: usize, capacity_w: f64| -> f64 {
            super::super::calculate_shr(
                expected_entering_db_c,
                zone.humidity_ratio,
                env.weather.pressure_kpa,
                capacity_w,
                core.hvac.airflow_m3_s_for_capacity_w(capacity_w),
                core.ao_for_speed(stage),
            )
            .expect("the stage coil solve succeeds")
            .shr
        };
        let shr_lo = stage_shr(0, capacities_w[0]);
        let shr_hi = stage_shr(1, capacities_w[1]);
        let expected_shr =
            (capacities_w[0] * 0.5 * shr_lo + capacities_w[1] * 0.5 * shr_hi) / request_w;

        assert!(
            (perf.shr - expected_shr).abs() < 1e-9,
            "{mode:?}: entering-air shaft heat must use the metered stage-blended fan power \
             ({blended_fan_power_w} W): expected SHR {expected_shr:.12}, got {:.12}",
            perf.shr
        );
    }
}
