//! Typed HVAC performance-curve configuration.
//!
//! This module owns the schema the DX cooling and heat-pump configs accept
//! (`HvacCurveSetConfig` and its parts), the exact analytical positivity
//! validation over the declared operating domain, and the resolved runtime
//! representation the equipment init consumes. Validation runs once at
//! equipment initialization: the timestep path reads the resolved slices and
//! allocates nothing.

use hares_physics::biquadratic::{biquadratic, cubic, quadratic};
use hares_types::{HaresError, Warning};
use serde::{Deserialize, Serialize};

use super::core_config::{curve_text, typed_value};
use super::hvac_core::HvacEquipmentType;
use crate::EquipmentConfig;

/// The legacy flat coefficient keys a typed curve set is mutually exclusive
/// with. A blank or whitespace-only string still counts as a declaration.
const LEGACY_CURVE_KEYS: [&str; 5] = [
    "capacity_biquadratic_coeffs",
    "eir_biquadratic_coeffs",
    "eir_plr_coefficients",
    "cap_ff_coeffs",
    "eir_ff_coeffs",
];

/// Load the optional typed curve set from an equipment config's typed
/// payload. `None` when the key is absent or explicitly null.
pub(super) fn load_curve_set(
    config: &EquipmentConfig,
) -> crate::Result<Option<HvacCurveSetConfig>> {
    let Some(value) = typed_value(config, "curves") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let curves = serde_json::from_value(value.clone())
        .map_err(|err| HaresError::Equipment(format!("curves: {err}")))?;
    Ok(Some(curves))
}

/// Fail closed when a config declares a typed curve set beside any legacy
/// coefficient key, or a `plf_fplr` curve beside an explicit `plf_cd`.
///
/// The legacy check reads the raw and typed payloads alike and counts blank
/// or whitespace-only strings, so it must run before `load_triple_curves`
/// trims them to `None`.
pub(super) fn reject_curve_conflicts(
    config: &EquipmentConfig,
    curves: &HvacCurveSetConfig,
) -> crate::Result<()> {
    let mut conflicts: Vec<&str> = LEGACY_CURVE_KEYS
        .into_iter()
        .filter(|key| curve_text(config, key).is_some())
        .collect();
    if curve_text(config, "biquadratic_coeffs").is_some() {
        conflicts.push("biquadratic_coeffs");
    }
    if !conflicts.is_empty() {
        return Err(HaresError::Equipment(format!(
            "curves is mutually exclusive with the legacy curve field(s): {}",
            conflicts.join(", ")
        )));
    }
    let declares_plf = curves.stages.iter().any(|stage| stage.plf_fplr.is_some());
    if declares_plf && typed_value(config, "plf_cd").is_some_and(|value| !value.is_null()) {
        return Err(HaresError::Equipment(
            "curves plf_fplr is mutually exclusive with an explicit plf_cd".to_string(),
        ));
    }
    Ok(())
}

/// A closed interval with `lo <= hi`.
type Interval = (f64, f64);

/// The largest dimensionless Hessian determinant (after scaling) still
/// treated as near-singular. Below this the interior stationary point cannot
/// be trusted without cancellation, so a strictly positive-definite bowl
/// fails closed instead.
const NEAR_SINGULAR_DET: f64 = 1e-12;

/// The flow-fraction interval validated when no explicit bounds are declared.
const DEFAULT_FF_VALIDATION_INTERVAL: Interval = (0.5, 1.5);

/// The dimensionless rated-point deviation above which a normalization
/// warning fires (EnergyPlus `CurveManager.cc` 10 % convention).
const RATED_NORMALIZATION_TOLERANCE: f64 = 0.10;

/// The dimensionless PLF(1.0) deviation above which a normalization warning
/// fires.
const PLF_NORMALIZATION_TOLERANCE: f64 = 0.05;

/// The typed performance-curve set a DX cooling or heat-pump config accepts.
///
/// `stages` is required and non-empty. A single entry broadcasts across every
/// effective stage; otherwise its length must equal the equipment's stage
/// count. The optional `bounds` define the validated operating domain, and the
/// optional `rated_point` overrides the mode's rated anchor for validation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacCurveSetConfig {
    /// Required, non-empty. One entry broadcasts across all effective stages;
    /// otherwise length must equal the effective stage count.
    pub stages: Vec<HvacStageCurvesConfig>,
    /// Declared temperature and flow/part-load bounds. Each axis is paired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<HvacCurveBoundsConfig>,
    /// Rated anchor used by the positivity and normalization checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rated_point: Option<HvacCurveRatingPointConfig>,
}

/// One stage's performance curves. `capacity_ft`/`eir_ft` are paired, as are
/// `capacity_ff`/`eir_ff`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacStageCurvesConfig {
    /// Capacity as a function of temperature `[a, b, c, d, e, f]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_ft: Option<[f64; 6]>,
    /// EIR as a function of temperature, the EIR twin of `capacity_ft`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_ft: Option<[f64; 6]>,
    /// Capacity as a function of flow fraction `[a, b, c]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_ff: Option<[f64; 3]>,
    /// EIR as a function of flow fraction, the EIR twin of `capacity_ff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eir_ff: Option<[f64; 3]>,
    /// Part-load factor as a function of part-load ratio `[a, b, c]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_fplr: Option<[f64; 3]>,
    /// Per-stage flow-fraction and part-load bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<HvacStageCurveBoundsConfig>,
}

/// Declared temperature and dimensionless bounds for a curve set. Each axis
/// is paired: both endpoints `Some` or both `None`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacCurveBoundsConfig {
    /// Indoor entering-air temperature lower bound (C) (cooling WB or heating
    /// DB). Axis-paired with `x1_max_c`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x1_min_c: Option<f64>,
    /// Indoor entering-air temperature upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x1_max_c: Option<f64>,
    /// Outdoor/source temperature lower bound (C) (air DB or entering water).
    /// Axis-paired with `x2_max_c`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x2_min_c: Option<f64>,
    /// Outdoor/source temperature upper bound (C).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x2_max_c: Option<f64>,
    /// Dimensionless flow-fraction lower bound. Paired with `ff_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_min: Option<f64>,
    /// Dimensionless flow-fraction upper bound. Paired with `ff_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_max: Option<f64>,
    /// Dimensionless part-load-factor lower clamp. Paired with `plf_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    /// Dimensionless part-load-factor upper clamp. Paired with `plf_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_max: Option<f64>,
}

/// Per-stage flow-fraction and part-load bounds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacStageCurveBoundsConfig {
    /// Dimensionless flow-fraction lower bound. Paired with `ff_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_min: Option<f64>,
    /// Dimensionless flow-fraction upper bound. Paired with `ff_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ff_max: Option<f64>,
    /// Dimensionless part-load-factor lower clamp. Paired with `plf_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_min: Option<f64>,
    /// Dimensionless part-load-factor upper clamp. Paired with `plf_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_max: Option<f64>,
}

/// The rated operating anchor used by the positivity and normalization checks.
#[derive(Clone, Debug, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HvacCurveRatingPointConfig {
    /// Indoor entering-air temperature at rated conditions (C).
    pub x1_c: f64,
    /// Outdoor/source temperature at rated conditions (C).
    pub x2_c: f64,
}

/// The physical operating mode a curve set is validated against: it selects
/// both the fallback operating envelope and the rated anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HvacCurveMode {
    CoolingAir,
    HeatingAir,
    CoolingWater,
    HeatingWater,
}

impl HvacCurveMode {
    /// The mode an equipment type validates against, or `None` for equipment
    /// that carries no DX performance curves.
    pub(super) fn from_equipment_type(equipment_type: HvacEquipmentType) -> Option<Self> {
        match equipment_type {
            HvacEquipmentType::AcCooler
            | HvacEquipmentType::AshpHeatPumpCooling
            | HvacEquipmentType::MiniSplitCool => Some(Self::CoolingAir),
            HvacEquipmentType::AshpHeatPumpOnly
            | HvacEquipmentType::AshpHeatPumpAux
            | HvacEquipmentType::MiniSplitHeat => Some(Self::HeatingAir),
            HvacEquipmentType::GshpHeatPumpCooling | HvacEquipmentType::WshpHeatPumpCooling => {
                Some(Self::CoolingWater)
            }
            HvacEquipmentType::GshpHeatPumpHeating | HvacEquipmentType::WshpHeatPumpHeating => {
                Some(Self::HeatingWater)
            }
            HvacEquipmentType::GasFurnace
            | HvacEquipmentType::ElectricFurnace
            | HvacEquipmentType::Baseboard
            | HvacEquipmentType::Boiler
            | HvacEquipmentType::Other => None,
        }
    }

    /// The fallback operating envelope `(x1, x2)` used when the config
    /// declares no temperature bounds.
    fn envelope(self) -> (Interval, Interval) {
        match self {
            // Cutler et al. 2013 residential DX cooling envelope.
            Self::CoolingAir => ((13.88, 23.88), (18.33, 51.66)),
            Self::HeatingAir => ((15.0, 27.0), (-20.0, 20.0)),
            Self::CoolingWater => ((13.88, 23.88), (5.0, 35.0)),
            Self::HeatingWater => ((15.0, 27.0), (0.0, 30.0)),
        }
    }

    /// The rated anchor `(x1, x2)` used when the config declares none.
    fn rated_point(self) -> (f64, f64) {
        match self {
            // AHRI A_full: 67 F WB, 95 F DB.
            Self::CoolingAir => (19.444_444_444_444_443, 35.0),
            // AHRI H1: 70 F DB, 47 F DB.
            Self::HeatingAir => (21.111_111_111_111_11, 8.333_333_333_333_334),
            // HARES water-source cooling and heating anchors.
            Self::CoolingWater => (19.4, 15.0),
            Self::HeatingWater => (21.1, 10.0),
        }
    }

    /// Whether the mode's source is water rather than outdoor air. Water-source
    /// equipment's rated-point normalization warning fires only when the config
    /// declares `rated_point` explicitly.
    fn is_water_source(self) -> bool {
        matches!(self, Self::CoolingWater | Self::HeatingWater)
    }
}

/// The parent flat curve bounds the config declared beside the typed curve
/// set, plus the runtime-effective FF/PLF bounds after the flat fields and
/// built-in defaults resolve.
pub(super) struct CurveParentBounds {
    pub x1_min: Option<f64>,
    pub x1_max: Option<f64>,
    pub x2_min: Option<f64>,
    pub x2_max: Option<f64>,
    pub ff_min: Option<f64>,
    pub ff_max: Option<f64>,
    pub plf_min: Option<f64>,
    pub plf_max: Option<f64>,
    /// Runtime-effective temperature bounds after one-sided flat fields and
    /// built-in defaults resolve.
    pub effective_x1: Interval,
    pub effective_x2: Interval,
    /// Runtime-effective flow-fraction bounds after the flat fields and
    /// built-in defaults resolve.
    pub effective_ff: Interval,
    /// Runtime-effective part-load bounds after the flat fields and built-in
    /// defaults resolve.
    pub effective_plf: Interval,
}

impl CurveParentBounds {
    /// The effective x1 interval when either flat endpoint was declared.
    fn x1_pair(&self) -> Option<Interval> {
        (self.x1_min.is_some() || self.x1_max.is_some()).then_some(self.effective_x1)
    }

    /// The effective x2 interval when either flat endpoint was declared.
    fn x2_pair(&self) -> Option<Interval> {
        (self.x2_min.is_some() || self.x2_max.is_some()).then_some(self.effective_x2)
    }

    /// The effective flow-fraction interval when either flat endpoint was
    /// declared. The default validation envelope keeps a built-in infinite
    /// upper endpoint out of the usual validation domain.
    fn ff_pair(&self) -> Option<Interval> {
        (self.ff_min.is_some() || self.ff_max.is_some()).then_some(self.effective_ff)
    }
}

/// The validated curve set reduced to the runtime representation the
/// equipment init consumes. `None` marks a family the config did not declare,
/// leaving the caller's existing value in place.
#[derive(Debug)]
pub(super) struct ResolvedCurveSet {
    /// Interleaved temperature curves `[cap_0, eir_0, cap_1, eir_1, ...]`.
    pub biquadratic_coeffs: Option<Vec<[f64; 6]>>,
    pub cap_ff_coeffs: Option<Vec<[f64; 3]>>,
    pub eir_ff_coeffs: Option<Vec<[f64; 3]>>,
    pub eir_plr_coefficients: Option<Vec<[f64; 3]>>,
    /// Declared temperature bounds, overriding the parent flat fields.
    pub x1_bounds: Option<Interval>,
    pub x2_bounds: Option<Interval>,
    /// Declared global flow-fraction bounds, overriding the parent flat fields.
    pub ff_bounds: Option<Interval>,
    /// Declared global part-load bounds, overriding the parent flat fields.
    pub plf_bounds: Option<Interval>,
    /// Per-stage flow-fraction bounds when any stage declares them. The
    /// vector's length matches the effective stage count; a single declared
    /// stage is copied across every entry.
    pub stage_ff_bounds: Option<Vec<Interval>>,
    /// Per-stage part-load bounds when any stage declares them.
    pub stage_plf_bounds: Option<Vec<Interval>>,
    /// Bounded non-fatal warnings the caller drains through the equipment's
    /// `drain_warnings`.
    pub warnings: Vec<Warning>,
}

/// Structural validation of the curve set against the equipment's effective
/// stage count. Runs before any physical validation.
fn validate_structure(curves: &HvacCurveSetConfig, n_stages: usize) -> crate::Result<()> {
    if curves.stages.is_empty() {
        return Err(HaresError::Equipment(
            "curves.stages must not be empty".to_string(),
        ));
    }
    if curves.stages.len() != 1 && curves.stages.len() != n_stages {
        return Err(HaresError::Equipment(format!(
            "curves.stages has {} entries but the equipment has {n_stages} stage(s); \
             provide one entry to broadcast across all stages or one per stage",
            curves.stages.len()
        )));
    }
    if let Some(bounds) = &curves.bounds {
        validate_bounds_axes("curves.bounds", bounds)?;
    }
    for (index, stage) in curves.stages.iter().enumerate() {
        if stage.capacity_ft.is_some() != stage.eir_ft.is_some() {
            return Err(HaresError::Equipment(format!(
                "curves.stages[{index}] must supply capacity_ft and eir_ft together"
            )));
        }
        if stage.capacity_ff.is_some() != stage.eir_ff.is_some() {
            return Err(HaresError::Equipment(format!(
                "curves.stages[{index}] must supply capacity_ff and eir_ff together"
            )));
        }
        if let Some(bounds) = &stage.bounds {
            validate_stage_bounds(&format!("curves.stages[{index}].bounds"), bounds)?;
        }
    }
    // Multi-stage sets must declare each family on every stage or on none:
    // a partial family would leave later stages reading a curve that was
    // never declared.
    if curves.stages.len() > 1 {
        for (family, present) in [
            (
                "capacity_ft/eir_ft",
                curves
                    .stages
                    .iter()
                    .map(|stage| stage.capacity_ft.is_some())
                    .collect::<Vec<_>>(),
            ),
            (
                "capacity_ff/eir_ff",
                curves
                    .stages
                    .iter()
                    .map(|stage| stage.capacity_ff.is_some())
                    .collect::<Vec<_>>(),
            ),
            (
                "plf_fplr",
                curves
                    .stages
                    .iter()
                    .map(|stage| stage.plf_fplr.is_some())
                    .collect::<Vec<_>>(),
            ),
        ] {
            let any = present.iter().any(|&declared| declared);
            let all = present.iter().all(|&declared| declared);
            if any && !all {
                return Err(HaresError::Equipment(format!(
                    "curves: the {family} family must be declared on every stage or none"
                )));
            }
        }
    }
    let all_none = curves.stages.iter().all(|stage| {
        stage.capacity_ft.is_none()
            && stage.eir_ft.is_none()
            && stage.capacity_ff.is_none()
            && stage.eir_ff.is_none()
            && stage.plf_fplr.is_none()
            && stage.bounds.is_none()
    });
    if all_none && curves.bounds.is_none() {
        return Err(HaresError::Equipment(
            "curves declares no curves and no bounds".to_string(),
        ));
    }
    if let Some(rated) = &curves.rated_point
        && (!rated.x1_c.is_finite() || !rated.x2_c.is_finite())
    {
        return Err(HaresError::Equipment(
            "curves.rated_point must be finite".to_string(),
        ));
    }
    Ok(())
}

/// Validate a curve-set bounds block: each axis paired, at least one set.
fn validate_bounds_axes(owner: &str, bounds: &HvacCurveBoundsConfig) -> crate::Result<()> {
    let axes: [(&str, Option<f64>, Option<f64>); 4] = [
        ("x1_min_c/x1_max_c", bounds.x1_min_c, bounds.x1_max_c),
        ("x2_min_c/x2_max_c", bounds.x2_min_c, bounds.x2_max_c),
        ("ff_min/ff_max", bounds.ff_min, bounds.ff_max),
        ("plf_min/plf_max", bounds.plf_min, bounds.plf_max),
    ];
    for (axis, lo, hi) in axes {
        if lo.is_some() != hi.is_some() {
            return Err(HaresError::Equipment(format!(
                "{owner}: the {axis} axis must set both bounds or neither"
            )));
        }
    }
    let any = bounds.x1_min_c.is_some()
        || bounds.x2_min_c.is_some()
        || bounds.ff_min.is_some()
        || bounds.plf_min.is_some();
    if !any {
        return Err(HaresError::Equipment(format!(
            "{owner} sets no bound; omit it instead of declaring an empty block"
        )));
    }
    Ok(())
}

/// Validate a per-stage bounds block: each axis paired, at least one set.
fn validate_stage_bounds(owner: &str, bounds: &HvacStageCurveBoundsConfig) -> crate::Result<()> {
    for (axis, lo, hi) in [
        ("ff_min/ff_max", bounds.ff_min, bounds.ff_max),
        ("plf_min/plf_max", bounds.plf_min, bounds.plf_max),
    ] {
        if lo.is_some() != hi.is_some() {
            return Err(HaresError::Equipment(format!(
                "{owner}: the {axis} axis must set both bounds or neither"
            )));
        }
    }
    if bounds.ff_min.is_none() && bounds.plf_min.is_none() {
        return Err(HaresError::Equipment(format!(
            "{owner} sets no bound; omit it instead of declaring an empty block"
        )));
    }
    Ok(())
}

fn pair(min: Option<f64>, max: Option<f64>) -> Option<Interval> {
    match (min, max) {
        (Some(lo), Some(hi)) => Some((lo, hi)),
        _ => None,
    }
}

/// The exact global minimum of a biquadratic over a closed rectangle.
///
/// Evaluates at most nine candidate points: the four corners, the four edge
/// stationary points, and the interior stationary point when the scaled
/// Hessian is well conditioned. A strictly positive-definite Hessian whose
/// scaled determinant falls inside `(0, NEAR_SINGULAR_DET]` fails closed,
/// because its interior minimum cannot be evaluated without cancellation.
fn biquadratic_minimum(
    coeffs: [f64; 6],
    x1: Interval,
    x2: Interval,
) -> crate::Result<(f64, f64, f64)> {
    for (name, value) in [
        ("a", coeffs[0]),
        ("b", coeffs[1]),
        ("c", coeffs[2]),
        ("d", coeffs[3]),
        ("e", coeffs[4]),
        ("f", coeffs[5]),
    ] {
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve coefficient {name} must be finite, got {value}"
            )));
        }
    }
    check_interval("x1", x1)?;
    check_interval("x2", x2)?;
    let [_, b, c, d, e, f] = coeffs;

    let mut points: Vec<(f64, f64)> = Vec::with_capacity(9);
    points.push((x1.0, x2.0));
    points.push((x1.0, x2.1));
    points.push((x1.1, x2.0));
    points.push((x1.1, x2.1));
    for &x1v in &[x1.0, x1.1] {
        if e != 0.0 {
            // Divide before multiplying by two: `2 * e` can overflow even
            // when the stationary coordinate and polynomial are finite.
            let x2s = -(d + f * x1v) / e / 2.0;
            if !x2s.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "curve edge stationary coordinate x2 is non-finite at x1={x1v}"
                )));
            }
            if x2.0 < x2s && x2s < x2.1 {
                points.push((x1v, x2s));
            }
        }
    }
    for &x2v in &[x2.0, x2.1] {
        if c != 0.0 {
            let x1s = -(b + f * x2v) / c / 2.0;
            if !x1s.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "curve edge stationary coordinate x1 is non-finite at x2={x2v}"
                )));
            }
            if x1.0 < x1s && x1s < x1.1 {
                points.push((x1s, x2v));
            }
        }
    }
    let twice_c = 2.0 * c;
    let twice_e = 2.0 * e;
    let scale = twice_c.abs().max(twice_e.abs()).max(f.abs());
    if scale != 0.0 {
        // Keep the ordinary calculation unchanged. Only when doubling a
        // finite coefficient overflows, normalize by a finite coefficient
        // magnitude first and then by the largest normalized Hessian entry.
        // The fallback is algebraically identical to division by `scale`.
        let (h11, h22, h12, r1, r2) = if scale.is_finite() {
            (
                twice_c / scale,
                twice_e / scale,
                f / scale,
                -b / scale,
                -d / scale,
            )
        } else {
            let coefficient_scale = c.abs().max(e.abs()).max(f.abs());
            let mut h11 = 2.0 * (c / coefficient_scale);
            let mut h22 = 2.0 * (e / coefficient_scale);
            let mut h12 = f / coefficient_scale;
            let normalized_scale = h11.abs().max(h22.abs()).max(h12.abs());
            h11 /= normalized_scale;
            h22 /= normalized_scale;
            h12 /= normalized_scale;
            (
                h11,
                h22,
                h12,
                -b / coefficient_scale / normalized_scale,
                -d / coefficient_scale / normalized_scale,
            )
        };
        let det_s = h11 * h22 - h12 * h12;
        if det_s.abs() > NEAR_SINGULAR_DET {
            let x1s = (r1 * h22 - r2 * h12) / det_s;
            let x2s = (h11 * r2 - h12 * r1) / det_s;
            if !x1s.is_finite() || !x2s.is_finite() {
                return Err(HaresError::Equipment(
                    "curve interior stationary coordinate is non-finite".to_string(),
                ));
            }
            if x1.0 < x1s && x1s < x1.1 && x2.0 < x2s && x2s < x2.1 {
                points.push((x1s, x2s));
            }
        } else if det_s != 0.0 && c > 0.0 && e > 0.0 && det_s > 0.0 {
            return Err(HaresError::Equipment(format!(
                "curve has an ill-conditioned positive-definite stationary point \
                 (scaled Hessian determinant {det_s}); its interior minimum cannot \
                 be validated without cancellation"
            )));
        }
    }

    let mut best = (f64::INFINITY, 0.0, 0.0);
    for (x1v, x2v) in points {
        let value = biquadratic(&coeffs, x1v, x2v);
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve evaluated to a non-finite value at ({x1v}, {x2v})"
            )));
        }
        if value < best.0 {
            best = (value, x1v, x2v);
        }
    }
    Ok(best)
}

/// The exact global minimum of a quadratic over a closed interval, evaluating
/// at most three points: the two endpoints and the interior vertex.
fn quadratic_minimum(coeffs: [f64; 3], u: Interval) -> crate::Result<f64> {
    for (name, value) in [("a", coeffs[0]), ("b", coeffs[1]), ("c", coeffs[2])] {
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve coefficient {name} must be finite, got {value}"
            )));
        }
    }
    check_interval("flow fraction", u)?;
    let [_, b, c] = coeffs;
    let mut points = vec![u.0, u.1];
    if c != 0.0 {
        let vertex = -b / c / 2.0;
        if !vertex.is_finite() {
            return Err(HaresError::Equipment(
                "quadratic vertex coordinate is non-finite".to_string(),
            ));
        }
        if u.0 < vertex && vertex < u.1 {
            points.push(vertex);
        }
    }
    let mut best = f64::INFINITY;
    for point in points {
        let value = quadratic(&coeffs, point);
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve evaluated to a non-finite value at {point}"
            )));
        }
        best = best.min(value);
    }
    Ok(best)
}

/// The exact minimum and maximum of a cubic over a closed interval, with the
/// witness abscissa of each.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CubicExtrema {
    /// Global minimum value over the domain.
    pub minimum: f64,
    /// Abscissa where the global minimum is reached.
    pub minimum_x: f64,
    /// Global maximum value over the domain.
    pub maximum: f64,
    /// Abscissa where the global maximum is reached.
    pub maximum_x: f64,
}

/// The exact global extrema of a cubic over a closed interval, evaluating the
/// two endpoints plus every interior real root of its derivative
/// `3*c3*x^2 + 2*c2*x + c1 = 0` that lies inside `u`.
///
/// Non-finite coefficients, invalid intervals, non-finite stationary
/// coordinates, and non-finite evaluations fail closed.
pub fn cubic_extrema(coeffs: [f64; 4], u: (f64, f64)) -> crate::Result<CubicExtrema> {
    for (name, value) in [
        ("a", coeffs[0]),
        ("b", coeffs[1]),
        ("c", coeffs[2]),
        ("d", coeffs[3]),
    ] {
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve coefficient {name} must be finite, got {value}"
            )));
        }
    }
    check_interval("cubic", u)?;
    let [_, c1, c2, c3] = coeffs;

    let mut points = [0.0_f64; 4];
    points[0] = u.0;
    points[1] = u.1;
    let mut point_count = 2;

    // Scale the derivative coefficients before multiplying by 2 or 3 so a
    // finite coefficient near the float limit cannot overflow to infinity.
    let scale = c1.abs().max(c2.abs()).max(c3.abs());
    if scale != 0.0 {
        let a = 3.0 * (c3 / scale);
        let b = 2.0 * (c2 / scale);
        let d = c1 / scale;
        let mut roots = [0.0_f64; 2];
        let mut root_count = 0usize;
        if a == 0.0 {
            if b != 0.0 {
                let root = -d / b;
                if !root.is_finite() {
                    return Err(HaresError::Equipment(
                        "cubic stationary coordinate is non-finite".to_string(),
                    ));
                }
                roots[0] = root;
                root_count = 1;
            }
        } else {
            let discriminant = b * b - 4.0 * a * d;
            if discriminant == 0.0 {
                let root = -b / (2.0 * a);
                if !root.is_finite() {
                    return Err(HaresError::Equipment(
                        "cubic stationary coordinate is non-finite".to_string(),
                    ));
                }
                roots[0] = root;
                root_count = 1;
            } else if discriminant > 0.0 {
                let sqrt_d = discriminant.sqrt();
                let q = -0.5 * (b + if b >= 0.0 { sqrt_d } else { -sqrt_d });
                let root_a = q / a;
                let root_b = d / q;
                if !root_a.is_finite() || !root_b.is_finite() {
                    return Err(HaresError::Equipment(
                        "cubic stationary coordinate is non-finite".to_string(),
                    ));
                }
                roots[0] = root_a;
                roots[1] = root_b;
                root_count = 2;
            }
        }
        for root in &roots[..root_count] {
            if u.0 < *root && *root < u.1 {
                points[point_count] = *root;
                point_count += 1;
            }
        }
    }

    let mut minimum = (f64::INFINITY, 0.0);
    let mut maximum = (f64::NEG_INFINITY, 0.0);
    for &x in &points[..point_count] {
        let value = cubic(&coeffs, x);
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "curve evaluated to a non-finite value at {x}"
            )));
        }
        if value < minimum.0 {
            minimum = (value, x);
        }
        if value > maximum.0 {
            maximum = (value, x);
        }
    }
    Ok(CubicExtrema {
        minimum: minimum.0,
        minimum_x: minimum.1,
        maximum: maximum.0,
        maximum_x: maximum.1,
    })
}

fn check_interval(owner: &str, interval: Interval) -> crate::Result<()> {
    if !interval.0.is_finite() || !interval.1.is_finite() || interval.0 > interval.1 {
        return Err(HaresError::Equipment(format!(
            "{owner} interval must be finite with lo <= hi, got ({}, {})",
            interval.0, interval.1
        )));
    }
    Ok(())
}

/// Intersect a physical envelope with an explicit parent interval, falling
/// back to the parent interval when the two are disjoint.
fn intersect(envelope: Interval, parent: Option<Interval>) -> Interval {
    match parent {
        Some(parent) => {
            let lo = envelope.0.max(parent.0);
            let hi = envelope.1.min(parent.1);
            if lo <= hi { (lo, hi) } else { parent }
        }
        None => envelope,
    }
}

/// Resolve and validate a typed curve set for `equipment_name`.
///
/// `n_stages` is the equipment's effective stage count; a single declared
/// stage broadcasts across it. `parent` carries the config's flat bounds and
/// the runtime-effective FF/PLF bounds for precedence and warning purposes.
pub(super) fn resolve_curve_set(
    curves: &HvacCurveSetConfig,
    mode: HvacCurveMode,
    n_stages: usize,
    parent: &CurveParentBounds,
    equipment_name: &str,
) -> crate::Result<ResolvedCurveSet> {
    validate_structure(curves, n_stages)?;

    let mut warnings = Vec::new();
    let (envelope_x1, envelope_x2) = mode.envelope();
    let declared_x1 = pair(
        curves.bounds.as_ref().and_then(|b| b.x1_min_c),
        curves.bounds.as_ref().and_then(|b| b.x1_max_c),
    );
    let declared_x2 = pair(
        curves.bounds.as_ref().and_then(|b| b.x2_min_c),
        curves.bounds.as_ref().and_then(|b| b.x2_max_c),
    );
    let declared_ff = pair(
        curves.bounds.as_ref().and_then(|b| b.ff_min),
        curves.bounds.as_ref().and_then(|b| b.ff_max),
    );
    let declared_plf = pair(
        curves.bounds.as_ref().and_then(|b| b.plf_min),
        curves.bounds.as_ref().and_then(|b| b.plf_max),
    );
    if let Some(bounds) = declared_x1 {
        check_interval("curves.bounds.x1", bounds)?;
    }
    if let Some(bounds) = declared_x2 {
        check_interval("curves.bounds.x2", bounds)?;
    }
    if let Some(bounds) = declared_ff {
        validate_ff_bounds("curves.bounds", bounds)?;
    }
    warn_on_disagreement(curves, parent, equipment_name, &mut warnings);

    let domain_x1 = declared_x1.unwrap_or_else(|| intersect(envelope_x1, parent.x1_pair()));
    let domain_x2 = declared_x2.unwrap_or_else(|| intersect(envelope_x2, parent.x2_pair()));
    let global_ff = declared_ff.unwrap_or(parent.effective_ff);
    let global_plf = declared_plf.unwrap_or(parent.effective_plf);
    if let Some(bounds) = declared_plf {
        validate_plf_bounds(equipment_name, bounds)?;
    }

    // A single declared stage broadcasts across every effective stage.
    let expanded: Vec<&HvacStageCurvesConfig> = if curves.stages.len() == 1 {
        vec![&curves.stages[0]; n_stages.max(1)]
    } else {
        curves.stages.iter().collect()
    };

    let rated_anchor = match &curves.rated_point {
        Some(rated) => (rated.x1_c, rated.x2_c),
        None => mode.rated_point(),
    };
    let rated_override = curves.rated_point.is_some();
    // Rated positivity must use the same clamps as runtime evaluation,
    // including the built-in defaults when no explicit bounds are present.
    let rated_x1_bounds = declared_x1.unwrap_or(parent.effective_x1);
    let rated_x2_bounds = declared_x2.unwrap_or(parent.effective_x2);
    let rated_x1 = rated_anchor.0.clamp(rated_x1_bounds.0, rated_x1_bounds.1);
    let rated_x2 = rated_anchor.1.clamp(rated_x2_bounds.0, rated_x2_bounds.1);

    let mut biquadratic_coeffs: Option<Vec<[f64; 6]>> = None;
    let mut cap_ff_coeffs: Option<Vec<[f64; 3]>> = None;
    let mut eir_ff_coeffs: Option<Vec<[f64; 3]>> = None;
    let mut eir_plr_coefficients: Option<Vec<[f64; 3]>> = None;
    let mut stage_ff_bounds: Option<Vec<Interval>> = None;
    let mut stage_plf_bounds: Option<Vec<Interval>> = None;

    for (index, stage) in expanded.iter().enumerate() {
        if let (Some(capacity_ft), Some(eir_ft)) = (stage.capacity_ft, stage.eir_ft) {
            let (eir_min, ex1, ex2) = biquadratic_minimum(eir_ft, domain_x1, domain_x2)?;
            if eir_min <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].eir_ft has minimum {eir_min} \
                     at ({ex1}, {ex2}) over the validated domain [{}, {}] x [{}, {}]; \
                     EIR must be strictly positive",
                    domain_x1.0, domain_x1.1, domain_x2.0, domain_x2.1
                )));
            }
            let capacity_rated = biquadratic(&capacity_ft, rated_x1, rated_x2);
            if !capacity_rated.is_finite() || capacity_rated <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].capacity_ft evaluates to \
                     {capacity_rated} at the rated point ({rated_x1}, {rated_x2}); \
                     rated capacity must be strictly positive"
                )));
            }
            let eir_rated = biquadratic(&eir_ft, rated_x1, rated_x2);
            if !eir_rated.is_finite() || eir_rated <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].eir_ft evaluates to \
                     {eir_rated} at the rated point ({rated_x1}, {rated_x2}); \
                     rated EIR must be strictly positive"
                )));
            }
            if !mode.is_water_source() || rated_override {
                warn_on_deviation(
                    equipment_name,
                    &format!("curves.stages[{index}].capacity_ft at rated"),
                    capacity_rated,
                    RATED_NORMALIZATION_TOLERANCE,
                    &mut warnings,
                );
                warn_on_deviation(
                    equipment_name,
                    &format!("curves.stages[{index}].eir_ft at rated"),
                    eir_rated,
                    RATED_NORMALIZATION_TOLERANCE,
                    &mut warnings,
                );
            }
            let interleaved =
                biquadratic_coeffs.get_or_insert_with(|| Vec::with_capacity(expanded.len() * 2));
            interleaved.push(capacity_ft);
            interleaved.push(eir_ft);
        }

        let stage_ff = stage.bounds.as_ref().and_then(|b| pair(b.ff_min, b.ff_max));
        let stage_plf = stage
            .bounds
            .as_ref()
            .and_then(|b| pair(b.plf_min, b.plf_max));
        if let Some(bounds) = stage_plf {
            validate_plf_bounds(equipment_name, bounds)?;
        }
        if let Some(ff) = stage_ff {
            validate_ff_bounds(&format!("curves.stages[{index}].bounds"), ff)?;
            stage_ff_bounds.get_or_insert_with(|| vec![global_ff; expanded.len()])[index] = ff;
        }
        if let Some(plf) = stage_plf {
            stage_plf_bounds.get_or_insert_with(|| vec![global_plf; expanded.len()])[index] = plf;
        }

        if let (Some(capacity_ff), Some(eir_ff)) = (stage.capacity_ff, stage.eir_ff) {
            let ff_domain = stage_ff.unwrap_or_else(|| {
                declared_ff
                    .unwrap_or_else(|| intersect(DEFAULT_FF_VALIDATION_INTERVAL, parent.ff_pair()))
            });
            let capacity_ff_min = quadratic_minimum(capacity_ff, ff_domain)?;
            if capacity_ff_min <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].capacity_ff has minimum \
                     {capacity_ff_min} over the flow-fraction domain [{}, {}]; \
                     flow-fraction capacity must be strictly positive",
                    ff_domain.0, ff_domain.1
                )));
            }
            let eir_ff_min = quadratic_minimum(eir_ff, ff_domain)?;
            if eir_ff_min <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].eir_ff has minimum \
                     {eir_ff_min} over the flow-fraction domain [{}, {}]; \
                     flow-fraction EIR must be strictly positive",
                    ff_domain.0, ff_domain.1
                )));
            }
            let capacity_ff_rated = quadratic(&capacity_ff, 1.0);
            if !capacity_ff_rated.is_finite() || capacity_ff_rated <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].capacity_ff evaluates to \
                     {capacity_ff_rated} at full flow; it must be strictly positive"
                )));
            }
            let eir_ff_rated = quadratic(&eir_ff, 1.0);
            if !eir_ff_rated.is_finite() || eir_ff_rated <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].eir_ff evaluates to \
                     {eir_ff_rated} at full flow; it must be strictly positive"
                )));
            }
            warn_on_deviation(
                equipment_name,
                &format!("curves.stages[{index}].capacity_ff at full flow"),
                capacity_ff_rated,
                RATED_NORMALIZATION_TOLERANCE,
                &mut warnings,
            );
            warn_on_deviation(
                equipment_name,
                &format!("curves.stages[{index}].eir_ff at full flow"),
                eir_ff_rated,
                RATED_NORMALIZATION_TOLERANCE,
                &mut warnings,
            );
            cap_ff_coeffs
                .get_or_insert_with(|| Vec::with_capacity(expanded.len()))
                .push(capacity_ff);
            eir_ff_coeffs
                .get_or_insert_with(|| Vec::with_capacity(expanded.len()))
                .push(eir_ff);
        }

        if let Some(plf_fplr) = stage.plf_fplr {
            let plf_bounds = stage_plf.unwrap_or(global_plf);
            validate_plf_bounds(equipment_name, plf_bounds)?;
            quadratic_minimum(plf_fplr, (0.0, 1.0))?;
            let plf_raw_rated = quadratic(&plf_fplr, 1.0);
            if !plf_raw_rated.is_finite() || plf_raw_rated <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: curves.stages[{index}].plf_fplr evaluates to \
                     {plf_raw_rated} at full load; raw PLF must be strictly positive"
                )));
            }
            warn_on_deviation(
                equipment_name,
                &format!("curves.stages[{index}].plf_fplr at full load"),
                plf_raw_rated,
                PLF_NORMALIZATION_TOLERANCE,
                &mut warnings,
            );
            eir_plr_coefficients
                .get_or_insert_with(|| Vec::with_capacity(expanded.len()))
                .push(plf_fplr);
        }
    }

    Ok(ResolvedCurveSet {
        biquadratic_coeffs,
        cap_ff_coeffs,
        eir_ff_coeffs,
        eir_plr_coefficients,
        x1_bounds: declared_x1,
        x2_bounds: declared_x2,
        ff_bounds: declared_ff,
        plf_bounds: declared_plf,
        stage_ff_bounds,
        stage_plf_bounds,
        warnings,
    })
}

/// A declared flow-fraction bound must be finite, ordered, and non-negative.
fn validate_ff_bounds(owner: &str, bounds: Interval) -> crate::Result<()> {
    if !bounds.0.is_finite() || !bounds.1.is_finite() || bounds.0 < 0.0 || bounds.0 > bounds.1 {
        return Err(HaresError::Equipment(format!(
            "{owner}: flow-fraction bounds must be finite with \
             0 <= ff_min <= ff_max, got ff_min={}, ff_max={}",
            bounds.0, bounds.1
        )));
    }
    Ok(())
}

/// A declared part-load bound must be a finite fraction with
/// `0 < plf_min <= plf_max <= 1.0`.
fn validate_plf_bounds(equipment_name: &str, bounds: Interval) -> crate::Result<()> {
    if !bounds.0.is_finite()
        || !bounds.1.is_finite()
        || bounds.0 <= 0.0
        || bounds.0 > bounds.1
        || bounds.1 > 1.0
    {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: PLF bounds must be finite with \
             0 < plf_min <= plf_max <= 1.0, got plf_min={}, plf_max={}",
            bounds.0, bounds.1
        )));
    }
    Ok(())
}

fn warn_on_deviation(
    equipment_name: &str,
    field: &str,
    value: f64,
    tolerance: f64,
    warnings: &mut Vec<Warning>,
) {
    if (value - 1.0).abs() > tolerance {
        let message = format!(
            "{field} evaluates to {value}, which differs from 1.0 by more than {tolerance}"
        );
        tracing::warn!(equipment = equipment_name, field, value, "{message}");
        warnings.push(Warning::new(equipment_name, message));
    }
}

/// Warn when the config declares a parent flat bound and `curves.bounds` sets
/// a different value on the same endpoint. `curves.bounds` wins.
fn warn_on_disagreement(
    curves: &HvacCurveSetConfig,
    parent: &CurveParentBounds,
    equipment_name: &str,
    warnings: &mut Vec<Warning>,
) {
    let Some(bounds) = &curves.bounds else {
        return;
    };
    for (curve_axis, flat_axis, parent_value, curve_value) in [
        (
            "x1_min_c",
            "biquadratic_x1_min",
            parent.x1_min,
            bounds.x1_min_c,
        ),
        (
            "x1_max_c",
            "biquadratic_x1_max",
            parent.x1_max,
            bounds.x1_max_c,
        ),
        (
            "x2_min_c",
            "biquadratic_x2_min",
            parent.x2_min,
            bounds.x2_min_c,
        ),
        (
            "x2_max_c",
            "biquadratic_x2_max",
            parent.x2_max,
            bounds.x2_max_c,
        ),
        ("ff_min", "ff_min", parent.ff_min, bounds.ff_min),
        ("ff_max", "ff_max", parent.ff_max, bounds.ff_max),
        ("plf_min", "plf_min", parent.plf_min, bounds.plf_min),
        ("plf_max", "plf_max", parent.plf_max, bounds.plf_max),
    ] {
        if let (Some(parent_value), Some(curve_value)) = (parent_value, curve_value)
            && parent_value != curve_value
        {
            let message = format!(
                "curves.bounds.{curve_axis} = {curve_value} overrides the flat bound \
                 {flat_axis} = {parent_value}; the two disagree"
            );
            tracing::warn!(
                equipment = equipment_name,
                curve_axis,
                flat_axis,
                "{message}"
            );
            warnings.push(Warning::new(equipment_name, message));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooling() -> HvacCurveMode {
        HvacCurveMode::CoolingAir
    }

    fn no_parent() -> CurveParentBounds {
        CurveParentBounds {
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
            effective_plf: (0.7, 1.0),
        }
    }

    fn stage(capacity_ft: [f64; 6], eir_ft: [f64; 6]) -> HvacStageCurvesConfig {
        HvacStageCurvesConfig {
            capacity_ft: Some(capacity_ft),
            eir_ft: Some(eir_ft),
            ..Default::default()
        }
    }

    fn resolve(
        stages: Vec<HvacStageCurvesConfig>,
        bounds: Option<HvacCurveBoundsConfig>,
    ) -> crate::Result<ResolvedCurveSet> {
        let curves = HvacCurveSetConfig {
            stages,
            bounds,
            rated_point: None,
        };
        resolve_curve_set(&curves, cooling(), 1, &no_parent(), "unit")
    }

    #[test]
    fn serde_round_trips_and_rejects_unknown_keys() {
        let curves = HvacCurveSetConfig {
            stages: vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            bounds: Some(HvacCurveBoundsConfig {
                x1_min_c: Some(10.0),
                x1_max_c: Some(30.0),
                ..Default::default()
            }),
            rated_point: Some(HvacCurveRatingPointConfig {
                x1_c: 19.4,
                x2_c: 35.0,
            }),
        };
        let json = serde_json::to_string(&curves).expect("curve set serialises");
        let decoded: HvacCurveSetConfig =
            serde_json::from_str(&json).expect("curve set round-trips");
        assert_eq!(decoded, curves);

        let unknown = r#"{"stages":[{}],"bogus":1}"#;
        assert!(
            serde_json::from_str::<HvacCurveSetConfig>(unknown).is_err(),
            "deny_unknown_fields rejects unknown keys"
        );
    }

    #[test]
    fn empty_stages_rejected() {
        let curves = HvacCurveSetConfig {
            stages: vec![],
            bounds: None,
            rated_point: None,
        };
        let err = resolve_curve_set(&curves, cooling(), 1, &no_parent(), "unit")
            .expect_err("empty stages are rejected");
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[test]
    fn vacuous_curve_set_rejected() {
        let curves = HvacCurveSetConfig {
            stages: vec![HvacStageCurvesConfig::default()],
            bounds: None,
            rated_point: None,
        };
        let err = resolve_curve_set(&curves, cooling(), 1, &no_parent(), "unit")
            .expect_err("an all-None stage with no bounds is vacuous");
        assert!(err.to_string().contains("no curves and no bounds"), "{err}");
    }

    #[test]
    fn unpaired_and_empty_bounds_rejected() {
        let curves = HvacCurveSetConfig {
            stages: vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            bounds: Some(HvacCurveBoundsConfig {
                x1_min_c: Some(10.0),
                ..Default::default()
            }),
            rated_point: None,
        };
        let err = resolve_curve_set(&curves, cooling(), 1, &no_parent(), "unit")
            .expect_err("a one-sided axis is rejected");
        assert!(err.to_string().contains("both bounds or neither"), "{err}");

        let empty = HvacCurveSetConfig {
            stages: vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            bounds: Some(HvacCurveBoundsConfig::default()),
            rated_point: None,
        };
        let err = resolve_curve_set(&empty, cooling(), 1, &no_parent(), "unit")
            .expect_err("an empty bounds block is rejected");
        assert!(err.to_string().contains("sets no bound"), "{err}");
    }

    #[test]
    fn partial_family_across_stages_rejected() {
        let curves = HvacCurveSetConfig {
            stages: vec![
                stage(
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                ),
                HvacStageCurvesConfig {
                    capacity_ff: Some([1.0, 0.0, 0.0]),
                    eir_ff: Some([1.0, 0.0, 0.0]),
                    ..Default::default()
                },
            ],
            bounds: None,
            rated_point: None,
        };
        let err = resolve_curve_set(&curves, cooling(), 2, &no_parent(), "unit")
            .expect_err("a partial family across stages is rejected");
        assert!(err.to_string().contains("capacity_ft/eir_ft"), "{err}");
    }

    #[test]
    fn stage_count_mismatch_rejected() {
        let curves = HvacCurveSetConfig {
            stages: vec![
                stage(
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                ),
                stage(
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                ),
            ],
            bounds: None,
            rated_point: None,
        };
        let err = resolve_curve_set(&curves, cooling(), 4, &no_parent(), "unit")
            .expect_err("2 declared stages against 4 equipment stages is rejected");
        assert!(err.to_string().contains("provide one entry"), "{err}");
    }

    /// The off-grid witness from the plan: the minimum of `(x - 0.375)^2 - 0.01`
    /// over `[0, 1]^2` is `-0.01` at `(0.375, y)`, off every grid node.
    #[test]
    fn off_grid_witness_minimum_is_exact() {
        // Expand (x - 0.375)^2 - 0.01 as a biquadratic with no x2 terms.
        let coeffs = [0.375 * 0.375 - 0.01, -2.0 * 0.375, 1.0, 0.0, 0.0, 0.0];
        let (min, x1, _x2) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0)).unwrap();
        assert!((min + 0.01).abs() < 1e-15, "min was {min}");
        assert!((x1 - 0.375).abs() < 1e-12, "witness x1 was {x1}");
    }

    /// A small-scale biquadratic whose interior minimum is negative must be
    /// found, not skipped by an absolute coefficient cutoff.
    #[test]
    fn small_scale_biquadratic_interior_minimum_found() {
        let coeffs = [4e-11, -1e-10, 1e-10, -1e-10, 1e-10, 0.0];
        let (min, _, _) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0)).unwrap();
        assert!(min < 0.0, "interior minimum {min} must be negative");
        assert!((min + 1e-11).abs() < 1e-18, "min was {min}");
    }

    /// A large finite quadratic uses the same overflow-safe vertex
    /// calculation as the biquadratic edge solver.
    #[test]
    fn large_finite_quadratic_interior_minimum_found() {
        let min = quadratic_minimum([1.0, -1e308, 1e308], (0.0, 1.0))
            .expect("the finite vertex is evaluable");
        assert!(min < 0.0, "vertex minimum was {min}");
    }

    /// A small-scale quadratic whose interior vertex is negative must be
    /// found, not skipped by an absolute coefficient cutoff.
    #[test]
    fn small_scale_quadratic_interior_minimum_found() {
        let min = quadratic_minimum([1e-20, -2e-19, 2e-19], (0.0, 1.0)).unwrap();
        assert!(min < 0.0, "vertex minimum {min} must be negative");
    }

    /// Finite coefficients near the float limit must not overflow the
    /// solver's own scaling and hide a finite interior minimum.
    #[test]
    fn large_finite_coefficients_preserve_interior_minimum() {
        let coeffs = [1.0, -1e308, 1e308, -1e308, 1e308, 0.0];
        let (min, x1, x2) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0))
            .expect("the finite stationary point is evaluable");
        assert!(min < 0.0, "interior minimum was {min}");
        assert!((x1 - 0.5).abs() < 1e-12, "witness x1 was {x1}");
        assert!((x2 - 0.5).abs() < 1e-12, "witness x2 was {x2}");
    }

    /// The same overflow guard applies to an edge vertex when the Hessian is
    /// singular and the global minimum therefore lives on the boundary.
    #[test]
    fn large_finite_coefficients_preserve_edge_minimum() {
        let coeffs = [1.0, 0.0, 0.0, -1e308, 1e308, 0.0];
        let (min, _, x2) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0))
            .expect("the finite edge stationary point is evaluable");
        assert!(min < 0.0, "edge minimum was {min}");
        assert!((x2 - 0.5).abs() < 1e-12, "witness x2 was {x2}");
    }

    /// Each edge's stationary minimum is found even though every rectangle
    /// corner remains positive.
    #[test]
    fn edge_stationary_minima_are_found_on_all_four_edges() {
        let vertex_offset = 0.375 * 0.375;
        let cases = [
            (
                "left",
                [vertex_offset - 0.01, 0.01, 0.0, -0.75, 1.0, 0.0],
                (0.0, 0.375),
            ),
            (
                "right",
                [vertex_offset, -0.01, 0.0, -0.75, 1.0, 0.0],
                (1.0, 0.375),
            ),
            (
                "bottom",
                [vertex_offset - 0.01, -0.75, 1.0, 0.01, 0.0, 0.0],
                (0.375, 0.0),
            ),
            (
                "top",
                [vertex_offset, -0.75, 1.0, -0.01, 0.0, 0.0],
                (0.375, 1.0),
            ),
        ];
        for (edge, coeffs, expected) in cases {
            let (min, x1, x2) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0))
                .expect("edge minima are finite");
            assert!((min + 0.01).abs() < 1e-15, "{edge}: min was {min}");
            assert!((x1 - expected.0).abs() < 1e-12, "{edge}: x1 was {x1}");
            assert!((x2 - expected.1).abs() < 1e-12, "{edge}: x2 was {x2}");
        }
    }

    #[test]
    fn rank_one_singular_hessian_minimum_on_boundary() {
        // (x1 - x2)^2 = x1^2 - 2 x1 x2 + x2^2: rank-1 Hessian, minimum 0 on
        // the diagonal, captured by the boundary candidates.
        let coeffs = [0.0, 0.0, 1.0, 0.0, 1.0, -2.0];
        let (min, _, _) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0)).unwrap();
        assert!(min.abs() < 1e-15, "min was {min}");
    }

    #[test]
    fn linear_curve_minimum_at_corner() {
        let coeffs = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        let (min, x1, _) = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0)).unwrap();
        assert_eq!(min, 0.0);
        assert_eq!(x1, 0.0);
    }

    #[test]
    fn degenerate_rectangle_minimum_at_point() {
        let coeffs = [0.0, 0.0, 1.0, 0.0, 1.0, 0.0];
        let (min, x1, x2) = biquadratic_minimum(coeffs, (0.5, 0.5), (0.25, 0.25)).unwrap();
        assert_eq!((min, x1, x2), (0.3125, 0.5, 0.25));
    }

    #[test]
    fn ill_conditioned_positive_definite_bowl_fails_closed() {
        // c = e = 1e-6, f = 2e-6 - 1e-18: scaled determinant just above zero
        // but far below the well-conditioned threshold.
        let c: f64 = 1e-6;
        let e: f64 = 1e-6;
        let f: f64 = 2e-6 - 1e-18;
        let coeffs = [0.0, 0.0, c, 0.0, e, f];
        let scale = (2.0 * c).abs().max((2.0 * e).abs()).max(f.abs());
        let det_s = (2.0 * c / scale) * (2.0 * e / scale) - (f / scale).powi(2);
        assert!(
            det_s > 0.0 && det_s <= NEAR_SINGULAR_DET,
            "det_s was {det_s}"
        );
        let err = biquadratic_minimum(coeffs, (-1.0, 1.0), (-1.0, 1.0))
            .expect_err("an ill-conditioned bowl fails closed");
        assert!(err.to_string().contains("ill-conditioned"), "{err}");
    }

    #[test]
    fn non_finite_coefficient_rejected() {
        let coeffs = [f64::NAN, 0.0, 1.0, 0.0, 1.0, 0.0];
        let err = biquadratic_minimum(coeffs, (0.0, 1.0), (0.0, 1.0))
            .expect_err("a non-finite coefficient is rejected");
        assert!(err.to_string().contains("must be finite"), "{err}");
    }

    /// A finite coefficient set whose stationary-coordinate arithmetic
    /// overflows must fail closed rather than silently dropping the candidate.
    #[test]
    fn non_finite_stationary_coordinates_are_rejected() {
        let err = biquadratic_minimum([1.0, 0.0, 0.0, 1e308, 1e-308, 0.0], (0.0, 1.0), (0.0, 1.0))
            .expect_err("an overflowing biquadratic edge coordinate is rejected");
        assert!(err.to_string().contains("stationary coordinate"), "{err}");

        let err = quadratic_minimum([1.0, 1e308, 1e-308], (0.0, 1.0))
            .expect_err("an overflowing quadratic vertex is rejected");
        assert!(err.to_string().contains("vertex coordinate"), "{err}");
    }

    #[test]
    fn non_positive_eir_over_envelope_rejected() {
        // EIR constant -0.5 is negative everywhere.
        let err = resolve(
            vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [-0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            None,
        )
        .expect_err("a non-positive EIR over the envelope is rejected");
        assert!(err.to_string().contains("eir_ft has minimum"), "{err}");
    }

    #[test]
    fn non_positive_flow_fraction_curves_rejected() {
        let err = resolve(
            vec![HvacStageCurvesConfig {
                capacity_ff: Some([-1.0, 0.0, 0.0]),
                eir_ff: Some([1.0, 0.0, 0.0]),
                ..Default::default()
            }],
            None,
        )
        .expect_err("a non-positive flow-fraction capacity is rejected");
        assert!(err.to_string().contains("capacity_ff has minimum"), "{err}");

        let err = resolve(
            vec![HvacStageCurvesConfig {
                capacity_ff: Some([1.0, 0.0, 0.0]),
                eir_ff: Some([-1.0, 0.0, 0.0]),
                ..Default::default()
            }],
            None,
        )
        .expect_err("a non-positive flow-fraction EIR is rejected");
        assert!(err.to_string().contains("eir_ff has minimum"), "{err}");
    }

    #[test]
    fn negative_capacity_ft_is_allowed_when_rated_positive() {
        // Capacity dips negative in a cold corner but is positive at the
        // rated anchor: cold-climate diagnostics must still be accepted.
        let mut capacity = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        capacity[3] = 0.02; // positive slope in x2
        let resolved = resolve(vec![stage(capacity, [1.0, 0.0, 0.0, 0.0, 0.0, 0.0])], None)
            .expect("a cold-corner negative capacity is allowed");
        assert!(resolved.biquadratic_coeffs.is_some());
    }

    #[test]
    fn rated_capacity_non_positive_rejected() {
        let err = resolve(
            vec![stage(
                [-1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            None,
        )
        .expect_err("non-positive rated capacity is rejected");
        assert!(err.to_string().contains("rated capacity"), "{err}");
    }

    #[test]
    fn plf_max_above_one_rejected() {
        let bounds = HvacCurveBoundsConfig {
            plf_min: Some(0.5),
            plf_max: Some(1.5),
            ..Default::default()
        };
        let err = resolve(
            vec![HvacStageCurvesConfig {
                plf_fplr: Some([1.0, 0.0, 0.0]),
                ..Default::default()
            }],
            Some(bounds),
        )
        .expect_err("plf_max above 1.0 is rejected");
        assert!(err.to_string().contains("plf_max"), "{err}");
    }

    #[test]
    fn plf_raw_non_positive_at_full_load_rejected() {
        let err = resolve(
            vec![HvacStageCurvesConfig {
                plf_fplr: Some([-0.5, 0.0, 0.0]),
                ..Default::default()
            }],
            None,
        )
        .expect_err("a non-positive raw PLF at full load is rejected");
        assert!(err.to_string().contains("raw PLF"), "{err}");
    }

    /// Negative raw PLF at low part load is valid because the positive PLF
    /// floor clamps it; only full-load raw PLF must itself be positive.
    #[test]
    fn negative_raw_plf_away_from_full_load_is_allowed() {
        let resolved = resolve(
            vec![HvacStageCurvesConfig {
                plf_fplr: Some([-1.0, 2.0, 0.0]),
                ..Default::default()
            }],
            None,
        )
        .expect("the configured positive PLF floor handles negative raw values");
        assert_eq!(resolved.eir_plr_coefficients, Some(vec![[-1.0, 2.0, 0.0]]));
    }

    #[test]
    fn single_stage_broadcasts_and_per_stage_bounds_fill() {
        let curves = HvacCurveSetConfig {
            stages: vec![HvacStageCurvesConfig {
                capacity_ff: Some([1.0, 0.0, 0.0]),
                eir_ff: Some([1.0, 0.0, 0.0]),
                bounds: Some(HvacStageCurveBoundsConfig {
                    ff_min: Some(0.6),
                    ff_max: Some(1.2),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            bounds: None,
            rated_point: None,
        };
        let resolved = resolve_curve_set(&curves, cooling(), 4, &no_parent(), "unit")
            .expect("single-stage broadcast resolves");
        let ff = resolved.stage_ff_bounds.expect("stage ff bounds present");
        assert_eq!(ff.len(), 4, "broadcast fills every stage");
        assert!(ff.iter().all(|bounds| *bounds == (0.6, 1.2)));
        let cap_ff = resolved.cap_ff_coeffs.expect("cap ff present");
        assert_eq!(cap_ff.len(), 4);
    }

    #[test]
    fn stage_bounds_take_precedence_over_curve_bounds() {
        let curves = HvacCurveSetConfig {
            stages: vec![HvacStageCurvesConfig {
                capacity_ff: Some([1.0, 0.0, 0.0]),
                eir_ff: Some([1.0, 0.0, 0.0]),
                bounds: Some(HvacStageCurveBoundsConfig {
                    ff_min: Some(0.6),
                    ff_max: Some(1.2),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            bounds: Some(HvacCurveBoundsConfig {
                ff_min: Some(0.4),
                ff_max: Some(1.4),
                ..Default::default()
            }),
            rated_point: None,
        };
        let resolved = resolve_curve_set(&curves, cooling(), 1, &no_parent(), "unit")
            .expect("stage bounds resolve over curve bounds");
        assert_eq!(resolved.ff_bounds, Some((0.4, 1.4)));
        assert_eq!(resolved.stage_ff_bounds, Some(vec![(0.6, 1.2)]));
    }

    #[test]
    fn disagreement_between_parent_and_curves_warns() {
        let mut parent = no_parent();
        parent.x1_min = Some(12.0);
        parent.x1_max = Some(24.0);
        let curves = HvacCurveSetConfig {
            stages: vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            bounds: Some(HvacCurveBoundsConfig {
                x1_min_c: Some(13.0),
                x1_max_c: Some(24.0),
                ..Default::default()
            }),
            rated_point: None,
        };
        let resolved = resolve_curve_set(&curves, cooling(), 1, &parent, "unit")
            .expect("a disagreeing parent bound warns rather than failing");
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
        assert!(
            resolved.warnings[0]
                .message
                .contains("curves.bounds.x1_min_c")
        );
        assert!(
            resolved.warnings[0].message.contains("biquadratic_x1_min"),
            "the warning names the actual flat key: {:?}",
            resolved.warnings[0]
        );
        assert_eq!(resolved.x1_bounds, Some((13.0, 24.0)));
    }

    #[test]
    fn rated_normalization_warning_fires_and_is_bounded() {
        let resolved = resolve(
            vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            None,
        )
        .expect("a deviating rated EIR is a warning, not an error");
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
        assert!(resolved.warnings[0].message.contains("eir_ft at rated"));
    }

    /// Every curve family emits its own bounded normalization warning.
    #[test]
    fn normalization_warnings_cover_every_curve_family() {
        let resolved = resolve(
            vec![HvacStageCurvesConfig {
                capacity_ft: Some([1.5, 0.0, 0.0, 0.0, 0.0, 0.0]),
                eir_ft: Some([1.5, 0.0, 0.0, 0.0, 0.0, 0.0]),
                capacity_ff: Some([1.5, 0.0, 0.0]),
                eir_ff: Some([1.5, 0.0, 0.0]),
                plf_fplr: Some([1.1, 0.0, 0.0]),
                ..Default::default()
            }],
            None,
        )
        .expect("normalization deviations warn without invalidating positive curves");
        assert_eq!(resolved.warnings.len(), 5, "{:?}", resolved.warnings);
        for field in [
            "capacity_ft at rated",
            "eir_ft at rated",
            "capacity_ff at full flow",
            "eir_ff at full flow",
            "plf_fplr at full load",
        ] {
            assert!(
                resolved
                    .warnings
                    .iter()
                    .any(|warning| warning.message.contains(field)),
                "missing {field} warning: {:?}",
                resolved.warnings
            );
        }
    }

    /// The rated normalization warning is suppressed for water-source
    /// equipment unless the config declares its own rated point.
    #[test]
    fn water_source_rated_warning_requires_an_explicit_rated_point() {
        let mut curves = HvacCurveSetConfig {
            stages: vec![stage(
                [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                [1.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            )],
            bounds: None,
            rated_point: None,
        };
        let resolved = resolve_curve_set(
            &curves,
            HvacCurveMode::CoolingWater,
            1,
            &no_parent(),
            "unit",
        )
        .expect("the deviating rated EIR is allowed for water-source equipment");
        assert!(
            resolved.warnings.is_empty(),
            "water-source rated warning stays suppressed without a declared rated point: {:?}",
            resolved.warnings
        );

        curves.rated_point = Some(HvacCurveRatingPointConfig {
            x1_c: 19.4,
            x2_c: 15.0,
        });
        let resolved = resolve_curve_set(
            &curves,
            HvacCurveMode::CoolingWater,
            1,
            &no_parent(),
            "unit",
        )
        .expect("an explicit rated point re-enables the warning");
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);
        assert!(resolved.warnings[0].message.contains("eir_ft at rated"));
    }

    /// A cubic can dip below both endpoints through an interior minimum; the
    /// exact endpoint-plus-root solver finds it while endpoint-only validation
    /// would accept the curve.
    #[test]
    fn cubic_interior_minimum_missed_by_endpoints_is_found() {
        // (x - 0.5)^2 (x + 1) - 0.1 = x^3 - 0.75 x + 0.15.
        let coeffs = [0.15, -0.75, 0.0, 1.0];
        let endpoints_min = cubic(&coeffs, 0.0).min(cubic(&coeffs, 1.0));
        assert!(endpoints_min > 0.0);
        let extrema = cubic_extrema(coeffs, (0.0, 1.0)).expect("extrema evaluate");
        assert!((extrema.minimum + 0.1).abs() < 1e-12, "{extrema:?}");
        assert!((extrema.minimum_x - 0.5).abs() < 1e-12, "{extrema:?}");
        assert!((extrema.maximum - 0.4).abs() < 1e-12, "{extrema:?}");
        assert_eq!(extrema.maximum_x, 1.0);
    }

    /// The mirrored cubic hides an interior maximum above both endpoints.
    #[test]
    fn cubic_interior_maximum_missed_by_endpoints_is_found() {
        // -(x - 0.5)^2 (x + 1) + 0.1 = -x^3 + 0.75 x - 0.15.
        let coeffs = [-0.15, 0.75, 0.0, -1.0];
        let endpoints_max = cubic(&coeffs, 0.0).max(cubic(&coeffs, 1.0));
        assert!(endpoints_max < 0.0);
        let extrema = cubic_extrema(coeffs, (0.0, 1.0)).expect("extrema evaluate");
        assert!((extrema.maximum - 0.1).abs() < 1e-12, "{extrema:?}");
        assert!((extrema.maximum_x - 0.5).abs() < 1e-12, "{extrema:?}");
        assert!((extrema.minimum + 0.4).abs() < 1e-12, "{extrema:?}");
        assert_eq!(extrema.minimum_x, 1.0);
    }

    /// Both interior stationary roots of a cubic are evaluated, capturing the
    /// local maximum and local minimum between equal-value endpoints.
    #[test]
    fn cubic_evaluates_both_interior_stationary_roots() {
        // x^3 - 1.5 x^2 + 0.5 x has roots of 3x^2 - 3x + 0.5 at
        // (3 +/- sqrt(3)) / 6, both inside [0, 1].
        let coeffs = [0.0, 0.5, -1.5, 1.0];
        let extrema = cubic_extrema(coeffs, (0.0, 1.0)).expect("extrema evaluate");
        let x_max = (3.0 - 3.0_f64.sqrt()) / 6.0;
        let x_min = (3.0 + 3.0_f64.sqrt()) / 6.0;
        assert!((extrema.maximum_x - x_max).abs() < 1e-12, "{extrema:?}");
        assert!((extrema.minimum_x - x_min).abs() < 1e-12, "{extrema:?}");
        assert!(extrema.maximum > 0.0, "{extrema:?}");
        assert!(extrema.minimum < 0.0, "{extrema:?}");
        assert!((extrema.maximum - cubic(&coeffs, x_max)).abs() < 1e-12);
        assert!((extrema.minimum - cubic(&coeffs, x_min)).abs() < 1e-12);
    }

    /// A valid VRF-style EIRFPLR or CR cubic over its declared domain passes:
    /// its exact extrema are finite and its minimum stays above the runtime
    /// EIR floor.
    #[test]
    fn valid_vrf_cubics_resolve_finite_extrema() {
        // A monotonically increasing curve with positive values across the
        // declared part-load domain.
        let eir_fplr = [0.85, 0.15, 0.0, 0.0];
        let extrema = cubic_extrema(eir_fplr, (0.0, 1.5)).expect("valid EIRFPLR cubic");
        assert!((extrema.minimum - 0.85).abs() < 1e-12, "{extrema:?}");
        assert!(extrema.maximum.is_finite());
        assert!(extrema.minimum > 1e-6);

        // A cubic that is really quadratic (zero leading term) and a linear
        // cubic both resolve through the degenerate derivative branches.
        let quadratic =
            cubic_extrema([1.0, -2.0, 1.0, 0.0], (0.0, 2.0)).expect("zero-leading cubic resolves");
        assert!((quadratic.minimum - 0.0).abs() < 1e-15, "{quadratic:?}");
        assert!((quadratic.minimum_x - 1.0).abs() < 1e-12, "{quadratic:?}");

        let linear =
            cubic_extrema([0.0, 1.0, 0.0, 0.0], (0.0, 1.0)).expect("linear curve resolves");
        assert_eq!(linear.minimum, 0.0);
        assert_eq!(linear.maximum, 1.0);
    }

    #[test]
    fn cubic_large_finite_coefficients_preserve_the_interior_extremum() {
        let coeffs = [0.0, -1e308, 1e308, 1e308];
        let extrema = cubic_extrema(coeffs, (0.0, 1.0)).expect("scaled derivative resolves");
        let expected_x = 1.0 / 3.0;
        assert!(
            (extrema.minimum_x - expected_x).abs() < 1e-12,
            "{extrema:?}"
        );
        let expected_minimum = cubic(&coeffs, expected_x);
        assert!(
            (extrema.minimum - expected_minimum).abs() <= 1e-15 * expected_minimum.abs(),
            "{extrema:?}"
        );
        assert_eq!(extrema.maximum, 1e308);
        assert_eq!(extrema.maximum_x, 1.0);
    }

    #[test]
    fn cubic_non_finite_coefficients_and_values_fail_closed() {
        let err = cubic_extrema([f64::NAN, 0.0, 0.0, 1.0], (0.0, 1.0))
            .expect_err("non-finite coefficient rejected");
        assert!(err.to_string().contains("must be finite"), "{err}");

        let err = cubic_extrema([0.0, 0.0, 0.0, 1e308], (0.0, 2.0))
            .expect_err("overflowing evaluation rejected");
        assert!(err.to_string().contains("non-finite value"), "{err}");

        // A subnormal leading coefficient can put a stationary coordinate
        // beyond the finite range; it must fail closed rather than vanish.
        let err = cubic_extrema([0.0, 0.0, 1.0, 5e-324], (0.0, 1.0))
            .expect_err("overflowing stationary coordinate rejected");
        assert!(err.to_string().contains("stationary coordinate"), "{err}");
    }
}
