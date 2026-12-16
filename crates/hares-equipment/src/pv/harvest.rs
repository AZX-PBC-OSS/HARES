//! Shared DC-side PV harvest engine.
//!
//! [`PvHarvestSpec`] is the borrowed configuration view both [`PvConfig`] and
//! [`DcPvConfig`](super::config::DcPvConfig) expose through `as_harvest_spec`,
//! so array orientations, roof attachments, shading, incidence-angle and
//! bifacial resolution, and optical validation have one implementation.
//! [`PvHarvestModel`] owns the runtime optical, thermal, soiling, SAM LUT and
//! DC harvest pipeline and writes per-array DC power into pre-allocated
//! scratch storage.
//!
//! The model is deliberately DC-only: it performs no port writes, no AC
//! conversion or curtailment, no IEEE 1547 stepping and no equipment-level
//! checkpointing. Standalone [`PV`](super::PV) owns those concerns and applies
//! its inverter to the model's DC output; the DC-coupled hybrid battery
//! consumes the same model directly.
//!
//! [`PvConfig`]: super::config::PvConfig

use std::collections::HashMap;
use std::path::Path;

use chrono::Datelike;
use hares_types::{EnvironmentState, HaresError, SurfaceIrradiance, Warning};

use super::array_config::{
    ArrayType, ModuleType, PvArray, PvArraySpec, normalize_azimuth, surface_id_for_orientation,
};
use super::bifacial::{
    GroundViewFactorInputs, OppositeSurfaceInputs, PvBifacialConfig, ResolvedBifacial,
};
use super::config::{PvMountLocation, PvOrientation, opposite_orientation, opposite_plane_deg};
use super::iam::PvIamConfig;
use super::lut::{InterpolationMethod, PvLut};
use super::shading::{PvShadingConfig, ResolvedShading, ShadingFactors};
use super::soiling::{SoilingConfig, SoilingState};
use super::{
    DEFAULT_INVERTER_EFFICIENCY, DEFAULT_SURFACE_RESOLUTION_DEG, DEFAULT_SYSTEM_LOSSES_FRACTION,
    DEFAULT_T_REF_C, IRRADIANCE_AT_STC_W_M2, NOCT_REFERENCE_IRRADIANCE_W_M2, NOCT_REFERENCE_TEMP_C,
    NOCT_WIND_COEFFICIENT, NOCT_WIND_CONSTANT, NOCT_WIND_NUMERATOR, PVWATTS_SOILING_COMPONENT,
};

/// The borrowed DC-side configuration view shared by [`PvConfig`] and
/// [`DcPvConfig`](super::config::DcPvConfig).
///
/// It owns the single implementation of the orientation and roof-attachment
/// derivations plus the optical validation that the two configs must agree on.
///
/// [`PvConfig`]: super::config::PvConfig
pub struct PvHarvestSpec<'a> {
    pub(super) capacity_w: f64,
    pub(super) tilt_deg: Option<f64>,
    pub(super) azimuth_deg: Option<f64>,
    pub(super) mount_location: PvMountLocation,
    pub(super) attached_boundary_id: Option<u32>,
    pub(super) module_type: Option<&'a str>,
    pub(super) noct_c: Option<f64>,
    pub(super) array_type: Option<&'a str>,
    pub(super) system_losses_fraction: Option<f64>,
    pub(super) surface_resolution_deg: Option<f64>,
    pub(super) sam_lut_path: Option<&'a str>,
    pub(super) soiling: Option<&'a SoilingConfig>,
    pub(super) shading: Option<&'a PvShadingConfig>,
    pub(super) iam: Option<&'a PvIamConfig>,
    pub(super) bifacial: Option<&'a PvBifacialConfig>,
    pub(super) arrays: Option<&'a [PvArraySpec]>,
}

impl PvHarvestSpec<'_> {
    /// The surface sampling resolution in degrees.
    #[must_use]
    pub fn surface_resolution_deg(&self) -> f64 {
        self.surface_resolution_deg
            .unwrap_or(DEFAULT_SURFACE_RESOLUTION_DEG)
    }

    /// Each array's front orientation, in array order. A PV has no default
    /// tilt or azimuth: OS-HPXML requires `ArrayTilt` and one of `ArrayAzimuth`
    /// or `ArrayOrientation` (EPvalidator.sch), so a missing one is a
    /// [`HaresError::MissingInput`] naming `owner` and the field.
    ///
    /// This stays strictly front-only and 1:1 with `arrays`: roof attachment
    /// and the harvest model both zip the arrays against it.
    pub fn array_orientations(&self, owner: &str) -> crate::Result<Vec<PvOrientation>> {
        let resolution_deg = self.surface_resolution_deg();
        match self.arrays {
            Some(arrays) => arrays
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    resolve_orientation(
                        owner,
                        &format!("arrays[{i}]."),
                        a.tilt_deg,
                        a.azimuth_deg,
                        resolution_deg,
                    )
                })
                .collect(),
            None => Ok(vec![resolve_orientation(
                owner,
                "",
                self.tilt_deg,
                self.azimuth_deg,
                resolution_deg,
            )?]),
        }
    }

    /// The irradiance orientations the system registers: each array's front
    /// orientation, followed immediately by its opposite-facing rear
    /// orientation `(180 - tilt, (azimuth + 180) mod 360)` whenever the array
    /// resolves to [`PvBifacialConfig::OppositeSurface`]. The
    /// [`PvBifacialConfig::GroundViewFactor`] model reads horizontal
    /// irradiance directly and registers no extra Perez surface.
    ///
    /// A per-array `bifacial` block wins over the system-level fallback, and
    /// an explicit `model: "none"` opts a single array out.
    pub fn irradiance_orientations(&self, owner: &str) -> crate::Result<Vec<PvOrientation>> {
        let resolution_deg = self.surface_resolution_deg();
        let mut orientations = Vec::new();
        match self.arrays {
            Some(arrays) => {
                for (i, spec) in arrays.iter().enumerate() {
                    let front = resolve_orientation(
                        owner,
                        &format!("arrays[{i}]."),
                        spec.tilt_deg,
                        spec.azimuth_deg,
                        resolution_deg,
                    )?;
                    let rear = self.array_bifacial(Some(spec));
                    orientations.push(front);
                    if let Some(rear) = rear_orientation(front, rear, resolution_deg)? {
                        orientations.push(rear);
                    }
                }
            }
            None => {
                let front = resolve_orientation(
                    owner,
                    "",
                    self.tilt_deg,
                    self.azimuth_deg,
                    resolution_deg,
                )?;
                let rear = self.array_bifacial(None);
                orientations.push(front);
                if let Some(rear) = rear_orientation(front, rear, resolution_deg)? {
                    orientations.push(rear);
                }
            }
        }
        Ok(orientations)
    }

    /// The shading model an array resolves to: its own block when present
    /// (an explicit `model: "none"` opts out), otherwise the system-level
    /// fallback.
    #[must_use]
    pub fn array_shading<'s>(
        &'s self,
        spec: Option<&'s PvArraySpec>,
    ) -> Option<&'s PvShadingConfig> {
        spec.and_then(|spec| spec.shading.as_ref()).or(self.shading)
    }

    /// The incidence-angle modifier an array resolves to: its own block when
    /// present (an explicit `model: "none"` opts out), otherwise the
    /// system-level fallback.
    #[must_use]
    pub fn array_iam<'s>(&'s self, spec: Option<&'s PvArraySpec>) -> Option<&'s PvIamConfig> {
        spec.and_then(|spec| spec.iam.as_ref()).or(self.iam)
    }

    /// The bifacial model an array resolves to: its own block when present
    /// (an explicit `model: "none"` opts out), otherwise the system-level
    /// fallback.
    #[must_use]
    pub fn array_bifacial<'s>(
        &'s self,
        spec: Option<&'s PvArraySpec>,
    ) -> Option<&'s PvBifacialConfig> {
        spec.and_then(|spec| spec.bifacial.as_ref())
            .or(self.bifacial)
    }

    /// The `(roof boundary id, collector capacity watts)` pairs this config
    /// attaches: the multi-array path carries one pair per attached array,
    /// the single-array path at the top level. This is the single extraction
    /// both assembly (`register_pv_roof_shading`) and runtime reconciliation
    /// (`PV::pv_roof_attachments`) read, so the initial shading and every
    /// post-roster-change shading cannot diverge.
    #[must_use]
    pub fn roof_attachments(&self) -> Vec<(u32, f64)> {
        match self.arrays {
            Some(arrays) => arrays
                .iter()
                .filter_map(|array| {
                    array
                        .attached_boundary_id
                        .map(|boundary_id| (boundary_id, array.capacity_w))
                })
                .collect(),
            None => self
                .attached_boundary_id
                .map(|boundary_id| (boundary_id, self.capacity_w))
                .into_iter()
                .collect(),
        }
    }

    /// Reject a non-roof mount paired with any roof attachment.
    ///
    /// A ground or other mount never shades a roof, so an explicit
    /// `attached_boundary_id` (top-level or per array) contradicts the mount
    /// location. The single implementation reads [`Self::roof_attachments`],
    /// so standalone, multi-array and hybrid `DcPvConfig` paths all fail
    /// closed through [`Self::validate`].
    pub fn validate_mount_attachment(&self) -> crate::Result<()> {
        if self.mount_location.is_roof() {
            return Ok(());
        }
        let attachments = self.roof_attachments();
        if attachments.is_empty() {
            return Ok(());
        }
        let boundary_ids = attachments
            .iter()
            .map(|(boundary_id, _)| boundary_id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let field = if self.arrays.is_some() {
            "arrays[i].attached_boundary_id"
        } else {
            "attached_boundary_id"
        };
        Err(HaresError::Equipment(format!(
            "PV mount_location is \"{}\" but the configuration attaches to roof \
             boundary {boundary_ids}; set mount_location to \"roof\" or set \
             {field} to null",
            self.mount_location.as_str()
        )))
    }

    /// Reject each array's active optical models when they conflict with its
    /// SAM lookup table or its mounting type.
    pub fn validate_array_optics(&self) -> crate::Result<()> {
        match self.arrays {
            Some(arrays) => {
                for (i, spec) in arrays.iter().enumerate() {
                    validate_array_optics(
                        &format!("PV array[{i}]"),
                        spec.sam_lut_path.as_deref(),
                        spec.array_type.as_deref(),
                        self.array_iam(Some(spec)),
                        self.array_bifacial(Some(spec)),
                    )?;
                }
            }
            None => validate_array_optics(
                "PV array",
                self.sam_lut_path,
                self.array_type,
                self.array_iam(None),
                self.array_bifacial(None),
            )?,
        }
        Ok(())
    }

    /// The total nameplate DC capacity in W: the summed array capacities on
    /// the multi-array path, the top-level capacity otherwise.
    #[must_use]
    pub fn total_dc_capacity(&self) -> f64 {
        match self.arrays {
            Some(arrays) => arrays.iter().map(|array| array.capacity_w).sum(),
            None => self.capacity_w,
        }
    }

    /// Validate the DC-side fields for physical plausibility.
    ///
    /// Shared by [`PvConfig`](super::config::PvConfig) and
    /// [`DcPvConfig`](super::config::DcPvConfig): the AC-side checks live on
    /// `PvConfig` because a DC-only config cannot carry them.
    pub fn validate(&self) -> crate::Result<()> {
        // The declared total is read back and compared with the array sum.
        // Validate it on both paths: a NaN comparison is false and would
        // otherwise let a multi-array config bypass the mismatch check.
        if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
            return Err(HaresError::Equipment(
                "PV capacity_w must be finite and > 0".to_string(),
            ));
        }
        if let Some(shading) = self.shading {
            shading.validate()?;
        }
        if let Some(iam) = self.iam {
            iam.validate()?;
        }
        if let Some(bifacial) = self.bifacial {
            bifacial.validate()?;
        }

        if let Some(arrays) = self.arrays {
            if arrays.is_empty() {
                return Err(HaresError::Equipment(
                    "PV arrays list is empty; supply at least one array spec".to_string(),
                ));
            }
            for (i, spec) in arrays.iter().enumerate() {
                spec.validate()
                    .map_err(|e| HaresError::Equipment(format!("PV array[{i}]: {e}")))?;
            }
            let sum: f64 = arrays.iter().map(|a| a.capacity_w).sum();
            if (self.capacity_w - sum).abs() > 0.001 {
                return Err(HaresError::Equipment(format!(
                    "PV capacity_w ({}) does not match sum of array capacities ({}); \
                     set capacity_w to the total or drop the field",
                    self.capacity_w, sum
                )));
            }
        } else {
            // Single-array path: validate the top-level singular fields.
            if let Some(tilt) = self.tilt_deg {
                // EnergyPlus PVWatts.cc:118-119 validates tilt ∈ [0, 90];
                // panels at > 90° face the ground and collect no direct beam.
                if !tilt.is_finite() || !(0.0..=90.0).contains(&tilt) {
                    return Err(HaresError::Equipment(
                        "PV tilt_deg must be finite and within [0, 90]".to_string(),
                    ));
                }
            }
            if let Some(az) = self.azimuth_deg
                && (!az.is_finite() || !(0.0..360.0).contains(&az))
            {
                return Err(HaresError::Equipment(
                    "PV azimuth_deg must be finite and within [0, 360)".to_string(),
                ));
            }
        }

        self.validate_array_optics()?;
        self.validate_mount_attachment()?;

        if let Some(losses) = self.system_losses_fraction
            && (!losses.is_finite() || !(0.0..1.0).contains(&losses))
        {
            return Err(HaresError::Equipment(
                "PV system_losses_fraction must be finite and within [0, 1)".to_string(),
            ));
        }
        Ok(())
    }
}

/// Resolve one array's front orientation, naming the missing field's owner and
/// path when the input omits a required tilt or azimuth.
fn resolve_orientation(
    owner: &str,
    prefix: &str,
    tilt: Option<f64>,
    azimuth: Option<f64>,
    resolution_deg: f64,
) -> crate::Result<PvOrientation> {
    let require = |value: Option<f64>, field: &str| {
        value.ok_or_else(|| HaresError::MissingInput {
            owner: owner.to_string(),
            field: format!("{prefix}{field}"),
        })
    };
    let tilt_deg = require(tilt, "tilt_deg")?;
    let azimuth_deg = normalize_azimuth(require(azimuth, "azimuth_deg")?);
    Ok(PvOrientation {
        tilt_deg,
        azimuth_deg,
        surface_id: surface_id_for_orientation(tilt_deg, azimuth_deg, resolution_deg)?,
    })
}

/// The opposite-facing rear orientation for a front orientation, when the
/// array resolves to [`PvBifacialConfig::OppositeSurface`].
fn rear_orientation(
    front: PvOrientation,
    bifacial: Option<&PvBifacialConfig>,
    resolution_deg: f64,
) -> crate::Result<Option<PvOrientation>> {
    match bifacial {
        Some(PvBifacialConfig::OppositeSurface { .. }) => {
            Ok(Some(opposite_orientation(front, resolution_deg)?))
        }
        _ => Ok(None),
    }
}

/// Whether a config's IAM model is active (not the explicit `None` opt-out).
fn iam_is_active(iam: Option<&PvIamConfig>) -> bool {
    matches!(iam, Some(config) if !matches!(config, PvIamConfig::None {}))
}

/// Whether a config's bifacial model is active (not the explicit `None` opt-out).
fn bifacial_is_active(bifacial: Option<&PvBifacialConfig>) -> bool {
    matches!(bifacial, Some(config) if !matches!(config, PvBifacialConfig::None {}))
}

/// Reject an array's active optical models when they conflict with its SAM
/// lookup table or its mounting type.
fn validate_array_optics(
    label: &str,
    sam_lut_path: Option<&str>,
    array_type: Option<&str>,
    iam: Option<&PvIamConfig>,
    bifacial: Option<&PvBifacialConfig>,
) -> crate::Result<()> {
    if sam_lut_path.is_some() && iam_is_active(iam) {
        return Err(HaresError::Equipment(format!(
            "{label} combines an active iam model with sam_lut_path; the SAM lookup table \
             already embeds its own optical model"
        )));
    }
    if sam_lut_path.is_some() && bifacial_is_active(bifacial) {
        return Err(HaresError::Equipment(format!(
            "{label} combines an active bifacial model with sam_lut_path"
        )));
    }
    if bifacial_is_active(bifacial)
        && let Some(array_type) = array_type
        && matches!(
            ArrayType::from_str(array_type),
            Ok(ArrayType::InsulatedBack)
        )
    {
        return Err(HaresError::Equipment(format!(
            "{label} configures bifacial rear irradiance on an InsulatedBack array, which has \
             no rear aperture"
        )));
    }
    Ok(())
}

/// Compute cell temperature using the SAM-NOCT model with wind correction.
///
/// Returns °C. At `wind_speed_m_s = 1.0` the result is identical to the basic
/// NOCT formula (backward-compatible).
#[inline]
pub(super) fn cell_temperature_noct_wind(
    ambient_temp_c: f64,
    irradiance_w_m2: f64,
    noct_c: f64,
    wind_speed_m_s: f64,
) -> f64 {
    let noct_factor = (noct_c - NOCT_REFERENCE_TEMP_C) / NOCT_REFERENCE_IRRADIANCE_W_M2;
    let wind_correction = NOCT_WIND_NUMERATOR
        / (NOCT_WIND_CONSTANT + NOCT_WIND_COEFFICIENT * wind_speed_m_s.max(0.0));
    ambient_temp_c + irradiance_w_m2 * noct_factor * wind_correction
}

/// Compute direct-path (non-LUT) DC and AC power for a single array.
///
/// Used by the observer histogram to compare LUT-path results against the
/// equivalent direct computation. Only compiled when at least one of `test`
/// or `observe` is active: in stripped release builds the function is dead.
#[cfg(any(test, feature = "observe"))]
#[inline]
pub(super) fn compute_direct_power(
    array: &PvArray,
    irradiance_w_m2: f64,
    ambient_temp_c: f64,
    wind_speed_m_s: f64,
    system_losses_fraction: f64,
    inverter_efficiency: f64,
) -> (f64, f64) {
    let cell_temp_c = cell_temperature_noct_wind(
        ambient_temp_c,
        irradiance_w_m2,
        array.noct_c,
        wind_speed_m_s,
    );
    let gamma = array.module_type.gamma_per_c();
    let temp_derate = (1.0 + gamma * (cell_temp_c - DEFAULT_T_REF_C)).max(0.0);
    let mut dc_power_w =
        array.capacity_w * (irradiance_w_m2 / IRRADIANCE_AT_STC_W_M2) * temp_derate;
    dc_power_w *= 1.0 - system_losses_fraction;
    let ac_power_w = (dc_power_w * inverter_efficiency).max(0.0);
    (dc_power_w, ac_power_w)
}

/// The array's front shaded plane-of-array irradiance before the
/// incidence-angle modifier and before soiling.
///
/// Mirrors the harvest's three shading branches so the `IAM_FACTOR`
/// aggregate's denominator is the shaded POA the modifier acts on, not the
/// soiled value; soiling is deliberately excluded so the ratio isolates the
/// modifier. The harvest keeps its own inline branches because its uniform
/// case multiplies soiling before the shading factor, and reusing this
/// helper there would perturb the bitwise legacy parity.
#[inline]
fn shaded_front_poa_w_m2(
    direct_w_m2: f64,
    diffuse_w_m2: f64,
    reflected_w_m2: f64,
    factors: ShadingFactors,
) -> f64 {
    if factors.is_unshaded() {
        (direct_w_m2 + diffuse_w_m2 + reflected_w_m2).max(0.0)
    } else if let Some(factor) = factors.uniform() {
        (direct_w_m2 + diffuse_w_m2 + reflected_w_m2).max(0.0) * factor
    } else {
        (direct_w_m2 * factors.beam
            + diffuse_w_m2 * factors.diffuse
            + reflected_w_m2 * factors.reflected)
            .max(0.0)
    }
}

/// The array's effective rear plane-of-array irradiance after rear shading,
/// incidence-angle modifier and rear obstruction, before the bifaciality
/// factor. Zero for a monofacial array; fails closed when an `OppositeSurface`
/// array's registered rear surface is absent from the step's weather.
fn array_rear_poa(
    env: &EnvironmentState,
    front_irr: &SurfaceIrradiance,
    array: &PvArray,
    month: u32,
) -> crate::Result<f64> {
    match &array.bifacial {
        ResolvedBifacial::None => Ok(0.0),
        ResolvedBifacial::OppositeSurface(model) => {
            let surface_id = array.rear_surface_id.ok_or_else(|| {
                HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} has an OppositeSurface bifacial model but no \
                     registered rear surface",
                    array.tilt_deg, array.azimuth_deg
                ))
            })?;
            let rear_surface = env
                .weather
                .solar_irradiance
                .iter()
                .find(|entry| entry.surface_id == surface_id)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "PV rear surface_id {surface_id} not found in weather.solar_irradiance"
                    ))
                })?;
            let shading = array.rear_shading.factors(
                env.weather.solar_altitude_deg,
                env.weather.solar_azimuth_deg,
                month,
            );
            Ok(model.rear_irradiance(
                &array.iam,
                OppositeSurfaceInputs {
                    rear_surface,
                    shading,
                },
            ))
        }
        ResolvedBifacial::GroundViewFactor(model) => {
            let shading = array.rear_shading.factors(
                env.weather.solar_altitude_deg,
                env.weather.solar_azimuth_deg,
                month,
            );
            let inputs = GroundViewFactorInputs {
                front_aoi_rad: front_irr.angle_of_incidence_rad,
                ghi_w_m2: env.weather.ghi_w_m2.max(0.0),
                dni_w_m2: env.weather.dni_w_m2.max(0.0),
                dhi_w_m2: env.weather.dhi_w_m2.max(0.0),
                albedo: env.weather.ground_albedo,
                shading,
            };
            Ok(model.rear_irradiance(&array.iam, inputs))
        }
    }
}

/// One array's DC harvest output and the observations the aggregate telemetry
/// is derived from.
#[derive(Clone, Debug)]
pub(super) struct ArrayStepOutput {
    pub(super) dc_power_w: f64,
    /// The array's scalar-efficiency AC contribution. Read by the tests; the
    /// aggregate AC sum is taken by the caller over the DC scratch so the
    /// legacy path stays bitwise.
    #[cfg(test)]
    pub(super) ac_power_w: f64,
    /// The electrical plane-of-array irradiance (`G_elec`): the front
    /// effective POA plus the bifaciality-weighted rear POA. Published as
    /// `tk::IRRADIANCE_W_M2` and used for the DC power.
    pub(super) irradiance_w_m2: f64,
    pub(super) cell_temp_c: f64,
    /// The POA-weighted effective shading fraction for this array's step,
    /// aggregated into the capacity-weighted `tk::SHADING_FACTOR` telemetry.
    pub(super) effective_shading: f64,
    /// The front shaded POA before the incidence-angle modifier and before
    /// soiling; the `IAM_FACTOR` aggregate's denominator.
    pub(super) front_shaded_poa_w_m2: f64,
    /// The front shaded POA after the incidence-angle modifier and before
    /// soiling; the `IAM_FACTOR` aggregate's numerator.
    pub(super) front_iam_poa_w_m2: f64,
    /// The effective rear POA after rear shading, incidence-angle modifier
    /// and rear obstruction, before the bifaciality factor.
    pub(super) rear_poa_w_m2: f64,
    pub(super) interp_method: Option<InterpolationMethod>,
    #[cfg(any(test, feature = "observe"))]
    pub(super) dc_power_w_before_losses: f64,
    #[cfg(any(test, feature = "observe"))]
    pub(super) lut_path_active: bool,
}

/// The aggregate DC harvest result for one step.
#[derive(Clone, Copy, Debug, Default)]
pub struct HarvestOutput {
    /// Total array DC power before inverter efficiency and curtailment, W.
    pub total_dc_power_w: f64,
    /// Capacity-weighted mean electrical plane-of-array irradiance, W/m2.
    pub mean_irradiance_w_m2: f64,
    /// Capacity-weighted mean cell temperature, °C.
    pub mean_cell_temp_c: f64,
    /// Capacity-weighted mean effective shading fraction.
    pub mean_shading_factor: f64,
    /// Aggregate post-IAM over pre-IAM shaded front POA; 1.0 when inactive.
    pub iam_factor: f64,
    /// Capacity-weighted mean effective rear POA before the bifaciality
    /// factor, W/m2.
    pub mean_rear_irradiance_w_m2: f64,
    /// The soiling ratio applied this step.
    pub soiling_ratio: f64,
    /// Whether any array's LUT lookup fell back to nearest-neighbour.
    pub lut_nn_fallback: bool,
    #[cfg(feature = "observe")]
    pub(super) any_lut_path: bool,
    #[cfg(feature = "observe")]
    pub(super) total_dc_before_losses: f64,
}

/// The runtime DC harvest engine.
///
/// Owns the resolved arrays, their LUTs, the soiling state and the
/// pre-allocated per-array DC scratch. [`step`](Self::step) advances soiling
/// once and fills the scratch; [`output`](Self::output) returns the
/// aggregate.
pub struct PvHarvestModel {
    pub(super) arrays: Vec<PvArray>,
    pub(super) roof_attachments: Vec<(u32, f64)>,
    pub(super) system_losses_fraction: f64,
    pub(super) effective_system_losses_fraction: f64,
    pub(super) luts_by_surface: HashMap<u32, PvLut>,
    pub(super) soiling_config: Option<SoilingConfig>,
    pub(super) soiling_state: Option<SoilingState>,
    pub(super) iam_active: bool,
    pub(super) bifacial_active: bool,
    /// Scalar efficiency used to recover DC from a legacy SAM LUT that carries
    /// no internal inverter metadata, and by the observe-only direct-power
    /// comparison. It never converts the model's DC output to AC.
    pub(super) inverter_efficiency: f64,
    /// Pre-allocated per-array DC output, in array order.
    pub(super) scratch: Vec<f64>,
    output: HarvestOutput,
}

impl PvHarvestModel {
    /// An uninitialised model with no arrays. `PV::new` holds one until
    /// [`init`](crate::Equipment::init) replaces it with a configured model;
    /// stepping it yields zero output, matching the pre-init contract.
    pub(crate) fn empty() -> Self {
        Self {
            arrays: Vec::new(),
            roof_attachments: Vec::new(),
            system_losses_fraction: DEFAULT_SYSTEM_LOSSES_FRACTION,
            effective_system_losses_fraction: DEFAULT_SYSTEM_LOSSES_FRACTION,
            luts_by_surface: HashMap::new(),
            soiling_config: None,
            soiling_state: None,
            iam_active: false,
            bifacial_active: false,
            inverter_efficiency: DEFAULT_INVERTER_EFFICIENCY,
            scratch: Vec::new(),
            output: HarvestOutput::default(),
        }
    }

    /// Build the model from a DC-side spec, resolving the arrays, loading
    /// their LUTs and constructing the soiling state.
    ///
    /// `owner` names the equipment in missing-input and LUT diagnostics.
    /// `inverter_efficiency` is the scalar efficiency used only to recover DC
    /// from a legacy SAM LUT without internal metadata (and by the
    /// observe-only direct-power comparison); a DC-only caller supplies its
    /// own.
    pub fn new(
        spec: PvHarvestSpec<'_>,
        env: &EnvironmentState,
        warnings: &mut Vec<Warning>,
        owner: &str,
        inverter_efficiency: f64,
    ) -> crate::Result<Self> {
        let surface_resolution_deg = spec.surface_resolution_deg();
        if !surface_resolution_deg.is_finite() || surface_resolution_deg <= 0.0 {
            return Err(HaresError::Equipment(
                "PV surface_resolution_deg must be finite and > 0".to_string(),
            ));
        }
        let orientations = spec.array_orientations(owner)?;
        let single_array;
        let array_specs: &[PvArraySpec] = match spec.arrays {
            Some(specs) => specs,
            None => {
                single_array = [PvArraySpec {
                    capacity_w: spec.capacity_w,
                    tilt_deg: spec.tilt_deg,
                    azimuth_deg: spec.azimuth_deg,
                    module_type: spec.module_type.map(str::to_string),
                    noct_c: spec.noct_c,
                    array_type: spec.array_type.map(str::to_string),
                    sam_lut_path: spec.sam_lut_path.map(str::to_string),
                    attached_boundary_id: spec.attached_boundary_id,
                    shading: None,
                    iam: None,
                    bifacial: None,
                }];
                &single_array[..]
            }
        };
        let resolution_deg = surface_resolution_deg;
        let arrays = array_specs
            .iter()
            .zip(&orientations)
            .map(|(array_spec, orientation)| {
                // OS-HPXML defaults.rb apply_pv_systems: module type Standard.
                let module_type = array_spec
                    .module_type
                    .as_deref()
                    .map(ModuleType::from_str)
                    .transpose()?
                    .unwrap_or(ModuleType::Standard);
                let array_type = array_spec
                    .array_type
                    .as_deref()
                    .map(ArrayType::from_str)
                    .transpose()?
                    .unwrap_or(ArrayType::OpenRack);
                // Per-array override wins; otherwise the system-level
                // fallback; otherwise unshaded / inactive.
                let shading_config = spec.array_shading(Some(array_spec));
                let shading = shading_config
                    .map(|config| config.resolve(orientation.tilt_deg, orientation.azimuth_deg))
                    .transpose()?
                    .unwrap_or_default();
                let iam = spec
                    .array_iam(Some(array_spec))
                    .map(|config| config.resolve())
                    .transpose()?
                    .unwrap_or_default();
                let bifacial = spec
                    .array_bifacial(Some(array_spec))
                    .map(|config| config.resolve(orientation.tilt_deg.to_radians()))
                    .transpose()?
                    .unwrap_or_default();
                // The opposite-facing rear plane and its own shading: derived
                // from the same helper `PvHarvestSpec::irradiance_orientations`
                // and `PV::pv_orientations` use, so registration, lookup,
                // roster reconciliation and rear shading share one source of
                // truth.
                let rear_surface_id = match &bifacial {
                    ResolvedBifacial::OppositeSurface(_) => {
                        Some(opposite_orientation(*orientation, resolution_deg)?.surface_id)
                    }
                    _ => None,
                };
                let rear_shading = if bifacial.is_active() {
                    let (rear_tilt_deg, rear_azimuth_deg) =
                        opposite_plane_deg(orientation.tilt_deg, orientation.azimuth_deg);
                    shading_config
                        .map(|config| config.resolve(rear_tilt_deg, rear_azimuth_deg))
                        .transpose()?
                        .unwrap_or_default()
                } else {
                    ResolvedShading::default()
                };
                let array = PvArray {
                    tilt_deg: orientation.tilt_deg,
                    azimuth_deg: orientation.azimuth_deg,
                    capacity_w: array_spec.capacity_w,
                    noct_c: array_spec.noct_c.unwrap_or(array_type.noct_c()),
                    module_type,
                    array_type,
                    surface_id: Some(orientation.surface_id),
                    sam_lut_path: array_spec.sam_lut_path.clone(),
                    shading,
                    iam,
                    bifacial,
                    rear_surface_id,
                    rear_shading,
                };
                array.validate()?;
                Ok(array)
            })
            .collect::<crate::Result<Vec<_>>>()?;
        if arrays.is_empty() {
            return Err(HaresError::InvariantViolation {
                check_name: "pv_has_arrays".to_string(),
                value: 0.0,
                tolerance: 0.0,
            });
        }
        let roof_attachments = spec.roof_attachments();
        let iam_active = arrays.iter().any(|array| array.iam.is_active());
        let bifacial_active = arrays.iter().any(|array| array.bifacial.is_active());

        let mut luts_by_surface = HashMap::new();
        for (array, orientation) in arrays.iter().zip(&orientations) {
            let surface_id = orientation.surface_id;
            let Some(_entry) = env
                .weather
                .solar_irradiance
                .iter()
                .find(|entry| entry.surface_id == surface_id)
            else {
                return Err(HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} (surface_id={}) has no matching SurfaceIrradiance entry",
                    array.tilt_deg, array.azimuth_deg, surface_id
                )));
            };
            if let Some(rear_id) = array.rear_surface_id
                && !env
                    .weather
                    .solar_irradiance
                    .iter()
                    .any(|entry| entry.surface_id == rear_id)
            {
                return Err(HaresError::Equipment(format!(
                    "PV array tilt={} azimuth={} has no matching rear SurfaceIrradiance entry \
                     (surface_id={rear_id})",
                    array.tilt_deg, array.azimuth_deg
                )));
            }
            if let Some(path) = array.sam_lut_path.as_deref() {
                let lut = PvLut::from_path(Path::new(path))?;
                check_lut_location(&lut, path, warnings, owner);

                // Warn once at load time if the LUT lacks SAM's
                // internal inverter efficiency and system losses metadata.
                // Legacy LUTs (an older Python adapter) and CSV LUTs omit
                // these fields; the correction defaults to the pre-metadata
                // fallback, which may produce 4-18% systematic bias.
                let sam_inv_eff = lut.sam_inv_eff();
                if sam_inv_eff <= 0.0 || sam_inv_eff > 1.0 {
                    tracing::warn!(
                        lut_path = %path,
                        sam_inv_eff = sam_inv_eff,
                        "PV LUT lacks SAM inverter efficiency metadata; \
                         fallback applies HARES inverter_efficiency to SAM AC output. \
                         Re-generate LUT with updated sam_pv.py adapter.",
                    );
                } else if (sam_inv_eff - inverter_efficiency).abs() > 1e-6 {
                    // SAM's PVWatts AC output embeds the inv_eff that was
                    // passed to it at generation time. When the LUT metadata
                    // inv_eff differs from the configured inverter_efficiency, the
                    // metadata correction path will recover DC from sam_inv_eff and
                    // re-apply inverter_efficiency, producing AC scaled by
                    // inverter_efficiency / sam_inv_eff. This is correct for the
                    // deliberate-mismatch use case but indicates a
                    // likely misconfiguration when the intent was to use the same
                    // value in both places. Warn so users can verify.
                    tracing::warn!(
                        lut_path = %path,
                        lut_sam_inv_eff = sam_inv_eff,
                        configured_inverter_efficiency = inverter_efficiency,
                        "PV LUT SAM inverter efficiency ({sam_inv_eff}) differs from \
                         configured inverter_efficiency ({inverter_efficiency}); \
                         AC power will be scaled by {:.4} / {sam_inv_eff} = {:.4}.",
                        inverter_efficiency,
                        inverter_efficiency / sam_inv_eff,
                    );
                }

                luts_by_surface.insert(surface_id, lut);
            }
        }

        let soiling_config = spec.soiling.cloned();
        let soiling_state = soiling_config
            .as_ref()
            .map(|config| SoilingState::new(config, env.time_step_secs()));

        let system_losses_fraction = spec
            .system_losses_fraction
            .unwrap_or(DEFAULT_SYSTEM_LOSSES_FRACTION);
        // Diagnostic, once at init: the LUT embeds the SAM default losses, so a
        // configured loss value far from the PVWatts v5 default may produce
        // inconsistent results between the LUT and non-LUT paths. The user may
        // deliberately configure a different loss value.
        let abs_diff = (system_losses_fraction - DEFAULT_SYSTEM_LOSSES_FRACTION).abs();
        if abs_diff > 0.01 {
            warnings.push(Warning::new(
                owner,
                format!(
                    "PV system_losses_fraction ({system_losses_fraction}) deviates from the PVWatts v5 \
                     default ({DEFAULT_SYSTEM_LOSSES_FRACTION}) by >1pp. If the SAM \
                     LUT was generated with default losses, the LUT and non-LUT \
                     paths may produce inconsistent results.",
                ),
            ));
        }

        // When the Kimber soiling model is active, subtract the
        // PVWatts static soiling component (2% = 0.02) from
        // system_losses_fraction to prevent double-counting:
        //   1. Kimber dynamic soiling → applied as irradiance reduction
        //   2. system_losses_fraction → applied as DC derate
        // The PVWatts v5 default 14% includes a 0.98 soiling multiplier;
        // without reconciliation, both would apply simultaneously.
        let effective_system_losses_fraction = if soiling_config.is_some() {
            let adjusted = (system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0);
            if spec.system_losses_fraction.is_some() {
                // The user provided their own system_losses_fraction but the
                // static soiling component was auto-removed. Warn so they can
                // verify the effective value matches their intent.
                tracing::warn!(
                    configured = system_losses_fraction,
                    removed = PVWATTS_SOILING_COMPONENT,
                    effective = adjusted,
                    "PV system_losses_fraction reduced by PVWatts static soiling component \
                     (2%) because dynamic Kimber soiling model is active. \
                     Verify effective_system_losses_fraction matches intent.",
                );
            }
            adjusted
        } else {
            system_losses_fraction
        };

        // Invariant: soiling_config and soiling_state must agree.
        // Debug-build staging check: `new` constructs SoilingState from the
        // config above.
        #[cfg(debug_assertions)]
        {
            if soiling_config.is_some() && soiling_state.is_none() {
                panic!(
                    "PV soiling config is set but soiling state is None; \
                     config/staging mismatch: PvHarvestModel::new() should have \
                     constructed SoilingState from the config."
                );
            }
        }

        let scratch = vec![0.0; arrays.len()];
        Ok(Self {
            arrays,
            roof_attachments,
            system_losses_fraction,
            effective_system_losses_fraction,
            luts_by_surface,
            soiling_config,
            soiling_state,
            iam_active,
            bifacial_active,
            inverter_efficiency,
            scratch,
            output: HarvestOutput::default(),
        })
    }

    /// Advance soiling once and harvest every array's DC power into the
    /// pre-allocated scratch, aggregating the observations.
    pub fn step(&mut self, env: &EnvironmentState) -> crate::Result<()> {
        // Advance soiling model with current-timestep rainfall.
        let soiling_ratio = match (&self.soiling_config, &mut self.soiling_state) {
            (Some(cfg), Some(state)) => {
                state.step(cfg, env.weather.rainfall_m, env.time_step_secs(), false)
            }
            _ => 1.0,
        };

        // Observer: capture soiling_loss at each timestep.
        #[cfg(feature = "observe")]
        {
            let soiling_loss = 1.0 - soiling_ratio;
            if soiling_loss > 0.0 {
                tracing::debug!(
                    soiling_loss = soiling_loss,
                    soiling_ratio = soiling_ratio,
                    "PV soiling loss accumulated",
                );
            }
        }

        // Invariant: when soiling is active, verify the soiling ratio
        // is plausible (in [0, 1], a typed error in every build). Combined
        // soiling above 35% is legitimate (heavy soiling configs), so the
        // former warn on it is deleted: the ratio is published in
        // `SOILING_RATIO` telemetry.
        if !(0.0..=1.0).contains(&soiling_ratio) {
            return Err(HaresError::InvariantViolation {
                check_name: "pv_soiling_ratio_bounds".to_string(),
                value: soiling_ratio,
                tolerance: 0.0,
            });
        }

        // The month and solar position drive every array's shading; each
        // array resolves its own factors inside the loop below.
        let month = env.current_time.month();

        let mut total_dc_power_w = 0.0;
        let mut total_irradiance_weighted = 0.0;
        let mut total_cell_temp_weighted = 0.0;
        let mut total_capacity_w = 0.0;
        let mut total_shading_weighted = 0.0;
        let mut total_iam_pre_weighted = 0.0;
        let mut total_iam_post_weighted = 0.0;
        let mut total_rear_weighted = 0.0;
        let mut lut_nn_fallback = false;
        #[cfg(feature = "observe")]
        let (mut any_lut_path, mut total_dc_before_losses) = (false, 0.0);

        for i in 0..self.arrays.len() {
            let capacity_w = self.arrays[i].capacity_w;
            let output = {
                let array = &self.arrays[i];
                let surface_id = array.surface_id.ok_or_else(|| {
                    HaresError::Equipment(
                        "PV array is missing surface_id; call init() before step()".to_string(),
                    )
                })?;
                let irr = env
                    .weather
                    .solar_irradiance
                    .iter()
                    .find(|entry| entry.surface_id == surface_id)
                    .ok_or_else(|| {
                        HaresError::Equipment(format!(
                            "PV surface_id {} not found in weather.solar_irradiance",
                            surface_id
                        ))
                    })?;
                let factors = array.shading.factors(
                    env.weather.solar_altitude_deg,
                    env.weather.solar_azimuth_deg,
                    month,
                );
                self.step_one_array(env, irr, array, soiling_ratio, factors, month)?
            };
            if output.interp_method == Some(InterpolationMethod::NearestNeighbor) {
                lut_nn_fallback = true;
            }
            #[cfg(feature = "observe")]
            {
                if output.lut_path_active {
                    any_lut_path = true;
                }
                total_dc_before_losses += output.dc_power_w_before_losses;
            }
            self.scratch[i] = output.dc_power_w;
            total_dc_power_w += output.dc_power_w;
            total_irradiance_weighted += output.irradiance_w_m2 * capacity_w;
            total_cell_temp_weighted += output.cell_temp_c * capacity_w;
            total_shading_weighted += output.effective_shading * capacity_w;
            total_iam_pre_weighted += output.front_shaded_poa_w_m2 * capacity_w;
            total_iam_post_weighted += output.front_iam_poa_w_m2 * capacity_w;
            total_rear_weighted += output.rear_poa_w_m2 * capacity_w;
            total_capacity_w += capacity_w;
        }

        let mean_irradiance_w_m2 = if total_capacity_w > 0.0 {
            total_irradiance_weighted / total_capacity_w
        } else {
            0.0
        };
        let mean_cell_temp_c = if total_capacity_w > 0.0 {
            total_cell_temp_weighted / total_capacity_w
        } else {
            env.weather.outdoor_temp_c
        };
        let mean_shading_factor = if total_capacity_w > 0.0 {
            total_shading_weighted / total_capacity_w
        } else {
            1.0
        };
        // Aggregate post-IAM front POA over the pre-IAM shaded front POA;
        // 1.0 when the denominator is zero (night, or a fully shaded array).
        let iam_factor = if total_iam_pre_weighted > 0.0 {
            total_iam_post_weighted / total_iam_pre_weighted
        } else {
            1.0
        };
        let mean_rear_irradiance_w_m2 = if total_capacity_w > 0.0 {
            total_rear_weighted / total_capacity_w
        } else {
            0.0
        };

        self.output = HarvestOutput {
            total_dc_power_w,
            mean_irradiance_w_m2,
            mean_cell_temp_c,
            mean_shading_factor,
            iam_factor,
            mean_rear_irradiance_w_m2,
            soiling_ratio,
            lut_nn_fallback,
            #[cfg(feature = "observe")]
            any_lut_path,
            #[cfg(feature = "observe")]
            total_dc_before_losses,
        };
        Ok(())
    }

    /// Compute DC and AC power for a single PV array.
    ///
    /// Two paths exist depending on whether a SAM PVWatts lookup table (LUT)
    /// is configured for this array's surface:
    ///
    /// **Non-LUT path**: computes cell temperature via the SAM-NOCT wind
    /// model, applies temperature derating, then system losses and inverter
    /// efficiency to produce DC and AC power from tilted-surface irradiance.
    ///
    /// **LUT path**: delegates power prediction to a pre-computed SAM PVWatts
    /// LUT that maps solar geometry (zenith, azimuth), irradiance components
    /// (GHI, DNI, DHI), and ambient temperature to AC power. The LUT is
    /// assumed to have been generated **with** the PVWatts v5 default 14%
    /// system losses and 96% inverter efficiency baked in (standard SAM
    /// practice). HARES reverses these baked-in values using the LUT's
    /// embedded SAM metadata (`inv_eff` / `losses`), then re-applies its own
    /// configurable `system_losses_fraction` and `inverter_efficiency` for
    /// consistency with the non-LUT path. Legacy LUTs without SAM metadata
    /// bypass the correction (results may be biased).
    ///
    /// Both paths apply soiling and shading reduction before the power
    /// calculation. In the non-LUT path soiling/shading reduce irradiance;
    /// in the LUT path soiling/shading are applied as a DC-side derating
    /// after recovering raw DC from the LUT's AC output, keeping the
    /// inverter model boundary intact.
    ///
    /// Returns the array's DC power and the observations the aggregate
    /// telemetry is derived from. The AC contribution is not part of the
    /// production output: the caller applies the inverter over
    /// [`per_array_dc_w`](Self::per_array_dc_w) so the legacy scalar path
    /// stays bit-for-bit.
    pub(super) fn step_one_array(
        &self,
        env: &EnvironmentState,
        irr: &SurfaceIrradiance,
        array: &PvArray,
        soiling_ratio: f64,
        factors: ShadingFactors,
        month: u32,
    ) -> crate::Result<ArrayStepOutput> {
        // Soiling and shading reduce effective irradiance reaching the cells.
        // Applied before cell temperature and power calculations so that a
        // shaded/soiled panel also runs cooler (less absorbed irradiance as heat).
        //
        // Unshaded arrays keep the exact pre-shading expression (zero ULP
        // drift, preserving bitwise golden parity). Lumped Fixed/Monthly
        // arrays scale the summed POA by their scalar factor directly rather
        // than through the POA-weighted division, preserving their bitwise
        // fast path. Geometric variants scale each component by its own
        // view factor. An active incidence-angle modifier scales each
        // component by its own factor before the sum.
        let tilt_rad = array.tilt_deg.to_radians();
        let front_shaded_poa = shaded_front_poa_w_m2(
            irr.direct_w_m2,
            irr.diffuse_w_m2,
            irr.reflected_w_m2,
            factors,
        );
        let front_iam_poa = if array.iam.is_active() {
            (irr.direct_w_m2 * factors.beam * array.iam.beam(irr.angle_of_incidence_rad)
                + irr.diffuse_w_m2 * factors.diffuse * array.iam.diffuse(tilt_rad)
                + irr.reflected_w_m2 * factors.reflected * array.iam.ground(tilt_rad))
            .max(0.0)
        } else {
            front_shaded_poa
        };
        let irradiance_w_m2 = if array.iam.is_active() {
            front_iam_poa * soiling_ratio
        } else if factors.is_unshaded() {
            (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2).max(0.0) * soiling_ratio
        } else if let Some(factor) = factors.uniform() {
            (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2).max(0.0)
                * soiling_ratio
                * factor
        } else {
            (irr.direct_w_m2 * factors.beam
                + irr.diffuse_w_m2 * factors.diffuse
                + irr.reflected_w_m2 * factors.reflected)
                .max(0.0)
                * soiling_ratio
        };
        let effective_shading =
            factors.effective_poa_factor(irr.direct_w_m2, irr.diffuse_w_m2, irr.reflected_w_m2);
        let ambient_temp_c = env.weather.outdoor_temp_c;

        if let Some(lut) = array
            .surface_id
            .and_then(|surface_id| self.luts_by_surface.get(&surface_id))
        {
            // Solar zenith from altitude: zenith = 90° - altitude.
            // Clamped to 0° minimum (sun at zenith is 0°).
            let solar_zenith_deg = (90.0 - env.weather.solar_altitude_deg).max(0.0);
            let solar_azimuth_deg = env.weather.solar_azimuth_deg;
            let ghi = env.weather.ghi_w_m2.max(0.0);
            let dni = env.weather.dni_w_m2.max(0.0);
            let dhi = env.weather.dhi_w_m2.max(0.0);
            let (raw_lut_ac_w, interp_method) = lut.interpolate(
                solar_zenith_deg,
                solar_azimuth_deg,
                ghi,
                dni,
                dhi,
                ambient_temp_c,
            );
            let raw_lut_ac_w = raw_lut_ac_w.max(0.0);

            let cell_temp_c = cell_temperature_noct_wind(
                ambient_temp_c,
                irradiance_w_m2,
                lut.sam_noct_c().unwrap_or(array.noct_c),
                env.weather.wind_speed_m_s,
            );

            let sam_inv_eff = lut.sam_inv_eff();
            let sam_losses = lut.sam_losses();

            // SAM's PVWatts already applies its own internal
            // inverter efficiency (inv_eff) and system losses (losses) when
            // producing the AC output stored in the LUT. Recover the true DC
            // power from the *raw* LUT AC (no soiling/shading), then apply
            // soiling at the DC level before re-converting through HARES'
            // inverter model. This ensures dc_power_w reflects true DC-side
            // derating rather than a post-inverter back-calculation.
            //
            // For the current scalar-only LUT metadata format (sam_inv_eff
            // and sam_losses are single f64 scalars, see lut.rs:105-106 and
            // sam_pv.py:316), soiling at DC vs AC is mathematically equivalent
            // (commutativity under real-number arithmetic). Output is
            // numerically identical to pre-fix for all LUTs this codebase
            // can currently produce. The DC-side structure only becomes
            // behaviorally meaningful when the LUT format gains a genuine
            // part-load inverter efficiency curve (not exposed by PySAM's
            // PVWatts module).
            //
            // SAM PVWatts v8 defaults: inv_eff = 96%, losses = 14%
            // (NREL/TP-7A40-80694). SSC declares both with unit "%"
            // (cmod_pvwattsv5.cpp:53-54). The Python adapter divides by
            // 100 so the Rust consumer receives fraction form (0.96, 0.14).
            let dc_no_losses = if sam_inv_eff > 0.0 && sam_inv_eff <= 1.0 {
                raw_lut_ac_w / sam_inv_eff / (1.0 - sam_losses).max(1e-9)
            } else {
                raw_lut_ac_w / self.inverter_efficiency.max(1e-9)
            };

            // Apply soiling and the effective POA shading as DC-side
            // derating. Fixed/Monthly return their exact scalar factor from
            // `effective_poa_factor`, geometric variants the POA-weighted
            // ratio.
            let dc_soiled = dc_no_losses * soiling_ratio * effective_shading;

            let dc_power_w = if sam_inv_eff > 0.0 && sam_inv_eff <= 1.0 {
                dc_soiled * (1.0 - self.effective_system_losses_fraction)
            } else {
                // Legacy LUT without SAM metadata: apply soiling at DC
                // level under the commutativity assumption. Results may be
                // biased by ~4-18% due to double-applied inverter efficiency
                // and missing internal system losses in the legacy LUT.
                dc_soiled
            };
            #[cfg(any(test, feature = "observe"))]
            let ac_power_w = (dc_power_w * self.inverter_efficiency).max(0.0);

            // Observer capture: record LUT vs direct AC power ratio.
            #[cfg(feature = "observe")]
            {
                let (_, ac_direct) = compute_direct_power(
                    array,
                    irradiance_w_m2,
                    ambient_temp_c,
                    env.weather.wind_speed_m_s,
                    self.effective_system_losses_fraction,
                    self.inverter_efficiency,
                );
                let ratio = if ac_direct > 0.0 {
                    ac_power_w / ac_direct
                } else {
                    f64::NAN
                };
                tracing::debug!(
                    pv_lut_vs_direct_ac_diff_ratio = ratio,
                    lut_ac_w = ac_power_w,
                    direct_ac_w = ac_direct,
                    soiling_lut_path_corrected = sam_inv_eff > 0.0 && sam_inv_eff <= 1.0,
                    soiling_ratio = soiling_ratio,
                    "PV LUT vs direct comparison",
                );
            }

            return Ok(ArrayStepOutput {
                dc_power_w,
                #[cfg(test)]
                ac_power_w,
                irradiance_w_m2,
                cell_temp_c,
                effective_shading,
                front_shaded_poa_w_m2: front_shaded_poa,
                front_iam_poa_w_m2: front_iam_poa,
                rear_poa_w_m2: 0.0,
                interp_method: Some(interp_method),
                #[cfg(any(test, feature = "observe"))]
                dc_power_w_before_losses: dc_soiled,
                #[cfg(any(test, feature = "observe"))]
                lut_path_active: true,
            });
        }

        let rear_poa_w_m2 = array_rear_poa(env, irr, array, month)?;
        // The electrical plane of array couples the bifaciality factor into
        // the rear; the thermal plane absorbs both faces' irradiance
        // unweighted (SAM PVWatts / Vogt et al. 2023). With no active
        // bifacial model the factor is 0.0 and the rear is 0.0, so both sums
        // reduce bit-for-bit to the front POA.
        let g_elec_w_m2 = irradiance_w_m2 + array.bifacial.bifaciality_factor() * rear_poa_w_m2;
        let g_thermal_w_m2 = irradiance_w_m2 + rear_poa_w_m2;

        let cell_temp_c = cell_temperature_noct_wind(
            ambient_temp_c,
            g_thermal_w_m2,
            array.noct_c,
            env.weather.wind_speed_m_s,
        );

        let gamma = array.module_type.gamma_per_c();
        let temp_derate = (1.0 + gamma * (cell_temp_c - DEFAULT_T_REF_C)).max(0.0);
        let dc_before_losses =
            array.capacity_w * (g_elec_w_m2 / IRRADIANCE_AT_STC_W_M2) * temp_derate;
        let mut dc_power_w = dc_before_losses;
        dc_power_w *= 1.0 - self.effective_system_losses_fraction;
        #[cfg(test)]
        let ac_power_w = (dc_power_w * self.inverter_efficiency).max(0.0);

        Ok(ArrayStepOutput {
            dc_power_w,
            #[cfg(test)]
            ac_power_w,
            irradiance_w_m2: g_elec_w_m2,
            cell_temp_c,
            effective_shading,
            front_shaded_poa_w_m2: front_shaded_poa,
            front_iam_poa_w_m2: front_iam_poa,
            rear_poa_w_m2,
            interp_method: None,
            #[cfg(any(test, feature = "observe"))]
            dc_power_w_before_losses: dc_before_losses,
            #[cfg(any(test, feature = "observe"))]
            lut_path_active: false,
        })
    }

    /// The resolved arrays, in configuration order.
    #[must_use]
    pub fn arrays(&self) -> &[PvArray] {
        &self.arrays
    }

    /// Live front and opposite-facing rear surface orientations, in the same
    /// order as [`PvHarvestSpec::irradiance_orientations`].
    #[must_use]
    pub fn pv_orientations(&self) -> Vec<PvOrientation> {
        let mut orientations = Vec::with_capacity(self.arrays.len() * 2);
        for array in &self.arrays {
            if let Some(surface_id) = array.surface_id {
                orientations.push(PvOrientation {
                    tilt_deg: array.tilt_deg,
                    azimuth_deg: array.azimuth_deg,
                    surface_id,
                });
            }
            if let Some(surface_id) = array.rear_surface_id {
                let (tilt_deg, azimuth_deg) = opposite_plane_deg(array.tilt_deg, array.azimuth_deg);
                orientations.push(PvOrientation {
                    tilt_deg,
                    azimuth_deg,
                    surface_id,
                });
            }
        }
        orientations
    }

    /// The `(roof boundary id, collector capacity watts)` attachment pairs.
    #[must_use]
    pub fn roof_attachments(&self) -> &[(u32, f64)] {
        &self.roof_attachments
    }

    /// The total nameplate DC capacity in W.
    #[must_use]
    pub fn total_dc_capacity(&self) -> f64 {
        self.arrays.iter().map(|array| array.capacity_w).sum()
    }

    /// Whether any array resolved an active incidence-angle modifier.
    #[must_use]
    pub fn iam_active(&self) -> bool {
        self.iam_active
    }

    /// Whether any array resolved an active bifacial model.
    #[must_use]
    pub fn bifacial_active(&self) -> bool {
        self.bifacial_active
    }

    /// The per-array DC output from the last [`step`](Self::step), in array
    /// order.
    #[must_use]
    pub fn per_array_dc_w(&self) -> &[f64] {
        &self.scratch
    }

    /// The aggregate output from the last [`step`](Self::step).
    #[must_use]
    pub fn output(&self) -> &HarvestOutput {
        &self.output
    }

    /// The active soiling configuration, if any.
    #[must_use]
    pub fn soiling_config(&self) -> Option<&SoilingConfig> {
        self.soiling_config.as_ref()
    }

    /// The live soiling state, if any.
    #[must_use]
    pub fn soiling_state(&self) -> Option<&SoilingState> {
        self.soiling_state.as_ref()
    }

    /// Restore the soiling configuration and state (checkpoint load) and
    /// re-derive the effective system loss fraction.
    pub fn restore_soiling(&mut self, config: Option<SoilingConfig>, state: Option<SoilingState>) {
        self.soiling_config = config;
        self.soiling_state = state;
        self.effective_system_losses_fraction = if self.soiling_config.is_some() {
            (self.system_losses_fraction - PVWATTS_SOILING_COMPONENT).max(0.0)
        } else {
            self.system_losses_fraction
        };
    }
}

/// Validate LUT location metadata on load.
///
/// Pushes a warning when the embedded latitude/longitude are absent (both
/// ≈ 0.0): that indicates a LUT generated without location metadata. Runs in
/// every build profile.
fn check_lut_location(lut: &PvLut, path: &str, warnings: &mut Vec<Warning>, source: &str) {
    let lut_lat = lut.latitude_deg();
    let lut_lon = lut.longitude_deg();
    if lut_lat.abs() < 1e-9 && lut_lon.abs() < 1e-9 {
        warnings.push(Warning::new(
            source,
            format!(
                "PV LUT at '{path}' is missing location metadata (lat/lon ≈ 0.0); \
                 re-generate with updated sam_pv.py adapter"
            ),
        ));
    }
}
