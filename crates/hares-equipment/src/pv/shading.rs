//! Typed PV shading configuration and the tilted-plane sky-diffuse view
//! ratio.
//!
//! A [`PvShadingConfig`] is resolved once per array at initialisation into a
//! [`ResolvedShading`], which separates the direct beam from the isotropic
//! sky diffuse and the ground-reflected components. The sky-diffuse
//! reduction is the tilted-plane view factor of Dozier & Frew (1990),
//! Eq. (7b) (also Liu & Jordan 1960), the same isotropic ratio EnergyPlus
//! computes in `SolarShading.cc::SkyDifSolarShading` and SAM PVWatts v7
//! applies in `cmod_pvwattsv7.cpp:921-927`. The aggregate Perez diffuse
//! HARES receives is scaled by this single ratio, matching SAM's
//! approximation rather than splitting circumsolar and horizon-brightening
//! components (out of scope here).

use hares_types::HaresError;
use serde::{Deserialize, Serialize};

/// The number of midpoint quadrature steps used to integrate the tilted-plane
/// sky view factor: one step per degree. The analytic reference pins resolve
/// to well within their stated tolerances at this resolution.
const SKY_VIEW_QUADRATURE_STEPS: usize = 360;

const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;
const HALF_PI: f64 = std::f64::consts::FRAC_PI_2;

/// Typed shading configuration for a PV array.
///
/// The internally tagged `model` key selects the variant. View factors are
/// carried only by the geometric variants ([`Self::Obstruction`] and
/// [`Self::Horizon`]), so `none`, `fixed` and `monthly` stay unambiguous.
/// `deny_unknown_fields` makes an unrecognised key a configuration error
/// rather than a silently ignored one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case", deny_unknown_fields)]
pub enum PvShadingConfig {
    /// No shading applied (default). Identical to the unshaded behavior.
    None {},
    /// A constant annual shading loss. `annual_fraction` is the shaded
    /// fraction in [0, 1] applied uniformly to beam, diffuse and ground.
    Fixed { annual_fraction: f64 },
    /// Per-month shading fractions `[Jan..Dec]`, each the shaded fraction in
    /// [0, 1] applied uniformly to beam, diffuse and ground.
    Monthly { fractions: [f64; 12] },
    /// A single obstruction defined by azimuth center, elevation and angular
    /// width. The sun's beam is blocked while it sits within the width and
    /// below the elevation.
    Obstruction {
        azimuth_deg: f64,
        elevation_deg: f64,
        width_deg: f64,
        /// Explicit isotropic sky-diffuse view factor in [0, 1]. Absent
        /// derives it from the geometry with [`tilted_sky_view_ratio`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sky_view_factor: Option<f64>,
        /// Explicit ground-reflected view factor in [0, 1]. Absent means
        /// the full ground hemisphere (1.0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ground_view_factor: Option<f64>,
    },
    /// An arbitrary horizon profile as strictly ascending
    /// `(azimuth_deg, elevation_deg)` points. The sun's beam is blocked while
    /// it sits below the linearly interpolated horizon line.
    Horizon {
        points: Vec<(f64, f64)>,
        /// Explicit isotropic sky-diffuse view factor in [0, 1]. Absent
        /// derives it from the geometry with [`tilted_sky_view_ratio`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sky_view_factor: Option<f64>,
        /// Explicit ground-reflected view factor in [0, 1]. Absent means
        /// the full ground hemisphere (1.0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ground_view_factor: Option<f64>,
    },
}

impl Default for PvShadingConfig {
    fn default() -> Self {
        Self::None {}
    }
}

impl PvShadingConfig {
    /// Validate the configuration, failing closed on any out-of-range or
    /// non-finite value rather than silently clamping.
    pub fn validate(&self) -> Result<(), HaresError> {
        match self {
            Self::None {} => Ok(()),
            Self::Fixed { annual_fraction } => {
                validate_fraction("annual_fraction", *annual_fraction)
            }
            Self::Monthly { fractions } => {
                for (month, fraction) in fractions.iter().enumerate() {
                    validate_fraction(&format!("fractions[{month}]"), *fraction)?;
                }
                Ok(())
            }
            Self::Obstruction {
                azimuth_deg,
                elevation_deg,
                width_deg,
                sky_view_factor,
                ground_view_factor,
            } => {
                validate_azimuth("azimuth_deg", *azimuth_deg)?;
                validate_elevation("elevation_deg", *elevation_deg)?;
                if !width_deg.is_finite() || !(0.0..=360.0).contains(width_deg) {
                    return Err(HaresError::Equipment(format!(
                        "PV shading width_deg must be finite and within [0, 360], got {width_deg}"
                    )));
                }
                validate_optional_view_factor("sky_view_factor", sky_view_factor)?;
                validate_optional_view_factor("ground_view_factor", ground_view_factor)?;
                Ok(())
            }
            Self::Horizon {
                points,
                sky_view_factor,
                ground_view_factor,
            } => {
                if points.is_empty() {
                    return Err(HaresError::Equipment(
                        "PV horizon shading points must not be empty".to_string(),
                    ));
                }
                let mut previous_azimuth: Option<f64> = None;
                for (index, (azimuth_deg, elevation_deg)) in points.iter().enumerate() {
                    validate_azimuth(&format!("points[{index}].azimuth_deg"), *azimuth_deg)?;
                    validate_elevation(&format!("points[{index}].elevation_deg"), *elevation_deg)?;
                    if let Some(previous) = previous_azimuth
                        && *azimuth_deg <= previous
                    {
                        return Err(HaresError::Equipment(format!(
                            "PV horizon shading points must have strictly ascending azimuths, \
                             got {azimuth_deg} after {previous}"
                        )));
                    }
                    previous_azimuth = Some(*azimuth_deg);
                }
                validate_optional_view_factor("sky_view_factor", sky_view_factor)?;
                validate_optional_view_factor("ground_view_factor", ground_view_factor)?;
                Ok(())
            }
        }
    }

    /// Resolve the configuration against an array's tilt and azimuth,
    /// precomputing the step-independent diffuse and ground view factors.
    pub fn resolve(
        &self,
        array_tilt_deg: f64,
        array_azimuth_deg: f64,
    ) -> Result<ResolvedShading, HaresError> {
        self.validate()?;
        let (kind, diffuse_factor, ground_factor) = match self {
            Self::None {} => (ResolvedKind::None, 1.0, 1.0),
            Self::Fixed { annual_fraction } => (
                ResolvedKind::Uniform {
                    factor: 1.0 - annual_fraction,
                },
                1.0,
                1.0,
            ),
            Self::Monthly { fractions } => {
                let mut factors = [1.0_f64; 12];
                for (factor, fraction) in factors.iter_mut().zip(fractions) {
                    *factor = 1.0 - fraction;
                }
                (ResolvedKind::Monthly { factors }, 1.0, 1.0)
            }
            Self::Obstruction {
                azimuth_deg,
                elevation_deg,
                width_deg,
                sky_view_factor,
                ground_view_factor,
            } => resolve_geometric(
                HorizonGeometry::Obstruction {
                    azimuth_deg: *azimuth_deg,
                    elevation_deg: *elevation_deg,
                    width_deg: *width_deg,
                },
                array_tilt_deg,
                array_azimuth_deg,
                *sky_view_factor,
                *ground_view_factor,
            ),
            Self::Horizon {
                points,
                sky_view_factor,
                ground_view_factor,
            } => resolve_geometric(
                HorizonGeometry::Horizon {
                    points: points.clone(),
                },
                array_tilt_deg,
                array_azimuth_deg,
                *sky_view_factor,
                *ground_view_factor,
            ),
        };
        Ok(ResolvedShading {
            kind,
            diffuse_factor,
            ground_factor,
        })
    }
}

/// Resolve a geometric shading model: derive the isotropic sky view factor
/// from the geometry when no explicit override is supplied.
fn resolve_geometric(
    horizon: HorizonGeometry,
    array_tilt_deg: f64,
    array_azimuth_deg: f64,
    sky_view_factor: Option<f64>,
    ground_view_factor: Option<f64>,
) -> (ResolvedKind, f64, f64) {
    let diffuse_factor = sky_view_factor.unwrap_or_else(|| {
        // A zero-width obstruction has no sky area and must not occupy the
        // quadrature cell whose midpoint happens to equal its azimuth.
        if matches!(
            &horizon,
            HorizonGeometry::Obstruction { width_deg, .. } if *width_deg == 0.0
        ) {
            1.0
        } else {
            tilted_sky_view_ratio(array_tilt_deg, array_azimuth_deg, |azimuth| {
                horizon.elevation_deg(azimuth)
            })
        }
    });
    (
        ResolvedKind::Geometric { horizon },
        diffuse_factor,
        ground_view_factor.unwrap_or(1.0),
    )
}

fn validate_fraction(field: &str, value: f64) -> Result<(), HaresError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "PV shading {field} must be finite and within [0, 1], got {value}"
        )));
    }
    Ok(())
}

fn validate_azimuth(field: &str, value: f64) -> Result<(), HaresError> {
    if !value.is_finite() || !(0.0..360.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "PV shading {field} must be finite and within [0, 360), got {value}"
        )));
    }
    Ok(())
}

fn validate_elevation(field: &str, value: f64) -> Result<(), HaresError> {
    if !value.is_finite() || !(0.0..=90.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "PV shading {field} must be finite and within [0, 90], got {value}"
        )));
    }
    Ok(())
}

fn validate_optional_view_factor(field: &str, value: &Option<f64>) -> Result<(), HaresError> {
    if let Some(value) = value {
        validate_fraction(field, *value)?;
    }
    Ok(())
}

/// The geometric horizon a resolved shading model presents.
#[derive(Clone, Debug, PartialEq)]
enum HorizonGeometry {
    Obstruction {
        azimuth_deg: f64,
        elevation_deg: f64,
        width_deg: f64,
    },
    Horizon {
        points: Vec<(f64, f64)>,
    },
}

impl HorizonGeometry {
    /// The horizon elevation (degrees) this geometry presents at an azimuth.
    fn elevation_deg(&self, azimuth_deg: f64) -> f64 {
        match self {
            Self::Obstruction {
                azimuth_deg: center_deg,
                elevation_deg,
                width_deg,
            } => {
                if angular_distance(azimuth_deg, *center_deg) <= width_deg / 2.0 {
                    *elevation_deg
                } else {
                    0.0
                }
            }
            Self::Horizon { points } => interpolate_horizon(azimuth_deg, points),
        }
    }

    /// Whether the sun's beam is blocked. Below the horizon the sun produces
    /// no beam regardless, so a sub-horizon position is reported unblocked.
    fn blocks(&self, solar_altitude_deg: f64, solar_azimuth_deg: f64) -> bool {
        solar_altitude_deg > 0.0 && solar_altitude_deg < self.elevation_deg(solar_azimuth_deg)
    }
}

/// The shading model resolved for one array: the step-independent diffuse
/// and ground view factors are precomputed so the per-step
/// [`ResolvedShading::factors`] is allocation-free.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedShading {
    kind: ResolvedKind,
    diffuse_factor: f64,
    ground_factor: f64,
}

#[derive(Clone, Debug, PartialEq)]
enum ResolvedKind {
    None,
    Uniform { factor: f64 },
    Monthly { factors: [f64; 12] },
    Geometric { horizon: HorizonGeometry },
}

impl Default for ResolvedShading {
    fn default() -> Self {
        Self {
            kind: ResolvedKind::None,
            diffuse_factor: 1.0,
            ground_factor: 1.0,
        }
    }
}

impl ResolvedShading {
    /// The per-component shading factors at a solar position and month.
    /// Allocation-free and `Copy`.
    #[must_use]
    pub fn factors(
        &self,
        solar_altitude_deg: f64,
        solar_azimuth_deg: f64,
        month: u32,
    ) -> ShadingFactors {
        match &self.kind {
            ResolvedKind::None => ShadingFactors::UNSHADED,
            ResolvedKind::Uniform { factor } => ShadingFactors {
                beam: *factor,
                diffuse: *factor,
                reflected: *factor,
            },
            ResolvedKind::Monthly { factors } => {
                let index = (month.saturating_sub(1) as usize).min(11);
                let factor = factors[index];
                ShadingFactors {
                    beam: factor,
                    diffuse: factor,
                    reflected: factor,
                }
            }
            ResolvedKind::Geometric { horizon } => {
                let beam = if horizon.blocks(solar_altitude_deg, solar_azimuth_deg) {
                    0.0
                } else {
                    1.0
                };
                ShadingFactors {
                    beam,
                    diffuse: self.diffuse_factor,
                    reflected: self.ground_factor,
                }
            }
        }
    }
}

/// The per-component shading factors: the fraction of direct beam, sky
/// diffuse and ground-reflected irradiance that reaches the array.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadingFactors {
    pub beam: f64,
    pub diffuse: f64,
    pub reflected: f64,
}

impl ShadingFactors {
    /// The unshaded factors.
    pub const UNSHADED: Self = Self {
        beam: 1.0,
        diffuse: 1.0,
        reflected: 1.0,
    };

    /// Whether every component is unshaded.
    #[must_use]
    pub fn is_unshaded(self) -> bool {
        self == Self::UNSHADED
    }

    /// The single factor when every component shares one (the lumped
    /// `Fixed`/`Monthly` and unshaded cases), else `None`.
    #[must_use]
    pub fn uniform(self) -> Option<f64> {
        (self.beam == self.diffuse && self.diffuse == self.reflected).then_some(self.beam)
    }

    /// The POA-weighted fraction of unshaded irradiance that reaches the
    /// array, for scaling a single aggregate DC/AC value (the SAM LUT path
    /// and the `tk::SHADING_FACTOR` telemetry).
    ///
    /// Uniform factors (unshaded, `Fixed`, `Monthly`) return their scalar
    /// directly, so those paths keep their bitwise scalar-multiplier
    /// behavior instead of drifting through the weighted division. A
    /// non-positive unshaded POA (night) returns 1.0 rather than dividing
    /// by zero.
    #[must_use]
    pub fn effective_poa_factor(
        self,
        direct_w_m2: f64,
        diffuse_w_m2: f64,
        reflected_w_m2: f64,
    ) -> f64 {
        let unshaded_poa = direct_w_m2 + diffuse_w_m2 + reflected_w_m2;
        if unshaded_poa <= 0.0 {
            return 1.0;
        }
        if let Some(factor) = self.uniform() {
            return factor;
        }
        ((self.beam * direct_w_m2 + self.diffuse * diffuse_w_m2 + self.reflected * reflected_w_m2)
            / unshaded_poa)
            .clamp(0.0, 1.0)
    }
}

/// The tilted-plane isotropic sky-diffuse shading ratio `R_iso` (Dozier &
/// Frew 1990, Eq. 7b): the fraction of the unobstructed tilted-plane sky view
/// that remains above the horizon.
///
/// `horizon_elevation_deg` returns the horizon elevation (degrees above
/// horizontal, in `[0, 90]`) at a given azimuth (degrees, in `[0, 360)`).
/// The integral is evaluated by midpoint quadrature at one step per degree,
/// once per array at initialisation.
#[must_use]
pub fn tilted_sky_view_ratio<F>(tilt_deg: f64, azimuth_deg: f64, horizon_elevation_deg: F) -> f64
where
    F: Fn(f64) -> f64,
{
    sky_view_factor(
        tilt_deg,
        azimuth_deg,
        SKY_VIEW_QUADRATURE_STEPS,
        horizon_elevation_deg,
    )
}

/// The `R_iso` quadrature at an explicit step count, so the resolution's
/// convergence is testable.
fn sky_view_factor<F>(
    tilt_deg: f64,
    azimuth_deg: f64,
    steps: usize,
    horizon_elevation_deg: F,
) -> f64
where
    F: Fn(f64) -> f64,
{
    let beta = tilt_deg * DEG_TO_RAD;
    let gamma = azimuth_deg * DEG_TO_RAD;
    let cos_beta = libm::cos(beta);
    let sin_beta = libm::sin(beta);
    let tan_beta = libm::tan(beta);
    let step_deg = 360.0 / steps as f64;
    // A downward-facing surface (tilt > 90 deg) sees sky only where its own
    // plane rises above the horizon. The upward branch keeps the original
    // arithmetic operation order; only the libm substitutions can move ULPs.
    let downward = tilt_deg > 90.0;
    let mut sum = 0.0;
    for step in 0..steps {
        let phi_deg = (step as f64 + 0.5) * step_deg;
        let phi = phi_deg * DEG_TO_RAD;
        let cos_delta = libm::cos(phi - gamma);
        let horizon = (horizon_elevation_deg(phi_deg) * DEG_TO_RAD).max(0.0);
        if downward {
            if cos_delta <= 0.0 {
                continue;
            }
            let alpha_self = libm::atan(-tan_beta * cos_delta);
            if horizon >= alpha_self {
                continue;
            }
            sum += antiderivative(cos_beta, sin_beta, cos_delta, horizon)
                - antiderivative(cos_beta, sin_beta, cos_delta, alpha_self);
            continue;
        }
        // A vertical array's own plane rises to the zenith on its back side;
        // guard tan(90 deg) explicitly rather than evaluating the overflow.
        let alpha_self = if tilt_deg >= 90.0 && cos_delta < 0.0 {
            HALF_PI
        } else {
            libm::atan(-tan_beta * cos_delta).max(0.0)
        };
        let alpha = horizon.max(alpha_self);
        sum += antiderivative(cos_beta, sin_beta, cos_delta, alpha);
    }
    let view_factor = sum / steps as f64;
    let unobstructed = (1.0 + cos_beta) / 2.0;
    if unobstructed <= 0.0 {
        return 1.0;
    }
    (view_factor / unobstructed).clamp(0.0, 1.0)
}

/// The closed-form antiderivative of the tilted-plane view-factor integrand,
/// evaluated from `alpha` to `pi/2`. The integral over an interval
/// `[alpha_lower, alpha_upper]` is its value at `alpha_lower` minus its value
/// at `alpha_upper`.
#[inline]
fn antiderivative(cos_beta: f64, sin_beta: f64, cos_delta: f64, alpha: f64) -> f64 {
    let sin_alpha = libm::sin(alpha);
    let cos_alpha = libm::cos(alpha);
    cos_beta * cos_alpha * cos_alpha
        + sin_beta * cos_delta * (HALF_PI - alpha - sin_alpha * cos_alpha)
}

/// Linear interpolation of a horizon profile's elevation at an azimuth,
/// wrapping between the last and first points when the profile does not
/// cover the full circle. A single point is a constant horizon.
fn interpolate_horizon(azimuth_deg: f64, points: &[(f64, f64)]) -> f64 {
    if points.len() == 1 {
        return points[0].1;
    }
    let azimuth = azimuth_deg.rem_euclid(360.0);
    for window in points.windows(2) {
        let (az0, el0) = window[0];
        let (az1, el1) = window[1];
        if azimuth >= az0 && azimuth <= az1 {
            let span = az1 - az0;
            if span.abs() < f64::EPSILON {
                return el0;
            }
            let fraction = (azimuth - az0) / span;
            return el0 + fraction * (el1 - el0);
        }
    }
    let (az_last, el_last) = points[points.len() - 1];
    let (az_first, el_first) = points[0];
    let span = (az_first + 360.0) - az_last;
    if span.abs() < f64::EPSILON {
        return el_last;
    }
    let effective_azimuth = if azimuth >= az_last {
        azimuth
    } else {
        azimuth + 360.0
    };
    let fraction = (effective_azimuth - az_last) / span;
    el_last + fraction * (el_first - el_last)
}

/// Angular distance between two azimuths in `[0, 180]`.
fn angular_distance(a: f64, b: f64) -> f64 {
    let diff = (a - b).rem_euclid(360.0);
    diff.min(360.0 - diff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64, tolerance: f64) {
        assert!(
            (a - b).abs() < tolerance,
            "left={a}, right={b}, tolerance={tolerance}"
        );
    }

    /// The upward-plane expression the production quadrature must match
    /// bit for bit, written out independently so an accidental rewrite of
    /// the operation order in `tilted_sky_view_ratio` fails here. Its
    /// transcendental calls mirror the production `libm` substitutions;
    /// anything else would shift results by ULPs and break the contract.
    fn upward_sky_view_reference<F>(
        tilt_deg: f64,
        azimuth_deg: f64,
        horizon_elevation_deg: F,
    ) -> f64
    where
        F: Fn(f64) -> f64,
    {
        let beta = tilt_deg * DEG_TO_RAD;
        let gamma = azimuth_deg * DEG_TO_RAD;
        let cos_beta = libm::cos(beta);
        let sin_beta = libm::sin(beta);
        let tan_beta = libm::tan(beta);
        let step_deg = 360.0 / SKY_VIEW_QUADRATURE_STEPS as f64;
        let mut sum = 0.0;
        for step in 0..SKY_VIEW_QUADRATURE_STEPS {
            let phi_deg = (step as f64 + 0.5) * step_deg;
            let phi = phi_deg * DEG_TO_RAD;
            let cos_delta = libm::cos(phi - gamma);
            let alpha_self = if tilt_deg >= 90.0 && cos_delta < 0.0 {
                HALF_PI
            } else {
                libm::atan(-tan_beta * cos_delta).max(0.0)
            };
            let alpha = (horizon_elevation_deg(phi_deg) * DEG_TO_RAD).max(alpha_self);
            let sin_alpha = libm::sin(alpha);
            let cos_alpha = libm::cos(alpha);
            sum += cos_beta * cos_alpha * cos_alpha
                + sin_beta * cos_delta * (HALF_PI - alpha - sin_alpha * cos_alpha);
        }
        let view_factor = sum / SKY_VIEW_QUADRATURE_STEPS as f64;
        let unobstructed = (1.0 + cos_beta) / 2.0;
        if unobstructed <= 0.0 {
            return 1.0;
        }
        (view_factor / unobstructed).clamp(0.0, 1.0)
    }

    fn obstruction(azimuth_deg: f64, elevation_deg: f64, width_deg: f64) -> PvShadingConfig {
        PvShadingConfig::Obstruction {
            azimuth_deg,
            elevation_deg,
            width_deg,
            sky_view_factor: None,
            ground_view_factor: None,
        }
    }

    fn horizon(points: Vec<(f64, f64)>) -> PvShadingConfig {
        PvShadingConfig::Horizon {
            points,
            sky_view_factor: None,
            ground_view_factor: None,
        }
    }

    #[test]
    fn unshaded_resolves_to_unity_factors() {
        let resolved = PvShadingConfig::None {}.resolve(30.0, 180.0).unwrap();
        assert_eq!(resolved.factors(45.0, 180.0, 6), ShadingFactors::UNSHADED);
    }

    #[test]
    fn fixed_fraction_is_subtracted_from_unity() {
        let resolved = PvShadingConfig::Fixed {
            annual_fraction: 0.15,
        }
        .resolve(30.0, 180.0)
        .unwrap();
        assert_eq!(
            resolved.factors(45.0, 180.0, 6),
            ShadingFactors {
                beam: 0.85,
                diffuse: 0.85,
                reflected: 0.85,
            }
        );
    }

    #[test]
    fn monthly_fraction_uses_the_current_month() {
        let mut fractions = [0.0_f64; 12];
        fractions[0] = 0.5; // January
        fractions[6] = 0.1; // July
        let resolved = PvShadingConfig::Monthly { fractions }
            .resolve(30.0, 180.0)
            .unwrap();
        assert_eq!(resolved.factors(45.0, 180.0, 1).beam, 0.5);
        assert_eq!(resolved.factors(45.0, 180.0, 7).beam, 0.9);
        assert_eq!(resolved.factors(45.0, 180.0, 3).beam, 1.0);
    }

    #[test]
    fn obstruction_blocks_the_beam_only_below_its_elevation() {
        let resolved = obstruction(90.0, 20.0, 60.0).resolve(30.0, 180.0).unwrap();
        // Sun in the east at low altitude: beam blocked, diffuse and ground
        // reduced by the geometry's view factors.
        let blocked = resolved.factors(10.0, 90.0, 6);
        assert_eq!(blocked.beam, 0.0);
        assert!(blocked.diffuse > 0.0 && blocked.diffuse < 1.0);
        assert_eq!(blocked.reflected, 1.0);
        // Sun in the east but above the obstruction: beam passes.
        assert_eq!(resolved.factors(30.0, 90.0, 6).beam, 1.0);
        // Sun in the south, outside the width: beam passes.
        assert_eq!(resolved.factors(10.0, 180.0, 6).beam, 1.0);
    }

    #[test]
    fn obstruction_below_the_horizon_does_not_report_a_blocked_beam() {
        let resolved = obstruction(90.0, 20.0, 60.0).resolve(30.0, 180.0).unwrap();
        // The sun produces no beam below the horizon, so the factor stays
        // unblocked rather than pinning the shading telemetry to zero.
        assert_eq!(resolved.factors(-1.0, 90.0, 6).beam, 1.0);
    }

    #[test]
    fn zero_width_obstruction_leaves_the_sky_view_unobstructed() {
        let resolved = obstruction(0.5, 30.0, 0.0).resolve(0.0, 180.0).unwrap();
        assert_eq!(resolved.factors(10.0, 0.5, 6).beam, 0.0);
        assert_eq!(resolved.factors(45.0, 180.0, 6).diffuse, 1.0);
    }

    #[test]
    fn obstruction_width_wraps_across_north() {
        let resolved = obstruction(350.0, 20.0, 40.0).resolve(30.0, 0.0).unwrap();
        assert_eq!(resolved.factors(10.0, 0.0, 6).beam, 0.0);
        assert_eq!(resolved.factors(10.0, 180.0, 6).beam, 1.0);
    }

    #[test]
    fn horizon_blocks_the_beam_below_the_interpolated_line() {
        let resolved = horizon(vec![(0.0, 10.0), (90.0, 20.0), (180.0, 5.0), (270.0, 15.0)])
            .resolve(30.0, 180.0)
            .unwrap();
        // At azimuth 45 the horizon is 15; a 10 degree sun is blocked.
        assert_eq!(resolved.factors(10.0, 45.0, 6).beam, 0.0);
        assert_eq!(resolved.factors(20.0, 45.0, 6).beam, 1.0);
    }

    #[test]
    fn horizon_single_point_is_a_constant_horizon() {
        let resolved = horizon(vec![(180.0, 30.0)]).resolve(90.0, 180.0).unwrap();
        assert_eq!(resolved.factors(10.0, 0.0, 6).beam, 0.0);
        assert_eq!(resolved.factors(40.0, 90.0, 6).beam, 1.0);
    }

    #[test]
    fn horizon_interpolates_across_north() {
        let resolved = horizon(vec![(10.0, 20.0), (180.0, 5.0), (350.0, 10.0)])
            .resolve(30.0, 180.0)
            .unwrap();
        // North is midway between the 350 degree, 10 degree point and the
        // 10 degree, 20 degree point, so the horizon elevation is 15 degrees.
        assert_eq!(resolved.factors(14.0, 0.0, 6).beam, 0.0);
        assert_eq!(resolved.factors(16.0, 0.0, 6).beam, 1.0);
    }

    #[test]
    fn explicit_sky_view_factor_overrides_the_geometric_ratio() {
        let resolved = PvShadingConfig::Horizon {
            points: vec![(180.0, 30.0)],
            sky_view_factor: Some(0.6),
            ground_view_factor: Some(0.4),
        }
        .resolve(90.0, 180.0)
        .unwrap();
        let factors = resolved.factors(10.0, 180.0, 6);
        assert_eq!(factors.diffuse, 0.6);
        assert_eq!(factors.reflected, 0.4);
    }

    #[test]
    fn uniform_factors_keep_the_exact_scalar() {
        // The POA-weighted division must not run for lumped factors: the
        // returned factor is bitwise `1.0 - fraction`.
        let factor = 1.0 - 0.15_f64;
        let factors = ShadingFactors {
            beam: factor,
            diffuse: factor,
            reflected: factor,
        };
        let effective = factors.effective_poa_factor(123.456, 789.012, 3.0);
        assert_eq!(effective.to_bits(), factor.to_bits());
    }

    #[test]
    fn effective_poa_factor_is_one_when_unshaded_or_dark() {
        assert_eq!(
            ShadingFactors::UNSHADED.effective_poa_factor(500.0, 100.0, 20.0),
            1.0
        );
        // Night: no unshaded POA, so no division by zero.
        let factors = ShadingFactors {
            beam: 0.0,
            diffuse: 0.5,
            reflected: 1.0,
        };
        assert_eq!(factors.effective_poa_factor(0.0, 0.0, 0.0), 1.0);
    }

    #[test]
    fn effective_poa_factor_weights_each_component() {
        let factors = ShadingFactors {
            beam: 0.0,
            diffuse: 0.5,
            reflected: 1.0,
        };
        // (0*600 + 0.5*200 + 1*200) / 1000 = 0.3
        approx(
            factors.effective_poa_factor(600.0, 200.0, 200.0),
            0.3,
            1e-12,
        );
    }

    #[test]
    fn tilted_sky_view_ratio_is_unity_when_unobstructed() {
        for tilt in [0.0, 15.0, 30.0, 45.0, 90.0] {
            let ratio = tilted_sky_view_ratio(tilt, 180.0, |_| 0.0);
            approx(ratio, 1.0, 1e-12);
        }
    }

    #[test]
    fn tilted_sky_view_ratio_of_a_horizontal_plane_under_a_uniform_30_degree_horizon() {
        // A horizontal plane sees cos^2(30) = 0.75 of the sky.
        let ratio = tilted_sky_view_ratio(0.0, 180.0, |_| 30.0);
        approx(ratio, 0.750, 1e-6);
    }

    #[test]
    fn tilted_sky_view_ratio_of_a_south_roof_behind_a_north_obstruction_is_unity() {
        // A 30 degree south roof's own plane already rises to 30 degrees on
        // its north side, above the 25 degree obstruction, so the sky view is
        // unchanged.
        let ratio = tilted_sky_view_ratio(30.0, 180.0, |azimuth| {
            if angular_distance(azimuth, 0.0) <= 30.0 {
                25.0
            } else {
                0.0
            }
        });
        approx(ratio, 1.0, 1e-9);
    }

    #[test]
    fn tilted_sky_view_ratio_of_a_vertical_south_balcony_facing_a_30_degree_obstruction() {
        // Vertical array (beta = 90) facing south, a 30 degree obstruction
        // over [90, 270]: R_iso = (2/pi) * (pi/3 - sqrt(3)/4) = 0.3910022.
        let ratio = tilted_sky_view_ratio(90.0, 180.0, |azimuth| {
            if (90.0..=270.0).contains(&azimuth) {
                30.0
            } else {
                0.0
            }
        });
        let expected =
            (2.0 / std::f64::consts::PI) * (std::f64::consts::PI / 3.0 - 3.0_f64.sqrt() / 4.0);
        approx(ratio, expected, 1e-3);
        approx(ratio, 0.3910022, 1e-3);
    }

    #[test]
    fn tilted_sky_view_ratio_converges_across_quadrature_resolutions() {
        let horizon = |azimuth: f64| {
            if (90.0..=270.0).contains(&azimuth) {
                30.0
            } else {
                0.0
            }
        };
        let coarse = sky_view_factor(90.0, 180.0, 360, horizon);
        let medium = sky_view_factor(90.0, 180.0, 720, horizon);
        let fine = sky_view_factor(90.0, 180.0, 1440, horizon);
        // Each doubling of the step count reduces the quadrature error, so
        // the successive differences shrink toward the analytic value.
        assert!(
            (coarse - medium).abs() < 1e-4,
            "coarse={coarse} medium={medium}"
        );
        assert!((medium - fine).abs() < 1e-5, "medium={medium} fine={fine}");
    }

    #[test]
    fn downward_tilt_unobstructed_sky_view_is_unity() {
        // The rear of a downward-facing surface sees the unobstructed sky
        // fraction, so the ratio stays at unity until a horizon appears.
        for tilt in [100.0, 120.0, 135.0, 150.0, 165.0, 179.0] {
            let ratio = tilted_sky_view_ratio(tilt, 180.0, |_| 0.0);
            approx(ratio, 1.0, 1e-4);
        }
    }

    #[test]
    fn downward_tilt_at_180_is_unity() {
        // A downward-facing rear has zero unobstructed sky view; the ratio
        // is defined as unity there.
        assert_eq!(tilted_sky_view_ratio(180.0, 180.0, |_| 45.0), 1.0);
    }

    #[test]
    fn downward_tilt_horizon_attenuates_monotonically() {
        let ratio = |elevation: f64| {
            tilted_sky_view_ratio(150.0, 180.0, |azimuth| {
                if (90.0..=270.0).contains(&azimuth) {
                    elevation
                } else {
                    0.0
                }
            })
        };
        let mut previous = ratio(0.0);
        approx(previous, 1.0, 1e-4);
        for step in 1..=6 {
            let current = ratio(step as f64 * 10.0);
            assert!(
                current <= previous + 1e-9,
                "sky view rose with the horizon: {previous} -> {current}"
            );
            assert!((0.0..=1.0).contains(&current));
            previous = current;
        }
        assert!(
            previous < 0.5,
            "a high horizon must cut the view: {previous}"
        );
    }

    #[test]
    fn downward_tilt_horizon_above_the_plane_blocks_all_sky() {
        // A 30 degree rear plane rises to at most 30 degrees above the
        // horizon, so a uniform 31 degree horizon occludes its entire sky.
        assert_eq!(tilted_sky_view_ratio(150.0, 180.0, |_| 31.0), 0.0);
    }

    #[test]
    fn upward_tilt_results_match_the_independent_quadrature_bit_for_bit() {
        for tilt in [0.0, 15.0, 30.0, 45.0, 60.0, 89.0, 90.0] {
            for azimuth in [0.0, 90.0, 180.0, 270.0] {
                let horizon = |az| {
                    if angular_distance(az, 45.0) <= 60.0 {
                        25.0
                    } else {
                        0.0
                    }
                };
                let actual = tilted_sky_view_ratio(tilt, azimuth, horizon);
                let expected = upward_sky_view_reference(tilt, azimuth, horizon);
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "upward result changed at tilt={tilt}, azimuth={azimuth}: \
                     {actual} != {expected}"
                );
            }
        }
    }

    // -- Validation --

    #[test]
    fn fixed_fraction_out_of_range_is_rejected() {
        for fraction in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let err = PvShadingConfig::Fixed {
                annual_fraction: fraction,
            }
            .validate()
            .expect_err("out-of-range fraction must be rejected");
            assert!(err.to_string().contains("annual_fraction"), "{err}");
        }
    }

    #[test]
    fn monthly_fraction_out_of_range_is_rejected() {
        let mut fractions = [0.0_f64; 12];
        fractions[5] = 1.5;
        let err = PvShadingConfig::Monthly { fractions }
            .validate()
            .expect_err("out-of-range monthly fraction must be rejected");
        assert!(err.to_string().contains("fractions[5]"), "{err}");
    }

    #[test]
    fn obstruction_out_of_range_fields_are_rejected() {
        for config in [
            obstruction(-1.0, 20.0, 60.0),
            obstruction(360.0, 20.0, 60.0),
            obstruction(90.0, -1.0, 60.0),
            obstruction(90.0, 91.0, 60.0),
            obstruction(90.0, 20.0, -1.0),
            obstruction(90.0, 20.0, 361.0),
        ] {
            assert!(config.validate().is_err(), "{config:?} must be rejected");
        }
    }

    #[test]
    fn obstruction_view_factors_out_of_range_are_rejected() {
        for factor in [-0.1, 1.1, f64::NAN] {
            let config = PvShadingConfig::Obstruction {
                azimuth_deg: 90.0,
                elevation_deg: 20.0,
                width_deg: 60.0,
                sky_view_factor: Some(factor),
                ground_view_factor: None,
            };
            assert!(config.validate().is_err(), "{config:?} must be rejected");
        }
    }

    #[test]
    fn horizon_empty_points_are_rejected() {
        assert!(horizon(vec![]).validate().is_err());
    }

    #[test]
    fn horizon_unsorted_or_duplicate_azimuths_are_rejected() {
        assert!(
            horizon(vec![(90.0, 10.0), (45.0, 20.0)])
                .validate()
                .is_err()
        );
        assert!(
            horizon(vec![(90.0, 10.0), (90.0, 20.0)])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn horizon_out_of_range_points_are_rejected() {
        assert!(horizon(vec![(400.0, 10.0)]).validate().is_err());
        assert!(horizon(vec![(90.0, 91.0)]).validate().is_err());
        assert!(horizon(vec![(f64::NAN, 10.0)]).validate().is_err());
    }

    #[test]
    fn horizon_single_point_is_valid() {
        assert!(horizon(vec![(180.0, 30.0)]).validate().is_ok());
    }

    // -- Serde --

    #[test]
    fn all_five_variants_deserialize_and_round_trip() {
        let configs = [
            PvShadingConfig::None {},
            PvShadingConfig::Fixed {
                annual_fraction: 0.15,
            },
            PvShadingConfig::Monthly {
                fractions: [0.1; 12],
            },
            obstruction(90.0, 20.0, 60.0),
            horizon(vec![(150.0, 20.0), (210.0, 35.0)]),
        ];
        for config in configs {
            let value = serde_json::to_value(&config).unwrap();
            let recovered: PvShadingConfig = serde_json::from_value(value).unwrap();
            assert_eq!(recovered, config);
        }
    }

    #[test]
    fn unknown_fields_are_rejected_across_every_variant() {
        let payloads = [
            serde_json::json!({"model": "none", "extra": 1}),
            serde_json::json!({"model": "fixed", "annual_fraction": 0.1, "extra": 1}),
            serde_json::json!({"model": "monthly", "fractions": vec![0.0; 12], "extra": 1}),
            serde_json::json!({
                "model": "obstruction",
                "azimuth_deg": 90.0,
                "elevation_deg": 20.0,
                "width_deg": 60.0,
                "extra": 1
            }),
            serde_json::json!({
                "model": "horizon",
                "points": [[150.0, 20.0]],
                "extra": 1
            }),
        ];
        for payload in payloads {
            let result: Result<PvShadingConfig, _> = serde_json::from_value(payload.clone());
            assert!(
                result.is_err(),
                "an unknown field must be rejected: {payload}"
            );
        }
    }

    #[test]
    fn an_unrecognised_model_is_rejected() {
        let result: Result<PvShadingConfig, _> =
            serde_json::from_value(serde_json::json!({"model": "dormer"}));
        assert!(result.is_err());
    }

    #[test]
    fn monthly_requires_exactly_twelve_fractions() {
        let result: Result<PvShadingConfig, _> = serde_json::from_value(
            serde_json::json!({"model": "monthly", "fractions": vec![0.0; 11]}),
        );
        assert!(result.is_err());
    }
}
