//! Outdoor performance models, combination-ratio correction, defrost
//! composition, and fan-aware head coil solves for the multi-head model.

use hares_physics::biquadratic::{biquadratic, cubic, quadratic};
use hares_types::{HaresError, Warning};

use crate::hvac::curve_config::{CurveParentBounds, HvacCurveMode, resolve_curve_set};
use crate::hvac::heat_pump::constants::{
    DEFROST_CAPACITY_MULTIPLIER_BASE, DEFROST_POWER_MULTIPLIER_NUMERATOR,
};
use crate::hvac::heat_pump::defrost::{
    DefrostConfig, DefrostControl, DefrostStrategy, DefrostWeatherEval,
};
use crate::hvac::speed_control::{SpeedSelection, interpolate_speed_stages};

use super::config::{
    COMBINATION_RATIO_MAX, COMBINATION_RATIO_MIN, CombinationRatioCurveConfig, EIR_FPLR_MAX_PLR,
    MultispeedOutdoorAxisConfig, OutdoorPerformanceModel, VrfSysCurveAxisConfig,
};

/// Runtime EIR safety floor applied after curve evaluation.
const EIR_OUTPUT_FLOOR: f64 = 1e-6;
/// PLF cycling floor shared by both outdoor models.
const PLF_FLOOR: f64 = 0.7;
/// PLF cycling ceiling shared by both outdoor models.
const PLF_CEILING: f64 = 1.0;

/// Resolved outdoor performance model for one axis.
#[derive(Clone, Debug)]
pub enum ResolvedOutdoorModel {
    /// Curve-based VRF axis with optional high-temperature and boundary curves.
    Vrf(ResolvedVrf),
    /// Continuous multi-speed stage axis.
    Stages(ResolvedStages),
}

/// Resolved VRF curve axis.
#[derive(Clone, Debug)]
pub struct ResolvedVrf {
    pub rated_capacity_w: f64,
    pub rated_eir: f64,
    pub cap_ft: [f64; 6],
    pub eir_ft: [f64; 6],
    pub outdoor_temp_boundary_c: Option<f64>,
    pub cap_ft_high: Option<[f64; 6]>,
    pub eir_ft_high: Option<[f64; 6]>,
    pub eir_fplr_low: [f64; 4],
    pub eir_fplr_high: Option<[f64; 4]>,
    pub plf_fplr: [f64; 3],
    pub min_plr: f64,
}

/// Resolved multi-speed stage axis.
#[derive(Clone, Debug)]
pub struct ResolvedStages {
    pub stage_capacities_w: Vec<f64>,
    pub stage_eirs: Vec<f64>,
    pub stage_cap_ft: Vec<[f64; 6]>,
    pub stage_eir_ft: Vec<[f64; 6]>,
    pub stage_plf: Vec<[f64; 3]>,
    pub stage_plf_bounds: Vec<(f64, f64)>,
    pub plf_cd: f64,
    pub min_plr: f64,
}

/// One resolved outdoor axis including combination-ratio and piping factors.
#[derive(Clone, Debug)]
pub struct ResolvedOutdoorAxis {
    pub model: ResolvedOutdoorModel,
    pub cr: f64,
    pub f_cr: f64,
    pub piping_correction_factor: f64,
}

impl ResolvedOutdoorAxis {
    /// Rated outdoor capacity on this axis `[W]`.
    #[must_use]
    pub fn rated_capacity_w(&self) -> f64 {
        match &self.model {
            ResolvedOutdoorModel::Vrf(vrf) => vrf.rated_capacity_w,
            ResolvedOutdoorModel::Stages(stages) => {
                stages.stage_capacities_w.last().copied().unwrap_or(0.0)
            }
        }
    }
}

/// Resolve and validate one outdoor performance axis at initialization.
pub fn resolve_outdoor_axis(
    model: &OutdoorPerformanceModel,
    cr_curve: Option<&CombinationRatioCurveConfig>,
    piping_correction_factor: f64,
    head_rated_sum_w: f64,
    owner: &str,
    axis_label: &str,
    warnings: &mut Vec<Warning>,
) -> crate::Result<ResolvedOutdoorAxis> {
    let rated = model.rated_capacity_w();
    if rated <= 0.0 || !rated.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{owner} {axis_label}: outdoor rated capacity must be finite and positive, got {rated}"
        )));
    }
    let cr = head_rated_sum_w / rated;
    if !cr.is_finite() || !(COMBINATION_RATIO_MIN..=COMBINATION_RATIO_MAX).contains(&cr) {
        return Err(HaresError::Equipment(format!(
            "{owner} {axis_label}: combination ratio {cr} is outside the supported \
             [{COMBINATION_RATIO_MIN}, {COMBINATION_RATIO_MAX}] envelope"
        )));
    }
    if cr > crate::hvac::multi_head::config::COMBINATION_RATIO_WARN_HIGH {
        warnings.push(Warning::new(
            owner,
            format!(
                "{owner} {axis_label}: combination ratio {cr:.4} is above the residential \
                 diversity advisory limit {:.2}; the configuration is accepted within the \
                 {:.2} envelope",
                crate::hvac::multi_head::config::COMBINATION_RATIO_WARN_HIGH,
                COMBINATION_RATIO_MAX
            ),
        ));
    }
    let f_cr = combination_ratio_factor(cr, cr_curve, owner, axis_label, warnings)?;
    let resolved_model = match model {
        OutdoorPerformanceModel::VrfSysCurve(config) => {
            ResolvedOutdoorModel::Vrf(resolve_vrf(config))
        }
        OutdoorPerformanceModel::MultispeedStages(config) => {
            ResolvedOutdoorModel::Stages(resolve_stages(config, owner, axis_label, warnings)?)
        }
    };
    Ok(ResolvedOutdoorAxis {
        model: resolved_model,
        cr,
        f_cr,
        piping_correction_factor,
    })
}

fn resolve_vrf(config: &VrfSysCurveAxisConfig) -> ResolvedVrf {
    ResolvedVrf {
        rated_capacity_w: config.rated_capacity_w,
        rated_eir: config.rated_eir,
        cap_ft: config.cap_ft,
        eir_ft: config.eir_ft,
        outdoor_temp_boundary_c: config.outdoor_temp_boundary_c,
        cap_ft_high: config.cap_ft_high,
        eir_ft_high: config.eir_ft_high,
        eir_fplr_low: config.eir_fplr_low,
        eir_fplr_high: config.eir_fplr_high,
        plf_fplr: config.plf_fplr,
        min_plr: config.min_plr,
    }
}

fn resolve_stages(
    config: &MultispeedOutdoorAxisConfig,
    owner: &str,
    axis_label: &str,
    warnings: &mut Vec<Warning>,
) -> crate::Result<ResolvedStages> {
    let n = config.stage_capacities_w.len();
    let mut stage_cap_ft = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; n];
    let mut stage_eir_ft = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; n];
    let mut stage_plf = vec![[1.0 - config.plf_cd, config.plf_cd, 0.0]; n];
    let mut stage_plf_bounds = vec![(PLF_FLOOR, PLF_CEILING); n];
    if let Some(curves) = &config.curves {
        let mode = if axis_label == "cooling" {
            HvacCurveMode::CoolingAir
        } else {
            HvacCurveMode::HeatingAir
        };
        let parent = CurveParentBounds {
            x1_min: None,
            x1_max: None,
            x2_min: None,
            x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            effective_x1: (-10.0, 50.0),
            effective_x2: (-50.0, 60.0),
            effective_ff: (0.0, f64::INFINITY),
            effective_plf: (PLF_FLOOR, PLF_CEILING),
        };
        let resolved =
            resolve_curve_set(curves, mode, n, &parent, &format!("{owner} {axis_label}"))?;
        warnings.extend(resolved.warnings);
        if let Some(coeffs) = &resolved.biquadratic_coeffs {
            let (pairs, _) = coeffs.as_chunks::<2>();
            for (index, pair) in pairs.iter().enumerate() {
                if index < n {
                    stage_cap_ft[index] = pair[0];
                    stage_eir_ft[index] = pair[1];
                }
            }
        }
        if let Some(plf_curves) = &resolved.eir_plr_coefficients {
            for (index, curve) in plf_curves.iter().enumerate() {
                if index < n {
                    stage_plf[index] = *curve;
                }
            }
        }
        if let Some(bounds) = &resolved.stage_plf_bounds {
            for (index, bound) in bounds.iter().enumerate() {
                if index < n {
                    stage_plf_bounds[index] = *bound;
                }
            }
        } else if let Some(bounds) = resolved.plf_bounds {
            stage_plf_bounds.fill(bounds);
        }
    }
    let min_plr = config.min_plr.unwrap_or_else(|| {
        let top = config.stage_capacities_w.last().copied().unwrap_or(0.0);
        let bottom = config.stage_capacities_w.first().copied().unwrap_or(0.0);
        if top > 0.0 && bottom > 0.0 && bottom / top < 1.0 {
            bottom / top
        } else {
            crate::hvac::multi_head::config::DEFAULT_MIN_PLR
        }
    });
    Ok(ResolvedStages {
        stage_capacities_w: config.stage_capacities_w.clone(),
        stage_eirs: config.stage_eirs.clone(),
        stage_cap_ft,
        stage_eir_ft,
        stage_plf,
        stage_plf_bounds,
        plf_cd: config.plf_cd,
        min_plr,
    })
}

/// Evaluate the combination-ratio capacity factor per the Raustad/ERM rule.
///
/// Absent curve or `CR < 1.0` yields `1.0`. With a curve and `CR >= 1.0`, the
/// declared input domain must contain `CR`, the finite cubic is evaluated and
/// the curve's own declared output limits apply, then the Raustad lower floor
/// `max(1.0, value)` applies. At most one diagnostic warning is recorded for
/// this axis (lower clamp activation or `|f_CR(1.0) - 1.0| > 0.05`).
pub fn combination_ratio_factor(
    cr: f64,
    curve: Option<&CombinationRatioCurveConfig>,
    owner: &str,
    axis_label: &str,
    warnings: &mut Vec<Warning>,
) -> crate::Result<f64> {
    let Some(curve) = curve else {
        return Ok(1.0);
    };
    if cr < 1.0 {
        return Ok(1.0);
    }
    if !cr.is_finite() || cr < curve.input_min || cr > curve.input_max {
        return Err(HaresError::Equipment(format!(
            "{owner} {axis_label}: combination ratio {cr} is outside the cr_curve input domain [{}, {}]",
            curve.input_min, curve.input_max
        )));
    }
    if let Some(max_output) = curve.output_max
        && max_output < 1.0
    {
        return Err(HaresError::Equipment(format!(
            "{owner} {axis_label}: cr_curve output_max must be >= 1.0, got {max_output}"
        )));
    }
    let raw = curve.evaluate(cr);
    if !raw.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{owner} {axis_label}: cr_curve evaluated non-finite ({raw}) at CR {cr}"
        )));
    }
    let mut value = raw;
    if let Some(min) = curve.output_min {
        value = value.max(min);
    }
    if let Some(max) = curve.output_max {
        value = value.min(max);
    }
    let clamped_low = value < 1.0;
    let result = value.max(1.0);
    let at_one = curve.evaluate(1.0);
    let mut notes = Vec::new();
    if clamped_low {
        notes.push(format!(
            "Raustad lower clamp activated (curve {value} raised to 1.0)"
        ));
    }
    if at_one.is_finite() && (at_one - 1.0).abs() > 0.05 {
        notes.push(format!(
            "f_CR(1.0) = {at_one} deviates from unity by more than 0.05"
        ));
    }
    if !notes.is_empty() {
        let message = format!(
            "{owner} {axis_label}: combination-ratio diagnostic: {}",
            notes.join("; ")
        );
        tracing::warn!(owner, axis_label, "{message}");
        warnings.push(Warning::new(owner, message));
    }
    Ok(result)
}

/// Evaluate the Raw PLR cycling sequence for the VRF curve model.
///
/// Returns `(plr_eval, plf, rtf, cycling_ratio)` following EnergyPlus
/// `CalcVRFCondenser`: `C = min(1, PLR_raw / min_plr)`,
/// `PLR_eval = clamp(PLR_raw, min_plr, EIR_FPLR_MAX_PLR)`,
/// `PLF = clamp(plf_fplr(C), 0.7, 1.0)`, `RTF = min(1, C / PLF)`.
/// Clamping `PLR_eval` keeps every cubic evaluation inside the domain its
/// validator proved safe (`[0, EIR_FPLR_MAX_PLR]`); `plr_raw` is reported
/// unclamped for diagnostics.
#[must_use]
pub fn vrf_plr_cycling(plr_raw: f64, min_plr: f64, plf_fplr: [f64; 3]) -> (f64, f64, f64, f64) {
    if !plr_raw.is_finite() || plr_raw <= 0.0 {
        return (min_plr, 1.0, 0.0, 0.0);
    }
    let cycling_ratio = (plr_raw / min_plr).min(1.0);
    let plr_eval = plr_raw.clamp(min_plr, EIR_FPLR_MAX_PLR);
    let plf = quadratic(&plf_fplr, cycling_ratio).clamp(PLF_FLOOR, PLF_CEILING);
    let rtf = if plf > 0.0 {
        (cycling_ratio / plf).min(1.0)
    } else {
        0.0
    };
    (plr_eval, plf, rtf, cycling_ratio)
}

/// Effective defrost quantities applied to the current step.
#[derive(Clone, Copy, Debug)]
pub struct EffectiveDefrost {
    pub active: bool,
    pub time_fraction: f64,
    pub capacity_multiplier: f64,
    pub power_multiplier: f64,
    pub q_defrost_load_w: f64,
    pub power_base_w: f64,
    pub discrete_defrosting: bool,
}

impl EffectiveDefrost {
    #[must_use]
    pub fn inactive() -> Self {
        Self {
            active: false,
            time_fraction: 0.0,
            capacity_multiplier: 1.0,
            power_multiplier: 1.0,
            q_defrost_load_w: 0.0,
            power_base_w: 0.0,
            discrete_defrosting: false,
        }
    }
}

/// Compose the continuous or discrete VRF defrost state from the shared
/// weather evaluation and the optional discrete-cycle tracker.
pub(crate) fn compose_effective_defrost(
    config: &DefrostConfig,
    weather: Option<&DefrostWeatherEval>,
    tracker_is_defrosting: bool,
    ewma_time_fraction: f64,
    discrete_cycle: bool,
) -> EffectiveDefrost {
    let Some(weather) = weather else {
        return EffectiveDefrost::inactive();
    };
    let derate = config.capacity_reduction_factor.clamp(0.0, 1.0);
    if discrete_cycle && tracker_is_defrosting {
        let duty = if weather.active && weather.time_fraction > 0.0 {
            weather.time_fraction
        } else {
            ewma_time_fraction.max(f64::EPSILON)
        };
        let power_base = match config.strategy {
            DefrostStrategy::ReverseCycle => weather.runtime_scaled_power_w / duty,
            DefrostStrategy::Resistive => config.resistive_defrost_capacity_w,
        };
        return EffectiveDefrost {
            active: true,
            time_fraction: 1.0,
            capacity_multiplier: 0.0,
            power_multiplier: 1.0,
            q_defrost_load_w: 0.0,
            power_base_w: power_base,
            discrete_defrosting: true,
        };
    }
    if !weather.active {
        return EffectiveDefrost::inactive();
    }
    if discrete_cycle {
        // Between discrete defrost events the weather evaluation already
        // averages the derate over the whole step, so re-normalize it onto
        // the non-defrost active fraction: applying the averaged multiplier
        // unchanged would double-count the defrost time fraction.
        let active_fraction = (1.0 - weather.time_fraction).max(0.0);
        let capacity_multiplier = match config.control {
            DefrostControl::OnDemand => DEFROST_CAPACITY_MULTIPLIER_BASE,
            DefrostControl::Timed if active_fraction > 0.0 => {
                (weather.capacity_multiplier / active_fraction).clamp(0.0, 1.0)
            }
            DefrostControl::Timed => 0.0,
            DefrostControl::Disabled => 1.0,
        } * derate;
        let power_multiplier = match config.control {
            DefrostControl::OnDemand => DEFROST_POWER_MULTIPLIER_NUMERATOR,
            DefrostControl::Timed if active_fraction > 0.0 => {
                (weather.power_multiplier / active_fraction).max(0.0)
            }
            DefrostControl::Timed => 0.0,
            DefrostControl::Disabled => 1.0,
        };
        return EffectiveDefrost {
            active: true,
            time_fraction: weather.time_fraction,
            capacity_multiplier,
            power_multiplier,
            q_defrost_load_w: weather.q_defrost_w.max(0.0),
            power_base_w: 0.0,
            discrete_defrosting: false,
        };
    }
    EffectiveDefrost {
        active: true,
        time_fraction: weather.time_fraction,
        capacity_multiplier: weather.capacity_multiplier * derate,
        power_multiplier: weather.power_multiplier,
        q_defrost_load_w: weather.q_defrost_w.max(0.0),
        power_base_w: weather.runtime_scaled_power_w,
        discrete_defrosting: false,
    }
}

/// Outdoor condenser evaluation for one step.
#[derive(Clone, Copy, Debug, Default)]
pub struct OutdoorEval {
    pub q_cond_available_w: f64,
    pub q_eff_w: f64,
    pub plr_raw: f64,
    pub plr_eval: f64,
    pub plf: f64,
    pub rtf: f64,
    pub p_compressor_w: f64,
    pub p_defrost_w: f64,
    pub cap_ft: f64,
    pub eir_ft: f64,
    pub eir_fplr: f64,
    pub stage_index: usize,
    pub defrost_active: bool,
    pub defrost_time_fraction: f64,
    pub defrost_capacity_multiplier: f64,
    pub defrost_power_multiplier: f64,
    pub defrost_q_load_w: f64,
}

/// Evaluation inputs for an outdoor axis in one of the two operating modes.
#[derive(Clone, Copy, Debug)]
pub struct OutdoorEvalInput {
    pub is_heating: bool,
    pub oat_c: f64,
    pub entering_db_c: f64,
    pub entering_wb_c: f64,
    pub total_request_w: f64,
    pub f_max: f64,
    pub defrost: EffectiveDefrost,
}

/// Evaluate the selected outdoor model at the step conditions. Performs no
/// heap allocation; `stage_fraction_scratch` is reused for stage brackets.
pub fn evaluate_outdoor(
    axis: &ResolvedOutdoorAxis,
    input: &OutdoorEvalInput,
    stage_fraction_scratch: &mut [f64],
    owner: &str,
) -> crate::Result<OutdoorEval> {
    match &axis.model {
        ResolvedOutdoorModel::Vrf(vrf) => evaluate_vrf(vrf, axis, input, owner),
        ResolvedOutdoorModel::Stages(stages) => {
            evaluate_stages(stages, axis, input, stage_fraction_scratch, owner)
        }
    }
}

fn curve_pair_at(
    cap_low: [f64; 6],
    eir_low: [f64; 6],
    boundary: Option<f64>,
    cap_high: Option<[f64; 6]>,
    eir_high: Option<[f64; 6]>,
    oat_c: f64,
    t_in_c: f64,
) -> (f64, f64) {
    let use_high = match (boundary, cap_high, eir_high) {
        (Some(boundary), Some(_), Some(_)) => oat_c >= boundary,
        _ => false,
    };
    let cap_coeffs = if use_high {
        cap_high.unwrap_or(cap_low)
    } else {
        cap_low
    };
    let eir_coeffs = if use_high {
        eir_high.unwrap_or(eir_low)
    } else {
        eir_low
    };
    let cap = biquadratic(&cap_coeffs, t_in_c, oat_c).max(0.0);
    let eir = biquadratic(&eir_coeffs, t_in_c, oat_c).max(EIR_OUTPUT_FLOOR);
    (cap, eir)
}

fn evaluate_vrf(
    vrf: &ResolvedVrf,
    axis: &ResolvedOutdoorAxis,
    input: &OutdoorEvalInput,
    owner: &str,
) -> crate::Result<OutdoorEval> {
    let t_in = if input.is_heating {
        input.entering_db_c
    } else {
        input.entering_wb_c
    };
    let (cap_ft, eir_ft) = curve_pair_at(
        vrf.cap_ft,
        vrf.eir_ft,
        vrf.outdoor_temp_boundary_c,
        vrf.cap_ft_high,
        vrf.eir_ft_high,
        input.oat_c,
        t_in,
    );
    let defrost = input.defrost;
    let capacity_multiplier = if input.is_heating {
        defrost.capacity_multiplier
    } else {
        1.0
    };
    let power_multiplier = if input.is_heating {
        defrost.power_multiplier
    } else {
        1.0
    };
    let q_cond_available = vrf.rated_capacity_w * axis.f_cr * cap_ft * capacity_multiplier;
    let q_eff = q_cond_available * input.f_max;
    let q_eff_pre = vrf.rated_capacity_w * axis.f_cr * cap_ft * input.f_max;
    if !q_cond_available.is_finite() || !q_eff.is_finite() || !q_eff_pre.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{owner}: non-finite VRF condenser capacity (q_cond={q_cond_available}, q_eff={q_eff})"
        )));
    }
    let mut out = OutdoorEval {
        q_cond_available_w: q_cond_available,
        q_eff_w: q_eff,
        cap_ft,
        eir_ft,
        defrost_active: defrost.active,
        defrost_time_fraction: defrost.time_fraction,
        defrost_capacity_multiplier: capacity_multiplier,
        defrost_power_multiplier: power_multiplier,
        defrost_q_load_w: defrost.q_defrost_load_w,
        stage_index: 0,
        ..Default::default()
    };
    if input.total_request_w <= 0.0 {
        return Ok(out);
    }
    if defrost.discrete_defrosting {
        let reference_eff = q_eff_pre.max(f64::MIN_POSITIVE);
        if reference_eff <= 0.0 || !reference_eff.is_finite() {
            return Ok(out);
        }
        let r = (input.total_request_w / axis.piping_correction_factor) / reference_eff;
        let plr_raw = if input.is_heating {
            r * (1.0 + defrost.q_defrost_load_w / reference_eff)
        } else {
            r
        };
        let (plr_eval, plf, rtf, _) = vrf_plr_cycling(plr_raw, vrf.min_plr, vrf.plf_fplr);
        out.plr_raw = plr_raw;
        out.plr_eval = plr_eval;
        out.plf = plf;
        out.rtf = rtf;
        out.q_cond_available_w = 0.0;
        out.q_eff_w = 0.0;
        out.p_defrost_w = defrost.power_base_w * rtf;
        return Ok(out);
    }
    if q_eff <= 0.0 {
        return Ok(out);
    }
    let r = (input.total_request_w / axis.piping_correction_factor) / q_eff;
    let plr_raw = if input.is_heating {
        r * (1.0 + defrost.q_defrost_load_w / q_eff)
    } else {
        r
    };
    let (plr_eval, plf, rtf, _) = vrf_plr_cycling(plr_raw, vrf.min_plr, vrf.plf_fplr);
    let eir_cubic = if plr_raw > 1.0 {
        vrf.eir_fplr_high.unwrap_or([1.0, 0.0, 0.0, 0.0])
    } else {
        vrf.eir_fplr_low
    };
    let eir_fplr = cubic(&eir_cubic, plr_eval).max(EIR_OUTPUT_FLOOR);
    let p_comp =
        vrf.rated_capacity_w * vrf.rated_eir * cap_ft * eir_ft * eir_fplr * rtf * power_multiplier;
    let p_defrost = defrost.power_base_w * rtf;
    out.plr_raw = plr_raw;
    out.plr_eval = plr_eval;
    out.plf = plf;
    out.rtf = rtf;
    out.eir_fplr = eir_fplr;
    out.p_compressor_w = p_comp;
    out.p_defrost_w = p_defrost;
    Ok(out)
}

fn evaluate_stages(
    stages: &ResolvedStages,
    axis: &ResolvedOutdoorAxis,
    input: &OutdoorEvalInput,
    fraction_scratch: &mut [f64],
    owner: &str,
) -> crate::Result<OutdoorEval> {
    let n = stages.stage_capacities_w.len();
    if n == 0 {
        return Err(HaresError::Equipment(format!(
            "{owner}: multi-speed outdoor axis has no stages"
        )));
    }
    let t_in = if input.is_heating {
        input.entering_db_c
    } else {
        input.entering_wb_c
    };
    let defrost = input.defrost;
    let capacity_multiplier = if input.is_heating {
        defrost.capacity_multiplier
    } else {
        1.0
    };
    let power_multiplier = if input.is_heating {
        defrost.power_multiplier
    } else {
        1.0
    };
    let mut cap_ft_top = 1.0;
    let mut eir_ft_top = 1.0;
    let mut q_top_pre = 0.0;
    let mut q_top = 0.0;
    let mut q_min_base = 0.0;
    let mut q_min_pre = 0.0;
    for index in 0..n {
        let cap_ft = biquadratic(&stages.stage_cap_ft[index], t_in, input.oat_c).max(0.0);
        let eir_ft =
            biquadratic(&stages.stage_eir_ft[index], t_in, input.oat_c).max(EIR_OUTPUT_FLOOR);
        let pre = stages.stage_capacities_w[index] * axis.f_cr * cap_ft * input.f_max;
        if !pre.is_finite() || !eir_ft.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{owner}: non-finite multi-speed stage capacity/EIR at stage {index}"
            )));
        }
        let corrected = pre * capacity_multiplier;
        if index == 0 {
            q_min_pre = pre;
            q_min_base = corrected;
        }
        if index + 1 == n {
            q_top_pre = pre;
            q_top = corrected;
            cap_ft_top = cap_ft;
            eir_ft_top = eir_ft;
        }
        if index < fraction_scratch.len() {
            fraction_scratch[index] = corrected;
        }
    }
    let mut out = OutdoorEval {
        q_cond_available_w: q_top / input.f_max.max(f64::MIN_POSITIVE),
        q_eff_w: q_top,
        cap_ft: cap_ft_top,
        eir_ft: eir_ft_top,
        defrost_active: defrost.active,
        defrost_time_fraction: defrost.time_fraction,
        defrost_capacity_multiplier: capacity_multiplier,
        defrost_power_multiplier: power_multiplier,
        defrost_q_load_w: defrost.q_defrost_load_w,
        stage_index: n - 1,
        ..Default::default()
    };
    if input.total_request_w <= 0.0 {
        return Ok(out);
    }
    let b = input.total_request_w / axis.piping_correction_factor;
    if defrost.discrete_defrosting {
        if q_top_pre <= 0.0 {
            return Ok(out);
        }
        let q_req = if input.is_heating {
            b * (1.0 + defrost.q_defrost_load_w / q_top_pre)
        } else {
            b
        };
        let q_op = q_req.min(q_top_pre);
        if q_op <= 0.0 {
            return Ok(out);
        }
        let q_min = q_min_pre.max(stages.min_plr * q_top_pre);
        let (rtf, plr_eval, plf) =
            stages_cycling_or_bracket_rtf(q_op, q_min, q_top_pre, stages, &mut out, owner)?;
        out.plr_raw = q_req / q_top_pre;
        out.plr_eval = plr_eval;
        out.plf = plf;
        out.rtf = rtf;
        out.q_cond_available_w = 0.0;
        out.q_eff_w = 0.0;
        out.p_defrost_w = defrost.power_base_w * rtf;
        return Ok(out);
    }
    if q_top <= 0.0 {
        return Ok(out);
    }
    let q_req = if input.is_heating {
        b * (1.0 + defrost.q_defrost_load_w / q_top)
    } else {
        b
    };
    let q_op = q_req.min(q_top);
    if q_op <= 0.0 {
        return Ok(out);
    }
    let q_min = q_min_base.max(stages.min_plr * q_top);
    if q_min <= 0.0 {
        return Ok(out);
    }
    let (rtf, plr_eval, plf, should_bracket, speed_sel) = if q_op >= q_min {
        let denom = q_top.max(f64::MIN_POSITIVE);
        for index in 0..n.min(fraction_scratch.len()) {
            fraction_scratch[index] /= denom;
        }
        let selection = interpolate_speed_stages(q_op / q_top, &fraction_scratch[..n], true);
        (1.0, q_op / q_top, 1.0, true, Some(selection))
    } else {
        let c = q_op / q_min;
        let (plf_min, plf_max) = stages.stage_plf_bounds[0];
        let raw = quadratic(&stages.stage_plf[0], c);
        let plf = raw.clamp(plf_min, plf_max);
        let rtf = if plf > 0.0 { (c / plf).min(1.0) } else { 0.0 };
        (rtf, c, plf, false, None)
    };
    out.plr_raw = q_req / q_top;
    out.plr_eval = plr_eval;
    out.plf = plf;
    out.rtf = rtf;
    if should_bracket {
        let selection: SpeedSelection = speed_sel.unwrap_or(SpeedSelection {
            speed_index: 0,
            speed_frac: 0.0,
            part_load_ratio: 1.0,
        });
        let lo = selection.speed_index.min(n - 1);
        let hi = (lo + 1).min(n - 1);
        let frac = selection.speed_frac;
        let eir_blend = stages.stage_eirs[lo] * (1.0 - frac) + stages.stage_eirs[hi] * frac;
        let eir_ft_lo =
            biquadratic(&stages.stage_eir_ft[lo], t_in, input.oat_c).max(EIR_OUTPUT_FLOOR);
        let eir_ft_hi =
            biquadratic(&stages.stage_eir_ft[hi], t_in, input.oat_c).max(EIR_OUTPUT_FLOOR);
        let eir_ft_blend = eir_ft_lo * (1.0 - frac) + eir_ft_hi * frac;
        out.stage_index = if frac > 0.0 { hi } else { lo };
        // Defrost derates both available capacity and power consumption on the
        // same pre-defrost basis; recover pre-defrost q_op so power scales by
        // power_multiplier alone (never capacity_multiplier * power_multiplier).
        let q_op_pre = q_op / capacity_multiplier;
        out.p_compressor_w = (q_op_pre / axis.f_cr) * eir_blend * eir_ft_blend * power_multiplier;
    } else {
        let eir0 = stages.stage_eirs[0];
        let eir_ft0 = biquadratic(&stages.stage_eir_ft[0], t_in, input.oat_c).max(EIR_OUTPUT_FLOOR);
        out.stage_index = 0;
        let q_min_pre_eff = q_min_pre.max(stages.min_plr * q_top_pre);
        out.p_compressor_w = (q_min_pre_eff / axis.f_cr) * eir0 * eir_ft0 * rtf * power_multiplier;
    }
    out.p_defrost_w = defrost.power_base_w * rtf;
    Ok(out)
}

fn stages_cycling_or_bracket_rtf(
    q_op: f64,
    q_min: f64,
    q_top: f64,
    stages: &ResolvedStages,
    _out: &mut OutdoorEval,
    _owner: &str,
) -> crate::Result<(f64, f64, f64)> {
    let (_plr_eval, _plf, rtf, _c) = {
        if q_op >= q_min {
            let plr = (q_op / q_top.max(f64::MIN_POSITIVE)).clamp(0.0, 1.0);
            (plr, 1.0, 1.0, plr)
        } else {
            let c = q_op / q_min;
            let (plf_min, plf_max) = stages.stage_plf_bounds[0];
            let plf = quadratic(&stages.stage_plf[0], c).clamp(plf_min, plf_max);
            let rtf = if plf > 0.0 { (c / plf).min(1.0) } else { 0.0 };
            (c, plf, rtf, c)
        }
    };
    Ok((rtf, _plr_eval, _plf))
}

/// Fan-aware heating coil solve: exact closed form for `Q + F(Q) = D`.
#[must_use]
pub fn heating_coil_capacity_w(demand_w: f64, head_max_capacity_w: f64, fan_power_w: f64) -> f64 {
    if demand_w <= 0.0 || head_max_capacity_w <= 0.0 {
        return 0.0;
    }
    let root = demand_w / (1.0 + fan_power_w / head_max_capacity_w);
    root.min(head_max_capacity_w).max(0.0)
}

/// Steady-state fan power at coil load `q_w` under the linear fan law.
#[must_use]
pub fn linear_fan_power_w(fan_power_w: f64, q_w: f64, head_max_capacity_w: f64) -> f64 {
    if head_max_capacity_w <= 0.0 || q_w <= 0.0 {
        return 0.0;
    }
    let fraction = (q_w / head_max_capacity_w).clamp(0.0, 1.0);
    fan_power_w * fraction
}

/// Fan-aware cooling coil solve: bounded 40-iteration bisection of
/// `Q * SHR_ss(Q) - F(Q) = D`.
///
/// `shr_ss(q_w)` returns the steady-state sensible heat ratio at total coil
/// load `q_w`. The root is clamped to `head_max_capacity_w` when the endpoint
/// cannot meet demand, leaving the residual in unmet demand.
pub fn cooling_coil_capacity_w<F>(
    demand_w: f64,
    head_max_capacity_w: f64,
    fan_power_w: f64,
    mut shr_ss: F,
) -> crate::Result<f64>
where
    F: FnMut(f64) -> crate::Result<f64>,
{
    if demand_w <= 0.0 || head_max_capacity_w <= 0.0 {
        return Ok(0.0);
    }
    let eval_c = |q_w: f64, shr: f64| -> f64 {
        q_w * shr.clamp(0.0, 1.0) - linear_fan_power_w(fan_power_w, q_w, head_max_capacity_w)
    };
    let mut c_lo = eval_c(0.0, shr_ss(0.0)?);
    if c_lo > 0.0 {
        return Ok(0.0);
    }
    let shr_hi = shr_ss(head_max_capacity_w)?;
    let mut c_hi = eval_c(head_max_capacity_w, shr_hi);
    if !c_hi.is_finite() {
        return Err(HaresError::Equipment(
            "non-finite cooling coil endpoint response".to_string(),
        ));
    }
    if demand_w >= c_hi {
        return Ok(head_max_capacity_w);
    }
    let tolerance = (1e-6_f64).max(1e-9 * demand_w);
    let jitter_tolerance_w = 1e-5_f64;
    let mut lo = 0.0;
    let mut hi = head_max_capacity_w;
    let mut root = 0.0;
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        let shr_mid = shr_ss(mid)?;
        let c_mid = eval_c(mid, shr_mid);
        if !c_mid.is_finite() {
            return Err(HaresError::Equipment(
                "non-finite cooling coil response during bisection".to_string(),
            ));
        }
        if c_mid < c_lo - jitter_tolerance_w || c_mid > c_hi + jitter_tolerance_w {
            return Err(HaresError::Equipment(format!(
                "cooling coil sensible response is non-monotonic: C(mid)={c_mid} W \
                 outside bracket [{c_lo}, {c_hi}] W beyond {jitter_tolerance_w} W jitter"
            )));
        }
        root = mid;
        if (c_mid - demand_w).abs() <= tolerance || (hi - lo) <= tolerance {
            break;
        }
        if c_mid < demand_w {
            lo = mid;
            c_lo = c_mid;
        } else {
            hi = mid;
            c_hi = c_mid;
        }
    }
    Ok(root.clamp(0.0, head_max_capacity_w))
}

/// Optional Henderson-Rengarajan steady cycling latent degradation: a lower
/// runtime fraction reduces the latent share, raising the effective SHR.
#[must_use]
pub fn apply_latent_degradation(shr_ss: f64, rtf: f64, gamma: f64) -> f64 {
    let shr_ss = shr_ss.clamp(0.0, 1.0);
    if gamma <= 0.0 || rtf >= 1.0 {
        return shr_ss;
    }
    let rtf = rtf.clamp(0.0, 1.0);
    let latent_fraction = (1.0 - shr_ss) * (1.0 - gamma * (1.0 - rtf)).clamp(0.0, 1.0);
    (1.0 - latent_fraction).clamp(0.0, 1.0)
}

/// Attribute a shared component power `component_w` across heads using
/// `weights`, the per-head `space_fraction` factors, and last-active-head
/// residual attribution.
///
/// Inactive heads (`weights[i] == 0`) receive exact `0.0`; the last canonical
/// head with a positive weight receives the remaining residual where
/// `meter = sum(sf_i * w_i * component_w)`. Real-power residuals are clamped
/// at zero; signed reactive-power residuals retain their sign.
pub fn attribute_shared_component(
    component_w: f64,
    weights: &[f64],
    space_fractions: &[f64],
    out: &mut [f64],
) {
    let n = weights.len().min(out.len());
    for slot in out.iter_mut() {
        *slot = 0.0;
    }
    if component_w == 0.0 || n == 0 {
        return;
    }
    let mut meter = 0.0;
    let mut last_active = None;
    for (index, &weight) in weights.iter().take(n).enumerate() {
        if weight > 0.0 {
            let sf = space_fractions.get(index).copied().unwrap_or(1.0);
            meter += sf * weight * component_w;
            last_active = Some(index);
        }
    }
    let Some(last) = last_active else {
        return;
    };
    let mut prefix = 0.0;
    for index in 0..last {
        let weight = weights[index];
        if weight > 0.0 {
            let sf = space_fractions.get(index).copied().unwrap_or(1.0);
            let share = sf * weight * component_w;
            out[index] = share;
            prefix += share;
        }
    }
    let residual = meter - prefix;
    out[last] = if component_w >= 0.0 {
        residual.max(0.0)
    } else {
        residual
    };
}

/// Crankcase heater power `[W]` under the shared card (single compressor).
#[must_use]
pub fn crankcase_power_w(
    rated_w: f64,
    threshold_c: f64,
    capacity_curve: Option<[f64; 3]>,
    outdoor_temp_c: f64,
    rtf: f64,
) -> f64 {
    if !rated_w.is_finite()
        || rated_w <= 0.0
        || !outdoor_temp_c.is_finite()
        || threshold_c.is_nan()
        || outdoor_temp_c >= threshold_c
    {
        return 0.0;
    }
    let curve_factor = match capacity_curve {
        Some([c0, c1, c2]) => {
            (c0 + c1 * outdoor_temp_c + c2 * outdoor_temp_c * outdoor_temp_c).max(0.0)
        }
        None => 1.0,
    };
    rated_w * curve_factor * (1.0 - rtf.clamp(0.0, 1.0))
}

/// Condensate pan heater power `[W]` before resistive voltage scaling.
#[must_use]
pub fn pan_heater_power_w(rated_w: f64, threshold_c: f64, outdoor_temp_c: f64) -> f64 {
    if !rated_w.is_finite()
        || rated_w <= 0.0
        || !outdoor_temp_c.is_finite()
        || outdoor_temp_c >= threshold_c
    {
        return 0.0;
    }
    rated_w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hvac::multi_head::config::CombinationRatioCurveConfig;

    #[test]
    fn vrf_plr_cycling_matches_the_locked_witnesses() {
        let curve = [0.85, 0.15, 0.0];
        let (_, plf125, rtf125, c125) = vrf_plr_cycling(0.125, 0.25, curve);
        assert_eq!(c125, 0.5);
        assert!((plf125 - 0.925).abs() < 1e-12, "{plf125}");
        assert!((rtf125 - 0.540_540_540_541).abs() < 1e-12, "{rtf125}");
        let (_, plf10, rtf10, c10) = vrf_plr_cycling(0.10, 0.25, curve);
        assert_eq!(c10, 0.4);
        assert!((plf10 - 0.91).abs() < 1e-12, "{plf10}");
        assert!((rtf10 - 0.439_560_439_560).abs() < 1e-12, "{rtf10}");
    }

    #[test]
    fn doatovrf_low_cooling_eirfplr_witness() {
        let coeffs = [0.462_812_3, -1.040_240_6, 2.174_909_97, -0.597_481_7];
        let value = cubic(&coeffs, 0.25);
        assert!(
            (value - 0.329_348_371_563).abs() < 1e-9,
            "EIRFPLR(0.25) = {value}"
        );
    }

    #[test]
    fn combination_ratio_presets_match_witnesses_and_limits() {
        let cooling = CombinationRatioCurveConfig::cooling_preset();
        let mut warnings = Vec::new();
        let cooling_factor =
            combination_ratio_factor(1.3, Some(&cooling), "unit", "cooling", &mut warnings)
                .expect("cooling preset evaluates");
        assert!(
            (cooling_factor - 1.114_583_5).abs() < 1e-7,
            "{cooling_factor}"
        );
        let heating = CombinationRatioCurveConfig::heating_preset();
        let heating_factor =
            combination_ratio_factor(1.3, Some(&heating), "unit", "heating", &mut warnings)
                .expect("heating preset evaluates");
        assert!(
            (heating_factor - 1.011_898).abs() < 1e-6,
            "{heating_factor}"
        );
        assert!(warnings.is_empty());

        // No universal 1.2 cap: a custom curve may output above 1.2.
        let custom = CombinationRatioCurveConfig {
            coeffs: [1.5, 0.0, 0.0, 0.0],
            input_min: 1.0,
            input_max: 1.5,
            output_min: None,
            output_max: Some(1.5),
        };
        let f = combination_ratio_factor(1.4, Some(&custom), "unit", "cooling", &mut warnings)
            .expect("custom curve evaluates");
        assert_eq!(f, 1.5);

        // Raustad lower clamp and sub-unity diagnostic warning.
        let sub_unity = CombinationRatioCurveConfig {
            coeffs: [0.4, 0.0, 0.0, 0.0],
            input_min: 0.5,
            input_max: 1.5,
            output_min: None,
            output_max: Some(1.2),
        };
        let mut sub_warnings = Vec::new();
        let f =
            combination_ratio_factor(1.3, Some(&sub_unity), "unit", "cooling", &mut sub_warnings)
                .expect("sub-unity curve evaluates to the floor");
        assert_eq!(f, 1.0);
        assert_eq!(
            sub_warnings.len(),
            1,
            "one bounded diagnostic warning: {sub_warnings:?}"
        );

        // Domain miss fails closed.
        let err = combination_ratio_factor(1.6, Some(&cooling), "unit", "cooling", &mut warnings)
            .expect_err("domain miss fails closed");
        assert!(err.to_string().contains("input domain"), "{err}");
    }

    #[test]
    fn fan_aware_heating_root_and_cooling_bisection_find_the_root() {
        let rate = 300.0;
        let max = 3000.0;
        let demand = 2400.0;
        let q = heating_coil_capacity_w(demand, max, rate);
        assert!((q + linear_fan_power_w(rate, q, max) - demand).abs() < 1e-12);

        let shr = 0.8;
        let demand_cool = 1600.0;
        let q = cooling_coil_capacity_w(demand_cool, max, rate, |_| Ok(shr))
            .expect("constant SHR cooling solve converges");
        assert!((q * shr - linear_fan_power_w(rate, q, max) - demand_cool).abs() < 2e-6);

        // Endpoint clamp leaves the residual in unmet demand.
        let q_max = cooling_coil_capacity_w(10_000.0, max, rate, |_| Ok(shr))
            .expect("endpoint clamp resolves");
        assert_eq!(q_max, max);
    }

    #[test]
    fn cooling_bisection_tolerates_small_solver_jitter_and_rejects_non_monotonic() {
        // A 5e-6 W jitter around the monotonic response is inside the
        // documented 1e-5 W tolerance and still converges to the root.
        let shr = |q: f64| -> crate::Result<f64> {
            let base = 0.8;
            let jitter = (5e-6 / q.max(1.0))
                * if (q * 1e-3).floor() as i64 % 2 == 0 {
                    1.0
                } else {
                    -1.0
                };
            Ok(base + jitter)
        };
        let q =
            cooling_coil_capacity_w(1600.0, 3000.0, 300.0, shr).expect("small jitter is tolerated");
        assert!((q * 0.8 - 0.1 * q - 1600.0).abs() < 1e-3, "{q}");

        // A large non-monotonic response fails closed with the named error.
        let q_hi = 3000.0_f64;
        let call = || {
            let non_monotonic = |q: f64| -> crate::Result<f64> {
                if q > 1000.0 && q < 2000.0 {
                    Ok(0.0)
                } else {
                    Ok(0.8)
                }
            };
            cooling_coil_capacity_w(1600.0, q_hi, 300.0, non_monotonic)
        };
        let err = call().expect_err("large non-monotonic response fails closed");
        assert!(err.to_string().contains("non-monotonic"), "{err}");
    }

    #[test]
    fn residual_attribution_is_exact_and_inactive_tail_is_zero() {
        let weights = [0.5, 0.3, 0.2, 0.0];
        let sf = [1.0, 1.0, 1.0, 1.0];
        let mut out = [0.0; 4];
        attribute_shared_component(1234.567, &weights, &sf, &mut out);
        assert_eq!(out[3], 0.0);
        let sum: f64 = out.iter().sum();
        assert!((sum - 1234.567).abs() <= 1e-12, "{out:?}");
        // Non-unity space_fraction metering: total equals summed sf weights.
        let sf = [0.5, 0.5, 1.0, 1.0];
        attribute_shared_component(1000.0, &weights, &sf, &mut out);
        assert_eq!(out[3], 0.0);
        assert!((out.iter().sum::<f64>() - 600.0).abs() <= 1e-12, "{out:?}");
    }
}
