//! Typed configuration for PV equipment.

use serde::{Deserialize, Serialize};

use crate::config::EquipmentTypedConfig;
use crate::pv::array_config::{
    ArrayType, PvArraySpec, normalize_azimuth, surface_id_for_orientation,
};
use crate::pv::bifacial::PvBifacialConfig;
use crate::pv::iam::PvIamConfig;
use crate::pv::inverter::PvInverterModelConfig;
use crate::pv::shading::PvShadingConfig;

/// Hard lower bound on the PV DC-to-AC ratio. Covers AC-oversized
/// microinverter starter arrays (e.g. 400 W DC / 800 W AC = 0.50).
pub const PV_DC_AC_RATIO_MIN: f64 = 0.25;

/// Hard upper bound on the PV DC-to-AC ratio. Covers DIN VDE V
/// 0126-95:2025-12 plug-in solar systems (2,000 Wp / 800 VA = 2.50).
pub const PV_DC_AC_RATIO_MAX: f64 = 2.5;

/// Typical-band lower edge: ratios below it are valid but warn at init
/// (the inverter is oversized relative to DC capacity).
pub const PV_DC_AC_RATIO_WARN_LOW: f64 = 0.8;

/// Typical-band upper edge: ratios above it are valid but warn at init
/// (clipping may occur during high-irradiance conditions). Typical
/// residential ratios sit in 1.0 to 1.5 (NREL SAM documentation;
/// EnergyPlus PVWatts v8 default = 1.1, PVWatts.cc:88).
pub const PV_DC_AC_RATIO_WARN_HIGH: f64 = 2.0;

/// Typed configuration for a photovoltaic system.
///
/// Supports both single-array (via the top-level `capacity_w`, `tilt_deg`,
/// `azimuth_deg` fields) and multi-array configurations (via the optional
/// `arrays` field). When `arrays` is present and non-empty, `capacity_w`
/// must equal the sum of per-array capacities; other top-level singular
/// fields are ignored in favour of the per-array specs.
///
/// ## System losses and soiling interaction
///
/// The default `system_losses_fraction` (0.14) matches the PVWatts v5 default
/// and includes a 2% static soiling component (multiplier 0.98). When the
/// Kimber dynamic soiling model is active (via `soiling_config`), the PV
/// equipment automatically subtracts the static soiling component from
/// `system_losses_fraction`, preventing double-counting of soiling losses.
/// The effective loss fraction used in power computation is then 0.12 for
/// the remaining non-soiling components (mismatch, wiring, connections, LID,
/// nameplate, age, availability). A warning is emitted when a custom
/// `system_losses_fraction` is provided alongside a dynamic soiling model
/// so that users can verify the effective value matches their intent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PvConfig {
    // Identity
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,

    // DC capacity of the array (single-array path), in W (SI)
    pub capacity_w: f64,

    // Array geometry (single-array path)
    pub tilt_deg: Option<f64>,
    pub azimuth_deg: Option<f64>,

    /// The envelope boundary index of the roof this array attaches to, so
    /// its collector area shades that roof's solar gains. An explicit value
    /// is authoritative; otherwise assembly decides it by the attachment
    /// rule (the roof's orientation read from the envelope's registered
    /// surface geometry). `None` means no attachment. The multi-array path
    /// carries the attachment on each [`PvArraySpec`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_boundary_id: Option<u32>,

    // Module characteristics
    pub module_type: Option<String>,
    pub noct_c: Option<f64>,
    pub array_type: Option<String>,
    pub system_losses_fraction: Option<f64>,

    // Inverter
    pub inverter_efficiency: Option<f64>,
    pub inverter_capacity_w: Option<f64>,

    /// AC output
    pub power_factor: Option<f64>,

    /// A device-terminal AC export ceiling `[W]`, distinct from a site-level
    /// export limit. `None` leaves the inverter's own clipping as the only
    /// ceiling. The active pipeline caps at `min(power_limit_w, export_limit_w)`
    /// and books the reduction as curtailment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_limit_w: Option<f64>,

    // Surface resolution for irradiance lookup
    pub surface_resolution_deg: Option<f64>,
    // Optional SAM LUT path (CSV/Parquet ingestion handled at init boundary)
    pub sam_lut_path: Option<String>,

    /// Kimber dynamic soiling model configuration.
    ///
    /// When present, the soiling model tracks dust accumulation during dry
    /// periods and resets after rain cleaning events. The static soiling
    /// component (2%) is automatically removed from `system_losses_fraction`
    /// to prevent double-counting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soiling: Option<crate::pv::soiling::SoilingConfig>,

    /// System-level shading, applied to every array that does not carry its
    /// own `shading` block. A per-array `shading` with `model: "none"`
    /// explicitly opts that array out of the system-level fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shading: Option<PvShadingConfig>,

    /// System-level optical incidence-angle modifier, applied to every array
    /// that does not carry its own `iam` block. A per-array `iam` with
    /// `model: "none"` explicitly opts that array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam: Option<PvIamConfig>,

    /// System-level part-load inverter model, applied to the aggregate DC
    /// output. Mutually exclusive with `inverter_efficiency` and requires
    /// `inverter_capacity_w` as the single source of the AC rating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverter_model: Option<PvInverterModelConfig>,

    /// System-level bifacial rear-irradiance model, applied to every array
    /// that does not carry its own `bifacial` block. A per-array `bifacial`
    /// with `model: "none"` explicitly opts that array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bifacial: Option<PvBifacialConfig>,

    /// Per-array configuration for multi-array systems.
    ///
    /// When present and non-empty, each entry maps to one `PvArray`.
    /// The top-level `capacity_w` must equal the sum of per-array
    /// capacities; other top-level singular fields (`tilt_deg`,
    /// `azimuth_deg`, `module_type`, `noct_c`, `sam_lut_path`) are
    /// ignored in favour of the per-array specs. A multi-array PV is not
    /// attached to a roof automatically: each array's
    /// `attached_boundary_id` attaches it.
    #[serde(default)]
    pub arrays: Option<Vec<PvArraySpec>>,

    /// The inverter's grid-code response: a named `grid_code` (IEEE
    /// 1547 categories I/II/III, EN 50549-1, AS/NZS 4777.2 Region A,
    /// IEC 61727) or `custom`, or the legacy `category`, whose default
    /// trip tables, frequency-droop (frequency-Watt) parameters and
    /// enter-service criteria govern, operator-settable per parameter.
    /// `None`
    /// (the default) leaves the layer unconfigured: the inverter behaves
    /// as the pre-1547 model did (only a de-energized bus stops it) and
    /// the run's first grid excursion is warned with the excursion
    /// counted in `der1547_unconfigured_excursions` telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub der_1547: Option<crate::der1547::Der1547Settings>,
}

impl EquipmentTypedConfig for PvConfig {
    fn equipment_type_name() -> &'static str {
        "PV"
    }
}

/// One PV array's orientation and the irradiance surface it reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PvOrientation {
    pub tilt_deg: f64,
    /// Normalized to [0, 360).
    pub azimuth_deg: f64,
    pub surface_id: u32,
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
        value.ok_or_else(|| hares_types::HaresError::MissingInput {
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

/// The opposite-facing rear plane angles `(tilt_deg, azimuth_deg)` for a
/// front plane: `(180 - front_tilt_deg, (front_azimuth_deg + 180) mod 360)`.
#[must_use]
pub(crate) fn opposite_plane_deg(front_tilt_deg: f64, front_azimuth_deg: f64) -> (f64, f64) {
    (
        180.0 - front_tilt_deg,
        normalize_azimuth(front_azimuth_deg + 180.0),
    )
}

/// The opposite-facing rear tilt `[rad]` for a front plane tilt `[rad]`,
/// matching [`opposite_plane_deg`].
#[must_use]
pub(crate) fn opposite_tilt_rad(front_tilt_rad: f64) -> f64 {
    std::f64::consts::PI - front_tilt_rad
}

/// The opposite-facing rear [`PvOrientation`] (including its quantized
/// surface ID) for a front orientation.
pub(crate) fn opposite_orientation(
    front: PvOrientation,
    resolution_deg: f64,
) -> crate::Result<PvOrientation> {
    let (tilt_deg, azimuth_deg) = opposite_plane_deg(front.tilt_deg, front.azimuth_deg);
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

/// Whether a config's model is active (not the explicit `None` opt-out).
fn iam_is_active(iam: Option<&PvIamConfig>) -> bool {
    matches!(iam, Some(config) if !matches!(config, PvIamConfig::None {}))
}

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
    use hares_types::HaresError;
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

impl PvConfig {
    pub fn surface_resolution_deg(&self) -> f64 {
        self.surface_resolution_deg
            .unwrap_or(super::DEFAULT_SURFACE_RESOLUTION_DEG)
    }

    /// Each array's front orientation, in array order. A PV has no default tilt
    /// or azimuth: OS-HPXML requires `ArrayTilt` and one of `ArrayAzimuth` or
    /// `ArrayOrientation` (EPvalidator.sch), so a missing one is a
    /// [`HaresError::MissingInput`](hares_types::HaresError::MissingInput)
    /// naming `owner` and the field.
    ///
    /// This stays strictly front-only and 1:1 with `array_specs`: roof
    /// attachment and `PV::init_typed` both zip the arrays against it.
    pub fn array_orientations(&self, owner: &str) -> crate::Result<Vec<PvOrientation>> {
        let resolution_deg = self.surface_resolution_deg();
        match &self.arrays {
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
        match &self.arrays {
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
    pub(crate) fn array_shading<'a>(
        &'a self,
        spec: Option<&'a PvArraySpec>,
    ) -> Option<&'a PvShadingConfig> {
        spec.and_then(|spec| spec.shading.as_ref())
            .or(self.shading.as_ref())
    }

    /// The incidence-angle modifier an array resolves to: its own block when
    /// present (an explicit `model: "none"` opts out), otherwise the
    /// system-level fallback.
    pub(crate) fn array_iam<'a>(
        &'a self,
        spec: Option<&'a PvArraySpec>,
    ) -> Option<&'a PvIamConfig> {
        spec.and_then(|spec| spec.iam.as_ref())
            .or(self.iam.as_ref())
    }

    /// The bifacial model an array resolves to: its own block when present
    /// (an explicit `model: "none"` opts out), otherwise the system-level
    /// fallback.
    pub(crate) fn array_bifacial<'a>(
        &'a self,
        spec: Option<&'a PvArraySpec>,
    ) -> Option<&'a PvBifacialConfig> {
        spec.and_then(|spec| spec.bifacial.as_ref())
            .or(self.bifacial.as_ref())
    }

    /// The `(roof boundary id, collector capacity watts)` pairs this config
    /// attaches: the multi-array path carries one pair per attached array,
    /// the single-array path at the top level. This is the single extraction
    /// both assembly (`register_pv_roof_shading`) and runtime reconciliation
    /// (`PV::pv_roof_attachments`) read, so the initial shading and every
    /// post-roster-change shading cannot diverge.
    #[must_use]
    pub fn roof_attachments(&self) -> Vec<(u32, f64)> {
        match &self.arrays {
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

    /// Validate fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;

        if let Some(shading) = &self.shading {
            shading.validate()?;
        }
        if let Some(iam) = &self.iam {
            iam.validate()?;
        }
        if let Some(bifacial) = &self.bifacial {
            bifacial.validate()?;
        }
        if let Some(export) = self.export_limit_w
            && (!export.is_finite() || export < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "PV export_limit_w must be finite and >= 0, got {export}"
            )));
        }
        if let Some(model) = &self.inverter_model {
            let Some(p_ac0_w) = self.inverter_capacity_w else {
                return Err(HaresError::Equipment(
                    "PV inverter_model requires inverter_capacity_w as the AC rating".to_string(),
                ));
            };
            if self.inverter_efficiency.is_some() {
                return Err(HaresError::Equipment(
                    "PV inverter_model is mutually exclusive with inverter_efficiency".to_string(),
                ));
            }
            // Resolving here validates the curve (monotonicity and the first
            // law) at the boundary rather than at init.
            model.resolve(p_ac0_w)?;
        }

        // Validate per-array specs when multi-array config is present.
        let total_capacity_w = if let Some(ref arrays) = self.arrays {
            if arrays.is_empty() {
                return Err(HaresError::Equipment(
                    "PV arrays list is empty; supply at least one array spec".to_string(),
                ));
            }
            for (i, spec) in arrays.iter().enumerate() {
                spec.validate()
                    .map_err(|e| HaresError::Equipment(format!("PV array[{i}]: {e}")))?;
                validate_array_optics(
                    &format!("PV array[{i}]"),
                    spec.sam_lut_path.as_deref(),
                    spec.array_type.as_deref(),
                    self.array_iam(Some(spec)),
                    self.array_bifacial(Some(spec)),
                )?;
            }
            let sum: f64 = arrays.iter().map(|a| a.capacity_w).sum();
            if (self.capacity_w - sum).abs() > 0.001 {
                return Err(HaresError::Equipment(format!(
                    "PV capacity_w ({}) does not match sum of array capacities ({}); \
                     set capacity_w to the total or drop the field",
                    self.capacity_w, sum
                )));
            }
            sum
        } else {
            // Single-array path: validate the top-level singular fields.
            if !self.capacity_w.is_finite() || self.capacity_w <= 0.0 {
                return Err(HaresError::Equipment(
                    "PV capacity_w must be finite and > 0".to_string(),
                ));
            }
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
            validate_array_optics(
                "PV array",
                self.sam_lut_path.as_deref(),
                self.array_type.as_deref(),
                self.array_iam(None),
                self.array_bifacial(None),
            )?;
            self.capacity_w
        };

        if self.inverter_model.is_some() {
            let any_lut = match &self.arrays {
                Some(arrays) => arrays.iter().any(|array| array.sam_lut_path.is_some()),
                None => self.sam_lut_path.is_some(),
            };
            if any_lut {
                return Err(HaresError::Equipment(
                    "PV inverter_model is incompatible with sam_lut_path: the SAM lookup table \
                     already embeds nonlinear inverter conversion"
                        .to_string(),
                ));
            }
        }

        for (name, val) in [
            ("inverter_efficiency", self.inverter_efficiency),
            ("power_factor", self.power_factor),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v <= 0.0 || v > 1.0)
            {
                return Err(HaresError::Equipment(format!(
                    "PV {name} must be finite and within (0, 1]"
                )));
            }
        }
        if let Some(losses) = self.system_losses_fraction
            && (!losses.is_finite() || !(0.0..1.0).contains(&losses))
        {
            return Err(HaresError::Equipment(
                "PV system_losses_fraction must be finite and within [0, 1)".to_string(),
            ));
        }
        if let Some(cap) = self.inverter_capacity_w
            && (!cap.is_finite() || cap <= 0.0)
        {
            return Err(HaresError::Equipment(
                "PV inverter_capacity_w must be finite and > 0".to_string(),
            ));
        }
        if let Some(inv_cap) = self.inverter_capacity_w {
            // Fail closed outside the published window, which spans
            // AC-oversized microinverter starter arrays through DIN VDE V
            // 0126-95:2025-12 plug-in solar systems. Ratios inside the window
            // but outside the typical band warn at init instead of rejecting.
            let dc_ac_ratio = total_capacity_w / inv_cap;
            if !(PV_DC_AC_RATIO_MIN..=PV_DC_AC_RATIO_MAX).contains(&dc_ac_ratio) {
                return Err(HaresError::Equipment(format!(
                    "PV DC-to-AC ratio {dc_ac_ratio:.2} is outside accepted range \
                     [{PV_DC_AC_RATIO_MIN}, {PV_DC_AC_RATIO_MAX}]"
                )));
            }
        }
        Ok(())
    }
}

/// The the PV system's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for PvConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
            (
                "equipment_id",
                hares_types::FieldMeta {
                    description: Some("the explicit equipment id the assembly assigns"),
                    ..Default::default()
                },
            ),
            (
                "zone_id",
                hares_types::FieldMeta {
                    description: Some("the zone the equipment sits in"),
                    ..Default::default()
                },
            ),
            (
                "capacity_w",
                hares_types::FieldMeta {
                    description: Some("the array's rated capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "tilt_deg",
                hares_types::FieldMeta {
                    description: Some("the array's tilt from horizontal, degrees"),
                    ..Default::default()
                },
            ),
            (
                "azimuth_deg",
                hares_types::FieldMeta {
                    description: Some("the array's azimuth, degrees"),
                    ..Default::default()
                },
            ),
            (
                "attached_boundary_id",
                hares_types::FieldMeta {
                    description: Some(
                        "the envelope boundary index of the roof the array \
                         attaches to; explicit configuration is authoritative, \
                         otherwise assembly applies the attachment rule; absent \
                         means no attachment",
                    ),
                    ..Default::default()
                },
            ),
            (
                "module_type",
                hares_types::FieldMeta {
                    description: Some("the module type"),
                    ..Default::default()
                },
            ),
            (
                "noct_c",
                hares_types::FieldMeta {
                    description: Some("the module's nominal operating cell temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "array_type",
                hares_types::FieldMeta {
                    description: Some("the array's mounting type"),
                    ..Default::default()
                },
            ),
            (
                "system_losses_fraction",
                hares_types::FieldMeta {
                    description: Some("the system's loss fraction"),
                    ..Default::default()
                },
            ),
            (
                "inverter_efficiency",
                hares_types::FieldMeta {
                    description: Some("the inverter's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "inverter_capacity_w",
                hares_types::FieldMeta {
                    description: Some("the inverter's capacity, watts"),
                    ..Default::default()
                },
            ),
            (
                "power_factor",
                hares_types::FieldMeta {
                    description: Some("the power factor"),
                    ..Default::default()
                },
            ),
            (
                "surface_resolution_deg",
                hares_types::FieldMeta {
                    description: Some("the surface sampling's resolution, degrees"),
                    ..Default::default()
                },
            ),
            (
                "sam_lut_path",
                hares_types::FieldMeta {
                    description: Some("the SAM lookup table's path"),
                    ..Default::default()
                },
            ),
            (
                "soiling",
                hares_types::FieldMeta {
                    description: Some("the soiling loss configuration"),
                    ..Default::default()
                },
            ),
            (
                "shading",
                hares_types::FieldMeta {
                    description: Some(
                        "the shading configuration: system-level fallback for \
                         every array, overridable per array",
                    ),
                    ..Default::default()
                },
            ),
            (
                "arrays",
                hares_types::FieldMeta {
                    description: Some("the array's sub-arrays"),
                    ..Default::default()
                },
            ),
            (
                "der_1547",
                hares_types::FieldMeta {
                    description: Some(
                        "the inverter's grid-code response: a named profile \
                         (IEEE 1547 categories I/II/III, EN 50549-1, \
                         AS/NZS 4777.2 Region A, IEC 61727) or `custom`, \
                         whose trip, frequency-Watt and enter-service \
                         settings govern, plus optional per-parameter \
                         overrides; absent means unconfigured (the pre-1547 \
                         behavior, excursions warned once and counted)",
                    ),
                    ..Default::default()
                },
            ),
            (
                "export_limit_w",
                hares_types::FieldMeta {
                    description: Some(
                        "the device-terminal AC export ceiling, watts; absent \
                         leaves the inverter's own clipping as the only ceiling",
                    ),
                    ..Default::default()
                },
            ),
            (
                "iam",
                hares_types::FieldMeta {
                    description: Some(
                        "the optical incidence-angle modifier: system-level \
                         fallback for every array, overridable per array",
                    ),
                    ..Default::default()
                },
            ),
            (
                "inverter_model",
                hares_types::FieldMeta {
                    description: Some(
                        "the part-load inverter model; mutually exclusive with \
                         inverter_efficiency and requiring inverter_capacity_w",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bifacial",
                hares_types::FieldMeta {
                    description: Some(
                        "the bifacial rear-irradiance model: system-level \
                         fallback for every array, overridable per array",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        // These are `Option<Enum>` fields whose null default probes as
        // `Number`; the schema must publish the object the override merge
        // accepts.
        for name in ["shading", "iam", "inverter_model", "bifacial"] {
            crate::describe_fields::patch_object_field(&mut schemas, name);
        }
        schemas
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigPayload, EquipmentConfig};
    use crate::pv::array_config::surface_id_for_orientation;

    fn minimal_pv_config() -> PvConfig {
        PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w: 5.0,
            tilt_deg: None,
            azimuth_deg: None,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
            export_limit_w: None,
            arrays: None,
            der_1547: None,
        }
    }

    fn array(capacity_w: f64, tilt_deg: Option<f64>, azimuth_deg: Option<f64>) -> PvArraySpec {
        PvArraySpec {
            capacity_w,
            tilt_deg,
            azimuth_deg,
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

    fn missing(owner: &str, field: &str) -> hares_types::HaresError {
        hares_types::HaresError::MissingInput {
            owner: owner.to_string(),
            field: field.to_string(),
        }
    }

    #[test]
    fn a_pv_orientation_comes_from_its_input_or_is_a_missing_input() {
        let mut cfg = minimal_pv_config();
        cfg.azimuth_deg = Some(180.0);
        assert_eq!(
            cfg.array_orientations("Roof PV").unwrap_err(),
            missing("Roof PV", "tilt_deg")
        );
        cfg.tilt_deg = Some(27.0);
        cfg.azimuth_deg = None;
        assert_eq!(
            cfg.array_orientations("Roof PV").unwrap_err(),
            missing("Roof PV", "azimuth_deg")
        );
        cfg.azimuth_deg = Some(200.0);
        assert_eq!(
            cfg.array_orientations("Roof PV").unwrap(),
            vec![PvOrientation {
                tilt_deg: 27.0,
                azimuth_deg: 200.0,
                surface_id: surface_id_for_orientation(27.0, 200.0, 5.0).unwrap(),
            }]
        );
    }

    #[test]
    fn every_array_carries_its_own_orientation_at_the_configured_resolution() {
        let mut cfg = minimal_pv_config();
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.surface_resolution_deg = Some(1.0);
        cfg.arrays = Some(vec![
            array(3.0, Some(27.0), Some(90.0)),
            array(2.0, Some(18.0), None),
        ]);
        assert_eq!(
            cfg.array_orientations("Roof PV").unwrap_err(),
            missing("Roof PV", "arrays[1].azimuth_deg")
        );
        cfg.arrays = Some(vec![
            array(3.0, Some(27.0), Some(90.0)),
            array(2.0, Some(18.0), Some(270.0)),
        ]);
        let surfaces: Vec<u32> = cfg
            .array_orientations("Roof PV")
            .unwrap()
            .iter()
            .map(|o| o.surface_id)
            .collect();
        assert_eq!(
            surfaces,
            vec![
                surface_id_for_orientation(27.0, 90.0, 1.0).unwrap(),
                surface_id_for_orientation(18.0, 270.0, 1.0).unwrap(),
            ]
        );
    }

    #[test]
    fn pv_config_round_trips_via_equipment_config() {
        let cfg = minimal_pv_config();
        let ec = EquipmentConfig::from_typed("test_pv".to_string(), "PV".to_string(), cfg.clone())
            .unwrap();
        assert!(ec.is_typed());
        let recovered: PvConfig = ec.typed().unwrap();
        assert_eq!(recovered.capacity_w, cfg.capacity_w);
    }

    #[test]
    fn pv_config_with_soiling_round_trips_via_equipment_config() {
        let mut cfg = minimal_pv_config();
        cfg.soiling = Some(crate::pv::soiling::SoilingConfig::default());
        let ec = EquipmentConfig::from_typed(
            "test_pv_soiling".to_string(),
            "PV".to_string(),
            cfg.clone(),
        )
        .unwrap();
        assert!(ec.is_typed());
        let recovered: PvConfig = ec.typed().unwrap();
        let recovered_soiling = recovered
            .soiling
            .expect("soiling should survive round-trip");
        let original_soiling = cfg.soiling.expect("original soiling should be Some");
        assert_eq!(
            recovered_soiling.cleaning_threshold_m, original_soiling.cleaning_threshold_m,
            "cleaning threshold mismatch"
        );
        assert_eq!(
            recovered_soiling.max_soiling, original_soiling.max_soiling,
            "max soiling mismatch"
        );
        assert_eq!(
            recovered_soiling.initial_soiling, original_soiling.initial_soiling,
            "initial soiling mismatch"
        );
    }

    #[test]
    fn pv_config_rejects_unknown_fields() {
        let json = serde_json::json!({
            "capacity_w": 5.0,
            "not_a_field": true
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "PV".to_string(),
            ConfigPayload::Typed {
                type_name: "PV".to_string(),
                version: 1,
                data: json,
            },
        );
        let result: crate::Result<PvConfig> = ec.typed();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn pv_config_validate_rejects_zero_capacity() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 0.0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_config_validate_rejects_out_of_range_tilt() {
        let mut cfg = minimal_pv_config();
        cfg.tilt_deg = Some(181.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_config_validate_rejects_tilt_above_90() {
        let mut cfg = minimal_pv_config();
        cfg.tilt_deg = Some(91.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_config_validate_passes_for_valid_config() {
        let cfg = minimal_pv_config();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn pv_config_validate_rejects_high_dc_ac_ratio() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 10.0;
        cfg.inverter_capacity_w = Some(0.4);
        // ratio = 25.0, well above the 2.5 upper bound
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_config_validate_rejects_low_dc_ac_ratio() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 1.0;
        cfg.inverter_capacity_w = Some(100.0);
        // ratio = 0.01, well below the 0.25 lower bound
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_config_validate_accepts_reasonable_dc_ac_ratio() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5.0;
        cfg.inverter_capacity_w = Some(4.0);
        // ratio = 1.25, within the accepted window and the typical band
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn balcony_microinverter_dc_ac_ratios_validate() {
        for (dc_w, ac_w) in [(400.0, 600.0), (400.0, 800.0), (600.0, 800.0)] {
            let mut cfg = minimal_pv_config();
            cfg.capacity_w = dc_w;
            cfg.tilt_deg = Some(90.0);
            cfg.azimuth_deg = Some(180.0);
            cfg.inverter_capacity_w = Some(ac_w);
            if let Err(err) = cfg.validate() {
                panic!("{dc_w} W DC / {ac_w} W AC rejected: {err}");
            }
        }
    }

    #[test]
    fn pv_config_validate_accepts_ratio_window_boundaries() {
        for (dc_w, ac_w) in [(0.25, 1.0), (2.5, 1.0)] {
            let mut cfg = minimal_pv_config();
            cfg.capacity_w = dc_w;
            cfg.inverter_capacity_w = Some(ac_w);
            assert!(cfg.validate().is_ok(), "ratio {dc_w} must be accepted");
        }
    }

    #[test]
    fn pv_config_validate_rejects_ratios_just_outside_the_window() {
        for (dc_w, ac_w) in [(0.24, 1.0), (2.51, 1.0)] {
            let mut cfg = minimal_pv_config();
            cfg.capacity_w = dc_w;
            cfg.inverter_capacity_w = Some(ac_w);
            let err = cfg.validate().unwrap_err();
            assert!(
                err.to_string().contains("DC-to-AC ratio"),
                "ratio {dc_w} must be rejected naming the DC-to-AC window: {err}"
            );
        }
    }

    #[test]
    fn multi_array_dc_ac_ratio_window_boundaries_use_total_capacity() {
        // Total DC = 2.0, inverter = 8.0 gives ratio 0.25; total DC = 2.0,
        // inverter = 0.8 gives ratio 2.5. Both sit on the window boundaries
        // and must be judged on the summed array capacity.
        for (ac_w, top_level_w, expected) in [
            (8.0, 1.9995, true),
            (0.8, 2.0005, true),
            (8.1, 2.0, false),
            (0.79, 2.0, false),
        ] {
            let mut cfg = minimal_pv_config();
            // The accepted capacity mismatch would put the top-level ratio
            // outside the window at both accepted boundaries. Only the
            // summed array capacity lands exactly on 0.25 and 2.5.
            cfg.capacity_w = top_level_w;
            cfg.inverter_capacity_w = Some(ac_w);
            cfg.arrays = Some(vec![array(1.0, None, None), array(1.0, None, None)]);
            assert_eq!(
                cfg.validate().is_ok(),
                expected,
                "total 2.0 DC / {ac_w} AC boundary outcome"
            );
        }
    }

    // --- Multi-array config tests ---

    #[test]
    fn multi_array_config_validates_all_array_specs() {
        let cfg = PvConfig {
            arrays: Some(vec![
                array(3.0, Some(30.0), Some(180.0)),
                array(2.0, Some(20.0), Some(90.0)),
            ]),
            ..minimal_pv_config()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn multi_array_config_rejects_empty_arrays_list() {
        let mut cfg = minimal_pv_config();
        cfg.arrays = Some(vec![]);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn multi_array_config_rejects_invalid_child_spec() {
        let mut cfg = minimal_pv_config();
        cfg.arrays = Some(vec![array(0.0, None, None)]);
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("array[0]"));
    }

    #[test]
    fn multi_array_dc_ac_ratio_uses_total_capacity() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 6.0;
        cfg.inverter_capacity_w = Some(4.0);
        cfg.arrays = Some(vec![array(3.0, None, None), array(3.0, None, None)]);
        // Total DC = 6.0 kW, inverter = 4.0 kW → ratio = 1.5, inside the
        // accepted window and the typical band
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn multi_array_rejects_capacity_mismatch() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 10.0;
        cfg.arrays = Some(vec![array(3.0, None, None), array(2.0, None, None)]);
        // capacity_w = 10.0 but arrays sum to 5.0 → must be rejected
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match sum of array capacities")
        );
    }

    #[test]
    fn multi_array_round_trips_via_equipment_config() {
        let cfg = PvConfig {
            capacity_w: 6.0,
            arrays: Some(vec![
                PvArraySpec {
                    module_type: Some("standard".to_string()),
                    noct_c: Some(47.0),
                    ..array(4.0, Some(30.0), Some(180.0))
                },
                PvArraySpec {
                    module_type: Some("premium".to_string()),
                    noct_c: Some(45.0),
                    ..array(2.0, Some(20.0), Some(90.0))
                },
            ]),
            ..minimal_pv_config()
        };
        let ec =
            EquipmentConfig::from_typed("test_multi".to_string(), "PV".to_string(), cfg.clone())
                .unwrap();
        assert!(ec.is_typed());
        let recovered: PvConfig = ec.typed().unwrap();
        let arrays = recovered.arrays.unwrap();
        assert_eq!(arrays.len(), 2);
        assert_eq!(arrays[0].capacity_w, 4.0);
        assert_eq!(arrays[1].capacity_w, 2.0);
        assert_eq!(arrays[0].tilt_deg, Some(30.0));
        assert_eq!(arrays[1].tilt_deg, Some(20.0));
    }

    // --- Typed shading config ---

    #[test]
    fn typed_pv_config_can_express_shading() {
        let json = serde_json::json!({
            "capacity_w": 400.0,
            "tilt_deg": 90.0,
            "azimuth_deg": 180.0,
            "shading": {
                "model": "horizon",
                "points": [[150.0, 20.0], [210.0, 35.0]]
            }
        });

        let cfg: PvConfig =
            serde_json::from_value(json).expect("typed PV config must accept a shading block");
        let round_tripped = serde_json::to_value(&cfg).unwrap();
        assert_eq!(round_tripped["shading"]["model"], "horizon");
    }

    #[test]
    fn pv_config_validate_rejects_invalid_shading() {
        let mut cfg = minimal_pv_config();
        cfg.shading = Some(crate::pv::shading::PvShadingConfig::Fixed {
            annual_fraction: 1.5,
        });
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pv_array_spec_validate_rejects_invalid_shading() {
        let mut spec = array(3.0, Some(30.0), Some(180.0));
        spec.shading = Some(crate::pv::shading::PvShadingConfig::Horizon {
            points: vec![],
            sky_view_factor: None,
            ground_view_factor: None,
        });
        assert!(spec.validate().is_err());
    }

    #[test]
    fn pv_config_with_shading_round_trips_via_equipment_config() {
        let mut cfg = minimal_pv_config();
        cfg.shading = Some(crate::pv::shading::PvShadingConfig::Obstruction {
            azimuth_deg: 90.0,
            elevation_deg: 25.0,
            width_deg: 40.0,
            sky_view_factor: Some(0.9),
            ground_view_factor: None,
        });
        let ec = EquipmentConfig::from_typed("test_pv_shading".to_string(), "PV".to_string(), cfg)
            .unwrap();
        let recovered: PvConfig = ec.typed().unwrap();
        assert_eq!(
            recovered.shading,
            Some(crate::pv::shading::PvShadingConfig::Obstruction {
                azimuth_deg: 90.0,
                elevation_deg: 25.0,
                width_deg: 40.0,
                sky_view_factor: Some(0.9),
                ground_view_factor: None,
            })
        );
    }

    #[test]
    fn pv_config_fields_publish_shading_as_an_object() {
        use hares_types::{DescribeFields, ValueType};
        let fields = PvConfig::fields();
        let shading = fields
            .iter()
            .find(|field| field.name == "shading")
            .expect("the schema must publish the shading field");
        assert_eq!(shading.value_type, ValueType::Object);
    }

    // --- Optical, inverter and bifacial config ---

    fn opposite_surface() -> PvBifacialConfig {
        PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 1.0,
        }
    }

    #[test]
    fn irradiance_orientations_append_the_opposite_rear_surface() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.surface_resolution_deg = Some(1.0);
        cfg.bifacial = Some(opposite_surface());
        let orientations = cfg.irradiance_orientations("Roof PV").unwrap();
        assert_eq!(orientations.len(), 2);
        assert_eq!(orientations[0].tilt_deg, 30.0);
        assert_eq!(orientations[0].azimuth_deg, 180.0);
        assert_eq!(orientations[1].tilt_deg, 150.0);
        assert_eq!(orientations[1].azimuth_deg, 0.0);
        assert_eq!(
            orientations[1].surface_id,
            surface_id_for_orientation(150.0, 0.0, 1.0).unwrap()
        );
        // The front-only extraction stays 1:1 with the arrays.
        assert_eq!(cfg.array_orientations("Roof PV").unwrap().len(), 1);
    }

    #[test]
    fn irradiance_orientations_register_no_rear_surface_for_ground_view_factor() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.bifacial = Some(PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: 1.0,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        });
        assert_eq!(cfg.irradiance_orientations("Roof PV").unwrap().len(), 1);
    }

    #[test]
    fn irradiance_orientations_honor_a_per_array_opt_out() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 4.0;
        cfg.surface_resolution_deg = Some(1.0);
        cfg.bifacial = Some(opposite_surface());
        cfg.arrays = Some(vec![
            array(2.0, Some(30.0), Some(180.0)),
            PvArraySpec {
                bifacial: Some(PvBifacialConfig::None {}),
                ..array(2.0, Some(30.0), Some(180.0))
            },
        ]);
        let orientations = cfg.irradiance_orientations("Roof PV").unwrap();
        // Front, its rear, then the opted-out front only.
        assert_eq!(orientations.len(), 3);
        assert_eq!(orientations[2].tilt_deg, 30.0);
    }

    #[test]
    fn validate_accepts_active_optical_models() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        cfg.inverter_model = Some(PvInverterModelConfig::Sandia {
            p_dc0_w: 5200.0,
            p_s0_w: 100.0,
            c0_per_w: -2e-6,
        });
        cfg.bifacial = Some(opposite_surface());
        cfg.export_limit_w = Some(4000.0);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
    }

    #[test]
    fn validate_rejects_negative_export_limit() {
        for limit in [-1.0, f64::NAN, f64::INFINITY] {
            let mut cfg = minimal_pv_config();
            cfg.export_limit_w = Some(limit);
            let err = cfg.validate().unwrap_err();
            assert!(err.to_string().contains("export_limit_w"), "{err}");
        }
    }

    #[test]
    fn validate_requires_inverter_capacity_for_an_inverter_model() {
        let mut cfg = minimal_pv_config();
        cfg.inverter_model = Some(PvInverterModelConfig::Sandia {
            p_dc0_w: 5200.0,
            p_s0_w: 100.0,
            c0_per_w: -2e-6,
        });
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("inverter_capacity_w"), "{err}");
    }

    #[test]
    fn validate_rejects_inverter_model_with_scalar_efficiency() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.inverter_efficiency = Some(0.96);
        cfg.inverter_model = Some(PvInverterModelConfig::Sandia {
            p_dc0_w: 5200.0,
            p_s0_w: 100.0,
            c0_per_w: -2e-6,
        });
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn validate_rejects_an_inverter_curve_that_decreases_between_knots() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.inverter_model = Some(PvInverterModelConfig::Tabulated {
            points: vec![(0.1, 0.99), (1.0, 0.40)],
            p_s0_w: None,
            p_dc_rated_w: Some(1000.0),
        });
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("decreases within"), "{err}");
    }

    #[test]
    fn validate_rejects_optical_models_combined_with_a_sam_lut() {
        for set in [0, 1, 2] {
            let mut cfg = minimal_pv_config();
            cfg.capacity_w = 5000.0;
            cfg.tilt_deg = Some(30.0);
            cfg.azimuth_deg = Some(180.0);
            cfg.sam_lut_path = Some("lut.csv".to_string());
            match set {
                0 => cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 }),
                1 => cfg.bifacial = Some(opposite_surface()),
                _ => {
                    cfg.inverter_capacity_w = Some(5000.0);
                    cfg.inverter_model = Some(PvInverterModelConfig::Sandia {
                        p_dc0_w: 5200.0,
                        p_s0_w: 100.0,
                        c0_per_w: -2e-6,
                    });
                }
            }
            assert!(cfg.validate().is_err(), "case {set} must be rejected");
        }
    }

    #[test]
    fn multi_array_optical_overrides_guard_each_effective_array() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        cfg.bifacial = Some(opposite_surface());
        let mut lut_array = array(2500.0, Some(30.0), Some(180.0));
        lut_array.sam_lut_path = Some("lut.csv".to_string());
        lut_array.iam = Some(PvIamConfig::None {});
        lut_array.bifacial = Some(PvBifacialConfig::None {});
        cfg.arrays = Some(vec![lut_array, array(2500.0, Some(30.0), Some(180.0))]);
        assert!(cfg.validate().is_ok());

        cfg.arrays.as_mut().unwrap()[0].iam = None;
        assert!(cfg.validate().is_err());

        cfg.arrays.as_mut().unwrap()[0].iam = Some(PvIamConfig::None {});
        cfg.arrays.as_mut().unwrap()[1].array_type = Some("InsulatedBack".to_string());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_bifacial_on_an_insulated_back_array() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.array_type = Some("InsulatedBack".to_string());
        cfg.bifacial = Some(opposite_surface());
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("InsulatedBack"), "{err}");
    }

    #[test]
    fn pv_config_fields_publish_optical_models_as_objects() {
        use hares_types::{DescribeFields, ValueType};
        let fields = PvConfig::fields();
        for name in ["iam", "inverter_model", "bifacial"] {
            let field = fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the schema must publish {name}"));
            assert_eq!(field.value_type, ValueType::Object, "{name}");
        }
        let export = fields
            .iter()
            .find(|field| field.name == "export_limit_w")
            .expect("the schema must publish export_limit_w");
        assert_eq!(export.value_type, ValueType::Number);
    }

    #[test]
    fn pv_config_round_trips_the_optical_models() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.iam = Some(PvIamConfig::Tabulated {
            points: vec![(0.0, 1.0), (60.0, 0.9)],
        });
        cfg.inverter_model = Some(PvInverterModelConfig::Tabulated {
            points: vec![(0.2, 0.94), (1.0, 0.96)],
            p_s0_w: None,
            p_dc_rated_w: None,
        });
        cfg.bifacial = Some(opposite_surface());
        cfg.export_limit_w = Some(4000.0);
        let ec = EquipmentConfig::from_typed(
            "test_pv_optics".to_string(),
            "PV".to_string(),
            cfg.clone(),
        )
        .unwrap();
        let recovered: PvConfig = ec.typed().unwrap();
        assert_eq!(recovered, cfg);
    }

    #[test]
    fn opposite_plane_helpers_agree_across_degrees_radians_and_surface_id() {
        for (tilt_deg, azimuth_deg, expected_tilt, expected_az) in [
            (0.0, 0.0, 180.0, 180.0),
            (30.0, 180.0, 150.0, 0.0),
            (45.0, 270.0, 135.0, 90.0),
            (90.0, 350.0, 90.0, 170.0),
        ] {
            let front = PvOrientation {
                tilt_deg,
                azimuth_deg,
                surface_id: surface_id_for_orientation(tilt_deg, azimuth_deg, 1.0).unwrap(),
            };
            let (rear_tilt_deg, rear_az_deg) = opposite_plane_deg(tilt_deg, azimuth_deg);
            assert_eq!(rear_tilt_deg, expected_tilt);
            assert_eq!(rear_az_deg, expected_az);
            let rear = opposite_orientation(front, 1.0).unwrap();
            assert_eq!(rear.tilt_deg, expected_tilt);
            assert_eq!(rear.azimuth_deg, expected_az);
            assert_eq!(
                rear.surface_id,
                surface_id_for_orientation(expected_tilt, expected_az, 1.0).unwrap()
            );
            assert!(
                (opposite_tilt_rad(tilt_deg.to_radians()) - rear_tilt_deg.to_radians()).abs()
                    < 1e-12
            );
        }
    }
}
