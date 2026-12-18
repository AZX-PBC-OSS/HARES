//! Typed configuration for PV equipment.

use serde::{Deserialize, Serialize};

use crate::config::EquipmentTypedConfig;
use crate::pv::array_config::{PvArraySpec, normalize_azimuth, surface_id_for_orientation};
use crate::pv::bifacial::PvBifacialConfig;
use crate::pv::harvest::PvHarvestSpec;
use crate::pv::iam::PvIamConfig;
use crate::pv::inverter::PvInverterModelConfig;
use crate::pv::shading::PvShadingConfig;
use crate::pv::soiling::SoilingConfig;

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

/// Where a PV array is mounted, mirroring the HPXML `PVSystem/Location`
/// enumeration (`roof`, `ground`, `other`). Roof-mounted arrays are eligible
/// for automatic roof attachment and roof shading; ground and other mounts
/// are not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PvMountLocation {
    #[default]
    Roof,
    Ground,
    Other,
}

impl PvMountLocation {
    /// Whether the array mounts on a roof and is eligible for roof
    /// attachment and shading.
    #[must_use]
    pub const fn is_roof(self) -> bool {
        matches!(self, Self::Roof)
    }

    /// The snake_case spelling, matching the serialized form and the HPXML
    /// enumeration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Roof => "roof",
            Self::Ground => "ground",
            Self::Other => "other",
        }
    }
}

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

    /// Where the array is mounted. Only a roof-mounted array is eligible
    /// for automatic roof attachment and roof shading; a ground or other
    /// mount must carry no roof attachment.
    #[serde(default)]
    pub mount_location: PvMountLocation,

    /// The envelope boundary index of the roof this array attaches to, so
    /// its collector area shades that roof's solar gains. An explicit value
    /// is authoritative for a roof-mounted array; otherwise assembly decides
    /// it by the attachment rule (the roof's orientation read from the
    /// envelope's registered surface geometry). After assembly, `None` means
    /// no attachment. A non-roof [`mount_location`](Self::mount_location)
    /// rejects any non-`None` value. The multi-array path carries the attachment
    /// on each [`PvArraySpec`] instead.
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

    /// The inverter's apparent-power rating `[VA]`, which bounds the vector
    /// sum of its active and reactive output while the grid-code profile
    /// configures a voltage response. Without one, the legacy limit keeps
    /// using the effective active-power rating. `None` (the default) resolves
    /// to [`Self::effective_inverter_capacity_w`], the unity-power-factor
    /// inverter the model assumed before a VA rating existed. A supplied
    /// value must be at least the effective active-power rating: a VA
    /// rating below the active rating cannot describe an inverter. IEEE 1547
    /// Category B Volt-VAR inverters are commonly VA-oversized (for example
    /// 1.11x), which this rating models without touching the DC/AC ratio
    /// bounds or the Sandia inverter re-resolution, both of which are
    /// active-power quantities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverter_capacity_va: Option<f64>,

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
    /// output. Mutually exclusive with `inverter_efficiency`. `sandia` and
    /// `tabulated` require `inverter_capacity_w` as the AC rating; `pv_watts`
    /// derives it from `dc_ac_ratio` and the DC capacity when
    /// `inverter_capacity_w` is omitted.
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

/// Typed configuration for the DC side of a hybrid PV system.
///
/// This is the DC-coupled battery's nested `dc_pv` block. It carries only the
/// DC-side array, geometry, soiling, shading, incidence-angle and bifacial
/// fields; the AC-only PV fields (`equipment_id`, `zone_id`,
/// `inverter_capacity_w`, `inverter_efficiency`, `inverter_model`,
/// `export_limit_w`, `power_factor`, `der_1547`) are unrepresentable and
/// rejected at parse time by `deny_unknown_fields`. The hybrid battery owns the
/// shared AC inverter and its conversion efficiency.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DcPvConfig {
    // DC capacity of the array (single-array path), in W (SI)
    pub capacity_w: f64,

    // Array geometry (single-array path)
    pub tilt_deg: Option<f64>,
    pub azimuth_deg: Option<f64>,

    /// Where the array is mounted. Only a roof-mounted array is eligible
    /// for automatic roof attachment and roof shading; a ground or other
    /// mount must carry no roof attachment.
    #[serde(default)]
    pub mount_location: PvMountLocation,

    /// The envelope boundary index of the roof this array attaches to. The
    /// multi-array path carries the attachment on each [`PvArraySpec`]. A
    /// non-roof [`mount_location`](Self::mount_location) rejects any
    /// non-`None` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_boundary_id: Option<u32>,

    // Module characteristics
    pub module_type: Option<String>,
    pub noct_c: Option<f64>,
    pub array_type: Option<String>,
    pub system_losses_fraction: Option<f64>,

    // Surface resolution for irradiance lookup
    pub surface_resolution_deg: Option<f64>,
    // Optional SAM LUT path (CSV/Parquet ingestion handled at init boundary)
    pub sam_lut_path: Option<String>,

    /// Kimber dynamic soiling model configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soiling: Option<SoilingConfig>,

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

    /// System-level bifacial rear-irradiance model, applied to every array
    /// that does not carry its own `bifacial` block. A per-array `bifacial`
    /// with `model: "none"` explicitly opts that array out of the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bifacial: Option<PvBifacialConfig>,

    /// Per-array configuration for multi-array systems.
    #[serde(default)]
    pub arrays: Option<Vec<PvArraySpec>>,
}

impl DcPvConfig {
    /// A borrowed DC-side view of this config, shared with [`PvConfig`].
    #[must_use]
    pub fn as_harvest_spec(&self) -> PvHarvestSpec<'_> {
        PvHarvestSpec {
            capacity_w: self.capacity_w,
            tilt_deg: self.tilt_deg,
            azimuth_deg: self.azimuth_deg,
            mount_location: self.mount_location,
            attached_boundary_id: self.attached_boundary_id,
            module_type: self.module_type.as_deref(),
            noct_c: self.noct_c,
            array_type: self.array_type.as_deref(),
            system_losses_fraction: self.system_losses_fraction,
            surface_resolution_deg: self.surface_resolution_deg,
            sam_lut_path: self.sam_lut_path.as_deref(),
            soiling: self.soiling.as_ref(),
            shading: self.shading.as_ref(),
            iam: self.iam.as_ref(),
            bifacial: self.bifacial.as_ref(),
            arrays: self.arrays.as_deref(),
        }
    }

    /// Validate the DC-side fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        self.as_harvest_spec().validate()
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

impl PvConfig {
    pub fn surface_resolution_deg(&self) -> f64 {
        self.surface_resolution_deg
            .unwrap_or(super::DEFAULT_SURFACE_RESOLUTION_DEG)
    }

    /// A borrowed DC-side view of this config, shared with
    /// [`DcPvConfig`].
    #[must_use]
    pub fn as_harvest_spec(&self) -> PvHarvestSpec<'_> {
        PvHarvestSpec {
            capacity_w: self.capacity_w,
            tilt_deg: self.tilt_deg,
            azimuth_deg: self.azimuth_deg,
            mount_location: self.mount_location,
            attached_boundary_id: self.attached_boundary_id,
            module_type: self.module_type.as_deref(),
            noct_c: self.noct_c,
            array_type: self.array_type.as_deref(),
            system_losses_fraction: self.system_losses_fraction,
            surface_resolution_deg: self.surface_resolution_deg,
            sam_lut_path: self.sam_lut_path.as_deref(),
            soiling: self.soiling.as_ref(),
            shading: self.shading.as_ref(),
            iam: self.iam.as_ref(),
            bifacial: self.bifacial.as_ref(),
            arrays: self.arrays.as_deref(),
        }
    }

    /// Each array's front orientation, in array order. See
    /// [`PvHarvestSpec::array_orientations`].
    pub fn array_orientations(&self, owner: &str) -> crate::Result<Vec<PvOrientation>> {
        self.as_harvest_spec().array_orientations(owner)
    }

    /// The irradiance orientations the system registers. See
    /// [`PvHarvestSpec::irradiance_orientations`].
    pub fn irradiance_orientations(&self, owner: &str) -> crate::Result<Vec<PvOrientation>> {
        self.as_harvest_spec().irradiance_orientations(owner)
    }

    /// The `(roof boundary id, collector capacity watts)` pairs this config
    /// attaches. See [`PvHarvestSpec::roof_attachments`].
    #[must_use]
    pub fn roof_attachments(&self) -> Vec<(u32, f64)> {
        self.as_harvest_spec().roof_attachments()
    }

    /// The inverter's active-power rating `[W]` the apparent-power rating,
    /// part-load curve, and grid-code response use: the explicit
    /// `inverter_capacity_w`, else the array's DC capacity divided by the
    /// `pv_watts` `dc_ac_ratio` when that model is configured, else the DC
    /// capacity at the 1:1 DC/AC default (the OCHRE `PV.py:122` default).
    #[must_use]
    pub fn effective_inverter_capacity_w(&self) -> f64 {
        if let Some(capacity_w) = self.inverter_capacity_w {
            return capacity_w;
        }
        let total_dc_capacity = self.as_harvest_spec().total_dc_capacity();
        match &self.inverter_model {
            Some(PvInverterModelConfig::PvWatts { dc_ac_ratio, .. }) => {
                total_dc_capacity / dc_ac_ratio
            }
            _ => total_dc_capacity,
        }
    }

    /// Validate fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        use hares_types::HaresError;

        // The DC-side fields are shared with `DcPvConfig` through the harvest
        // spec; only the AC-side fields are validated here.
        self.as_harvest_spec().validate()?;

        if let Some(export) = self.export_limit_w
            && (!export.is_finite() || export < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "PV export_limit_w must be finite and >= 0, got {export}"
            )));
        }
        if let Some(model) = &self.inverter_model {
            if self.inverter_efficiency.is_some() {
                return Err(HaresError::Equipment(
                    "PV inverter_model is mutually exclusive with inverter_efficiency".to_string(),
                ));
            }
            let derives_rating = matches!(model, PvInverterModelConfig::PvWatts { .. });
            if !derives_rating && self.inverter_capacity_w.is_none() {
                return Err(HaresError::Equipment(
                    "PV inverter_model requires inverter_capacity_w as the AC rating".to_string(),
                ));
            }
            // Resolving here validates the curve (monotonicity and the first
            // law) at the boundary rather than at init. For `pv_watts` the AC
            // rating derives from the DC capacity and dc_ac_ratio when
            // `inverter_capacity_w` is omitted.
            model.resolve(self.effective_inverter_capacity_w())?;
        }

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
        if let Some(cap) = self.inverter_capacity_w
            && (!cap.is_finite() || cap <= 0.0)
        {
            return Err(HaresError::Equipment(
                "PV inverter_capacity_w must be finite and > 0".to_string(),
            ));
        }
        if let Some(capacity_va) = self.inverter_capacity_va {
            let effective_w = self.effective_inverter_capacity_w();
            if !capacity_va.is_finite() || capacity_va < effective_w {
                return Err(HaresError::Equipment(format!(
                    "PV inverter_capacity_va must be finite and at least the effective \
                     active-power rating ({effective_w} W), got {capacity_va} VA"
                )));
            }
        }
        if let Some(inv_cap) = self.inverter_capacity_w {
            // Fail closed outside the published window, which spans
            // AC-oversized microinverter starter arrays through DIN VDE V
            // 0126-95:2025-12 plug-in solar systems. Ratios inside the window
            // but outside the typical band warn at init instead of rejecting.
            let dc_ac_ratio = self.as_harvest_spec().total_dc_capacity() / inv_cap;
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
                "mount_location",
                hares_types::FieldMeta {
                    description: Some(
                        "where the array is mounted: roof, ground or other; \
                         only a roof mount is eligible for automatic roof \
                         attachment and shading",
                    ),
                    ..Default::default()
                },
            ),
            (
                "attached_boundary_id",
                hares_types::FieldMeta {
                    description: Some(
                        "the envelope boundary index of the roof the array \
                         attaches to; explicit configuration is authoritative \
                         for a roof-mounted array; an override that names the \
                         field, including null, takes control of the binding; \
                         otherwise assembly applies the attachment rule",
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
                    description: Some(
                        "the inverter's explicit active-power rating, watts; \
                         absent resolves to the DC capacity divided by the \
                         pv_watts dc_ac_ratio when configured, else 1:1",
                    ),
                    ..Default::default()
                },
            ),
            (
                "inverter_capacity_va",
                hares_types::FieldMeta {
                    description: Some(
                        "the inverter's apparent-power rating, volt-amperes; \
                         absent resolves to the effective active-power rating",
                    ),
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
                         inverter_efficiency; sandia and tabulated require \
                         inverter_capacity_w, while pv_watts derives the AC \
                         rating from the DC capacity and dc_ac_ratio when \
                         omitted",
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
        // These are `Option<Enum>` fields whose null default infers as
        // `Number`; the schema must publish the object the override merge
        // accepts.
        for name in ["shading", "iam", "inverter_model", "bifacial"] {
            crate::describe_fields::patch_object_field(&mut schemas, name);
        }
        // `mount_location` is a string-valued enum; the required `capacity_w`
        // keeps `defaults_of` empty, so null-based inference reads as `Number`.
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "mount_location",
            hares_types::ValueType::String,
        );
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
            mount_location: PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            inverter_capacity_va: None,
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

    /// The effective active-power rating is the explicit AC rating, else the
    /// array's DC capacity at the model's 1:1 DC/AC default: the floor the
    /// apparent-power rating defaults to and may not fall below.
    #[test]
    fn the_effective_active_rating_follows_the_ac_rating_or_the_dc_capacity() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        assert_eq!(cfg.effective_inverter_capacity_w(), 5000.0);
        cfg.inverter_capacity_w = Some(4200.0);
        assert_eq!(cfg.effective_inverter_capacity_w(), 4200.0);
        cfg.arrays = Some(vec![
            array(2500.0, Some(30.0), Some(180.0)),
            array(1500.0, Some(30.0), Some(180.0)),
        ]);
        cfg.capacity_w = 4000.0;
        cfg.inverter_capacity_w = None;
        assert_eq!(cfg.effective_inverter_capacity_w(), 4000.0);
    }

    #[test]
    fn the_effective_active_rating_uses_the_pvwatts_dc_ac_ratio_when_capacity_is_omitted() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5500.0;
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.96,
            dc_ac_ratio: 1.10,
        });
        assert!((cfg.effective_inverter_capacity_w() - 5000.0).abs() < 1e-9);
        // An explicit capacity is authoritative; dc_ac_ratio is then only a
        // sizing default and does not change the rating.
        cfg.inverter_capacity_w = Some(4200.0);
        assert_eq!(cfg.effective_inverter_capacity_w(), 4200.0);
        // Non-pv_watts models and the plain default keep the 1:1 DC/AC ratio.
        cfg.inverter_capacity_w = None;
        cfg.inverter_model = Some(PvInverterModelConfig::Sandia {
            p_dc0_w: 5500.0,
            p_s0_w: 100.0,
            c0_per_w: 0.0,
        });
        assert_eq!(cfg.effective_inverter_capacity_w(), 5500.0);
    }

    #[test]
    fn pvwatts_derives_the_active_rating_from_the_summed_array_capacity() {
        let mut cfg = minimal_pv_config();
        // The tolerated top-level mismatch distinguishes the summed array
        // capacity (5500 W) from the declared top-level value.
        cfg.capacity_w = 5500.0005;
        cfg.arrays = Some(vec![
            array(3000.0, Some(30.0), Some(180.0)),
            array(2500.0, Some(20.0), Some(90.0)),
        ]);
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.96,
            dc_ac_ratio: 1.10,
        });
        cfg.inverter_capacity_va = Some(5000.0);

        assert!((cfg.effective_inverter_capacity_w() - 5000.0).abs() < 1e-9);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
    }

    #[test]
    fn validate_enforces_the_pvwatts_va_floor_for_derived_and_explicit_ratings() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5500.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.96,
            dc_ac_ratio: 1.10,
        });
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        // The VA floor follows the derived active-power rating (5000 W).
        cfg.inverter_capacity_va = Some(5000.0);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        cfg.inverter_capacity_va = Some(4999.0);
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("inverter_capacity_va"), "{err}");

        // An explicit active-power rating is authoritative for the same floor.
        cfg.inverter_capacity_w = Some(4000.0);
        cfg.inverter_capacity_va = Some(4000.0);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        cfg.inverter_capacity_va = Some(3999.0);
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("inverter_capacity_va"), "{err}");
    }

    #[test]
    fn validate_rejects_invalid_pvwatts_parameters() {
        for (nominal_efficiency, dc_ac_ratio, needle) in [
            (0.9951, 1.10, "nominal_efficiency"),
            (0.0, 1.10, "nominal_efficiency"),
            (f64::NAN, 1.10, "nominal_efficiency"),
            (0.96, 0.2, "dc_ac_ratio"),
            (0.96, 2.6, "dc_ac_ratio"),
            (0.96, f64::INFINITY, "dc_ac_ratio"),
        ] {
            let mut cfg = minimal_pv_config();
            cfg.capacity_w = 5500.0;
            cfg.tilt_deg = Some(30.0);
            cfg.azimuth_deg = Some(180.0);
            cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
                nominal_efficiency,
                dc_ac_ratio,
            });
            let err = cfg.validate().unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "{nominal_efficiency}/{dc_ac_ratio}: {err}"
            );
        }
        // An explicit inverter_capacity_w does not bypass validation of the
        // ignored sizing default `dc_ac_ratio`.
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5500.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.inverter_capacity_w = Some(4000.0);
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.96,
            dc_ac_ratio: 2.6,
        });
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("dc_ac_ratio"), "{err}");
    }

    #[test]
    fn pv_config_round_trips_a_pvwatts_inverter_model() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5500.0;
        cfg.tilt_deg = Some(30.0);
        cfg.azimuth_deg = Some(180.0);
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.95,
            dc_ac_ratio: 1.25,
        });
        let ec = EquipmentConfig::from_typed(
            "test_pv_pvwatts".to_string(),
            "PV".to_string(),
            cfg.clone(),
        )
        .unwrap();
        let recovered: PvConfig = ec.typed().unwrap();
        assert_eq!(recovered, cfg);
    }

    /// A supplied apparent-power rating must cover the active-power rating;
    /// a VA-oversized inverter is the case the field exists for.
    #[test]
    fn a_supplied_inverter_capacity_va_must_cover_the_active_power_rating() {
        let mut cfg = minimal_pv_config();
        cfg.capacity_w = 5000.0;
        cfg.inverter_capacity_w = Some(4200.0);
        // A 1.11x VA-oversized inverter.
        cfg.inverter_capacity_va = Some(4662.0);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        for capacity_va in [4199.0, 0.0, -1.0, f64::NAN, f64::INFINITY] {
            cfg.inverter_capacity_va = Some(capacity_va);
            let err = cfg
                .validate()
                .expect_err("a VA rating below the active rating must fail closed");
            assert!(
                err.to_string().contains("inverter_capacity_va"),
                "{capacity_va} VA: {err}"
            );
        }
        cfg.inverter_capacity_va = None;
        assert!(
            cfg.validate().is_ok(),
            "an omitted VA rating resolves to the active rating"
        );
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

    // --- Mount location ---

    fn minimal_dc_pv_config() -> DcPvConfig {
        DcPvConfig {
            capacity_w: 5.0,
            tilt_deg: None,
            azimuth_deg: None,
            mount_location: PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            iam: None,
            bifacial: None,
            arrays: None,
        }
    }

    /// `Roof` is serialized explicitly (no `skip_serializing_if`) so the
    /// published sample and the input-schema override reuse it verbatim.
    #[test]
    fn pv_mount_location_serializes_each_variant() {
        for (location, spelling) in [
            (PvMountLocation::Roof, "roof"),
            (PvMountLocation::Ground, "ground"),
            (PvMountLocation::Other, "other"),
        ] {
            let mut cfg = minimal_pv_config();
            cfg.mount_location = location;
            let value = serde_json::to_value(&cfg).unwrap();
            assert_eq!(value["mount_location"], serde_json::json!(spelling));
            let mut dc = minimal_dc_pv_config();
            dc.mount_location = location;
            let dc_value = serde_json::to_value(&dc).unwrap();
            assert_eq!(dc_value["mount_location"], serde_json::json!(spelling));
            assert_eq!(location.as_str(), spelling);
            assert_eq!(location.is_roof(), location == PvMountLocation::Roof);
        }
    }

    #[test]
    fn pv_mount_location_defaults_to_roof_when_omitted() {
        let cfg: PvConfig = serde_json::from_value(serde_json::json!({"capacity_w": 5.0})).unwrap();
        assert_eq!(cfg.mount_location, PvMountLocation::Roof);
        let dc: DcPvConfig =
            serde_json::from_value(serde_json::json!({"capacity_w": 5.0})).unwrap();
        assert_eq!(dc.mount_location, PvMountLocation::Roof);
    }

    /// `null` and any unknown spelling fail deserialization rather than
    /// silently reverting a non-roof array to roof auto-attachment.
    #[test]
    fn pv_mount_location_rejects_null_and_unknown_spellings() {
        for value in [
            serde_json::json!(null),
            serde_json::json!("wall"),
            serde_json::json!("Roof"),
            serde_json::json!(""),
        ] {
            let input = serde_json::json!({"capacity_w": 5.0, "mount_location": value});
            let result: Result<PvConfig, _> = serde_json::from_value(input.clone());
            assert!(
                result.is_err(),
                "PV mount_location {value} must fail deserialization"
            );
            let dc_result: Result<DcPvConfig, _> = serde_json::from_value(input);
            assert!(
                dc_result.is_err(),
                "DC PV mount_location {value} must fail deserialization"
            );
        }
    }

    #[test]
    fn pv_mount_location_round_trips_through_typed_config() {
        for location in [
            PvMountLocation::Roof,
            PvMountLocation::Ground,
            PvMountLocation::Other,
        ] {
            let mut cfg = minimal_pv_config();
            cfg.mount_location = location;
            let ec = EquipmentConfig::from_typed(
                "test_pv_mount".to_string(),
                "PV".to_string(),
                cfg.clone(),
            )
            .unwrap();
            let recovered: PvConfig = ec.typed().unwrap();
            assert_eq!(recovered.mount_location, location);
        }
    }

    #[test]
    fn pv_config_fields_publish_mount_location_as_a_string() {
        use hares_types::{DescribeFields, ValueType};
        let fields = PvConfig::fields();
        let field = fields
            .iter()
            .find(|field| field.name == "mount_location")
            .expect("the schema must publish mount_location");
        assert_eq!(field.value_type, ValueType::String);
    }

    /// A non-roof mount paired with a roof attachment contradicts itself and
    /// fails closed, naming the location, boundary and both remedies.
    #[test]
    fn non_roof_mount_rejects_a_roof_attachment() {
        for location in [PvMountLocation::Ground, PvMountLocation::Other] {
            let mut cfg = minimal_pv_config();
            cfg.mount_location = location;
            cfg.attached_boundary_id = Some(3);
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains(location.as_str()), "{err}");
            assert!(err.contains('3'), "{err}");
            assert!(err.contains("mount_location"), "{err}");
            assert!(err.contains("attached_boundary_id"), "{err}");
            assert!(err.contains("null"), "{err}");
        }
    }

    #[test]
    fn non_roof_mount_without_attachments_validates() {
        for location in [PvMountLocation::Ground, PvMountLocation::Other] {
            let mut cfg = minimal_pv_config();
            cfg.mount_location = location;
            assert!(cfg.validate().is_ok(), "{location:?} with no attachment");
        }
    }

    #[test]
    fn roof_mount_accepts_an_explicit_boundary() {
        let mut cfg = minimal_pv_config();
        cfg.attached_boundary_id = Some(7);
        assert!(cfg.validate().is_ok());
    }

    /// The per-array attachment path is the same contradiction: a non-roof
    /// multi-array config with one attached array fails closed.
    #[test]
    fn multi_array_non_roof_mount_rejects_a_per_array_attachment() {
        let mut cfg = minimal_pv_config();
        cfg.mount_location = PvMountLocation::Ground;
        cfg.capacity_w = 3.0;
        cfg.arrays = Some(vec![PvArraySpec {
            attached_boundary_id: Some(4),
            ..array(3.0, Some(30.0), Some(180.0))
        }]);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ground") && err.contains('4'), "{err}");
        assert!(err.contains("arrays[i].attached_boundary_id"), "{err}");
    }

    #[test]
    fn multi_array_non_roof_mount_without_attachments_validates() {
        let mut cfg = minimal_pv_config();
        cfg.mount_location = PvMountLocation::Other;
        cfg.capacity_w = 6.0;
        cfg.arrays = Some(vec![
            array(3.0, Some(30.0), Some(180.0)),
            array(3.0, Some(20.0), Some(90.0)),
        ]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dc_pv_non_roof_mount_rejects_a_roof_attachment() {
        let mut cfg = minimal_dc_pv_config();
        cfg.mount_location = PvMountLocation::Other;
        cfg.attached_boundary_id = Some(5);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("other") && err.contains('5'), "{err}");
    }

    #[test]
    fn dc_pv_non_roof_mount_without_attachment_validates() {
        let mut cfg = minimal_dc_pv_config();
        cfg.mount_location = PvMountLocation::Ground;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dc_pv_multi_array_non_roof_mount_rejects_a_per_array_attachment() {
        let mut cfg = minimal_dc_pv_config();
        cfg.mount_location = PvMountLocation::Ground;
        cfg.capacity_w = 3.0;
        cfg.arrays = Some(vec![PvArraySpec {
            attached_boundary_id: Some(9),
            ..array(3.0, Some(30.0), Some(180.0))
        }]);
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ground") && err.contains('9'), "{err}");
        assert!(err.contains("arrays[i].attached_boundary_id"), "{err}");
    }
}
