//! Part-load inverter models for PV arrays.
//!
//! [`PvInverterModelConfig`] is the typed, serializable configuration;
//! [`ResolvedInverterModel`] is the curve resolved once at initialisation.
//! Both evaluation methods are allocation-free.
//!
//! Two models are offered:
//!
//! - [`PvInverterModelConfig::Sandia`]: the nominal-voltage Sandia Inverter
//!   Performance Model (King, Gonzalez, Galbraith & Boyson 2007,
//!   SAND2007-5036). The rated AC power `P_ac0` is sourced from
//!   [`PvConfig::inverter_capacity_w`](crate::pv::PvConfig::inverter_capacity_w)
//!   as the single source of truth.
//! - [`PvInverterModelConfig::Tabulated`]: a piecewise-linear efficiency
//!   curve keyed on the normalized DC load fraction `P_dc / P_dc_rated`.
//!
//! The DC-to-AC direction clips the aggregate DC power at the inverter's AC
//! rating and reports the clipped energy; the AC-to-DC direction is the exact
//! analytical inverse used to back out the DC operating point when a droop
//! controller curtails the inverter's AC reference.

use hares_types::HaresError;
use serde::{Deserialize, Serialize};

/// A tolerance on the first-law (`eta <= 1`) interior-vertex check, so a
/// curve that is exactly at unity is accepted.
const FIRST_LAW_TOLERANCE_W: f64 = 1e-9;

/// Typed part-load inverter-model configuration.
///
/// The internally tagged `model` key selects the variant. `deny_unknown_fields`
/// makes an unrecognised key a configuration error rather than a silently
/// ignored one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case", deny_unknown_fields)]
pub enum PvInverterModelConfig {
    /// Nominal-voltage Sandia Inverter Performance Model.
    Sandia {
        /// The DC power `[W]` at which the AC output reaches its rating.
        p_dc0_w: f64,
        /// The inverter's self-consumption (night tare) onset `[W]`.
        p_s0_w: f64,
        /// The Sandia `C0` loss coefficient [1/W].
        #[serde(default)]
        c0_per_w: f64,
    },
    /// A piecewise-linear efficiency curve keyed on `P_dc / P_dc_rated`.
    Tabulated {
        /// `(load_fraction, efficiency)` pairs with strictly ascending
        /// fractions in `(0, 1]` ending at `1.0`.
        points: Vec<(f64, f64)>,
        /// Self-consumption onset `[W]`. Defaults to `0.0`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_s0_w: Option<f64>,
        /// The DC power `[W]` at load fraction `1.0`. Defaults to
        /// `P_ac0 / eta(1.0)` so the last knot lands on the AC rating.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_dc_rated_w: Option<f64>,
    },
}

impl PvInverterModelConfig {
    /// Resolve the curve against the inverter's rated AC power `[W]`.
    ///
    /// `p_ac0_w` is [`PvConfig::inverter_capacity_w`](crate::pv::PvConfig::inverter_capacity_w):
    /// the one place the AC rating is declared, so the curve and the
    /// hardware ceiling cannot disagree.
    pub fn resolve(&self, p_ac0_w: f64) -> Result<ResolvedInverterModel, HaresError> {
        if !p_ac0_w.is_finite() || p_ac0_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model requires a finite inverter_capacity_w > 0, got {p_ac0_w}"
            )));
        }
        let curve = match self {
            Self::Sandia {
                p_dc0_w,
                p_s0_w,
                c0_per_w,
            } => resolve_sandia(*p_dc0_w, *p_s0_w, *c0_per_w, p_ac0_w)?,
            Self::Tabulated {
                points,
                p_s0_w,
                p_dc_rated_w,
            } => resolve_tabulated(points, *p_s0_w, *p_dc_rated_w, p_ac0_w)?,
        };
        Ok(ResolvedInverterModel { p_ac0_w, curve })
    }
}

fn resolve_sandia(
    p_dc0_w: f64,
    p_s0_w: f64,
    c0: f64,
    p_ac0_w: f64,
) -> Result<InverterCurve, HaresError> {
    if !p_dc0_w.is_finite() || !p_s0_w.is_finite() || !c0.is_finite() {
        return Err(HaresError::Equipment(
            "PV inverter_model sandia parameters must be finite".to_string(),
        ));
    }
    if p_dc0_w < p_ac0_w {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model sandia p_dc0_w ({p_dc0_w}) must be >= the inverter capacity \
             ({p_ac0_w})"
        )));
    }
    if p_s0_w < 0.0 || p_s0_w >= p_dc0_w {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model sandia p_s0_w must be finite and within [0, p_dc0_w), \
             got {p_s0_w} against p_dc0_w {p_dc0_w}"
        )));
    }
    let delta = p_dc0_w - p_s0_w;
    let k1 = p_ac0_w / delta - c0 * delta;
    if k1 <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model sandia curve is not increasing at startup (k1 = {k1} <= 0)"
        )));
    }
    if k1 + 2.0 * c0 * delta <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model sandia curve is not increasing across [p_s0_w, p_dc0_w] \
             (k1 + 2 c0 delta = {})",
            k1 + 2.0 * c0 * delta
        )));
    }
    // First law: the unclipped efficiency `(k1 + c0 x) x / (p_s0 + x)` must not
    // exceed unity anywhere on `(0, delta]`. The difference `ac_raw - P_dc` is
    // a concave quadratic in `x` when `c0 < 0`, so an interior vertex exists
    // and must be checked in addition to the endpoints.
    let first_law_excess = |x: f64| c0 * x * x + (k1 - 1.0) * x - p_s0_w;
    if first_law_excess(delta) > FIRST_LAW_TOLERANCE_W {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model sandia violates the first law at p_dc0_w: efficiency {} > 1",
            p_ac0_w / p_dc0_w
        )));
    }
    if c0 < 0.0 {
        let x_vertex = (k1 - 1.0) / (-2.0 * c0);
        if x_vertex > 0.0 && x_vertex < delta {
            let excess = first_law_excess(x_vertex);
            if excess > FIRST_LAW_TOLERANCE_W {
                let peak_dc = p_s0_w + x_vertex;
                let peak_ac = (k1 + c0 * x_vertex) * x_vertex;
                return Err(HaresError::Equipment(format!(
                    "PV inverter_model sandia violates the first law at an interior vertex: \
                     efficiency {} > 1 at p_dc {peak_dc}",
                    peak_ac / peak_dc
                )));
            }
        }
    }
    Ok(InverterCurve::Sandia {
        p_dc0_w,
        p_s0_w,
        k1,
        c0,
    })
}

fn resolve_tabulated(
    points: &[(f64, f64)],
    p_s0_w: Option<f64>,
    p_dc_rated_w: Option<f64>,
    p_ac0_w: f64,
) -> Result<InverterCurve, HaresError> {
    if points.len() < 2 {
        return Err(HaresError::Equipment(
            "PV inverter_model tabulated points must contain at least two entries".to_string(),
        ));
    }
    let mut previous_fraction: Option<f64> = None;
    for (index, (fraction, efficiency)) in points.iter().enumerate() {
        if !fraction.is_finite() || *fraction <= 0.0 || *fraction > 1.0 {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model tabulated points[{index}].0 must be finite and within (0, 1], \
                 got {fraction}"
            )));
        }
        if !efficiency.is_finite() || *efficiency <= 0.0 || *efficiency > 1.0 {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model tabulated points[{index}].1 must be finite and within (0, 1], \
                 got {efficiency}"
            )));
        }
        if let Some(previous) = previous_fraction
            && *fraction <= previous
        {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model tabulated load fractions must be strictly ascending, \
                 got {fraction} after {previous}"
            )));
        }
        previous_fraction = Some(*fraction);
    }
    if points[points.len() - 1].0 != 1.0 {
        return Err(HaresError::Equipment(
            "PV inverter_model tabulated load fractions must end at 1.0".to_string(),
        ));
    }
    let p_s0 = p_s0_w.unwrap_or(0.0);
    if !p_s0.is_finite() || p_s0 < 0.0 {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model tabulated p_s0_w must be finite and >= 0, got {p_s0}"
        )));
    }
    let last_efficiency = points[points.len() - 1].1;
    let p_dc_rated = p_dc_rated_w.unwrap_or(p_ac0_w / last_efficiency);
    if !p_dc_rated.is_finite() || p_dc_rated <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model tabulated p_dc_rated_w must be finite and > 0, got {p_dc_rated}"
        )));
    }

    let mut knot_dc = Vec::with_capacity(points.len());
    let mut knot_eta = Vec::with_capacity(points.len());
    let mut knot_ac = Vec::with_capacity(points.len());
    for (fraction, efficiency) in points {
        let dc = fraction * p_dc_rated;
        knot_dc.push(dc);
        knot_eta.push(*efficiency);
        knot_ac.push(dc * efficiency);
    }
    if p_s0 >= knot_dc[0] {
        return Err(HaresError::Equipment(format!(
            "PV inverter_model tabulated p_s0_w ({p_s0}) must be below the first DC knot ({})",
            knot_dc[0]
        )));
    }
    let mut previous_ac = 0.0;
    for (index, ac) in knot_ac.iter().enumerate() {
        if *ac <= previous_ac {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model tabulated knot AC power must be strictly increasing from the \
                 startup anchor, got {ac} after {previous_ac} at knot {index}"
            )));
        }
        previous_ac = *ac;
    }
    // AC is quadratic between knots because efficiency is linear. Increasing
    // knot values alone do not rule out an interior maximum; the linear AC
    // derivative must be non-negative at both ends of every segment.
    for index in 1..points.len() {
        let dc0 = knot_dc[index - 1];
        let dc1 = knot_dc[index];
        let slope = (knot_eta[index] - knot_eta[index - 1]) / (dc1 - dc0);
        let derivative_start = knot_eta[index - 1] + slope * dc0;
        let derivative_end = knot_eta[index] + slope * dc1;
        if derivative_start < 0.0 || derivative_end < 0.0 {
            return Err(HaresError::Equipment(format!(
                "PV inverter_model tabulated AC power decreases within segment {}..{} \
                 (derivative {derivative_start} to {derivative_end})",
                index - 1,
                index
            )));
        }
    }
    Ok(InverterCurve::Tabulated {
        p_s0_w: p_s0,
        p_dc_rated_w: p_dc_rated,
        knot_dc,
        knot_eta,
        knot_ac,
    })
}

/// A resolved part-load inverter curve.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedInverterModel {
    p_ac0_w: f64,
    curve: InverterCurve,
}

#[derive(Clone, Debug, PartialEq)]
enum InverterCurve {
    Sandia {
        p_dc0_w: f64,
        p_s0_w: f64,
        k1: f64,
        c0: f64,
    },
    Tabulated {
        p_s0_w: f64,
        p_dc_rated_w: f64,
        knot_dc: Vec<f64>,
        knot_eta: Vec<f64>,
        knot_ac: Vec<f64>,
    },
}

impl ResolvedInverterModel {
    /// Convert an aggregate DC power `[W]` into its AC output and the energy
    /// clipped at the AC rating `[W]`.
    ///
    /// Below the self-consumption onset the inverter is dark: the night tare
    /// is clamped to zero so a non-generating inverter never reports
    /// consumption through the generation channel.
    #[must_use]
    pub fn ac_from_dc(&self, p_dc_w: f64) -> (f64, f64) {
        if !p_dc_w.is_finite() {
            return (0.0, 0.0);
        }
        let raw_ac_w = self.unclipped_ac_from_dc(p_dc_w);
        let ac_w = raw_ac_w.min(self.p_ac0_w);
        (ac_w, (raw_ac_w - ac_w).max(0.0))
    }

    /// The unclipped AC output `[W]` the curve produces for a DC power.
    fn unclipped_ac_from_dc(&self, p_dc_w: f64) -> f64 {
        match &self.curve {
            InverterCurve::Sandia {
                p_dc0_w,
                p_s0_w,
                k1,
                c0,
            } => {
                if p_dc_w <= *p_s0_w {
                    return 0.0;
                }
                if p_dc_w > *p_dc0_w {
                    // Rated-efficiency linear extension above the DC rating, so
                    // a concave (`c0 < 0`) parabola never bends the AC curve
                    // downward.
                    return self.p_ac0_w + (p_dc_w - p_dc0_w) * (self.p_ac0_w / p_dc0_w);
                }
                let x = p_dc_w - p_s0_w;
                (k1 + c0 * x) * x
            }
            InverterCurve::Tabulated {
                p_s0_w,
                knot_dc,
                knot_eta,
                knot_ac,
                ..
            } => {
                if p_dc_w <= *p_s0_w {
                    return 0.0;
                }
                let last = knot_dc.len() - 1;
                if p_dc_w >= knot_dc[last] {
                    let dc_beyond = p_dc_w - knot_dc[last];
                    return knot_ac[last] + dc_beyond * knot_eta[last];
                }
                let index = knot_dc.partition_point(|dc| *dc <= p_dc_w);
                if index == 0 {
                    // Linear AC ramp from the startup anchor to the first knot.
                    return knot_ac[0] * (p_dc_w - p_s0_w) / (knot_dc[0] - p_s0_w);
                }
                let eta0 = knot_eta[index - 1];
                let eta1 = knot_eta[index];
                let slope = (eta1 - eta0) / (knot_dc[index] - knot_dc[index - 1]);
                p_dc_w * (eta0 + slope * (p_dc_w - knot_dc[index - 1]))
            }
        }
    }

    /// The exact analytical inverse: the DC power `[W]` that produces a given
    /// AC output, for a target inside `(0, P_ac0]`.
    ///
    /// # Errors
    ///
    /// Fails closed on a non-finite target or a target above the AC rating,
    /// where no operating point exists.
    pub fn dc_from_ac(&self, ac_w: f64) -> Result<f64, HaresError> {
        if !ac_w.is_finite() {
            return Err(HaresError::Equipment(format!(
                "PV inverter dc_from_ac target must be finite, got {ac_w}"
            )));
        }
        if ac_w <= 0.0 {
            return Ok(0.0);
        }
        if ac_w > self.p_ac0_w {
            return Err(HaresError::Equipment(format!(
                "PV inverter dc_from_ac target {ac_w} W exceeds the AC rating {} W",
                self.p_ac0_w
            )));
        }
        match &self.curve {
            InverterCurve::Sandia { p_s0_w, k1, c0, .. } => {
                // Citardauq form of `c0 x^2 + k1 x - ac = 0`: stable as c0 -> 0.
                let discriminant = (k1 * k1 + 4.0 * c0 * ac_w).max(0.0);
                let x = 2.0 * ac_w / (k1 + discriminant.sqrt());
                Ok(p_s0_w + x)
            }
            InverterCurve::Tabulated {
                p_s0_w,
                knot_dc,
                knot_eta,
                knot_ac,
                ..
            } => {
                let last = knot_dc.len() - 1;
                if ac_w > knot_ac[last] {
                    // Rated-efficiency extension above the DC rating.
                    return Ok(knot_dc[last] + (ac_w - knot_ac[last]) / knot_eta[last]);
                }
                // The knot AC powers are strictly increasing, so the segment
                // holding the target is the first whose upper knot reaches it.
                let index = knot_ac.partition_point(|ac| *ac < ac_w);
                if index == 0 {
                    let fraction = ac_w / knot_ac[0];
                    return Ok(p_s0_w + fraction * (knot_dc[0] - p_s0_w));
                }
                let dc0 = knot_dc[index - 1];
                let dc1 = knot_dc[index];
                let eta0 = knot_eta[index - 1];
                let eta1 = knot_eta[index];
                let slope = (eta1 - eta0) / (dc1 - dc0);
                let b = eta0 - slope * dc0;
                // Citardauq form of `slope d^2 + b d - ac = 0`.
                let discriminant = (b * b + 4.0 * slope * ac_w).max(0.0);
                let dc = 2.0 * ac_w / (b + discriminant.sqrt());
                Ok(dc.clamp(dc0, dc1))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(left: f64, right: f64, tolerance: f64) {
        assert!(
            (left - right).abs() <= tolerance,
            "left={left}, right={right}, tolerance={tolerance}"
        );
    }

    fn sandia() -> ResolvedInverterModel {
        PvInverterModelConfig::Sandia {
            p_dc0_w: 5200.0,
            p_s0_w: 100.0,
            c0_per_w: -2e-6,
        }
        .resolve(5000.0)
        .unwrap()
    }

    #[test]
    fn sandia_is_dark_below_the_self_consumption_onset() {
        let model = sandia();
        for p_dc in [0.0, 50.0, 100.0] {
            assert_eq!(model.ac_from_dc(p_dc), (0.0, 0.0));
        }
        assert_eq!(model.ac_from_dc(f64::NAN), (0.0, 0.0));
    }

    #[test]
    fn sandia_reaches_rated_ac_at_the_dc_rating() {
        let model = sandia();
        let (ac, clipping) = model.ac_from_dc(5200.0);
        approx(ac, 5000.0, 1e-6);
        assert_eq!(clipping, 0.0);
    }

    #[test]
    fn sandia_clips_linearly_above_the_dc_rating() {
        let model = sandia();
        let (ac, clipping) = model.ac_from_dc(6240.0);
        assert_eq!(ac, 5000.0);
        // (6240 - 5200) * (5000 / 5200) = 1040 * 0.961538 = 1000.
        approx(clipping, 1000.0, 1e-6);
    }

    #[test]
    fn sandia_efficiency_never_exceeds_unity() {
        let model = sandia();
        for step in 0..=100 {
            let p_dc = 5200.0 * step as f64 / 100.0;
            let (ac, _) = model.ac_from_dc(p_dc);
            assert!(ac <= p_dc + 1e-9, "eta > 1 at p_dc {p_dc}: ac {ac}");
        }
    }

    #[test]
    fn sandia_dc_from_ac_round_trips_across_the_curve() {
        let model = sandia();
        for step in 1..=100 {
            let p_dc = 100.0 + (5200.0 - 100.0) * step as f64 / 100.0;
            let (ac, clipping) = model.ac_from_dc(p_dc);
            assert_eq!(clipping, 0.0);
            let recovered = model.dc_from_ac(ac).unwrap();
            approx(recovered, p_dc, 1e-6);
        }
    }

    #[test]
    fn sandia_dc_from_ac_rejects_targets_above_rated() {
        let model = sandia();
        assert!(model.dc_from_ac(5000.0001).is_err());
        assert!(model.dc_from_ac(f64::INFINITY).is_err());
        assert_eq!(model.dc_from_ac(0.0).unwrap(), 0.0);
        assert_eq!(model.dc_from_ac(-5.0).unwrap(), 0.0);
    }

    #[test]
    fn sandia_rejects_first_law_and_monotonicity_violations() {
        // k1 > 1 drives the efficiency above unity near startup.
        assert!(
            PvInverterModelConfig::Sandia {
                p_dc0_w: 5200.0,
                p_s0_w: 10.0,
                c0_per_w: -1e-4,
            }
            .resolve(5000.0)
            .is_err()
        );
        // p_dc0_w below the AC rating violates the first law at the rating.
        assert!(
            PvInverterModelConfig::Sandia {
                p_dc0_w: 4000.0,
                p_s0_w: 100.0,
                c0_per_w: 0.0,
            }
            .resolve(5000.0)
            .is_err()
        );
        // A decreasing curve is rejected.
        assert!(
            PvInverterModelConfig::Sandia {
                p_dc0_w: 5200.0,
                p_s0_w: 0.0,
                c0_per_w: -1.0,
            }
            .resolve(5000.0)
            .is_err()
        );
    }

    fn tabulated() -> ResolvedInverterModel {
        PvInverterModelConfig::Tabulated {
            points: vec![(0.2, 0.94), (0.5, 0.97), (1.0, 0.96)],
            p_s0_w: Some(20.0),
            p_dc_rated_w: None,
        }
        .resolve(4800.0)
        .unwrap()
    }

    #[test]
    fn tabulated_ramps_knots_and_caps() {
        let model = tabulated();
        // p_dc_rated = 4800 / 0.96 = 5000; knots at 1000, 2500, 5000 W.
        assert_eq!(model.ac_from_dc(0.0), (0.0, 0.0));
        assert_eq!(model.ac_from_dc(20.0), (0.0, 0.0));
        // Startup ramp: 0 at 20 W to 1000*0.94 = 940 W at 1000 W.
        approx(model.ac_from_dc(510.0).0, 470.0, 1e-6);
        // At the rated DC knot the AC equals the AC rating.
        approx(model.ac_from_dc(5000.0).0, 4800.0, 1e-6);
        // Above the rated DC the AC is capped with rated-efficiency clipping.
        let (ac, clipping) = model.ac_from_dc(5500.0);
        assert_eq!(ac, 4800.0);
        approx(clipping, 500.0 * 0.96, 1e-6);
    }

    #[test]
    fn tabulated_dc_from_ac_round_trips_across_every_segment() {
        let model = tabulated();
        for step in 1..=200 {
            let p_dc = 20.0 + (5000.0 - 20.0) * step as f64 / 200.0;
            let (ac, clipping) = model.ac_from_dc(p_dc);
            assert_eq!(clipping, 0.0);
            let recovered = model.dc_from_ac(ac).unwrap();
            approx(recovered, p_dc, 1e-5);
        }
        // The rated-extension region also inverts exactly.
        let (ac, _) = model.ac_from_dc(5500.0);
        approx(model.dc_from_ac(ac).unwrap(), 5000.0, 1e-6);
    }

    #[test]
    fn tabulated_honours_an_explicit_rated_dc_power() {
        let model = PvInverterModelConfig::Tabulated {
            points: vec![(0.2, 0.94), (1.0, 0.96)],
            p_s0_w: None,
            p_dc_rated_w: Some(4000.0),
        }
        .resolve(4800.0)
        .unwrap();
        // Knots at 800 W (752 W AC) and 4000 W (3840 W AC).
        approx(model.ac_from_dc(800.0).0, 752.0, 1e-6);
        approx(model.ac_from_dc(4000.0).0, 3840.0, 1e-6);
        // The rated-efficiency extension reaches the AC cap at 5000 W DC.
        let (ac, clipping) = model.ac_from_dc(5000.0);
        assert_eq!(ac, 4800.0);
        assert_eq!(clipping, 0.0);
        let (ac, clipping) = model.ac_from_dc(5500.0);
        assert_eq!(ac, 4800.0);
        approx(clipping, 480.0, 1e-6);
        approx(model.dc_from_ac(4800.0).unwrap(), 5000.0, 1e-6);
    }

    #[test]
    fn ac_targets_round_trip_through_startup_knots_and_extensions() {
        let explicit_extension = PvInverterModelConfig::Tabulated {
            points: vec![(0.2, 0.94), (1.0, 0.96)],
            p_s0_w: None,
            p_dc_rated_w: Some(4000.0),
        }
        .resolve(4800.0)
        .unwrap();
        let linear_sandia = PvInverterModelConfig::Sandia {
            p_dc0_w: 5000.0,
            p_s0_w: 0.0,
            c0_per_w: 0.0,
        }
        .resolve(5000.0)
        .unwrap();
        for model in [sandia(), linear_sandia, tabulated(), explicit_extension] {
            let rated = model.p_ac0_w;
            for fraction in [1e-9, 1e-6, 0.001, 0.1, 0.5, 0.9, 1.0] {
                let target = rated * fraction;
                let dc = model.dc_from_ac(target).unwrap();
                let (actual, _) = model.ac_from_dc(dc);
                approx(actual, target, 1e-6 * target.max(1.0));
            }
        }
    }

    #[test]
    fn tabulated_rejects_malformed_curves() {
        let cases = [
            (vec![(0.5, 0.9)], Some(0.0), None),
            (vec![(0.5, 0.9), (0.5, 0.95)], Some(0.0), None),
            (vec![(0.5, 0.9), (0.4, 0.95)], Some(0.0), None),
            (vec![(0.5, 0.9), (0.9, 0.95)], Some(0.0), None),
            (vec![(0.0, 0.9), (1.0, 0.95)], Some(0.0), None),
            (vec![(0.5, 0.0), (1.0, 0.95)], Some(0.0), None),
            (vec![(0.5, 1.5), (1.0, 0.95)], Some(0.0), None),
            (vec![(0.5, 0.9), (1.0, 0.95)], Some(3000.0), None),
            (vec![(0.5, 0.9), (1.0, 0.95)], Some(0.0), Some(-1.0)),
            // Non-increasing knot AC: a falling efficiency dominates the rise.
            (vec![(0.5, 0.99), (1.0, 0.40)], Some(0.0), None),
            // The knot AC values rise from 99 W to 400 W, but the quadratic
            // segment rises above 400 W and then falls before its upper knot.
            (vec![(0.1, 0.99), (1.0, 0.40)], Some(0.0), Some(1000.0)),
        ];
        for (points, p_s0_w, p_dc_rated_w) in cases {
            assert!(
                PvInverterModelConfig::Tabulated {
                    points: points.clone(),
                    p_s0_w,
                    p_dc_rated_w,
                }
                .resolve(4800.0)
                .is_err(),
                "{points:?} must be rejected"
            );
        }
    }

    #[test]
    fn resolve_rejects_a_missing_ac_rating() {
        for p_ac0 in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                PvInverterModelConfig::Sandia {
                    p_dc0_w: 5200.0,
                    p_s0_w: 100.0,
                    c0_per_w: -2e-6,
                }
                .resolve(p_ac0)
                .is_err()
            );
        }
    }

    #[test]
    fn resolved_models_evaluate_without_allocating() {
        let models = [sandia(), tabulated()];
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        for model in &models {
            for step in 0..=100 {
                let dc = 5000.0 * step as f64 / 100.0;
                let (ac, clipping) = model.ac_from_dc(dc);
                std::hint::black_box((ac, clipping));
                if ac > 0.0 {
                    std::hint::black_box(model.dc_from_ac(ac).unwrap());
                }
            }
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        assert_eq!(after, before, "resolved inverter evaluation allocated");
    }

    #[test]
    fn every_variant_round_trips_through_serde() {
        let configs = [
            PvInverterModelConfig::Sandia {
                p_dc0_w: 5200.0,
                p_s0_w: 100.0,
                c0_per_w: -2e-6,
            },
            PvInverterModelConfig::Tabulated {
                points: vec![(0.2, 0.94), (1.0, 0.96)],
                p_s0_w: Some(20.0),
                p_dc_rated_w: Some(5000.0),
            },
        ];
        for config in configs {
            let value = serde_json::to_value(&config).unwrap();
            let recovered: PvInverterModelConfig = serde_json::from_value(value).unwrap();
            assert_eq!(recovered, config);
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(
            serde_json::from_value::<PvInverterModelConfig>(serde_json::json!({
                "model": "sandia",
                "p_dc0_w": 5200.0,
                "p_s0_w": 100.0,
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<PvInverterModelConfig>(serde_json::json!({
                "model": "unknown"
            }))
            .is_err()
        );
    }
}
