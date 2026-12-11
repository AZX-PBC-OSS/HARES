//! PV array configuration: parsing, validation, and surface-ID mapping.

use hares_types::HaresError;
use serde::{Deserialize, Serialize};

use super::bifacial::{PvBifacialConfig, ResolvedBifacial};
use super::iam::{PvIamConfig, ResolvedIam};
use super::shading::{PvShadingConfig, ResolvedShading};

/// PV array mounting type matching SAM's `array_type` parameter.
///
/// SAM PVWatts v8 (`cmod_pvwattsv5.cpp:195-197`) selects the nominal
/// operating cell temperature (NOCT) from the array type:
///
/// - OpenRack (array_type=0) → 45°C
/// - RoofMounted (array_type=1) → 49°C
/// - InsulatedBack (array_type=2) → 49°C
///
/// References:
///   - PVWatts v8 Technical Reference, NREL/TP-7A40-80694
///   - `vendors/EnergyPlus/third_party/ssc/ssc/cmod_pvwattsv5.cpp:195-197`
///   - `vendors/EnergyPlus/third_party/ssc/shared/lib_pvwatts.h:26`
///   - PVPMC: <https://pvpmc.sandia.gov/modeling-guide/2-dc-module-iv/cell-temperature/noct-cell-temperature/>
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArrayType {
    /// Open rack / ground mount. NOCT = 45°C.
    OpenRack,
    /// Roof mounted. NOCT = 49°C.
    RoofMounted,
    /// Insulated back / building-integrated. NOCT = 49°C.
    InsulatedBack,
}

impl ArrayType {
    pub(crate) fn from_str(s: &str) -> Result<Self, HaresError> {
        match crate::config::normalize_config_name(s).as_str() {
            "openrack" => Ok(Self::OpenRack),
            "roofmounted" => Ok(Self::RoofMounted),
            "insulatedback" => Ok(Self::InsulatedBack),
            unrecognised => Err(HaresError::Equipment(format!(
                "Unrecognised array_type '{s}'. Normalised to '{unrecognised}', but expected one of: \
                 OpenRack, RoofMounted, InsulatedBack (case/whitespace/underscore-insensitive)"
            ))),
        }
    }

    /// Default NOCT (°C) for this array type per SAM PVWatts v8.
    pub(crate) fn noct_c(self) -> f64 {
        match self {
            Self::OpenRack => super::DEFAULT_NOCT_C,
            Self::RoofMounted => 49.0,
            Self::InsulatedBack => 49.0,
        }
    }

    /// Decode from SAM `array_type` integer index.
    /// Used by `PvLut::sam_noct_c()` for LUT-path NOCT derivation.
    pub(crate) fn from_sam_index(idx: u8) -> Self {
        match idx {
            0 => Self::OpenRack,
            1 => Self::RoofMounted,
            _ => Self::InsulatedBack,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleType {
    Standard,
    Premium,
    ThinFilm,
}

impl ModuleType {
    /// Strict parse: an unrecognised module type is a configuration error,
    /// not `Standard`: the type selects the temperature coefficient of
    /// power, so a typo would silently skew every PV output.
    pub(crate) fn from_str(s: &str) -> Result<Self, HaresError> {
        match crate::config::normalize_config_name(s).as_str() {
            "standard" => Ok(Self::Standard),
            "premium" => Ok(Self::Premium),
            "thinfilm" => Ok(Self::ThinFilm),
            unrecognised => Err(HaresError::Equipment(format!(
                "Unrecognised module_type '{s}'. Normalised to '{unrecognised}', but expected one of: \
                 Standard, Premium, ThinFilm (case/whitespace/underscore-insensitive)"
            ))),
        }
    }

    /// Temperature coefficient of power (gamma) per °C, matching PVWatts v8 defaults.
    pub(crate) fn gamma_per_c(self) -> f64 {
        match self {
            Self::Standard => super::DEFAULT_GAMMA_PER_C,
            Self::Premium => -0.0035,
            Self::ThinFilm => -0.0020,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PvArray {
    pub tilt_deg: f64,
    pub azimuth_deg: f64,
    pub capacity_w: f64,
    pub noct_c: f64,
    pub module_type: ModuleType,
    pub array_type: ArrayType,
    pub surface_id: Option<u32>,
    pub sam_lut_path: Option<String>,
    /// The shading resolved once at initialisation from the array's spec or
    /// the system-level fallback. Immutable runtime configuration.
    pub shading: ResolvedShading,
    /// The incidence-angle modifier resolved once at initialisation, the
    /// default (inactive) model when the array has none.
    pub iam: ResolvedIam,
    /// The rear-irradiance model resolved once at initialisation, the
    /// default (monofacial) model when the array has none.
    pub bifacial: ResolvedBifacial,
    /// The opposite-facing rear surface this array reads irradiance from,
    /// `Some` only for the `OppositeSurface` model. The front orientation
    /// stays in `tilt_deg`/`azimuth_deg`/`surface_id`; this is the second
    /// surface `PV::pv_orientations` publishes.
    pub rear_surface_id: Option<u32>,
    /// The shading resolved at the rear orientation, used by active bifacial
    /// rear-irradiance models (`OppositeSurface` and `GroundViewFactor`). The
    /// default (unshaded) model when the array is monofacial.
    pub rear_shading: ResolvedShading,
}

impl PvArray {
    /// Validate array fields for physical plausibility.
    ///
    /// Enforces:
    /// - `tilt_deg ∈ [0, 180]`, finite, not NaN
    /// - `azimuth_deg ∈ [0, 360)`, finite, not NaN
    /// - `capacity_w > 0`, finite, not NaN
    /// - `noct_c` finite and positive (> 0)
    pub fn validate(&self) -> Result<(), HaresError> {
        if !self.tilt_deg.is_finite() || !(0.0..=180.0).contains(&self.tilt_deg) {
            return Err(HaresError::Equipment(format!(
                "PvArray tilt_deg must be finite and within [0, 180], got {}",
                self.tilt_deg
            )));
        }
        if !self.azimuth_deg.is_finite() || !(0.0..360.0).contains(&self.azimuth_deg) {
            return Err(HaresError::Equipment(format!(
                "PvArray azimuth_deg must be finite and within [0, 360), got {}",
                self.azimuth_deg
            )));
        }
        if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "PvArray capacity_w must be finite and > 0, got {}",
                self.capacity_w
            )));
        }
        if !self.noct_c.is_finite() || self.noct_c <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "PvArray noct_c must be finite and > 0, got {}",
                self.noct_c
            )));
        }
        Ok(())
    }
}

/// Per-array configuration specification (serde-compatible).
///
/// This is the config-time representation; `PvArray` is the runtime
/// struct populated from this spec during initialisation. When `PvConfig`
/// carries an `arrays` field, each `PvArraySpec` maps to one `PvArray`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PvArraySpec {
    pub capacity_w: f64,
    #[serde(default)]
    pub tilt_deg: Option<f64>,
    #[serde(default)]
    pub azimuth_deg: Option<f64>,
    #[serde(default)]
    pub module_type: Option<String>,
    #[serde(default)]
    pub noct_c: Option<f64>,
    #[serde(default)]
    pub array_type: Option<String>,
    #[serde(default)]
    pub sam_lut_path: Option<String>,
    #[serde(default)]
    pub attached_boundary_id: Option<u32>,
    /// This array's shading override. Absent inherits the system-level
    /// [`PvConfig::shading`](super::config::PvConfig::shading); an explicit
    /// `model: "none"` opts this array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shading: Option<PvShadingConfig>,
    /// This array's optical incidence-angle-modifier override. Absent inherits
    /// the system-level [`PvConfig::iam`](super::config::PvConfig::iam); an
    /// explicit `model: "none"` opts this array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam: Option<PvIamConfig>,
    /// This array's bifacial override. Absent inherits the system-level
    /// [`PvConfig::bifacial`](super::config::PvConfig::bifacial); an explicit
    /// `model: "none"` opts this array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bifacial: Option<PvBifacialConfig>,
}

impl PvArraySpec {
    /// Validate per-array fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;
        if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
            return Err(HaresError::Equipment(
                "PvArraySpec capacity_w must be finite and > 0".to_string(),
            ));
        }
        if let Some(tilt) = self.tilt_deg {
            // EnergyPlus PVWatts.cc:118-119 validates tilt ∈ [0, 90].
            if !tilt.is_finite() || !(0.0..=90.0).contains(&tilt) {
                return Err(HaresError::Equipment(
                    "PvArraySpec tilt_deg must be finite and within [0, 90]".to_string(),
                ));
            }
        }
        if let Some(az) = self.azimuth_deg
            && (!az.is_finite() || !(0.0..=360.0).contains(&az))
        {
            return Err(HaresError::Equipment(
                "PvArraySpec azimuth_deg must be finite and within [0, 360]".to_string(),
            ));
        }
        if let Some(shading) = &self.shading {
            shading.validate()?;
        }
        if let Some(iam) = &self.iam {
            iam.validate()?;
        }
        if let Some(bifacial) = &self.bifacial {
            bifacial.validate()?;
        }
        Ok(())
    }
}

pub(super) fn normalize_azimuth(mut azimuth_deg: f64) -> f64 {
    azimuth_deg = azimuth_deg.rem_euclid(360.0);
    if azimuth_deg == 360.0 {
        0.0
    } else {
        azimuth_deg
    }
}

fn round_to_resolution(value: f64, resolution: f64) -> f64 {
    (value / resolution).round() * resolution
}

/// Namespace for flat PV orientation surfaces. Envelope surfaces use small
/// sequential boundary IDs, which the legacy packed orientation ID collides
/// with only when its quantised tilt is zero. Keep every non-flat ID stable
/// while giving that flat bucket a disjoint high-bit namespace.
const FLAT_SURFACE_ID_NAMESPACE: u32 = 0x8000_0000;

pub fn surface_id_for_orientation(
    tilt_deg: f64,
    azimuth_deg: f64,
    resolution_deg: f64,
) -> Result<u32, HaresError> {
    if !resolution_deg.is_finite() || resolution_deg <= 0.0 {
        return Err(HaresError::Equipment(
            "surface resolution must be finite and > 0".to_string(),
        ));
    }
    if !tilt_deg.is_finite() || !azimuth_deg.is_finite() {
        return Err(HaresError::Equipment(
            "surface orientation values must be finite".to_string(),
        ));
    }

    // Catch silent remapping in debug builds: if tilt is out of the expected
    // range, clamp(0, 180) will silently remap to a valid surface_id that
    // may not match the caller's intent. Azimuth is not asserted here because
    // normalize_azimuth correctly handles any finite value (lossless).
    debug_assert!(
        (0.0..=180.0).contains(&tilt_deg),
        "surface_id_for_orientation called with tilt_deg={tilt_deg} outside [0, 180]"
    );

    let rounded_tilt = round_to_resolution(tilt_deg.clamp(0.0, 180.0), resolution_deg);
    let rounded_az = round_to_resolution(normalize_azimuth(azimuth_deg), resolution_deg);
    let tilt_centideg = (rounded_tilt * 100.0).round() as u32;
    let az_centideg = (rounded_az * 100.0).round() as u32;

    if tilt_centideg == 0 {
        return Ok(FLAT_SURFACE_ID_NAMESPACE | az_centideg);
    }
    Ok(tilt_centideg * 100_000 + az_centideg)
}

#[cfg(test)]
mod tests {
    use super::ArrayType;
    use super::ModuleType;
    use super::PvBifacialConfig;
    use super::PvIamConfig;
    use super::ResolvedBifacial;
    use super::ResolvedIam;
    use super::ResolvedShading;

    #[test]
    fn module_type_parsing_is_case_insensitive_and_accepts_aliases() {
        assert_eq!(
            ModuleType::from_str("Premium").unwrap(),
            ModuleType::Premium
        );
        assert_eq!(
            ModuleType::from_str("premium").unwrap(),
            ModuleType::Premium
        );
        assert_eq!(
            ModuleType::from_str("PREMIUM").unwrap(),
            ModuleType::Premium
        );

        assert_eq!(
            ModuleType::from_str("ThinFilm").unwrap(),
            ModuleType::ThinFilm
        );
        assert_eq!(
            ModuleType::from_str("thin film").unwrap(),
            ModuleType::ThinFilm
        );
        assert_eq!(
            ModuleType::from_str("thin_film").unwrap(),
            ModuleType::ThinFilm
        );
        assert_eq!(
            ModuleType::from_str("thinfilm").unwrap(),
            ModuleType::ThinFilm
        );

        assert_eq!(
            ModuleType::from_str("Standard").unwrap(),
            ModuleType::Standard
        );
        assert_eq!(
            ModuleType::from_str("standard").unwrap(),
            ModuleType::Standard
        );
        // Unrecognised values are configuration errors, not silently Standard:
        // the module type selects the temperature coefficient of power.
        let err = ModuleType::from_str("unknown").expect_err("must reject unknown");
        assert!(
            format!("{err:?}").contains("module_type"),
            "error must name the offending key, got {err:?}"
        );
    }

    #[test]
    fn module_type_gamma_matches_pvwatts_defaults() {
        assert_eq!(
            ModuleType::Standard.gamma_per_c(),
            crate::pv::DEFAULT_GAMMA_PER_C
        );
        assert_eq!(ModuleType::Premium.gamma_per_c(), -0.0035);
        assert_eq!(ModuleType::ThinFilm.gamma_per_c(), -0.0020);
    }

    // --- PvArraySpec tests ---

    use super::PvArraySpec;

    fn minimal_array_spec() -> PvArraySpec {
        PvArraySpec {
            capacity_w: 5000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: None,
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading: None,
            iam: None,
            bifacial: None,
        }
    }

    #[test]
    fn array_spec_validate_passes_for_valid_spec() {
        assert!(minimal_array_spec().validate().is_ok());
    }

    #[test]
    fn array_spec_validate_rejects_zero_capacity() {
        let mut spec = minimal_array_spec();
        spec.capacity_w = 0.0;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn array_spec_validate_rejects_negative_capacity() {
        let mut spec = minimal_array_spec();
        spec.capacity_w = -1000.0;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn array_spec_validate_rejects_tilt_above_90() {
        let mut spec = minimal_array_spec();
        spec.tilt_deg = Some(91.0);
        assert!(spec.validate().is_err());
    }

    #[test]
    fn array_spec_validate_rejects_azimuth_below_0() {
        let mut spec = minimal_array_spec();
        spec.azimuth_deg = Some(-1.0);
        assert!(spec.validate().is_err());
    }

    #[test]
    fn array_spec_validate_accepts_azimuth_360_as_it_normalizes_to_0() {
        let mut spec = minimal_array_spec();
        spec.azimuth_deg = Some(360.0);
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn array_spec_validate_accepts_azimuth_0() {
        let mut spec = minimal_array_spec();
        spec.azimuth_deg = Some(0.0);
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn array_spec_validate_accepts_azimuth_359_9() {
        let mut spec = minimal_array_spec();
        spec.azimuth_deg = Some(359.9);
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn array_spec_round_trips_via_serde_json() {
        let spec = minimal_array_spec();
        let json = serde_json::to_string(&spec).unwrap();
        let recovered: PvArraySpec = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered.capacity_w, spec.capacity_w);
        assert_eq!(recovered.tilt_deg, spec.tilt_deg);
        assert_eq!(recovered.azimuth_deg, spec.azimuth_deg);
    }

    #[test]
    fn array_spec_defaults_absent_fields_to_none() {
        let json = serde_json::json!({"capacity_w": 3000.0});
        let spec: PvArraySpec = serde_json::from_value(json).unwrap();
        assert_eq!(spec.capacity_w, 3000.0);
        assert_eq!(spec.tilt_deg, None);
        assert_eq!(spec.azimuth_deg, None);
        assert_eq!(spec.module_type, None);
        assert_eq!(spec.iam, None);
        assert_eq!(spec.bifacial, None);
    }

    #[test]
    fn array_spec_round_trips_optical_overrides() {
        let mut spec = minimal_array_spec();
        spec.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.21 });
        spec.bifacial = Some(PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 0.9,
        });
        let json = serde_json::to_string(&spec).unwrap();
        let recovered: PvArraySpec = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, spec);
    }

    #[test]
    fn array_spec_validate_rejects_invalid_optical_models() {
        let mut spec = minimal_array_spec();
        spec.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.0 });
        assert!(spec.validate().is_err());

        let mut spec = minimal_array_spec();
        spec.bifacial = Some(PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 1.5,
            ground_clearance_m: 1.0,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        });
        assert!(spec.validate().is_err());
    }

    // --- PvArray validate() and Default tests ---

    use super::PvArray;

    fn valid_array() -> PvArray {
        PvArray {
            tilt_deg: 30.0,
            azimuth_deg: 180.0,
            capacity_w: 5.0,
            noct_c: 47.0,
            module_type: ModuleType::Standard,
            array_type: ArrayType::OpenRack,
            surface_id: None,
            sam_lut_path: None,
            shading: ResolvedShading::default(),
            iam: ResolvedIam::default(),
            bifacial: ResolvedBifacial::default(),
            rear_surface_id: None,
            rear_shading: ResolvedShading::default(),
        }
    }

    #[test]
    fn pv_array_validate_rejects_negative_tilt() {
        let mut array = valid_array();
        array.tilt_deg = -10.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_tilt_above_180() {
        let mut array = valid_array();
        array.tilt_deg = 181.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_azimuth_outside_range() {
        let mut array = valid_array();
        array.azimuth_deg = 400.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_azimuth_360() {
        // [0, 360) means 360.0 is excluded (maps to 0.0).
        let mut array = valid_array();
        array.azimuth_deg = 360.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_negative_azimuth() {
        let mut array = valid_array();
        array.azimuth_deg = -1.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_zero_capacity() {
        let mut array = valid_array();
        array.capacity_w = 0.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_negative_capacity() {
        let mut array = valid_array();
        array.capacity_w = -5.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_tilt_nan() {
        let mut array = valid_array();
        array.tilt_deg = f64::NAN;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_tilt_infinity() {
        let mut array = valid_array();
        array.tilt_deg = f64::INFINITY;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_azimuth_nan() {
        let mut array = valid_array();
        array.azimuth_deg = f64::NAN;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_capacity_nan() {
        let mut array = valid_array();
        array.capacity_w = f64::NAN;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_noct_zero() {
        let mut array = valid_array();
        array.noct_c = 0.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_noct_negative() {
        let mut array = valid_array();
        array.noct_c = -1.0;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_rejects_noct_nan() {
        let mut array = valid_array();
        array.noct_c = f64::NAN;
        assert!(array.validate().is_err());
    }

    #[test]
    fn pv_array_validate_passes_for_valid_geometry() {
        assert!(valid_array().validate().is_ok());
    }

    #[test]
    fn pv_array_validate_passes_for_tilt_0() {
        let mut array = valid_array();
        array.tilt_deg = 0.0;
        assert!(array.validate().is_ok());
    }

    #[test]
    fn pv_array_validate_passes_for_tilt_180() {
        let mut array = valid_array();
        array.tilt_deg = 180.0;
        assert!(array.validate().is_ok());
    }

    #[test]
    fn pv_array_validate_passes_for_azimuth_0() {
        let mut array = valid_array();
        array.azimuth_deg = 0.0;
        assert!(array.validate().is_ok());
    }

    #[test]
    fn pv_array_validate_passes_for_azimuth_359_9() {
        let mut array = valid_array();
        array.azimuth_deg = 359.9;
        assert!(array.validate().is_ok());
    }
}
