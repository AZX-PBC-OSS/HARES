//! Bifacial rear-irradiance models for PV arrays.
//!
//! [`PvBifacialConfig`] is the typed, serializable configuration;
//! [`ResolvedBifacial`] is the geometry resolved once at initialisation. The
//! resolved model produces the effective rear plane-of-array irradiance after
//! rear shading, incidence-angle modifier and rear obstruction, *before* the
//! bifaciality factor is applied; the electrical coupling
//! `G_elec = G_front + bifaciality_factor * G_rear` belongs to the harvest
//! pipeline.
//!
//! Two rear-irradiance models are offered:
//!
//! - [`PvBifacialConfig::OppositeSurface`]: the rear of an opposite-facing
//!   plane, read from the registered rear Perez surface at
//!   `(tilt = 180 - front_tilt, azimuth = (az + 180) mod 360)`.
//! - [`PvBifacialConfig::GroundViewFactor`]: a single-row configuration-factor
//!   model. The rear ground view is resolved with the Hottel crossed-string
//!   method into an unshaded ground term and a module-shaded term, the latter
//!   reduced by the under-module ground's sky view factor. There is no
//!   inter-row shading, pitch or ground-cover-ratio term.
//!
//! The configuration is deliberately narrow: `GroundViewFactor` is a
//! single-row configuration-factor model, not a general 3D view-factor solver.

use hares_types::{HaresError, SurfaceIrradiance};
use serde::{Deserialize, Serialize};

use super::shading::ShadingFactors;

fn default_unobstructed_rear() -> f64 {
    1.0
}

fn default_module_length_m() -> f64 {
    1.7
}

/// Typed bifacial rear-irradiance configuration.
///
/// The internally tagged `model` key selects the variant. `deny_unknown_fields`
/// makes an unrecognised key a configuration error rather than a silently
/// ignored one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case", deny_unknown_fields)]
pub enum PvBifacialConfig {
    /// Monofacial: no rear irradiance.
    None {},
    /// The rear of an opposite-facing registered Perez surface.
    OppositeSurface {
        /// The rear-to-front electrical coupling factor, in `(0, 1]`.
        bifaciality_factor: f64,
        /// Rear transmission multiplier in `[0, 1]` (e.g. rack obstruction).
        #[serde(default = "default_unobstructed_rear")]
        rear_obstruction_factor: f64,
    },
    /// A single-row Hottel crossed-string configuration-factor model.
    GroundViewFactor {
        /// The rear-to-front electrical coupling factor, in `(0, 1]`.
        bifaciality_factor: f64,
        /// The module's lower-edge clearance above the ground `[m]`.
        ground_clearance_m: f64,
        /// The module's length along the tilt direction `[m]`.
        #[serde(default = "default_module_length_m")]
        module_length_m: f64,
        /// Ground albedo override in `[0, 1]`; absent uses the environment's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ground_albedo: Option<f64>,
        /// Rear transmission multiplier in `[0, 1]`.
        #[serde(default = "default_unobstructed_rear")]
        rear_obstruction_factor: f64,
    },
}

impl PvBifacialConfig {
    /// Validate the model's parameters, failing closed on any non-finite or
    /// out-of-domain value.
    pub fn validate(&self) -> Result<(), HaresError> {
        match self {
            Self::None {} => Ok(()),
            Self::OppositeSurface {
                bifaciality_factor,
                rear_obstruction_factor,
            } => {
                validate_bifaciality_factor(*bifaciality_factor)?;
                validate_obstruction(*rear_obstruction_factor)
            }
            Self::GroundViewFactor {
                bifaciality_factor,
                ground_clearance_m,
                module_length_m,
                ground_albedo,
                rear_obstruction_factor,
            } => {
                validate_bifaciality_factor(*bifaciality_factor)?;
                validate_obstruction(*rear_obstruction_factor)?;
                if !ground_clearance_m.is_finite() || *ground_clearance_m < 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV bifacial ground_clearance_m must be finite and >= 0, got \
                         {ground_clearance_m}"
                    )));
                }
                if !module_length_m.is_finite() || *module_length_m <= 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "PV bifacial module_length_m must be finite and > 0, got {module_length_m}"
                    )));
                }
                if let Some(albedo) = ground_albedo
                    && (!albedo.is_finite() || !(0.0..=1.0).contains(albedo))
                {
                    return Err(HaresError::Equipment(format!(
                        "PV bifacial ground_albedo must be finite and within [0, 1], got {albedo}"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Resolve the configuration against the array's front tilt `[rad]`.
    pub fn resolve(&self, front_tilt_rad: f64) -> Result<ResolvedBifacial, HaresError> {
        self.validate()?;
        if !front_tilt_rad.is_finite() || !(0.0..=std::f64::consts::PI).contains(&front_tilt_rad) {
            return Err(HaresError::Equipment(format!(
                "PV bifacial front tilt must be finite and within [0, pi], got {front_tilt_rad}"
            )));
        }
        match self {
            Self::None {} => Ok(ResolvedBifacial::None),
            Self::OppositeSurface {
                bifaciality_factor,
                rear_obstruction_factor,
            } => Ok(ResolvedBifacial::OppositeSurface(OppositeSurfaceModel {
                bifaciality_factor: *bifaciality_factor,
                rear_obstruction_factor: *rear_obstruction_factor,
                rear_tilt_rad: super::config::opposite_tilt_rad(front_tilt_rad),
            })),
            Self::GroundViewFactor {
                bifaciality_factor,
                ground_clearance_m,
                module_length_m,
                ground_albedo,
                rear_obstruction_factor,
            } => Ok(ResolvedBifacial::GroundViewFactor(GroundViewFactorModel {
                bifaciality_factor: *bifaciality_factor,
                rear_obstruction_factor: *rear_obstruction_factor,
                ground_albedo: *ground_albedo,
                geometry: GroundViewFactorGeometry::new(
                    front_tilt_rad,
                    *ground_clearance_m,
                    *module_length_m,
                ),
            })),
        }
    }
}

fn validate_bifaciality_factor(value: f64) -> Result<(), HaresError> {
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(HaresError::Equipment(format!(
            "PV bifaciality_factor must be finite and within (0, 1], got {value}"
        )));
    }
    Ok(())
}

fn validate_obstruction(value: f64) -> Result<(), HaresError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(HaresError::Equipment(format!(
            "PV rear_obstruction_factor must be finite and within [0, 1], got {value}"
        )));
    }
    Ok(())
}

/// A resolved bifacial model.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ResolvedBifacial {
    /// Monofacial: no rear irradiance.
    #[default]
    None,
    /// An opposite-facing registered rear surface.
    OppositeSurface(OppositeSurfaceModel),
    /// A single-row Hottel crossed-string configuration-factor model.
    GroundViewFactor(GroundViewFactorModel),
}

impl ResolvedBifacial {
    /// Whether the model contributes any rear irradiance.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// The rear-to-front electrical coupling factor (0 for monofacial).
    #[must_use]
    pub fn bifaciality_factor(&self) -> f64 {
        match self {
            Self::None => 0.0,
            Self::OppositeSurface(model) => model.bifaciality_factor,
            Self::GroundViewFactor(model) => model.bifaciality_factor,
        }
    }
}

/// The `OppositeSurface` rear-irradiance model.
#[derive(Clone, Debug, PartialEq)]
pub struct OppositeSurfaceModel {
    bifaciality_factor: f64,
    rear_obstruction_factor: f64,
    /// The rear plane's tilt `[rad]`, `pi - front_tilt`.
    rear_tilt_rad: f64,
}

/// The components a rear-facing registered surface contributes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OppositeSurfaceInputs<'a> {
    /// The rear surface's plane-of-array components and beam incidence angle.
    pub rear_surface: &'a SurfaceIrradiance,
    /// The rear shading resolved at the rear orientation.
    pub shading: ShadingFactors,
}

impl OppositeSurfaceModel {
    /// The effective rear plane-of-array irradiance [W/m2] after shading,
    /// rear incidence-angle modifier and rear obstruction, before the
    /// bifaciality factor.
    #[must_use]
    pub fn rear_irradiance(
        &self,
        iam: &super::iam::ResolvedIam,
        inputs: OppositeSurfaceInputs<'_>,
    ) -> f64 {
        let rear_tilt = self.rear_tilt_rad;
        let surface = inputs.rear_surface;
        let beam =
            surface.direct_w_m2 * inputs.shading.beam * iam.beam(surface.angle_of_incidence_rad);
        let diffuse = surface.diffuse_w_m2 * inputs.shading.diffuse * iam.diffuse(rear_tilt);
        let reflected = surface.reflected_w_m2 * inputs.shading.reflected * iam.ground(rear_tilt);
        (beam + diffuse + reflected).max(0.0) * self.rear_obstruction_factor
    }
}

/// The `GroundViewFactor` rear-irradiance model.
#[derive(Clone, Debug, PartialEq)]
pub struct GroundViewFactorModel {
    bifaciality_factor: f64,
    rear_obstruction_factor: f64,
    ground_albedo: Option<f64>,
    geometry: GroundViewFactorGeometry,
}

/// The step-invariant rear view factors of the single-row crossed-string
/// model.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GroundViewFactorGeometry {
    /// The rear sky view factor `(1 - cos beta) / 2`.
    sky_view_factor: f64,
    /// The rear plane's tilt `[rad]`, `pi - front_tilt`.
    rear_tilt_rad: f64,
    /// The Hottel crossed-string view factor from the rear to the unshaded
    /// ground beyond the row's footprint.
    unshaded_ground_view_factor: f64,
    /// The Hottel crossed-string view factor from the rear to the module's own
    /// shaded footprint.
    shaded_ground_view_factor: f64,
    /// The sky view factor of the shaded footprint, reduced by the module's
    /// obstruction of that ground's sky.
    sky_under_module_view_factor: f64,
}

impl GroundViewFactorGeometry {
    fn new(front_tilt_rad: f64, ground_clearance_m: f64, module_length_m: f64) -> Self {
        let cos_beta = libm::cos(front_tilt_rad);
        let sin_beta = libm::sin(front_tilt_rad);
        let sky_view_factor = (1.0 - cos_beta) / 2.0;
        let rear_tilt_rad = super::config::opposite_tilt_rad(front_tilt_rad);
        let total_ground_view_factor = (1.0 + cos_beta) / 2.0;
        // The rear faces the ground while the module tilts up to vertical.
        // Beyond vertical the rear turns skyward and no longer sees the ground
        // under the row, so the whole ground view is unshaded.
        if cos_beta <= 0.0 {
            return Self {
                sky_view_factor,
                rear_tilt_rad,
                unshaded_ground_view_factor: total_ground_view_factor,
                shaded_ground_view_factor: 0.0,
                sky_under_module_view_factor: 1.0,
            };
        }

        let footprint_m = module_length_m * cos_beta;
        let upper_edge_m = ground_clearance_m + module_length_m * sin_beta;
        // Hottel crossed-string view factor from the rear segment (lower edge
        // to upper edge) to the ground segment under the row (lower-edge base
        // to upper-edge base).
        let lower_diagonal_m =
            (footprint_m * footprint_m + ground_clearance_m * ground_clearance_m).sqrt();
        let upper_diagonal_m = (footprint_m * footprint_m + upper_edge_m * upper_edge_m).sqrt();
        let shaded_ground_view_factor = (lower_diagonal_m + upper_diagonal_m
            - 2.0 * ground_clearance_m
            - module_length_m * sin_beta)
            / (2.0 * module_length_m);
        let unshaded_ground_view_factor =
            (total_ground_view_factor - shaded_ground_view_factor).max(0.0);

        // Reciprocity converts the module-to-ground crossed-string factor to
        // the average ground-to-module obstruction over the equal-depth 2D
        // strips. The remainder is the diffuse sky visible under the module.
        let sky_under_module_view_factor = if footprint_m > 0.0 {
            (1.0 - module_length_m * shaded_ground_view_factor / footprint_m).clamp(0.0, 1.0)
        } else {
            1.0
        };

        Self {
            sky_view_factor,
            rear_tilt_rad,
            unshaded_ground_view_factor,
            shaded_ground_view_factor,
            sky_under_module_view_factor,
        }
    }
}

/// The horizontal irradiance, sun geometry and rear shading a
/// `GroundViewFactor` model evaluates against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundViewFactorInputs {
    /// The front surface's beam incidence angle `[rad]`.
    pub front_aoi_rad: f64,
    pub ghi_w_m2: f64,
    pub dni_w_m2: f64,
    pub dhi_w_m2: f64,
    /// The environment's ground albedo; overridden by `ground_albedo`.
    pub albedo: f64,
    /// The rear shading resolved at the rear orientation.
    pub shading: ShadingFactors,
}

impl GroundViewFactorModel {
    /// The effective rear plane-of-array irradiance [W/m2] after rear shading,
    /// rear incidence-angle modifier and rear obstruction, before the
    /// bifaciality factor.
    #[must_use]
    pub fn rear_irradiance(
        &self,
        iam: &super::iam::ResolvedIam,
        inputs: GroundViewFactorInputs,
    ) -> f64 {
        let rear_tilt = self.geometry.rear_tilt_rad;
        let albedo = self.ground_albedo.unwrap_or(inputs.albedo).clamp(0.0, 1.0);

        // Sky diffuse the rear sees, reduced by rear shading and the rear IAM.
        let sky = inputs.dhi_w_m2
            * self.geometry.sky_view_factor
            * inputs.shading.diffuse
            * iam.diffuse(rear_tilt);

        // Direct beam reaches the rear only when the sun is behind the front
        // plane; the rear incidence angle is the supplement of the front one.
        let cos_rear_aoi = -libm::cos(inputs.front_aoi_rad);
        let beam = if cos_rear_aoi > 0.0 {
            inputs.dni_w_m2
                * cos_rear_aoi
                * inputs.shading.beam
                * iam.beam(std::f64::consts::PI - inputs.front_aoi_rad)
        } else {
            0.0
        };

        // Ground reflection: the unshaded ground beyond the row reflects the
        // global horizontal irradiance; the shaded ground under the row
        // reflects only the diffuse sky that reaches it through the module's
        // obstruction. Reduced by rear ground shading and the rear ground IAM.
        let reflected = albedo
            * (inputs.ghi_w_m2 * self.geometry.unshaded_ground_view_factor
                + inputs.dhi_w_m2
                    * self.geometry.shaded_ground_view_factor
                    * self.geometry.sky_under_module_view_factor)
            * inputs.shading.reflected
            * iam.ground(rear_tilt);

        (sky + beam + reflected).max(0.0) * self.rear_obstruction_factor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pv::iam::{PvIamConfig, ResolvedIam};

    const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

    fn approx(left: f64, right: f64, tolerance: f64) {
        assert!(
            (left - right).abs() <= tolerance,
            "left={left}, right={right}, tolerance={tolerance}"
        );
    }

    fn identity_iam() -> ResolvedIam {
        PvIamConfig::None {}.resolve().unwrap()
    }

    fn ground_model(
        clearance_m: f64,
        albedo: Option<f64>,
        obstruction: f64,
    ) -> GroundViewFactorModel {
        let resolved = PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: clearance_m,
            module_length_m: 1.7,
            ground_albedo: albedo,
            rear_obstruction_factor: obstruction,
        }
        .resolve(30.0 * DEG_TO_RAD)
        .unwrap();
        match resolved {
            ResolvedBifacial::GroundViewFactor(model) => model,
            _ => panic!("expected a GroundViewFactor model"),
        }
    }

    fn inputs() -> GroundViewFactorInputs {
        GroundViewFactorInputs {
            front_aoi_rad: 40.0 * DEG_TO_RAD,
            ghi_w_m2: 1000.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            albedo: 0.2,
            shading: ShadingFactors::UNSHADED,
        }
    }

    #[test]
    fn none_is_inactive_with_no_coupling() {
        let resolved = PvBifacialConfig::None {}
            .resolve(30.0 * DEG_TO_RAD)
            .unwrap();
        assert!(!resolved.is_active());
        assert_eq!(resolved.bifaciality_factor(), 0.0);
    }

    #[test]
    fn ground_view_factor_matches_the_finite_clearance_crossed_string() {
        // beta = 30 deg, h = 0.5 m, L = 1.7 m, evaluated with the Hottel
        // crossed-string geometry at init.
        let model = ground_model(0.5, None, 1.0);
        approx(
            model.geometry.shaded_ground_view_factor,
            0.5006851812030705,
            1e-9,
        );
        approx(
            model.geometry.unshaded_ground_view_factor,
            0.432327521,
            1e-9,
        );
        approx(
            model.geometry.sky_under_module_view_factor,
            1.0 - 0.5006851812030705 / (30.0_f64 * DEG_TO_RAD).cos(),
            1e-9,
        );
        // The two crossed-string view factors partition the rear ground view.
        approx(
            model.geometry.shaded_ground_view_factor + model.geometry.unshaded_ground_view_factor,
            (1.0 + (30.0_f64 * DEG_TO_RAD).cos()) / 2.0,
            1e-12,
        );
    }

    #[test]
    fn under_module_sky_view_matches_differential_geometry() {
        let beta = 30.0 * DEG_TO_RAD;
        let clearance = 0.5;
        let length = 1.7;
        let model = ground_model(clearance, None, 1.0);
        let footprint = length * beta.cos();
        let steps = 400;
        let mut sky_sum = 0.0;
        for ground_step in 0..steps {
            let x = (ground_step as f64 + 0.5) * footprint / steps as f64;
            let mut module_view = 0.0;
            for module_step in 0..steps {
                let u = (module_step as f64 + 0.5) * length / steps as f64;
                let z = clearance + u * beta.sin();
                let dx = x - u * beta.cos();
                let radius = dx.hypot(z);
                let ground_cosine = z / radius;
                let module_cosine = (x * beta.sin() + clearance * beta.cos()) / radius;
                module_view +=
                    ground_cosine * module_cosine / (2.0 * radius) * length / steps as f64;
            }
            sky_sum += 1.0 - module_view;
        }
        let shaded_view = 0.5006851812030705;
        let rear_sky = 100.0 * (1.0 - beta.cos()) / 2.0;
        let expected = rear_sky + 0.2 * 100.0 * shaded_view * sky_sum / steps as f64;
        let actual = model.rear_irradiance(
            &identity_iam(),
            GroundViewFactorInputs {
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 100.0,
                albedo: 0.2,
                ..inputs()
            },
        );
        approx(actual, expected, 2e-3);
    }

    #[test]
    fn horizontal_under_module_sky_view_obeys_reciprocity() {
        let resolved = PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: 0.5,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        }
        .resolve(0.0)
        .unwrap();
        let ResolvedBifacial::GroundViewFactor(model) = resolved else {
            panic!("expected a GroundViewFactor model");
        };
        // Equal parallel strips have equal areas, so reciprocity makes the
        // ground-to-module view equal to the module-to-ground view.
        let shaded_view = ((1.7_f64.powi(2) + 0.5_f64.powi(2)).sqrt() - 0.5) / 1.7;
        let expected = 0.2 * 100.0 * shaded_view * (1.0 - shaded_view);
        let actual = model.rear_irradiance(
            &identity_iam(),
            GroundViewFactorInputs {
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 100.0,
                albedo: 0.2,
                ..inputs()
            },
        );
        approx(actual, expected, 1e-12);
    }

    #[test]
    fn ground_view_factor_unshaded_term_uses_the_crossed_string_view() {
        let model = ground_model(0.5, None, 1.0);
        // `inputs()` carries only GHI, so the unshaded crossed-string term is
        // the whole gain.
        let gain = model.rear_irradiance(&identity_iam(), inputs());
        approx(gain, 0.2 * 1000.0 * 0.4323275206891489, 1e-9);
    }

    #[test]
    fn ground_view_factor_shaded_term_uses_the_sky_view_factor() {
        let model = ground_model(0.5, None, 1.0);
        let gain = model.rear_irradiance(
            &identity_iam(),
            GroundViewFactorInputs {
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 100.0,
                albedo: 0.2,
                ..inputs()
            },
        );
        // The rear sky term plus the shaded ground reflecting the diffuse sky
        // that reaches it through the module obstruction.
        let sky = 100.0 * (1.0 - (30.0_f64 * DEG_TO_RAD).cos()) / 2.0;
        let sky_under_module = 1.0 - 0.5006851812030705 / (30.0_f64 * DEG_TO_RAD).cos();
        let shaded = 0.2 * 100.0 * 0.5006851812030705 * sky_under_module;
        approx(gain, sky + shaded, 1e-9);
    }

    #[test]
    fn ground_view_factor_matches_the_zero_clearance_crossed_string() {
        // At zero clearance the rear still sees the ground beyond the upper
        // edge, so the crossed-string unshaded view factor is sin(beta) / 2.
        let model = ground_model(0.0, None, 1.0);
        approx(model.geometry.unshaded_ground_view_factor, 0.25, 1e-12);
        approx(
            model.geometry.shaded_ground_view_factor,
            0.6830127018922195,
            1e-9,
        );
        approx(
            model.geometry.sky_under_module_view_factor,
            1.0 - 0.6830127018922195 / (30.0_f64 * DEG_TO_RAD).cos(),
            1e-9,
        );
        let gain = model.rear_irradiance(&identity_iam(), inputs());
        approx(gain, 0.2 * 1000.0 * 0.25, 1e-9);
    }

    #[test]
    fn ground_view_factor_turns_skyward_beyond_vertical() {
        // A rear facing above the horizon no longer sees the ground under the
        // row, so the whole ground view is unshaded.
        let resolved = PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: 0.5,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        }
        .resolve(120.0 * DEG_TO_RAD)
        .unwrap();
        let ResolvedBifacial::GroundViewFactor(model) = resolved else {
            panic!("expected a GroundViewFactor model");
        };
        approx(model.geometry.shaded_ground_view_factor, 0.0, 1e-12);
        approx(
            model.geometry.unshaded_ground_view_factor,
            (1.0 + (120.0_f64 * DEG_TO_RAD).cos()) / 2.0,
            1e-12,
        );
        approx(model.geometry.sky_under_module_view_factor, 1.0, 1e-12);
    }

    #[test]
    fn ground_view_factor_converges_to_the_isotropic_ground_view() {
        let model = ground_model(1.0e9, None, 1.0);
        let gain = model.rear_irradiance(&identity_iam(), inputs());
        let expected = 0.2 * 1000.0 * (1.0 + (30.0_f64 * DEG_TO_RAD).cos()) / 2.0;
        approx(gain, expected, 1e-3);
    }

    #[test]
    fn ground_view_factor_increases_monotonically_with_clearance() {
        let mut previous = 0.0;
        for step in 0..=40 {
            let clearance = step as f64 * 0.1;
            let model = ground_model(clearance, None, 1.0);
            let gain = model.rear_irradiance(&identity_iam(), inputs());
            assert!(
                gain >= previous - 1e-12,
                "gain fell at clearance {clearance}: {previous} -> {gain}"
            );
            previous = gain;
        }
    }

    #[test]
    fn ground_view_factor_applies_the_rear_obstruction_factor() {
        let model = ground_model(1.0, None, 0.5);
        let full = ground_model(1.0, None, 1.0);
        approx(
            model.rear_irradiance(&identity_iam(), inputs()),
            full.rear_irradiance(&identity_iam(), inputs()) * 0.5,
            1e-9,
        );
    }

    #[test]
    fn ground_view_factor_applies_the_rear_iam() {
        let model = ground_model(1.0, None, 1.0);
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let no_iam = model.rear_irradiance(&identity_iam(), inputs());
        let with_iam = model.rear_irradiance(&iam, inputs());
        let rear_tilt = std::f64::consts::PI - 30.0 * DEG_TO_RAD;
        approx(with_iam, no_iam * iam.ground(rear_tilt), 1e-9);
    }

    #[test]
    fn ground_view_factor_applies_rear_iam_to_sky_and_direct_beam() {
        let model = ground_model(1.0, Some(0.0), 1.0);
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let front_tilt = 30.0 * DEG_TO_RAD;
        let rear_tilt = std::f64::consts::PI - front_tilt;
        let rear_sky_view = (1.0 - front_tilt.cos()) / 2.0;
        let rear_aoi = 60.0 * DEG_TO_RAD;
        let actual = model.rear_irradiance(
            &iam,
            GroundViewFactorInputs {
                front_aoi_rad: std::f64::consts::PI - rear_aoi,
                ghi_w_m2: 0.0,
                dni_w_m2: 800.0,
                dhi_w_m2: 100.0,
                albedo: 0.2,
                shading: ShadingFactors::UNSHADED,
            },
        );

        let sky = 100.0 * rear_sky_view * iam.diffuse(rear_tilt);
        let beam = 800.0 * rear_aoi.cos() * iam.beam(rear_aoi);
        approx(actual, sky + beam, 1e-9);
    }

    #[test]
    fn ground_view_factor_applies_rear_shading_per_component() {
        let model = ground_model(1.0, Some(0.25), 0.9);
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let rear_tilt = std::f64::consts::PI - 30.0 * DEG_TO_RAD;
        let rear_aoi = 50.0 * DEG_TO_RAD;
        let shading = ShadingFactors {
            beam: 0.0,
            diffuse: 0.6,
            reflected: 0.4,
        };
        let actual = model.rear_irradiance(
            &iam,
            GroundViewFactorInputs {
                front_aoi_rad: std::f64::consts::PI - rear_aoi,
                ghi_w_m2: 900.0,
                dni_w_m2: 700.0,
                dhi_w_m2: 120.0,
                albedo: 0.2,
                shading,
            },
        );
        let expected_sky = 120.0 * model.geometry.sky_view_factor * 0.6 * iam.diffuse(rear_tilt);
        let expected_reflected = 0.25
            * (900.0 * model.geometry.unshaded_ground_view_factor
                + 120.0
                    * model.geometry.shaded_ground_view_factor
                    * model.geometry.sky_under_module_view_factor)
            * 0.4
            * iam.ground(rear_tilt);
        approx(actual, (expected_sky + expected_reflected) * 0.9, 1e-9);
    }

    #[test]
    fn ground_view_factor_uses_the_configured_albedo_override() {
        let overridden = ground_model(1.0, Some(0.5), 1.0);
        let environment = ground_model(1.0, None, 1.0);
        approx(
            overridden.rear_irradiance(&identity_iam(), inputs()),
            environment.rear_irradiance(&identity_iam(), inputs()) * 2.5,
            1e-9,
        );
    }

    #[test]
    fn ground_view_factor_keeps_the_rear_sky_and_beam_components() {
        let model = ground_model(1.0e9, None, 1.0);
        let sky_only = model.rear_irradiance(
            &identity_iam(),
            GroundViewFactorInputs {
                dhi_w_m2: 100.0,
                ghi_w_m2: 0.0,
                albedo: 0.0,
                ..inputs()
            },
        );
        approx(
            sky_only,
            100.0 * (1.0 - (30.0_f64 * DEG_TO_RAD).cos()) / 2.0,
            1e-9,
        );

        // The sun normal to the rear: front AOI = pi, rear AOI = 0.
        let beam_only = model.rear_irradiance(
            &identity_iam(),
            GroundViewFactorInputs {
                front_aoi_rad: std::f64::consts::PI,
                dni_w_m2: 800.0,
                ghi_w_m2: 0.0,
                ..inputs()
            },
        );
        approx(beam_only, 800.0, 1e-9);
    }

    #[test]
    fn opposite_surface_applies_shading_iam_and_obstruction() {
        let resolved = PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 0.9,
        }
        .resolve(30.0 * DEG_TO_RAD)
        .unwrap();
        let ResolvedBifacial::OppositeSurface(model) = resolved else {
            panic!("expected an OppositeSurface model");
        };
        assert_eq!(model.bifaciality_factor, 0.8);
        let rear_surface = SurfaceIrradiance {
            surface_id: 7,
            direct_w_m2: 500.0,
            diffuse_w_m2: 200.0,
            reflected_w_m2: 100.0,
            angle_of_incidence_rad: 0.0,
        };
        let gain = model.rear_irradiance(
            &identity_iam(),
            OppositeSurfaceInputs {
                rear_surface: &rear_surface,
                shading: ShadingFactors::UNSHADED,
            },
        );
        approx(gain, (500.0 + 200.0 + 100.0) * 0.9, 1e-9);

        // A blocked beam and halved diffuse scale only their components.
        let shaded = model.rear_irradiance(
            &identity_iam(),
            OppositeSurfaceInputs {
                rear_surface: &rear_surface,
                shading: ShadingFactors {
                    beam: 0.0,
                    diffuse: 0.5,
                    reflected: 1.0,
                },
            },
        );
        approx(shaded, (0.0 + 100.0 + 100.0) * 0.9, 1e-9);
    }

    #[test]
    fn opposite_surface_applies_the_rear_iam() {
        let resolved = PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 1.0,
        }
        .resolve(30.0 * DEG_TO_RAD)
        .unwrap();
        let ResolvedBifacial::OppositeSurface(model) = resolved else {
            panic!("expected an OppositeSurface model");
        };
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let rear_surface = SurfaceIrradiance {
            surface_id: 7,
            direct_w_m2: 500.0,
            diffuse_w_m2: 200.0,
            reflected_w_m2: 100.0,
            angle_of_incidence_rad: 30.0 * DEG_TO_RAD,
        };
        let rear_tilt = std::f64::consts::PI - 30.0 * DEG_TO_RAD;
        let gain = model.rear_irradiance(
            &iam,
            OppositeSurfaceInputs {
                rear_surface: &rear_surface,
                shading: ShadingFactors::UNSHADED,
            },
        );
        let expected = 500.0 * iam.beam(30.0 * DEG_TO_RAD)
            + 200.0 * iam.diffuse(rear_tilt)
            + 100.0 * iam.ground(rear_tilt);
        approx(gain, expected, 1e-9);
    }

    #[test]
    fn resolves_rejects_out_of_range_parameters() {
        let cases = [
            PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.0,
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 1.1,
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.8,
                rear_obstruction_factor: 1.1,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: 0.8,
                ground_clearance_m: -0.1,
                module_length_m: 1.7,
                ground_albedo: None,
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: 0.8,
                ground_clearance_m: 0.5,
                module_length_m: 0.0,
                ground_albedo: None,
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: 0.8,
                ground_clearance_m: 0.5,
                module_length_m: 1.7,
                ground_albedo: Some(1.5),
                rear_obstruction_factor: 1.0,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: f64::NAN,
                ground_clearance_m: 0.5,
                module_length_m: 1.7,
                ground_albedo: None,
                rear_obstruction_factor: 1.0,
            },
        ];
        for config in cases {
            assert!(config.validate().is_err(), "{config:?} must be rejected");
        }
    }

    #[test]
    fn resolved_models_evaluate_without_allocating() {
        let opposite = match (PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 0.9,
        })
        .resolve(30.0 * DEG_TO_RAD)
        .unwrap()
        {
            ResolvedBifacial::OppositeSurface(model) => model,
            _ => panic!("expected an OppositeSurface model"),
        };
        let ground = ground_model(1.0, None, 1.0);
        let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
        let rear_surface = SurfaceIrradiance {
            surface_id: 7,
            direct_w_m2: 500.0,
            diffuse_w_m2: 200.0,
            reflected_w_m2: 100.0,
            angle_of_incidence_rad: 30.0 * DEG_TO_RAD,
        };
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        for step in 0..=180 {
            let front_aoi_rad = step as f64 * DEG_TO_RAD;
            std::hint::black_box(opposite.rear_irradiance(
                &iam,
                OppositeSurfaceInputs {
                    rear_surface: &rear_surface,
                    shading: ShadingFactors::UNSHADED,
                },
            ));
            std::hint::black_box(ground.rear_irradiance(
                &iam,
                GroundViewFactorInputs {
                    front_aoi_rad,
                    ..inputs()
                },
            ));
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the equipment test binary installs the counting allocator");
        assert_eq!(after, before, "resolved bifacial evaluation allocated");
    }

    #[test]
    fn every_variant_round_trips_through_serde() {
        let configs = [
            PvBifacialConfig::None {},
            PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.8,
                rear_obstruction_factor: 0.9,
            },
            PvBifacialConfig::GroundViewFactor {
                bifaciality_factor: 0.75,
                ground_clearance_m: 1.0,
                module_length_m: 1.7,
                ground_albedo: Some(0.25),
                rear_obstruction_factor: 1.0,
            },
        ];
        for config in configs {
            let value = serde_json::to_value(&config).unwrap();
            let recovered: PvBifacialConfig = serde_json::from_value(value).unwrap();
            assert_eq!(recovered, config);
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(
            serde_json::from_value::<PvBifacialConfig>(serde_json::json!({
                "model": "opposite_surface",
                "bifaciality_factor": 0.8,
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<PvBifacialConfig>(serde_json::json!({"model": "unknown"}))
                .is_err()
        );
    }
}
