//! 47 F-preserving heating-capacity curve re-anchoring.
//!
//! HPXML pins an air-source heat pump's cold-weather capacity either through
//! `<HeatingCapacity17F>` (the AHRI 210/240 H3 low-ambient rating) or through
//! the general `<HeatingCapacityRetention>` pair (a retained fraction at an
//! arbitrary outdoor dry-bulb). Both describe the same physical claim: the
//! fraction of the 47 F rated capacity the unit still delivers at one cold
//! outdoor temperature.
//!
//! OpenStudio-HPXML (`HPXMLtoOpenStudio/resources/hvac.rb`, `calc_heat_cap_ft_spec`)
//! builds the capacity curve from that pair with a slope linear in outdoor
//! temperature and zero outdoor-quadratic and indoor-outdoor cross terms
//! (`e' = f' = 0`). HARES keeps its existing capacity biquadratic's
//! indoor-temperature dependence and re-anchors it to the same line: the
//! curve keeps its value at the rated 47 F outdoor dry-bulb exactly, and its
//! cold-outdoor slope is set so the maximum stage passes through the declared
//! retention point. This removes the cold-outdoor quadratic bowing a uniform
//! coefficient scaling would leave behind and never drifts the rated 47 F
//! capacity.
//!
//! A multi-stage unit carries one capacity curve per stage, and the runtime
//! brackets a load request against the curve-corrected ladder
//! (`interpolate_speed_stages`), which requires the stages to stay strictly
//! ascending. Pivoting every stage independently would let the stages cross:
//! the higher stages' curves are scaled by their own rated ratios, so below
//! the retention temperature they can fall past a lower stage and break the
//! sorted-capacity invariant. The whole ladder is therefore re-anchored around
//! the maximum stage: the maximum stage takes the exact pivot, and every lower
//! stage becomes the maximum stage's re-anchored curve scaled by its own rated
//! ratio. Each stage keeps its rated 47 F capacity, the ladder stays strictly
//! ascending wherever the maximum stage delivers positive capacity, and a
//! single curve reduces to the OpenStudio-HPXML form exactly. Where the maximum
//! stage's re-anchored curve is no longer positive the whole ladder clamps to
//! zero together, so the runtime never brackets a request against a partially
//! collapsed ladder.
//!
//! The module is pure SI and has no runtime state: every capacity stage's
//! curve is re-anchored once at equipment init, and the runtime only evaluates
//! the resulting biquadratic.

use hares_physics::biquadratic::biquadratic;
use hares_physics::units::temperature_f_to_c;

/// The AHRI 210/240 rated outdoor dry-bulb: 47 F in Celsius.
pub const RATED_OUTDOOR_TEMP_C: f64 = temperature_f_to_c(47.0);
/// The AHRI 210/240 rated indoor dry-bulb: 70 F in Celsius.
pub const RATED_INDOOR_TEMP_C: f64 = temperature_f_to_c(70.0);
/// The AHRI 210/240 H3 low-ambient outdoor dry-bulb: 17 F in Celsius.
pub const H3_OUTDOOR_TEMP_C: f64 = temperature_f_to_c(17.0);

/// Inclusive lower and upper bounds on a declared retention temperature (C).
const RETENTION_TEMP_MIN_C: f64 = -50.0;
const RETENTION_TEMP_MAX_C: f64 = 7.0;
/// Exclusive lower and inclusive upper bounds on a declared retention fraction.
const RETENTION_FRACTION_MIN: f64 = 0.0;
const RETENTION_FRACTION_MAX: f64 = 1.5;

/// A heating-capacity retention anchor: the fraction of the 47 F rated
/// capacity a unit holds at `temp_c`.
///
/// Both HPXML retention forms narrow to this value: `<HeatingCapacity17F>`
/// through [`CapacityRetention::at_17f`], and the general
/// `<HeatingCapacityRetention>` pair directly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapacityRetention {
    /// Retained capacity as a fraction of the 47 F rated capacity.
    pub fraction: f64,
    /// The outdoor dry-bulb the fraction is declared at (C).
    pub temp_c: f64,
}

/// The init-time diagnostic a ladder re-anchor reports back to its caller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LadderReanchor {
    /// The maximum stage's curve ratio at the retention temperature before the
    /// pivot, for the init-time deviation diagnostic.
    pub pre_pivot_ratio: f64,
}

impl CapacityRetention {
    /// The AHRI 210/240 H3 anchor: `fraction` of rated capacity at 17 F.
    #[must_use]
    pub fn at_17f(fraction: f64) -> Self {
        Self {
            fraction,
            temp_c: H3_OUTDOOR_TEMP_C,
        }
    }

    /// Validate the anchor's declared domain.
    ///
    /// The bounds admit cold-climate units holding more than their rated 47 F
    /// capacity (`fraction` up to 1.5) and retention temperatures from -50 C
    /// up to 7 C, strictly below the 47 F pivot so the re-anchored slope is
    /// finite and cold-ward.
    pub fn validate(self) -> Result<(), String> {
        if !self.fraction.is_finite()
            || self.fraction <= RETENTION_FRACTION_MIN
            || self.fraction > RETENTION_FRACTION_MAX
        {
            return Err(format!(
                "heating capacity retention fraction must be finite and in \
                 ({RETENTION_FRACTION_MIN}, {RETENTION_FRACTION_MAX}], got {}",
                self.fraction
            ));
        }
        if !self.temp_c.is_finite()
            || !(RETENTION_TEMP_MIN_C..=RETENTION_TEMP_MAX_C).contains(&self.temp_c)
        {
            return Err(format!(
                "heating capacity retention temperature must be finite and in \
                 [{RETENTION_TEMP_MIN_C}, {RETENTION_TEMP_MAX_C}] C, got {}",
                self.temp_c
            ));
        }
        Ok(())
    }

    /// A capacity biquadratic's ratio at the rated 47 F outdoor and 70 F
    /// indoor dry-bulbs.
    ///
    /// `coeffs` is `[a, b, c, d, e, f]` for the polynomial
    /// `a + b*T_i + c*T_i^2 + d*T_o + e*T_o^2 + f*T_i*T_o`, with `T_i` the
    /// indoor dry-bulb and `T_o` the outdoor dry-bulb.
    #[must_use]
    pub fn rated_ratio(coeffs: &[f64; 6]) -> f64 {
        biquadratic(coeffs, RATED_INDOOR_TEMP_C, RATED_OUTDOOR_TEMP_C)
    }

    /// Evaluate the pre-pivot capacity ratio at the rated indoor and the
    /// anchor's outdoor temperature, used only for the init-time deviation
    /// diagnostic. `coeffs` is the same `[a, b, c, d, e, f]` layout as
    /// [`Self::reanchor_ladder`].
    #[must_use]
    fn pre_pivot_ratio(self, coeffs: &[f64; 6]) -> f64 {
        biquadratic(coeffs, RATED_INDOOR_TEMP_C, self.temp_c)
    }

    /// Re-anchor a capacity-stage ladder in place.
    ///
    /// `curves` holds every stage's capacity biquadratic in ascending stage
    /// order, so the last entry is the maximum stage. The maximum stage takes
    /// the exact pivot: its value at the rated 47 F outdoor dry-bulb is
    /// preserved at every indoor temperature, it hits `fraction` at `temp_c`,
    /// and its outdoor-quadratic and indoor-outdoor cross terms drop to zero.
    /// Every lower stage becomes the maximum stage's re-anchored curve scaled
    /// by its own rated ratio, which preserves its rated 47 F capacity and
    /// keeps the ladder strictly ascending wherever the maximum stage delivers
    /// positive capacity (below that the whole ladder clamps to zero together).
    ///
    /// Returns the maximum stage's pre-pivot ratio for the init-time deviation
    /// diagnostic, or `None` (leaving `curves` untouched) when the anchor is
    /// non-finite or sits on the 47 F pivot (`|R - temp_c| <= f64::EPSILON`),
    /// when the ladder is empty, or when any stage's rated ratio is not finite
    /// and positive. The caller validates domain bounds through
    /// [`Self::validate`] first.
    pub fn reanchor_ladder(self, curves: &mut [[f64; 6]]) -> Option<LadderReanchor> {
        if !self.fraction.is_finite()
            || !self.temp_c.is_finite()
            || (RATED_OUTDOOR_TEMP_C - self.temp_c).abs() <= f64::EPSILON
        {
            return None;
        }
        let (maximum, lower_stages) = curves.split_last_mut()?;
        let reference_rated_ratio = Self::rated_ratio(maximum);
        if !reference_rated_ratio.is_finite() || reference_rated_ratio <= 0.0 {
            return None;
        }
        if lower_stages
            .iter()
            .map(Self::rated_ratio)
            .any(|ratio| !ratio.is_finite() || ratio <= 0.0)
        {
            return None;
        }
        let pre_pivot_ratio = self.pre_pivot_ratio(maximum);
        reanchor_curve(maximum, self.fraction, self.temp_c);
        for stage in lower_stages {
            let scale = Self::rated_ratio(stage) / reference_rated_ratio;
            for (coefficient, anchored) in stage.iter_mut().zip(maximum.iter()) {
                *coefficient = anchored * scale;
            }
        }
        Some(LadderReanchor { pre_pivot_ratio })
    }
}

/// Re-anchor one capacity biquadratic to the 47 F-preserving line.
///
/// The curve keeps `C_old(T_i, R)` at the rated outdoor dry-bulb and takes the
/// slope that hits `fraction` at `temp_c` at the rated indoor dry-bulb:
/// `C_new(T_i, T_o) = C_old(T_i, R) + (C_old(T_i_rated, R) - fraction)/(R - temp_c) * (T_o - R)`.
fn reanchor_curve(coeffs: &mut [f64; 6], fraction: f64, temp_c: f64) {
    let rated_capacity = biquadratic(coeffs, RATED_INDOOR_TEMP_C, RATED_OUTDOOR_TEMP_C);
    let slope = (rated_capacity - fraction) / (RATED_OUTDOOR_TEMP_C - temp_c);
    let [a, b, c, d, e, f] = *coeffs;
    let rated_outdoor = RATED_OUTDOOR_TEMP_C;
    let anchor = a + d * rated_outdoor + e * rated_outdoor * rated_outdoor - slope * rated_outdoor;
    *coeffs = [anchor, b + f * rated_outdoor, c, slope, 0.0, 0.0];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hvac::default_curves::{
        ASHP_VARIABLE_HEATING_CAPACITY, MSHP_VARIABLE_HEATING_CAPACITY,
    };

    /// The shipped MSHP variable-speed heating curve, shared with the runtime
    /// default so the ladder tests cannot drift from it.
    const MSHP_CAPACITY: [f64; 6] = MSHP_VARIABLE_HEATING_CAPACITY;

    fn rel_error(a: f64, b: f64) -> f64 {
        (a - b).abs() / b.abs().max(1e-12)
    }

    /// The runtime's curve-corrected ladder: each stage's nominal capacity
    /// scaled by its own curve at the entering conditions, clamped at zero.
    fn curve_corrected_ladder(
        stage_ratios: &[f64],
        curves: &[[f64; 6]],
        t_indoor_c: f64,
        t_outdoor_c: f64,
    ) -> Vec<f64> {
        stage_ratios
            .iter()
            .zip(curves.iter())
            .map(|(ratio, curve)| (ratio * biquadratic(curve, t_indoor_c, t_outdoor_c)).max(0.0))
            .collect()
    }

    #[test]
    fn fahrenheit_rating_points_are_the_expected_si_values() {
        assert!((RATED_OUTDOOR_TEMP_C - 8.333_333_333_333_334).abs() < 1e-12);
        assert!((RATED_INDOOR_TEMP_C - 21.111_111_111_111_11).abs() < 1e-12);
        assert!((H3_OUTDOOR_TEMP_C - -8.333_333_333_333_334).abs() < 1e-12);
    }

    #[test]
    fn reanchor_preserves_rated_capacity_exactly_at_47f() {
        for fraction in [0.2, 0.425, 0.6, 1.0, 1.4] {
            for temp_c in [H3_OUTDOOR_TEMP_C, -15.0, 5.0, 7.0] {
                let anchor = CapacityRetention { fraction, temp_c };
                let original = MSHP_CAPACITY;
                let mut reanchored = [original];
                anchor
                    .reanchor_ladder(&mut reanchored)
                    .expect("a positive rated ratio");
                for t_indoor_c in [15.0, RATED_INDOOR_TEMP_C, 24.0] {
                    let before = biquadratic(&original, t_indoor_c, RATED_OUTDOOR_TEMP_C);
                    let after = biquadratic(&reanchored[0], t_indoor_c, RATED_OUTDOOR_TEMP_C);
                    assert!(
                        rel_error(after, before) < 1e-12,
                        "fraction={fraction} temp_c={temp_c} t_i={t_indoor_c}: \
                         rated 47 F capacity drifted from {before} to {after}"
                    );
                }
            }
        }
    }

    #[test]
    fn reanchor_hits_the_declared_fraction_at_the_retention_temperature() {
        for fraction in [0.2, 0.2628, 0.425, 0.6, 1.0, 1.5] {
            for temp_c in [H3_OUTDOOR_TEMP_C, -15.0, 5.0, 7.0] {
                let anchor = CapacityRetention { fraction, temp_c };
                let mut reanchored = [MSHP_CAPACITY];
                anchor
                    .reanchor_ladder(&mut reanchored)
                    .expect("a positive rated ratio");
                let got = biquadratic(&reanchored[0], RATED_INDOOR_TEMP_C, temp_c);
                assert!(
                    rel_error(got, fraction) < 1e-12,
                    "fraction={fraction} temp_c={temp_c}: curve hit {got} at the \
                     retention temperature, not {fraction}"
                );
            }
        }
    }

    #[test]
    fn reanchor_is_linear_in_outdoor_temperature() {
        let anchor = CapacityRetention {
            fraction: 0.425,
            temp_c: 5.0,
        };
        let mut reanchored = [MSHP_CAPACITY];
        anchor
            .reanchor_ladder(&mut reanchored)
            .expect("a positive rated ratio");
        // The outdoor quadratic and indoor-outdoor cross terms must vanish.
        assert_eq!(reanchored[0][4], 0.0);
        assert_eq!(reanchored[0][5], 0.0);
        // Equal outdoor steps from the pivot give equal capacity steps: the
        // cold-outdoor bowing a uniform coefficient scaling leaves is gone.
        let t_indoor_c = RATED_INDOOR_TEMP_C;
        let step_1 = biquadratic(&reanchored[0], t_indoor_c, RATED_OUTDOOR_TEMP_C - 10.0)
            - biquadratic(&reanchored[0], t_indoor_c, RATED_OUTDOOR_TEMP_C);
        let step_2 = biquadratic(&reanchored[0], t_indoor_c, RATED_OUTDOOR_TEMP_C - 20.0)
            - biquadratic(&reanchored[0], t_indoor_c, RATED_OUTDOOR_TEMP_C - 10.0);
        assert!(
            rel_error(step_1, step_2) < 1e-12,
            "equal outdoor steps must give equal capacity steps; got {step_1} and {step_2}"
        );
    }

    #[test]
    fn reanchor_unifies_the_17f_anchor_with_the_general_form() {
        let mut from_17f = [MSHP_CAPACITY];
        let mut from_general = [MSHP_CAPACITY];
        CapacityRetention::at_17f(0.6)
            .reanchor_ladder(&mut from_17f)
            .expect("a positive rated ratio");
        CapacityRetention {
            fraction: 0.6,
            temp_c: H3_OUTDOOR_TEMP_C,
        }
        .reanchor_ladder(&mut from_general)
        .expect("a positive rated ratio");
        assert_eq!(from_17f, from_general);
        let hit = biquadratic(&from_17f[0], RATED_INDOOR_TEMP_C, H3_OUTDOOR_TEMP_C);
        assert!(
            rel_error(hit, 0.6) < 1e-12,
            "17 F anchor hit {hit}, not 0.6"
        );
    }

    /// Every lower stage becomes the maximum stage's re-anchored curve scaled
    /// by its own rated ratio, so each stage keeps its rated 47 F capacity and
    /// the ladder cannot cross below the retention temperature.
    #[test]
    fn reanchor_scales_lower_stages_to_the_maximum_stage_curve() {
        let anchor = CapacityRetention {
            fraction: 0.2628,
            temp_c: H3_OUTDOOR_TEMP_C,
        };
        let mut curves = ASHP_VARIABLE_HEATING_CAPACITY;
        let rated_ratios: Vec<f64> = curves.iter().map(CapacityRetention::rated_ratio).collect();
        let reference = *rated_ratios.last().expect("four stages");
        anchor
            .reanchor_ladder(&mut curves)
            .expect("a positive anchor");
        for (stage, curve) in curves.iter().enumerate() {
            let scale = rated_ratios[stage] / reference;
            for (coefficient, maximum) in curve.iter().zip(curves[3].iter()) {
                assert!(
                    rel_error(*coefficient, maximum * scale) < 1e-12,
                    "stage {stage} must be the maximum stage's curve scaled by {scale}"
                );
            }
            assert!(
                rel_error(CapacityRetention::rated_ratio(curve), rated_ratios[stage]) < 1e-12,
                "stage {stage} must keep its rated 47 F capacity"
            );
        }
    }

    /// A ladder with a non-positive rated ratio at any stage cannot become a
    /// positive multiple of the maximum curve; it is left untouched.
    #[test]
    fn reanchor_skips_a_non_positive_stage_ratio() {
        for mut curves in [
            [[0.0_f64; 6], [0.0; 6]],
            [[0.0_f64; 6], [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]],
        ] {
            let original = curves;
            assert!(
                CapacityRetention::at_17f(0.6)
                    .reanchor_ladder(&mut curves)
                    .is_none()
            );
            assert_eq!(curves, original);
        }
    }

    /// The 4-stage MSHP ladder's curve-corrected capacity fractions must stay
    /// strictly ascending after the re-anchor, for every valid retention
    /// fraction, so `interpolate_speed_stages`'s `partition_point` invariant
    /// holds. The shipped MSHP ladder carries one shared curve per stage and a
    /// nominal overdrive ladder, so the fractions equal the nominal ratios; the
    /// test guards that the re-anchor cannot disturb them.
    #[test]
    fn reanchor_keeps_the_four_stage_mshp_ladder_strictly_ascending() {
        const STAGE_RATIOS: [f64; 4] = crate::hvac::heat_pump::constants::MSHP_DEFAULT_STAGE_RATIOS;
        let fractions = [0.05, 0.2, 0.2628, 0.425, 0.6, 0.9, 1.2, 1.5];
        let outdoor_temps = [-50.0, -30.0, -15.0, -8.33, 0.0, 7.0];
        for fraction in fractions {
            for temp_c in [H3_OUTDOOR_TEMP_C, -15.0, 5.0, 7.0] {
                let anchor = CapacityRetention { fraction, temp_c };
                let mut curves = [MSHP_CAPACITY; 4];
                anchor
                    .reanchor_ladder(&mut curves)
                    .expect("a positive anchor");
                for t_indoor_c in [15.0, RATED_INDOOR_TEMP_C, 24.0] {
                    for t_outdoor_c in outdoor_temps {
                        let corrected =
                            curve_corrected_ladder(&STAGE_RATIOS, &curves, t_indoor_c, t_outdoor_c);
                        let max = corrected[3];
                        if max <= 0.0 {
                            continue;
                        }
                        let stage_fractions: Vec<f64> = corrected.iter().map(|c| c / max).collect();
                        assert!(
                            stage_fractions.windows(2).all(|w| w[1] > w[0]),
                            "fraction={fraction} temp_c={temp_c} t_i={t_indoor_c} \
                             t_o={t_outdoor_c}: MSHP stage fractions must stay strictly \
                             ascending, got {stage_fractions:?}"
                        );
                    }
                }
            }
        }
    }

    /// The shipped 4-stage ASHP variable-speed curves differ per stage, so
    /// pivoting each independently would let the higher stages fall past a
    /// lower stage below the retention temperature. The ladder re-anchor keeps
    /// it strictly ascending wherever the ladder delivers positive capacity.
    #[test]
    fn reanchor_keeps_the_four_stage_ashp_ladder_strictly_ascending() {
        const STAGE_RATIOS: [f64; 4] = [0.33, 0.56, 1.0, 1.17];
        for fraction in [0.425, 0.05, 0.2, 0.2628, 0.6, 0.9, 1.2, 1.5] {
            for temp_c in [-15.0, H3_OUTDOOR_TEMP_C, 5.0, 7.0] {
                let anchor = CapacityRetention { fraction, temp_c };
                let mut curves = ASHP_VARIABLE_HEATING_CAPACITY;
                anchor
                    .reanchor_ladder(&mut curves)
                    .expect("a positive anchor");
                for t_indoor_c in [15.0, RATED_INDOOR_TEMP_C, 24.0] {
                    for t_outdoor_c in [-50.0, -30.0, -15.0, -8.33, 0.0, 7.0] {
                        let corrected =
                            curve_corrected_ladder(&STAGE_RATIOS, &curves, t_indoor_c, t_outdoor_c);
                        let max = corrected[3];
                        if max <= 0.0 {
                            continue;
                        }
                        let stage_fractions: Vec<f64> = corrected.iter().map(|c| c / max).collect();
                        assert!(
                            stage_fractions.windows(2).all(|w| w[1] > w[0]),
                            "fraction={fraction} temp_c={temp_c} t_i={t_indoor_c} \
                             t_o={t_outdoor_c}: ASHP stage fractions must stay strictly \
                             ascending, got {stage_fractions:?} from {corrected:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn validate_accepts_the_domain_and_rejects_outside_it() {
        for (fraction, temp_c) in [
            (0.1, -50.0),
            (0.425, 5.0),
            (1.5, 7.0),
            (1.0, H3_OUTDOOR_TEMP_C),
        ] {
            CapacityRetention { fraction, temp_c }
                .validate()
                .unwrap_or_else(|e| panic!("({fraction}, {temp_c}) must validate: {e}"));
        }
        for (fraction, temp_c) in [
            (0.0, 5.0),
            (-0.1, 5.0),
            (1.500_001, 5.0),
            (f64::NAN, 5.0),
            (f64::INFINITY, 5.0),
            (0.5, -50.001),
            (0.5, 7.001),
            (0.5, f64::NAN),
        ] {
            assert!(
                CapacityRetention { fraction, temp_c }.validate().is_err(),
                "({fraction}, {temp_c}) must be rejected"
            );
        }
    }

    #[test]
    fn reanchor_skips_non_finite_and_pivot_valued_anchors() {
        for anchor in [
            CapacityRetention {
                fraction: 0.6,
                temp_c: RATED_OUTDOOR_TEMP_C,
            },
            CapacityRetention {
                fraction: f64::NAN,
                temp_c: H3_OUTDOOR_TEMP_C,
            },
            CapacityRetention {
                fraction: f64::INFINITY,
                temp_c: H3_OUTDOOR_TEMP_C,
            },
            CapacityRetention {
                fraction: 0.6,
                temp_c: f64::NAN,
            },
        ] {
            let mut curves = [MSHP_CAPACITY];
            let original = curves;
            assert!(
                anchor.reanchor_ladder(&mut curves).is_none(),
                "anchor {anchor:?} must fail closed"
            );
            assert_eq!(
                curves, original,
                "failed reanchor must leave curves untouched"
            );
        }
    }
}
