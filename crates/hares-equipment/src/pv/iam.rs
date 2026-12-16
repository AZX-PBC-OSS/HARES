//! Optical incidence-angle modifier (IAM) models for PV arrays.
//!
//! An incidence-angle modifier scales the beam, sky-diffuse and
//! ground-reflected irradiance a module's cover reflects away at oblique
//! angles. [`PvIamConfig`] is the typed, serializable configuration;
//! [`ResolvedIam`] is the step-invariant model resolved once at
//! initialisation. Every evaluation method is allocation-free.
//!
//! Three models are offered:
//!
//! - [`PvIamConfig::MartinRuiz`]: the closed-form Martin & Ruiz (2001/2013)
//!   fit (IEC 61853-3:2018), with an exact Taylor expansion of the
//!   angle-integrated terms near `beta = 0` and `beta = pi`.
//! - [`PvIamConfig::Physical`]: the singularity-free De Soto, Klein &
//!   Beckman (2006) unpolarized Fresnel plus Beer-Lambert transmittance,
//!   paired with the Brandemuehl & Beckman (1980) effective diffuse and
//!   ground incidence angles (Duffie & Beckman, Chapter 5.4).
//! - [`PvIamConfig::Tabulated`]: linear interpolation of a measured
//!   `(aoi_deg, iam)` curve, using the same Brandemuehl & Beckman effective
//!   angles for the diffuse and ground components.
//!
//! For a downward-facing rear surface (`tilt_deg > 90`), the diffuse and
//! ground effective angles are evaluated at the supplementary tilt
//! `180 - tilt` with the sky and ground roles swapped, matching the
//! rear-plane convention the bifacial model uses.

use hares_types::HaresError;
use serde::{Deserialize, Serialize};

const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

/// Below this angle (radians) the Martin & Ruiz angle-integrated terms use
/// their Taylor expansion instead of the `0/0` closed form.
const MARTIN_RUIZ_TAYLOR_THRESHOLD: f64 = 1e-4;

fn default_martin_ruiz_a_r() -> f64 {
    // c-Si glass, Martin & Ruiz (2001).
    0.16
}

fn default_pv_refractive_index() -> f64 {
    // De Soto, Klein & Beckman (2006).
    1.526
}

fn default_pv_extinction_coeff_per_m() -> f64 {
    4.0
}

fn default_pv_cover_thickness_m() -> f64 {
    0.002
}

/// Typed incidence-angle-modifier configuration.
///
/// The internally tagged `model` key selects the variant. `deny_unknown_fields`
/// makes an unrecognised key a configuration error rather than a silently
/// ignored one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case", deny_unknown_fields)]
pub enum PvIamConfig {
    /// No incidence-angle modifier: every component passes unattenuated.
    None {},
    /// Martin & Ruiz (2001/2013) closed-form fit.
    MartinRuiz {
        #[serde(default = "default_martin_ruiz_a_r")]
        a_r: f64,
    },
    /// De Soto, Klein & Beckman (2006) physical cover transmittance.
    Physical {
        #[serde(default = "default_pv_refractive_index")]
        n: f64,
        #[serde(default = "default_pv_extinction_coeff_per_m")]
        k_per_m: f64,
        #[serde(default = "default_pv_cover_thickness_m")]
        thickness_m: f64,
    },
    /// A measured beam-IAM curve: `(aoi_deg, iam)` pairs with strictly
    /// ascending AOI in `[0, 90]` and IAM in `[0, 1]`.
    Tabulated { points: Vec<(f64, f64)> },
}

impl PvIamConfig {
    /// Validate the model's parameters, failing closed on any non-finite or
    /// out-of-domain value.
    pub fn validate(&self) -> Result<(), HaresError> {
        match self {
            Self::None {} => Ok(()),
            Self::MartinRuiz { a_r } => {
                if !a_r.is_finite() || *a_r <= 0.0 || *a_r > 1.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV IAM martin_ruiz a_r must be finite and within (0, 1], got {a_r}"
                    )));
                }
                Ok(())
            }
            Self::Physical {
                n,
                k_per_m,
                thickness_m,
            } => {
                if !n.is_finite() || *n < 1.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV IAM physical n must be finite and >= 1.0, got {n}"
                    )));
                }
                if !k_per_m.is_finite() || *k_per_m < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV IAM physical k_per_m must be finite and >= 0, got {k_per_m}"
                    )));
                }
                if !thickness_m.is_finite() || *thickness_m < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV IAM physical thickness_m must be finite and >= 0, got {thickness_m}"
                    )));
                }
                Ok(())
            }
            Self::Tabulated { points } => validate_tabulated(points),
        }
    }

    /// Resolve the configuration into a step-invariant model.
    pub fn resolve(&self) -> Result<ResolvedIam, HaresError> {
        self.validate()?;
        let model = match self {
            Self::None {} => IamModel::None,
            Self::MartinRuiz { a_r } => IamModel::MartinRuiz {
                inv_denom: 1.0 / (1.0 - libm::exp(-1.0 / a_r)),
                c1: 4.0 / (3.0 * std::f64::consts::PI),
                c2: 0.5 * a_r - 0.154,
                a_r: *a_r,
            },
            Self::Physical {
                n,
                k_per_m,
                thickness_m,
            } => {
                let k_l = k_per_m * thickness_m;
                IamModel::Physical {
                    n: *n,
                    k_l,
                    tau0: physical_tau(k_l, *n, 0.0),
                }
            }
            Self::Tabulated { points } => IamModel::Tabulated {
                points: points.clone(),
            },
        };
        Ok(ResolvedIam { model })
    }
}

fn validate_tabulated(points: &[(f64, f64)]) -> Result<(), HaresError> {
    if points.len() < 2 {
        return Err(HaresError::Equipment(
            "PV IAM tabulated points must contain at least two entries".to_string(),
        ));
    }
    let mut previous_aoi: Option<f64> = None;
    for (index, (aoi_deg, iam)) in points.iter().enumerate() {
        if !aoi_deg.is_finite() || !(0.0..=90.0).contains(aoi_deg) {
            return Err(HaresError::Equipment(format!(
                "PV IAM tabulated points[{index}].aoi_deg must be finite and within [0, 90], \
                 got {aoi_deg}"
            )));
        }
        if !iam.is_finite() || !(0.0..=1.0).contains(iam) {
            return Err(HaresError::Equipment(format!(
                "PV IAM tabulated points[{index}].iam must be finite and within [0, 1], got {iam}"
            )));
        }
        if let Some(previous) = previous_aoi
            && *aoi_deg <= previous
        {
            return Err(HaresError::Equipment(format!(
                "PV IAM tabulated points must have strictly ascending aoi_deg, got {aoi_deg} \
                 after {previous}"
            )));
        }
        if *aoi_deg == 0.0 && *iam != 1.0 {
            return Err(HaresError::Equipment(format!(
                "PV IAM tabulated points at aoi_deg 0 must have iam 1.0, got {iam}"
            )));
        }
        if *aoi_deg == 90.0 && *iam != 0.0 {
            return Err(HaresError::Equipment(format!(
                "PV IAM tabulated points at aoi_deg 90 must have iam 0.0, got {iam}"
            )));
        }
        previous_aoi = Some(*aoi_deg);
    }
    Ok(())
}

/// The step-invariant incidence-angle modifier.
///
/// `beam` evaluates at an angle of incidence, `diffuse` and `ground` at a
/// surface tilt. All three are allocation-free and total: an out-of-domain
/// angle yields the physically correct endpoint (zero beam beyond grazing)
/// rather than a NaN.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedIam {
    model: IamModel,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum IamModel {
    #[default]
    None,
    MartinRuiz {
        a_r: f64,
        inv_denom: f64,
        c1: f64,
        c2: f64,
    },
    Physical {
        n: f64,
        k_l: f64,
        tau0: f64,
    },
    Tabulated {
        points: Vec<(f64, f64)>,
    },
}

impl ResolvedIam {
    /// Whether this model attenuates any component (i.e. is not `None`).
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self.model, IamModel::None)
    }

    /// The beam incidence-angle modifier at an angle of incidence `[rad]`.
    #[must_use]
    pub fn beam(&self, aoi_rad: f64) -> f64 {
        match &self.model {
            IamModel::None => 1.0,
            IamModel::MartinRuiz { a_r, inv_denom, .. } => {
                if !aoi_rad.is_finite() || aoi_rad >= std::f64::consts::FRAC_PI_2 {
                    return 0.0;
                }
                (1.0 - libm::exp(-libm::cos(aoi_rad) / a_r)) * inv_denom
            }
            IamModel::Physical { n, k_l, tau0 } => {
                if !aoi_rad.is_finite() || aoi_rad >= std::f64::consts::FRAC_PI_2 {
                    return 0.0;
                }
                physical_tau(*k_l, *n, aoi_rad) / tau0
            }
            IamModel::Tabulated { points } => {
                if !aoi_rad.is_finite() {
                    return 0.0;
                }
                tabulated_beam(points, aoi_rad / DEG_TO_RAD)
            }
        }
    }

    /// The sky-diffuse incidence-angle modifier at a surface tilt `[rad]`.
    #[must_use]
    pub fn diffuse(&self, tilt_rad: f64) -> f64 {
        match &self.model {
            IamModel::None => 1.0,
            IamModel::MartinRuiz { a_r, c1, c2, .. } => {
                let x = martin_ruiz_diffuse_term(tilt_rad);
                1.0 - libm::exp(-(c1 * x + c2 * x * x) / a_r)
            }
            IamModel::Physical { .. } | IamModel::Tabulated { .. } => {
                self.beam(brandemuehl_beckman_angle(tilt_rad, Component::Diffuse))
            }
        }
    }

    /// The ground-reflected incidence-angle modifier at a surface tilt `[rad]`.
    #[must_use]
    pub fn ground(&self, tilt_rad: f64) -> f64 {
        match &self.model {
            IamModel::None => 1.0,
            IamModel::MartinRuiz { a_r, c1, c2, .. } => {
                let y = martin_ruiz_ground_term(tilt_rad);
                1.0 - libm::exp(-(c1 * y + c2 * y * y) / a_r)
            }
            IamModel::Physical { .. } | IamModel::Tabulated { .. } => {
                self.beam(brandemuehl_beckman_angle(tilt_rad, Component::Ground))
            }
        }
    }
}

/// The De Soto, Klein & Beckman (2006) unpolarized cover transmittance at an
/// angle of incidence `[rad]`, singularity-free down to `theta = 0`.
fn physical_tau(k_l: f64, n: f64, aoi_rad: f64) -> f64 {
    let cos_theta = libm::cos(aoi_rad);
    let sin_theta = libm::sin(aoi_rad);
    let cos_theta_t = (1.0 - sin_theta * sin_theta / (n * n)).max(0.0).sqrt();
    let rs_num = cos_theta - n * cos_theta_t;
    let rs_den = cos_theta + n * cos_theta_t;
    let rp_num = n * cos_theta - cos_theta_t;
    let rp_den = n * cos_theta + cos_theta_t;
    let r_s = (rs_num / rs_den) * (rs_num / rs_den);
    let r_p = (rp_num / rp_den) * (rp_num / rp_den);
    let beer_lambert = libm::exp(-k_l / cos_theta_t);
    beer_lambert * (1.0 - 0.5 * (r_s + r_p))
}

/// The Martin & Ruiz angle-integrated sky-diffuse term `X(beta)`, exact at
/// both endpoints through the complementary ground term.
fn martin_ruiz_diffuse_term(tilt_rad: f64) -> f64 {
    libm::sin(tilt_rad) + martin_ruiz_ground_ratio(std::f64::consts::PI - tilt_rad)
}

/// The Martin & Ruiz angle-integrated ground-reflected term `Y(beta)`.
fn martin_ruiz_ground_term(tilt_rad: f64) -> f64 {
    libm::sin(tilt_rad) + martin_ruiz_ground_ratio(tilt_rad)
}

/// `(x - sin x) / (1 - cos x)`, the Martin & Ruiz ratio that is `0/0` at
/// `x = 0`. The Taylor expansion `x/3 + x^3/90` is exact to machine
/// precision across the threshold.
fn martin_ruiz_ground_ratio(x: f64) -> f64 {
    if x < MARTIN_RUIZ_TAYLOR_THRESHOLD {
        x / 3.0 + x * x * x / 90.0
    } else {
        (x - libm::sin(x)) / (1.0 - libm::cos(x))
    }
}

#[derive(Clone, Copy)]
enum Component {
    Diffuse,
    Ground,
}

/// The Brandemuehl & Beckman (1980) effective incidence angle `[rad]` for a
/// tilted surface's sky-diffuse or ground-reflected component.
///
/// For a downward-facing rear surface (`tilt_rad > pi/2`) the supplementary
/// tilt `pi - tilt` is used with the sky and ground roles swapped.
fn brandemuehl_beckman_angle(tilt_rad: f64, component: Component) -> f64 {
    let (tilt_deg, swapped) = if tilt_rad > std::f64::consts::FRAC_PI_2 {
        (
            (std::f64::consts::PI - tilt_rad) / DEG_TO_RAD,
            true, // sky and ground swap on the rear plane
        )
    } else {
        (tilt_rad / DEG_TO_RAD, false)
    };
    let diffuse = matches!(component, Component::Diffuse) != swapped;
    let effective_deg = if diffuse {
        59.7 - 0.1388 * tilt_deg + 0.001497 * tilt_deg * tilt_deg
    } else {
        90.0 - 0.5788 * tilt_deg + 0.002693 * tilt_deg * tilt_deg
    };
    effective_deg * DEG_TO_RAD
}

/// Linear interpolation of a validated tabulated beam curve. Below the first
/// AOI the first value clamps; above the last AOI the curve ramps to
/// `(90, 0)`.
fn tabulated_beam(points: &[(f64, f64)], aoi_deg: f64) -> f64 {
    if aoi_deg >= 90.0 {
        return 0.0;
    }
    let first = points[0];
    if aoi_deg <= first.0 {
        return first.1;
    }
    let last = points[points.len() - 1];
    if aoi_deg >= last.0 {
        if last.0 >= 90.0 {
            return last.1;
        }
        let fraction = (aoi_deg - last.0) / (90.0 - last.0);
        return last.1 + fraction * (0.0 - last.1);
    }
    let index = points.partition_point(|point| point.0 <= aoi_deg) - 1;
    let (aoi0, iam0) = points[index];
    let (aoi1, iam1) = points[index + 1];
    iam0 + (iam1 - iam0) * (aoi_deg - aoi0) / (aoi1 - aoi0)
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

    fn martin_ruiz() -> ResolvedIam {
        PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap()
    }

    fn physical() -> ResolvedIam {
        PvIamConfig::Physical {
            n: 1.526,
            k_per_m: 4.0,
            thickness_m: 0.002,
        }
        .resolve()
        .unwrap()
    }

    #[test]
    fn none_is_inactive_and_passes_every_component() {
        let iam = PvIamConfig::None {}.resolve().unwrap();
        assert!(!iam.is_active());
        for aoi_deg in [0.0, 30.0, 60.0, 89.0] {
            assert_eq!(iam.beam(aoi_deg * DEG_TO_RAD), 1.0);
        }
        for tilt_deg in [0.0, 45.0, 90.0, 135.0, 180.0] {
            assert_eq!(iam.diffuse(tilt_deg * DEG_TO_RAD), 1.0);
            assert_eq!(iam.ground(tilt_deg * DEG_TO_RAD), 1.0);
        }
    }

    #[test]
    fn martin_ruiz_beam_matches_the_closed_form_and_hits_its_endpoints() {
        let iam = martin_ruiz();
        assert!(iam.is_active());
        assert_eq!(iam.beam(0.0), 1.0);
        // Reference value at 60 degrees, a_r = 0.16.
        approx(iam.beam(60.0 * DEG_TO_RAD), 0.957_91, 1e-4);
        assert_eq!(iam.beam(90.0 * DEG_TO_RAD), 0.0);
        assert_eq!(iam.beam(120.0 * DEG_TO_RAD), 0.0);
    }

    #[test]
    fn martin_ruiz_beam_decreases_monotonically_with_angle() {
        let iam = martin_ruiz();
        let mut previous = iam.beam(0.0);
        for step in 1..=90 {
            let value = iam.beam(step as f64 * DEG_TO_RAD);
            assert!(
                value <= previous + 1e-12,
                "beam IAM rose at {step} deg: {previous} -> {value}"
            );
            previous = value;
        }
    }

    #[test]
    fn martin_ruiz_diffuse_and_ground_are_bounded_and_complementary() {
        let iam = martin_ruiz();
        // The ground term vanishes at a horizontal rear and the diffuse term
        // vanishes at a downward-facing rear; the two are complementary.
        approx(iam.ground(0.0), 0.0, 1e-12);
        approx(iam.diffuse(std::f64::consts::PI), 0.0, 1e-12);
        for step in 0..=180 {
            let tilt = step as f64 * DEG_TO_RAD;
            let diffuse = iam.diffuse(tilt);
            let ground = iam.ground(tilt);
            assert!(
                (0.0..=1.0).contains(&diffuse),
                "diffuse {diffuse} at {step}"
            );
            assert!((0.0..=1.0).contains(&ground), "ground {ground} at {step}");
            approx(diffuse, iam.ground(std::f64::consts::PI - tilt), 1e-12);
        }
    }

    #[test]
    fn martin_ruiz_angle_integrals_are_finite_through_the_singular_endpoints() {
        let iam = martin_ruiz();
        // The exact Taylor expansion must keep the endpoints finite and
        // continuous with the neighbouring angle.
        for tilt in [0.0, 1e-9, 1e-5, 1e-4, 1e-3] {
            assert!(iam.ground(tilt).is_finite());
            assert!(iam.diffuse(std::f64::consts::PI - tilt).is_finite());
        }
        approx(iam.ground(0.0), 0.0, 1e-12);
        approx(iam.diffuse(std::f64::consts::PI), 0.0, 1e-12);
    }

    #[test]
    fn physical_beam_matches_the_fresnel_reference_and_hits_its_endpoints() {
        let iam = physical();
        assert_eq!(iam.beam(0.0), 1.0);
        approx(iam.beam(60.0 * DEG_TO_RAD), 0.945_99, 1e-4);
        assert_eq!(iam.beam(90.0 * DEG_TO_RAD), 0.0);
        // No 0/0 at normal incidence.
        assert!(iam.beam(0.0).is_finite());
        assert!(iam.beam(1e-12).is_finite());
    }

    #[test]
    fn physical_beam_decreases_monotonically_with_angle() {
        let iam = physical();
        let mut previous = iam.beam(0.0);
        for step in 1..=90 {
            let value = iam.beam(step as f64 * DEG_TO_RAD);
            assert!(
                value <= previous + 1e-12,
                "physical beam IAM rose at {step} deg: {previous} -> {value}"
            );
            previous = value;
        }
    }

    #[test]
    fn physical_diffuse_and_ground_use_effective_angles_with_a_rear_swap() {
        let iam = physical();
        // Front-facing diffuse uses the diffuse effective angle.
        approx(
            iam.diffuse(30.0 * DEG_TO_RAD),
            iam.beam((59.7 - 0.1388 * 30.0 + 0.001497 * 900.0) * DEG_TO_RAD),
            1e-12,
        );
        // A downward rear (tilt 150) evaluates at the supplementary tilt 30
        // with sky and ground swapped.
        approx(
            iam.diffuse(150.0 * DEG_TO_RAD),
            iam.beam((90.0 - 0.5788 * 30.0 + 0.002693 * 900.0) * DEG_TO_RAD),
            1e-12,
        );
        approx(
            iam.ground(150.0 * DEG_TO_RAD),
            iam.beam((59.7 - 0.1388 * 30.0 + 0.001497 * 900.0) * DEG_TO_RAD),
            1e-12,
        );
    }

    #[test]
    fn tabulated_interpolates_clamps_and_ramps_to_grazing() {
        let iam = PvIamConfig::Tabulated {
            points: vec![(0.0, 1.0), (30.0, 0.98), (60.0, 0.9)],
        }
        .resolve()
        .unwrap();
        assert_eq!(iam.beam(0.0), 1.0);
        approx(iam.beam(15.0 * DEG_TO_RAD), 0.99, 1e-12);
        approx(iam.beam(45.0 * DEG_TO_RAD), 0.94, 1e-12);
        assert_eq!(iam.beam(60.0 * DEG_TO_RAD), 0.9);
        // Beyond the last knot the curve ramps linearly to (90, 0).
        approx(iam.beam(75.0 * DEG_TO_RAD), 0.45, 1e-12);
        assert_eq!(iam.beam(90.0 * DEG_TO_RAD), 0.0);
        // Beyond grazing the beam is zero, not a negative extrapolation.
        assert_eq!(iam.beam(100.0 * DEG_TO_RAD), 0.0);
    }

    #[test]
    fn tabulated_clamps_below_the_first_angle() {
        let iam = PvIamConfig::Tabulated {
            points: vec![(10.0, 0.99), (80.0, 0.2)],
        }
        .resolve()
        .unwrap();
        assert_eq!(iam.beam(0.0), 0.99);
        assert_eq!(iam.beam(5.0 * DEG_TO_RAD), 0.99);
    }

    #[test]
    fn tabulated_diffuse_and_ground_reuse_the_effective_angles() {
        let iam = PvIamConfig::Tabulated {
            points: vec![(0.0, 1.0), (90.0, 0.0)],
        }
        .resolve()
        .unwrap();
        // With the identity ramp, the effective-angle evaluation equals the
        // cosine of the effective angle.
        let effective = (59.7 - 0.1388 * 30.0 + 0.001497 * 900.0) * DEG_TO_RAD;
        approx(
            iam.diffuse(30.0 * DEG_TO_RAD),
            1.0 - effective / std::f64::consts::FRAC_PI_2,
            1e-9,
        );
    }

    #[test]
    fn martin_ruiz_rejects_out_of_range_parameters() {
        for a_r in [0.0, -0.1, 1.1, f64::NAN, f64::INFINITY] {
            let err = PvIamConfig::MartinRuiz { a_r }
                .validate()
                .expect_err("out-of-range a_r must be rejected");
            assert!(err.to_string().contains("a_r"), "{err}");
        }
    }

    #[test]
    fn physical_rejects_out_of_range_parameters() {
        assert!(
            PvIamConfig::Physical {
                n: 0.9,
                k_per_m: 4.0,
                thickness_m: 0.002,
            }
            .validate()
            .is_err()
        );
        assert!(
            PvIamConfig::Physical {
                n: 1.5,
                k_per_m: -1.0,
                thickness_m: 0.002,
            }
            .validate()
            .is_err()
        );
        assert!(
            PvIamConfig::Physical {
                n: 1.5,
                k_per_m: 4.0,
                thickness_m: -0.001,
            }
            .validate()
            .is_err()
        );
        assert!(
            PvIamConfig::Physical {
                n: f64::NAN,
                k_per_m: 4.0,
                thickness_m: 0.002,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn tabulated_rejects_malformed_curves() {
        let cases = vec![
            vec![(0.0, 1.0)],
            vec![(0.0, 0.9), (30.0, 0.8)],
            vec![(30.0, 0.8), (0.0, 1.0)],
            vec![(0.0, 1.0), (0.0, 0.9)],
            vec![(0.0, 1.0), (91.0, 0.0)],
            vec![(0.0, 1.0), (30.0, 1.1)],
            vec![(0.0, 1.0), (30.0, -0.1)],
            vec![(0.0, 1.0), (90.0, 0.5)],
            vec![(0.0, 1.0), (f64::NAN, 0.5)],
        ];
        for points in cases {
            assert!(
                PvIamConfig::Tabulated {
                    points: points.clone()
                }
                .validate()
                .is_err(),
                "{points:?} must be rejected"
            );
        }
    }

    #[test]
    fn resolved_models_evaluate_without_allocating() {
        let models = [
            PvIamConfig::None {}.resolve().unwrap(),
            martin_ruiz(),
            physical(),
            PvIamConfig::Tabulated {
                points: vec![(0.0, 1.0), (60.0, 0.9)],
            }
            .resolve()
            .unwrap(),
        ];
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        for model in &models {
            for step in 0..=180 {
                let angle = step as f64 * DEG_TO_RAD;
                std::hint::black_box(model.beam(angle));
                std::hint::black_box(model.diffuse(angle));
                std::hint::black_box(model.ground(angle));
            }
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        assert_eq!(after, before, "resolved IAM evaluation allocated");
    }

    #[test]
    fn every_variant_round_trips_through_serde() {
        let configs = [
            PvIamConfig::None {},
            PvIamConfig::MartinRuiz { a_r: 0.21 },
            PvIamConfig::Physical {
                n: 1.5,
                k_per_m: 3.0,
                thickness_m: 0.003,
            },
            PvIamConfig::Tabulated {
                points: vec![(0.0, 1.0), (60.0, 0.9)],
            },
        ];
        for config in configs {
            let value = serde_json::to_value(&config).unwrap();
            let recovered: PvIamConfig = serde_json::from_value(value).unwrap();
            assert_eq!(recovered, config);
        }
    }

    #[test]
    fn defaults_apply_and_unknown_fields_are_rejected() {
        let config: PvIamConfig = serde_json::from_value(serde_json::json!({
            "model": "martin_ruiz"
        }))
        .unwrap();
        assert_eq!(config, PvIamConfig::MartinRuiz { a_r: 0.16 });
        assert!(
            serde_json::from_value::<PvIamConfig>(serde_json::json!({
                "model": "martin_ruiz",
                "a_r": 0.16,
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<PvIamConfig>(serde_json::json!({"model": "unknown"})).is_err()
        );
    }
}
