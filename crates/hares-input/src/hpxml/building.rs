//! HPXML building envelope and geometry parsing.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;
use quick_xml::events::Event;
use quick_xml::events::attributes::AttrError;
use serde::Deserialize;

use hares_types::{
    Conditioning, DstWindow, SpaceKind, Warning, ZoneKey, ZoneRef, normalize_ascii,
    parse_trimmed_f64,
};

use hares_envelope::ScheduledVentilationCombination;
use hares_physics::check_specific_heat_plausible;
use hares_physics::film_coefficients::SurfaceRoughness;
use hares_physics::infiltration::{NATURAL_TO_50PA_EXPONENT, ach_nat_to_ach50};
use hares_physics::solar::OverhangGeometry;
use hares_physics::units as conv;

use super::HpxmlError;
use super::ParseError;
use super::SlabThermalSpec;
use super::declared_zones::{DeclaredZones, parse_declared_zones};
use super::electric_panels::ElectricPanel;
use super::elements::*;
use super::foundation_wall_thermal::{FoundationWallStrip, FoundationWallThermalSpec};
use super::partition_wall_mass::{PartitionWallFinish, parse_partition_wall_mass};
use super::xml_helpers::{element_id, xs_boolean};
use crate::envelope_lut::resolve_boundary_name;

/// HPXML `<SiteType>` -- the terrain class of the building's surroundings.
///
/// Allowed values per the HPXML data dictionary: `rural`, `suburban`,
/// `urban`. OpenStudio-HPXML defaults a missing element to `suburban`
/// ("HPXML Site", Workflow Inputs); HARES resolves the missing case the
/// same way in `site_type_to_terrain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SiteType {
    Rural,
    Suburban,
    Urban,
}

/// HPXML `<ShieldingofHome>` -- the wind shielding class of the site.
///
/// Allowed values per the HPXML data dictionary: `normal`, `exposed`,
/// `well-shielded`. A missing element stays `None` for the solver's
/// shielding default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShieldingOfHome {
    Normal,
    Exposed,
    WellShielded,
}

/// HPXML `AdvancedResearchFeatures/DefrostModelType`: the requested defrost
/// model for air-source heat pumps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefrostModelType {
    Standard,
    Advanced,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    pub elevation_m: Option<f64>,
    pub site_type: Option<SiteType>,
    /// HPXML `<ShieldingofHome>` -- parsed enum value.
    pub shielding_of_home: Option<ShieldingOfHome>,
    pub latitude_deg: Option<f64>,
    pub longitude_deg: Option<f64>,
    /// HPXML `<Building/Site/TimeZone>/<UTCOffset>` (canonical, with the
    /// `BuildingSummary/Site/TimeZone` copy as fallback): the site's offset
    /// from UTC in **Standard Time** (no DST), e.g. `-5.0` for US Eastern.
    /// Optional in the HPXML schema; `None` when the element is absent, in
    /// which case the site-location resolver derives the offset from the
    /// weather file or longitude. See HPXML Data Dictionary
    /// `Building/Site/TimeZone/UTCOffset`.
    pub utc_offset_h: Option<f64>,
    /// HPXML `<Building/Site/TimeZone>/<DSTObserved>`: `Some(true)` when the
    /// site observes daylight saving, `Some(false)` when it does not, `None`
    /// when the element is absent. A run resolves a daylight saving rule from
    /// it (an explicit window, or the weather-file/US fallback).
    pub dst_observed: Option<bool>,
    /// The explicit `DST{Begin,End}{Month,DayOfMonth}` window under
    /// `<TimeZone>/<extension>`, present only when `<DSTObserved>true</DSTObserved>`
    /// declares all four dates. `None` when the dates are absent (the
    /// weather-file/US fallback applies) or daylight saving is not observed.
    pub dst_window: Option<DstWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ZoneType {
    Conditioned,
    Attic,
    Garage,
    Foundation,
    Outdoor,
    /// Earth/soil boundary condition (not a thermal zone).
    Ground,
    /// Adiabatic boundary to another dwelling unit (multifamily).
    /// OCHRE: "other housing unit", "other heated space", and similar labels
    /// map to an explicit [`ZoneRef::Adiabatic`] boundary endpoint.
    Adjacent,
    Other(String),
}

impl ZoneType {
    /// The zone type's canonical string label: the variant's own name for
    /// the modeled thermal zones and boundary conditions, and the raw HPXML
    /// location string a custom zone carries, unchanged.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Conditioned => "Conditioned",
            Self::Attic => "Attic",
            Self::Garage => "Garage",
            Self::Foundation => "Foundation",
            Self::Outdoor => "Outdoor",
            Self::Ground => "Ground",
            Self::Adjacent => "Adjacent",
            Self::Other(raw) => raw.as_str(),
        }
    }

    /// Whether this legacy lookup class is `Conditioned`. This is not the
    /// canonical conditioning predicate: a floating unconditioned indoor
    /// zone also derives `Conditioned` for construction and film lookup.
    /// Read [`Zone::conditioning`] for space-conditioning behavior.
    #[must_use]
    pub const fn is_conditioned(&self) -> bool {
        matches!(self, Self::Conditioned)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BoundaryType {
    Wall,
    Roof,
    Floor,
    Window,
    Skylight,
    Door,
    FoundationWall,
    RimJoist,
    Slab,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloorOrCeiling {
    Floor,
    Ceiling,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MaterialLayer {
    pub thickness_m: f64,
    pub conductivity_w_m_k: f64,
    pub density_kg_m3: f64,
    pub specific_heat_j_kg_k: f64,
}

/// How a conductive door boundary is linked to an inter-zone air opening.
///
/// A linked opening's state controls how much of the door's geometric area
/// conducts: the open part is an air path handled by inter-zone mixing, not
/// part of the door's conductive envelope area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConductiveDoorLink {
    /// A constant construction-time open fraction in `[0, 1]`. The door's
    /// conductive area scales by `1 - open_fraction` before envelope assembly.
    Constant { open_fraction: f64 },
    /// A time-varying scheduled opening linked to a conductive door. The
    /// frozen zero-order-hold envelope matrices cannot carry a per-step
    /// conductive-area change, so assembly rejects this configuration.
    Scheduled,
}

/// Optional per-boundary overrides for the exterior face's radiative optics,
/// convective roughness, and wind exposure. Roughness and wind apply to
/// `Outdoor` exterior films. Emittance applies to `Outdoor` and inter-zone
/// faces; solar absorptance applies to `Outdoor` faces, and an inter-zone
/// solar override is rejected by the default StarMesh interior-longwave
/// assembly because that face has no StarMesh solar enclosure (the
/// experimental ScriptF path supports it). Absent fields keep the boundary's
/// shared `solar_absorptance`/`emittance` pair, the material-derived outside
/// roughness, and the terrain/height-corrected wind factor.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundaryExteriorOverride {
    /// Exterior-face solar absorptance [-], overriding `Boundary::solar_absorptance`
    /// for the exterior face only.
    pub solar_absorptance: Option<f64>,
    /// Exterior-face longwave emittance [-], overriding `Boundary::emittance`
    /// for the exterior face only.
    pub emittance: Option<f64>,
    /// `Outdoor` exterior-face convective roughness class, overriding the
    /// outside material mapping.
    pub roughness: Option<SurfaceRoughness>,
    /// Local wind factor for the `Outdoor` exterior face [-], overriding the
    /// terrain/height factor (zero means still air at the underside).
    pub wind_factor: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Boundary {
    pub id: String,
    pub boundary_type: BoundaryType,
    pub area_m2: f64,
    pub azimuth_deg: Option<f64>,
    pub assembly_r_value_m2_k_w: Option<f64>,
    pub r_value_layers_m2_k_w: Vec<f64>,
    /// Authoritative interior endpoint of the boundary: the modelled zone it
    /// belongs to, or an explicit adiabatic party condition.
    pub interior: ZoneRef,
    /// Authoritative exterior endpoint of the boundary: the modelled zone on
    /// the far side, or the outdoor, ground, or adiabatic boundary condition.
    pub exterior: ZoneRef,
    pub material_layers: Vec<MaterialLayer>,
    /// HPXML construction type (e.g. "WoodStud", "ConcreteMasonryUnit") for LUT matching.
    pub construction_type: Option<String>,
    /// Outside material: a wall's or rim joist's `Siding` (e.g. "vinyl
    /// siding"), a roof's `RoofType` (e.g. "asphalt or fiberglass
    /// shingles"), a foundation wall's `Type` (e.g. "solid concrete").
    pub finish_type: Option<String>,
    /// Insulation details string (e.g. "R-13", "Uninsulated") for LUT matching.
    pub insulation_details: Option<String>,
    /// Whether an attic radiant barrier is present on this boundary surface.
    ///
    /// When true, longwave emissivity should be set to [`hares_envelope::EMISSIVITY_RADIANT_BARRIER`]
    /// (0.05) rather than the default 0.90.  Applies to roof/attic boundary types.
    pub has_radiant_barrier: bool,
    /// Solar absorptance [-] from HPXML `<SolarAbsorptance>`.
    ///
    /// `None` means use the default: 0.70 (EnergyPlus Material IDD default)
    /// for both exterior and interior sides, 0.05 for attic radiant barriers.
    /// Valid range: 0.0–1.0.
    pub solar_absorptance: Option<f64>,
    /// Longwave emittance [-] from HPXML `<Emittance>`.
    ///
    /// `None` means use the default: 0.90 for most surfaces, 0.05 for attic
    /// radiant barriers.  Ref: OCHRE `Envelope.py:222`.
    /// Valid range: 0.0–1.0.
    pub emittance: Option<f64>,
    /// Override for LUT boundary name resolution. When set, zone-based name
    /// resolution is bypassed and this name is used directly for LUT lookup.
    /// Used for auto-generated boundaries (interior walls, furniture) and for
    /// party surfaces and doors classified before their adjacency is normalized.
    pub lut_boundary_name: Option<String>,
    /// The non-default partition interior finish an auto-generated
    /// `interior_wall` carries. `None` for every other boundary and for the
    /// shipped `Interior Wall` row; the boundary conversion derives the
    /// finish's layers from the loaded `Interior Wall,Standard` LUT rows.
    pub partition_finish: Option<PartitionWallFinish>,
    /// Link between this conductive door and an inter-zone air opening, when
    /// an input manifest declares one. `None` for every unlinked boundary and
    /// for every non-door boundary.
    pub conductive_door_link: Option<ConductiveDoorLink>,
    /// HPXML `<FloorOrCeiling>` -- distinguishes adjacent floors from ceilings.
    pub floor_or_ceiling: Option<FloorOrCeiling>,
    /// Surface tilt angle (degrees).
    ///
    /// 0 = horizontal facing up (flat roof), 90 = vertical (wall),
    /// 180 = horizontal facing down (floor from above).
    /// For roofs, computed from `<Pitch>` as `atan(pitch / 12)` in degrees.
    /// A `Floor` element takes 180 when its `FloorOrCeiling` is floor and 0
    /// when it is ceiling; a slab faces down (180).
    /// Ref: OCHRE `hpxml.py` `pitch2deg()`.
    pub tilt_deg: Option<f64>,
    /// Framing factor [-] -- fraction of wall area occupied by structural framing.
    ///
    /// Used by the ASHRAE parallel-path method to compute effective R-value.
    /// Typical values: 0.23 for 2x4 @ 16" OC, 0.22 for 2x6 @ 16" OC.
    /// `None` means no framing correction (insulation R-value used uniformly).
    pub framing_factor: Option<f64>,
    /// Exposed perimeter length (m) for slab-on-grade boundaries.
    ///
    /// Parsed from HPXML `<Slab>/<ExposedPerimeter>` (HPXML 4.x) or
    /// `<Slab>/<Perimeter>` (HPXML 3.x), in feet; converted to meters via
    /// `ValueKind::Length`. `None` when the document declares none; the
    /// square-plan approximation `4 × sqrt(area_m2)` lives in the slab's
    /// [`slab_spec`](Self::slab_spec). Read by the programmatic/synthetic
    /// slab path when no [`slab_spec`](Self::slab_spec) is present.
    pub perimeter_m: Option<f64>,
    /// Perimeter insulation nominal R-value [m²·K/W] (SI) for slab boundaries.
    ///
    /// Parsed from HPXML `<Slab>/<PerimeterInsulation>/<Layer>/<NominalRValue>`
    /// (converted from IP ft²·°F·h/Btu); `None` when the document declares
    /// none. Read by the programmatic/synthetic slab path (as a whole-slab
    /// layer) when no [`slab_spec`](Self::slab_spec) is present; the parsed
    /// spec's `perimeter_insulation_r_m2_k_w` is what the ISO 13370 ground
    /// model reads.
    pub perimeter_insulation_r_m2_k_w: Option<f64>,
    /// Foundation depth below grade (m).
    ///
    /// A programmatic foundation wall may carry the centroid depth of its
    /// below-grade portion (typically `DepthBelowGrade / 2.0`); a parsed
    /// ground-coupled wall instead carries its typed spec's burial depth and
    /// leaves this `None`, and assembly (`convert_building_boundaries`) places
    /// its coupled 2D Kiva ground domain at that depth. For parsed slabs: the
    /// resolved burial depth from the connected ground-coupled foundation
    /// walls' weighted mean or the slab's own `<DepthBelowGrade>` (see
    /// [`SlabThermalSpec`]), used as the Kiva domain depth. `None` for
    /// above-grade boundaries. Populated during HPXML post-processing.
    pub foundation_depth_m: Option<f64>,
    /// The complete SI thermal spec of a slab boundary, populated only for
    /// [`BoundaryType::Slab`]. It carries the space-matched burial depth and
    /// connected foundation wall thickness resolved from the slab's own
    /// `<Slab>` node and the `<FoundationWall>`s that share its space, plus
    /// the thickness, carpet and insulation properties the slab ground model
    /// reads. `None` for every non-slab boundary and for programmatically
    /// built slab boundaries, which derive their spec from the flat fields.
    pub slab_spec: Option<SlabThermalSpec>,
    /// The complete SI thermal spec of a foundation wall strip, populated only
    /// for a ground-coupled [`BoundaryType::FoundationWall`] and its
    /// above-grade sibling. It carries the OpenStudio-HPXML structure, finish,
    /// and insulation layers resolved for the boundary's strip, so the
    /// envelope conversion builds the ISO 13370 wall instead of the legacy
    /// construction-table soil placeholders. `None` for every other boundary
    /// and for programmatically built ground walls, which derive their build-up
    /// from explicit material layers or the solid-concrete default.
    pub foundation_wall_spec: Option<FoundationWallThermalSpec>,
    /// Gross subsurface area (m²) deducted from this boundary's `area_m2`:
    /// the attached window and door areas on an exterior wall, capped at the
    /// wall's declared area (a subsurface total larger than its parent is a
    /// clamped net of 0.0, and the recovered gross stays at the parent's
    /// declared area rather than inflating with the excess). Skylights are
    /// excluded, leaving roof parents with zero subsurface area. On a `Wall`,
    /// `area_m2 + subsurface_area_m2` recovers the gross area a facade's side
    /// ratio needs without net-of-window distortion. A ground-coupled
    /// `FoundationWall` carries the attached subsurface on its above-grade
    /// sibling only, whose `area_m2 + subsurface_area_m2` recovers its exposed
    /// gross; the below-grade wall carries none.
    pub subsurface_area_m2: f64,
    /// Optional exterior-face overrides (separate optics, convective
    /// roughness, and wind exposure). `None` keeps the shared boundary optics
    /// and the material/terrain defaults.
    pub exterior_override: Option<BoundaryExteriorOverride>,
}

/// Explicit aperture height carried by a [`Window`], paired with its
/// provenance so solver assembly distinguishes parsed overhang geometry from
/// directly configured synthetic heights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowHeight {
    /// Derived from parsed HPXML `<Overhangs>` distances with a positive
    /// depth (`DistanceToBottomOfWindow - DistanceToTopOfWindow`).
    Overhang(f64),
    /// Derived from parsed HPXML `<Overhangs>` distances whose depth is
    /// absent, zero, negative, or invalid. The aperture still feeds natural
    /// ventilation, but OpenStudio-HPXML does not use it for EnergyPlus
    /// window geometry.
    NonPositiveOverhang(f64),
    /// Supplied directly by configuration (for example, a synthetic TOML
    /// window's `height_m`).
    Configured(f64),
}

impl WindowHeight {
    /// Aperture height in metres.
    #[must_use]
    pub const fn metres(self) -> f64 {
        match self {
            Self::Overhang(height_m)
            | Self::NonPositiveOverhang(height_m)
            | Self::Configured(height_m) => height_m,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub id: String,
    pub area_m2: f64,
    pub azimuth_deg: Option<f64>,
    pub u_factor_w_m2_k: Option<f64>,
    pub shgc: Option<f64>,
    /// Interior shading transmittance multiplier applied to SHGC.
    /// Per ANSI/RESNET/ICC 301: `effective_shgc = shgc * interior_shading_fraction`.
    /// A value of 0.70 means 70% of solar passes through (30% blocked).
    pub interior_shading_fraction: f64,
    /// Winter shading coefficient for seasonal SHGC adjustment.
    /// Per ANSI/RESNET/ICC 301: summer/winter shading may differ.
    pub winter_shading_fraction: f64,
    /// Fraction of window area that is operable (0.0-1.0).
    /// Used for natural ventilation flow calculation.
    pub fraction_operable: f64,
    /// Exterior shading transmittance multiplier for summer (0.0-1.0).
    /// 1.0 = unobstructed, 0.0 = fully shaded. Multiplied with interior shading.
    pub exterior_shading_summer: f64,
    /// Exterior shading transmittance multiplier for winter (0.0-1.0).
    pub exterior_shading_winter: f64,
    pub attached_to_wall_id: Option<String>,
    /// The window's explicit aperture height (m) and its provenance.
    /// `None` when the window declares neither `<Overhangs>` distances nor a
    /// configured synthetic height (solver assembly falls back to the
    /// OpenStudio-HPXML 4 ft default). A positive-depth overhang with both
    /// distances absent yields no height and a shading-degraded warning.
    pub height: Option<WindowHeight>,
    /// The window's exterior overhang geometry, when its `<Overhangs>`
    /// declares a positive depth and a usable aperture. `None` when there
    /// is no overhang, the depth is zero (the OS-HPXML "no overhang"
    /// encoding), or the declaration degrades (a missing or invalid depth,
    /// a negative top distance, or no distances at all); every degradation
    /// warns naming the window and the offending field.
    pub overhang: Option<OverhangGeometry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuctLocation {
    InsideConditionedSpace,
    OutsideConditionedSpace,
    /// A location the parser does not classify into the other two. The HPXML
    /// parser fails closed on an unrecognized `<DuctLocation>` rather than
    /// producing this variant; it is retained for callers that build a
    /// [`DuctSystem`] directly.
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuctType {
    Supply,
    Return,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DuctSystem {
    pub id: String,
    /// This duct's assigned share of its `<AirDistribution>`'s dimensionless
    /// leakage fraction. When an `<AirDistribution>` declares several
    /// same-side child `<Ducts>`, the measurement is apportioned across them
    /// by effective duct area, or by `FractionDuctArea` when no sibling
    /// declares an area; a conditioned sibling receives no share (`None`)
    /// when an outside-conditioned sibling exists.
    pub leakage_fraction: Option<f64>,
    /// This duct's assigned share of its `<AirDistribution>`'s CFM25 leakage
    /// (volumetric flow at 25 Pa), apportioned like `leakage_fraction`.
    /// Converted to fraction in `resolve_hvac::compute_duct_config` once
    /// fan airflow is known, because the parser cannot convert without fan flow.
    pub leakage_cfm25: Option<f64>,
    pub insulation_r_value_m2_k_w: Option<f64>,
    /// The duct's effective thermal resistance including air films, from
    /// `<DuctEffectiveRValue>` (converted to SI m^2*K/W). `None` when the
    /// document does not declare one.
    pub effective_r_value_m2_k_w: Option<f64>,
    /// The duct's effective surface area: `<DuctSurfaceArea>` scaled by an
    /// explicit `extension/DuctSurfaceAreaMultiplier`, or the parsed area
    /// bitwise unchanged when the multiplier is absent or `1.0`.
    pub surface_area_m2: Option<f64>,
    pub location: DuctLocation,
    pub duct_type: DuctType,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    /// Canonical, case-sensitive zone identity.
    pub key: ZoneKey,
    /// Physical kind of space the zone models.
    pub kind: SpaceKind,
    /// Whether space conditioning serves the zone.
    pub conditioning: Conditioning,
    /// Optional human-readable name from explicit zone declarations. Legacy
    /// single-zone inputs leave this `None` so their output labels stay
    /// unchanged.
    pub display_name: Option<String>,
    /// Optional explicit residual partition-wall mass area in m2 for this
    /// indoor zone, overriding the auto-generated partition mass distributed
    /// by floor area. A manifest supplies one for every indoor zone or none.
    pub residual_partition_mass_area_m2: Option<f64>,
    /// Optional share of the whole-building outdoor infiltration assigned to
    /// this indoor zone. `None` derives the weight from outdoor-facing
    /// envelope area; a manifest supplies one weight per indoor zone or none.
    pub infiltration_weight: Option<f64>,
    /// Optional constant mechanical ventilation flow assigned to this zone.
    pub ventilation_flow_m3_s: Option<f64>,
    /// Optional stateless schedule column name carrying this zone's mechanical
    /// ventilation flow.
    pub ventilation_schedule_column: Option<String>,
    /// Optional manifest heating setpoint override for this zone.
    pub heating_setpoint_c: Option<f64>,
    /// Optional manifest cooling setpoint override for this zone.
    pub cooling_setpoint_c: Option<f64>,
    pub floor_area_m2: Option<f64>,
    pub volume_m3: Option<f64>,
    /// Height of the space: the attic's gable rise or hip peak, the
    /// foundation or garage height (OS-HPXML `calculate_zone_height`). The one height
    /// the volume and the infiltration model both read.
    pub height_m: Option<f64>,
    /// The HPXML location covering most of the zone's floor
    /// (`"crawlspace - vented"`, `"basement - unconditioned"`, ...).
    pub hpxml_location: Option<String>,
    pub attached_wall_ids: Vec<String>,
    pub duct_systems: Vec<DuctSystem>,
    pub vented: bool,
    pub ventilation_ach: Option<f64>,
    pub ventilation_sla: Option<f64>,
}

impl Zone {
    /// The legacy read-only lookup key for construction tables and interior
    /// still-air films.
    ///
    /// Both conditioned and floating unconditioned indoor spaces share the
    /// interior construction families and still-air films, so every indoor
    /// zone maps to `ZoneType::Conditioned`. Space conditioning behaviour
    /// reads [`Conditioning`] directly, never this derived key.
    #[must_use]
    pub fn derived_zone_type(&self) -> ZoneType {
        match self.kind {
            SpaceKind::Indoor => ZoneType::Conditioned,
            SpaceKind::Attic => ZoneType::Attic,
            SpaceKind::Garage => ZoneType::Garage,
            SpaceKind::Foundation => ZoneType::Foundation,
        }
    }

    /// A boundary endpoint reference to this zone.
    #[must_use]
    pub fn zone_ref(&self) -> ZoneRef {
        ZoneRef::Modelled(self.key.clone())
    }

    /// Whether space conditioning serves this zone.
    #[must_use]
    pub fn is_conditioned(&self) -> bool {
        self.conditioning == Conditioning::Conditioned
    }
}

/// Manual J design-load declarations from an HPXML
/// `<extension><ManualJInputs>` block.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ManualJDesignInputs {
    /// Sensible internal design load in watts.
    pub sensible_w: Option<f64>,
    /// Latent internal design load in watts.
    pub latent_w: Option<f64>,
    /// Design occupant count.
    pub occupants: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Building {
    pub site: Site,
    pub zones: Vec<Zone>,
    pub boundaries: Vec<Boundary>,
    pub windows: Vec<Window>,
    pub skylights: Vec<Window>,
    /// Blower-door result at 50 Pa in ACH (air changes per hour).
    pub infiltration_ach50: Option<f64>,
    /// Blower-door result at 50 Pa in CFM (cubic feet per minute).
    pub infiltration_cfm50: Option<f64>,
    /// Raw leakage at natural pressure (≈ 4 Pa) in ACH, before conversion to 50 Pa
    /// equivalent. Preserved for diagnostics; the converted value is stored in
    /// [`infiltration_ach50`](Self::infiltration_ach50).
    pub infiltration_ach_natural: Option<f64>,
    /// Raw leakage at natural pressure (≈ 4 Pa) in CFM, before conversion to 50 Pa
    /// equivalent. Preserved for diagnostics; the converted value is stored in
    /// [`infiltration_cfm50`](Self::infiltration_cfm50).
    pub infiltration_cfm_natural: Option<f64>,
    /// Effective Leakage Area converted to cm² from sq-in input.
    pub infiltration_ela_cm2: Option<f64>,
    /// Constant infiltration rate in ACH (bypasses AIM-2 wind/stack model).
    /// Used by BESTEST/ASHRAE 140 synthetic cases that specify a fixed ACH.
    pub infiltration_constant_ach: Option<f64>,
    /// The legacy whole-building space-conditioning capacity in watts: the
    /// first primary heating capacity declared under `Systems/HVAC`, or the
    /// first primary cooling capacity when no heating capacity is declared.
    /// It excludes backup capacities and every non-space-conditioning
    /// system, and feeds the dwelling solver's duct-leakage fan-flow estimate
    /// (`solver_builder.rs`). `None` when no space-conditioning capacity is
    /// declared; prefer typed equipment resolution for anything else.
    pub hvac_capacity_w: Option<f64>,
    /// The first effective `SEER2` cooling rating under `Systems/HVAC`, with
    /// a standard `AnnualCoolingEfficiency` taking precedence over a legacy
    /// direct `SEER2` child.
    pub seer2: Option<f64>,
    /// The first effective `HSPF2` heating rating under `Systems/HVAC`, with
    /// a standard `AnnualHeatingEfficiency` taking precedence over a legacy
    /// direct `HSPF2` child.
    pub hspf2: Option<f64>,
    pub water_heater_setpoint_c: Option<f64>,
    /// HVAC thermostat setpoints: 24 hourly values in °C (weekday/weekend).
    pub heating_weekday_setpoints_c: Option<Vec<f64>>,
    pub heating_weekend_setpoints_c: Option<Vec<f64>>,
    pub cooling_weekday_setpoints_c: Option<Vec<f64>>,
    pub cooling_weekend_setpoints_c: Option<Vec<f64>>,
    pub battery_round_trip_efficiency: Option<f64>,
    pub pv_tilt_deg: Option<f64>,
    /// The electric service panels declared under
    /// `BuildingDetails/Systems/ElectricPanels`, in document order. Empty
    /// when the document declares none; a panel's missing
    /// `<MaxCurrentRating>` stays `None` here (never defaulted). The
    /// downstream dwelling electrical service resolution consumes these.
    pub electric_panels: Vec<ElectricPanel>,
    /// `ConditionedBuildingVolume`, or OS-HPXML's default for it.
    pub conditioned_volume_m3: f64,
    /// Average ceiling height in metres: the conditioned volume over the
    /// conditioned floor area, which the parser requires.
    pub ceiling_height_m: f64,
    /// `<InfiltrationHeight>` converted from ft to m.
    pub infiltration_height_m: Option<f64>,
    /// `<NumberofConditionedFloorsAboveGrade>` from `<BuildingConstruction>`;
    /// the parser requires the element.
    pub floors_above_grade: f64,
    /// `<extension><HasFlueOrChimneyInConditionedSpace>` boolean.
    pub has_flue_or_chimney: Option<bool>,
    /// Foundation type name for LUT matching (e.g. "Unfinished Basement", "Crawlspace").
    /// Derived from `<Foundation>/<FoundationType>` per OCHRE hpxml.py:276-286.
    pub foundation_name: Option<String>,
    /// A foundation the HPXML declares conditioned (a finished basement, or
    /// an explicitly conditioned crawlspace) is merged into the conditioned
    /// space per OS-HPXML (geometry.rb `create_or_get_space`, 1704-1716;
    /// hpxml.rb `conditioned_locations`, 12311-12316) and has no thermal
    /// zone of its own. HARES models at most one foundation, matching the
    /// single-foundation read of `foundation_name`.
    pub conditioned_foundation_merged: bool,
    /// A garage the HPXML expresses as conditioned (either through
    /// `<Enclosure><Garages><Garage><GarageType><Conditioned>true</Conditioned>`
    /// or through an enclosure surface naming `garage - conditioned`) merges
    /// into the conditioned space and builds no separate Garage zone of its
    /// own. Downstream garage-only loads read this flag when
    /// [`Building::models_garage`] is `false` so a merged conditioned garage
    /// keeps its load in the conditioned zone instead of dropping it.
    pub conditioned_garage_merged: bool,
    /// Residential facility type from `<BuildingConstruction>/<ResidentialFacilityType>`.
    /// Used for adjusted bedroom count in water heater draw profiles.
    pub residential_facility_type: Option<String>,
    /// The zone air temperature capacitance multiplier, one for every zone,
    /// as OS-HPXML's `ZoneCapacitanceMultiplier:ResearchSpecial`
    /// (simcontrols.rb:27-28): `SoftwareInfo/extension/SimulationControl/
    /// AdvancedResearchFeatures/TemperatureCapacitanceMultiplier`, else 7
    /// (defaults.rb:219-221).
    pub temperature_capacitance_multiplier: f64,
    /// The requested defrost model from
    /// `SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/
    /// DefrostModelType`. `None` when the document declares none; an air-source
    /// heat pump resolves the standard timed reverse-cycle policy. `Advanced`
    /// is parsed so resolution can reject it fail-closed.
    pub defrost_model_type: Option<DefrostModelType>,
    /// HVAC thermostat deadband/hysteresis in °C.
    /// When set, overrides the default 1.0°C hysteresis for IdealHVAC.
    /// BESTEST/ASHRAE 140 requires 0.0 (ideal setpoint tracking).
    pub hvac_deadband_c: Option<f64>,
    /// The first `ClimateandRiskZones/ClimateZoneIECC/ClimateZone`, or, when
    /// the HPXML has none, the zone OS-HPXML derives from the weather
    /// station (`climate_zone::apply_climate_zone_default`).
    pub climate_zone_iecc: Option<String>,
    /// Site soil thermal conductivity [W/(m*K)] from
    /// `<Site><Soil><Conductivity>` (preferred) or
    /// `<Site><extension><GroundConductivity>`, defaulting to
    /// [`hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K`].
    pub soil_conductivity_w_m_k: f64,
    /// Site soil thermal diffusivity [m^2/day] from
    /// `<Site><Soil><extension><Diffusivity>`, defaulting to
    /// [`hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY`].
    pub soil_diffusivity_m2_per_day: f64,
    /// Optional soil volumetric heat capacity override [J/(m^3*K)].
    /// `None` derives the physical `k / alpha` capacity from the site's
    /// conductivity and diffusivity. Set only from an explicit calibration
    /// or assembly override, never from a hidden soil default.
    pub soil_volumetric_heat_capacity_j_m3_k: Option<f64>,
    /// Raw HPXML parse tree retained for downstream consumers that still read
    /// fields which have not been promoted to typed members on `Building`.
    pub details_xml: XmlNode,
    /// `SoftwareInfo/extension/UnavailablePeriods`: the periods whose flagged
    /// steps zero the schedule columns their `unavailable_periods.csv` rows
    /// apply to (`crates/hares-input/src/unavailable_periods.rs`).
    pub unavailable_periods: Vec<crate::unavailable_periods::UnavailablePeriod>,
    /// `SoftwareInfo/extension/ERICalculation/Version`: the ANSI/RESNET/ICC
    /// 301 version the wet appliance equations branch on
    /// (`crates/hares-input/src/hpxml/wet_appliance.rs`), `None` when the HPXML
    /// carries none (OpenStudio-HPXML then uses its latest equations).
    pub eri_calculation_version: Option<String>,
    /// The schedule column carrying the mechanical ventilation fan's
    /// per-step flow, in m³/s: the column's position in the schedule's own
    /// column list. The synthetic builder's emission: the fixture's
    /// `[ventilation] flow_schedule_m3_s` is expanded to per-step values
    /// there and the column's index lands on the building, and the thermal
    /// solver's configuration reads the flow from the schedule's payload at
    /// that index every step. `None` (the HPXML document path's state, and
    /// the state when a fixture declares no fan schedule) leaves the
    /// ventilation flow with its equipment-spec constants.
    pub ventilation_flow_schedule_col: Option<usize>,
    /// The fan schedule's distinct non-zero flow values [m³/s], sorted, the
    /// set the thermal solver's discretized flow variants are built from.
    /// Empty on the HPXML document path and when the fixture's schedule
    /// carries no non-zero rate.
    pub ventilation_flow_schedule_values: Vec<f64>,
    /// How the synthetic `[ventilation]` table's fan flow combines with
    /// infiltration and natural ventilation: `Quadrature` when the table omits
    /// the key (and on the HPXML document path), `Additive` when the fixture
    /// declares ASHRAE 140 Section 7.2.2.1.5's additive night ventilation.
    pub ventilation_flow_schedule_combination: ScheduledVentilationCombination,
    /// Warnings raised while parsing and validating the input, including
    /// schema and domain-validation notices, carried to the run instead of
    /// living only as `tracing` lines.
    pub parse_warnings: Vec<Warning>,
    /// Inter-zone doorway buoyancy connections declared by an input manifest.
    pub doorways: Vec<Doorway>,
    /// Per-zone Manual J design internal gains aggregated from declared
    /// spaces' `<extension><ManualJInputs>`, keyed by zone.
    pub space_manual_j_inputs: Vec<(ZoneKey, ManualJDesignInputs)>,
    /// Whole-building Manual J design inputs from
    /// `<BuildingSummary>/<extension>/<HVACSizingControl>/<ManualJInputs>`.
    pub building_manual_j_inputs: ManualJDesignInputs,
    /// Explicit per-zone occupancy shares declared by an input manifest.
    pub occupancy_bindings: Vec<crate::zone_manifest::ManifestOccupancy>,
    /// Whether a canonical `ZoneManifest` has been overlaid on this building.
    pub has_zone_manifest: bool,
}

fn zone_ref_estimated_bytes(reference: &ZoneRef) -> usize {
    use crate::memory::string_bytes;
    match reference {
        ZoneRef::Modelled(key) => string_bytes(&key.0),
        ZoneRef::Other(raw) => string_bytes(raw),
        ZoneRef::Outdoor | ZoneRef::Ground | ZoneRef::Adiabatic => 0,
    }
}

fn boundary_type_estimated_bytes(boundary_type: &BoundaryType) -> usize {
    use crate::memory::string_bytes;
    match boundary_type {
        BoundaryType::Other(raw) => string_bytes(raw),
        _ => 0,
    }
}

fn window_estimated_bytes(window: &Window) -> usize {
    use crate::memory::{add, option_string_bytes, string_bytes};
    let mut bytes = std::mem::size_of::<Window>();
    bytes = add(bytes, string_bytes(&window.id));
    bytes = add(bytes, option_string_bytes(&window.attached_to_wall_id));
    bytes
}

fn boundary_estimated_bytes(boundary: &Boundary) -> usize {
    use crate::memory::{add, option_string_bytes, string_bytes, vec_bytes};
    let mut bytes = std::mem::size_of::<Boundary>();
    bytes = add(bytes, string_bytes(&boundary.id));
    bytes = add(
        bytes,
        boundary_type_estimated_bytes(&boundary.boundary_type),
    );
    bytes = add(bytes, vec_bytes(&boundary.r_value_layers_m2_k_w));
    bytes = add(bytes, zone_ref_estimated_bytes(&boundary.interior));
    bytes = add(bytes, zone_ref_estimated_bytes(&boundary.exterior));
    bytes = add(bytes, vec_bytes(&boundary.material_layers));
    bytes = add(bytes, option_string_bytes(&boundary.construction_type));
    bytes = add(bytes, option_string_bytes(&boundary.finish_type));
    bytes = add(bytes, option_string_bytes(&boundary.insulation_details));
    bytes = add(bytes, option_string_bytes(&boundary.lut_boundary_name));
    if let Some(spec) = &boundary.slab_spec {
        bytes = add(bytes, std::mem::size_of::<SlabThermalSpec>());
        bytes = add(bytes, option_string_bytes(&spec.connected_space));
    }
    if let Some(spec) = &boundary.foundation_wall_spec {
        bytes = add(bytes, std::mem::size_of::<FoundationWallThermalSpec>());
        bytes = add(bytes, option_string_bytes(&spec.connected_space));
        bytes = add(bytes, vec_bytes(&spec.layers));
    }
    bytes
}

fn zone_estimated_bytes(zone: &Zone) -> usize {
    use crate::memory::{add, option_string_bytes, string_bytes, vec_bytes};
    let mut bytes = std::mem::size_of::<Zone>();
    bytes = add(bytes, string_bytes(&zone.key.0));
    bytes = add(bytes, option_string_bytes(&zone.display_name));
    bytes = add(
        bytes,
        option_string_bytes(&zone.ventilation_schedule_column),
    );
    bytes = add(bytes, option_string_bytes(&zone.hpxml_location));
    bytes = add(bytes, vec_bytes(&zone.attached_wall_ids));
    for id in &zone.attached_wall_ids {
        bytes = add(bytes, string_bytes(id));
    }
    bytes = add(bytes, vec_bytes(&zone.duct_systems));
    for duct in &zone.duct_systems {
        bytes = add(bytes, std::mem::size_of::<DuctSystem>());
        bytes = add(bytes, string_bytes(&duct.id));
        if let DuctLocation::Other(raw) = &duct.location {
            bytes = add(bytes, string_bytes(raw));
        }
    }
    bytes
}

fn xml_node_estimated_bytes(node: &XmlNode) -> usize {
    use crate::memory::{add, hash_map_bytes, string_bytes, vec_bytes};
    let mut bytes = std::mem::size_of::<XmlNode>();
    bytes = add(bytes, string_bytes(&node.name));
    bytes = add(bytes, string_bytes(&node.text));
    bytes = add(bytes, hash_map_bytes(&node.attrs));
    for (key, value) in &node.attrs {
        bytes = add(bytes, string_bytes(key));
        bytes = add(bytes, string_bytes(value));
    }
    bytes = add(bytes, vec_bytes(&node.children));
    for child in &node.children {
        bytes = add(bytes, xml_node_estimated_bytes(child));
    }
    bytes
}

impl Building {
    /// A conservative estimate of every byte this parsed building retains:
    /// its struct, typed collections and strings, and the retained raw XML
    /// tree. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{
            add, option_string_bytes, shared_string_bytes, string_bytes, vec_bytes,
        };
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, vec_bytes(&self.zones));
        for zone in &self.zones {
            bytes = add(bytes, zone_estimated_bytes(zone));
        }
        bytes = add(bytes, vec_bytes(&self.boundaries));
        for boundary in &self.boundaries {
            bytes = add(bytes, boundary_estimated_bytes(boundary));
        }
        bytes = add(bytes, vec_bytes(&self.windows));
        for window in &self.windows {
            bytes = add(bytes, window_estimated_bytes(window));
        }
        bytes = add(bytes, vec_bytes(&self.skylights));
        for window in &self.skylights {
            bytes = add(bytes, window_estimated_bytes(window));
        }
        for values in [
            &self.heating_weekday_setpoints_c,
            &self.heating_weekend_setpoints_c,
            &self.cooling_weekday_setpoints_c,
            &self.cooling_weekend_setpoints_c,
        ]
        .into_iter()
        .flatten()
        {
            bytes = add(bytes, vec_bytes(values));
        }
        bytes = add(bytes, option_string_bytes(&self.foundation_name));
        bytes = add(bytes, option_string_bytes(&self.residential_facility_type));
        bytes = add(bytes, option_string_bytes(&self.climate_zone_iecc));
        bytes = add(bytes, vec_bytes(&self.electric_panels));
        for panel in &self.electric_panels {
            bytes = add(bytes, std::mem::size_of::<ElectricPanel>());
            bytes = add(bytes, option_string_bytes(&panel.system_id));
        }
        bytes = add(bytes, xml_node_estimated_bytes(&self.details_xml));
        bytes = add(bytes, vec_bytes(&self.unavailable_periods));
        bytes = add(bytes, option_string_bytes(&self.eri_calculation_version));
        bytes = add(bytes, vec_bytes(&self.ventilation_flow_schedule_values));
        bytes = add(bytes, vec_bytes(&self.parse_warnings));
        for warning in &self.parse_warnings {
            bytes = add(bytes, std::mem::size_of::<Warning>());
            bytes = add(bytes, string_bytes(&warning.message));
            bytes = add(bytes, shared_string_bytes(&warning.source));
        }
        bytes = add(bytes, vec_bytes(&self.doorways));
        for doorway in &self.doorways {
            bytes = add(bytes, std::mem::size_of::<Doorway>());
            bytes = add(bytes, string_bytes(&doorway.connection_id));
            bytes = add(bytes, string_bytes(&doorway.zone_a.0));
            bytes = add(bytes, string_bytes(&doorway.zone_b.0));
            match &doorway.opening {
                DoorwayOpening::ScheduleColumn(column) => {
                    bytes = add(bytes, string_bytes(column));
                }
                DoorwayOpening::ScheduleConfig(source) => {
                    bytes = add(
                        bytes,
                        std::mem::size_of::<hares_types::ScheduleSourceConfig>(),
                    );
                    bytes = add(bytes, crate::memory::schedule_source_heap_bytes(source));
                }
                DoorwayOpening::Constant(_) => {}
            }
        }
        bytes = add(bytes, vec_bytes(&self.space_manual_j_inputs));
        for (key, _) in &self.space_manual_j_inputs {
            bytes = add(bytes, string_bytes(&key.0));
        }
        bytes = add(bytes, vec_bytes(&self.occupancy_bindings));
        for binding in &self.occupancy_bindings {
            bytes = add(
                bytes,
                std::mem::size_of::<crate::zone_manifest::ManifestOccupancy>(),
            );
            bytes = add(bytes, string_bytes(&binding.zone_key.0));
            bytes = add(bytes, option_string_bytes(&binding.schedule_column));
        }
        bytes
    }
}

/// A legacy lookup asked for the unique conditioned zone of a building that
/// declares several. Multi-zone inputs must bind each consumer explicitly
/// rather than resolving the role to whichever zone comes first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the building declares {count} conditioned zones; the unique conditioned-zone role is ambiguous"
)]
pub struct MultipleConditionedZones {
    pub count: usize,
}

/// Normalize one conditioned indoor zone plus any legacy attic, garage, and
/// foundation zones back to the legacy `"conditioned"` key. Returns whether
/// normalization applied.
fn normalize_single_zone_parts(zones: &mut [Zone], boundaries: &mut [Boundary]) -> bool {
    if is_multi_zone_parts(zones, boundaries) {
        return false;
    }
    let indoor_keys: Vec<ZoneKey> = zones
        .iter()
        .filter(|zone| zone.kind == SpaceKind::Indoor)
        .map(|zone| zone.key.clone())
        .collect();
    if indoor_keys.len() != 1 {
        return false;
    }
    let old_key = indoor_keys[0].clone();
    let legacy_key = ZoneKey::from(LEGACY_CONDITIONED_ZONE_KEY);
    if old_key != legacy_key {
        for boundary in boundaries.iter_mut() {
            if let ZoneRef::Modelled(key) = &mut boundary.interior
                && *key == old_key
            {
                *key = legacy_key.clone();
            }
            if let ZoneRef::Modelled(key) = &mut boundary.exterior
                && *key == old_key
            {
                *key = legacy_key.clone();
            }
        }
    }
    if let Some(zone) = zones.iter_mut().find(|zone| zone.kind == SpaceKind::Indoor) {
        zone.key = legacy_key;
        zone.display_name = None;
        if zone.infiltration_weight == Some(1.0) {
            zone.infiltration_weight = None;
        }
    }
    zones.sort_by(|a, b| {
        zone_sort_key(a)
            .cmp(&zone_sort_key(b))
            .then_with(|| a.key.cmp(&b.key))
    });
    true
}

impl Building {
    /// The modelled zone with the canonical `key`, if any.
    #[must_use]
    pub fn zone_by_key(&self, key: &ZoneKey) -> Option<&Zone> {
        self.zones.iter().find(|zone| zone.key == *key)
    }

    /// The index of the modelled zone with `key` in [`Building::zones`], if
    /// any.
    #[must_use]
    pub fn zone_index_by_key(&self, key: &ZoneKey) -> Option<usize> {
        self.zones.iter().position(|zone| zone.key == *key)
    }

    /// Whether the building needs the multi-zone solver path.
    ///
    /// True when more than one indoor zone is declared, when any indoor zone
    /// floats unconditioned, when any boundary connects two distinct modelled
    /// indoor zones, or when any doorway connection is configured. A legacy
    /// single-zone building (with or without unconditioned attic, garage, or
    /// foundation zones and no doorway) is not multi-zone.
    #[must_use]
    pub fn is_multi_zone(&self) -> bool {
        is_multi_zone_parts(&self.zones, &self.boundaries) || !self.doorways.is_empty()
    }

    /// Normalize a validated equivalent one-zone declaration back to the
    /// legacy single-zone identity: one conditioned indoor zone becomes the
    /// canonical `"conditioned"` zone, carrying the legacy label and no
    /// display-name override. Multi-zone, floating-zone, and doorway inputs
    /// keep their declared identities untouched. Returns the replaced indoor
    /// zone key when normalization applied.
    pub fn normalize_single_zone_identity(&mut self) -> Option<ZoneKey> {
        if !self.doorways.is_empty() {
            return None;
        }
        let old_key = self
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor)
            .map(|zone| zone.key.clone());
        if !normalize_single_zone_parts(&mut self.zones, &mut self.boundaries) {
            return None;
        }
        let legacy = ZoneKey::from(LEGACY_CONDITIONED_ZONE_KEY);
        for binding in &mut self.occupancy_bindings {
            if binding.zone_key == legacy || Some(&binding.zone_key) == old_key.as_ref() {
                binding.zone_key = legacy.clone();
            }
        }
        for (key, _) in &mut self.space_manual_j_inputs {
            // Native one-zone HPXML is normalized before `Building` is
            // assembled, so `old_key` may already be the legacy key while
            // these inputs still carry the declared zone's original key.
            // Normalization guarantees one conditioned zone owns every
            // per-space Manual J entry.
            *key = legacy.clone();
        }
        if self.occupancy_bindings.len() == 1 {
            let binding = &self.occupancy_bindings[0];
            let default_column = matches!(
                binding.schedule_column.as_deref(),
                None | Some("occupants") | Some("occupancy")
            );
            if binding.zone_key == legacy
                && (binding.share - 1.0).abs() <= crate::zone_manifest::OCCUPANCY_SHARE_TOLERANCE
                && default_column
            {
                self.occupancy_bindings.clear();
            }
        }
        old_key.or(Some(legacy))
    }

    /// Index into `zones` of the building's conditioned zone (its 1-indexed
    /// `ZoneId` is the index plus one); `None` when there is none.
    pub fn conditioned_zone_index(&self) -> Result<Option<usize>, MultipleConditionedZones> {
        let mut conditioned = self
            .zones
            .iter()
            .enumerate()
            .filter(|(_, zone)| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
            .map(|(idx, _)| idx);
        match (conditioned.next(), conditioned.count()) {
            (first, 0) => Ok(first),
            (_, others) => Err(MultipleConditionedZones { count: others + 1 }),
        }
    }

    /// Whether the building resolves at least one separate Garage zone.
    /// A conditioned garage instead merges into the conditioned zone
    /// (recorded on [`Building::conditioned_garage_merged`]), so consumers
    /// of garage-only equipment must check both rather than treating `false`
    /// as proof that the building has no garage.
    pub fn models_garage(&self) -> bool {
        self.zones.iter().any(|z| z.kind == SpaceKind::Garage)
    }

    /// The fenestration record a boundary resolves to, by its boundary type
    /// and id: a `Window` boundary reads `windows`, a `Skylight` reads
    /// `skylights`, and any other boundary type has no fenestration record.
    ///
    /// Windows and skylights share the [`Window`] record (both extend
    /// HPXML's `WindowInfo` group), so a join that scans both lists by id
    /// alone can pair a boundary with the wrong record when the two lists
    /// carry the same id. Dispatching on the boundary type first keeps the
    /// join exact.
    #[must_use]
    pub fn fenestration(&self, boundary_type: &BoundaryType, id: &str) -> Option<&Window> {
        let records = match boundary_type {
            BoundaryType::Window => &self.windows,
            BoundaryType::Skylight => &self.skylights,
            BoundaryType::Wall
            | BoundaryType::Roof
            | BoundaryType::Floor
            | BoundaryType::Door
            | BoundaryType::FoundationWall
            | BoundaryType::RimJoist
            | BoundaryType::Slab
            | BoundaryType::Other(_) => return None,
        };
        records.iter().find(|window| window.id == id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct XmlNode {
    pub name: String,
    pub attrs: HashMap<String, String>,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    pub(crate) fn child(
        &self,
        element: &'static super::elements::HpxmlElement,
    ) -> Option<&XmlNode> {
        #[cfg(test)]
        super::elements::read_recorder::record(element.name);
        self.children.iter().find(|n| n.name == element.name)
    }

    pub(crate) fn children_named<'a>(
        &'a self,
        element: &'static super::elements::HpxmlElement,
    ) -> impl Iterator<Item = &'a XmlNode> {
        #[cfg(test)]
        super::elements::read_recorder::record(element.name);
        self.children.iter().filter(move |n| n.name == element.name)
    }

    pub(super) fn descendants<'a>(
        &'a self,
        element: &'static super::elements::HpxmlElement,
        out: &mut Vec<&'a XmlNode>,
    ) {
        #[cfg(test)]
        super::elements::read_recorder::record(element.name);
        if self.name == element.name {
            out.push(self);
        }
        for child in &self.children {
            child.descendants(element, out);
        }
    }

    pub(crate) fn first_descendant<'a>(
        &'a self,
        element: &'static super::elements::HpxmlElement,
    ) -> Option<&'a XmlNode> {
        #[cfg(test)]
        super::elements::read_recorder::record(element.name);
        if self.name == element.name {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.first_descendant(element) {
                return Some(found);
            }
        }
        None
    }

    pub(crate) fn path<'a>(
        &'a self,
        path: &[&'static super::elements::HpxmlElement],
    ) -> Option<&'a XmlNode> {
        let mut cur = self;
        for segment in path {
            cur = cur.child(segment)?;
        }
        Some(cur)
    }

    /// The choice dispatch's gate: the declared choice element naming
    /// this node, from the choices the dispatch reads. The choices are
    /// the table's statics, so the parser cannot branch on an element
    /// it has not declared, and the read is recorded like the other
    /// accessors' reads.
    pub(crate) fn declared_choice(
        &self,
        choices: &[&'static super::elements::HpxmlElement],
    ) -> Option<&'static super::elements::HpxmlElement> {
        let element = choices
            .iter()
            .copied()
            .find(|element| self.name == element.name)?;
        #[cfg(test)]
        super::elements::read_recorder::record(element.name);
        Some(element)
    }

    /// The element's text parsed as a finite `f64`.
    ///
    /// A present but empty, non-numeric, or non-finite leaf is an error
    /// naming the element and its raw text, so a malformed numeric element
    /// never reads as absent.
    pub(crate) fn text_as_f64(&self) -> Result<f64, HpxmlError> {
        parse_trimmed_f64(&self.text).ok_or_else(|| malformed_numeric_error(self))
    }
}

/// The `Parse` error a present numeric element with unusable text produces:
/// it names the element and the raw text received.
fn malformed_numeric_error(node: &XmlNode) -> HpxmlError {
    HpxmlError::Parse(
        format!(
            "element <{}> has malformed, empty, or non-finite numeric text '{}'",
            node.name,
            node.text.trim()
        )
        .into(),
    )
}

fn byte_to_line_col(input: &str, offset: usize) -> (usize, usize) {
    // The reader's buffer position can land inside a multi-byte character (a
    // malformed document, or the UTF-8 BOM's three bytes), and slicing there
    // would panic. The line/column are diagnostics, so clamp the offset to the
    // nearest preceding char boundary; the byte offset itself is reported
    // unchanged.
    let mut offset = offset.min(input.len());
    while !input.is_char_boundary(offset) {
        offset -= 1;
    }
    let prefix = &input[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix.rfind('\n').map_or(offset + 1, |i| offset - i);
    (line, col)
}

/// Parse one start (or empty) tag's attributes into the node's map.
///
/// An attribute the reader rejects (a missing quote, a duplicated name) or a
/// value it cannot unescape (an undefined entity) fails the parse naming the
/// element, the attribute and the byte position. Nothing is dropped: the
/// rejected attribute previously vanished from the map and the unescape
/// failure became the empty string, and the element parsed as if the
/// attribute were absent or empty.
fn parse_attributes(
    xml: &str,
    tag: &BytesStart<'_>,
    position: usize,
) -> Result<HashMap<String, String>, HpxmlError> {
    let element = normalize_name(tag.name().as_ref());
    let mut attrs = HashMap::new();
    for attr in tag.attributes() {
        let attr = match attr {
            Ok(attr) => attr,
            Err(err) => {
                // The reader reports a duplicated name by the name's offset
                // into the tag content, so the name is recoverable; the other
                // rejections (a missing `=` or quote) give no name.
                let attribute = match &err {
                    AttrError::Duplicated(offset, _) => duplicated_attribute_name(tag, *offset),
                    _ => None,
                };
                let detail = attribute
                    .map(|name| format!("attribute `{name}`: {err}"))
                    .unwrap_or_else(|| format!("attribute: {err}"));
                let (line, column) = byte_to_line_col(xml, position);
                return Err(HpxmlError::Parse(ParseError {
                    message: format!("element <{element}> has a malformed {detail}"),
                    byte_offset: position,
                    line,
                    column,
                    element_name: Some(element.clone()),
                }));
            }
        };
        let key = normalize_name(attr.key.as_ref());
        let value = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|err| {
                let (line, column) = byte_to_line_col(xml, position);
                HpxmlError::Parse(ParseError {
                    message: format!(
                        "element <{element}> has an attribute `{key}` whose value \
                         cannot be unescaped: {err}"
                    ),
                    byte_offset: position,
                    line,
                    column,
                    element_name: Some(element.clone()),
                })
            })?;
        attrs.insert(key, value.into_owned());
    }
    Ok(attrs)
}

/// Recover a duplicated attribute's name from the tag's raw attributes. The
/// reader reports the name's start offset relative to the tag content, which
/// begins with the tag's own name; the name ends at the next whitespace or
/// `=`.
fn duplicated_attribute_name(tag: &BytesStart<'_>, offset: usize) -> Option<String> {
    let raw = tag.attributes_raw();
    let start = offset.checked_sub(tag.name().as_ref().len())?;
    let rest = raw.get(start..)?;
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

/// The maximum element nesting the parser builds. The HPXML schema's
/// realistic depth is around ten; 64 is that with generous headroom. A
/// document nested past the cap is refused with a typed error instead of
/// building a tree whose recursive drop (and any recursive consumer)
/// overflows the thread stack and aborts the process.
const MAX_ELEMENT_DEPTH: usize = 64;

/// The maximum conditioned storeys above grade the parser accepts. The count
/// is external input and drives per-storey expansion: the natural-ventilation
/// builder turns every operable window into one AFN aperture per storey band
/// (`ceil(floors_above_grade)` bands), so an unbounded value would let a
/// malformed document expand into an unbounded number of apertures, or loop
/// for effectively forever on a value large enough to saturate the float to
/// `usize` cast. Ten is far beyond any dwelling the residential scope
/// declares; a larger value is refused with a typed error rather than clamped.
const MAX_CONDITIONED_FLOORS_ABOVE_GRADE: f64 = 10.0;

pub fn parse_xml_document(xml: &str) -> Result<XmlNode, HpxmlError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(tag)) => {
                let name = normalize_name(tag.name().as_ref());
                let attrs = parse_attributes(xml, &tag, reader.buffer_position() as usize)?;
                if stack.len() >= MAX_ELEMENT_DEPTH {
                    let pos = reader.buffer_position() as usize;
                    let (line, col) = byte_to_line_col(xml, pos);
                    return Err(HpxmlError::Parse(ParseError {
                        message: format!(
                            "element nesting exceeds the parser's depth cap of \
                             {MAX_ELEMENT_DEPTH} at <{name}>"
                        ),
                        byte_offset: pos,
                        line,
                        column: col,
                        element_name: Some(name.clone()),
                    }));
                }
                stack.push(XmlNode {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Ok(Event::Empty(tag)) => {
                let name = normalize_name(tag.name().as_ref());
                let attrs = parse_attributes(xml, &tag, reader.buffer_position() as usize)?;
                let node = XmlNode {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(text)) => {
                let value = text.xml_content(XmlVersion::Implicit1_0);
                if let Some(node) = stack.last_mut()
                    && !value.trim().is_empty()
                {
                    if !node.text.is_empty() {
                        node.text.push(' ');
                    }
                    node.text.push_str(value.trim());
                }
            }
            Ok(Event::End(_)) => {
                let node = stack.pop().ok_or_else(|| {
                    let pos = reader.buffer_position() as usize;
                    let (line, col) = byte_to_line_col(xml, pos);
                    HpxmlError::Parse(ParseError {
                        message: "malformed XML: end tag without start tag".to_string(),
                        byte_offset: pos,
                        line,
                        column: col,
                        element_name: None,
                    })
                })?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                let pos = reader.error_position() as usize;
                let (line, col) = byte_to_line_col(xml, pos);
                let element_name = stack.last().map(|n| n.name.clone());
                return Err(HpxmlError::Parse(ParseError {
                    message: format!("{err}"),
                    byte_offset: pos,
                    line,
                    column: col,
                    element_name,
                }));
            }
        }
        buf.clear();
    }

    root.ok_or_else(|| {
        HpxmlError::Parse(ParseError {
            message: "empty XML document".to_string(),
            byte_offset: 0,
            line: 0,
            column: 0,
            element_name: None,
        })
    })
}

pub fn parse_building(xml: &str) -> Result<Building, HpxmlError> {
    let root = parse_xml_document(xml)?;
    super::reject_declared_elements(&root)?;
    parse_building_from_node(&root)
}

/// Extracts one HPXML document's `Building/BuildingDetails/BuildingSummary/Site`:
/// the elevation, the site type, the shielding, the latitude, the longitude,
/// the `TimeZone/UTCOffset` (canonical at `Building/Site/TimeZone`, with the
/// BuildingSummary copy as fallback), and the daylight saving declaration
/// (`DSTObserved` and its explicit window dates), with the document-level
/// fallbacks the element's fields read. `parse_building_from_node` runs it as
/// part of the building parse, and `read_site` runs it alone, so both read the
/// site the same way.
fn extract_site(root: &XmlNode) -> Result<Site, HpxmlError> {
    let details = root
        .path(&[&BUILDING, &BUILDING_DETAILS])
        .ok_or_else(|| HpxmlError::Parse("missing Building/BuildingDetails".into()))?;

    let summary = details
        .child(&BUILDING_SUMMARY)
        .ok_or_else(|| HpxmlError::Parse("missing BuildingSummary".into()))?;

    let site_node = summary
        .child(&SITE)
        .ok_or_else(|| HpxmlError::Parse("missing BuildingSummary/Site".into()))?;

    let elevation_primary = parse_value_with_units(site_node.child(&ELEVATION), ValueKind::Length)?;
    let elevation_fallback1 = parse_value_with_units(
        root.path(&[&BUILDING, &SITE, &ELEVATION]),
        ValueKind::Length,
    )?;
    let elevation_fallback2 =
        parse_value_with_units(root.first_descendant(&ALTITUDE), ValueKind::Length)?;
    let elevation_path = if elevation_primary.is_some() || elevation_fallback1.is_some() {
        "Building/Site/Elevation"
    } else {
        "Building/Site/Altitude"
    };
    let elevation_m = elevation_primary
        .or(elevation_fallback1)
        .or(elevation_fallback2);
    if let Some(elev) = elevation_m
        && !crate::site_location::is_valid_elevation_m(elev)
    {
        return Err(HpxmlError::InvalidField {
            path: elevation_path,
            system_kind: "Site",
            system_id: "site".to_string(),
            value_received: elev.to_string(),
            reason: format!(
                "must be finite and within [{}, {}] m",
                crate::site_location::ELEVATION_MIN_M,
                crate::site_location::ELEVATION_MAX_M
            )
            .into(),
        });
    }
    let site_type = match site_node.child(&SITE_TYPE) {
        Some(node) => Some(parse_site_type(&node.text)?),
        None => None,
    };
    // HPXML.xsd spells the element ShieldingofHome.
    let shielding_of_home = match site_node.child(&SHIELDINGOF_HOME) {
        Some(node) => Some(parse_shielding_of_home(&node.text)?),
        None => None,
    };
    let latitude_primary = root
        .path(&[&BUILDING, &SITE, &LATITUDE])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let latitude_fallback = find_descendant_f64(root, &LATITUDE, ValueKind::Raw)?;
    let latitude_deg = latitude_primary.or(latitude_fallback);
    let longitude_primary = root
        .path(&[&BUILDING, &SITE, &LONGITUDE])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let longitude_fallback = find_descendant_f64(root, &LONGITUDE, ValueKind::Raw)?;
    let longitude_deg = longitude_primary.or(longitude_fallback);
    for (value, is_valid, path, low, high) in [
        (
            latitude_deg,
            crate::site_location::is_valid_latitude_deg as fn(f64) -> bool,
            "Building/Site/Latitude",
            crate::site_location::LATITUDE_MIN_DEG,
            crate::site_location::LATITUDE_MAX_DEG,
        ),
        (
            longitude_deg,
            crate::site_location::is_valid_longitude_deg as fn(f64) -> bool,
            "Building/Site/Longitude",
            crate::site_location::LONGITUDE_MIN_DEG,
            crate::site_location::LONGITUDE_MAX_DEG,
        ),
    ] {
        if let Some(coordinate) = value
            && !is_valid(coordinate)
        {
            return Err(HpxmlError::InvalidField {
                path,
                system_kind: "Site",
                system_id: "site".to_string(),
                value_received: coordinate.to_string(),
                reason: format!("must be finite and within [{low}, {high}] degrees").into(),
            });
        }
    }

    // HPXML Building/Site/TimeZone is the canonical location (ResStock and
    // OpenStudio-HPXML place it as a direct child of Building/Site); the
    // BuildingSummary/Site/TimeZone copy is the fallback for older synthetic
    // documents. Both carry the standard-time UTCOffset and the DST
    // declaration.
    let tz_node = root
        .path(&[&BUILDING, &SITE, &TIME_ZONE])
        .or_else(|| site_node.child(&TIME_ZONE));
    let utc_offset_primary = tz_node
        .and_then(|tz| tz.child(&UTC_OFFSET))
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let utc_offset_fallback = find_descendant_f64(root, &UTC_OFFSET, ValueKind::Raw)?;
    let utc_offset_h = utc_offset_primary.or(utc_offset_fallback);
    if let Some(offset_h) = utc_offset_h
        && !crate::site_location::is_valid_utc_offset_h(offset_h)
    {
        return Err(HpxmlError::InvalidField {
            path: "Building/Site/TimeZone/UTCOffset",
            system_kind: "Site",
            system_id: "site".to_string(),
            value_received: offset_h.to_string(),
            reason: format!(
                "must be finite and within [{}, {}] hours",
                crate::site_location::UTC_OFFSET_MIN_H,
                crate::site_location::UTC_OFFSET_MAX_H
            )
            .into(),
        });
    }

    // <DSTObserved> is a direct child of TimeZone; the explicit window dates
    // live under its <extension>. A malformed boolean fails the parse.
    let dst_observed = tz_node
        .and_then(|tz| tz.child(&DST_OBSERVED))
        .map(|n| xs_boolean(n, "Building/Site/TimeZone/DSTObserved", "Site", "site"))
        .transpose()?;
    let dst_window = match dst_observed {
        Some(true) => parse_dst_window(tz_node)?,
        _ => None,
    };

    Ok(Site {
        elevation_m,
        site_type,
        shielding_of_home,
        latitude_deg,
        longitude_deg,
        utc_offset_h,
        dst_observed,
        dst_window,
    })
}

/// The explicit daylight saving window under a `<TimeZone>`'s `<extension>`,
/// or `None` when no date is declared.
///
/// When `<DSTObserved>` is true, the four `DST{Begin,End}{Month,DayOfMonth}`
/// dates must be declared together and form a valid non-leap calendar window;
/// a partial or invalid set fails the parse (matching the HPXML validator's
/// all-or-nothing rule). A declared date that is not a whole number fails the
/// parse naming the element and value.
fn parse_dst_window(tz_node: Option<&XmlNode>) -> Result<Option<DstWindow>, HpxmlError> {
    let extension = tz_node.and_then(|tz| tz.child(&EXTENSION));
    let read = |element: &'static HpxmlElement| -> Result<Option<u8>, HpxmlError> {
        extension
            .and_then(|ext| ext.child(element))
            .map(|node| {
                node.text.trim().parse::<u8>().map_err(|_| {
                    HpxmlError::Parse(ParseError::from(format!(
                        "element <{}> must be a whole number, got '{}'",
                        element.name,
                        node.text.trim()
                    )))
                })
            })
            .transpose()
    };
    let begin_month = read(&DST_BEGIN_MONTH)?;
    let begin_day = read(&DST_BEGIN_DAY_OF_MONTH)?;
    let end_month = read(&DST_END_MONTH)?;
    let end_day = read(&DST_END_DAY_OF_MONTH)?;
    match (begin_month, begin_day, end_month, end_day) {
        (None, None, None, None) => Ok(None),
        (Some(bm), Some(bd), Some(em), Some(ed)) => {
            DstWindow::new(bm, bd, em, ed).map(Some).map_err(|reason| {
                HpxmlError::Parse(ParseError::from(format!(
                    "Building/Site/TimeZone/extension declares an invalid daylight saving window: \
                     {reason}"
                )))
            })
        }
        (bm, bd, em, ed) => {
            let missing: Vec<&str> = [
                (bm, DST_BEGIN_MONTH.name),
                (bd, DST_BEGIN_DAY_OF_MONTH.name),
                (em, DST_END_MONTH.name),
                (ed, DST_END_DAY_OF_MONTH.name),
            ]
            .into_iter()
            .filter_map(|(value, name)| value.is_none().then_some(name))
            .collect();
            Err(HpxmlError::Parse(ParseError::from(format!(
                "Building/Site/TimeZone/extension declares a partial daylight saving window: \
                 missing {}",
                missing.join(", ")
            ))))
        }
    }
}

/// Reads one HPXML document's `Site` alone: the elevation, the latitude,
/// the longitude, the `TimeZone/UTCOffset`, and the daylight saving
/// declaration the site-location resolution and the daylight saving rule
/// read, with no `Building` built. The fleet's alignment pre-pass reads a
/// home's site through [`read_site_input`](crate::read_site_input), which
/// shares this extraction from either a path or in-memory content.
pub fn read_site(path: &Path) -> Result<Site, HpxmlError> {
    let xml = fs::read_to_string(path).map_err(|source| HpxmlError::Io {
        path: path.display().to_string(),
        source,
    })?;
    read_site_str(&xml)
}

/// [`read_site`] from the document's own text: the content twin, for an
/// in-memory HPXML input.
pub fn read_site_str(xml: &str) -> Result<Site, HpxmlError> {
    let root = parse_xml_document(xml)?;
    extract_site(&root)
}

/// Parse the building-level `<HVACSizingControl>/<ManualJInputs>` block.
fn parse_building_manual_j_inputs(summary: &XmlNode) -> Result<ManualJDesignInputs, HpxmlError> {
    let Some(manual_j) = summary.path(&[&EXTENSION, &HVACSIZING_CONTROL, &MANUAL_J_INPUTS]) else {
        return Ok(ManualJDesignInputs::default());
    };
    let sensible_w =
        parse_value_with_units(manual_j.child(&INTERNAL_LOADS_SENSIBLE), ValueKind::Power)?;
    let latent_w =
        parse_value_with_units(manual_j.child(&INTERNAL_LOADS_LATENT), ValueKind::Power)?;
    let occupants = parse_value_with_units(manual_j.child(&NUMBEROF_OCCUPANTS), ValueKind::Raw)?;
    for (field, value) in [
        ("InternalLoadsSensible", sensible_w),
        ("InternalLoadsLatent", latent_w),
        ("NumberofOccupants", occupants),
    ] {
        if let Some(value) = value
            && (!value.is_finite() || value < 0.0)
        {
            return Err(HpxmlError::InvalidField {
                path: "BuildingDetails/BuildingSummary/extension/HVACSizingControl/ManualJInputs",
                system_kind: "Building",
                system_id: "manual_j_inputs".to_string(),
                value_received: value.to_string(),
                reason: format!("{field} must be finite and non-negative").into(),
            });
        }
    }
    Ok(ManualJDesignInputs {
        sensible_w,
        latent_w,
        occupants,
    })
}

pub fn parse_building_from_node(root: &XmlNode) -> Result<Building, HpxmlError> {
    let details = root
        .path(&[&BUILDING, &BUILDING_DETAILS])
        .ok_or_else(|| HpxmlError::Parse("missing Building/BuildingDetails".into()))?;

    let summary = details
        .child(&BUILDING_SUMMARY)
        .ok_or_else(|| HpxmlError::Parse("missing BuildingSummary".into()))?;

    let building_manual_j_inputs = parse_building_manual_j_inputs(summary)?;
    let site = extract_site(root)?;
    let site_soil = super::site_soil::extract_site_soil(root)?;

    // The strictly scoped `Systems/HVAC` read: malformed capacities or
    // efficiency units fail the parse here, and the `Building` projections
    // below derive from the same extraction the domain validation uses.
    let hvac_systems = super::hvac_values::extract_hvac_systems(details)?;

    // The strictly scoped `Systems/ElectricPanels` read: a malformed
    // `<MaxCurrentRating>` or a `<Voltage>` outside the {120, 240} nominal
    // set fails the parse here, and the dwelling's electrical service
    // resolution consumes the same extraction.
    let electric_panels = super::electric_panels::extract_electric_panels(details)?;

    let conditioned_floor_area_m2 = parse_value_with_units(
        summary.path(&[&BUILDING_CONSTRUCTION, &CONDITIONED_FLOOR_AREA]),
        ValueKind::Area,
    )?;

    let mut parse_warnings = Vec::new();
    let conditioned_floor_area_m2 = match conditioned_floor_area_m2 {
        Some(area) if area > 0.0 => area,
        Some(_) => {
            return Err(HpxmlError::Parse(
                "ConditionedFloorArea must be positive to derive ceiling height".into(),
            ));
        }
        None => {
            return Err(HpxmlError::Parse(
                "missing ConditionedFloorArea; cannot derive ceiling height".into(),
            ));
        }
    };
    let given_conditioned_volume_m3 = parse_value_with_units(
        summary.path(&[&BUILDING_CONSTRUCTION, &CONDITIONED_BUILDING_VOLUME]),
        ValueKind::Volume,
    )?;
    let average_ceiling_height_m = super::zone_geometry::average_ceiling_height_m(
        details,
        summary.path(&[&BUILDING_CONSTRUCTION, &AVERAGE_CEILING_HEIGHT]),
        given_conditioned_volume_m3,
        conditioned_floor_area_m2,
        &mut parse_warnings,
    )?;
    let conditioned_volume_m3 = match given_conditioned_volume_m3 {
        Some(volume) => volume,
        None => {
            let volume = super::zone_geometry::default_conditioned_volume_m3(
                details,
                average_ceiling_height_m,
                conditioned_floor_area_m2,
                &mut parse_warnings,
            )?;
            parse_warnings.push(Warning::new(
                "hpxml",
                format!(
                    "no ConditionedBuildingVolume; defaulted to {volume:.1} m3 as OS-HPXML does"
                ),
            ));
            volume
        }
    };
    let ceiling_height_m = conditioned_volume_m3 / conditioned_floor_area_m2;
    let declared_zones = parse_declared_zones(
        details,
        conditioned_floor_area_m2,
        given_conditioned_volume_m3,
        ceiling_height_m,
        &mut parse_warnings,
    )?;

    let total_conditioned_floors = parse_floor_count(
        summary.path(&[&BUILDING_CONSTRUCTION, &NUMBEROF_CONDITIONED_FLOORS]),
        "BuildingSummary/BuildingConstruction/NumberofConditionedFloors",
    )?;
    let floors_above_grade = parse_floor_count(
        summary.path(&[
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_CONDITIONED_FLOORS_ABOVE_GRADE,
        ]),
        "BuildingSummary/BuildingConstruction/NumberofConditionedFloorsAboveGrade",
    )?.ok_or_else(|| HpxmlError::MissingField {
        path: "BuildingSummary/BuildingConstruction/NumberofConditionedFloorsAboveGrade",
        system_kind: "Building",
        system_id: "construction".to_string(),
        reason: "the number of conditioned floors above grade is required to set up infiltration and foundations; no silent default permitted",
    })?;
    // Fail closed on a non-positive or over-total storey count: both feed
    // infiltration height and foundation setup, where a silent bad value
    // distorts every derived geometry.
    if floors_above_grade <= 0.0 {
        return Err(HpxmlError::InvalidField {
            path: "BuildingSummary/BuildingConstruction/NumberofConditionedFloorsAboveGrade",
            system_kind: "Building",
            system_id: "construction".to_string(),
            value_received: floors_above_grade.to_string(),
            reason: "the conditioned floors above grade must be positive; a fractional storey (1.5, 2.5) is valid".into(),
        });
    }
    if floors_above_grade > MAX_CONDITIONED_FLOORS_ABOVE_GRADE {
        return Err(HpxmlError::InvalidField {
            path: "BuildingSummary/BuildingConstruction/NumberofConditionedFloorsAboveGrade",
            system_kind: "Building",
            system_id: "construction".to_string(),
            value_received: floors_above_grade.to_string(),
            reason: format!(
                "the conditioned floors above grade must not exceed \
                 {MAX_CONDITIONED_FLOORS_ABOVE_GRADE}"
            )
            .into(),
        });
    }
    if let Some(total) = total_conditioned_floors
        && floors_above_grade > total
    {
        return Err(HpxmlError::InvalidField {
            path: "BuildingSummary/BuildingConstruction/NumberofConditionedFloorsAboveGrade",
            system_kind: "Building",
            system_id: "construction".to_string(),
            value_received: floors_above_grade.to_string(),
            reason: format!(
                "the conditioned floors above grade cannot exceed the declared \
                 NumberofConditionedFloors ({total})"
            )
            .into(),
        });
    }

    let residential_facility_type = summary
        .path(&[&BUILDING_CONSTRUCTION, &RESIDENTIAL_FACILITY_TYPE])
        .map(|n| n.text.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref facility_type) = residential_facility_type {
        tracing::info!(
            facility_type = %facility_type,
            "parsed residential facility type from HPXML BuildingConstruction"
        );
    }

    // InfiltrationHeight lives under AirInfiltrationMeasurement -- HPXML stores it in feet.
    let infiltration_height_m = parse_value_with_units(
        details.first_descendant(&INFILTRATION_HEIGHT),
        ValueKind::Length,
    )?;

    // <EffectiveLeakageArea units="sq-in"> -- convert sq inches to cm² (1 in² = 6.4516 cm²).
    let infiltration_ela_cm2 = details
        .first_descendant(&EFFECTIVE_LEAKAGE_AREA)
        .map(|node| node.text_as_f64())
        .transpose()?
        .map(|sq_in| sq_in * 6.4516);

    // <AirLeakage units="CFM50"> under AirInfiltrationMeasurement, or
    // <BuildingAirLeakage><UnitofMeasure>CFM</UnitofMeasure>... (HPXML 3.x wrapper form).
    let (infiltration_cfm50, infiltration_cfm_natural) = parse_air_leakage_cfm50(details)?;

    // <extension><HasFlueOrChimneyInConditionedSpace> -- xsd:boolean text.
    // The element's older name <HasFlueOrChimney> is not read; a document
    // carrying it is rejected by the parse's rejection scan over
    // HPXML_REJECTED_ELEMENTS, so the declaration cannot be dropped
    // silently.
    let has_flue_or_chimney = details
        .first_descendant(&HAS_FLUE_OR_CHIMNEY_IN_CONDITIONED_SPACE)
        .map(|n| {
            xs_boolean(
                n,
                "extension/HasFlueOrChimneyInConditionedSpace",
                "Building",
                "building",
            )
        })
        .transpose()?;
    // Foundation type name for LUT matching of foundation wall boundaries.
    // OCHRE hpxml.py:276-286: FoundationType child tag → "Crawlspace" | "Unfinished Basement" | "Finished Basement".
    //
    // When <Foundations> is absent, apply a conservative slab-on-grade default:
    // no Foundation thermal zone, foundation_name=None, with a warning.
    // When <FoundationType> is present but unrecognised, fail loudly matching
    // OCHRE's OCHREException for unknown foundation types.
    let has_foundations_group = details.path(&[&ENCLOSURE, &FOUNDATIONS]).is_some();
    // An explicit <Slab> element makes the slab-on-grade default the
    // document's own declaration (the slab is the modeled floor), so it is
    // not missing input; an empty <Slabs/> container names no slab and
    // keeps the warning.
    let has_slabs_group = details
        .path(&[&ENCLOSURE, &SLABS])
        .is_some_and(|slabs| slabs.children_named(&SLAB).next().is_some());

    let foundation_name = if has_foundations_group {
        let ft_child = details
            .path(&[&ENCLOSURE, &FOUNDATIONS, &FOUNDATION, &FOUNDATION_TYPE])
            .and_then(|ft| ft.children.first());

        match ft_child {
            Some(child) => {
                match child.declared_choice(FOUNDATION_TYPE_CHOICES) {
                    Some(choice) if std::ptr::eq(choice, &CRAWLSPACE) => {
                        Some("Crawlspace".to_string())
                    }
                    Some(choice) if std::ptr::eq(choice, &BASEMENT) => {
                        let foundation_id = details
                            .path(&[&ENCLOSURE, &FOUNDATIONS, &FOUNDATION])
                            .and_then(element_id)
                            .unwrap_or_else(|| "unknown".to_string());
                        let is_finished = foundation_node_is_conditioned(
                            Some(choice),
                            child,
                            &foundation_id,
                            total_conditioned_floors,
                            floors_above_grade,
                        )?;
                        if is_finished {
                            Some("Finished Basement".to_string())
                        } else {
                            Some("Unfinished Basement".to_string())
                        }
                    }
                    // SlabOnGrade, Ambient and AboveApartment name no
                    // foundation the parser models a thermal zone for.
                    Some(_) => None,
                    None => {
                        tracing::error!(
                            foundation_type = %child.name,
                            "Unrecognized FoundationType child tag"
                        );
                        return Err(HpxmlError::Parse(
                            format!(
                                "Unrecognized FoundationType '{}' in <Foundations> group",
                                child.name
                            )
                            .into(),
                        ));
                    }
                }
            }
            None => None,
        }
    } else if has_slabs_group {
        tracing::debug!(
            "HPXML has no <Foundations> group but declares an explicit <Slab>; \
             applying slab-on-grade default. \
             Foundation thermal mass and below-grade zone air buffering will not be modeled."
        );
        None
    } else {
        tracing::warn!(
            "HPXML has no <Foundations> group and no <Slab>; applying slab-on-grade default. \
             Foundation thermal mass and below-grade zone air buffering will not be modeled."
        );
        parse_warnings.push(Warning::new(
            "hpxml",
            "no <Foundations> group and no <Slab>; applying slab-on-grade default. \
             Foundation thermal mass and below-grade zone air buffering will not be modeled.",
        ));
        None
    };
    let foundation_node = details
        .path(&[&ENCLOSURE, &FOUNDATIONS])
        .and_then(|group| group.children_named(&FOUNDATION).next());
    let foundation_floor_area_m2 = match foundation_node {
        Some(foundation) => parse_value_with_units(foundation.child(&FLOOR_AREA), ValueKind::Area)?,
        None => None,
    };

    let parsed = parse_boundaries(details, &mut parse_warnings, declared_zones.as_ref())?;
    let mut boundaries = parsed.boundaries;
    let door_attachments = parsed.door_attachments;
    let pitch_absent_ids = parsed.pitch_absent_ids;
    let mut has_conditioned_garage_surface = parsed.has_conditioned_garage_surface;
    let mut windows = parse_windows(
        details,
        &mut boundaries,
        ceiling_height_m,
        &mut has_conditioned_garage_surface,
        &mut parse_warnings,
        declared_zones.as_ref(),
    )?;
    let skylights = parse_skylights(
        details,
        &mut boundaries,
        &mut parse_warnings,
        declared_zones.as_ref(),
    )?;

    // Subtract window, skylight, and door areas from their attached boundaries.
    // OCHRE hpxml.py:118-126: ext_walls[wall]["Area"] -= boundary["Area"]
    {
        let mut boundary_reductions: std::collections::HashMap<String, f64> =
            std::collections::HashMap::new();
        for win in &windows {
            if let Some(ref wall_id) = win.attached_to_wall_id {
                *boundary_reductions.entry(wall_id.clone()).or_default() += win.area_m2;
            }
        }
        for skylight in &skylights {
            if let Some(ref roof_id) = skylight.attached_to_wall_id {
                *boundary_reductions.entry(roof_id.clone()).or_default() += skylight.area_m2;
            }
        }
        // Doors: only the doors parse_boundaries kept are attached to their
        // parent walls; a door skipped as an adiabatic-party subsurface
        // never subtracts area from the wall it would pierce.
        for attachment in &door_attachments {
            *boundary_reductions
                .entry(attachment.wall_id.clone())
                .or_default() += attachment.area_m2;
        }
        for bd in &mut boundaries {
            if let Some(&reduction) = boundary_reductions.get(&bd.id) {
                let new_area = (bd.area_m2 - reduction).max(0.0);
                if new_area <= 0.0 {
                    tracing::warn!(
                        wall = %bd.id,
                        original = bd.area_m2,
                        reduction,
                        "boundary area reduced to zero by window/skylight/door subtraction"
                    );
                }
                // Skylights are excluded, leaving roof parents with zero
                // subsurface area so facade recovery stays a wall-area fact.
                // Taking the difference against the clamped net caps the
                // record at the parent's declared area, so `area_m2 +
                // subsurface_area_m2` cannot inflate past the gross when a
                // clamped net of 0.0 absorbs an oversized subsurface total.
                if bd.boundary_type != BoundaryType::Roof {
                    bd.subsurface_area_m2 = bd.area_m2 - new_area;
                }
                bd.area_m2 = new_area;
            }
        }
    }

    // Attempt geometric inference for roofs with missing Pitch. Uses gable
    // end wall area and attic floor area to compute a better tilt estimate
    // than the 4:12 default.
    infer_roof_tilt_from_geometry(&mut boundaries, &pitch_absent_ids);

    // Post-process slab boundaries: resolve each slab's complete SI thermal
    // spec from its own <Slab> node and the connected <FoundationWall>s that
    // share its space, and keep the flat perimeter fields that programmatic
    // builders without a thermal spec still read.
    //
    // OCHRE envelope.py:462-485 for insulation details.
    // OpenStudio-HPXML Slab.connected_foundation_walls and
    // Defaults.apply_slabs for the depth and wall-thickness precedence.
    //
    // The slabs resolve before the foundation walls so a ground-coupled wall's
    // connected slab exposes its perimeter for the `exposed_fraction`
    // apportionment and its `d_t` for the ISO 13370 wall kernel.
    let foundation_wall_geometries =
        super::slab_thermal::collect_foundation_wall_geometries(details)?;
    if let Some(slabs_group) = details.path(&[&ENCLOSURE, &SLABS]) {
        // As above, the parser's document-order emission is the association;
        // an ID is not required and cannot select the wrong duplicate ID.
        for (bd, slab_node) in boundaries
            .iter_mut()
            .filter(|bd| bd.boundary_type == BoundaryType::Slab)
            .zip(slabs_group.children_named(&SLAB))
        {
            bd.insulation_details = extract_slab_insulation(slab_node)?;
            // The flat fields keep the document's declared values (an absent
            // perimeter stays `None`) for programmatic builders without a
            // thermal spec; the spec below carries the resolved values the
            // slab ground model reads.
            bd.perimeter_m = parse_value_with_units(
                slab_node
                    .child(&EXPOSED_PERIMETER)
                    .or_else(|| slab_node.child(&PERIMETER)),
                ValueKind::Length,
            )?;
            bd.perimeter_insulation_r_m2_k_w = parse_value_with_units(
                slab_node.path(&[&PERIMETER_INSULATION, &LAYER, &NOMINAL_R_VALUE]),
                ValueKind::RValue,
            )?;
            let interior_adjacent_to = slab_node
                .child(&INTERIOR_ADJACENT_TO)
                .map(|node| node.text.trim().to_string())
                .unwrap_or_default();
            let spec = super::slab_thermal::resolve_slab_thermal_spec(
                slab_node,
                &interior_adjacent_to,
                bd.area_m2,
                &foundation_wall_geometries,
            )?;
            bd.foundation_depth_m = Some(spec.burial_depth_m);
            bd.slab_spec = Some(spec);
        }
    }

    // Post-process foundation wall boundaries: override construction_type with
    // foundation_name, resolve each ground-coupled wall's typed SI spec, and
    // split it into a below-grade wall and an above-grade outdoor sibling.
    // OCHRE hpxml.py:408-410: boundaries["Foundation Wall"]["Construction Type"] = foundation_name
    // `parse_boundaries` emits one boundary per node in document order, so the
    // zip preserves the association even when a node has no SystemIdentifier.
    if let Some(walls_group) = details.path(&[&ENCLOSURE, &FOUNDATION_WALLS]) {
        let wall_nodes: Vec<&XmlNode> = walls_group.children_named(&FOUNDATION_WALL).collect();
        let wall_indices: Vec<usize> = boundaries
            .iter()
            .enumerate()
            .filter(|(_, bd)| bd.boundary_type == BoundaryType::FoundationWall)
            .map(|(index, _)| index)
            .collect();
        split_ground_foundation_walls(
            &mut boundaries,
            &mut windows,
            &door_attachments,
            &wall_nodes,
            &wall_indices,
            &foundation_wall_geometries,
            foundation_name.as_deref(),
        )?;
    }

    // The conditioned zone should exclude below-grade foundation area when a basement
    // is present. OCHRE: indoor_floor_area = conditioned_floor_area - first_floor_area * below_grade_floors.
    // When the HPXML declares no <Foundation><FloorArea>, the foundation's
    // floor area is its slabs' area sum, as OS-HPXML v1.12.0 derives it
    // (geometry.rb:1315-1324, calculate_zone_volume: a foundation zone's
    // floor area is the area of the slabs adjacent to it; geometry.rb
    // 750-771, apply_conditioned_floor_area: the conditioned floor area is
    // the floors and slabs adjacent to conditioned space, so the
    // foundation's own area is what leaves it). A home whose below-grade
    // foundation has no slabs has no foundation zone at all (a space exists
    // only where a surface names it, geometry.rb create_or_get_space), so
    // the conditioned zone holds the full conditioned floor area.
    let total = conditioned_floor_area_m2;
    let derived_foundation_floor_area_m2: f64 = boundaries
        .iter()
        .filter(|bd| {
            bd.boundary_type == BoundaryType::Slab
                && bd.interior.is_modelled(LEGACY_FOUNDATION_ZONE_KEY)
        })
        .map(|bd| bd.area_m2)
        .sum();
    let indoor_floor_area_m2 = match (total_conditioned_floors, foundation_floor_area_m2) {
        (Some(n_total), Some(foundation_area))
            if n_total > 0.0 && floors_above_grade >= 0.0 && floors_above_grade < n_total =>
        {
            let below_grade_floors = (n_total - floors_above_grade).max(0.0);
            Some((total - foundation_area * below_grade_floors).max(0.0))
        }
        (Some(n_total), None)
            if n_total > 0.0
                && floors_above_grade >= 0.0
                && floors_above_grade < n_total
                && derived_foundation_floor_area_m2 > 0.0 =>
        {
            let below_grade_floors = (n_total - floors_above_grade).max(0.0);
            parse_warnings.push(Warning::new(
                "hpxml",
                format!(
                    "the foundation declares no FloorArea; its floor area is its slabs' area \
                     sum ({derived_foundation_floor_area_m2:.1} m2), as OS-HPXML v1.12.0 derives \
                     it (geometry.rb:1315-1324, calculate_zone_volume; the conditioned floor \
                     area's split, geometry.rb:750-771, apply_conditioned_floor_area)"
                ),
            ));
            Some((total - derived_foundation_floor_area_m2 * below_grade_floors).max(0.0))
        }
        _ => Some(total),
    };

    let ParsedZones {
        mut zones,
        declared_ids,
        conditioned_foundation_merged,
        conditioned_garage_merged: declared_conditioned_garage,
    } = build_zone_map(
        details,
        Some(conditioned_floor_area_m2),
        indoor_floor_area_m2,
        total_conditioned_floors,
        floors_above_grade,
        declared_zones.as_ref(),
    )?;
    let conditioned_garage_merged = declared_conditioned_garage || has_conditioned_garage_surface;
    ensure_referenced_zones_exist(&boundaries, &mut zones)?;
    // A space exists where an enclosure surface is adjacent to it: OS-HPXML
    // creates spaces only for the locations surfaces name (geometry.rb:1738,
    // `create_or_get_space`), and OCHRE builds no foundation zone for a
    // slab, ambient or above-apartment foundation (hpxml.py:286) and no
    // attic zone without an attic roof boundary (hpxml.py:577). An attic,
    // garage or foundation the HPXML groups declare with neither a floor
    // area nor a surface touching it has no geometry and is no zone; its
    // dropping is reported below instead of passing silently. A zone ducts
    // run in stays, so their data is not dropped; with no geometry its
    // volume is then an error. A duct naming a modeled zone the building
    // does not declare fails closed in `parse_duct_systems` rather than
    // being dropped.
    assign_walls_to_zones(&boundaries, &mut zones);
    parse_duct_systems(details, &mut zones, &mut parse_warnings)?;
    report_empty_declared_zones(
        &zones,
        &boundaries,
        &declared_ids,
        foundation_name.as_deref(),
        &mut parse_warnings,
    );
    zones.retain(|_, zone| !zone_is_empty(zone, &boundaries));

    let mut zones_vec: Vec<Zone> = zones.into_values().collect();
    zones_vec.sort_by(|a, b| {
        zone_sort_key(a)
            .cmp(&zone_sort_key(b))
            .then_with(|| a.key.cmp(&b.key))
    });
    normalize_single_zone_parts(&mut zones_vec, &mut boundaries);

    // Auto-generate interior wall boundaries (partition thermal mass). The
    // declared partition-mass target covers both faces of every interior
    // partition, so explicit inter-zone partitions subtract twice their
    // one-face area before the remainder is distributed across the indoor
    // zones or replaced by explicit per-zone residual areas.
    let conditioned_floor_area_for_partition_m2: f64 = zones_vec
        .iter()
        .filter(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .filter_map(|z| z.floor_area_m2)
        .sum();
    let partition_budget = if conditioned_floor_area_for_partition_m2 > 0.0 {
        let partition =
            parse_partition_wall_mass(details, conditioned_floor_area_for_partition_m2)?;
        if partition.area_m2 > 0.0
            && let Some(warning) = partition.warning
        {
            parse_warnings.push(warning);
        }
        Some(super::thermal_mass::PartitionMassBudget {
            area_m2: partition.area_m2,
            finish: partition.partition_finish,
        })
    } else {
        None
    };
    let generated_partition_mass = super::thermal_mass::generate_partition_wall_mass_boundaries(
        &zones_vec,
        &boundaries,
        partition_budget,
    )?;
    boundaries.extend(generated_partition_mass);

    // Auto-generate furniture boundaries per zone (same-zone thermal mass).
    // HPXML extension/FurnitureMass/AreaFraction overrides the conditioned zone
    // default; a floating unconditioned indoor room keeps the default indoor
    // fraction. Boundary IDs are scoped by the zone's canonical key.
    let furniture_area_fraction_override = details
        .path(&[&ENCLOSURE, &EXTENSION, &FURNITURE_MASS, &AREA_FRACTION])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let generated_furniture = super::thermal_mass::generate_furniture_boundaries(
        &zones_vec,
        furniture_area_fraction_override,
    );
    boundaries.extend(generated_furniture);

    // Only modelled thermal zones live in the zone set; Outdoor, Ground, and
    // Adjacent are boundary conditions carried by boundary endpoints.

    // Attic floor area: OCHRE defines attic_floor_area as the top-floor
    // boundary area (Attic Floor / Roof / Adjacent Ceiling) plus Garage Ceiling area.
    // Ref: OCHRE hpxml.py:428-437.
    //
    // If the zone's <FloorArea> was not specified, derive it from the
    // Conditioned→Attic floor boundary plus any Garage→Attic floor boundaries.
    if let Some(attic_zone) = zones_vec.iter_mut().find(|z| z.kind == SpaceKind::Attic) {
        if attic_zone.floor_area_m2.is_none() {
            // Sum "Attic Floor" boundaries (Conditioned↔Attic).
            let attic_floor_from_boundaries: f64 = boundaries
                .iter()
                .filter(|b| {
                    b.boundary_type == BoundaryType::Floor
                        && ((b.interior.is_modelled(LEGACY_CONDITIONED_ZONE_KEY)
                            && b.exterior.is_modelled(LEGACY_ATTIC_ZONE_KEY))
                            || (b.interior.is_modelled(LEGACY_ATTIC_ZONE_KEY)
                                && b.exterior.is_modelled(LEGACY_CONDITIONED_ZONE_KEY)))
                })
                .map(|b| b.area_m2)
                .sum();
            if attic_floor_from_boundaries > 0.0 {
                attic_zone.floor_area_m2 = Some(attic_floor_from_boundaries);
            }
        }

        // Add Garage Ceiling areas (Garage↔Attic floor boundaries).
        let garage_ceiling_area_m2: f64 = boundaries
            .iter()
            .filter(|b| {
                b.boundary_type == BoundaryType::Floor
                    && ((b.interior.is_modelled(LEGACY_GARAGE_ZONE_KEY)
                        && b.exterior.is_modelled(LEGACY_ATTIC_ZONE_KEY))
                        || (b.interior.is_modelled(LEGACY_ATTIC_ZONE_KEY)
                            && b.exterior.is_modelled(LEGACY_GARAGE_ZONE_KEY)))
            })
            .map(|b| b.area_m2)
            .sum();
        if garage_ceiling_area_m2 > 0.0 {
            attic_zone.floor_area_m2 =
                Some(attic_zone.floor_area_m2.unwrap_or(0.0) + garage_ceiling_area_m2);
        }
    }

    // Zone geometry, one rule per zone type. Conditioned: floor area times
    // the ceiling height. Foundation and garage: OS-HPXML's slab-area times
    // tallest-wall rule (`zone_geometry::slab_space_geometry`). Attic: a
    // gable attic's geometric volume, else OS-HPXML's square hip under its
    // roofs (`zone_geometry::attic_geometry`). Each zone carries the
    // height its rule used. A zone with no geometry keeps no volume and the
    // environment rejects it.
    for zone in &mut zones_vec {
        let geometry = match zone.kind {
            SpaceKind::Indoor => {
                if zone.volume_m3.is_none() {
                    zone.volume_m3 = zone.floor_area_m2.map(|a| a * ceiling_height_m);
                }
                if zone.height_m.is_none() {
                    zone.height_m = Some(
                        zone.floor_area_m2
                            .map(|a| zone.volume_m3.unwrap_or(a * ceiling_height_m) / a)
                            .unwrap_or(ceiling_height_m),
                    );
                }
                continue;
            }
            SpaceKind::Attic => super::zone_geometry::attic_geometry(
                details,
                total_conditioned_floors.map(|all| super::zone_geometry::Storey {
                    wall_height_m: floors_above_grade * average_ceiling_height_m,
                    floor_area_m2: conditioned_floor_area_m2 / all,
                }),
                &mut parse_warnings,
            )?,
            SpaceKind::Garage | SpaceKind::Foundation => super::zone_geometry::slab_space_geometry(
                details,
                &zone.derived_zone_type(),
                zone.floor_area_m2,
                &mut parse_warnings,
            )?,
        };
        if let Some(geometry) = geometry {
            zone.floor_area_m2 = zone.floor_area_m2.or(Some(geometry.floor_area_m2));
            zone.volume_m3 = Some(geometry.volume_m3);
            zone.height_m = Some(geometry.height_m);
            zone.hpxml_location = Some(geometry.location);
        }
    }
    for zone in &mut zones_vec {
        default_vented_space_sla(zone, &mut parse_warnings);
    }

    // <AirLeakage> ACH50 / ACHnatural (HPXML 4.x inline or HPXML 3.x wrapper).
    let (infiltration_ach50, infiltration_ach_natural) = parse_air_leakage_ach50(details)?;

    let mut building = Building {
        site,
        zones: zones_vec,
        boundaries,
        windows,
        skylights,
        infiltration_cfm50,
        infiltration_cfm_natural,
        infiltration_ela_cm2,
        infiltration_constant_ach: None,
        infiltration_ach_natural,
        infiltration_ach50,
        hvac_capacity_w: super::hvac_values::legacy_whole_building_capacity_w(&hvac_systems),
        seer2: super::hvac_values::first_metric_value(
            &hvac_systems,
            crate::hvac_rating::HvacRatingKind::Seer2,
        ),
        hspf2: super::hvac_values::first_metric_value(
            &hvac_systems,
            crate::hvac_rating::HvacRatingKind::Hspf2,
        ),
        water_heater_setpoint_c: match details.first_descendant(&WATER_HEATING_SYSTEM) {
            Some(wh) => find_descendant_f64(wh, &HOT_WATER_TEMPERATURE, ValueKind::Temperature)?,
            None => None,
        },
        heating_weekday_setpoints_c: parse_hvac_setpoints(details, "Heating", true)?,
        heating_weekend_setpoints_c: parse_hvac_setpoints(details, "Heating", false)?,
        cooling_weekday_setpoints_c: parse_hvac_setpoints(details, "Cooling", true)?,
        cooling_weekend_setpoints_c: parse_hvac_setpoints(details, "Cooling", false)?,
        battery_round_trip_efficiency: find_descendant_f64(
            details,
            &ROUND_TRIP_EFFICIENCY,
            ValueKind::Raw,
        )?,
        pv_tilt_deg: find_descendant_f64(details, &TILT, ValueKind::Raw)?,
        electric_panels,
        conditioned_volume_m3,
        ceiling_height_m,
        infiltration_height_m,
        floors_above_grade,
        has_flue_or_chimney,
        foundation_name,
        conditioned_foundation_merged,
        conditioned_garage_merged,
        residential_facility_type,
        temperature_capacitance_multiplier: temperature_capacitance_multiplier(
            root,
            &mut parse_warnings,
        )?,
        defrost_model_type: defrost_model_type(root)?,
        hvac_deadband_c: None,
        climate_zone_iecc: details
            .path(&[&CLIMATEAND_RISK_ZONES, &CLIMATE_ZONE_IECC])
            .and_then(|iecc| super::xml_helpers::child_text(iecc, &CLIMATE_ZONE))
            .filter(|zone| !zone.is_empty()),
        soil_conductivity_w_m_k: site_soil.conductivity_w_m_k,
        soil_diffusivity_m2_per_day: site_soil.diffusivity_m2_per_day,
        soil_volumetric_heat_capacity_j_m3_k: None,
        unavailable_periods: crate::unavailable_periods::parse_unavailable_periods(root)?,
        eri_calculation_version: root
            .path(&[&SOFTWARE_INFO, &EXTENSION, &ERI_CALCULATION, &VERSION])
            .map(|version| version.text.trim().to_string())
            .filter(|text| !text.is_empty()),
        // The document path has no fan-schedule column: the field is the
        // synthetic builder's emission, and an HPXML route to a fan
        // schedule wires its own when that surface lands.
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        ventilation_flow_schedule_combination: ScheduledVentilationCombination::Quadrature,
        details_xml: details.clone(),
        parse_warnings,
        doorways: Vec::new(),
        space_manual_j_inputs: declared_zones
            .as_ref()
            .map(|zones| zones.space_manual_j_inputs.clone())
            .unwrap_or_default(),
        building_manual_j_inputs,
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
    };
    let _ = building.normalize_single_zone_identity();
    Ok(building)
}

/// Parse and validate HVAC thermostat setpoints from `<HVACControl>`.
///
/// Delegates XML extraction to the shared `xml_helpers::parse_setpoint_from_control`
/// after locating the HVACControl node, and validates every parsed value against
/// the single-source plausibility band at the HPXML trust boundary so
/// out-of-band external setpoints fail at parse time rather than entering
/// `Building` and reaching downstream consumers.
fn parse_hvac_setpoints(
    details: &XmlNode,
    hvac_type: &str,
    weekday: bool,
) -> Result<Option<Vec<f64>>, HpxmlError> {
    let Some(control) = super::xml_helpers::find_hvac_control(details) else {
        return Ok(None);
    };
    let Some(values) =
        super::xml_helpers::parse_setpoint_from_control(control, hvac_type, weekday)?
    else {
        return Ok(None);
    };
    let prefix = if hvac_type == "Heating" {
        "heating"
    } else {
        "cooling"
    };
    crate::schedule_resolve::validate_setpoint_profile(prefix, &values)?;
    Ok(Some(values))
}

fn parse_boundaries(
    details: &XmlNode,
    _parse_warnings: &mut Vec<Warning>,
    declared_zones: Option<&DeclaredZones>,
) -> Result<ParsedBoundaries, HpxmlError> {
    let mut pitch_absent_ids = Vec::new();
    let mut has_conditioned_garage_surface = false;
    let boundary_specs = [
        (&WALLS, &WALL, BoundaryType::Wall),
        (&ROOFS, &ROOF, BoundaryType::Roof),
        (&FLOORS, &FLOOR, BoundaryType::Floor),
        (&FRAME_FLOORS, &FRAME_FLOOR, BoundaryType::Floor),
        (&DOORS, &DOOR, BoundaryType::Door),
        (&RIM_JOISTS, &RIM_JOIST, BoundaryType::RimJoist),
        (
            &FOUNDATION_WALLS,
            &FOUNDATION_WALL,
            BoundaryType::FoundationWall,
        ),
        (&SLABS, &SLAB, BoundaryType::Slab),
    ];
    // Skylights are NOT in this list — they are parsed separately via
    // parse_skylights() because, like windows, they have a dual representation
    // (Window struct in building.skylights + Boundary in building.boundaries)
    // and use fenestration-specific parsing (UFactor, SHGC, shading, etc.).

    let enclosure = match details.child(&ENCLOSURE) {
        Some(node) => node,
        None => {
            return Ok(ParsedBoundaries {
                boundaries: Vec::new(),
                door_attachments: Vec::new(),
                pitch_absent_ids,
                has_conditioned_garage_surface,
            });
        }
    };

    // Doors keep their original slot in the boundary order but are resolved
    // after every structural surface is parsed: a door may attach to a
    // foundation wall parsed after the Doors group, and its zone endpoints
    // are inherited from that fully parsed parent.
    let mut slots: Vec<Option<Boundary>> = Vec::with_capacity(64);
    let mut pending_doors: Vec<(usize, &XmlNode)> = Vec::new();
    let mut door_attachments: Vec<(String, usize, f64)> = Vec::new();
    for (container, item_name, boundary_type) in boundary_specs {
        if let Some(group) = enclosure.child(container) {
            for node in group.children_named(item_name) {
                if node_names_conditioned_garage(node.child(&INTERIOR_ADJACENT_TO))
                    || node_names_conditioned_garage(node.child(&EXTERIOR_ADJACENT_TO))
                {
                    has_conditioned_garage_surface = true;
                }
                let slot = slots.len();
                if boundary_type == BoundaryType::Door {
                    pending_doors.push((slot, node));
                    slots.push(None);
                    continue;
                }
                slots.push(Some(parse_boundary(
                    node,
                    boundary_type.clone(),
                    &mut pitch_absent_ids,
                    None,
                    None,
                    declared_zones,
                )?));
            }
        }
    }

    for (slot, node) in pending_doors {
        let door_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
        let attached_wall_id = node
            .child(&ATTACHED_TO_WALL)
            .and_then(|n| n.attrs.get("idref"))
            .map(|id| id.to_string());
        let mut defaults = (None, None);
        if let Some(wall_id) = attached_wall_id.as_deref() {
            let Some(wall) = slots.iter().flatten().find(|bd| bd.id == wall_id) else {
                return Err(HpxmlError::MissingField {
                    path: "Door/AttachedToWall",
                    system_kind: "Door",
                    system_id: door_id,
                    reason: "the attached wall's idref matches no parsed boundary, so \
                             the door's zones cannot be derived from it",
                });
            };
            if is_adiabatic_party_parent(wall) {
                tracing::debug!(
                    subsurface = %door_id,
                    parent_wall = %wall_id,
                    kind = "door",
                    "subsurface skipped: its parent wall is an adiabatic party surface"
                );
                continue;
            }
            defaults = (Some(wall.interior.clone()), Some(wall.exterior.clone()));
        }
        let boundary = parse_boundary(
            node,
            BoundaryType::Door,
            &mut pitch_absent_ids,
            defaults.0,
            defaults.1,
            declared_zones,
        )?;
        if let Some(wall_id) = attached_wall_id {
            let inherited: Vec<&str> = [
                node.child(&INTERIOR_ADJACENT_TO)
                    .is_none()
                    .then_some("interior"),
                node.child(&EXTERIOR_ADJACENT_TO)
                    .is_none()
                    .then_some("exterior"),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !inherited.is_empty() {
                tracing::debug!(
                    door = %door_id,
                    wall = %wall_id,
                    zones = %inherited.join(" and "),
                    "door zones derived from its attached wall (the subsurface's \
                     parent surface's boundary condition, as OS-HPXML does)"
                );
            }
            door_attachments.push((wall_id, slot, boundary.area_m2));
        }
        slots[slot] = Some(boundary);
    }

    // Flatten the ordered slots, adjusting each kept door attachment to the
    // final boundary index after any skipped party-wall doors are removed.
    let mut skipped_prefix = Vec::with_capacity(slots.len());
    let mut skipped = 0usize;
    for entry in &slots {
        skipped_prefix.push(skipped);
        if entry.is_none() {
            skipped += 1;
        }
    }
    let mut out = Vec::with_capacity(slots.len() - skipped);
    out.extend(slots.into_iter().flatten());
    let door_attachments: Vec<DoorAttachment> = door_attachments
        .into_iter()
        .map(|(wall_id, slot, area_m2)| DoorAttachment {
            wall_id,
            boundary_index: slot - skipped_prefix[slot],
            area_m2,
        })
        .collect();

    Ok(ParsedBoundaries {
        boundaries: out,
        door_attachments,
        pitch_absent_ids,
        has_conditioned_garage_surface,
    })
}

/// What a boundary parse produces: the parsed boundaries, the kept doors'
/// parent attachments for gross-area subtraction, the ids of roofs whose
/// Pitch was absent, and whether any parsed surface named a conditioned
/// garage adjacency.
struct ParsedBoundaries {
    boundaries: Vec<Boundary>,
    door_attachments: Vec<DoorAttachment>,
    pitch_absent_ids: Vec<String>,
    has_conditioned_garage_surface: bool,
}

/// Whether a parsed boundary is an adiabatic party parent: both its sides
/// name the same modelled zone, or either side is the explicit adiabatic
/// condition. Equal sides carry no temperature difference, so a subsurface
/// on them is prohibited whatever zone the pair names. This is the adiabatic
/// question, not the narrower construction-row question
/// `adiabatic_party_zone` answers (opaque surfaces, modelled shared zone).
fn is_adiabatic_party_parent(bd: &Boundary) -> bool {
    match (&bd.interior, &bd.exterior) {
        (ZoneRef::Modelled(a), ZoneRef::Modelled(b)) => a == b,
        (ZoneRef::Adiabatic, _) | (_, ZoneRef::Adiabatic) => true,
        _ => false,
    }
}

/// A kept door attached to its parent wall, reported by `parse_boundaries`
/// so parent-wall gross-area subtraction and ground-wall reattachment share
/// one source of truth and identify each door by its stable boundary index
/// rather than a potentially non-unique fallback ID.
struct DoorAttachment {
    wall_id: String,
    boundary_index: usize,
    area_m2: f64,
}

/// A subsurface's interior zone when it states none: its attached parent
/// surface's interior zone. OS-HPXML seats a subsurface in its parent
/// surface's space (`geometry.rb` `set_surface_interior` takes the
/// subsurface's space from `window.wall`'s interior adjacency, :1470-1476,
/// applied to windows and doors at :510-523, :555-559). An
/// `AttachedToWall` idref that matches no parsed boundary is an error
/// naming both ids. Skylights follow the skylight rule instead (see
/// `skylight_interior_zone`): the schema names no `AttachedToWall` and no
/// adjacency child on a Skylight, and the reference seats a skylight in
/// the conditioned space from its parent roof or floor alone.
pub(crate) fn inherit_subsurface_interior_zone(
    boundaries: &[Boundary],
    subsurface_kind: &'static str,
    subsurface_id: &str,
    attached_id: Option<&str>,
    interior: Option<ZoneRef>,
) -> Result<ZoneRef, HpxmlError> {
    let Some(wall_id) = attached_id else {
        return interior.ok_or_else(|| {
            HpxmlError::Parse(
                format!(
                    "{subsurface_kind} '{subsurface_id}': neither it nor an attached \
                     surface names an interior adjacency; no zone may be substituted \
                     for a location the input does not name"
                )
                .into(),
            )
        });
    };
    let Some(wall) = boundaries.iter().find(|bd| bd.id == wall_id) else {
        return Err(HpxmlError::Parse(
            format!(
                "{subsurface_kind} '{subsurface_id}': its AttachedToWall idref \
                 '{wall_id}' matches no parsed boundary"
            )
            .into(),
        ));
    };
    if let Some(interior) = interior {
        return Ok(interior);
    }
    tracing::debug!(
        subsurface = %subsurface_id,
        surface = %wall_id,
        "subsurface interior zone derived from its attached surface (the \
         subsurface's parent surface's space, as OS-HPXML does)"
    );
    Ok(wall.interior.clone())
}

fn parse_windows(
    details: &XmlNode,
    boundaries: &mut Vec<Boundary>,
    ceiling_height_m: f64,
    has_conditioned_garage_surface: &mut bool,
    warnings: &mut Vec<Warning>,
    declared_zones: Option<&DeclaredZones>,
) -> Result<Vec<Window>, HpxmlError> {
    let mut windows = Vec::new();
    let Some(enclosure) = details.child(&ENCLOSURE) else {
        return Ok(windows);
    };
    let Some(group) = enclosure.child(&WINDOWS) else {
        return Ok(windows);
    };

    for window in group.children_named(&WINDOW) {
        let id = element_id(window).unwrap_or_else(|| "unknown".to_string());
        let area_m2 =
            parse_value_with_units(window.child(&AREA), ValueKind::Area)?.ok_or_else(|| {
                HpxmlError::Parse(
                    format!("window '{}' is missing required Area element", id).into(),
                )
            })?;
        if area_m2 <= 0.0 {
            return Err(HpxmlError::Parse(
                format!("window '{}' has non-positive area: {}", id, area_m2).into(),
            ));
        }
        let azimuth_deg = parse_value_with_units(window.child(&AZIMUTH), ValueKind::Raw)?;
        let u_factor_w_m2_k = parse_value_with_units(window.child(&U_FACTOR), ValueKind::UValue)?;
        let shgc = window.child(&SHGC).map(XmlNode::text_as_f64).transpose()?;

        // InteriorShading/SummerShadingCoefficient is a transmittance multiplier
        // per ANSI/RESNET/ICC 301-2019 Table 4.2.2(1). Default 0.70 when
        // InteriorShading present but coefficient absent; 1.0 when absent entirely.
        let (interior_shading_fraction, winter_shading_fraction) =
            match window.child(&INTERIOR_SHADING) {
                Some(shading) => {
                    let summer = shading
                        .child(&SUMMER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(0.70)
                        .clamp(0.0, 1.0);
                    let winter = shading
                        .child(&WINTER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(0.85)
                        .clamp(0.0, 1.0);
                    (summer, winter)
                }
                None => (1.0, 1.0),
            };

        let fraction_operable = window
            .child(&FRACTION_OPERABLE)
            .map(XmlNode::text_as_f64)
            .transpose()?
            .unwrap_or(0.67)
            .clamp(0.0, 1.0);

        let (exterior_shading_summer, exterior_shading_winter) =
            match window.child(&EXTERIOR_SHADING) {
                Some(shading) => {
                    let summer = shading
                        .child(&SUMMER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    let winter = shading
                        .child(&WINTER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    (summer, winter)
                }
                None => (1.0, 1.0),
            };

        let attached_to_wall_id = window
            .child(&ATTACHED_TO_WALL)
            .and_then(|n| n.attrs.get("idref").cloned());

        let (height_m, overhang, overhang_depth_m) =
            parse_window_overhang(window, &id, ceiling_height_m, warnings)?;

        let window_interior_raw = parse_zone_ref(window.child(&INTERIOR_ADJACENT_TO));
        let window_exterior_raw = parse_zone_ref(window.child(&EXTERIOR_ADJACENT_TO))
            .or_else(|| infer_exterior_zone(&BoundaryType::Window));
        let (window_interior_ref, window_exterior_ref) = if let Some(declared) = declared_zones {
            let interior =
                declared.resolve_endpoint(window, &INTERIOR_ADJACENT_TO, true, &id, "interior")?;
            let exterior = declared
                .resolve_endpoint(window, &EXTERIOR_ADJACENT_TO, false, &id, "exterior")?
                .or_else(|| {
                    infer_exterior_zone(&BoundaryType::Window).map(|t| zone_ref_from_legacy_type(&t))
                })
                .ok_or_else(|| {
                    HpxmlError::Parse(
                        format!(
                            "window '{id}': no exterior adjacency; the boundary names neither its exterior adjacency nor a boundary type default"
                        )
                        .into(),
                    )
                })?;
            (interior, exterior)
        } else {
            let interior = window_interior_raw.as_ref().map(zone_ref_from_legacy_type);
            let exterior = window_exterior_raw
                .as_ref()
                .map(zone_ref_from_legacy_type)
                .ok_or_else(|| {
                    HpxmlError::Parse(
                        format!(
                            "window '{id}': no exterior adjacency; the boundary names neither its exterior adjacency nor a boundary type default"
                        )
                        .into(),
                    )
                })?;
            (interior, exterior)
        };

        #[cfg(feature = "observe")]
        if window_interior_raw == Some(ZoneType::Adjacent)
            || window_exterior_raw == Some(ZoneType::Adjacent)
        {
            tracing::info!(
                target: "observe",
                column = "adjacent_boundary_rewrite",
                boundary_id = id,
                interior_before = ?window_interior_raw,
                exterior_before = ?window_exterior_raw,
                "interpreted Adjacent zone reference as the explicit adiabatic condition"
            );
        }

        // A window attached to an adiabatic party wall is skipped, exactly
        // like a party door (see the door pass in `parse_boundaries`):
        // EnergyPlus prohibits subsurfaces on adiabatic surfaces, and
        // OS-HPXML and OCHRE drop them before parent area subtraction.
        if let Some(wall_id) = attached_to_wall_id.as_deref()
            && let Some(wall) = boundaries.iter().find(|bd| bd.id == wall_id)
            && is_adiabatic_party_parent(wall)
        {
            tracing::debug!(
                subsurface = %id,
                parent_wall = %wall_id,
                kind = "window",
                "subsurface skipped: its parent wall is an adiabatic party surface"
            );
            continue;
        }

        // The subsurface's interior zone derives from its attached wall when
        // it states none (the OS-HPXML subsurface rule).
        let window_interior = inherit_subsurface_interior_zone(
            boundaries,
            "Window",
            &id,
            attached_to_wall_id.as_deref(),
            window_interior_ref,
        )?;
        if node_names_conditioned_garage(window.child(&INTERIOR_ADJACENT_TO))
            || node_names_conditioned_garage(window.child(&EXTERIOR_ADJACENT_TO))
        {
            *has_conditioned_garage_surface = true;
        }

        // A geometric overhang already shades the window. When the window
        // also declares an exterior overhang/awning multiplier, applying both
        // would shade it twice, so reset the multiplier to unobstructed and
        // report the suppression. Trees, screens, and shutters are not the
        // same obstruction and compose multiplicatively with the geometry.
        let (exterior_shading_summer, exterior_shading_winter) = if overhang.is_some() {
            suppress_geometric_overhang_shading(
                window,
                &id,
                exterior_shading_summer,
                exterior_shading_winter,
                warnings,
            )
        } else {
            (exterior_shading_summer, exterior_shading_winter)
        };

        windows.push(Window {
            id: id.clone(),
            area_m2,
            azimuth_deg,
            u_factor_w_m2_k,
            shgc,
            interior_shading_fraction,
            winter_shading_fraction,
            fraction_operable,
            exterior_shading_summer,
            exterior_shading_winter,
            attached_to_wall_id,
            height: height_m.map(|height| {
                if overhang_depth_m.is_some_and(|depth| depth > 0.0) {
                    WindowHeight::Overhang(height)
                } else {
                    WindowHeight::NonPositiveOverhang(height)
                }
            }),
            overhang,
        });

        boundaries.push(Boundary {
            exterior_override: None,
            id,
            boundary_type: BoundaryType::Window,
            area_m2,
            azimuth_deg,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: window_interior,
            exterior: window_exterior_ref,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        });
    }

    Ok(windows)
}

type ParsedWindowOverhang = (Option<f64>, Option<OverhangGeometry>, Option<f64>);

/// Parse a window's `<Overhangs>` into its AFN aperture height and its
/// geometric overhang.
///
/// Returns `(height_m, overhang, overhang_depth_m)`. The aperture height feeds
/// the AFN natural-ventilation model; the geometry feeds solar and longwave
/// shading. A window with no `<Overhangs>` yields `(None, None, None)` with no
/// warning, and so does a zero-depth declaration (the OS-HPXML encoding for
/// "no overhang") that carries no usable aperture.
///
/// The distances keep the fail-closed contract the AFN height depends on:
/// a present but malformed or non-finite distance, one distance without the
/// other, an inverted pair, or an aperture taller than the building fails
/// the parse naming the window and the element. Every non-fatal path that
/// degrades the geometry to `None` (a missing, malformed, non-finite, or
/// negative depth, a negative top distance, or a positive depth with no
/// distances) emits one structured warning naming the window and the
/// offending field.
fn parse_window_overhang(
    window: &XmlNode,
    window_id: &str,
    ceiling_height_m: f64,
    warnings: &mut Vec<Warning>,
) -> Result<ParsedWindowOverhang, HpxmlError> {
    let Some(overhangs) = window.child(&OVERHANGS) else {
        return Ok((None, None, None));
    };
    let top_node = overhangs.child(&DISTANCE_TO_TOP_OF_WINDOW);
    let bottom_node = overhangs.child(&DISTANCE_TO_BOTTOM_OF_WINDOW);
    let top = overhang_distance(top_node, "DistanceToTopOfWindow", window_id)?;
    let bottom = overhang_distance(bottom_node, "DistanceToBottomOfWindow", window_id)?;

    let depth = overhang_depth_m(overhangs.child(&OVERHANG_DEPTH))?;
    if depth.is_none() {
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "window '{window_id}': its <Overhangs>/<Depth> is missing, malformed, \
                 non-finite, or negative; the overhang is ignored"
            ),
        ));
    }

    // A zero-depth overhang shades nothing. An absent pair or the degenerate
    // 0/0 pair carries no aperture either, so it resolves to no geometry with
    // no warning, short-circuiting before the positive-height check.
    if depth == Some(0.0) && matches!((top, bottom), (None, None) | (Some(0.0), Some(0.0))) {
        return Ok((None, None, depth));
    }

    let (top, bottom) = match (top, bottom) {
        (Some(top), Some(bottom)) => (top, bottom),
        (None, None) => {
            // A positive depth with no distances cannot be placed. A depth
            // that already degraded to `None` already warned, so this path
            // does not warn a second time.
            if depth.is_some() {
                warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "window '{window_id}': its <Overhangs> declares a positive <Depth> \
                         but neither <DistanceToTopOfWindow> nor \
                         <DistanceToBottomOfWindow>; without the window's aperture the \
                         overhang cannot be placed, so it is ignored"
                    ),
                ));
            }
            return Ok((None, None, depth));
        }
        (present, _) => {
            // One distance alone gives no aperture height: fail naming the
            // element the declaration lacks.
            let missing = if present.is_some() {
                "<DistanceToBottomOfWindow>"
            } else {
                "<DistanceToTopOfWindow>"
            };
            return Err(HpxmlError::Parse(
                format!(
                    "window '{window_id}': its <Overhangs> is missing {missing}; \
                     the overhang-derived window height needs both distances"
                )
                .into(),
            ));
        }
    };

    let height_m = overhang_height_m(top, bottom, top_node, bottom_node)?;
    if !height_m.is_finite() {
        return Err(HpxmlError::Parse(
            format!(
                "window '{window_id}': its overhang's window distances \
                 overflow finite range after unit conversion"
            )
            .into(),
        ));
    }
    if height_m <= 0.0 {
        return Err(HpxmlError::Parse(
            format!(
                "window '{window_id}': its overhang's DistanceToBottomOfWindow \
                 ({bottom}) must be greater than its DistanceToTopOfWindow \
                 ({top}), both in their declared unit; the pair gives no \
                 positive window height"
            )
            .into(),
        ));
    }
    if height_m > ceiling_height_m {
        return Err(HpxmlError::Parse(
            format!(
                "window '{window_id}': its overhang's DistanceToBottomOfWindow minus \
                 DistanceToTopOfWindow gives height {height_m} m, exceeding the \
                 building's ceiling height {ceiling_height_m} m"
            )
            .into(),
        ));
    }

    if top < 0.0 {
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "window '{window_id}': its <Overhangs>/<DistanceToTopOfWindow> is negative \
                 ({top}); the overhang geometry is ignored"
            ),
        ));
        return Ok((Some(height_m), None, depth));
    }
    // A zero-depth overhang keeps the aperture height but has no geometry.
    if depth == Some(0.0) {
        return Ok((Some(height_m), None, depth));
    }
    // A depth that degraded to `None` already warned and yields no geometry.
    let Some(depth_value) = depth else {
        return Ok((Some(height_m), None, depth));
    };
    let top_offset_m = convert_length_to_m(top, top_node.and_then(units_attr).as_deref())?;
    match OverhangGeometry::new(depth_value, top_offset_m, height_m) {
        Some(overhang) => Ok((Some(height_m), Some(overhang), depth)),
        None => {
            // Depth, top offset, and height are each finite and in range here,
            // so only a non-finite top-plus-height sum can reject the geometry.
            warnings.push(Warning::new(
                "hpxml",
                format!(
                    "window '{window_id}': its <Overhangs> dimensions do not form a \
                     representable overhang (depth {depth_value} m, top offset {top_offset_m} m, \
                     height {height_m} m); the overhang geometry is ignored"
                ),
            ));
            Ok((Some(height_m), None, depth))
        }
    }
}

/// A skylight's `<Overhangs>`: always no geometry.
///
/// A skylight is non-vertical and receives no geometric overhang shading, so
/// this reads the declaration only to report it. A zero depth is the inert
/// "no overhang" encoding and needs no warning; any other declaration emits
/// one structured warning naming the skylight. An unknown `units` attribute
/// on `<Depth>` still fails the parse, like any other length.
fn parse_skylight_overhang(
    skylight: &XmlNode,
    skylight_id: &str,
    warnings: &mut Vec<Warning>,
) -> Result<Option<OverhangGeometry>, HpxmlError> {
    let Some(overhangs) = skylight.child(&OVERHANGS) else {
        return Ok(None);
    };
    let depth = overhang_depth_m(overhangs.child(&OVERHANG_DEPTH))?;
    // The distances are ignored for a skylight, but an unknown unit on one
    // is still bad input and fails closed like every other length.
    validate_length_unit(overhangs.child(&DISTANCE_TO_TOP_OF_WINDOW))?;
    validate_length_unit(overhangs.child(&DISTANCE_TO_BOTTOM_OF_WINDOW))?;
    if depth != Some(0.0) {
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "skylight '{skylight_id}': its <Overhangs> is ignored; skylights are \
                 non-vertical and receive no geometric overhang shading"
            ),
        ));
    }
    Ok(None)
}

/// The `<Overhangs>/<Depth>` in metres, or `None` when it is absent or
/// unusable. An unknown `units` attribute fails the parse (the caller cannot
/// interpret the length); a missing, empty, malformed, non-finite, or
/// negative value degrades to `None` so the caller can warn and drop the
/// geometry.
fn overhang_depth_m(node: Option<&XmlNode>) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else {
        return Ok(None);
    };
    let text = node.text.trim();
    let units = units_attr(node);
    let Some(value) = parse_trimmed_f64(text) else {
        // Validate an explicit unit before discarding the value so an unknown
        // unit still fails closed on a malformed depth.
        validate_length_unit(Some(node))?;
        return Ok(None);
    };
    let depth_m = convert_length_to_m(value, units.as_deref())?;
    if !depth_m.is_finite() || depth_m < 0.0 {
        return Ok(None);
    }
    Ok(Some(depth_m))
}

/// Reject an unrecognised `units` attribute on a length element. A length the
/// parser never interprets (a skylight's overhang distances) still fails
/// closed on an unknown unit, like every other length.
fn validate_length_unit(node: Option<&XmlNode>) -> Result<(), HpxmlError> {
    if let Some(unit) = node.and_then(units_attr).as_deref() {
        convert_length_to_m(0.0, Some(unit))?;
    }
    Ok(())
}

/// The window aperture height in metres from both declared distances. When
/// the unit attributes agree (the usual case, and the ResStock/OS-HPXML
/// default of feet) the pair subtracts in the declared unit and converts
/// once, so the aperture is one converted difference rather than a
/// difference of two converted values; mismatched units convert each side.
fn overhang_height_m(
    top: f64,
    bottom: f64,
    top_node: Option<&XmlNode>,
    bottom_node: Option<&XmlNode>,
) -> Result<f64, HpxmlError> {
    let top_units = top_node.and_then(units_attr);
    let bottom_units = bottom_node.and_then(units_attr);
    if top_units == bottom_units {
        convert_length_to_m(bottom - top, top_units.as_deref())
    } else {
        let top_m = convert_length_to_m(top, top_units.as_deref())?;
        let bottom_m = convert_length_to_m(bottom, bottom_units.as_deref())?;
        Ok(bottom_m - top_m)
    }
}

/// Reset a window's exterior overhang/awning shading multiplier when a valid
/// geometric overhang already shades it.
///
/// An `<ExteriorShading>/<Type>` of "external overhangs" or "awnings"
/// (ASCII case-insensitive, trimmed) describes the same obstruction the
/// geometry models, so applying both would shade the window twice. The pair
/// resets to unobstructed with one structured warning; every other type
/// (trees, screens, shutters, absent, "none") is a different obstruction
/// that composes multiplicatively and is returned unchanged.
fn suppress_geometric_overhang_shading(
    window: &XmlNode,
    window_id: &str,
    summer: f64,
    winter: f64,
    warnings: &mut Vec<Warning>,
) -> (f64, f64) {
    let Some(shading) = window.child(&EXTERIOR_SHADING) else {
        return (summer, winter);
    };
    let Some(type_node) = shading.child(&TYPE) else {
        return (summer, winter);
    };
    let shading_type = normalize_ascii(&type_node.text);
    if matches!(shading_type.as_str(), "external overhangs" | "awnings") {
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "window '{window_id}': suppressing <ExteriorShading>/<Type> '{shading_type}' \
                 because a geometric <Overhangs> already shades the window; applying both \
                 would double-count the shade"
            ),
        ));
        (1.0, 1.0)
    } else {
        (summer, winter)
    }
}

/// One window edge's distance below the overhang, in the element's declared
/// unit (feet when none is stated, as HPXML assumes). A present element whose
/// text is not a finite number fails the parse naming the window and the
/// element; an unknown unit also fails before any zero-depth normalization.
/// An absent element is `None`.
fn overhang_distance(
    node: Option<&XmlNode>,
    element: &'static str,
    window_id: &str,
) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else {
        return Ok(None);
    };
    validate_length_unit(Some(node))?;
    let text = node.text.trim();
    let Some(value) = parse_trimmed_f64(text) else {
        return Err(HpxmlError::Parse(
            format!(
                "window '{window_id}': its overhang's <{element}> has \
                 malformed or non-finite value '{text}'"
            )
            .into(),
        ));
    };
    Ok(Some(value))
}

/// Parse `<Enclosure>/<Skylights>/<Skylight>` elements.
///
/// HPXML v4's Skylight shares the WindowInfo group with Window, but the
/// schema's parent-surface references differ: a Skylight names
/// `AttachedToRoof` (required; the OS-HPXML schematron asserts
/// "Expected AttachedToRoof", EPvalidator.sch [Skylight]) and optionally
/// `AttachedToFloor` (the shaft or sun-tunnel connection), and defines no
/// adjacency children.
///
/// Ref: HPXML 4.0 XSD `Skylight` (WindowInfo + AttachedToRoof/AttachedToFloor);
/// OS-HPXML v1.12.0 hpxml.rb `Skylight` (`attached_to_roof_idref`,
/// `attached_to_floor_idref`).
fn parse_skylights(
    details: &XmlNode,
    boundaries: &mut Vec<Boundary>,
    warnings: &mut Vec<Warning>,
    declared_zones: Option<&DeclaredZones>,
) -> Result<Vec<Window>, HpxmlError> {
    let mut skylights = Vec::new();
    let Some(enclosure) = details.child(&ENCLOSURE) else {
        return Ok(skylights);
    };
    let Some(group) = enclosure.child(&SKYLIGHTS) else {
        return Ok(skylights);
    };

    for skylight in group.children_named(&SKYLIGHT) {
        let id = element_id(skylight).unwrap_or_else(|| "unknown".to_string());
        let area_m2 =
            parse_value_with_units(skylight.child(&AREA), ValueKind::Area)?.ok_or_else(|| {
                HpxmlError::Parse(
                    format!("skylight '{}' is missing required Area element", id).into(),
                )
            })?;
        if area_m2 <= 0.0 {
            return Err(HpxmlError::Parse(
                format!("skylight '{}' has non-positive area: {}", id, area_m2).into(),
            ));
        }
        let azimuth_deg = parse_value_with_units(skylight.child(&AZIMUTH), ValueKind::Raw)?;
        let u_factor_w_m2_k = parse_value_with_units(skylight.child(&U_FACTOR), ValueKind::UValue)?;
        let shgc = skylight
            .child(&SHGC)
            .map(XmlNode::text_as_f64)
            .transpose()?;

        // InteriorShading/SummerShadingCoefficient — same defaults as windows.
        let (interior_shading_fraction, winter_shading_fraction) =
            match skylight.child(&INTERIOR_SHADING) {
                Some(shading) => {
                    let summer = shading
                        .child(&SUMMER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(0.70)
                        .clamp(0.0, 1.0);
                    let winter = shading
                        .child(&WINTER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(0.85)
                        .clamp(0.0, 1.0);
                    (summer, winter)
                }
                None => (1.0, 1.0),
            };

        let fraction_operable = skylight
            .child(&FRACTION_OPERABLE)
            .map(XmlNode::text_as_f64)
            .transpose()?
            .unwrap_or(0.67)
            .clamp(0.0, 1.0);

        let (exterior_shading_summer, exterior_shading_winter) =
            match skylight.child(&EXTERIOR_SHADING) {
                Some(shading) => {
                    let summer = shading
                        .child(&SUMMER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    let winter = shading
                        .child(&WINTER_SHADING_COEFFICIENT)
                        .map(XmlNode::text_as_f64)
                        .transpose()?
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    (summer, winter)
                }
                None => (1.0, 1.0),
            };

        let attached_to_roof_id = skylight
            .child(&ATTACHED_TO_ROOF)
            .and_then(|n| n.attrs.get("idref").cloned());
        let attached_to_floor_id = skylight
            .child(&ATTACHED_TO_FLOOR)
            .and_then(|n| n.attrs.get("idref").cloned());

        // The skylight's interior zone follows the OS-HPXML skylight rule
        // (the schema defines no adjacency children on Skylight to read).
        let skylight_interior = skylight_interior_zone(
            boundaries,
            &id,
            attached_to_roof_id.as_deref(),
            attached_to_floor_id.as_deref(),
            declared_zones,
        )?;
        // The exterior is outdoors: geometry.rb apply_skylights sets the
        // skylight's parent surface's outside boundary condition outdoors
        // unconditionally (:689).
        let skylight_exterior = match infer_exterior_zone(&BoundaryType::Skylight) {
            Some(zone_type) => zone_ref_from_legacy_type(&zone_type),
            None => {
                return Err(HpxmlError::Parse(
                    format!("skylight '{id}': no exterior boundary condition").into(),
                ));
            }
        };

        skylights.push(Window {
            id: id.clone(),
            area_m2,
            azimuth_deg,
            u_factor_w_m2_k,
            shgc,
            interior_shading_fraction,
            winter_shading_fraction,
            fraction_operable,
            exterior_shading_summer,
            exterior_shading_winter,
            // The parent surface's idref: a skylight's AttachedToRoof (the
            // schema's required parent reference, whose area the skylight
            // comes off).
            attached_to_wall_id: attached_to_roof_id,
            // A skylight is non-vertical and receives no geometric overhang
            // shading, and only a <Window>'s aperture height feeds the facade
            // model; parse <Overhangs> only to report warnings.
            height: None,
            overhang: parse_skylight_overhang(skylight, &id, warnings)?,
        });

        // Skylight tilt defaults to 0° (horizontal, roof-mounted).
        // Per IECC 2021 Table R402.1.2, skylights have different U-factor
        // requirements than vertical fenestration because of their orientation —
        // horizontal surfaces receive more diffuse sky radiation and higher
        // peak solar gains.
        boundaries.push(Boundary {
            exterior_override: None,
            id,
            boundary_type: BoundaryType::Skylight,
            area_m2,
            azimuth_deg,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: skylight_interior,
            exterior: skylight_exterior,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(0.0),
            framing_factor: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        });
    }

    Ok(skylights)
}

/// A skylight's interior zone per the OS-HPXML skylight rule: the skylight
/// lives in the conditioned space. Its conditioned-ness comes from the
/// parent surface it names: the attached floor when `AttachedToFloor` is
/// stated (a skylight with a shaft through an attic), else the roof
/// (hpxml.rb `Skylight#is_conditioned` reads the floor when present, then
/// the roof). A parent surface whose interior adjacency is not conditioned
/// fails the parse naming the rule (geometry.rb `apply_skylights` :639-641:
/// "Skylight '...' not connected to conditioned space; if it's a skylight
/// with a shaft, use AttachedToFloor to connect it to conditioned space.");
/// a connected skylight's parent surface is seated unconditionally in the
/// conditioned space (geometry.rb :687-688). `AttachedToRoof` is required:
/// the OS-HPXML schematron asserts "Expected AttachedToRoof" on every
/// skylight (EPvalidator.sch [Skylight]). An idref that matches no
/// roof (or floor) boundary is an error naming both ids (hpxml.rb
/// `Skylight#roof`/`#floor`: "Attached roof '...' not found for skylight
/// '...'").
fn skylight_interior_zone(
    boundaries: &[Boundary],
    skylight_id: &str,
    attached_roof_id: Option<&str>,
    attached_floor_id: Option<&str>,
    declared_zones: Option<&DeclaredZones>,
) -> Result<ZoneRef, HpxmlError> {
    let roof_id = attached_roof_id.ok_or_else(|| {
        HpxmlError::Parse(
            format!(
                "skylight '{skylight_id}': expected AttachedToRoof; the OS-HPXML \
                 schematron requires it and the skylight's interior zone derives \
                 from the parent surface it names"
            )
            .into(),
        )
    })?;
    let roof =
        find_skylight_parent_surface(boundaries, "roof", "AttachedToRoof", roof_id, skylight_id)?;
    // The floor, when stated, decides the skylight's conditioned-ness first.
    let deciding = match attached_floor_id {
        Some(floor_id) => find_skylight_parent_surface(
            boundaries,
            "floor",
            "AttachedToFloor",
            floor_id,
            skylight_id,
        )?,
        None => roof,
    };
    // The conditioned locations merge into the one conditioned space here:
    // geometry.rb seats the skylight's parent surface in the conditioned
    // space, never in the named location. Any other interior endpoint (an
    // unconditioned zone, adiabatic party condition, or unrecognised text)
    // fails closed.
    let connected_conditioned = match (&deciding.interior, declared_zones) {
        (ZoneRef::Modelled(key), Some(declared)) => declared
            .zones
            .iter()
            .find(|zone| zone.key == *key)
            .is_some_and(|zone| {
                zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
            }),
        (ZoneRef::Modelled(key), None) => key.0 == LEGACY_CONDITIONED_ZONE_KEY,
        _ => false,
    };
    if connected_conditioned {
        Ok(deciding.interior.clone())
    } else {
        Err(HpxmlError::Parse(
            format!(
                "skylight '{skylight_id}': not connected to conditioned space; if \
                 it's a skylight with a shaft, use AttachedToFloor to connect it \
                 to conditioned space (the OS-HPXML skylight rule: geometry.rb \
                 apply_skylights :639-641 seats a skylight only when its parent \
                 surface's interior adjacency is conditioned, :687-688 seats the \
                 parent surface in the conditioned space)"
            )
            .into(),
        ))
    }
}

/// Find the skylight's parent surface of one boundary type by idref; an
/// idref that matches no such boundary is an error naming the skylight and
/// the idref (the reference's own lookup fails the same way).
fn find_skylight_parent_surface<'a>(
    boundaries: &'a [Boundary],
    parent_kind: &str,
    element_name: &str,
    parent_id: &str,
    skylight_id: &str,
) -> Result<&'a Boundary, HpxmlError> {
    boundaries
        .iter()
        .find(|bd| bd.id == parent_id && boundary_type_label(&bd.boundary_type) == parent_kind)
        .ok_or_else(|| {
            HpxmlError::Parse(
                format!(
                    "skylight '{skylight_id}': its {element_name} idref '{parent_id}' \
                     matches no parsed {parent_kind}, so the skylight's interior \
                     zone cannot be derived from it"
                )
                .into(),
            )
        })
}

fn parse_boundary(
    node: &XmlNode,
    boundary_type: BoundaryType,
    pitch_absent_ids: &mut Vec<String>,
    default_interior: Option<ZoneRef>,
    default_exterior: Option<ZoneRef>,
    declared_zones: Option<&DeclaredZones>,
) -> Result<Boundary, HpxmlError> {
    let id = element_id(node).unwrap_or_else(|| "unknown".to_string());
    let area_m2 = parse_boundary_area(node, &boundary_type, &id)?;
    let r_value_layers_m2_k_w = parse_nominal_r_layers(node)?;
    let assembly_r_value_primary = parse_value_with_units(
        node.first_descendant(&ASSEMBLY_EFFECTIVE_R_VALUE),
        ValueKind::RValue,
    )?;
    let assembly_r_value_fallback =
        parse_value_with_units(node.first_descendant(&R_VALUE), ValueKind::RValue)?;
    let assembly_r_value_m2_k_w = assembly_r_value_primary.or(assembly_r_value_fallback);
    let material_layers = parse_material_layers(node)?;

    let has_radiant_barrier = node
        .first_descendant(&RADIANT_BARRIER)
        .map(|n| xs_boolean(n, "RadiantBarrier", "Envelope Surface", &id))
        .transpose()?
        .unwrap_or(false);

    // Solar absorptance and emittance from HPXML, validated to [0, 1].
    // Ref: OCHRE hpxml.py:155-158, OCHRE Envelope.py:222.
    let solar_absorptance = parse_value_with_units(node.child(&SOLAR_ABSORPTANCE), ValueKind::Raw)?
        .map(|v| v.clamp(0.0, 1.0));
    let emittance =
        parse_value_with_units(node.child(&EMITTANCE), ValueKind::Raw)?.map(|v| v.clamp(0.0, 1.0));

    // Extract construction metadata for OCHRE LUT matching.
    let (construction_type, finish_type) = extract_construction_metadata(node, &boundary_type)?;
    let insulation_details = extract_insulation_details(node);

    // Surface tilt from HPXML <Pitch> (roofs) or implied by boundary type.
    // Pitch is rise:12 run (US roofing convention); tilt = atan(pitch/12).
    // Ref: OCHRE hpxml.py pitch2deg().
    let interior_type = parse_zone_ref(node.child(&INTERIOR_ADJACENT_TO));
    let exterior_type = parse_zone_ref(node.child(&EXTERIOR_ADJACENT_TO))
        .or_else(|| infer_exterior_zone(&boundary_type));
    let (interior, exterior) = if let Some(declared) = declared_zones {
        let interior = declared
            .resolve_endpoint(node, &INTERIOR_ADJACENT_TO, true, &id, "interior")?
            .or(default_interior)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "boundary '{id}': no interior zone; the boundary names neither its interior adjacency nor a wall to derive it from, and no zone may be substituted for a location the input does not name"
                    )
                    .into(),
                )
            })?;
        let exterior = declared
            .resolve_endpoint(node, &EXTERIOR_ADJACENT_TO, false, &id, "exterior")?
            .or_else(|| {
                infer_exterior_zone(&boundary_type).map(|t| zone_ref_from_legacy_type(&t))
            })
            .or(default_exterior)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "boundary '{id}': no exterior zone; the boundary names neither its exterior adjacency nor a boundary type default"
                    )
                    .into(),
                )
            })?;
        (interior, exterior)
    } else {
        let interior = interior_type
            .as_ref()
            .map(zone_ref_from_legacy_type)
            .or(default_interior)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "boundary '{id}': no interior zone; the boundary names neither its interior adjacency nor a wall to derive it from, and no zone may be substituted for a location the input does not name"
                    )
                    .into(),
                )
            })?;
        let exterior = exterior_type
            .as_ref()
            .map(zone_ref_from_legacy_type)
            .or(default_exterior)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "boundary '{id}': no exterior zone; the boundary names neither its exterior adjacency nor a boundary type default"
                    )
                    .into(),
                )
            })?;
        (interior, exterior)
    };
    let (_, normalized_exterior_type) = rewrite_adjacent_zone_pair(&interior, &exterior);
    let floor_or_ceiling = match node.child(&FLOOR_OR_CEILING) {
        Some(n) => match n.text.trim().to_ascii_lowercase().as_str() {
            "floor" => Some(FloorOrCeiling::Floor),
            "ceiling" => Some(FloorOrCeiling::Ceiling),
            other => {
                return Err(HpxmlError::Parse(
                    format!(
                        "boundary '{id}': unrecognized <FloorOrCeiling> value '{other}'; \
                         expected 'floor' or 'ceiling'"
                    )
                    .into(),
                ));
            }
        },
        None => None,
    };

    let tilt_deg = match boundary_type {
        BoundaryType::Roof => {
            let pitch = parse_value_with_units(node.child(&PITCH), ValueKind::Raw)?;
            let pitch_value = match pitch {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        boundary_id = id,
                        area_m2 = area_m2,
                        interior_zone = ?interior_type,
                        exterior_zone = ?exterior_type,
                        "Roof boundary missing <Pitch> element; defaulting to 4:12 pitch \
                         (~18.4°). HPXML v4.0 does not require <Pitch> — roof slope may be \
                         implied by other building geometry. If inference from gable end \
                         walls is possible it will be applied in a later pass."
                    );
                    // Default to typical residential roof pitch of 4:12 (~18.4°)
                    // rather than 0° (flat). 4:12 is the most common US residential
                    // roof pitch; EnergyPlus PVWatts uses a similar default tilt=20°
                    // (vendors/EnergyPlus/src/EnergyPlus/PVWatts.hh:188).
                    // HPXML v4.0: Roof/Pitch is optional (0..1 per hpxml-elements.md).
                    pitch_absent_ids.push(id.clone());
                    4.0
                }
            };
            #[cfg(feature = "observe")]
            {
                let pitch_source = if pitch.is_some() {
                    "explicit"
                } else {
                    "defaulted"
                };
                tracing::info!(
                    target: "observe",
                    column = "pitch_source",
                    boundary_id = id,
                    pitch_source = pitch_source,
                    pitch_value = pitch_value,
                    tilt_deg = libm::atan(pitch_value / 12.0).to_degrees(),
                );
            }
            Some(libm::atan(pitch_value / 12.0).to_degrees())
        }
        BoundaryType::Wall | BoundaryType::FoundationWall | BoundaryType::RimJoist => Some(90.0),
        // A Floor element is a floor or a ceiling per FloorOrCeiling, and
        // the tilt is the OUTWARD normal's: a floor presents the face its
        // interior zone stands on (the normal points down, 180), a ceiling
        // under the attic presents the face overhead (the normal points up,
        // 0). E+'s ASHRAE Simple interior correlation keys on
        // cos(tilt_outward), so collapsing both to the ceiling's 0 freezes
        // the enhanced coefficient on every floor, where the warm side above
        // the face needs the reduced branch, and the interior beam
        // distribution stops depositing direct beam on floors. An element
        // without FloorOrCeiling takes the adjacency: an exterior attic is
        // above the face (a ceiling), every other exterior zone sits below
        // it (a floor).
        BoundaryType::Floor => Some(match floor_or_ceiling {
            Some(FloorOrCeiling::Ceiling) => 0.0,
            Some(FloorOrCeiling::Floor) => 180.0,
            None if normalized_exterior_type == Some(ZoneType::Attic) => 0.0,
            None => 180.0,
        }),
        BoundaryType::Slab => Some(180.0),
        BoundaryType::Door => Some(90.0),
        BoundaryType::Window => Some(90.0),
        BoundaryType::Skylight => Some(0.0),
        BoundaryType::Other(_) => {
            tracing::warn!("Unknown boundary type; no tilt inferred");
            None
        }
    };

    #[cfg(feature = "observe")]
    if interior_type == Some(ZoneType::Adjacent) || exterior_type == Some(ZoneType::Adjacent) {
        tracing::info!(
            target: "observe",
            column = "adjacent_boundary_rewrite",
            boundary_id = id,
            interior_before = ?interior_type,
            exterior_before = ?exterior_type,
            "interpreted Adjacent zone reference as the explicit adiabatic condition"
        );
    }

    // Adiabatic party-surface classification: an opaque surface whose two
    // sides name the same modelled thermal zone, or either of which is the
    // adiabatic `Adjacent` condition, is a multifamily party surface. Its
    // construction is the `Adjacent*` row, not the same-zone furniture row,
    // so stamp the party name before the endpoint lookup normalization.
    let party_name = match adiabatic_party_zone(
        &boundary_type,
        interior_type.as_ref(),
        exterior_type.as_ref(),
    ) {
        Some(zone) => {
            if boundary_type == BoundaryType::Floor && floor_or_ceiling.is_none() {
                return Err(HpxmlError::MissingField {
                    path: "Floor/FloorOrCeiling",
                    system_kind: "Floor",
                    system_id: id.clone(),
                    reason: "an adiabatic party floor must declare whether it is a floor or \
                             a ceiling: the two face opposite ways and take different \
                             constructions",
                });
            }
            resolve_boundary_name(
                &boundary_type,
                Some(&zone),
                Some(&ZoneType::Adjacent),
                floor_or_ceiling,
            )
            .map(str::to_string)
        }
        None => None,
    };

    // A door whose (stated, inherited, or normalized) zones match takes the
    // party door construction rather than the standard exterior door.
    let lut_boundary_name =
        party_name.or_else(|| door_lut_name_for_endpoints(&boundary_type, &interior, &exterior));

    Ok(Boundary {
        exterior_override: None,
        id,
        boundary_type,
        area_m2,
        azimuth_deg: parse_value_with_units(node.child(&AZIMUTH), ValueKind::Raw)?,
        assembly_r_value_m2_k_w,
        r_value_layers_m2_k_w,
        interior,
        exterior,
        material_layers,
        framing_factor: parse_framing_factor(node, construction_type.as_deref())?,
        construction_type,
        finish_type,
        insulation_details,
        has_radiant_barrier,
        solar_absorptance,
        emittance,
        tilt_deg,
        lut_boundary_name,
        partition_finish: None,
        conductive_door_link: None,
        floor_or_ceiling,
        perimeter_m: None,
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: None,
        slab_spec: None,
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
    })
}

/// The modelled thermal zone of an adiabatic party surface: the non-adjacent
/// zone when either side is `Adjacent`, or the shared zone when both sides
/// name the same modelled thermal zone. `None` for an ordinary surface.
fn adiabatic_party_zone(
    boundary_type: &BoundaryType,
    interior_zone: Option<&ZoneType>,
    exterior_zone: Option<&ZoneType>,
) -> Option<ZoneType> {
    if !matches!(
        boundary_type,
        BoundaryType::Wall
            | BoundaryType::Floor
            | BoundaryType::Roof
            | BoundaryType::FoundationWall
            | BoundaryType::RimJoist
    ) {
        return None;
    }
    match (interior_zone, exterior_zone) {
        (Some(interior), Some(exterior)) => {
            if *interior == ZoneType::Adjacent || *exterior == ZoneType::Adjacent {
                let other = if *interior == ZoneType::Adjacent {
                    exterior
                } else {
                    interior
                };
                Some(if *other == ZoneType::Adjacent {
                    ZoneType::Conditioned
                } else {
                    other.clone()
                })
            } else if interior == exterior && is_modelled_thermal_zone(interior) {
                Some(interior.clone())
            } else {
                None
            }
        }
        (Some(zone), None) | (None, Some(zone)) if *zone == ZoneType::Adjacent => {
            Some(ZoneType::Conditioned)
        }
        _ => None,
    }
}

/// Whether a zone is a modelled thermal zone whose two-sided surface is an
/// adiabatic party surface (the pseudo-zones Ground, Outdoor and Adjacent are
/// not).
fn is_modelled_thermal_zone(zone: &ZoneType) -> bool {
    matches!(
        zone,
        ZoneType::Conditioned | ZoneType::Attic | ZoneType::Garage | ZoneType::Foundation
    )
}

/// The LUT name for a same-zone door from canonical endpoints: `Garage Door`
/// in a garage, `Door` otherwise. Adiabatic party pairs count as same-zone
/// after normalization.
fn door_lut_name_for_endpoints(
    boundary_type: &BoundaryType,
    interior: &ZoneRef,
    exterior: &ZoneRef,
) -> Option<String> {
    if *boundary_type != BoundaryType::Door {
        return None;
    }
    let same_zone = interior == exterior
        || matches!(
            (interior, exterior),
            (ZoneRef::Adiabatic, _) | (_, ZoneRef::Adiabatic)
        );
    if !same_zone {
        return None;
    }
    let zone_type = legacy_type_from_zone_ref(interior)
        .filter(|t| *t != ZoneType::Adjacent)
        .or_else(|| legacy_type_from_zone_ref(exterior).filter(|t| *t != ZoneType::Adjacent));
    Some(
        if zone_type == Some(ZoneType::Garage) {
            "Garage Door"
        } else {
            "Door"
        }
        .to_string(),
    )
}

/// Compute the assembly-level framing fraction from stud geometry per
/// ASHRAE Handbook of Fundamentals 2021, Ch. 27, Table 6. Includes studs,
/// double top plates, single bottom plate, headers, corners, and miscellaneous
/// framing members (sills, blocking, partition intersections).
///
/// - `stud_width_in`: nominal stud width in inches (e.g. 1.5 for 2× lumber)
/// - `stud_spacing_in`: on-center stud spacing in inches (e.g. 16.0)
/// - `wall_height_in`: wall height in inches (default 96.0 for 8 ft)
///
/// Returns the framing fraction clamped to [0.10, 0.35].
///
/// Calibration: the geometric terms (studs + plates) alone give ~0.141 for
/// 2×4 at 16" OC, well below the ASHRAE Table 6 assembly value of 0.23.
/// The misc term captures headers (≈0.04) plus corner/blocking framing and
/// is calibrated to hit the ASHRAE assembly value at 16" OC.
/// The (16/spacing)² scaling approximates the reduced header/corner framing
/// density with wider stud spacing — advanced framing at 24" OC uses lighter
/// headers, 2-stud corners, and single top plates, all of which reduce the
/// assembly fraction below what a fixed constant would predict.
pub(crate) fn assembly_framing_factor(
    stud_width_in: f64,
    stud_spacing_in: f64,
    wall_height_in: f64,
) -> f64 {
    // Stud face fraction — the fraction of wall area covering stud faces.
    let ff_studs = stud_width_in / stud_spacing_in;

    // Top and bottom plate fraction. Standard framing: double top plate
    // (3.0" for 2× lumber) + single bottom plate (1.5") = 3 × stud_width.
    let ff_plates = 3.0 * stud_width_in / wall_height_in;

    // Headers, corners, sills, blocking, and partition intersections.
    // Calibrated to 0.09 at 16" OC to match ASHRAE HoF 2021 Ch. 27 Table 6
    // assembly value of 0.23 for 2×4 wood stud walls:
    //   0.094 (studs) + 0.047 (plates) + 0.09 (misc) = 0.231.
    // The (16/spacing)² scaling reduces the misc term for wider spacing
    // to approximate advanced framing provisions (lighter headers,
    // fewer corner assemblies) that accompany lower stud density.
    let spacing_ratio = 16.0 / stud_spacing_in;
    let ff_misc = 0.09 * (spacing_ratio * spacing_ratio);

    (ff_studs + ff_plates + ff_misc).clamp(0.10, 0.35)
}

/// Parse framing factor from HPXML `<FramingFactor>` element, or derive from
/// `<StudSpacing>` and `<StudWidth>`, or default by construction type.
///
/// ASHRAE Handbook of Fundamentals Ch. 27.3: parallel-path method requires
/// the fraction of wall area that is structural framing.
fn parse_framing_factor(
    node: &XmlNode,
    construction_type: Option<&str>,
) -> Result<Option<f64>, HpxmlError> {
    // Explicit FramingFactor from HPXML
    // Range (0, 1) excludes boundaries: 0.0 = no framing (equivalent to None),
    // 1.0 = all framing (physically impossible for an insulated wall).
    if let Some(ff) = find_descendant_f64(node, &FRAMING_FACTOR, ValueKind::Raw)?
        && ff > 0.0
        && ff < 1.0
    {
        return Ok(Some(ff));
    }

    // Derive assembly framing fraction from stud geometry and wall height.
    // Per ASHRAE HoF 2021 Ch. 27 Table 6: the assembly-level framing fraction
    // includes studs, plates, headers, corners, and miscellaneous members.
    let stud_spacing = find_descendant_f64(node, &STUD_SPACING, ValueKind::Raw)?;
    let stud_width = find_descendant_f64(node, &STUD_WIDTH, ValueKind::Raw)?;
    if let (Some(spacing_in), Some(width_in)) = (stud_spacing, stud_width)
        && spacing_in > 0.0
        && width_in > 0.0
        && width_in < spacing_in
    {
        // WallHeight defaults to 96 in (8 ft) per ASHRAE/HPXML convention.
        // HPXML WallHeight is typically in feet; convert to inches.
        let wall_height_in = match node.child(&WALL_HEIGHT) {
            Some(n) => {
                let raw = n.text_as_f64()?;
                let units_norm = n
                    .attrs
                    .get("units")
                    .or_else(|| n.attrs.get("unit"))
                    .map(|u| normalize_ascii(u));
                let inches = match units_norm.as_deref() {
                    Some("ft") | Some("feet") => raw * 12.0,
                    Some("in") | Some("inch") | Some("inches") => raw,
                    None => raw * 12.0, // HPXML default: feet
                    _ => {
                        tracing::warn!(
                            units = ?units_norm,
                            value = raw,
                            "unrecognized unit for WallHeight; assuming feet"
                        );
                        raw * 12.0
                    }
                };
                if inches <= 0.0 {
                    tracing::warn!(
                        wall_height_in = inches,
                        "WallHeight must be positive; defaulting to 96 in (8 ft)"
                    );
                    96.0
                } else {
                    inches
                }
            }
            None => 96.0,
        };

        return Ok(Some(assembly_framing_factor(
            width_in,
            spacing_in,
            wall_height_in,
        )));
    }

    // Default by construction type per ASHRAE Handbook of Fundamentals.
    // 25% for 16" OC (standard), 22% for 24" OC (advanced framing).
    // HPXML WallType first-child element names.
    //
    // SteelFrame is intentionally excluded from the default branch:
    // ASHRAE HoF 2021 Ch. 27 requires the zone method (series-parallel)
    // for metal framing, not the parallel-path method with softwood
    // conductivity. Without explicit <StudSpacing> and <StudWidth>
    // the zone method cannot be applied, so we return None to prevent
    // the silent use of wood-based parallel-path correction.
    match construction_type {
        Some("WoodStud") => Ok(Some(0.25)),
        Some(other) => {
            tracing::warn!(
                construction_type = other,
                "Unrecognized construction type; no framing fraction applied \
                 (SteelFrame requires explicit StudSpacing/StudWidth for zone method)"
            );
            Ok(None)
        }
        None => Ok(None),
    }
}

fn parse_boundary_area(
    node: &XmlNode,
    boundary_type: &BoundaryType,
    id: &str,
) -> Result<f64, HpxmlError> {
    let area = parse_value_with_units(node.child(&AREA), ValueKind::Area)?;
    let interior = node
        .child(&INTERIOR_ADJACENT_TO)
        .map(|n| n.text.trim().to_string())
        .unwrap_or_default();
    match boundary_type {
        BoundaryType::FoundationWall => {
            if let Some(a) = area {
                if a <= 0.0 {
                    return Err(HpxmlError::Parse(
                        format!("foundation wall '{}' has non-positive area: {}", id, a).into(),
                    ));
                }
                return Ok(a);
            }
            let length = parse_value_with_units(node.child(&LENGTH), ValueKind::Length)?;
            let height = parse_value_with_units(node.child(&HEIGHT), ValueKind::Length)?;
            match (length, height) {
                (Some(l), Some(h)) if l > 0.0 && h > 0.0 => {
                    // HPXML 4.2: FoundationWall/Length = "Total length of foundation wall" [ft];
                    // FoundationWall/Height = "Total height in feet of foundation wall" [ft].
                    // Both are orthogonal horizontal/vertical dimensions of the rectangular
                    // wall face, so Area = Length × Height.
                    let derived = l * h;
                    tracing::debug!(
                        boundary_id = id,
                        length_m = l,
                        height_m = h,
                        derived_area_m2 = derived,
                        "Area element missing; derived from Length × Height"
                    );
                    Ok(derived)
                }
                _ => {
                    tracing::warn!(
                        boundary_id = id,
                        boundary_type = boundary_type_label(boundary_type),
                        "Area element missing; defaulting to 0.0 — heat loss through this surface will be zero"
                    );
                    Ok(0.0)
                }
            }
        }
        BoundaryType::Slab => {
            if let Some(a) = area {
                if a <= 0.0 {
                    return Err(HpxmlError::Parse(
                        format!("slab '{}' has non-positive area: {}", id, a).into(),
                    ));
                }
                return Ok(a);
            }
            Err(HpxmlError::Parse(
                format!("slab in '{interior}' has no Area").into(),
            ))
        }
        _ => {
            let area_m2 = area.ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "{} '{}' is missing required Area element",
                        boundary_type_label(boundary_type),
                        id
                    )
                    .into(),
                )
            })?;
            if area_m2 <= 0.0 {
                return Err(HpxmlError::Parse(
                    format!(
                        "{} '{}' has non-positive area: {}",
                        boundary_type_label(boundary_type),
                        id,
                        area_m2
                    )
                    .into(),
                ));
            }
            Ok(area_m2)
        }
    }
}

fn boundary_type_label(boundary_type: &BoundaryType) -> &str {
    match boundary_type {
        BoundaryType::Wall => "wall",
        BoundaryType::Roof => "roof",
        BoundaryType::Floor => "floor",
        BoundaryType::Window => "window",
        BoundaryType::Skylight => "skylight",
        BoundaryType::Door => "door",
        BoundaryType::FoundationWall => "foundation wall",
        BoundaryType::RimJoist => "rim joist",
        BoundaryType::Slab => "slab",
        BoundaryType::Other(text) => text.as_str(),
    }
}

/// Infer the exterior zone when `<ExteriorAdjacentTo>` is absent.
///
/// HPXML frequently omits this tag for boundary types with unambiguous
/// exterior adjacency (e.g. Roof → outdoor, Slab → ground).
fn infer_exterior_zone(boundary_type: &BoundaryType) -> Option<ZoneType> {
    match boundary_type {
        BoundaryType::Roof
        | BoundaryType::RimJoist
        | BoundaryType::Window
        | BoundaryType::Skylight => Some(ZoneType::Outdoor),
        BoundaryType::Slab => Some(ZoneType::Ground),
        // Floor/FrameFloor: HPXML requires <ExteriorAdjacentTo>, so exterior
        // zone is always parsed from the element rather than inferred here.
        _ => None,
    }
}

/// Extract the foundation wall insulation details string for LUT matching.
///
/// Mirrors OCHRE `get_fnd_wall_insulation` (envelope.py:434-459): "Half R{n}",
/// "R{n}", or "Uninsulated". Read raw IP values (no unit conversion) because
/// the LUT CSV uses IP R-values; `height_m` is the wall's effective height.
///
/// `node` is the FoundationWall associated with the boundary in document order.
fn foundation_wall_insulation_details(
    node: &XmlNode,
    height_m: f64,
) -> Result<Option<String>, HpxmlError> {
    // Sum nominal R-values from insulation layers.
    let mut insulation_layers = Vec::new();
    if let Some(ins) = node.child(&INSULATION) {
        ins.descendants(&LAYER, &mut insulation_layers);
    }
    let mut r_ip: f64 = 0.0;
    for layer in &insulation_layers {
        if let Some(n) = layer.child(&NOMINAL_R_VALUE) {
            r_ip += n.text_as_f64()?;
        }
    }

    let insulation_details = if r_ip > 0.0 {
        // Insulation height from DistanceToBottom - DistanceToTop per layer.
        // These are in the same units as Height (both converted to meters).
        let insulation_height = insulation_layers
            .iter()
            .map(|layer| {
                let dist_bottom = parse_value_with_units(
                    layer.child(&DISTANCE_TO_BOTTOM_OF_INSULATION),
                    ValueKind::Length,
                )?
                .unwrap_or(height_m);
                let dist_top = parse_value_with_units(
                    layer.child(&DISTANCE_TO_TOP_OF_INSULATION),
                    ValueKind::Length,
                )?
                .unwrap_or(0.0);
                Ok(dist_bottom - dist_top)
            })
            .collect::<Result<Vec<_>, HpxmlError>>()?
            .into_iter()
            .reduce(f64::min)
            .unwrap_or(height_m);

        let r_int = r_ip.round() as i32;
        if insulation_height > 0.0 && insulation_height <= height_m / 2.0 {
            format!("Half R{r_int}")
        } else {
            format!("R{r_int}")
        }
    } else {
        "Uninsulated".to_string()
    };

    Ok(Some(insulation_details))
}

/// Split every ground-coupled foundation wall into a below-grade wall and an
/// above-grade outdoor sibling, apportioning the connected slab's exposed
/// perimeter, and reattach the wall's windows and doors to the sibling.
///
/// A non-ground interzonal or same-zone adiabatic wall keeps its full area and
/// adjacency. A ground-coupled wall preserves its exact net opaque area
/// (`A_bg + A_ag == A_net * exposed_fraction`) and subtracts its attached
/// window and door area from the above-grade strip first; a positive
/// subsurface area with no above-grade host fails closed. `exposed_fraction`
/// is the connected slabs' exposed perimeter over the ground-coupled walls'
/// gross length, capped at one, matching OpenStudio-HPXML `geometry.rb`.
fn split_ground_foundation_walls(
    boundaries: &mut Vec<Boundary>,
    windows: &mut [Window],
    door_attachments: &[DoorAttachment],
    wall_nodes: &[&XmlNode],
    wall_indices: &[usize],
    geometries: &[super::slab_thermal::FoundationWallGeometry],
    foundation_name: Option<&str>,
) -> Result<(), HpxmlError> {
    // The exposed perimeter of the connected slab(s) per raw HPXML space.
    // Several spaces can merge into one conditioned thermal zone, but their
    // slabs and foundation walls remain distinct ground-coupling groups.
    let mut slab_perimeter: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    for bd in boundaries.iter() {
        if bd.boundary_type == BoundaryType::Slab
            && let Some(spec) = bd.slab_spec.as_ref()
            && let Some(space) = spec.connected_space.as_ref()
        {
            *slab_perimeter.entry(space.clone()).or_default() += spec.exposed_perimeter_m;
        }
    }
    // The gross length of the ground-coupled walls per raw HPXML space.
    let mut wall_length: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for (slot, &index) in wall_indices.iter().enumerate() {
        if boundaries[index].exterior == ZoneRef::Ground {
            let geometry = &geometries[slot];
            if geometry.effective_height_m > 0.0 && !geometry.interior_adjacent_to.is_empty() {
                *wall_length
                    .entry(geometry.interior_adjacent_to.clone())
                    .or_default() += geometry.gross_area_m2 / geometry.effective_height_m;
            }
        }
    }

    // A declared ground-wall ID must name exactly one parsed surface. A
    // walkout may not generate a sibling, but another wall with the same ID
    // may, and an aperture reference cannot distinguish the two parents.
    let mut id_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for bd in boundaries.iter() {
        *id_counts.entry(bd.id.as_str()).or_default() += 1;
    }
    for (slot, &index) in wall_indices.iter().enumerate() {
        if boundaries[index].exterior != ZoneRef::Ground {
            continue;
        }
        if let Some(id) = element_id(wall_nodes[slot])
            && id_counts.get(id.as_str()).copied() != Some(1)
        {
            return Err(HpxmlError::InvalidField {
                path: "FoundationWall/SystemIdentifier",
                system_kind: "FoundationWall",
                system_id: id.clone(),
                value_received: id,
                reason: "the declared ground-wall ID is shared by multiple parsed surfaces, so \
                         aperture and generated-sibling references are ambiguous"
                    .into(),
            });
        }
    }

    // The parser's unidentified-wall fallback is not a usable aperture
    // reference when more than one surface carries it. Reject that ambiguity
    // before generating siblings: otherwise every matching wall loses the
    // aperture area and the aperture ends up on the last sibling.
    for (slot, &index) in wall_indices.iter().enumerate() {
        if boundaries[index].exterior != ZoneRef::Ground || element_id(wall_nodes[slot]).is_some() {
            continue;
        }
        let id = &boundaries[index].id;
        if id_counts.get(id.as_str()).copied() != Some(1)
            && (windows
                .iter()
                .any(|window| window.attached_to_wall_id.as_deref() == Some(id.as_str()))
                || door_attachments
                    .iter()
                    .any(|attachment| attachment.wall_id == *id))
        {
            return Err(HpxmlError::InvalidField {
                path: "FoundationWall/SystemIdentifier",
                system_kind: "FoundationWall",
                system_id: id.clone(),
                value_received: id.clone(),
                reason: "the unidentified ground-wall fallback ID is shared by multiple parsed \
                         surfaces, so its aperture reference is ambiguous"
                    .into(),
            });
        }
    }

    let mut siblings = Vec::new();
    let mut boundary_ids: std::collections::HashSet<String> =
        boundaries.iter().map(|bd| bd.id.clone()).collect();
    // Only siblings of unidentified walls may be disambiguated by position;
    // declared duplicates were rejected above.
    let mut generated_sibling_ids = std::collections::HashSet::new();
    let mut outdoor_parents: Vec<(String, String)> = Vec::new();
    for (slot, &index) in wall_indices.iter().enumerate() {
        let wall_node = wall_nodes[slot];
        let unidentified = element_id(wall_node).is_none();
        let geometry = &geometries[slot];
        if let Some(name) = foundation_name {
            boundaries[index].construction_type = Some(name.to_string());
        }
        let insulation =
            foundation_wall_insulation_details(wall_node, geometry.effective_height_m)?;
        boundaries[index].insulation_details = insulation;
        if boundaries[index].exterior != ZoneRef::Ground {
            // A non-ground interzonal or same-zone adiabatic foundation wall
            // keeps its full area and adjacency; no ISO 13370 routing.
            boundaries[index].foundation_depth_m = None;
            continue;
        }
        let below_spec = super::foundation_wall_thermal::resolve_foundation_wall_spec(
            wall_node,
            FoundationWallStrip::BelowGrade,
        )?;
        let above_spec = super::foundation_wall_thermal::resolve_foundation_wall_spec(
            wall_node,
            FoundationWallStrip::AboveGrade,
        )?;
        let connected_space = below_spec.connected_space.as_ref();
        let exposed_fraction = match (
            connected_space.and_then(|space| slab_perimeter.get(space)),
            connected_space.and_then(|space| wall_length.get(space)),
        ) {
            (Some(perimeter), Some(length)) if *length > 0.0 => (*perimeter / *length).min(1.0),
            _ => 1.0,
        };
        let height_m = geometry.effective_height_m;
        let below_grade_m = geometry.depth_below_grade_m;
        let gross = boundaries[index].area_m2 + boundaries[index].subsurface_area_m2;
        let net = boundaries[index].area_m2;
        let subsurface = boundaries[index].subsurface_area_m2;
        let below_fraction = if height_m > 0.0 {
            (below_grade_m / height_m).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let net_exposed = net * exposed_fraction;
        let above_gross = gross * exposed_fraction * (1.0 - below_fraction);
        let subsurface_exposed = subsurface * exposed_fraction;
        if subsurface_exposed > above_gross + 1e-9 || (subsurface > 0.0 && above_gross <= 0.0) {
            return Err(HpxmlError::InvalidField {
                path: "FoundationWall",
                system_kind: "FoundationWall",
                system_id: boundaries[index].id.clone(),
                value_received: format!("subsurface {subsurface} m2"),
                reason: "the attached window and door area has no above-grade host on this \
                         foundation wall"
                    .into(),
            });
        }
        let above_net = (above_gross - subsurface_exposed).max(0.0);
        let below_net = (net_exposed - above_net).max(0.0);
        let original_id = boundaries[index].id.clone();
        if below_net > 0.0 && above_gross > 0.0 {
            boundaries[index].area_m2 = below_net;
            boundaries[index].subsurface_area_m2 = 0.0;
            boundaries[index].foundation_depth_m = None;
            boundaries[index].foundation_wall_spec = Some(below_spec);
            let mut sibling = boundaries[index].clone();
            let mut sibling_id = format!("{original_id}__above_grade");
            if unidentified && generated_sibling_ids.contains(&sibling_id) {
                // The parser's fallback ID is not unique. Disambiguate only
                // a repeated generated ID by its stable boundary position;
                // a collision with a declared surface still fails closed.
                sibling_id = format!("{original_id}_{index}__above_grade");
            }
            if !boundary_ids.insert(sibling_id.clone()) {
                return Err(HpxmlError::InvalidField {
                    path: "FoundationWall",
                    system_kind: "FoundationWall",
                    system_id: original_id,
                    value_received: sibling_id,
                    reason: "the generated above-grade sibling ID collides with another boundary"
                        .into(),
                });
            }
            if unidentified {
                generated_sibling_ids.insert(sibling_id.clone());
            }
            sibling.id = sibling_id.clone();
            sibling.area_m2 = above_net;
            sibling.subsurface_area_m2 = subsurface_exposed;
            sibling.exterior = ZoneRef::Outdoor;
            sibling.foundation_depth_m = None;
            sibling.foundation_wall_spec = Some(above_spec);
            apply_default_foundation_finish(&mut sibling);
            siblings.push(sibling);
            outdoor_parents.push((original_id, sibling_id));
        } else if above_gross > 0.0 || below_fraction <= 0.0 {
            // Walkout: the whole wall is above grade.
            boundaries[index].area_m2 = above_net;
            boundaries[index].subsurface_area_m2 = subsurface_exposed;
            boundaries[index].exterior = ZoneRef::Outdoor;
            boundaries[index].foundation_depth_m = None;
            boundaries[index].foundation_wall_spec = Some(above_spec);
            apply_default_foundation_finish(&mut boundaries[index]);
            outdoor_parents.push((original_id.clone(), original_id));
        } else {
            // No above-grade strip is exposed.
            boundaries[index].area_m2 = below_net;
            boundaries[index].subsurface_area_m2 = 0.0;
            boundaries[index].foundation_depth_m = None;
            boundaries[index].foundation_wall_spec = Some(below_spec);
        }
    }

    boundaries.extend(siblings);
    for (wall_id, outdoor_parent_id) in outdoor_parents {
        for window in windows.iter_mut() {
            if window.attached_to_wall_id.as_deref() == Some(wall_id.as_str()) {
                window.attached_to_wall_id = Some(outdoor_parent_id.clone());
            }
        }
        for attachment in door_attachments {
            if attachment.wall_id != wall_id {
                continue;
            }
            if let Some(door) = boundaries.get_mut(attachment.boundary_index) {
                debug_assert_eq!(door.boundary_type, BoundaryType::Door);
                door.exterior = ZoneRef::Outdoor;
            }
        }
    }
    Ok(())
}

/// Give an auto-generated above-grade foundation wall sibling the
/// OpenStudio-HPXML default outside material when the HPXML named none, so the
/// roughness resolution does not warn about a surface the user never declared.
fn apply_default_foundation_finish(boundary: &mut Boundary) {
    if boundary.finish_type.is_none() {
        boundary.finish_type = Some("solid concrete".to_string());
    }
}

/// Extract slab insulation details for LUT matching.
///
/// Mirrors OCHRE `get_slab_insulation` (envelope.py:462-485).
/// Reads `PerimeterInsulation` and `UnderSlabInsulation` from the Slab element
/// to produce format strings like "2ft R10 Perimeter", "R10 Whole Slab", etc.
///
/// All numeric values are raw IP (HPXML native) -- no unit conversion needed
/// since the LUT CSV uses IP values.
fn extract_slab_insulation(node: &XmlNode) -> Result<Option<String>, HpxmlError> {
    let r_perimeter = node
        .path(&[&PERIMETER_INSULATION, &LAYER, &NOMINAL_R_VALUE])
        .map(|n| n.text_as_f64())
        .transpose()?
        .unwrap_or(0.0);
    let r_under = node
        .path(&[&UNDER_SLAB_INSULATION, &LAYER, &NOMINAL_R_VALUE])
        .map(|n| n.text_as_f64())
        .transpose()?
        .unwrap_or(0.0);

    // R >= 100 is OCHRE's threshold for "Minimal" (essentially no insulation modeled).
    // Ref: OCHRE envelope.py:466.
    let insulation = if r_perimeter >= 100.0 && r_under >= 100.0 {
        "Minimal".to_string()
    } else if r_perimeter > 0.0 && r_under <= 0.0 {
        let depth = node
            .path(&[&PERIMETER_INSULATION, &LAYER, &INSULATION_DEPTH])
            .map(|n| n.text_as_f64())
            .transpose()?
            .unwrap_or(0.0);
        let d = depth.round() as i32;
        let r = r_perimeter.round() as i32;
        format!("{d}ft R{r} Perimeter")
    } else if r_perimeter <= 0.0 && r_under > 0.0 {
        let full_width = node
            .path(&[
                &UNDER_SLAB_INSULATION,
                &LAYER,
                &INSULATION_SPANS_ENTIRE_SLAB,
            ])
            .map(|n| {
                xs_boolean(
                    n,
                    "UnderSlabInsulation/Layer/InsulationSpansEntireSlab",
                    "Slab",
                    &element_id(node).unwrap_or_else(|| "unknown".to_string()),
                )
            })
            .transpose()?
            .unwrap_or(false);
        let r = r_under.round() as i32;
        if full_width {
            format!("R{r} Whole Slab")
        } else {
            let width = node
                .path(&[&UNDER_SLAB_INSULATION, &LAYER, &INSULATION_WIDTH])
                .map(|n| n.text_as_f64())
                .transpose()?
                .unwrap_or(0.0);
            let w = width.round() as i32;
            format!("{w}ft R{r} Exterior")
        }
    } else {
        "Uninsulated".to_string()
    };

    Ok(Some(insulation))
}

/// Extract construction type and finish type from HPXML boundary elements.
fn extract_construction_metadata(
    node: &XmlNode,
    boundary_type: &BoundaryType,
) -> Result<(Option<String>, Option<String>), HpxmlError> {
    let metadata = match boundary_type {
        BoundaryType::Wall | BoundaryType::FoundationWall | BoundaryType::RimJoist => {
            let construction_type = node
                .child(&WALL_TYPE)
                .and_then(|wt| wt.children.first())
                .map(|child| child.name.clone());
            // A foundation wall's outside material is its own Type (solid
            // concrete, concrete block, double brick, wood); HPXML gives
            // walls and rim joists a Siding.
            let material_element: &'static super::elements::HpxmlElement =
                if matches!(boundary_type, BoundaryType::FoundationWall) {
                    &TYPE
                } else {
                    &SIDING
                };
            let finish_type = node
                .child(material_element)
                .map(|n| n.text.trim().to_string())
                .filter(|s| !s.is_empty());
            (construction_type, finish_type)
        }
        BoundaryType::Roof => {
            let construction_type = match node.child(&PITCH) {
                Some(p) => {
                    let val = p.text_as_f64()?;
                    Some(if val > 0.0 {
                        "Pitched".to_string()
                    } else {
                        "Flat".to_string()
                    })
                }
                None => None,
            };
            let finish_type = node
                .child(&ROOF_TYPE)
                .map(|n| n.text.trim().to_string())
                .filter(|s| !s.is_empty());
            (construction_type, finish_type)
        }
        BoundaryType::Floor => {
            // <FloorType> child tag name → construction_type
            let construction_type = node
                .child(&FLOOR_TYPE)
                .and_then(|ft| ft.children.first())
                .map(|child| child.name.clone());
            (construction_type, None)
        }
        BoundaryType::Slab => {
            let construction_type = node
                .child(&FOUNDATION_TYPE)
                .and_then(|ft| ft.children.first())
                .map(|child| child.name.clone());
            (construction_type, None)
        }
        BoundaryType::Window | BoundaryType::Skylight | BoundaryType::Door => (None, None),
        BoundaryType::Other(_) => (None, None),
    };
    Ok(metadata)
}

/// Extract insulation details string from nominal R-value layers.
/// Insulation details are only relevant for foundation walls and slabs, which are
/// handled by post-processing in `parse_building_from_node`. All other boundary
/// types get `None` -- OCHRE does not pass insulation_details for walls/roofs/floors.
fn extract_insulation_details(_node: &XmlNode) -> Option<String> {
    None
}

fn parse_material_layers(node: &XmlNode) -> Result<Vec<MaterialLayer>, HpxmlError> {
    let mut layers = Vec::new();
    let mut layer_nodes = Vec::new();
    node.descendants(&LAYER, &mut layer_nodes);

    for layer in layer_nodes {
        let thickness_m = parse_value_with_units(layer.child(&THICKNESS), ValueKind::Length)?;
        let conductivity_w_m_k =
            parse_value_with_units(layer.child(&CONDUCTIVITY), ValueKind::Conductivity)?;
        let density_kg_m3 = parse_value_with_units(layer.child(&DENSITY), ValueKind::Density)?;
        let specific_heat_j_kg_k =
            parse_value_with_units(layer.child(&SPECIFIC_HEAT), ValueKind::SpecificHeat)?;
        let nominal_r_m2_k_w =
            parse_value_with_units(layer.child(&NOMINAL_R_VALUE), ValueKind::RValue)?;

        let conductivity = match (conductivity_w_m_k, thickness_m, nominal_r_m2_k_w) {
            (Some(k), _, _) => Some(k),
            (None, Some(thickness), Some(r)) if r > 0.0 => Some(thickness / r),
            _ => None,
        };

        let Some(thickness_m) = thickness_m else {
            continue;
        };
        let Some(conductivity_w_m_k) = conductivity else {
            continue;
        };

        layers.push(MaterialLayer {
            thickness_m,
            conductivity_w_m_k,
            density_kg_m3: density_kg_m3.unwrap_or(0.0),
            specific_heat_j_kg_k: specific_heat_j_kg_k.unwrap_or(0.0),
        });

        if let Some(cp) = specific_heat_j_kg_k
            && cp > 0.0
        {
            check_specific_heat_plausible(cp, "HPXML material layer")?;
        }
    }

    Ok(layers)
}

/// Parse `<VentilationRate>` from an attic or foundation HPXML node.
///
/// Returns `(ventilation_ach, ventilation_sla)` based on the `UnitofMeasure` attribute.
fn parse_ventilation_rate(node: &XmlNode) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    let Some(vr) = node.child(&VENTILATION_RATE) else {
        return Ok((None, None));
    };
    // The element's own text is the value in the attribute form; an empty
    // container falls through to its nested `<Value>` child below.
    let value = if vr.text.trim().is_empty() && vr.child(&VALUE).is_some() {
        None
    } else {
        Some(vr.text_as_f64()?)
    };
    let unit = vr
        .attrs
        .get("UnitofMeasure")
        .or_else(|| vr.attrs.get("unitofmeasure"))
        .map(|s| normalize_ascii(s));
    match (value, unit.as_deref()) {
        (Some(v), Some("achnatural")) => Ok((Some(v), None)),
        (Some(v), Some("sla")) => Ok((None, Some(v))),
        _ => {
            // If there's a Value child element, try that path too
            let value_node = vr.child(&VALUE).map(|n| n.text_as_f64()).transpose()?;
            let unit_node = vr.child(&UNITOF_MEASURE).map(|n| normalize_ascii(&n.text));
            match (value_node, unit_node.as_deref()) {
                (Some(v), Some("achnatural")) => Ok((Some(v), None)),
                (Some(v), Some("sla")) => Ok((None, Some(v))),
                (_, other) => {
                    if let Some(u) = other {
                        tracing::warn!(
                            ventilation_unit = u,
                            "Unrecognized ventilation rate unit; expected 'ACHnatural' or 'SLA'"
                        );
                    }
                    Ok((None, None))
                }
            }
        }
    }
}

fn garage_node_is_conditioned(node: &XmlNode) -> Result<Option<bool>, HpxmlError> {
    node.path(&[&GARAGE_TYPE, &CONDITIONED])
        .map(|conditioned_node| {
            xs_boolean(
                conditioned_node,
                "Garage/GarageType/Conditioned",
                "Garage",
                &element_id(node).unwrap_or_else(|| "unknown".to_string()),
            )
        })
        .transpose()
}

/// Whether an HPXML `<Foundation>` node's foundation is conditioned: the
/// explicit `<Conditioned>` flag (HPXML 4.x, read under either
/// `<Basement>` or `<Crawlspace>`), else the OCHRE finished-basement
/// inference for a basement (hpxml.py:276-280: total floors above the
/// above-grade floors). A crawlspace with no explicit flag is
/// unconditioned. The choice the type element's child declared names
/// the kind; a child no choice declares reads as the basement form.
fn foundation_node_is_conditioned(
    choice: Option<&'static super::elements::HpxmlElement>,
    ft_child: &XmlNode,
    foundation_id: &str,
    total_conditioned_floors: Option<f64>,
    floors_above_grade: f64,
) -> Result<bool, HpxmlError> {
    let crawlspace = choice.is_some_and(|choice| std::ptr::eq(choice, &CRAWLSPACE));
    let path: &'static str = if crawlspace {
        "Crawlspace/Conditioned"
    } else {
        "Basement/Conditioned"
    };
    let explicit = ft_child
        .child(&CONDITIONED)
        .map(|n| xs_boolean(n, path, "Foundation", foundation_id))
        .transpose()?;
    Ok(match explicit {
        Some(flag) => flag,
        None => {
            choice.is_some_and(|choice| std::ptr::eq(choice, &BASEMENT))
                && total_conditioned_floors.is_some_and(|total| total > floors_above_grade)
        }
    })
}

fn build_zone_map(
    details: &XmlNode,
    conditioned_floor_area_m2: Option<f64>,
    above_grade_floor_area_m2: Option<f64>,
    total_conditioned_floors: Option<f64>,
    floors_above_grade: f64,
    declared_zones: Option<&DeclaredZones>,
) -> Result<ParsedZones, HpxmlError> {
    // A conditioned foundation (finished basement, conditioned crawlspace)
    // merges into the conditioned space per OS-HPXML and builds no zone.
    let mut merged = false;
    let mut conditioned_garage_merged = false;
    let mut zones: HashMap<String, Zone> = HashMap::new();
    let mut declared_ids: HashMap<String, Vec<String>> = HashMap::new();
    let has_declared_zones = declared_zones.is_some();
    if let Some(declared) = declared_zones {
        for zone in &declared.zones {
            if zone.kind == hares_types::SpaceKind::Indoor
                && matches!(
                    zone.key.0.as_str(),
                    LEGACY_ATTIC_ZONE_KEY | LEGACY_GARAGE_ZONE_KEY | LEGACY_FOUNDATION_ZONE_KEY
                )
            {
                return Err(HpxmlError::InvalidField {
                    path: "Zones/Zone/SystemIdentifier",
                    system_kind: "Zone",
                    system_id: zone.key.0.clone(),
                    value_received: zone.key.0.clone(),
                    reason: std::borrow::Cow::Owned(format!(
                        "declared indoor zone key '{}' collides with the legacy auxiliary zone namespace",
                        zone.key.0
                    )),
                });
            }
            zones.insert(zone.key.0.clone(), zone.clone());
        }
    }

    if let Some(enclosure) = details.child(&ENCLOSURE) {
        // Attics
        if let Some(group) = enclosure.child(&ATTICS) {
            for node in group.children_named(&ATTIC) {
                // A non-cavity AtticType names no attic cavity zone: skip
                // the declaration rather than build a phantom zone for the
                // prune to drop.
                let attic_type_child = node.child(&ATTIC_TYPE).and_then(|at| at.children.first());
                if attic_type_child
                    .and_then(|child| child.declared_choice(ATTIC_TYPE_CHOICES))
                    .is_some_and(attic_type_names_no_cavity)
                {
                    continue;
                }

                // Parse both flags unconditionally so malformed boolean
                // text in either fails the parse, whatever the precedence.
                let attic_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
                let vented_explicit = attic_type_child
                    .and_then(|child| child.child(&VENTED))
                    .map(|v| xs_boolean(v, "Attic/AtticType/Attic/Vented", "Attic", &attic_id))
                    .transpose()?;
                let conditioned_explicit = attic_type_child
                    .and_then(|child| child.child(&CONDITIONED))
                    .map(|c| xs_boolean(c, "Attic/AtticType/Attic/Conditioned", "Attic", &attic_id))
                    .transpose()?;

                // OS-HPXML's Vented-first precedence (hpxml.rb:3515-3522):
                // a conditioned attic with no <Vented> merges into the
                // conditioned space and builds no zone, while a present
                // <Vented> keeps its own attic zone either way.
                if vented_explicit.is_none() && conditioned_explicit == Some(true) {
                    continue;
                }

                record_declared_id(&mut declared_ids, "attic", node);

                let floor_area_m2 =
                    parse_value_with_units(node.child(&FLOOR_AREA), ValueKind::Area)?;

                let vented = vented_explicit.unwrap_or(true); // default vented for attics

                let (ventilation_ach, ventilation_sla) = parse_ventilation_rate(node)?;

                tracing::debug!(
                    vented,
                    "build_zone_map creating attic zone from <Attics> group"
                );
                zones.entry("attic".to_string()).or_insert(Zone {
                    key: ZoneKey::from("attic"),
                    kind: SpaceKind::Attic,
                    conditioning: Conditioning::Unconditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2,
                    volume_m3: None,
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented,
                    ventilation_ach,
                    ventilation_sla,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                });
            }
        }

        // Garages
        if let Some(group) = enclosure.child(&GARAGES) {
            for node in group.children_named(&GARAGE) {
                // A conditioned garage merges into the conditioned space,
                // just as its conditioned-garage surfaces do.
                if garage_node_is_conditioned(node)? == Some(true) {
                    conditioned_garage_merged = true;
                    continue;
                }
                record_declared_id(&mut declared_ids, "garage", node);
                let floor_area_m2 =
                    parse_value_with_units(node.child(&FLOOR_AREA), ValueKind::Area)?;
                zones.entry("garage".to_string()).or_insert(Zone {
                    key: ZoneKey::from("garage"),
                    kind: SpaceKind::Garage,
                    conditioning: Conditioning::Unconditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2,
                    volume_m3: None,
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                });
            }
        }

        // Foundations
        if let Some(group) = enclosure.child(&FOUNDATIONS) {
            for node in group.children_named(&FOUNDATION) {
                let floor_area_m2 =
                    parse_value_with_units(node.child(&FLOOR_AREA), ValueKind::Area)?;

                // Determine vented status from <FoundationType>.
                // OCHRE hpxml.py:689-691: crawlspaces default to vented: true,
                // basements default to vented: false.
                let ft_child = node
                    .child(&FOUNDATION_TYPE)
                    .and_then(|ft| ft.children.first());
                let ft_choice =
                    ft_child.and_then(|child| child.declared_choice(FOUNDATION_TYPE_CHOICES));
                let foundation_type = ft_choice.map(|choice| choice.name);

                // A conditioned foundation is part of the conditioned space
                // (OS-HPXML geometry.rb `create_or_get_space`, 1704-1716; the
                // surfaces name it conditioned through `parse_zone_label`) and
                // has no Foundation zone of its own.
                if let Some(child) = ft_child {
                    let foundation_id = element_id(node).unwrap_or_else(|| "unknown".to_string());
                    if foundation_node_is_conditioned(
                        ft_choice,
                        child,
                        &foundation_id,
                        total_conditioned_floors,
                        floors_above_grade,
                    )? {
                        merged = true;
                        continue;
                    }
                }

                // A slab-on-grade, ambient, or above-apartment foundation is
                // ground or an adjacent unit, not a thermal zone (OCHRE
                // hpxml.py:286): it builds no Foundation zone and no phantom
                // entry for the prune to drop silently.
                if ft_choice.is_some_and(foundation_type_names_no_zone) {
                    continue;
                }
                record_declared_id(&mut declared_ids, "foundation", node);

                let vented_explicit = ft_child
                    .and_then(|child| child.child(&VENTED))
                    .map(|v| {
                        xs_boolean(
                            v,
                            "Foundation/FoundationType/Vented",
                            "Foundation",
                            &element_id(node).unwrap_or_else(|| "unknown".to_string()),
                        )
                    })
                    .transpose()?;
                let vented = match ft_choice {
                    Some(choice) if std::ptr::eq(choice, &CRAWLSPACE) => {
                        vented_explicit.unwrap_or(true)
                    }
                    Some(choice) if std::ptr::eq(choice, &BASEMENT) => {
                        vented_explicit.unwrap_or(false)
                    }
                    _ => vented_explicit.unwrap_or(false),
                };
                if vented_explicit.is_none() {
                    tracing::debug!(
                        foundation_type = foundation_type.unwrap_or("unknown"),
                        default_vented = vented,
                        "Foundation zone has no explicit <Vented> element; applying default"
                    );
                }
                #[cfg(feature = "observe")]
                {
                    tracing::debug!(
                        target: "observe",
                        foundation_type = foundation_type.unwrap_or("unknown"),
                        vented,
                    );
                }

                let (ventilation_ach, ventilation_sla) = parse_ventilation_rate(node)?;

                zones.entry("foundation".to_string()).or_insert(Zone {
                    key: ZoneKey::from("foundation"),
                    kind: SpaceKind::Foundation,
                    conditioning: Conditioning::Unconditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2,
                    volume_m3: None,
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented,
                    ventilation_ach,
                    ventilation_sla,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                });
            }
        }
    }

    // The conditioned zone. A merged conditioned foundation is part of it
    // (OS-HPXML geometry.rb `create_or_get_space`, 1704-1716), so its floor
    // area is the HPXML ConditionedFloorArea, the basement's included
    // (OCHRE hpxml.py:253, "indoor + foundation"); otherwise only the
    // above-grade share, the foundation zone holding the rest.
    if !has_declared_zones {
        zones.insert(
            "conditioned".to_string(),
            Zone {
                key: ZoneKey::from("conditioned"),
                kind: SpaceKind::Indoor,
                conditioning: Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: if merged {
                    conditioned_floor_area_m2
                } else {
                    above_grade_floor_area_m2
                },
                volume_m3: None,
                attached_wall_ids: Vec::new(),
                duct_systems: Vec::new(),
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            },
        );
    }

    Ok(ParsedZones {
        zones,
        declared_ids,
        conditioned_foundation_merged: merged,
        conditioned_garage_merged,
    })
}

/// The zone set `build_zone_map` builds, with the parse-time provenance its
/// prune diagnostics need: the declared `SystemIdentifier` IDs each zone key
/// was built from, in document order. The IDs live here rather than on
/// [`Zone`], which models thermal state, not document provenance.
struct ParsedZones {
    zones: HashMap<String, Zone>,
    declared_ids: HashMap<String, Vec<String>>,
    /// A conditioned foundation (finished basement, conditioned crawlspace)
    /// merged into the conditioned space and left no zone of its own.
    conditioned_foundation_merged: bool,
    /// A `<Garage>` declaration with `<GarageType><Conditioned>true</Conditioned>`
    /// merged into the conditioned space and left no Garage zone of its own.
    conditioned_garage_merged: bool,
}

/// Records the node's declared `SystemIdentifier` id under its zone key, in
/// document order. A declaration without a `SystemIdentifier` contributes
/// nothing; its dropped-zone warning names the zone alone.
fn record_declared_id(
    declared_ids: &mut HashMap<String, Vec<String>>,
    zone_key: &str,
    node: &XmlNode,
) {
    if let Some(id) = element_id(node) {
        declared_ids
            .entry(zone_key.to_string())
            .or_default()
            .push(id);
    }
}

/// AtticType choices that name no attic cavity zone: a flat roof sits
/// directly on the ceiling below, a below-apartment attic is the adjacent
/// unit's ceiling space, and a cathedral ceiling's cavity is the
/// conditioned space's own roof. None carries an attic roof, so OCHRE
/// builds no attic zone for it (hpxml.py:577 gates the attic zone on an
/// "Attic Roof" boundary existing).
fn attic_type_names_no_cavity(choice: &HpxmlElement) -> bool {
    std::ptr::eq(choice, &FLAT_ROOF)
        || std::ptr::eq(choice, &BELOW_APARTMENT)
        || std::ptr::eq(choice, &CATHEDRAL_CEILING)
}

/// FoundationType choices that name no foundation thermal zone: a
/// slab-on-grade, ambient, or above-apartment foundation is ground or an
/// adjacent unit, not a zone (OCHRE hpxml.py:286).
fn foundation_type_names_no_zone(choice: &HpxmlElement) -> bool {
    std::ptr::eq(choice, &SLAB_ON_GRADE)
        || std::ptr::eq(choice, &AMBIENT)
        || std::ptr::eq(choice, &ABOVE_APARTMENT)
}

/// Whether a declared Attic, Garage, or Foundation zone carries nothing the
/// model can use: no floor area, no ducts running in it, and no enclosure
/// surface touching it. With no surface adjacent to it the zone has no
/// geometry and is no zone (OCHRE builds zones from the locations surfaces
/// name, geometry.rb:1738 `create_or_get_space`).
fn zone_is_empty(zone: &Zone, boundaries: &[Boundary]) -> bool {
    matches!(
        zone.kind,
        SpaceKind::Attic | SpaceKind::Garage | SpaceKind::Foundation
    ) && zone.floor_area_m2.is_none()
        && zone.duct_systems.is_empty()
        && !boundaries
            .iter()
            .any(|b| b.interior.is_modelled(&zone.key.0) || b.exterior.is_modelled(&zone.key.0))
}

/// The `" declared as SystemIdentifier 'A'"` (or plural) phrase naming a
/// dropped zone's declarations; empty when the document declared no
/// `SystemIdentifier`.
fn declared_ids_phrase(declared_ids: &[String]) -> String {
    match declared_ids {
        [] => String::new(),
        [id] => format!(" declared as SystemIdentifier '{id}'"),
        ids => format!(
            " declared as SystemIdentifiers {}",
            ids.iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The structured warning for a dropped declared Attic, Garage, or
/// Foundation zone: it names the zone type and every declared
/// `SystemIdentifier` the zone key was built from, so the document's broken
/// declaration is findable. The parse pushes it and `tracing` reports it;
/// without it a declared zone would disappear silently.
fn dropped_thermal_zone_warning(kind: SpaceKind, declared_ids: &[String]) -> Warning {
    let type_name = match kind {
        SpaceKind::Attic => "Attic",
        SpaceKind::Garage => "Garage",
        SpaceKind::Foundation => "Foundation",
        SpaceKind::Indoor => "Indoor",
    };
    Warning::new(
        "hpxml",
        format!(
            "the declared {type_name} zone{} has no floor area, no ducts, and no touching \
             surfaces; the empty declared zone is dropped",
            declared_ids_phrase(declared_ids),
        ),
    )
}

/// The canonical warning for a dropped declared Foundation zone, built by
/// both the parse's prune path and `check_foundation_zone_invariant` so the
/// two are one equal `Warning` (`Warning: PartialEq`) and the dwelling's
/// warning log carries exactly one.
fn dropped_foundation_zone_warning(foundation_name: &str, declared_ids: &[String]) -> Warning {
    Warning::new(
        "hpxml",
        format!(
            "foundation type '{foundation_name}'{} has no Foundation thermal zone; the declared \
             zone has no floor area, no ducts, and no touching surfaces, so foundation thermal \
             mass is absent from the RC network",
            declared_ids_phrase(declared_ids),
        ),
    )
}

/// Reports every declared Attic, Garage, or Foundation zone the prune is
/// about to drop: one structured warning (and a `tracing` line) per dropped
/// zone, pushed before `zones.retain`. The zone keys sort first, so the
/// warning order never depends on `HashMap` iteration order. A dropped
/// Foundation shares `dropped_foundation_zone_warning` with
/// `check_foundation_zone_invariant`, so the dwelling's warning log carries
/// exactly one foundation warning.
fn report_empty_declared_zones(
    zones: &HashMap<String, Zone>,
    boundaries: &[Boundary],
    declared_ids: &HashMap<String, Vec<String>>,
    foundation_name: Option<&str>,
    warnings: &mut Vec<Warning>,
) {
    let mut dropped: Vec<(&String, &Zone)> = zones
        .iter()
        .filter(|(_, zone)| zone_is_empty(zone, boundaries))
        .collect();
    dropped.sort_unstable_by_key(|(key, _)| *key);
    for (key, zone) in dropped {
        let declared = declared_ids.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let warning = if zone.kind == SpaceKind::Foundation {
            // The zone's own foundation type: `foundation_name` reads the
            // first Foundation node, which is the one that built the zone in
            // every single-foundation document. A zone built by a later node
            // while the first names no zone falls back to the generic
            // warning; the invariant stays silent either way.
            foundation_name
                .map(|name| dropped_foundation_zone_warning(name, declared))
                .unwrap_or_else(|| dropped_thermal_zone_warning(zone.kind, declared))
        } else {
            dropped_thermal_zone_warning(zone.kind, declared)
        };
        tracing::warn!(
            zone = %key,
            zone_kind = ?zone.kind,
            declared_ids = ?declared,
            "dropping a declared thermal zone with no floor area, no ducts, and no \
             touching surfaces"
        );
        warnings.push(warning);
    }
}

fn ensure_referenced_zones_exist(
    boundaries: &[Boundary],
    zones: &mut HashMap<String, Zone>,
) -> Result<(), HpxmlError> {
    for boundary in boundaries {
        for zone_ref in [&boundary.interior, &boundary.exterior] {
            let ZoneRef::Modelled(key) = zone_ref else {
                continue;
            };
            let legacy_type = match key.0.as_str() {
                LEGACY_ATTIC_ZONE_KEY => ZoneType::Attic,
                LEGACY_GARAGE_ZONE_KEY => ZoneType::Garage,
                LEGACY_FOUNDATION_ZONE_KEY => ZoneType::Foundation,
                _ => continue,
            };
            if let Some(existing) = zones.get(&key.0)
                && !zone_matches_legacy_type(existing, &legacy_type)
            {
                return Err(HpxmlError::InvalidField {
                    path: "Enclosure/Boundaries/Boundary/InteriorAdjacentTo",
                    system_kind: "Zone",
                    system_id: key.0.clone(),
                    value_received: key.0.clone(),
                    reason: std::borrow::Cow::Owned(format!(
                        "zone key '{}' is referenced as {} but is declared as another zone kind",
                        key.0,
                        legacy_type.label()
                    )),
                });
            }
            let vented = matches!(legacy_type, ZoneType::Attic);
            let Some((zone_key, kind, conditioning)) = legacy_zone_identity(&legacy_type) else {
                continue;
            };
            zones.entry(key.0.clone()).or_insert_with(|| {
                tracing::debug!(
                    zone_key = %key,
                    vented,
                    "ensure_referenced_zones_exist creating zone"
                );
                Zone {
                    key: zone_key.clone(),
                    kind,
                    conditioning,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: None,
                    volume_m3: None,
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }
            });
        }
    }
    Ok(())
}

fn assign_walls_to_zones(boundaries: &[Boundary], zones: &mut HashMap<String, Zone>) {
    for boundary in boundaries {
        if !matches!(
            boundary.boundary_type,
            BoundaryType::Wall | BoundaryType::FoundationWall
        ) {
            continue;
        }
        for zone_ref in [&boundary.interior, &boundary.exterior] {
            if let Some(key) = zone_ref.as_modelled_key()
                && let Some(zone) = zones.get_mut(&key.0)
                && !zone.attached_wall_ids.iter().any(|id| id == &boundary.id)
            {
                zone.attached_wall_ids.push(boundary.id.clone());
            }
        }
    }
}

/// One located child `<Ducts>` with the parsed metadata apportionment and
/// insertion both read. Owned so no XML reference escapes the child loop.
struct ParsedDuct {
    id: String,
    /// The normalized `<DuctType>` text the leakage maps are keyed by.
    duct_type_text: String,
    duct_type: DuctType,
    insulation_r_value_m2_k_w: Option<f64>,
    effective_r_value_m2_k_w: Option<f64>,
    /// `<DuctSurfaceArea>` scaled by `surface_area_multiplier`, or the raw
    /// parsed area bitwise when the multiplier is `1.0`.
    effective_surface_area_m2: Option<f64>,
    fraction_duct_area: Option<f64>,
    surface_area_multiplier: f64,
    /// The `<DuctLocation>` text as written, for the nonthermal warning.
    raw_location: String,
    classified: ClassifiedDuctLocation,
}

/// One child `<Ducts>` retained in document order: an omitted location
/// (warned and skipped at emission) or a located duct. Retaining the omitted
/// entries keeps the omitted-location and nonthermal warnings in exact
/// document order.
enum PreparedDuct {
    OmittedLocation { id: String },
    Located(ParsedDuct),
}

/// The `InvalidField` for a duct geometry value outside its validated range.
fn invalid_duct_geometry(
    duct_id: &str,
    path: &'static str,
    value: f64,
    reason: &'static str,
) -> HpxmlError {
    HpxmlError::InvalidField {
        path,
        system_kind: "Ducts",
        system_id: duct_id.to_string(),
        value_received: format!("{value}"),
        reason: std::borrow::Cow::Borrowed(reason),
    }
}

fn parse_duct_systems(
    details: &XmlNode,
    zones: &mut HashMap<String, Zone>,
    parse_warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    let mut hvac_distribution_nodes = Vec::new();
    details.descendants(&HVAC_DISTRIBUTION, &mut hvac_distribution_nodes);
    let mut air_dist_nodes = Vec::new();
    for hvac_distribution in &hvac_distribution_nodes {
        let hvac_distribution_id =
            element_id(hvac_distribution).unwrap_or_else(|| "unknown".to_string());
        let mut nested = Vec::new();
        hvac_distribution.descendants(&AIR_DISTRIBUTION, &mut nested);
        for air_dist in nested {
            let air_distribution_id =
                element_id(air_dist).unwrap_or_else(|| hvac_distribution_id.clone());
            air_dist_nodes.push((air_dist, air_distribution_id));
        }
    }
    for (air_dist, air_distribution_id) in air_dist_nodes {
        let leakage = parse_air_distribution_leakage(air_dist)?;
        let mut child_ducts = Vec::new();
        air_dist.descendants(&DUCTS, &mut child_ducts);

        // Pass 1: parse and validate every child in document order, retaining
        // omitted-location entries so the later warnings stay ordered.
        let mut prepared: Vec<PreparedDuct> = Vec::with_capacity(child_ducts.len());
        for duct_node in child_ducts {
            let id = element_id(duct_node).unwrap_or_else(|| "unknown".to_string());
            let duct_type_text = duct_node
                .first_descendant(&DUCT_TYPE)
                .map(|n| normalize_ascii(&n.text))
                .unwrap_or_default();

            let insulation_primary = parse_value_with_units(
                duct_node.first_descendant(&DUCT_INSULATION_R_VALUE),
                ValueKind::RValue,
            )?;
            let insulation_fallback = parse_value_with_units(
                duct_node.first_descendant(&INSULATION_R_VALUE),
                ValueKind::RValue,
            )?;
            let insulation_r_value_m2_k_w = insulation_primary.or(insulation_fallback);

            let effective_r_value_m2_k_w = parse_value_with_units(
                duct_node.first_descendant(&DUCT_EFFECTIVE_R_VALUE),
                ValueKind::RValue,
            )?;
            if let Some(r_eff) = effective_r_value_m2_k_w
                && !(r_eff.is_finite() && r_eff > 0.0)
            {
                return Err(invalid_duct_geometry(
                    &id,
                    "Ducts/DuctEffectiveRValue",
                    r_eff,
                    "DuctEffectiveRValue must be a finite, positive R-value",
                ));
            }

            let surface_area_m2 = parse_value_with_units(
                duct_node.first_descendant(&DUCT_SURFACE_AREA),
                ValueKind::Area,
            )?;
            if let Some(area) = surface_area_m2
                && !(area.is_finite() && area >= 0.0)
            {
                return Err(invalid_duct_geometry(
                    &id,
                    "Ducts/DuctSurfaceArea",
                    area,
                    "DuctSurfaceArea must be a finite, non-negative area",
                ));
            }

            let fraction_duct_area = parse_value_with_units(
                duct_node.first_descendant(&FRACTION_DUCT_AREA),
                ValueKind::Raw,
            )?;
            if let Some(fraction) = fraction_duct_area
                && !(fraction.is_finite() && (0.0..=1.0).contains(&fraction))
            {
                return Err(invalid_duct_geometry(
                    &id,
                    "Ducts/FractionDuctArea",
                    fraction,
                    "FractionDuctArea must be a finite fraction in [0, 1]",
                ));
            }

            let surface_area_multiplier = parse_value_with_units(
                duct_node.first_descendant(&DUCT_SURFACE_AREA_MULTIPLIER),
                ValueKind::Raw,
            )?
            .unwrap_or(1.0);
            if !(surface_area_multiplier.is_finite() && surface_area_multiplier >= 0.0) {
                return Err(invalid_duct_geometry(
                    &id,
                    "Ducts/extension/DuctSurfaceAreaMultiplier",
                    surface_area_multiplier,
                    "DuctSurfaceAreaMultiplier must be a finite, non-negative number",
                ));
            }

            // The multiplier `1.0` branch is a bitwise passthrough: an absent
            // or unit multiplier leaves every golden area exactly as the unit
            // conversion produced it, with no extra multiply.
            let effective_surface_area_m2 = surface_area_m2.map(|area| {
                if surface_area_multiplier == 1.0 {
                    area
                } else {
                    area * surface_area_multiplier
                }
            });
            if let Some(effective) = effective_surface_area_m2
                && !(effective.is_finite() && effective >= 0.0)
            {
                return Err(invalid_duct_geometry(
                    &id,
                    "Ducts/DuctSurfaceArea",
                    effective,
                    "the effective duct surface area (DuctSurfaceArea * \
                     DuctSurfaceAreaMultiplier) must be finite and non-negative",
                ));
            }

            let duct_type = duct_node
                .first_descendant(&DUCT_TYPE)
                .map(|n| match normalize_ascii(&n.text).as_str() {
                    "supply" => DuctType::Supply,
                    "return" => DuctType::Return,
                    other => {
                        tracing::warn!(
                            duct_type = other,
                            "Unrecognized duct type; defaulting to Unknown"
                        );
                        DuctType::Unknown
                    }
                })
                .unwrap_or(DuctType::Unknown);

            // `<DuctLocation>` is the current HPXML element; the legacy
            // `<Location>` is read only when it is absent. A present but
            // empty element is a value, not an absence, so the other element
            // is never consulted once the first is found.
            let location_text = duct_node
                .first_descendant(&DUCT_LOCATION)
                .or_else(|| duct_node.first_descendant(&LOCATION))
                .map(|n| n.text.trim().to_string());

            let Some(raw_location) = location_text else {
                prepared.push(PreparedDuct::OmittedLocation { id });
                continue;
            };

            let Some(classified) = classify_duct_location(&raw_location) else {
                return Err(HpxmlError::InvalidField {
                    path: "Ducts/DuctLocation",
                    system_kind: "Ducts",
                    system_id: id,
                    value_received: raw_location,
                    reason: std::borrow::Cow::Borrowed("unrecognized HPXML DuctLocation value"),
                });
            };

            prepared.push(PreparedDuct::Located(ParsedDuct {
                id,
                duct_type_text,
                duct_type,
                insulation_r_value_m2_k_w,
                effective_r_value_m2_k_w,
                effective_surface_area_m2,
                fraction_duct_area,
                surface_area_multiplier,
                raw_location,
                classified,
            }));
        }

        // Pass 2: apportion the distribution's per-side leakage across its
        // participating children.
        let shares = apportion_duct_leakage(&prepared, &leakage, &air_distribution_id)?;

        // Pass 3: emit the omitted-location and nonthermal warnings in exact
        // document order and insert each modeled duct with its apportioned
        // share.
        for (entry, (leakage_fraction, leakage_cfm25)) in prepared.iter().zip(shares) {
            let duct = match entry {
                PreparedDuct::OmittedLocation { id } => {
                    parse_warnings.push(Warning::new(
                        "hpxml",
                        format!(
                            "duct '{id}' omits DuctLocation; no location default is applied, \
                             so the duct is excluded from ASHRAE 152 DSE"
                        ),
                    ));
                    continue;
                }
                PreparedDuct::Located(duct) => duct,
            };

            if !is_modelled_thermal_zone(&duct.classified.zone_type) {
                parse_warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "duct '{}' has DuctLocation '{}'; this location has no modeled \
                         thermal zone, so the duct is excluded from ASHRAE 152 DSE",
                        duct.id, duct.raw_location
                    ),
                ));
                continue;
            }

            // A modeled location resolves its legacy canonical key first;
            // otherwise it matches exactly one declared zone of the
            // classified zone type, failing closed on zero or multiple
            // candidates.
            let key = zone_key(&duct.classified.zone_type);
            let key = if zones
                .get(&key)
                .is_some_and(|zone| zone_matches_legacy_type(zone, &duct.classified.zone_type))
            {
                key
            } else {
                let mut candidates: Vec<String> = zones
                    .iter()
                    .filter(|(_, zone)| zone_matches_legacy_type(zone, &duct.classified.zone_type))
                    .map(|(candidate, _)| candidate.clone())
                    .collect();
                candidates.sort();
                match candidates.len() {
                    0 => {
                        return Err(HpxmlError::InvalidField {
                            path: "Ducts/DuctLocation",
                            system_kind: "Ducts",
                            system_id: duct.id.clone(),
                            value_received: duct.raw_location.clone(),
                            reason: std::borrow::Cow::Owned(format!(
                                "the building models no '{key}' thermal zone for this duct location"
                            )),
                        });
                    }
                    1 => candidates.remove(0),
                    _ => {
                        return Err(HpxmlError::InvalidField {
                            path: "Ducts/DuctLocation",
                            system_kind: "Ducts",
                            system_id: duct.id.clone(),
                            value_received: duct.raw_location.clone(),
                            reason: std::borrow::Cow::Owned(format!(
                                "the duct location matches multiple modelled zones ({}) and is ambiguous",
                                candidates.join(", ")
                            )),
                        });
                    }
                }
            };
            let Some(zone) = zones.get_mut(&key) else {
                return Err(HpxmlError::InvalidField {
                    path: "Ducts/DuctLocation",
                    system_kind: "Ducts",
                    system_id: duct.id.clone(),
                    value_received: duct.raw_location.clone(),
                    reason: std::borrow::Cow::Owned(format!(
                        "the building models no '{key}' thermal zone for this duct location"
                    )),
                });
            };
            zone.duct_systems.push(DuctSystem {
                id: duct.id.clone(),
                leakage_fraction,
                leakage_cfm25,
                insulation_r_value_m2_k_w: duct.insulation_r_value_m2_k_w,
                effective_r_value_m2_k_w: duct.effective_r_value_m2_k_w,
                surface_area_m2: duct.effective_surface_area_m2,
                location: duct.classified.location.clone(),
                duct_type: duct.duct_type,
            });
        }
    }
    Ok(())
}

/// The participating `(index, duct)` pairs for one duct-type group: every
/// outside-conditioned child when one exists (including nonthermal locations,
/// which participate in the denominator before the nonthermal warn-and-skip),
/// otherwise every inside-conditioned child. Conditioned siblings outside the
/// pool keep `(None, None)`.
fn select_duct_pool<'a>(group: &[(usize, &'a ParsedDuct)]) -> Vec<(usize, &'a ParsedDuct)> {
    let mut outside = Vec::new();
    let mut inside = Vec::new();
    for &(index, duct) in group {
        if duct.classified.location == DuctLocation::OutsideConditionedSpace {
            outside.push((index, duct));
        } else {
            inside.push((index, duct));
        }
    }
    if outside.is_empty() { inside } else { outside }
}

/// The path of the geometry field that makes a single duct's effective weight
/// explicitly zero, or `None` when no present field is zero.
fn explicit_zero_weight_path(duct: &ParsedDuct) -> Option<&'static str> {
    if duct.surface_area_multiplier == 0.0 {
        Some("Ducts/extension/DuctSurfaceAreaMultiplier")
    } else if duct.effective_surface_area_m2 == Some(0.0) {
        Some("Ducts/DuctSurfaceArea")
    } else if duct.effective_surface_area_m2.is_none() && duct.fraction_duct_area == Some(0.0) {
        Some("Ducts/FractionDuctArea")
    } else {
        None
    }
}

/// The apportionment weights for a pool of two or more ducts, using strict
/// one-way basis selection: if any pool member declares an explicit area,
/// every member must, and the weights are effective areas; otherwise every
/// member must declare a fraction, and the weights are `fraction * multiplier`.
/// A missing basis fails closed rather than silently mixing the two.
fn duct_apportionment_weights(pool: &[(usize, &ParsedDuct)]) -> Result<Vec<f64>, HpxmlError> {
    let any_area = pool
        .iter()
        .any(|(_, duct)| duct.effective_surface_area_m2.is_some());
    let mut weights = Vec::with_capacity(pool.len());
    if any_area {
        for (_, duct) in pool {
            let Some(area) = duct.effective_surface_area_m2 else {
                return Err(HpxmlError::MissingField {
                    path: "Ducts/DuctSurfaceArea",
                    system_kind: "Ducts",
                    system_id: duct.id.clone(),
                    reason: "an explicit <DuctSurfaceArea> on a sibling duct requires \
                             <DuctSurfaceArea> on every sibling in the same \
                             AirDistribution side, so leakage is apportioned by area and \
                             never by rounded <FractionDuctArea>",
                });
            };
            weights.push(area);
        }
    } else {
        for (_, duct) in pool {
            let Some(fraction) = duct.fraction_duct_area else {
                return Err(HpxmlError::MissingField {
                    path: "Ducts/FractionDuctArea",
                    system_kind: "Ducts",
                    system_id: duct.id.clone(),
                    reason: "<FractionDuctArea> is required on every sibling duct when no \
                             sibling in the same AirDistribution side declares \
                             <DuctSurfaceArea>",
                });
            };
            // `fraction` is validated in [0, 1] and the multiplier is
            // validated finite and non-negative, so the product is finite and
            // non-negative; only the sum can overflow, which the caller's
            // total-weight check rejects.
            weights.push(fraction * duct.surface_area_multiplier);
        }
    }
    Ok(weights)
}

/// One duct's assigned `(leakage_fraction, leakage_cfm25)` share of its
/// distribution's measurement.
type DuctLeakageShare = (Option<f64>, Option<f64>);

/// Apportion one `<AirDistribution>`'s leakage independently per normalized
/// duct type (in deterministic `BTreeMap` order, so multi-side failures are
/// order-independent) across each side's participating pool. The returned
/// vector is index-aligned with `ducts`; omitted-location and nonparticipating
/// conditioned entries retain `(None, None)`.
///
/// An explicit zero measurement short-circuits before any area requirement or
/// division, preserving the `Some(0.0)` leakage presence invariant and
/// avoiding `0 / 0`. A single participating duct with positive leakage takes the raw
/// measurement verbatim (no `area / area`), failing closed only on an explicit
/// zero weight. Two or more participants apportion by strict one-way basis
/// selection and fail closed on a missing basis or a non-positive total.
fn apportion_duct_leakage(
    ducts: &[PreparedDuct],
    leakage: &DuctLeakageMaps,
    air_distribution_id: &str,
) -> Result<Vec<DuctLeakageShare>, HpxmlError> {
    let mut shares = vec![(None, None); ducts.len()];
    let mut by_type: BTreeMap<&str, Vec<(usize, &ParsedDuct)>> = BTreeMap::new();
    for (index, entry) in ducts.iter().enumerate() {
        if let PreparedDuct::Located(duct) = entry {
            by_type
                .entry(duct.duct_type_text.as_str())
                .or_default()
                .push((index, duct));
        }
    }

    for (duct_type_text, group) in by_type {
        let raw_fraction = leakage.fraction_by_type.get(duct_type_text).copied();
        let raw_cfm25 = leakage.cfm25_by_type.get(duct_type_text).copied();
        if raw_fraction.is_none() && raw_cfm25.is_none() {
            continue;
        }

        let pool = select_duct_pool(&group);

        // Explicit zero (either unit, including both present as zero) is
        // assigned verbatim to every participant, with no geometry
        // requirement and no division.
        if raw_fraction.unwrap_or(0.0) == 0.0 && raw_cfm25.unwrap_or(0.0) == 0.0 {
            for &(index, _) in &pool {
                shares[index] = (raw_fraction, raw_cfm25);
            }
            continue;
        }

        if pool.len() == 1 {
            let (index, duct) = pool[0];
            if let Some(path) = explicit_zero_weight_path(duct) {
                return Err(HpxmlError::InvalidField {
                    path,
                    system_kind: "Ducts",
                    system_id: duct.id.clone(),
                    value_received: "0".to_string(),
                    reason: "a single duct with positive leakage has an explicit zero duct \
                             area, area fraction, or area multiplier, so its full leakage \
                             cannot be assigned"
                        .into(),
                });
            }
            shares[index] = (raw_fraction, raw_cfm25);
            continue;
        }

        let weights = duct_apportionment_weights(&pool)?;
        let total_weight: f64 = weights.iter().sum();
        if !total_weight.is_finite() || total_weight <= 0.0 {
            return Err(HpxmlError::InvalidField {
                path: "AirDistribution",
                system_kind: "AirDistribution",
                system_id: air_distribution_id.to_string(),
                value_received: format!("{total_weight}"),
                reason: "the duct apportionment weights for this AirDistribution side sum \
                         to zero or a non-finite value, so no leakage share can be assigned"
                    .into(),
            });
        }
        for (&(index, _), weight) in pool.iter().zip(&weights) {
            let share = weight / total_weight;
            shares[index] = (
                raw_fraction.map(|value| value * share),
                raw_cfm25.map(|value| value * share),
            );
        }
    }

    Ok(shares)
}

/// One `<AirDistribution>`'s duct leakage, keyed by duct type: the
/// dimensionless fraction and the raw `CFM25` measurements.
struct DuctLeakageMaps {
    fraction_by_type: HashMap<String, f64>,
    cfm25_by_type: HashMap<String, f64>,
}

/// Parse one `<AirDistribution>`'s `<DuctLeakageMeasurement>` elements into
/// its fractional and `CFM25` leakage maps, keyed by duct type.
///
/// The maps are local to the `<AirDistribution>` so a multi-system building's
/// measurements attach only to that distribution's own child `<Ducts>`.
///
/// Every `<DuctLeakage>` fails closed: `<TotalOrToOutside>`, `<Units>`, and
/// `<Value>` are required, the value must satisfy its unit's range, and a
/// `"total"`-only measurement (no paired `"to outside"` for the same duct
/// type) is rejected rather than silently degrading to the zone's default
/// leakage class. Unit and range validation run before any map insertion so
/// an invalid earlier duplicate cannot be masked by a valid later one.
fn parse_air_distribution_leakage(air_dist: &XmlNode) -> Result<DuctLeakageMaps, HpxmlError> {
    let mut measurements = Vec::new();
    air_dist.descendants(&DUCT_LEAKAGE_MEASUREMENT, &mut measurements);
    let mut leakage = DuctLeakageMaps {
        fraction_by_type: HashMap::new(),
        cfm25_by_type: HashMap::new(),
    };
    // The measurement id of each 'total' audit record. A BTreeMap keeps error
    // reporting deterministic when multiple duct types are total-only.
    let mut total_measurements: BTreeMap<String, String> = BTreeMap::new();
    for meas in &measurements {
        let dtype = meas
            .first_descendant(&DUCT_TYPE)
            .map(|n| normalize_ascii(&n.text))
            .unwrap_or_default();
        let Some(leak_node) = meas.first_descendant(&DUCT_LEAKAGE) else {
            continue;
        };
        let meas_id = element_id(meas).unwrap_or_else(|| "unknown".to_string());

        // TotalOrToOutside first: a paired 'total' audit record (for example
        // with Units='CFM50') warns and skips without failing the parse or
        // overwriting the 'to outside' measurement.
        let Some(total_node) = leak_node.first_descendant(&TOTAL_OR_TO_OUTSIDE) else {
            return Err(HpxmlError::MissingField {
                path: "DuctLeakageMeasurement/DuctLeakage/TotalOrToOutside",
                system_kind: "AirDistribution",
                system_id: meas_id,
                reason: "HPXML requires <TotalOrToOutside> on every <DuctLeakage>; \
                         HARES models the 'to outside' measurement, so its absence \
                         would leave the duct leakage class unstated",
            });
        };
        match normalize_ascii(&total_node.text).as_str() {
            "to outside" => {}
            "total" => {
                tracing::warn!(
                    duct_type = %dtype,
                    measurement_id = %meas_id,
                    "DuctLeakageMeasurement is a 'total' audit record; HARES models \
                     'to outside' duct leakage and ignores the 'total' measurement"
                );
                total_measurements.insert(dtype, meas_id);
                continue;
            }
            other => {
                return Err(HpxmlError::InvalidField {
                    path: "DuctLeakageMeasurement/DuctLeakage/TotalOrToOutside",
                    system_kind: "AirDistribution",
                    system_id: meas_id,
                    value_received: other.to_string(),
                    reason: "must be 'to outside' or 'total' per the HPXML schema".into(),
                });
            }
        }

        let Some(units_node) = leak_node.first_descendant(&UNITS) else {
            return Err(HpxmlError::MissingField {
                path: "DuctLeakageMeasurement/DuctLeakage/Units",
                system_kind: "AirDistribution",
                system_id: meas_id,
                reason: "HPXML requires <Units> on every <DuctLeakage>; without it the \
                         measurement's scale is unknown",
            });
        };
        let units = normalize_ascii(&units_node.text);
        if units.is_empty() {
            return Err(HpxmlError::MissingField {
                path: "DuctLeakageMeasurement/DuctLeakage/Units",
                system_kind: "AirDistribution",
                system_id: meas_id,
                reason: "HPXML requires a non-empty <Units> on every <DuctLeakage>",
            });
        }
        let Some(value_node) = leak_node.first_descendant(&VALUE) else {
            return Err(HpxmlError::MissingField {
                path: "DuctLeakageMeasurement/DuctLeakage/Value",
                system_kind: "AirDistribution",
                system_id: meas_id,
                reason: "HPXML requires <Value> on every <DuctLeakage>",
            });
        };
        let value = value_node.text_as_f64()?;

        match units.as_str() {
            "percent" | "fraction" => {
                let fraction = parse_duct_leakage_fraction(value, &units, &meas_id)?;
                if let Some(existing) = leakage.fraction_by_type.get(&dtype) {
                    tracing::warn!(
                        duct_type = %dtype,
                        existing_value = %existing,
                        new_value = %fraction,
                        "Duplicate DuctLeakageMeasurement for duct type; overwriting previous value"
                    );
                }
                leakage.fraction_by_type.insert(dtype.clone(), fraction);
                leakage.cfm25_by_type.remove(&dtype);
            }
            "cfm25" => {
                if !(value.is_finite() && value >= 0.0) {
                    return Err(HpxmlError::InvalidField {
                        path: "DuctLeakageMeasurement/DuctLeakage/Value",
                        system_kind: "AirDistribution",
                        system_id: meas_id,
                        value_received: format!("{value}"),
                        reason: "DuctLeakage with Units='CFM25' must be a finite, \
                                 non-negative airflow"
                            .into(),
                    });
                }
                if let Some(existing) = leakage.cfm25_by_type.get(&dtype) {
                    tracing::warn!(
                        duct_type = %dtype,
                        existing_cfm25 = %existing,
                        new_cfm25 = %value,
                        "Duplicate DuctLeakageMeasurement for duct type; overwriting previous value"
                    );
                }
                leakage.cfm25_by_type.insert(dtype.clone(), value);
                leakage.fraction_by_type.remove(&dtype);
            }
            _ => {
                return Err(HpxmlError::UnrecognisedUnit {
                    value,
                    unit: units.clone(),
                    context: format!(
                        "a DuctLeakageMeasurement on duct type '{dtype}' \
                         requires a percent, fraction or cfm25 value"
                    ),
                });
            }
        }
    }

    // A 'total'-only measurement must fail closed: silently falling back to
    // the zone's default leakage class would understate the duct losses.
    for (dtype, meas_id) in total_measurements {
        if !leakage.fraction_by_type.contains_key(&dtype)
            && !leakage.cfm25_by_type.contains_key(&dtype)
        {
            return Err(HpxmlError::InvalidField {
                path: "DuctLeakageMeasurement/DuctLeakage/TotalOrToOutside",
                system_kind: "AirDistribution",
                system_id: meas_id,
                value_received: "total".to_string(),
                reason: "a 'total' DuctLeakageMeasurement requires a paired 'to outside' \
                         measurement for the same duct type; HARES does not model a \
                         'total'-only leakage"
                    .into(),
            });
        }
    }
    Ok(leakage)
}

/// Validate an HPXML `DuctLeakage` fractional value and return it verbatim.
///
/// HPXML `Units='Percent'` is already a dimensionless fraction in `[0, 1)`
/// (HPXML.xsd `DuctLeakageMeasurementType`: "For Percent enter values as a
/// fractional number, i.e. 30% = 0.3"), and OpenStudio-HPXML's Schematron
/// asserts the same strict bound. `Fraction` is a HARES-only compatibility
/// alias for the same unit. No scaling heuristic is applied: a value that
/// does not fit the fraction range is rejected rather than reinterpreted.
fn parse_duct_leakage_fraction(
    value: f64,
    units: &str,
    system_id: &str,
) -> Result<f64, HpxmlError> {
    if value.is_finite() && (0.0..1.0).contains(&value) {
        Ok(value)
    } else {
        Err(HpxmlError::InvalidField {
            path: "DuctLeakageMeasurement/DuctLeakage/Value",
            system_kind: "AirDistribution",
            system_id: system_id.to_string(),
            value_received: format!("{value}"),
            reason: format!(
                "DuctLeakage with Units='{units}' must be a dimensionless fraction in \
                 [0, 1) per HPXML XSD and OpenStudio-HPXML Schematron (for example, \
                 0.12 for 12% leakage, not 12)"
            )
            .into(),
        })
    }
}

fn parse_nominal_r_layers(node: &XmlNode) -> Result<Vec<f64>, HpxmlError> {
    let mut layer_nodes = Vec::new();
    node.descendants(&NOMINAL_R_VALUE, &mut layer_nodes);
    let mut values = Vec::new();
    for layer in &layer_nodes {
        if let Some(v) = parse_value_with_units(Some(layer), ValueKind::RValue)? {
            values.push(v);
        }
    }
    Ok(values)
}

/// OS-HPXML v1.12's zone temperature capacitance multiplier (hpxml.rb:1051):
/// `AdvancedResearchFeatures/TemperatureCapacitanceMultiplier`, a positive
/// number, else 7 (defaults.rb:219-221). The pre-v1.11 element directly under
/// `SimulationControl`, which v1.12 no longer reads, is ignored with a
/// warning.
fn temperature_capacitance_multiplier(
    root: &XmlNode,
    parse_warnings: &mut Vec<Warning>,
) -> Result<f64, HpxmlError> {
    const ELEMENT: &super::elements::HpxmlElement = &TEMPERATURE_CAPACITANCE_MULTIPLIER;
    let Some(control) = root.path(&[&SOFTWARE_INFO, &EXTENSION, &SIMULATION_CONTROL]) else {
        return Ok(hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT);
    };
    if let Some(legacy) = control.child(ELEMENT) {
        parse_warnings.push(Warning::new(
            "hpxml",
            format!(
                "SimulationControl/{} ({}) is ignored, as OS-HPXML v1.12 reads it only \
                 under AdvancedResearchFeatures",
                ELEMENT.name,
                legacy.text.trim()
            ),
        ));
    }
    let Some(node) = control.path(&[&ADVANCED_RESEARCH_FEATURES, ELEMENT]) else {
        return Ok(hares_envelope::boundary_rc::TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT);
    };
    let value = node.text_as_f64()?;
    if value > 0.0 {
        Ok(value)
    } else {
        Err(HpxmlError::Parse(
            format!(
                "AdvancedResearchFeatures/{} must be a positive number, got '{}'",
                ELEMENT.name,
                node.text.trim()
            )
            .into(),
        ))
    }
}

/// `SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/
/// DefrostModelType`. Absent leaves `None`; any text besides the two defined
/// HPXML values fails the parse rather than falling through to a default.
fn defrost_model_type(root: &XmlNode) -> Result<Option<DefrostModelType>, HpxmlError> {
    let Some(node) = root.path(&[
        &SOFTWARE_INFO,
        &EXTENSION,
        &SIMULATION_CONTROL,
        &ADVANCED_RESEARCH_FEATURES,
        &DEFROST_MODEL_TYPE,
    ]) else {
        return Ok(None);
    };
    match normalize_ascii(&node.text).as_str() {
        "standard" => Ok(Some(DefrostModelType::Standard)),
        "advanced" => Ok(Some(DefrostModelType::Advanced)),
        _ => Err(HpxmlError::Parse(
            format!(
                "invalid DefrostModelType value '{}'; allowed values are 'standard' and 'advanced'",
                node.text.trim()
            )
            .into(),
        )),
    }
}

fn find_descendant_f64(
    root: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    kind: ValueKind,
) -> Result<Option<f64>, HpxmlError> {
    match root.first_descendant(element) {
        Some(node) => parse_value_with_units(Some(node), kind),
        None => Ok(None),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ValueKind {
    Raw,
    Area,
    UValue,
    RValue,
    Conductivity,
    Length,
    Density,
    SpecificHeat,
    Temperature,
    Volume,
    Power,
}

/// Parse a conditioned-floor count. A present element whose text is not a
/// finite number fails the parse naming the element and the text: a count
/// declared as `nan` or `inf` is bad input, not an absent one, and the
/// caller's absent-value handling is for a missing element only.
fn parse_floor_count(
    node: Option<&XmlNode>,
    path: &'static str,
) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else {
        return Ok(None);
    };
    let text = node.text.trim();
    let Some(value) = parse_trimmed_f64(text) else {
        return Err(HpxmlError::Parse(
            format!("'{path}' has malformed or non-finite value '{text}'; the count must be a finite number")
                .into(),
        ));
    };
    Ok(Some(value))
}

pub(super) fn parse_value_with_units(
    node: Option<&XmlNode>,
    kind: ValueKind,
) -> Result<Option<f64>, HpxmlError> {
    let Some(node) = node else { return Ok(None) };
    // A present element with unparseable or non-finite text fails closed for
    // every kind instead of silently falling back to a default or autosizing.
    let value = node.text_as_f64()?;
    let units = units_attr(node);

    match kind {
        ValueKind::Raw => Ok(Some(value)),
        ValueKind::Area => convert_area_to_m2(value, units.as_deref()).map(Some),
        ValueKind::UValue => convert_u_to_w_m2_k(value, units.as_deref()).map(Some),
        ValueKind::RValue => convert_r_to_m2_k_w(value, units.as_deref()).map(Some),
        ValueKind::Conductivity => convert_conductivity_to_w_m_k(value, units.as_deref()).map(Some),
        ValueKind::Length => convert_length_to_m(value, units.as_deref()).map(Some),
        ValueKind::Density => convert_density_to_kg_m3(value, units.as_deref()).map(Some),
        ValueKind::SpecificHeat => {
            convert_specific_heat_to_j_kg_k(value, units.as_deref()).map(Some)
        }
        ValueKind::Temperature => convert_temperature_to_c(value, units.as_deref()).map(Some),
        ValueKind::Volume => convert_volume_to_m3(value, units.as_deref()).map(Some),
        ValueKind::Power => {
            convert_power_to_w(value, units.as_deref()).map(|reading| Some(reading.watts))
        }
    }
}

/// A power reading: the SI watts plus the HPXML-native Btu/h equivalent.
#[derive(Clone, Copy, Debug)]
pub(super) struct PowerReading {
    pub(super) watts: f64,
    pub(super) btu_per_hour: f64,
}

/// Parse a power element into SI watts and its HPXML-native Btu/h value.
///
/// The Btu/h channel carries the exact declared value for a default or
/// Btu/h unit and a single watt conversion for a W/kW unit, so a caller
/// that needs the imperial value (the water-heater UA derivation) never
/// round-trips it through watts. An absent element yields `None`; a
/// present element with unparseable or non-finite text, or an unrecognised
/// or ambiguous unit, is an error.
pub(super) fn parse_power_reading(
    node: Option<&XmlNode>,
) -> Result<Option<PowerReading>, HpxmlError> {
    node.map(parse_power_reading_node).transpose()
}

/// Parse a present power element into SI watts and Btu/h, honouring its
/// `units` attribute (or legacy `unit` alias) and failing closed on
/// unparseable text, non-finite values, or unrecognised units.
pub(super) fn parse_power_reading_node(node: &XmlNode) -> Result<PowerReading, HpxmlError> {
    let value = node.text_as_f64()?;
    convert_power_to_w(value, units_attr(node).as_deref())
}

/// The `units` attribute of an element (or its legacy `unit` alias),
/// ASCII-normalized for comparison against the conversion tables.
pub(super) fn units_attr(node: &XmlNode) -> Option<String> {
    node.attrs
        .get("units")
        .or_else(|| node.attrs.get("unit"))
        .map(|s| normalize_ascii(s))
}

pub(super) fn convert_power_to_w(
    value: f64,
    units: Option<&str>,
) -> Result<PowerReading, HpxmlError> {
    let (watts, btu_per_hour) = match units {
        Some("btu/h") | Some("btu/hr") | Some("btuh") | Some("btu/hour") => {
            (conv::power_btu_h_to_w(value), value)
        }
        Some("kbtu/h") | Some("kbtu/hr") | Some("kbtuh") | Some("kbtu/hour") => {
            let btu_per_hour = value * 1000.0;
            (conv::power_btu_h_to_w(btu_per_hour), btu_per_hour)
        }
        Some("w") | Some("watt") | Some("watts") => (value, conv::power_w_to_btu_h(value)),
        Some("kw") | Some("kilowatt") | Some("kilowatts") => {
            let watts = value * 1000.0;
            (watts, conv::power_w_to_btu_h(watts))
        }
        Some(unit) => {
            return Err(HpxmlError::UnrecognisedUnit {
                value,
                unit: unit.to_string(),
                context: "power".to_string(),
            });
        }
        None => (conv::power_btu_h_to_w(value), value),
    };
    if !watts.is_finite() || !btu_per_hour.is_finite() {
        return Err(HpxmlError::Parse(
            format!(
                "power value '{}' overflows finite range after unit conversion",
                value
            )
            .into(),
        ));
    }
    Ok(PowerReading {
        watts,
        btu_per_hour,
    })
}

fn convert_area_to_m2(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("ft2") | Some("ft^2") | Some("ftsq") | Some("ftsq.") | Some("square feet") => {
            Ok(conv::area_ft2_to_m2(value))
        }
        Some("m2") | Some("m^2") | Some("sq m") | Some("square meters") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "area".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Area value has no units attribute; assuming ft² and converting to m²"
            );
            Ok(conv::area_ft2_to_m2(value))
        }
    }
}

fn convert_volume_to_m3(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("ft3") | Some("ft^3") | Some("cubic feet") => Ok(conv::volume_ft3_to_m3(value)),
        Some("gal") | Some("gallon") | Some("gallons") => Ok(conv::volume_gal_to_m3(value)),
        Some("m3") | Some("m^3") | Some("cubic meters") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "volume".to_string(),
        }),
        None => {
            tracing::warn!(
                value,
                "Volume value has no units attribute; assuming ft³ and converting to m³"
            );
            Ok(conv::volume_ft3_to_m3(value))
        }
    }
}

fn convert_u_to_w_m2_k(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("btu/hr-ft2-f")
        | Some("btu/hr-ft^2-f")
        | Some("btu/(h*ft2*f)")
        | Some("btu/(h-ft2-f)") => Ok(conv::u_value_ip_to_si(value)),
        Some("w/(m2*k)") | Some("w/m2-k") | Some("w/m2k") | Some("w/(m^2*k)") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "U-value".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "U-value has no units attribute; assuming BTU/(hr*ft2*F) and converting to W/(m2*K)"
            );
            Ok(conv::u_value_ip_to_si(value))
        }
    }
}

fn convert_r_to_m2_k_w(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("hr-ft2-f/btu") | Some("hr-ft^2-f/btu") | Some("h*ft2*f/btu") => {
            Ok(conv::r_value_ip_to_si(value))
        }
        Some("m2*k/w") | Some("m2k/w") | Some("m^2*k/w") | Some("k*m2/w") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "R-value".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "R-value has no units attribute; assuming hr*ft2*F/BTU and converting to m2*K/W"
            );
            Ok(conv::r_value_ip_to_si(value))
        }
    }
}

fn convert_conductivity_to_w_m_k(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("btu/hr-ft-f") | Some("btu/(h*ft*f)") => {
            Ok(conv::conductivity_btu_h_ft_f_to_w_m_k(value))
        }
        Some("btu-in/hr-ft2-f") | Some("btu in/hr ft2 f") | Some("btu*in/(h*ft2*f)") => {
            Ok(conv::conductivity_btu_in_h_ft2_f_to_w_m_k(value))
        }
        Some("w/(m*k)") | Some("w/m-k") | Some("w/mk") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "conductivity".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Conductivity has no units attribute; assuming BTU*in/(hr*ft2*F) and converting"
            );
            Ok(conv::conductivity_btu_in_h_ft2_f_to_w_m_k(value))
        }
    }
}

fn convert_length_to_m(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("in") | Some("inch") | Some("inches") => Ok(conv::length_in_to_m(value)),
        Some("ft") | Some("feet") => Ok(conv::length_ft_to_m(value)),
        Some("m") | Some("meter") | Some("meters") => Ok(value),
        Some("cm") | Some("centimeters") => Ok(conv::length_cm_to_m(value)),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "length".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Length value has no units attribute; assuming feet and converting to meters"
            );
            Ok(conv::length_ft_to_m(value))
        }
    }
}

fn convert_density_to_kg_m3(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("lb/ft3") | Some("lb/ft^3") | Some("lbm/ft3") => {
            Ok(conv::density_lb_ft3_to_kg_m3(value))
        }
        Some("kg/m3") | Some("kg/m^3") | Some("kg m^-3") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "density".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Density has no units attribute; assuming lb/ft3 and converting"
            );
            Ok(conv::density_lb_ft3_to_kg_m3(value))
        }
    }
}

fn convert_specific_heat_to_j_kg_k(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("btu/lb-f") | Some("btu/(lb*f)") => Ok(conv::specific_heat_btu_lb_f_to_j_kg_k(value)),
        Some("j/(kg*k)") | Some("j/kg-k") | Some("j/kgk") => Ok(value),
        Some("kj/(kg*k)") | Some("kj/kg-k") | Some("kj/kgk") => {
            Ok(conv::specific_heat_kj_kg_k_to_j_kg_k(value))
        }
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "specific heat".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Specific heat has no units attribute; assuming Btu/(lb*F) and converting"
            );
            Ok(conv::specific_heat_btu_lb_f_to_j_kg_k(value))
        }
    }
}

fn convert_temperature_to_c(value: f64, units: Option<&str>) -> Result<f64, HpxmlError> {
    match units {
        Some("F") | Some("f") | Some("degF") | Some("degf") | Some("fahrenheit") => {
            Ok(conv::temperature_f_to_c(value))
        }
        Some("C") | Some("c") | Some("degC") | Some("degc") | Some("celsius") => Ok(value),
        Some(unit) => Err(HpxmlError::UnrecognisedUnit {
            value,
            unit: unit.to_string(),
            context: "temperature".to_string(),
        }),
        None => {
            tracing::debug!(
                value,
                "Temperature value has no units attribute; assuming F and converting to C"
            );
            Ok(conv::temperature_f_to_c(value))
        }
    }
}

/// Extract CFM50 from `<BuildingAirLeakage>` when `UnitofMeasure` is "CFM" or
/// when `<AirLeakage units="CFM50">` appears directly under `AirInfiltrationMeasurement`.
///
/// When the unit is `"CFMnatural"`, the value is converted to a 50 Pa equivalent
/// using [`ach_nat_to_ach50`] (the same power-law conversion applies to CFM rates;
/// it depends only on the pressure ratio and flow exponent).
///
/// Returns `(cfm50, cfm_natural_raw)` where:
/// - `cfm50` is the (possibly converted) value at 50 Pa reference pressure.
/// - `cfm_natural_raw` is the original natural-pressure value when the unit was
///   `"CFMnatural"`, or `None` otherwise.
///
/// Returns `Err(HpxmlError::Parse(...))` when the unit string is unrecognised —
/// the HPXML input is malformed and the user must correct it.
fn parse_air_leakage_cfm50(details: &XmlNode) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    // HPXML 3.x: BuildingAirLeakage wrapper with UnitofMeasure child element.
    let measurement = match details.first_descendant(&AIR_INFILTRATION_MEASUREMENT) {
        Some(m) => m,
        None => return Ok((None, None)),
    };
    if let Some(bal) = measurement.child(&BUILDING_AIR_LEAKAGE) {
        let unit = bal
            .child(&UNITOF_MEASURE)
            .map(|n| normalize_ascii(n.text.trim()));
        if let Some(unit_str) = unit.as_deref() {
            if unit_str == "cfm" {
                let value = bal
                    .child(&AIR_LEAKAGE)
                    .map(XmlNode::text_as_f64)
                    .transpose()?;
                return Ok((value, None));
            }
            if unit_str == "cfmnatural" {
                let raw = bal
                    .child(&AIR_LEAKAGE)
                    .map(XmlNode::text_as_f64)
                    .transpose()?;
                let converted = raw.map(|v| ach_nat_to_ach50(v, NATURAL_TO_50PA_EXPONENT));
                return Ok((converted, raw));
            }
            // Known HPXML UnitofMeasure values that are not CFM/CFMnatural.
            if unit_str == "ach" || unit_str == "achnatural" {
                return Ok((None, None));
            }
            return Err(HpxmlError::Parse(
                format!(
                    "unrecognised UnitofMeasure '{unit_str}' on BuildingAirLeakage -- \
                 expected ACH, CFM, ACHnatural, or CFMnatural"
                )
                .into(),
            ));
        }
        // Absent UnitofMeasure — not a CFM measurement.
        return Ok((None, None));
    }
    // HPXML 4.x: <AirLeakage units="CFM50"> directly under AirInfiltrationMeasurement.
    if let Some(al) = measurement.child(&AIR_LEAKAGE) {
        let unit_attr = al
            .attrs
            .get("units")
            .or_else(|| al.attrs.get("unit"))
            .map(|s| normalize_ascii(s));
        if let Some(unit_str) = unit_attr.as_deref() {
            if matches!(unit_str, "cfm50" | "cfm") {
                return Ok((Some(al.text_as_f64()?), None));
            }
            if unit_str == "cfmnatural" {
                let raw = al.text_as_f64()?;
                let converted = ach_nat_to_ach50(raw, NATURAL_TO_50PA_EXPONENT);
                return Ok((Some(converted), Some(raw)));
            }
            // Known HPXML units="" values that are not CFM50/CFM/CFMnatural.
            if matches!(unit_str, "ach50" | "ach" | "achnatural") {
                return Ok((None, None));
            }
            return Err(HpxmlError::Parse(
                format!(
                    "unrecognised units attribute '{unit_str}' on AirLeakage -- \
                 expected ACH, ACH50, CFM, or CFM50"
                )
                .into(),
            ));
        }
        // No units attribute — not a CFM50 measurement.
        return Ok((None, None));
    }
    Ok((None, None))
}

/// Extract ACH50 from `<BuildingAirLeakage>` when `UnitofMeasure` is "ACH" or
/// absent, or from `<AirLeakage units="ACH50">` / `<AirLeakage units="ACH">`
/// under `AirInfiltrationMeasurement`, or from a bare `<AirLeakage>` value.
///
/// When the unit is `"ACHnatural"`, the value is converted to a 50 Pa equivalent
/// using [`ach_nat_to_ach50`] (ASHRAE 119 / ASTM E779 power law: `ACH50 = ACHnat × (50/4)^n`).
///
/// Returns `(ach50, ach_natural_raw)` where:
/// - `ach50` is the (possibly converted) value at 50 Pa reference pressure.
/// - `ach_natural_raw` is the original natural-pressure value when the unit was
///   `"ACHnatural"`, or `None` otherwise.
///
/// Returns `Err(HpxmlError::Parse(...))` when the unit string is unrecognised — this is
/// a genuine input error that the user must fix; silently dropping the value would cause
/// the home to be modelled with effectively zero infiltration.
fn parse_air_leakage_ach50(details: &XmlNode) -> Result<(Option<f64>, Option<f64>), HpxmlError> {
    // HPXML 3.x: BuildingAirLeakage wrapper with UnitofMeasure child element.
    let measurement = match details.first_descendant(&AIR_INFILTRATION_MEASUREMENT) {
        Some(m) => m,
        None => return Ok((None, None)),
    };
    if let Some(bal) = measurement.child(&BUILDING_AIR_LEAKAGE) {
        let unit = bal
            .child(&UNITOF_MEASURE)
            .map(|n| normalize_ascii(n.text.trim()));
        if let Some(unit_str) = unit.as_deref() {
            if unit_str == "ach" {
                let value = bal
                    .child(&AIR_LEAKAGE)
                    .map(XmlNode::text_as_f64)
                    .transpose()?;
                return Ok((value, None));
            }
            if unit_str == "achnatural" {
                let raw = bal
                    .child(&AIR_LEAKAGE)
                    .map(XmlNode::text_as_f64)
                    .transpose()?;
                let converted = raw.map(|v| ach_nat_to_ach50(v, NATURAL_TO_50PA_EXPONENT));
                return Ok((converted, raw));
            }
            // Known HPXML UnitofMeasure values that are not ACH/ACHnatural.
            if unit_str == "cfm" || unit_str == "cfmnatural" {
                return Ok((None, None));
            }
            return Err(HpxmlError::Parse(
                format!(
                    "unrecognised UnitofMeasure '{unit_str}' on BuildingAirLeakage -- \
                 expected ACH, CFM, ACHnatural, or CFMnatural"
                )
                .into(),
            ));
        }
        // Absent UnitofMeasure — HPXML convention: bare BuildingAirLeakage value is ACH.
        let value = bal
            .child(&AIR_LEAKAGE)
            .map(XmlNode::text_as_f64)
            .transpose()?;
        return Ok((value, None));
    }
    // HPXML 4.x: <AirLeakage units="ACH50"> directly under AirInfiltrationMeasurement,
    // or bare <AirLeakage> with no units attribute (HPXML convention: ACH50 when HousePressure=50).
    if let Some(al) = measurement.child(&AIR_LEAKAGE) {
        let unit_attr = al
            .attrs
            .get("units")
            .or_else(|| al.attrs.get("unit"))
            .map(|s| normalize_ascii(s));
        if let Some(unit_str) = unit_attr.as_deref() {
            if matches!(unit_str, "ach50" | "ach") {
                return Ok((Some(al.text_as_f64()?), None));
            }
            if unit_str == "achnatural" {
                let raw = al.text_as_f64()?;
                let converted = ach_nat_to_ach50(raw, NATURAL_TO_50PA_EXPONENT);
                return Ok((Some(converted), Some(raw)));
            }
            // Known HPXML units="" values that are not ACH50/ACH/ACHnatural.
            if matches!(unit_str, "cfm50" | "cfm" | "cfmnatural") {
                return Ok((None, None));
            }
            return Err(HpxmlError::Parse(
                format!(
                    "unrecognised units attribute '{unit_str}' on AirLeakage -- \
                 expected ACH, ACH50, CFM, or CFM50"
                )
                .into(),
            ));
        }
        // No units attribute — bare value (HPXML convention: ACH50 when HousePressure=50).
        return Ok((Some(al.text_as_f64()?), None));
    }
    Ok((None, None))
}

fn parse_site_type(text: &str) -> Result<SiteType, HpxmlError> {
    match normalize_ascii(text).as_str() {
        "rural" => Ok(SiteType::Rural),
        "suburban" => Ok(SiteType::Suburban),
        "urban" => Ok(SiteType::Urban),
        _ => Err(HpxmlError::Parse(
            format!(
                "invalid SiteType value '{}'; allowed values are 'rural', 'suburban' and 'urban'",
                text.trim()
            )
            .into(),
        )),
    }
}

fn parse_shielding_of_home(text: &str) -> Result<ShieldingOfHome, HpxmlError> {
    match normalize_ascii(text).as_str() {
        "normal" => Ok(ShieldingOfHome::Normal),
        "exposed" => Ok(ShieldingOfHome::Exposed),
        "well-shielded" => Ok(ShieldingOfHome::WellShielded),
        _ => Err(HpxmlError::Parse(
            format!(
                "invalid ShieldingofHome value '{}'; allowed values are 'normal', 'exposed' and 'well-shielded'",
                text.trim()
            )
            .into(),
        )),
    }
}

/// The legacy canonical keys a parsed single-zone HPXML building uses.
pub(crate) const LEGACY_CONDITIONED_ZONE_KEY: &str = "conditioned";
pub(crate) const LEGACY_ATTIC_ZONE_KEY: &str = "attic";
pub(crate) const LEGACY_GARAGE_ZONE_KEY: &str = "garage";
pub(crate) const LEGACY_FOUNDATION_ZONE_KEY: &str = "foundation";

/// Converts a parser-internal legacy label into the canonical boundary
/// endpoint reference. `ZoneType::Adjacent` becomes the explicit adiabatic
/// condition; unrecognised text stays `ZoneRef::Other` so assembly fails
/// closed naming the input.
pub(crate) fn zone_ref_from_legacy_type(zone_type: &ZoneType) -> ZoneRef {
    match zone_type {
        ZoneType::Conditioned => ZoneRef::modelled(LEGACY_CONDITIONED_ZONE_KEY),
        ZoneType::Attic => ZoneRef::modelled(LEGACY_ATTIC_ZONE_KEY),
        ZoneType::Garage => ZoneRef::modelled(LEGACY_GARAGE_ZONE_KEY),
        ZoneType::Foundation => ZoneRef::modelled(LEGACY_FOUNDATION_ZONE_KEY),
        ZoneType::Outdoor => ZoneRef::Outdoor,
        ZoneType::Ground => ZoneRef::Ground,
        ZoneType::Adjacent => ZoneRef::Adiabatic,
        ZoneType::Other(raw) => ZoneRef::Other(raw.clone()),
    }
}

/// Maps a canonical boundary endpoint back to its legacy boundary-condition
/// class for parser-internal name resolution. Unknown modelled keys map to
/// `None` (never silently to a legacy condition).
pub(crate) fn legacy_type_from_zone_ref(zone_ref: &ZoneRef) -> Option<ZoneType> {
    match zone_ref {
        ZoneRef::Modelled(key) => match key.0.as_str() {
            LEGACY_CONDITIONED_ZONE_KEY => Some(ZoneType::Conditioned),
            LEGACY_ATTIC_ZONE_KEY => Some(ZoneType::Attic),
            LEGACY_GARAGE_ZONE_KEY => Some(ZoneType::Garage),
            LEGACY_FOUNDATION_ZONE_KEY => Some(ZoneType::Foundation),
            _ => None,
        },
        ZoneRef::Outdoor => Some(ZoneType::Outdoor),
        ZoneRef::Ground => Some(ZoneType::Ground),
        ZoneRef::Adiabatic => Some(ZoneType::Adjacent),
        ZoneRef::Other(raw) => Some(ZoneType::Other(raw.clone())),
    }
}

/// How a doorway's opening fraction is supplied by the input.
#[derive(Debug, Clone, PartialEq)]
pub enum DoorwayOpening {
    /// A constant open fraction in `[0, 1]`.
    Constant(f64),
    /// A stateless schedule column name evaluated per step.
    ScheduleColumn(String),
    /// A canonical stateless schedule source evaluated per step.
    ScheduleConfig(Box<hares_types::ScheduleSourceConfig>),
}

/// One manifest doorway or open partition connecting two modelled zones.
#[derive(Debug, Clone, PartialEq)]
pub struct Doorway {
    pub connection_id: String,
    pub zone_a: ZoneKey,
    pub zone_b: ZoneKey,
    pub width_m: f64,
    pub height_m: f64,
    pub discharge_coefficient: f64,
    pub opening: DoorwayOpening,
    pub permanent_opening: bool,
    pub sizing_open_fraction: Option<f64>,
}

/// The canonical zone record fields for a legacy single-zone declaration.
pub(crate) fn legacy_zone_identity(
    zone_type: &ZoneType,
) -> Option<(ZoneKey, SpaceKind, Conditioning)> {
    match zone_type {
        ZoneType::Conditioned => Some((
            ZoneKey::from(LEGACY_CONDITIONED_ZONE_KEY),
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        )),
        ZoneType::Attic => Some((
            ZoneKey::from(LEGACY_ATTIC_ZONE_KEY),
            SpaceKind::Attic,
            Conditioning::Unconditioned,
        )),
        ZoneType::Garage => Some((
            ZoneKey::from(LEGACY_GARAGE_ZONE_KEY),
            SpaceKind::Garage,
            Conditioning::Unconditioned,
        )),
        ZoneType::Foundation => Some((
            ZoneKey::from(LEGACY_FOUNDATION_ZONE_KEY),
            SpaceKind::Foundation,
            Conditioning::Unconditioned,
        )),
        ZoneType::Outdoor | ZoneType::Ground | ZoneType::Adjacent | ZoneType::Other(_) => None,
    }
}

fn parse_zone_ref(node: Option<&XmlNode>) -> Option<ZoneType> {
    let node = node?;
    Some(parse_zone_label(node.text.trim()))
}

pub(super) fn is_conditioned_label(norm: &str) -> bool {
    norm.contains("condition")
        && !norm.contains("unconditioned")
        && !norm.contains("non-conditioned")
        && !norm.contains("not conditioned")
}

fn is_conditioned_garage_label(text: &str) -> bool {
    let norm = normalize_ascii(text);
    is_conditioned_label(&norm) && norm.contains("garage")
}

fn node_names_conditioned_garage(node: Option<&XmlNode>) -> bool {
    node.is_some_and(|n| is_conditioned_garage_label(&n.text))
}

pub(crate) fn parse_zone_label(text: &str) -> ZoneType {
    let norm = normalize_ascii(text);
    // A conditioned location is the conditioned space, not a separate zone:
    // OS-HPXML merges every conditioned location ("living space",
    // "attic - conditioned", "garage - conditioned", "basement -
    // conditioned", "crawlspace - conditioned") into the one conditioned
    // space (geometry.rb `create_or_get_space`, 1704-1716; hpxml.rb
    // `conditioned_locations`, 12311-12316). "conditioned" is a substring of
    // the negated spellings ("unconditioned", "non-conditioned", "not
    // conditioned"), so those are excluded first and keep their own zone.
    if is_conditioned_label(&norm) || norm == "living space" {
        ZoneType::Conditioned
    } else if norm.contains("attic") {
        ZoneType::Attic
    } else if norm.contains("garage") {
        ZoneType::Garage
    } else if norm.contains("foundation") || norm.contains("basement") || norm.contains("crawl") {
        ZoneType::Foundation
    } else if norm == "ground" {
        ZoneType::Ground
    } else if norm.contains("out") || norm.contains("ambient") {
        ZoneType::Outdoor
    } else if norm.contains("other") {
        // OCHRE hpxml.py:78: multifamily zones ("other housing unit", "other heated space")
        // are adiabatic same-zone boundaries.
        ZoneType::Adjacent
    } else {
        ZoneType::Other(text.trim().to_string())
    }
}

/// Whether an HPXML location label names the living space itself rather
/// than another conditioned location merged into it. OCHRE builds the
/// "Interior Wall" surface only in the living zone (hpxml.py
/// `add_interior_boundaries`), so the splits that assume that surface
/// (the HPWH wall interaction) key on the living space, not on a
/// conditioned attic, garage, basement, or crawlspace.
pub(crate) fn is_living_space_label(text: &str) -> bool {
    matches!(
        normalize_ascii(text).as_str(),
        "living space" | "conditioned space" | "conditioned"
    )
}

/// Normalize a canonical `(interior, exterior)` endpoint pair for legacy
/// construction-name and tilt lookups: an adiabatic side takes the opposite
/// modelled side's zone type, and two adiabatic sides have no modelled zone to
/// borrow a type from.
///
/// The explicit [`ZoneRef::Adiabatic`] endpoint itself is preserved on the
/// boundary. A pair of adiabatic endpoints cannot name a zone class on its
/// own; assembly resolves it only when the building has one unambiguous
/// conditioned indoor zone, and fails closed otherwise.
fn rewrite_adjacent_zone_pair(
    interior: &ZoneRef,
    exterior: &ZoneRef,
) -> (Option<ZoneType>, Option<ZoneType>) {
    let interior_type = legacy_type_from_zone_ref(interior);
    let exterior_type = legacy_type_from_zone_ref(exterior);
    match (interior_type, exterior_type) {
        (Some(ZoneType::Adjacent), Some(ZoneType::Adjacent)) => (None, None),
        (Some(ZoneType::Adjacent), Some(ext)) => (Some(ext.clone()), Some(ext)),
        (Some(int), Some(ZoneType::Adjacent)) => (Some(int.clone()), Some(int)),
        (None, Some(ZoneType::Adjacent)) => (None, None),
        (Some(ZoneType::Adjacent), None) => (None, None),
        (int, ext) => (int, ext),
    }
}

/// One HPXML `<DuctLocation>` value resolved to the duct's loss class and
/// the modeled thermal zone the duct runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassifiedDuctLocation {
    location: DuctLocation,
    zone_type: ZoneType,
}

/// Classify one HPXML `DuctLocation_simple` value exactly, or `None` when
/// the value is not one of the 29 the schema enumerates.
///
/// The match is exact after `normalize_ascii` (trim plus ASCII lowercase):
/// the schema's `"basement - unconditioned"` must not collide with
/// `"basement - conditioned"` the way a `contains("condition")` test does,
/// and a value the schema does not enumerate is rejected rather than
/// approximated. The returned zone type is the modeled zone the duct's
/// losses deposit into; `is_modelled_thermal_zone` tells the caller whether
/// that zone must exist and whether the duct participates in DSE and
/// leakage infiltration.
fn classify_duct_location(text: &str) -> Option<ClassifiedDuctLocation> {
    let norm = normalize_ascii(text);
    let (location, zone_type) = match norm.as_str() {
        // The conditioned space, including a conditioned foundation merged
        // into it (OS-HPXML geometry.rb `create_or_get_space`).
        "conditioned space"
        | "living space"
        | "basement - conditioned"
        | "crawlspace - conditioned"
        | "attic - conditioned"
        | "garage - conditioned" => (DuctLocation::InsideConditionedSpace, ZoneType::Conditioned),

        // Modeled unconditioned zones: the duct's losses deposit into the
        // declared Attic, Garage or Foundation zone.
        "attic" | "attic - unconditioned" | "attic - unvented" | "attic - vented" => {
            (DuctLocation::OutsideConditionedSpace, ZoneType::Attic)
        }
        "garage" | "garage - unconditioned" => {
            (DuctLocation::OutsideConditionedSpace, ZoneType::Garage)
        }
        "basement"
        | "basement - unconditioned"
        | "crawlspace"
        | "crawlspace - unconditioned"
        | "crawlspace - unvented"
        | "crawlspace - vented" => (DuctLocation::OutsideConditionedSpace, ZoneType::Foundation),

        // Valid nonthermal locations: no modeled thermal zone, so the duct
        // is excluded from DSE and leakage infiltration with a warning.
        "outside" | "roof deck" => (DuctLocation::OutsideConditionedSpace, ZoneType::Outdoor),
        "under slab" => (DuctLocation::OutsideConditionedSpace, ZoneType::Ground),
        "other heated space"
        | "other housing unit"
        | "other multifamily buffer space"
        | "other non-freezing space" => (DuctLocation::OutsideConditionedSpace, ZoneType::Adjacent),
        "exterior wall"
        | "manufactured home belly"
        | "interstitial space"
        | "unconditioned space" => (
            DuctLocation::OutsideConditionedSpace,
            ZoneType::Other(norm.clone()),
        ),

        _ => return None,
    };
    Some(ClassifiedDuctLocation {
        location,
        zone_type,
    })
}

fn zone_matches_legacy_type(zone: &Zone, zone_type: &ZoneType) -> bool {
    match zone_type {
        ZoneType::Conditioned => {
            zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned()
        }
        ZoneType::Attic => zone.kind == hares_types::SpaceKind::Attic,
        ZoneType::Garage => zone.kind == hares_types::SpaceKind::Garage,
        ZoneType::Foundation => zone.kind == hares_types::SpaceKind::Foundation,
        _ => false,
    }
}

pub(crate) fn zone_key(zone_type: &ZoneType) -> String {
    match zone_type {
        ZoneType::Conditioned => "conditioned".to_string(),
        ZoneType::Attic => "attic".to_string(),
        ZoneType::Garage => "garage".to_string(),
        ZoneType::Foundation => "foundation".to_string(),
        ZoneType::Outdoor => "outdoor".to_string(),
        ZoneType::Ground => "ground".to_string(),
        ZoneType::Adjacent => "adjacent".to_string(),
        ZoneType::Other(label) => label.to_ascii_lowercase(),
    }
}

/// Attempt to infer roof tilt from attic geometry for roofs that are missing
/// an explicit HPXML `<Pitch>` element.
///
/// Uses the gable relationship
/// `attic_height = sqrt(gable_area * tan(tilt))` and the gable triangular
/// area formula `gable_area = W² * tan(tilt) / 4`, where W is the building
/// width (the dimension the gable sits on). Solving for tilt:
///
/// ```text
/// tan(tilt) = 4 * gable_area / W²
/// tilt = atan(4 * gable_area / floor_area)   // assuming W = sqrt(floor_area)
/// ```
///
/// The square-plan assumption is an approximation; the result is capped to
/// the residential plausible range of 1:12–12:12 (4.8°–45°).
///
/// Only acts on boundary IDs listed in `pitch_absent_ids` (roofs that were
/// parsed without an explicit `<Pitch>`). Roofs with explicit Pitch values
/// are never modified.
fn infer_roof_tilt_from_geometry(boundaries: &mut [Boundary], pitch_absent_ids: &[String]) {
    if pitch_absent_ids.is_empty() {
        return;
    }

    // Find attic floor area: Floor boundary between Conditioned and Attic.
    let attic_floor_area = boundaries
        .iter()
        .find(|b| {
            b.boundary_type == BoundaryType::Floor
                && ((b.interior.is_modelled(LEGACY_CONDITIONED_ZONE_KEY)
                    && b.exterior.is_modelled(LEGACY_ATTIC_ZONE_KEY))
                    || (b.interior.is_modelled(LEGACY_ATTIC_ZONE_KEY)
                        && b.exterior.is_modelled(LEGACY_CONDITIONED_ZONE_KEY)))
        })
        .map(|b| b.area_m2);
    let Some(floor_area) = attic_floor_area else {
        return;
    };
    if floor_area <= 0.0 {
        return;
    }

    // Find gable end wall areas: Wall, interior=Attic, exterior=Outdoor.
    let mut gable_areas: Vec<f64> = boundaries
        .iter()
        .filter(|b| {
            b.boundary_type == BoundaryType::Wall
                && b.interior.is_modelled(LEGACY_ATTIC_ZONE_KEY)
                && matches!(b.exterior, ZoneRef::Outdoor)
        })
        .map(|b| b.area_m2)
        .collect();
    if gable_areas.is_empty() {
        return;
    }

    // Use the median gable wall area, the most representative.
    gable_areas.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let gable_area = gable_areas[gable_areas.len() / 2];
    if gable_area <= 0.0 {
        return;
    }

    // tan(tilt) = 4 * gable_area / W², assuming square W = sqrt(floor_area)
    let tan_tilt = 4.0 * gable_area / floor_area;
    if tan_tilt <= 0.0 || !tan_tilt.is_finite() {
        return;
    }

    let inferred_tilt_deg = libm::atan(tan_tilt).to_degrees();

    // Cap to plausible residential range: 1:12 (4.8°) to 12:12 (45°).
    // Values outside this range indicate the square-plan assumption is
    // not valid for this building.
    if !(4.5..=46.0).contains(&inferred_tilt_deg) {
        tracing::warn!(
            inferred_tilt_deg,
            gable_area_m2 = gable_area,
            attic_floor_area_m2 = floor_area,
            "geometric tilt inference produced implausible value; \
             keeping 4:12 default for roofs with absent Pitch"
        );
        return;
    }

    // Apply the inferred tilt to all Roof boundaries that have absent Pitch.
    for bd in boundaries.iter_mut() {
        if bd.boundary_type == BoundaryType::Roof && pitch_absent_ids.iter().any(|id| id == &bd.id)
        {
            bd.tilt_deg = Some(inferred_tilt_deg);
            #[cfg(feature = "observe")]
            {
                tracing::info!(
                    target: "observe",
                    column = "pitch_source",
                    boundary_id = %bd.id,
                    pitch_source = "inferred_from_geometry",
                    inferred_tilt_deg = inferred_tilt_deg,
                    gable_area_m2 = gable_area,
                    attic_floor_area_m2 = floor_area,
                    "inferred roof tilt from attic geometry"
                );
            }
        }
    }
}

/// A vented crawlspace or vented attic with no `VentilationRate` takes
/// OS-HPXML's default specific leakage area, 1/150 and 1/300 rounded to six
/// places (defaults.rb:1120-1131 and 1022-1031, values at 5717-5727, after
/// ANSI/RESNET/ICC 301 Table 4.2.2(1)), recorded as a warning.
fn default_vented_space_sla(zone: &mut Zone, warnings: &mut Vec<Warning>) {
    if zone.ventilation_sla.is_some() || zone.ventilation_ach.is_some() {
        return;
    }
    let denominator = match zone.hpxml_location.as_deref() {
        Some("crawlspace - vented") => 150.0,
        Some("attic - vented") => 300.0,
        _ => return,
    };
    let sla = ((1.0 / denominator) * 1e6_f64).round() / 1e6;
    let location = zone.hpxml_location.as_deref().unwrap_or_default();
    warnings.push(Warning::new(
        "hpxml",
        format!(
            "'{location}' has no VentilationRate; its specific leakage area defaults to \
             {sla} as OS-HPXML does"
        ),
    ));
    zone.ventilation_sla = Some(sla);
}

/// Whether `zones` and `boundaries` form a structurally multi-zone building:
/// more than one indoor zone, any floating unconditioned indoor zone, or a
/// boundary between two distinct modelled indoor zones. Configured doorways
/// are checked by [`Building::is_multi_zone`], the public multi-zone gate.
pub(crate) fn is_multi_zone_parts(zones: &[Zone], boundaries: &[Boundary]) -> bool {
    let mut indoor_count = 0usize;
    for zone in zones {
        if zone.kind != SpaceKind::Indoor {
            continue;
        }
        indoor_count += 1;
        if zone.conditioning == Conditioning::Unconditioned {
            return true;
        }
    }
    if indoor_count > 1 {
        return true;
    }
    let indoor_key = |zone_ref: &ZoneRef| -> Option<&ZoneKey> {
        let key = zone_ref.as_modelled_key()?;
        zones
            .iter()
            .find(|zone| zone.key == *key && zone.kind == SpaceKind::Indoor)
            .map(|zone| &zone.key)
    };
    boundaries.iter().any(|boundary| {
        let (Some(interior), Some(exterior)) = (
            indoor_key(&boundary.interior),
            indoor_key(&boundary.exterior),
        ) else {
            return false;
        };
        interior != exterior
    })
}

pub(crate) fn zone_sort_key(zone: &Zone) -> u8 {
    match (zone.kind, zone.conditioning) {
        (SpaceKind::Indoor, Conditioning::Conditioned) => 0,
        (SpaceKind::Indoor, Conditioning::Unconditioned) => 0,
        (SpaceKind::Attic, _) => 1,
        (SpaceKind::Garage, _) => 2,
        (SpaceKind::Foundation, _) => 3,
    }
}

fn normalize_name(name: &str) -> String {
    if let Some((_, tail)) = name.rsplit_once(':') {
        return tail.to_string();
    }
    name.to_string()
}

/// Gated invariant: every dwelling with a named foundation type (Basement or
/// Crawlspace) must have a Foundation thermal zone. A missing zone when the
/// foundation type is set means foundation thermal mass is absent from the RC
/// network.
///
/// Returns the structured `"hpxml"` warning to the caller: the dwelling
/// assembly pushes it into the dwelling's warning log so it reaches
/// `Dwelling::take_warnings()` and `RunResult.warnings` instead of living
/// only as a `tracing` line. `None` when the foundation type is unset (the
/// missing-`<Foundations>` parse warning already covers that document), a
/// conditioned foundation merged into the conditioned space, which has no
/// Foundation zone by design (OS-HPXML geometry.rb `create_or_get_space`,
/// 1704-1716), or the parse's prune path already reported the dropped
/// foundation with this same canonical warning, which the dwelling's log
/// must not duplicate.
///
/// Runs in every build profile as a warning diagnostic.
#[must_use = "the warning must reach the dwelling's warning log; dropping it \
              silently hides the missing foundation zone"]
pub fn check_foundation_zone_invariant(building: &Building) -> Option<Warning> {
    let has_foundation_zone = building
        .zones
        .iter()
        .any(|z| z.kind == SpaceKind::Foundation);

    // A conditioned foundation merged into the conditioned space has no
    // Foundation zone by design: its mass and surfaces are the conditioned
    // zone's (OS-HPXML geometry.rb `create_or_get_space`, 1704-1716).
    let merged = building.conditioned_foundation_merged;

    if !has_foundation_zone
        && !merged
        && let Some(ref fnd_name) = building.foundation_name
    {
        let declared_ids = declared_foundation_zone_ids(&building.details_xml);
        let warning = dropped_foundation_zone_warning(fnd_name, &declared_ids);
        // A genuinely empty declared foundation was already reported by the
        // parse's prune path with this same canonical warning; the dwelling's
        // warning log carries exactly one (the `Warning: PartialEq` dedup).
        if building.parse_warnings.contains(&warning) {
            return None;
        }
        tracing::warn!(
            foundation_name = %fnd_name,
            "Foundation zone missing despite foundation type being set. \
                 Foundation thermal mass is absent from the RC network."
        );
        return Some(warning);
    }
    None
}

/// The declared `SystemIdentifier` IDs of the document's Foundation
/// declarations that create the Foundation thermal zone: a node with no
/// FoundationType child, or one naming a crawlspace or basement. A
/// slab-on-grade, ambient, or above-apartment foundation names no zone, and
/// a conditioned crawlspace or basement merges into the conditioned space;
/// the merge needs the floors context only the parse carries, so this reads
/// the declared type alone. HARES reads one foundation per document
/// (`foundation_name` holds one name), and for it this matches the prune
/// path's recording exactly, which is what the canonical warning's dedup
/// relies on.
fn declared_foundation_zone_ids(details: &XmlNode) -> Vec<String> {
    let Some(group) = details.path(&[&ENCLOSURE, &FOUNDATIONS]) else {
        return Vec::new();
    };
    group
        .children_named(&FOUNDATION)
        .filter(|node| {
            node.child(&FOUNDATION_TYPE)
                .and_then(|ft| ft.children.first())
                .and_then(|child| child.declared_choice(FOUNDATION_TYPE_CHOICES))
                .is_none_or(|choice| {
                    std::ptr::eq(choice, &CRAWLSPACE) || std::ptr::eq(choice, &BASEMENT)
                })
        })
        .filter_map(element_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        BoundaryType, Building, DefrostModelType, DstWindow, DuctLocation, DuctType, HpxmlError,
        WindowHeight, ZoneType, assembly_framing_factor, check_foundation_zone_invariant,
        is_living_space_label, parse_building, parse_xml_document, parse_zone_label, read_site_str,
        zone_matches_legacy_type,
    };
    use crate::hpxml::elements::TEXT;
    use crate::hpxml::xml_helpers::assert_reads_xs_boolean;
    use hares_types::{SpaceKind, ZoneRef};

    /// Every `ZoneType` variant owns its canonical label, and a custom
    /// zone keeps the raw HPXML location string unchanged.
    #[test]
    fn zone_type_labels_are_canonical_and_preserve_custom_text() {
        assert_eq!(ZoneType::Conditioned.label(), "Conditioned");
        assert_eq!(ZoneType::Attic.label(), "Attic");
        assert_eq!(ZoneType::Garage.label(), "Garage");
        assert_eq!(ZoneType::Foundation.label(), "Foundation");
        assert_eq!(ZoneType::Outdoor.label(), "Outdoor");
        assert_eq!(ZoneType::Ground.label(), "Ground");
        assert_eq!(ZoneType::Adjacent.label(), "Adjacent");
        assert_eq!(
            ZoneType::Other("crawlspace - vented".to_string()).label(),
            "crawlspace - vented"
        );
    }

    /// Only the conditioned variant classifies as conditioned: a conditioned
    /// attic, garage or foundation merges into it at parse, and an unconditioned
    /// cavity zone stays unconditioned.
    #[test]
    fn only_the_conditioned_zone_type_is_conditioned() {
        assert!(ZoneType::Conditioned.is_conditioned());
        for unconditioned in [
            ZoneType::Attic,
            ZoneType::Garage,
            ZoneType::Foundation,
            ZoneType::Outdoor,
            ZoneType::Ground,
            ZoneType::Adjacent,
            ZoneType::Other("basement - unconditioned".to_string()),
        ] {
            assert!(
                !unconditioned.is_conditioned(),
                "{unconditioned:?} must not classify as conditioned"
            );
        }
    }

    /// Attribute values and text normalize per XML 1.0, as the parser's
    /// quick-xml 0.42 dependency implements: a literal tab or line break in an
    /// attribute value becomes a space (a CR LF is one line end, so one
    /// space), a character reference keeps its character, and CR LF in text
    /// becomes LF. No checked-in fixture carries such input, so the goldens
    /// stay bitwise; this pins the behaviour the parser now has.
    #[test]
    fn xml_attribute_and_line_end_normalization_follow_xml_1_0() {
        let xml = "<root a=\"x\ty\r\nz&#9;w&amp;v\"><text>a\r\nb</text></root>";
        let node = parse_xml_document(xml).expect("the document must parse");
        assert_eq!(node.attrs["a"], "x y z\tw&v");
        let text = node
            .child(&TEXT)
            .expect("the text element must be in the tree");
        assert_eq!(text.text, "a\nb");
    }

    /// Nesting past the parser's depth cap is a typed parse error naming
    /// the depth and the element, never the tree's recursive drop
    /// overflowing the thread stack: a generated document a few hundred
    /// kilobytes deep must come back as an error, not abort the process.
    #[test]
    fn deeply_nested_document_is_a_typed_error_not_a_crash() {
        let depth = 100_000;
        let xml = format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
        let err =
            parse_xml_document(&xml).expect_err("nesting past the depth cap must fail the parse");
        let shown = format!("{err}");
        assert!(
            shown.contains("depth"),
            "the error names the depth: {shown}"
        );
        assert!(shown.contains('a'), "the error names the element: {shown}");
    }

    /// An attribute the reader rejects (a duplicated name) or a value it
    /// cannot unescape (an undefined entity) fails the parse naming the
    /// element and the attribute, instead of the attribute being dropped or
    /// emptied.
    #[test]
    fn malformed_hpxml_attribute_is_a_parse_error() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");

        let duplicated = base.replace(
            "schemaVersion='4.0'",
            "schemaVersion='4.0' schemaVersion='4.0'",
        );
        let err = crate::hpxml::parse_hpxml_str(&duplicated)
            .expect_err("a duplicated attribute must fail the parse");
        let shown = format!("{err}");
        assert!(
            matches!(err, HpxmlError::Parse(_)),
            "a duplicated attribute must be a parse error: {shown}"
        );
        assert!(
            shown.contains("<HPXML>") && shown.contains("`schemaVersion`"),
            "the error must name the element and the attribute: {shown}"
        );

        let undefined_entity = base.replace("schemaVersion='4.0'", "schemaVersion='&bogus;'");
        let err = crate::hpxml::parse_hpxml_str(&undefined_entity)
            .expect_err("an undefined entity must fail the parse");
        let shown = format!("{err}");
        assert!(
            matches!(err, HpxmlError::Parse(_)),
            "an unescapable value must be a parse error: {shown}"
        );
        assert!(
            shown.contains("<HPXML>") && shown.contains("`schemaVersion`"),
            "the error must name the element and the attribute: {shown}"
        );
    }

    /// A subsurface (window) that states no interior adjacency derives it
    /// from its attached wall (the OS-HPXML subsurface rule), so a wall it
    /// names but the boundary list does not hold fails the parse naming
    /// both ids.
    #[test]
    fn window_interior_zone_derives_from_its_attached_wall() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");

        // The attached wall the list holds: the window's boundary carries the
        // wall's interior zone without stating one itself.
        let parsed = crate::hpxml::parse_hpxml_str(base).expect("the base fixture parses");
        let wall = parsed
            .boundaries
            .iter()
            .find(|bd| bd.id == "Wall1")
            .expect("the base fixture declares Wall1");
        let window = parsed
            .boundaries
            .iter()
            .find(|bd| bd.id == "Window1")
            .expect("the base fixture declares Window1");
        assert_eq!(window.interior, wall.interior);
        assert_eq!(window.interior, ZoneRef::modelled("conditioned"));

        // The attached wall the list does not hold: the derivation cannot
        // run, and no zone is substituted for it.
        let dangling = base.replace(
            "<AttachedToWall idref='Wall1'/>\n          </Window>",
            "<AttachedToWall idref='WallN'/>\n          </Window>",
        );
        let err = crate::hpxml::parse_hpxml_str(&dangling)
            .expect_err("a dangling AttachedToWall must fail the parse");
        let shown = format!("{err}");
        assert!(
            shown.contains("Window1") && shown.contains("WallN"),
            "the error names the window and the missing wall: {shown}"
        );
    }

    /// A window's own interior adjacency does not make a dangling parent
    /// reference valid: AttachedToWall must still name a parsed boundary.
    #[test]
    fn window_with_explicit_adjacency_and_dangling_wall_fails_closed() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let with_adjacency = base.replacen(
            "<SystemIdentifier id='Window1'/>\n            <Area>108.0</Area>",
            "<SystemIdentifier id='Window1'/>\n            \
             <InteriorAdjacentTo>living space</InteriorAdjacentTo>\n            \
             <Area>108.0</Area>",
            1,
        );
        assert_ne!(with_adjacency, base);
        let dangling = with_adjacency.replacen(
            "<AttachedToWall idref='Wall1'/>\n          </Window>",
            "<AttachedToWall idref='WallN'/>\n          </Window>",
            1,
        );
        assert_ne!(dangling, with_adjacency);

        let err = crate::hpxml::parse_hpxml_str(&dangling)
            .expect_err("an explicit interior zone must not excuse a dangling parent");
        assert!(
            matches!(err, HpxmlError::Parse(_)),
            "a dangling window parent must be a typed Parse error: {err}"
        );
        let shown = err.to_string();
        assert!(
            shown.contains("Window1") && shown.contains("WallN"),
            "the error names the window and missing wall: {shown}"
        );
    }

    /// HPXML's site types parse whatever their case and spacing; any other
    /// value is an error that keeps the file's own text.
    #[test]
    fn site_types_parse_case_insensitively_and_keep_unknown_text() {
        use super::{SiteType, parse_site_type};
        assert_eq!(parse_site_type("Rural").unwrap(), SiteType::Rural);
        assert_eq!(parse_site_type(" SUBURBAN ").unwrap(), SiteType::Suburban);
        assert_eq!(parse_site_type("urban").unwrap(), SiteType::Urban);
        let err = parse_site_type("Coastal").expect_err("an unknown site type must fail");
        assert!(format!("{err}").contains("'Coastal'"), "{err}");
    }

    const SAMPLE_XML: &str = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Elevation units="ft">5280</Elevation>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">2152</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">17216</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>180</Azimuth>
            <Insulation>
              <Layer>
                <Thickness units="in">5.5</Thickness>
                <NominalRValue>19</NominalRValue>
                <Density units="lb/ft3">0.5</Density>
                <SpecificHeat units="Btu/lb-F">0.2</SpecificHeat>
              </Layer>
            </Insulation>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">120</Area>
          </Roof>
        </Roofs>
        <FoundationWalls>
          <FoundationWall>
            <SystemIdentifier id="FoundationWall1"/>
            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>
            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>
            <Area units="ft2">60</Area>
          </FoundationWall>
        </FoundationWalls>
        <Slabs>
          <Slab>
            <SystemIdentifier id="Slab1"/>
            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>
            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>
            <Area units="ft2">80</Area>
          </Slab>
        </Slabs>
        <Windows>
          <Window>
            <SystemIdentifier id="Window1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">15</Area>
            <Azimuth>180</Azimuth>
            <UFactor>0.31</UFactor>
            <SHGC>0.25</SHGC>
            <FrameType>vinyl</FrameType>
            <AttachedToWall idref="Wall1"/>
          </Window>
        </Windows>
        <Attics>
          <Attic>
            <FloorArea units="ft2">500</FloorArea>
          </Attic>
        </Attics>
        <Garages>
          <Garage>
            <FloorArea units="ft2">400</FloorArea>
          </Garage>
        </Garages>
        <Foundations>
          <Foundation>
            <FloorArea units="ft2">800</FloorArea>
          </Foundation>
        </Foundations>
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="Leak1"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.12</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="Leak2"/>
                  <DuctType>return</DuctType>
                  <DuctLeakage>
                    <Value>0.05</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct"/>
                  <DuctType>supply</DuctType>
                  <DuctInsulationRValue>8</DuctInsulationRValue>
                  <DuctSurfaceArea>50</DuctSurfaceArea>
                  <DuctLocation>attic - vented</DuctLocation>
                </Ducts>
                <Ducts>
                  <SystemIdentifier id="ReturnDuct"/>
                  <DuctType>return</DuctType>
                  <DuctInsulationRValue>4</DuctInsulationRValue>
                  <DuctSurfaceArea>30</DuctSurfaceArea>
                  <DuctLocation>attic - vented</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          <HeatingSystem>
            <HeatingCapacity>60</HeatingCapacity>
          </HeatingSystem>
          <HeatPump>
            <SEER2>17</SEER2>
            <HSPF2>9</HSPF2>
          </HeatPump>
        </HVAC>
        <WaterHeating>
          <WaterHeatingSystem>
            <HotWaterTemperature units="F">120</HotWaterTemperature>
          </WaterHeatingSystem>
        </WaterHeating>
      </Systems>
      <Generation>
        <Battery>
          <RoundTripEfficiency>0.9</RoundTripEfficiency>
        </Battery>
        <PVSystem>
          <Tilt>35</Tilt>
        </PVSystem>
      </Generation>
      <AirInfiltration>
        <AirInfiltrationMeasurement>
          <AirLeakage>5.0</AirLeakage>
        </AirInfiltrationMeasurement>
      </AirInfiltration>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

    #[test]
    fn parses_zones_boundaries_windows_and_ducts() {
        let building = parse_building(SAMPLE_XML).expect("expected parser success");

        // 4 thermal zones: Conditioned, Attic, Garage, Foundation.
        // Outdoor and Ground are boundary conditions, not thermal zones -- filtered out.
        assert_eq!(building.zones.len(), 4);
        assert!(
            building
                .zones
                .iter()
                .any(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        );

        let wall = building
            .boundaries
            .iter()
            .find(|b| matches!(b.boundary_type, BoundaryType::Wall))
            .expect("wall boundary expected");
        // Wall1 = 100 ft² minus Window1 = 15 ft² → 85 ft² = 7.896758 m²
        let expected_wall_area = (100.0 - 15.0) * 0.092_903_04;
        assert!(
            (wall.area_m2 - expected_wall_area).abs() < 1.0e-4,
            "wall area should be net of window: got {}, expected {}",
            wall.area_m2,
            expected_wall_area
        );

        let layer = wall
            .material_layers
            .first()
            .expect("material layer expected");
        assert!((layer.conductivity_w_m_k - 0.040_02).abs() < 0.002);

        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected");
        assert_eq!(attic.duct_systems.len(), 2);
        let supply = attic
            .duct_systems
            .iter()
            .find(|d| d.duct_type == DuctType::Supply)
            .expect("supply duct expected");
        let return_duct = attic
            .duct_systems
            .iter()
            .find(|d| d.duct_type == DuctType::Return)
            .expect("return duct expected");
        assert_eq!(supply.leakage_fraction, Some(0.12));
        assert_eq!(return_duct.leakage_fraction, Some(0.05));
        assert!((supply.insulation_r_value_m2_k_w.unwrap_or_default() - 1.4088).abs() < 1e-4);
        assert!((return_duct.insulation_r_value_m2_k_w.unwrap_or_default() - 0.7044).abs() < 1e-4);
        assert!((supply.surface_area_m2.unwrap() - 50.0 * 0.092903).abs() < 0.01);
        assert!((return_duct.surface_area_m2.unwrap() - 30.0 * 0.092903).abs() < 0.01);

        assert_eq!(building.windows.len(), 1);
        assert!((building.windows[0].area_m2 - 1.393_545_6).abs() < 1e-6);
        assert!(building.windows[0].area_m2 > 0.0);
        assert!((building.windows[0].u_factor_w_m2_k.unwrap_or_default() - 1.760_18).abs() < 1e-3);

        // Volume: 17216 ft³ × 0.028316846592 ≈ 487.49 m³
        let expected_volume_m3 = 17_216.0 * 0.028_316_846_592;
        assert!(
            (building.conditioned_volume_m3 - expected_volume_m3).abs() < 0.01,
            "conditioned_volume_m3: got {}, expected {}",
            building.conditioned_volume_m3,
            expected_volume_m3,
        );

        // Ceiling height: volume / floor_area
        let expected_floor_area_m2 = 2152.0 * 0.092_903_04;
        let expected_ceiling_height = expected_volume_m3 / expected_floor_area_m2;
        assert!((building.ceiling_height_m - expected_ceiling_height).abs() < 1e-6,);

        // Conditioned zone should have volume derived from ceiling height × floor area
        let conditioned = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
            .expect("conditioned zone");
        assert!(conditioned.volume_m3.is_some());

        // Non-conditioned zones should have no volume assigned
        let attic_vol = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone");
        assert!(attic_vol.volume_m3.is_none());
    }

    /// A minimal HPXML document whose `BuildingSummary/Site` carries
    /// `summary` as its `<TimeZone>` body (an empty string for no TimeZone)
    /// and whose canonical `Building/Site` carries `canonical` when given.
    fn site_document(canonical: Option<&str>, summary: &str) -> String {
        let canonical = canonical
            .map(|tz| format!("<Site><TimeZone>{tz}</TimeZone></Site>"))
            .unwrap_or_default();
        let summary = if summary.is_empty() {
            "<Site/>".to_string()
        } else {
            format!("<Site><TimeZone>{summary}</TimeZone></Site>")
        };
        format!(
            "<HPXML schemaVersion=\"4.0\"><Building>{canonical}<BuildingDetails>\
             <BuildingSummary>{summary}</BuildingSummary>\
             </BuildingDetails></Building></HPXML>"
        )
    }

    /// A `<TimeZone>` body: the standard-time offset, the optional
    /// `<DSTObserved>`, and the optional `<extension>` date block.
    fn time_zone(utc_offset: &str, observed: Option<&str>, dates: &str) -> String {
        let observed = observed
            .map(|value| format!("<DSTObserved>{value}</DSTObserved>"))
            .unwrap_or_default();
        let extension = if dates.is_empty() {
            String::new()
        } else {
            format!("<extension>{dates}</extension>")
        };
        format!("<UTCOffset>{utc_offset}</UTCOffset>{observed}{extension}")
    }

    /// The four `<extension>` daylight saving date elements.
    fn dst_dates(begin_month: &str, begin_day: &str, end_month: &str, end_day: &str) -> String {
        format!(
            "<DSTBeginMonth>{begin_month}</DSTBeginMonth>\
             <DSTBeginDayOfMonth>{begin_day}</DSTBeginDayOfMonth>\
             <DSTEndMonth>{end_month}</DSTEndMonth>\
             <DSTEndDayOfMonth>{end_day}</DSTEndDayOfMonth>"
        )
    }

    /// A Site with explicit Latitude, Longitude, and TimeZone/UTCOffset is
    /// parsed into the corresponding `Site` fields. These feed the
    /// site-location resolver and ultimately the solar-position calculation.
    #[test]
    fn parses_site_latitude_longitude_and_utc_offset() {
        const XML: &str = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Latitude>33.52</Latitude>
          <Longitude>-86.81</Longitude>
          <Elevation units="ft">600</Elevation>
          <TimeZone>
            <UTCOffset>-6</UTCOffset>
            <DSTObserved>true</DSTObserved>
          </TimeZone>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Insulation>
              <Layer>
                <Thickness units="in">5.5</Thickness>
                <NominalRValue>19</NominalRValue>
                <Density units="lb/ft3">0.5</Density>
                <SpecificHeat units="Btu/lb-F">0.2</SpecificHeat>
              </Layer>
            </Insulation>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(XML).expect("parser success");
        assert_eq!(building.site.latitude_deg, Some(33.52));
        assert_eq!(building.site.longitude_deg, Some(-86.81));
        assert_eq!(building.site.utc_offset_h, Some(-6.0));
        assert_eq!(building.site.dst_observed, Some(true));
        assert_eq!(building.site.dst_window, None);
    }

    /// The canonical `/HPXML/Building/Site/TimeZone` is read when the
    /// BuildingSummary/Site copy is absent.
    #[test]
    fn canonical_building_site_time_zone_is_read() {
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), "")), "");
        let site = read_site_str(&xml).expect("the canonical site parses");
        assert_eq!(site.utc_offset_h, Some(-7.0));
        assert_eq!(site.dst_observed, Some(true));
    }

    /// The `BuildingSummary/Site/TimeZone` copy remains the fallback for a
    /// document that does not carry the canonical path.
    #[test]
    fn building_summary_site_time_zone_is_the_fallback() {
        let xml = site_document(None, &time_zone("-5.0", Some("false"), ""));
        let site = read_site_str(&xml).expect("the fallback site parses");
        assert_eq!(site.utc_offset_h, Some(-5.0));
        assert_eq!(site.dst_observed, Some(false));
    }

    /// When both paths declare a TimeZone, the canonical one wins.
    #[test]
    fn canonical_time_zone_wins_over_building_summary() {
        let xml = site_document(
            Some(&time_zone("-7.0", Some("true"), "")),
            &time_zone("-5.0", Some("false"), ""),
        );
        let site = read_site_str(&xml).expect("the site parses");
        assert_eq!(site.utc_offset_h, Some(-7.0));
        assert_eq!(site.dst_observed, Some(true));
    }

    /// `<DSTObserved>true</DSTObserved>` with all four extension dates parses
    /// the window through `DstWindow::new`.
    #[test]
    fn dst_observed_true_with_complete_dates_parses_a_window() {
        let dates = dst_dates("3", "12", "11", "5");
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), &dates)), "");
        let site = read_site_str(&xml).expect("the window parses");
        assert_eq!(site.dst_observed, Some(true));
        assert_eq!(site.dst_window, DstWindow::new(3, 12, 11, 5).ok());
    }

    /// `<DSTObserved>true</DSTObserved>` without any extension date leaves the
    /// window `None`, so the resolver can fall back to the weather file or the
    /// US default.
    #[test]
    fn dst_observed_true_without_dates_leaves_the_window_none() {
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), "")), "");
        let site = read_site_str(&xml).expect("the site parses");
        assert_eq!(site.dst_observed, Some(true));
        assert_eq!(site.dst_window, None);
    }

    /// A partial date quadruple fails closed, naming the missing fields.
    #[test]
    fn dst_observed_true_with_partial_dates_fails_closed() {
        let dates = dst_dates("3", "12", "11", "");
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), &dates)), "");
        let err = read_site_str(&xml).expect_err("a partial window must fail the parse");
        let message = err.to_string();
        assert!(
            message.contains("DSTEndDayOfMonth"),
            "the error names the missing date: {message}"
        );
    }

    /// A non-leap-invalid boundary such as February 29 fails closed.
    #[test]
    fn dst_observed_true_with_feb29_fails_closed() {
        let dates = dst_dates("3", "12", "2", "29");
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), &dates)), "");
        let err = read_site_str(&xml).expect_err("February 29 must fail the parse");
        assert!(
            err.to_string().contains("29"),
            "the error names the offending date: {err}"
        );
    }

    /// A date that is not a whole number fails closed, naming the element.
    #[test]
    fn dst_observed_true_with_a_non_numeric_date_fails_closed() {
        let dates = dst_dates("March", "12", "11", "5");
        let xml = site_document(Some(&time_zone("-7.0", Some("true"), &dates)), "");
        let err = read_site_str(&xml).expect_err("a non-numeric date must fail the parse");
        let message = err.to_string();
        assert!(
            message.contains("DSTBeginMonth") && message.contains("March"),
            "the error names the element and value: {message}"
        );
    }

    /// `<DSTObserved>false</DSTObserved>` ignores extension dates without
    /// validating them, including a stale invalid window.
    #[test]
    fn dst_observed_false_ignores_extension_dates() {
        for dates in [
            dst_dates("3", "12", "11", "5"),
            dst_dates("3", "12", "2", "29"),
        ] {
            let xml = site_document(Some(&time_zone("-7.0", Some("false"), &dates)), "");
            let site = read_site_str(&xml).expect("the site parses");
            assert_eq!(site.dst_observed, Some(false));
            assert_eq!(site.dst_window, None);
        }
    }

    /// An absent `<DSTObserved>` leaves both fields `None`.
    #[test]
    fn dst_observed_absent_leaves_both_fields_none() {
        let xml = site_document(Some(&time_zone("-7.0", None, "")), "");
        let site = read_site_str(&xml).expect("the site parses");
        assert_eq!(site.dst_observed, None);
        assert_eq!(site.dst_window, None);
    }

    /// `<DSTObserved>` reads as an `xs:boolean` (true/false and 1/0), and a
    /// malformed value fails closed naming the element path.
    #[test]
    fn dst_observed_is_an_xs_boolean() {
        assert_reads_xs_boolean("Building/Site/TimeZone/DSTObserved", |v| {
            let xml = site_document(Some(&time_zone("-7.0", Some(v), "")), "");
            read_site_str(&xml).map(|site| site.dst_observed)
        });
    }

    /// When the Site omits TimeZone/UTCOffset (and lat/lon), those fields parse
    /// as `None` so the resolver can fall back to the weather file or a
    /// coordinate lookup rather than assuming a wrong offset.
    #[test]
    fn site_without_timezone_yields_none_utc_offset() {
        // SAMPLE_XML's Site has Elevation/SiteType/ShieldingofHome only.
        let building = parse_building(SAMPLE_XML).expect("parser success");
        assert_eq!(building.site.utc_offset_h, None);
        assert_eq!(building.site.latitude_deg, None);
        assert_eq!(building.site.longitude_deg, None);
    }

    /// A document whose `BuildingSummary/Site` carries the given elevation
    /// element body (with no other Site children).
    fn elevation_document(elevation: &str) -> String {
        format!(
            "<HPXML schemaVersion=\"4.0\"><Building><BuildingDetails>\
             <BuildingSummary><Site>{elevation}</Site></BuildingSummary>\
             </BuildingDetails></Building></HPXML>"
        )
    }

    /// A declared `<Elevation>` is validated after unit conversion: the
    /// physical boundaries are accepted, and an out-of-range elevation fails
    /// closed naming the element rather than being silently clamped. The feet
    /// case proves the check runs on the converted metres; a non-finite text
    /// value is already rejected by the numeric guard before conversion.
    #[test]
    fn extract_site_validates_declared_elevation() {
        for elevation in [
            "<Elevation units=\"m\">-500.0</Elevation>",
            "<Elevation units=\"m\">-86.0</Elevation>",
            "<Elevation units=\"m\">9000.0</Elevation>",
            "<Elevation units=\"ft\">5280</Elevation>",
        ] {
            let site = read_site_str(&elevation_document(elevation))
                .unwrap_or_else(|err| panic!("{elevation} must parse: {err}"));
            assert!(site.elevation_m.is_some());
        }

        for elevation in [
            "<Elevation units=\"m\">9000.1</Elevation>",
            "<Elevation units=\"m\">-500.1</Elevation>",
            "<Elevation units=\"ft\">30000</Elevation>",
        ] {
            let err = read_site_str(&elevation_document(elevation))
                .expect_err("an out-of-range elevation must fail the parse");
            assert!(
                err.to_string().contains("Building/Site/Elevation"),
                "the error names the element: {err}"
            );
            assert_error_variant(err, "InvalidField", elevation);
        }

        // Every non-finite text value fails closed at the numeric guard.
        for value in ["NaN", "inf", "-inf"] {
            let elevation = format!("<Elevation units=\"m\">{value}</Elevation>");
            let err = read_site_str(&elevation_document(&elevation))
                .expect_err("a non-finite elevation must fail the parse");
            assert!(
                err.to_string().contains("Elevation"),
                "the error names the element for {value}: {err}"
            );
        }
    }

    /// The legacy `<Altitude>` fallback follows the same physical bounds, and
    /// its validation error names the element the document actually declared.
    #[test]
    fn extract_site_validates_altitude_fallback_and_names_it() {
        let site = read_site_str(&elevation_document(
            "<Altitude units=\"m\">-86.0</Altitude>",
        ))
        .expect("an in-range legacy altitude parses");
        assert_eq!(site.elevation_m, Some(-86.0));

        let err = read_site_str(&elevation_document(
            "<Altitude units=\"m\">9000.1</Altitude>",
        ))
        .expect_err("an out-of-range legacy altitude must fail the parse");
        match err {
            HpxmlError::InvalidField { path, .. } => assert_eq!(path, "Building/Site/Altitude"),
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// The document-level `Building/Site/Elevation` fallback faces the same
    /// physical bounds and names its own element when it is the selected source.
    #[test]
    fn extract_site_validates_building_site_elevation_fallback() {
        let xml = "<HPXML schemaVersion=\"4.0\"><Building><BuildingDetails>\
                   <BuildingSummary><Site/></BuildingSummary></BuildingDetails>\
                   <Site><Elevation units=\"m\">9000.1</Elevation></Site>\
                   </Building></HPXML>";

        let err = read_site_str(xml)
            .expect_err("an out-of-range document-level elevation must fail the parse");
        match err {
            HpxmlError::InvalidField {
                path,
                value_received,
                ..
            } => {
                assert_eq!(path, "Building/Site/Elevation");
                assert_eq!(value_received, "9000.1");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// Site coordinates face their physical bounds whether declared at the
    /// canonical Building/Site path or the BuildingSummary fallback.
    #[test]
    fn extract_site_validates_coordinates() {
        for (latitude, longitude) in [(-90.0, -180.0), (90.0, 180.0)] {
            let xml = format!(
                "<HPXML schemaVersion=\"4.0\"><Building>\
                 <Site><Latitude>{latitude}</Latitude><Longitude>{longitude}</Longitude></Site>\
                 <BuildingDetails><BuildingSummary><Site/></BuildingSummary></BuildingDetails>\
                 </Building></HPXML>"
            );
            let site = read_site_str(&xml).expect("the coordinate boundaries parse");
            assert_eq!(site.latitude_deg, Some(latitude));
            assert_eq!(site.longitude_deg, Some(longitude));
        }

        for (element, value, path) in [
            ("Latitude", "90.1", "Building/Site/Latitude"),
            ("Latitude", "-90.1", "Building/Site/Latitude"),
            ("Longitude", "180.1", "Building/Site/Longitude"),
            ("Longitude", "-180.1", "Building/Site/Longitude"),
        ] {
            let declaration = format!("<{element}>{value}</{element}>");
            let canonical = format!(
                "<HPXML schemaVersion=\"4.0\"><Building>\
                 <Site>{declaration}</Site>\
                 <BuildingDetails><BuildingSummary><Site/></BuildingSummary></BuildingDetails>\
                 </Building></HPXML>"
            );
            let fallback = format!(
                "<HPXML schemaVersion=\"4.0\"><Building><BuildingDetails>\
                 <BuildingSummary><Site>{declaration}</Site></BuildingSummary></BuildingDetails>\
                 </Building></HPXML>"
            );
            for xml in [canonical, fallback] {
                let err = read_site_str(&xml)
                    .expect_err("an out-of-range site coordinate must fail the parse");
                match err {
                    HpxmlError::InvalidField {
                        path: actual,
                        value_received,
                        ..
                    } => {
                        assert_eq!(actual, path);
                        assert_eq!(value_received, value);
                    }
                    other => panic!("expected InvalidField, got {other:?}"),
                }
            }
        }
    }

    /// The site's shielding is read from HPXML's `ShieldingofHome` (lower-case
    /// "of", as the schema spells it, HPXML.xsd:4479).
    #[test]
    fn shielding_is_read_from_the_schema_element() {
        let building = parse_building(SAMPLE_XML).expect("parser success");
        assert_eq!(
            building.site.shielding_of_home,
            Some(super::ShieldingOfHome::Normal)
        );
    }

    #[test]
    fn attic_vented_true_by_default_when_no_attic_type_specified() {
        // SAMPLE_XML has <Attics><Attic> with FloorArea but no <AtticType>.
        // Default vented = true (OCHRE hpxml.py:635 Vented=True).
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected");
        assert!(
            attic.vented,
            "attic zone without <AtticType> must default to vented: true"
        );
    }

    #[test]
    fn attic_vented_true_from_explicit_vented_element() {
        let xml = SAMPLE_XML.replace(
            "<Attics>\n          <Attic>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>\n        </Attics>",
            "<Attics>\n          <Attic>\n            <AtticType>\n              <Attic>\n                <Vented>true</Vented>\n              </Attic>\n            </AtticType>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>\n        </Attics>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected");
        assert!(
            attic.vented,
            "explicit <Vented>true</Vented> → vented: true"
        );
    }

    #[test]
    fn attic_vented_false_from_explicit_vented_element() {
        let xml = SAMPLE_XML.replace(
            "<Attics>\n          <Attic>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>\n        </Attics>",
            "<Attics>\n          <Attic>\n            <AtticType>\n              <Attic>\n                <Vented>false</Vented>\n              </Attic>\n            </AtticType>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>\n        </Attics>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected");
        assert!(
            !attic.vented,
            "explicit <Vented>false</Vented> → vented: false"
        );
    }

    #[test]
    fn attic_vented_true_when_created_by_boundary_reference_only() {
        // Remove <Attics> group entirely; attic zone created solely by
        // ensure_referenced_zones_exist when Roof boundary references "attic vented".
        let xml = SAMPLE_XML.replace(
            "\n        <Attics>\n          <Attic>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>\n        </Attics>",
            "",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected from boundary reference");
        assert!(
            attic.vented,
            "attic created by boundary reference (no <Attics> group) must default to vented: true"
        );
    }

    /// A slab-on-grade foundation declaration for `zones_only_groups_xml`:
    /// it names no zone, so the document has no missing-foundations default
    /// warning to confuse the zone assertions.
    const SLAB_ON_GRADE_FOUNDATION: &str = "<Foundations><Foundation><SystemIdentifier id='Foundation1'/>\
         <FoundationType><SlabOnGrade/></FoundationType>\
         <FloorArea units='m2'>20</FloorArea></Foundation></Foundations>";

    /// The conditioned labels route to the conditioned zone and their
    /// negated spellings keep their own zone. "conditioned" is a substring
    /// of "unconditioned", "non-conditioned" and "not conditioned", so
    /// those guards run before the attic and garage tests (OpenStudio-HPXML
    /// `conditioned_locations`, hpxml.rb:12311-12316).
    #[test]
    fn conditioned_zone_labels_resolve_to_the_conditioned_zone() {
        for label in [
            "attic - conditioned",
            "garage - conditioned",
            "basement - conditioned",
            "crawlspace - conditioned",
            "conditioned space",
            "living space",
        ] {
            assert_eq!(parse_zone_label(label), ZoneType::Conditioned, "{label}");
        }
        for label in [
            "attic",
            "attic - vented",
            "attic - unvented",
            "attic - unconditioned",
            "attic - non-conditioned",
            "attic - not conditioned",
        ] {
            assert_eq!(parse_zone_label(label), ZoneType::Attic, "{label}");
        }
        for label in [
            "garage",
            "garage - unconditioned",
            "garage - non-conditioned",
            "garage - not conditioned",
        ] {
            assert_eq!(parse_zone_label(label), ZoneType::Garage, "{label}");
        }
    }

    /// Only the living space takes the HPWH partition-wall share; a
    /// conditioned attic, garage, basement or crawlspace does not.
    #[test]
    fn only_the_living_space_takes_the_hpwh_wall_share() {
        for label in ["living space", "conditioned space", "conditioned"] {
            assert!(is_living_space_label(label), "{label} is the living space");
        }
        for label in [
            "attic - conditioned",
            "garage - conditioned",
            "basement - conditioned",
            "crawlspace - conditioned",
            "attic - unvented",
            "garage",
            "outside",
        ] {
            assert!(
                !is_living_space_label(label),
                "{label} is not the living space"
            );
        }
    }

    /// A conditioned attic with no <Vented> merges into the conditioned
    /// space and builds no Attic zone (OpenStudio-HPXML Vented-first
    /// precedence, hpxml.rb:3515-3522).
    #[test]
    fn conditioned_attic_without_a_vented_flag_builds_no_attic_zone() {
        let xml = zones_only_groups_xml(
            "<Attics><Attic><SystemIdentifier id='Attic1'/>\
             <AtticType><Attic><Conditioned>true</Conditioned></Attic></AtticType>\
             <FloorArea units='m2'>20</FloorArea></Attic></Attics>",
            SLAB_ON_GRADE_FOUNDATION,
        );
        let building = parse_building(&xml).expect("the document parses");
        assert!(
            !building.zones.iter().any(|z| z.kind == SpaceKind::Attic),
            "a conditioned attic must merge into the conditioned space, got {:?}",
            building.zones
        );
    }

    /// A conditioned attic followed by an unvented attic leaves the unvented
    /// flag on the one Attic zone: the conditioned declaration must not
    /// poison its sibling's <Vented>false</Vented> through the zone map's
    /// first-insertion rule (base-atticroof-conditioned.xml).
    #[test]
    fn a_conditioned_attic_does_not_poison_an_unvented_sibling() {
        let xml = zones_only_groups_xml(
            "<Attics>\
             <Attic><SystemIdentifier id='Attic1'/>\
             <AtticType><Attic><Conditioned>true</Conditioned></Attic></AtticType>\
             <FloorArea units='m2'>20</FloorArea></Attic>\
             <Attic><SystemIdentifier id='Attic2'/>\
             <AtticType><Attic><Vented>false</Vented></Attic></AtticType>\
             <FloorArea units='m2'>30</FloorArea></Attic>\
             </Attics>",
            SLAB_ON_GRADE_FOUNDATION,
        );
        let building = parse_building(&xml).expect("the document parses");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("the unvented sibling builds an Attic zone");
        assert!(
            !attic.vented,
            "the sibling's <Vented>false</Vented> must survive the conditioned declaration"
        );
    }

    /// A conditioned garage declaration and its surfaces merge into the
    /// conditioned space rather than leaving a contradictory second zone.
    #[test]
    fn conditioned_garage_declaration_merges_into_the_conditioned_zone() {
        let xml = zones_only_groups_xml(
            "<Garages><Garage><SystemIdentifier id='Garage1'/>\
             <GarageType><Conditioned>true</Conditioned></GarageType>\
             <FloorArea units='m2'>30</FloorArea></Garage></Garages>",
            SLAB_ON_GRADE_FOUNDATION,
        )
        .replacen(
            "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>",
            "<InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>",
            1,
        );
        let building = parse_building(&xml).expect("the document parses");
        let wall = building
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "W1")
            .expect("the garage wall parses");
        assert_eq!(wall.interior, ZoneRef::modelled("conditioned"));
        assert!(
            building.conditioned_garage_merged,
            "a conditioned garage must record its merge on Building"
        );
        assert!(
            !building
                .zones
                .iter()
                .any(|zone| zone.kind == SpaceKind::Garage),
            "a conditioned garage must not also build an unconditioned Garage zone: {:?}",
            building.zones
        );
    }

    /// A conditioned attic flag set to `false` preserves the separate Attic
    /// zone with its default vented state.
    #[test]
    fn unconditioned_attic_declaration_preserves_the_attic_zone() {
        let xml = zones_only_groups_xml(
            "<Attics><Attic><SystemIdentifier id='Attic1'/>\
             <AtticType><Attic><Conditioned>false</Conditioned></Attic></AtticType>\
             <FloorArea units='m2'>20</FloorArea></Attic></Attics>",
            SLAB_ON_GRADE_FOUNDATION,
        );
        let building = parse_building(&xml).expect("the document parses");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("<Conditioned>false</Conditioned> must preserve the Attic zone");
        assert!(attic.vented, "an attic without <Vented> defaults to vented");
    }

    /// A conditioned garage flag set to `false` preserves the separate Garage
    /// zone and does not set `conditioned_garage_merged`.
    #[test]
    fn unconditioned_garage_declaration_preserves_the_garage_zone() {
        let xml = zones_only_groups_xml(
            "<Garages><Garage><SystemIdentifier id='Garage1'/>\
             <GarageType><Conditioned>false</Conditioned></GarageType>\
             <FloorArea units='m2'>30</FloorArea></Garage></Garages>",
            SLAB_ON_GRADE_FOUNDATION,
        );
        let building = parse_building(&xml).expect("the document parses");
        assert!(
            building.models_garage(),
            "<Conditioned>false</Conditioned> must preserve the Garage zone"
        );
        assert!(
            !building.conditioned_garage_merged,
            "an unconditioned garage must not set conditioned_garage_merged"
        );
    }

    /// A wall-referenced conditioned garage (without `<Enclosure><Garages>`)
    /// merges into the conditioned zone and records `conditioned_garage_merged`.
    #[test]
    fn wall_referenced_conditioned_garage_records_merged_state() {
        let xml = zones_only_groups_xml("", SLAB_ON_GRADE_FOUNDATION).replacen(
            "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>",
            "<InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>",
            1,
        );
        let building = parse_building(&xml).expect("the document parses");
        assert!(!building.models_garage());
        assert!(
            building.conditioned_garage_merged,
            "a wall referencing garage - conditioned must set conditioned_garage_merged"
        );
    }

    /// When one attic carries both <Vented> and <Conditioned>, <Vented>
    /// wins and the attic keeps its own zone (OpenStudio-HPXML
    /// hpxml.rb:3515-3522).
    #[test]
    fn a_present_vented_flag_wins_over_a_conditioned_flag() {
        for (vented, expected) in [("true", true), ("false", false)] {
            let xml = zones_only_groups_xml(
                &format!(
                    "<Attics><Attic><SystemIdentifier id='Attic1'/>\
                     <AtticType><Attic><Vented>{vented}</Vented>\
                     <Conditioned>true</Conditioned></Attic></AtticType>\
                     <FloorArea units='m2'>20</FloorArea></Attic></Attics>"
                ),
                SLAB_ON_GRADE_FOUNDATION,
            );
            let building = parse_building(&xml).expect("the document parses");
            let attic = building
                .zones
                .iter()
                .find(|z| z.kind == SpaceKind::Attic)
                .unwrap_or_else(|| panic!("<Vented>{vented}</Vented> must keep the attic zone"));
            assert_eq!(attic.vented, expected, "<Vented>{vented}</Vented>");
        }
    }

    /// Malformed boolean text in either <Vented> or <Conditioned> fails the
    /// parse, whatever the other flag says (fail closed).
    #[test]
    fn malformed_attic_vented_or_conditioned_fails_closed() {
        for (label, body, path) in [
            (
                "vented",
                "<Vented>yes</Vented><Conditioned>true</Conditioned>",
                "Attic/AtticType/Attic/Vented",
            ),
            (
                "conditioned",
                "<Vented>true</Vented><Conditioned>yes</Conditioned>",
                "Attic/AtticType/Attic/Conditioned",
            ),
            (
                "conditioned only",
                "<Conditioned>yes</Conditioned>",
                "Attic/AtticType/Attic/Conditioned",
            ),
        ] {
            let xml = zones_only_groups_xml(
                &format!(
                    "<Attics><Attic><SystemIdentifier id='Attic1'/>\
                     <AtticType><Attic>{body}</Attic></AtticType>\
                     <FloorArea units='m2'>20</FloorArea></Attic></Attics>"
                ),
                SLAB_ON_GRADE_FOUNDATION,
            );
            let err = parse_building(&xml).expect_err("a malformed boolean must fail the parse");
            match err {
                HpxmlError::InvalidField {
                    path: actual_path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(actual_path, path, "{label}");
                    assert_eq!(system_kind, "Attic", "{label}");
                    assert_eq!(system_id, "Attic1", "{label}");
                    assert_eq!(value_received, "yes", "{label}");
                }
                other => panic!("{label}: expected InvalidField, got {other:?}"),
            }
        }
    }

    #[test]
    fn window_missing_area_returns_error() {
        let xml = SAMPLE_XML.replace("<Area units=\"ft2\">15</Area>", "");
        let err = parse_building(&xml).expect_err("expected missing window area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("window 'Window1' is missing required Area element"));
    }

    #[test]
    fn window_zero_area_returns_error() {
        let xml = SAMPLE_XML.replace(
            "<Area units=\"ft2\">15</Area>",
            "<Area units=\"ft2\">0</Area>",
        );
        let err = parse_building(&xml).expect_err("expected zero window area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("window 'Window1' has non-positive area: 0"));
    }

    #[test]
    fn wall_missing_area_returns_error() {
        let xml = SAMPLE_XML.replace("<Area units=\"ft2\">100</Area>", "");
        let err = parse_building(&xml).expect_err("expected missing wall area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("wall 'Wall1' is missing required Area element"));
    }

    #[test]
    fn foundation_wall_missing_area_defaults_to_zero() {
        let xml = SAMPLE_XML.replace("<Area units=\"ft2\">60</Area>", "");
        let building = parse_building(&xml).expect("foundation wall without Area should parse");
        let fw_boundary = building
            .boundaries
            .iter()
            .find(|b| matches!(b.boundary_type, BoundaryType::FoundationWall));
        assert!(
            fw_boundary.is_some(),
            "foundation wall boundary should be present"
        );
        assert_eq!(
            fw_boundary.unwrap().area_m2,
            0.0,
            "FoundationWall with missing Area should default to 0.0"
        );
    }

    #[test]
    fn foundation_wall_area_derived_from_length_and_height() {
        let xml = SAMPLE_XML.replace(
            "<Area units=\"ft2\">60</Area>",
            "<Length units=\"ft\">30</Length><Height units=\"ft\">8</Height>",
        );
        let building =
            parse_building(&xml).expect("foundation wall with Length+Height should parse");
        let fw = building
            .boundaries
            .iter()
            .find(|b| matches!(b.boundary_type, BoundaryType::FoundationWall))
            .expect("foundation wall boundary should be present");
        let length_m = 30.0 * 0.3048;
        let height_m = 8.0 * 0.3048;
        let expected = length_m * height_m;
        assert!(
            (fw.area_m2 - expected).abs() < 1e-6,
            "derived area: got {}, expected {} (30ft × 8ft)",
            fw.area_m2,
            expected
        );
        assert!(fw.area_m2 > 0.0, "derived area must be positive");
    }

    #[test]
    fn foundation_wall_non_positive_area_errors() {
        let xml = SAMPLE_XML.replace(
            "<Area units=\"ft2\">60</Area>",
            "<Area units=\"ft2\">-5</Area>",
        );
        let err =
            parse_building(&xml).expect_err("foundation wall with negative area should error");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("foundation wall 'FoundationWall1' has non-positive area"));
    }

    /// A foundation slab sizes its space's floor and volume, so a slab with
    /// no Area is an error naming its location (OS-HPXML requires it).
    #[test]
    fn slab_missing_area_is_an_error() {
        let xml = SAMPLE_XML.replace("<Area units=\"ft2\">80</Area>", "");
        let err = parse_building(&xml).expect_err("a slab without Area must fail");
        assert!(
            err.to_string()
                .contains("slab in 'basement - conditioned' has no Area"),
            "got: {err}"
        );
    }

    #[test]
    fn slab_non_positive_area_errors() {
        let xml = SAMPLE_XML.replace(
            "<Area units=\"ft2\">80</Area>",
            "<Area units=\"ft2\">0</Area>",
        );
        let err = parse_building(&xml).expect_err("slab with zero area should error");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("slab 'Slab1' has non-positive area: 0"));
    }

    #[test]
    fn roof_missing_area_returns_error() {
        let xml = SAMPLE_XML.replace("<Area units=\"ft2\">120</Area>", "");
        let err = parse_building(&xml).expect_err("expected missing roof area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("roof 'Roof1' is missing required Area element"));
    }

    #[test]
    fn floor_missing_area_returns_error() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <FrameFloors>
          <FrameFloor>
            <SystemIdentifier id="Floor1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
          </FrameFloor>
        </FrameFloors>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let err = parse_building(xml).expect_err("expected missing floor area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("floor 'Floor1' is missing required Area element"));
    }

    #[test]
    fn missing_both_floor_area_and_volume_returns_error() {
        let xml = SAMPLE_XML
            .replace(
                "<ConditionedFloorArea units=\"ft2\">2152</ConditionedFloorArea>",
                "",
            )
            .replace(
                "<ConditionedBuildingVolume units=\"ft3\">17216</ConditionedBuildingVolume>",
                "",
            );
        let err = parse_building(&xml).expect_err("expected missing field failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("missing ConditionedFloorArea"), "got: {msg}");
    }

    /// No ConditionedBuildingVolume: OS-HPXML's default, the conditioned
    /// floor area times an 8 ft ceiling, recorded as a warning.
    #[test]
    fn missing_volume_only_takes_the_os_hpxml_default() {
        let xml = SAMPLE_XML.replace(
            "<ConditionedBuildingVolume units=\"ft3\">17216</ConditionedBuildingVolume>",
            "",
        );
        let building = parse_building(&xml).expect("a missing volume takes the default");
        assert_eq!(
            building.conditioned_volume_m3,
            hares_physics::units::volume_ft3_to_m3(2152.0 * 8.0)
        );
        assert!(
            building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("ConditionedBuildingVolume")),
            "got {:?}",
            building.parse_warnings
        );
    }

    #[test]
    fn missing_floor_area_only_returns_error() {
        let xml = SAMPLE_XML.replace(
            "<ConditionedFloorArea units=\"ft2\">2152</ConditionedFloorArea>",
            "",
        );
        let err = parse_building(&xml).expect_err("expected missing floor area failure");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("missing ConditionedFloorArea"), "got: {msg}");
    }

    /// FrameFloor elements (pier-and-beam / raised-floor homes) must parse as
    /// `BoundaryType::Floor`, matching OCHRE's treatment of FrameFloors.
    #[test]
    fn frame_floor_raised_floor_parses_as_floor() {
        let xml = SAMPLE_XML.replace(
            "</Enclosure>",
            r#"<FrameFloors>
              <FrameFloor>
                <SystemIdentifier id="FrameFloor1"/>
                <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
                <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
                <Area units="ft2">200</Area>
                <Insulation>
                  <Layer>
                    <NominalRValue>19</NominalRValue>
                  </Layer>
                </Insulation>
              </FrameFloor>
            </FrameFloors>
            </Enclosure>"#,
        );
        let building = parse_building(&xml).expect("should parse FrameFloor XML");
        let ff = building
            .boundaries
            .iter()
            .find(|b| b.id == "FrameFloor1")
            .expect("FrameFloor1 boundary should exist");

        assert!(matches!(ff.boundary_type, BoundaryType::Floor));
        // 200 ft² → 18.580608 m²
        assert!((ff.area_m2 - 18.580_608).abs() < 1e-4);
        // R-19 (IP) → 3.3450 m²·K/W
        assert!(!ff.r_value_layers_m2_k_w.is_empty());
        let total_r: f64 = ff.r_value_layers_m2_k_w.iter().sum();
        assert!((total_r - 3.345).abs() < 0.01, "R-value: got {total_r}");
    }

    /// FrameFloor over a crawlspace (ExteriorAdjacentTo = crawlspace) parses
    /// correctly as a Floor boundary with foundation exterior.
    #[test]
    fn frame_floor_crawlspace_ceiling_parses_as_floor() {
        let xml = SAMPLE_XML.replace(
            "</Enclosure>",
            r#"<FrameFloors>
              <FrameFloor>
                <SystemIdentifier id="FrameFloor2"/>
                <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
                <ExteriorAdjacentTo>crawlspace - vented</ExteriorAdjacentTo>
                <Area units="ft2">150</Area>
                <Insulation>
                  <Layer>
                    <NominalRValue>30</NominalRValue>
                  </Layer>
                </Insulation>
              </FrameFloor>
            </FrameFloors>
            </Enclosure>"#,
        );
        let building = parse_building(&xml).expect("should parse crawlspace FrameFloor");
        let ff = building
            .boundaries
            .iter()
            .find(|b| b.id == "FrameFloor2")
            .expect("FrameFloor2 boundary should exist");

        assert!(matches!(ff.boundary_type, BoundaryType::Floor));
        // 150 ft² → 13.935456 m²
        assert!((ff.area_m2 - 13.935_456).abs() < 1e-4);
        // R-30 (IP) → 5.2834 m²·K/W
        assert!(!ff.r_value_layers_m2_k_w.is_empty());
        let total_r: f64 = ff.r_value_layers_m2_k_w.iter().sum();
        assert!((total_r - 5.283).abs() < 0.01, "R-value: got {total_r}");
    }

    /// Wrap a window snippet in a minimal house. Window-field tests may omit
    /// the adjacency children because they exercise shading and optics rather
    /// than topology; this fixture completes them with the conditioned space
    /// and outdoors so the parser's fail-closed endpoint validation is met.
    fn xml_with_window(window_xml: &str) -> String {
        let window_xml = if window_xml.contains("<InteriorAdjacentTo>") {
            window_xml.to_string()
        } else {
            window_xml.replacen(
                "</Window>",
                "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\
                 <ExteriorAdjacentTo>outside</ExteriorAdjacentTo></Window>",
                1,
            )
        };
        format!(
            r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Windows>
          {window_xml}
        </Windows>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#
        )
    }

    fn xml_with_skylight(skylight_xml: &str) -> String {
        format!(
            r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Skylights>
          {skylight_xml}
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#
        )
    }

    // ── Skylight parsing tests ──────────────────────────────────────────

    #[test]
    fn window_no_interior_shading_fraction_is_1() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
                <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        assert_eq!(building.windows.len(), 1);
        let w = &building.windows[0];
        assert!((w.interior_shading_fraction - 1.0).abs() < f64::EPSILON);
        // effective SHGC unmodified: 0.40 * 1.0 = 0.40
        let effective = w.shgc.unwrap() * w.interior_shading_fraction;
        assert!((effective - 0.40).abs() < f64::EPSILON);
    }

    #[test]
    fn window_with_summer_shading_coefficient() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
                <InteriorShading>
                    <SystemIdentifier id="W1Shade"/>
                    <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
                </InteriorShading>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let w = &building.windows[0];
        assert!((w.interior_shading_fraction - 0.70).abs() < f64::EPSILON);
        // effective SHGC: 0.40 * 0.70 = 0.28
        let effective = w.shgc.unwrap() * w.interior_shading_fraction;
        assert!((effective - 0.28).abs() < 1e-10);
    }

    #[test]
    fn window_interior_shading_without_summer_coefficient_defaults_070() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
                <InteriorShading>
                    <SystemIdentifier id="W1Shade"/>
                </InteriorShading>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let w = &building.windows[0];
        assert!(
            (w.interior_shading_fraction - 0.70).abs() < f64::EPSILON,
            "should default to 0.70 per RESNET 301, got {}",
            w.interior_shading_fraction,
        );
        // effective SHGC: 0.40 * 0.70 = 0.28
        let effective = w.shgc.unwrap() * w.interior_shading_fraction;
        assert!((effective - 0.28).abs() < 1e-10);
    }

    #[test]
    fn foundation_wall_gets_construction_type_from_foundation() {
        // Add FoundationType to the Foundation element so foundation_name is parsed.
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Basement/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Unfinished Basement"),
        );
        let fnd_wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");
        assert_eq!(
            fnd_wall.construction_type.as_deref(),
            Some("Unfinished Basement"),
        );
        assert_eq!(fnd_wall.insulation_details.as_deref(), Some("Uninsulated"),);
    }

    #[test]
    fn foundation_wall_crawlspace_construction_type() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Crawlspace/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(building.foundation_name.as_deref(), Some("Crawlspace"));
        let fnd_wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");
        assert_eq!(fnd_wall.construction_type.as_deref(), Some("Crawlspace"));
    }

    #[test]
    fn foundation_wall_area_scaling_and_insulation() {
        // FoundationWall with Height=8ft, DepthBelowGrade=4ft → area_scale=0.5
        // Plus R-10 insulation covering half the wall height.
        let xml = SAMPLE_XML
            .replace(
                "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
                "<Foundation>\n            <FoundationType><Basement/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            )
            .replace(
                "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n          </FoundationWall>",
                "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n            <Height units=\"ft\">8</Height>\n            <DepthBelowGrade units=\"ft\">4</DepthBelowGrade>\n            <Insulation>\n              <Layer>\n                <NominalRValue>10</NominalRValue>\n                <DistanceToTopOfInsulation units=\"ft\">0</DistanceToTopOfInsulation>\n                <DistanceToBottomOfInsulation units=\"ft\">4</DistanceToBottomOfInsulation>\n              </Layer>\n            </Insulation>\n          </FoundationWall>",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        let fnd_wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");

        // Area: 60 ft² × 0.0929 m²/ft² × (4/8) = ~2.787 m²
        let original_area_m2 = 60.0 * 0.092_903_04;
        assert!(
            (fnd_wall.area_m2 - original_area_m2 * 0.5).abs() < 0.01,
            "area should be halved: got {}, expected {}",
            fnd_wall.area_m2,
            original_area_m2 * 0.5
        );

        // Insulation: 4ft depth, 8ft height → 4/8 = 0.5 ≤ height/2 → "Half R10"
        // NominalRValue=10 is IP (HPXML stores IP), our code converts then back.
        assert_eq!(
            fnd_wall.insulation_details.as_deref(),
            Some("Half R10"),
            "half-height R-10 insulation expected"
        );

        // Regression: the below-grade wall carries no centroid depth of its
        // own; the envelope conversion resolves the ISO 13370 equivalent
        // depth. The above-grade sibling holds the complementary net area.
        assert_eq!(fnd_wall.foundation_depth_m, None);
        assert!(
            fnd_wall.foundation_wall_spec.is_some(),
            "the ground-coupled wall carries its typed SI spec"
        );
        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the above-grade sibling is emitted");
        assert_eq!(above.exterior, ZoneRef::Outdoor);
        assert!(
            (above.area_m2 - original_area_m2 * 0.5).abs() < 0.01,
            "the sibling holds the above-grade net area: got {}",
            above.area_m2
        );
    }

    /// A missing wall height defaults to one foot for the below-grade area
    /// ratio as well as for depth validation.
    #[test]
    fn foundation_wall_missing_height_scales_area_by_default_height() {
        let xml = SAMPLE_XML.replace(
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n          </FoundationWall>",
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n            <DepthBelowGrade units=\"ft\">0.5</DepthBelowGrade>\n          </FoundationWall>",
        );
        let building =
            parse_building(&xml).expect("the one-foot default accepts a half-foot depth");
        let wall = building
            .boundaries
            .iter()
            .find(|boundary| boundary.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");

        let declared_area_m2 = 60.0 * 0.092_903_04;
        // The connected slab's square-plan exposed perimeter over the wall's
        // gross length sets the exposed fraction.
        let slab_perimeter_m = 4.0 * (80.0 * 0.092_903_04f64).sqrt();
        let wall_length_m = 60.0 * 0.3048;
        let exposed_fraction = (slab_perimeter_m / wall_length_m).min(1.0);
        assert!(
            (wall.area_m2 - declared_area_m2 * exposed_fraction * 0.5).abs() < 1e-9,
            "a half-foot burial in the defaulted one-foot wall keeps half the exposed area: got {}, expected {}",
            wall.area_m2,
            declared_area_m2 * exposed_fraction * 0.5
        );
        assert_eq!(
            wall.foundation_depth_m, None,
            "the below-grade wall's ISO depth is resolved at envelope conversion"
        );
    }

    /// Insulation covering half of the defaulted one-foot wall is half-wall
    /// insulation, just as it is when the height is declared explicitly.
    #[test]
    fn foundation_wall_missing_height_classifies_half_wall_insulation() {
        let xml = SAMPLE_XML.replace(
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n          </FoundationWall>",
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n            <DepthBelowGrade units=\"ft\">0.5</DepthBelowGrade>\n            <Insulation><Layer><NominalRValue>10</NominalRValue>\n              <DistanceToTopOfInsulation units=\"ft\">0</DistanceToTopOfInsulation>\n              <DistanceToBottomOfInsulation units=\"ft\">0.5</DistanceToBottomOfInsulation>\n            </Layer></Insulation>\n          </FoundationWall>",
        );
        let building = parse_building(&xml).expect("the one-foot default accepts the wall");
        let wall = building
            .boundaries
            .iter()
            .find(|boundary| boundary.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");

        assert_eq!(wall.insulation_details.as_deref(), Some("Half R10"));
    }

    /// The foundation is as tall as its tallest foundation wall, not its
    /// first, and its volume is the slab area times that height
    /// (OS-HPXML geometry.rb `calculate_zone_volume`); the declared
    /// Foundation FloorArea does not size it.
    #[test]
    fn foundation_zone_volume_is_the_slab_area_times_the_tallest_wall() {
        let wall = |id: &str, height_ft: f64| {
            format!(
                "<FoundationWall>\n            <SystemIdentifier id=\"{id}\"/>\n            <InteriorAdjacentTo>basement - unconditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n            <Height units=\"ft\">{height_ft}</Height>\n          </FoundationWall>"
            )
        };
        let xml = SAMPLE_XML
            .replace(
                "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n          </FoundationWall>",
                &format!("{}{}", wall("FoundationWall1", 3.0), wall("FoundationWall2", 7.0)),
            )
            .replace(
                "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>",
                "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - unconditioned</InteriorAdjacentTo>",
            );

        let building = parse_building(&xml).expect("parse should succeed");
        let foundation = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");

        let height_m = hares_physics::units::length_ft_to_m(7.0);
        let expected_volume_m3 = hares_physics::units::area_ft2_to_m2(80.0) * height_m;
        let actual_volume_m3 = foundation.volume_m3.expect("foundation volume expected");
        assert!(
            (actual_volume_m3 - expected_volume_m3).abs() < 1e-9,
            "foundation volume: got {actual_volume_m3}, expected {expected_volume_m3}"
        );
        assert_eq!(foundation.height_m, Some(height_m));
    }

    #[test]
    fn foundation_floor_area_is_derived_from_the_foundation_slabs() {
        // The document declares no <Foundation><FloorArea>: the foundation's
        // floor area is its slabs' area sum (OS-HPXML v1.12.0 geometry.rb
        // 1315-1324, calculate_zone_volume; the conditioned floor area's
        // split is the floors and slabs adjacent to conditioned space,
        // geometry.rb 750-771, apply_conditioned_floor_area), not the
        // floor-count ratio.
        let xml = SAMPLE_XML
            .replace(
                "</BuildingConstruction>",
                "<NumberofConditionedFloors>2</NumberofConditionedFloors>\n          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>\n        </BuildingConstruction>",
            )
            .replace(
                "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
                "<Foundation>\n            <FoundationType><Basement><Conditioned>false</Conditioned></Basement></FoundationType>\n          </Foundation>",
            )
            .replace(
                "<InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>",
                "<InteriorAdjacentTo>basement - unconditioned</InteriorAdjacentTo>",
            );

        let building = parse_building(&xml).expect("parse should succeed");
        let conditioned = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
            .expect("conditioned zone expected");
        let foundation = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");

        // The slab adjacent to the basement is 80 ft2: the split takes the
        // foundation's slab area, not half the CFA (the floor-count ratio).
        let conditioned_area_m2 = conditioned
            .floor_area_m2
            .expect("conditioned area expected");
        let expected_conditioned_area_m2 = (2152.0 - 80.0) * 0.092_903_04;
        assert!(
            (conditioned_area_m2 - expected_conditioned_area_m2).abs() < 1e-6,
            "conditioned area from the slab-derived split: got {}, expected {}",
            conditioned_area_m2,
            expected_conditioned_area_m2
        );
        let foundation_area_m2 = foundation.floor_area_m2.expect("foundation area expected");
        let expected_foundation_area_m2 = 80.0 * 0.092_903_04;
        assert!(
            (foundation_area_m2 - expected_foundation_area_m2).abs() < 1e-6,
            "foundation area from its slabs: got {}, expected {}",
            foundation_area_m2,
            expected_foundation_area_m2
        );
        // The derivation is recorded, citing the reference's rule.
        let derivation = building
            .parse_warnings
            .iter()
            .find(|w| w.message.contains("slab"))
            .expect("the slab derivation is recorded as a parse warning");
        assert!(
            derivation.message.contains("geometry.rb"),
            "the warning cites the reference: {}",
            derivation.message
        );
    }

    #[test]
    fn conditioned_zone_area_excludes_foundation_area_when_basement_present() {
        let xml = SAMPLE_XML
            .replace(
                "</BuildingConstruction>",
                "<NumberofConditionedFloors>2</NumberofConditionedFloors>\n          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>\n        </BuildingConstruction>",
            );

        let building = parse_building(&xml).expect("parse should succeed");
        let conditioned = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
            .expect("conditioned zone expected");
        let foundation = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");

        let conditioned_area_m2 = conditioned
            .floor_area_m2
            .expect("conditioned area expected");
        let foundation_area_m2 = foundation.floor_area_m2.expect("foundation area expected");
        let expected_conditioned_area_m2 = (2152.0 - 800.0) * 0.092_903_04;
        let expected_foundation_area_m2 = 800.0 * 0.092_903_04;

        assert!(
            (conditioned_area_m2 - expected_conditioned_area_m2).abs() < 1e-6,
            "conditioned area: got {}, expected {}",
            conditioned_area_m2,
            expected_conditioned_area_m2
        );
        assert!(
            (foundation_area_m2 - expected_foundation_area_m2).abs() < 1e-6,
            "foundation area: got {}, expected {}",
            foundation_area_m2,
            expected_foundation_area_m2
        );

        let ceiling_height_m = building.ceiling_height_m;
        let conditioned_volume_m3 = conditioned.volume_m3.expect("conditioned volume expected");
        assert!(
            (conditioned_volume_m3 - conditioned_area_m2 * ceiling_height_m).abs() < 1e-6,
            "conditioned volume should follow updated area * ceiling height"
        );
    }

    #[test]
    fn conditioned_zone_area_passthrough_for_slab_without_below_grade_levels() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><SlabOnGrade/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );

        let building = parse_building(&xml).expect("parse should succeed");
        let conditioned = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
            .expect("conditioned zone expected");

        let conditioned_area_m2 = conditioned
            .floor_area_m2
            .expect("conditioned area expected");
        let expected_conditioned_area_m2 = 2152.0 * 0.092_903_04;

        assert!(
            (conditioned_area_m2 - expected_conditioned_area_m2).abs() < 1e-6,
            "conditioned area: got {}, expected {}",
            conditioned_area_m2,
            expected_conditioned_area_m2
        );
    }

    #[test]
    fn foundation_wall_no_foundation_type_keeps_wall_type() {
        // Without FoundationType, foundation_name is None, so construction_type
        // stays as the WallType (parsed by extract_construction_metadata).
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert!(building.foundation_name.is_none());
        let fnd_wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::FoundationWall)
            .expect("foundation wall expected");
        // No override -- construction_type comes from WallType (None in this XML).
        assert!(fnd_wall.construction_type.is_none());
    }

    #[test]
    fn finished_basement_from_conditioned_element() {
        // HPXML 4.x: <Basement><Conditioned>true</Conditioned></Basement>
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Basement><Conditioned>true</Conditioned></Basement></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Finished Basement")
        );
    }

    #[test]
    fn unfinished_basement_from_conditioned_false() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Basement><Conditioned>false</Conditioned></Basement></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Unfinished Basement")
        );
    }

    #[test]
    fn finished_basement_from_floor_count_heuristic() {
        // OCHRE heuristic: total_floors > floors_above_grade → Finished Basement.
        // No <Conditioned> element, so falls back to floor count comparison.
        let xml = SAMPLE_XML
            .replace(
                "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
                "<Foundation>\n            <FoundationType><Basement/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            )
            .replace(
                "</BuildingConstruction>",
                "<NumberofConditionedFloors>2</NumberofConditionedFloors>\n          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>\n        </BuildingConstruction>",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Finished Basement")
        );
    }

    #[test]
    fn unfinished_basement_from_equal_floor_counts() {
        // total_floors == floors_above_grade → Unfinished Basement.
        let xml = SAMPLE_XML
            .replace(
                "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
                "<Foundation>\n            <FoundationType><Basement/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            )
            .replace(
                "</BuildingConstruction>",
                "<NumberofConditionedFloors>1</NumberofConditionedFloors>\n          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>\n        </BuildingConstruction>",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Unfinished Basement")
        );
    }

    #[test]
    fn conditioned_element_takes_priority_over_floor_count() {
        // <Conditioned>false</Conditioned> overrides floor count heuristic.
        let xml = SAMPLE_XML
            .replace(
                "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
                "<Foundation>\n            <FoundationType><Basement><Conditioned>false</Conditioned></Basement></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            )
            .replace(
                "</BuildingConstruction>",
                "<NumberofConditionedFloors>2</NumberofConditionedFloors>\n          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>\n        </BuildingConstruction>",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        // Explicit Conditioned=false wins over floor count heuristic (which would say Finished).
        assert_eq!(
            building.foundation_name.as_deref(),
            Some("Unfinished Basement")
        );
    }

    #[test]
    fn slab_on_grade_foundation_name_is_none() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><SlabOnGrade/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert!(building.foundation_name.is_none());
    }

    #[test]
    fn unknown_foundation_type_rejected_with_parse_error() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><UnknownType/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let result = parse_building(&xml);
        assert!(
            result.is_err(),
            "expected parse error for unknown FoundationType"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(&err, HpxmlError::Parse(msg) if msg.message.contains("UnknownType")),
            "expected Parse error mentioning UnknownType, got: {:?}",
            err
        );
    }

    #[test]
    fn missing_foundations_group_applies_slab_on_grade_default() {
        // Remove <Foundations> entirely — the parser should succeed and apply
        // slab-on-grade defaults (foundation_name=None). A Foundation zone may
        // still be created by ensure_referenced_zones_exist when boundaries
        // reference it, but foundation_name stays None.
        let xml = SAMPLE_XML.replace(
            "\n        <Foundations>\n          <Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>\n        </Foundations>",
            "",
        );
        let building = parse_building(&xml).expect("parse should succeed without <Foundations>");
        // Slab-on-grade default: foundation_name is None.
        assert!(
            building.foundation_name.is_none(),
            "foundation_name must be None for slab-on-grade default, got {:?}",
            building.foundation_name
        );
        // Verify the parse produced a valid building with zones.
        assert!(
            !building.zones.is_empty(),
            "building must have at least one zone"
        );
        assert!(
            building
                .zones
                .iter()
                .any(|z| z.kind == SpaceKind::Indoor && z.is_conditioned()),
            "conditioned zone expected"
        );
    }

    #[test]
    fn missing_foundations_and_slabs_is_a_structured_parse_warning() {
        // With neither <Foundations> nor a <Slab> the slab-on-grade default
        // is missing input, not a declared choice: the parse warning the
        // dwelling's warning log carries must name it.
        let xml = SAMPLE_XML
            .replace(
                "\n        <Foundations>\n          <Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>\n        </Foundations>",
                "",
            )
            .replace(
                "\n        <Slabs>\n          <Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>\n        </Slabs>",
                "",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        assert!(
            building.foundation_name.is_none(),
            "slab-on-grade default: foundation_name must be None"
        );
        let warning = building
            .parse_warnings
            .iter()
            .find(|w| w.message.contains("no <Foundations> group"))
            .expect("the slab-on-grade default must be a structured parse warning");
        assert_eq!(warning.source.as_ref(), "hpxml");
    }

    #[test]
    fn missing_foundations_with_explicit_slab_is_not_a_structured_warning() {
        // SAMPLE_XML declares its slab explicitly and carries no
        // <FoundationType>: the slab-on-grade default is the document's own
        // declaration, so no structured warning is due.
        let xml = SAMPLE_XML.replace(
            "\n        <Foundations>\n          <Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>\n        </Foundations>",
            "",
        );
        assert!(
            !xml.contains("<Foundations>"),
            "the anchor must remove the <Foundations> group"
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert!(
            !building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("no <Foundations> group")),
            "an explicit slab is not missing input, got {:?}",
            building.parse_warnings
        );
    }

    // ── Foundation zone invariant ─────────────────────────────────────

    /// Isolate the invariant's decision by directly constructing the derived
    /// state it guards. The hares-core assembly test reaches the same state
    /// from HPXML with a named foundation that has no geometry.
    fn building_without_foundation_zone() -> super::Building {
        let mut building = parse_building(SAMPLE_XML).expect("parse should succeed");
        building.foundation_name = Some("Crawlspace".to_string());
        building
            .zones
            .retain(|z| !(z.kind == SpaceKind::Foundation));
        assert!(
            !building
                .zones
                .iter()
                .any(|z| z.kind == SpaceKind::Foundation),
            "fixture must reproduce the gated state: no Foundation zone"
        );
        building
    }

    #[test]
    fn foundation_zone_invariant_warns_for_a_named_foundation_type_without_a_zone() {
        let warning = check_foundation_zone_invariant(&building_without_foundation_zone())
            .expect("a named foundation type without a Foundation zone must warn");
        assert_eq!(warning.source.as_ref(), "hpxml");
        assert!(
            warning.message.contains("Crawlspace"),
            "the warning must name the foundation type, got: {}",
            warning.message
        );
        assert_eq!(warning.step_index, None);
    }

    #[test]
    fn foundation_zone_invariant_is_silent_without_a_foundation_type() {
        // The missing-<Foundations> parse warning already covers the
        // unnamed document: no duplicate from the invariant.
        let mut building = building_without_foundation_zone();
        building.foundation_name = None;
        assert!(
            check_foundation_zone_invariant(&building).is_none(),
            "no foundation type means no invariant warning"
        );
    }

    #[test]
    fn foundation_zone_invariant_is_silent_for_a_merged_conditioned_foundation() {
        // A conditioned foundation merged into the conditioned space has no
        // Foundation zone by design.
        let mut building = building_without_foundation_zone();
        building.foundation_name = Some("Finished Basement".to_string());
        building.conditioned_foundation_merged = true;
        assert!(
            check_foundation_zone_invariant(&building).is_none(),
            "a merged conditioned foundation has no Foundation zone by design"
        );
    }

    // ── Foundation zone vented defaults ─────────────────────────────────

    #[test]
    fn crawlspace_defaults_vented_true_when_no_explicit_vented_element() {
        // OCHRE hpxml.py:689: crawlspaces default to vented: true.
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Crawlspace/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let foundation = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");
        assert!(
            foundation.vented,
            "crawlspace without explicit <Vented> must default to vented: true"
        );
    }

    #[test]
    fn crawlspace_explicit_vented_false_overrides_default() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Crawlspace><Vented>false</Vented></Crawlspace></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let foundation = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");
        assert!(
            !foundation.vented,
            "explicit <Vented>false</Vented> must override crawlspace default → vented: false"
        );
    }

    #[test]
    fn basement_defaults_vented_false_when_no_explicit_vented_element() {
        // OCHRE hpxml.py:691: basements default to vented: false.
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Basement/></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let foundation = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");
        assert!(
            !foundation.vented,
            "basement without explicit <Vented> must default to vented: false"
        );
    }

    #[test]
    fn basement_explicit_vented_true_overrides_default() {
        let xml = SAMPLE_XML.replace(
            "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
            "<Foundation>\n            <FoundationType><Basement><Vented>true</Vented></Basement></FoundationType>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let foundation = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Foundation)
            .expect("foundation zone expected");
        assert!(
            foundation.vented,
            "explicit <Vented>true</Vented> must override basement default → vented: true"
        );
    }

    // ── Slab insulation detail tests ────────────────────────────────────

    #[test]
    fn slab_uninsulated() {
        // Default SAMPLE_XML slab has no insulation elements.
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        assert_eq!(slab.insulation_details.as_deref(), Some("Uninsulated"));
    }

    #[test]
    fn slab_perimeter_insulation() {
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <PerimeterInsulation><Layer><NominalRValue>10</NominalRValue><InsulationDepth>2</InsulationDepth></Layer></PerimeterInsulation>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        assert_eq!(
            slab.insulation_details.as_deref(),
            Some("2ft R10 Perimeter")
        );
    }

    #[test]
    fn slab_underslab_whole() {
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <UnderSlabInsulation><Layer><NominalRValue>10</NominalRValue><InsulationSpansEntireSlab>true</InsulationSpansEntireSlab></Layer></UnderSlabInsulation>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        assert_eq!(slab.insulation_details.as_deref(), Some("R10 Whole Slab"));
    }

    #[test]
    fn slab_underslab_partial() {
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <UnderSlabInsulation><Layer><NominalRValue>10</NominalRValue><InsulationWidth>4</InsulationWidth></Layer></UnderSlabInsulation>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        assert_eq!(slab.insulation_details.as_deref(), Some("4ft R10 Exterior"));
        let spec = slab
            .slab_spec
            .as_ref()
            .expect("the slab has a thermal spec");
        assert!(
            (spec.under_slab_insulation_r_m2_k_w - hares_physics::units::r_value_ip_to_si(10.0))
                .abs()
                < 1e-9
        );
        assert!((spec.under_slab_insulation_width_m - 4.0 * 0.3048).abs() < 1e-9);
        assert!(!spec.under_slab_insulation_spans_entire_slab);
    }

    #[test]
    fn slab_minimal_insulation() {
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <PerimeterInsulation><Layer><NominalRValue>500</NominalRValue></Layer></PerimeterInsulation>\n            <UnderSlabInsulation><Layer><NominalRValue>500</NominalRValue></Layer></UnderSlabInsulation>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        assert_eq!(slab.insulation_details.as_deref(), Some("Minimal"));
    }

    // ── Slab perimeter parsing regression tests ─────────────────────────

    #[test]
    fn slab_exposed_perimeter_parsed_from_hpxml_4x() {
        // Regression: <ExposedPerimeter> (HPXML 4.x) was silently ignored
        // because the code only looked for <Perimeter> (HPXML 3.x).
        // 140.0 ft → 42.672 m.
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <ExposedPerimeter>140.0</ExposedPerimeter>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        let perimeter = slab
            .perimeter_m
            .expect("perimeter should be parsed from <ExposedPerimeter>");
        // 140 ft → 42.672 m (±0.01)
        let expected_m = 140.0 * 0.3048;
        assert!(
            (perimeter - expected_m).abs() < 0.01,
            "expected {expected_m} m, got {perimeter} m"
        );
    }

    #[test]
    fn slab_perimeter_falls_back_to_hpxml_3x_element() {
        // HPXML 3.x uses <Perimeter> instead of <ExposedPerimeter>.
        // The fallback path should still parse it.
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <Perimeter>100.0</Perimeter>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        let perimeter = slab
            .perimeter_m
            .expect("perimeter should be parsed from <Perimeter>");
        let expected_m = 100.0 * 0.3048;
        assert!(
            (perimeter - expected_m).abs() < 0.01,
            "expected {expected_m} m, got {perimeter} m"
        );
    }

    #[test]
    fn slab_perimeter_insulation_r_value_parsed_from_hpxml() {
        // Regression: perimeter_insulation_r_m2_k_w was untested at the
        // HPXML parsing level. NominalRValue=5 IP (ft²·°F·h/Btu)
        // converts to ≈ 0.88 m²·K/W (SI).
        let xml = SAMPLE_XML.replace(
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n          </Slab>",
            "<Slab>\n            <SystemIdentifier id=\"Slab1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">80</Area>\n            <PerimeterInsulation><Layer><NominalRValue>5</NominalRValue><InsulationDepth>2</InsulationDepth></Layer></PerimeterInsulation>\n          </Slab>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let slab = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Slab)
            .expect("slab expected");
        let r_si = slab
            .perimeter_insulation_r_m2_k_w
            .expect("perimeter insulation R-value should be parsed");
        // R-5 IP ≈ 0.88 m²·K/W (±0.02)
        let expected_r_si = 0.88;
        assert!(
            (r_si - expected_r_si).abs() < 0.02,
            "expected R-5 IP ≈ {expected_r_si} m²·K/W, got {r_si}"
        );
        assert_eq!(
            slab.insulation_details.as_deref(),
            Some("2ft R5 Perimeter"),
            "insulation_details should identify perimeter-only insulation"
        );
    }

    // ── Slab thermal spec tests ─────────────────────────────────────────

    /// The mixed basement + garage fixture: the garage slab keeps its declared
    /// 0.0 ft depth and never inherits the basement wall's 7 ft, while the
    /// basement slab takes the connected wall's perimeter-weighted depth and
    /// 8 in. thickness.
    #[test]
    fn mixed_basement_and_garage_slabs_resolve_space_matched_depths() {
        let xml = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"
        );
        let building = crate::hpxml::parse_hpxml_str(xml).expect("the mixed fixture must parse");
        let basement = building
            .boundaries
            .iter()
            .find(|b| b.id == "Slab1")
            .expect("the fixture declares Slab1");
        let garage = building
            .boundaries
            .iter()
            .find(|b| b.id == "Slab2")
            .expect("the fixture declares Slab2");

        let basement_spec = basement.slab_spec.as_ref().expect("Slab1 has a spec");
        assert!(
            (basement_spec.burial_depth_m - 7.0 * 0.3048).abs() < 1e-9,
            "basement depth: {}",
            basement_spec.burial_depth_m
        );
        assert!((basement_spec.wall_thickness_m - 0.2032).abs() < 1e-9);
        assert_eq!(
            basement.foundation_depth_m,
            Some(basement_spec.burial_depth_m)
        );

        let garage_spec = garage.slab_spec.as_ref().expect("Slab2 has a spec");
        assert_eq!(garage_spec.burial_depth_m, 0.0);
        assert_eq!(garage_spec.wall_thickness_m, 0.30);
        assert_eq!(garage.foundation_depth_m, Some(0.0));
    }

    /// A slab without an identifier still receives its own thermal spec
    /// instead of being skipped by the post-processing pass.
    #[test]
    fn slab_without_system_identifier_still_resolves_thermal_spec() {
        let xml = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"
        )
        .replace("<SystemIdentifier id='Slab2'/>", "");
        let building = crate::hpxml::parse_hpxml_str(&xml)
            .expect("a slab without a SystemIdentifier remains parseable");
        let garage = building
            .boundaries
            .iter()
            .find(|b| {
                b.boundary_type == BoundaryType::Slab && b.interior == ZoneRef::modelled("garage")
            })
            .expect("the garage slab remains in the model");
        let spec = garage
            .slab_spec
            .as_ref()
            .expect("the unidentified slab has a thermal spec");
        assert_eq!(spec.burial_depth_m, 0.0);
        assert_eq!(garage.foundation_depth_m, Some(0.0));
    }

    /// Foundation-wall geometry and insulation do not depend on a document
    /// identifier being present.
    #[test]
    fn foundation_wall_without_system_identifier_uses_declared_geometry() {
        let xml = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"
        )
        .replace("<SystemIdentifier id='FoundationWall1'/>", "")
        .replace("<AttachedToFoundationWall idref='FoundationWall1'/>", "");
        let building = crate::hpxml::parse_hpxml_str(&xml)
            .expect("a foundation wall without a SystemIdentifier remains parseable");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::FoundationWall)
            .expect("the foundation wall remains in the model");
        assert_eq!(wall.foundation_depth_m, None);
        assert_eq!(wall.insulation_details.as_deref(), Some("R9"));
    }

    /// Multiple unidentified ground-coupled walls keep distinct generated
    /// above-grade siblings instead of colliding on the parser's fallback ID.
    #[test]
    fn unidentified_ground_walls_generate_distinct_above_grade_siblings() {
        let mut xml =
            include_str!("../../../../tests/fixtures/parity/resstock_bldg0112631_24h/building.xml")
                .to_string();
        for index in 1..=6 {
            xml = xml.replace(
                &format!("<SystemIdentifier id='FoundationWall{index}'/>"),
                "",
            );
        }

        let building = crate::hpxml::parse_hpxml_str(&xml)
            .expect("unidentified ground walls remain parseable");
        let siblings: Vec<_> = building
            .boundaries
            .iter()
            .filter(|boundary| {
                boundary.boundary_type == BoundaryType::FoundationWall
                    && boundary.exterior == ZoneRef::Outdoor
            })
            .collect();
        assert_eq!(siblings.len(), 6);
        let unique_ids: std::collections::HashSet<_> =
            siblings.iter().map(|boundary| &boundary.id).collect();
        assert_eq!(unique_ids.len(), siblings.len());
    }

    /// An aperture cannot identify one of several walls that all use the
    /// parser's unidentified-wall fallback ID. Accepting the reference would
    /// subtract the aperture from every wall and attach it to the last sibling.
    #[test]
    fn unidentified_wall_aperture_references_fail_closed() {
        let second_wall = "<FoundationWall>\
                           <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
                           <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
                           <Area>600.0</Area><Height>8.0</Height>\
                           <DepthBelowGrade>7.0</DepthBelowGrade></FoundationWall>";
        let window = "<Window><SystemIdentifier id='AmbiguousBasementWindow'/>\
                      <Area>10.0</Area><Azimuth>45</Azimuth><UFactor>0.33</UFactor>\
                      <SHGC>0.45</SHGC><FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='unknown'/></Window>";
        let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace("<SystemIdentifier id='FoundationWall1'/>", "")
            .replace(
                "</FoundationWalls>",
                &format!("{second_wall}</FoundationWalls>"),
            )
            .replace("</Windows>", &format!("{window}</Windows>"));

        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("an aperture reference to duplicated fallback IDs must fail closed");
        assert!(err.to_string().contains("unknown"), "{err}");
    }

    /// Repeated declared IDs are not the parser's unidentified-wall fallback.
    /// Their generated siblings and aperture references remain ambiguous, so
    /// the split must retain its fail-closed collision behavior.
    #[test]
    fn duplicate_declared_ground_wall_ids_fail_closed() {
        let xml =
            include_str!("../../../../tests/fixtures/parity/resstock_bldg0112631_24h/building.xml")
                .replace(
                    "<SystemIdentifier id='FoundationWall2'/>",
                    "<SystemIdentifier id='FoundationWall1'/>",
                );

        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("duplicate declared wall IDs must not be disambiguated silently");
        let message = err.to_string();
        assert!(
            message.contains("FoundationWall1") && message.contains("ambiguous"),
            "{message}"
        );

        // A walkout generates no second sibling, but its declared ID is just
        // as ambiguous when another wall with that ID splits and an aperture
        // references the shared name.
        let walkout_duplicate = "<FoundationWall><SystemIdentifier id='FoundationWall1'/>\
                                 <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
                                 <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
                                 <Area>60.0</Area><Height>8.0</Height>\
                                 <DepthBelowGrade>0.0</DepthBelowGrade></FoundationWall>";
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>10.0</Area>\
                      <Azimuth>45</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace(
                "</FoundationWalls>",
                &format!("{walkout_duplicate}</FoundationWalls>"),
            )
            .replace("</Windows>", &format!("{window}</Windows>"));
        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("a walkout must not make a duplicate declared ID unambiguous");
        assert!(err.to_string().contains("FoundationWall1"), "{err}");
    }

    /// A ground-coupled wall with an above-grade strip splits into a
    /// below-grade wall and an outdoor sibling, apportioning the connected
    /// slab's exposed perimeter. In the garage fixture the basement slab's
    /// 120 ft perimeter over the wall's 150 ft gross length gives an
    /// exposed fraction of 0.8.
    #[test]
    fn ground_foundation_wall_splits_and_apportions_the_slab_perimeter() {
        let xml = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml"
        );
        let building = crate::hpxml::parse_hpxml_str(xml).expect("the garage fixture parses");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1")
            .expect("the ground wall is in the model");
        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the above-grade sibling is emitted");

        let net_m2 = 1200.0 * 0.092_903_04;
        let exposed_fraction = 0.8;
        let below_expected = net_m2 * exposed_fraction * (7.0 / 8.0);
        let above_expected = net_m2 * exposed_fraction * (1.0 / 8.0);
        assert!((wall.area_m2 - below_expected).abs() < 1e-6);
        assert!((above.area_m2 - above_expected).abs() < 1e-6);
        assert!(
            (wall.area_m2 + above.area_m2 - net_m2 * exposed_fraction).abs() < 1e-6,
            "the net opaque area is conserved"
        );
        assert_eq!(wall.exterior, ZoneRef::Ground);
        assert_eq!(above.exterior, ZoneRef::Outdoor);
        assert!(wall.foundation_wall_spec.is_some());
        assert!(above.foundation_wall_spec.is_some());
        assert_eq!(above.foundation_depth_m, None);
    }

    /// Slabs connect to foundation walls by HPXML space, not by the merged
    /// conditioned thermal zone. A separate living-space slab must not change
    /// the basement wall's exposed-perimeter apportionment.
    #[test]
    fn exposed_perimeter_apportionment_uses_the_connected_hpxml_space() {
        let base = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml"
        );
        let living_slab = "<Slab><SystemIdentifier id='LivingSlab'/>\
                           <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
                           <Area>100.0</Area><ExposedPerimeter>1000.0</ExposedPerimeter>\
                           </Slab>";
        let xml = base.replace("</Slabs>", &format!("{living_slab}</Slabs>"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1")
            .expect("the basement wall is in the model");

        let expected = 1200.0 * 0.092_903_04 * 0.8 * (7.0 / 8.0);
        assert!(
            (wall.area_m2 - expected).abs() < 1e-6,
            "the unrelated living-space slab must not alter the basement area: {} vs {expected}",
            wall.area_m2
        );
    }

    /// A same-zone adiabatic party foundation wall keeps its full area and
    /// adjacency and is never split.
    #[test]
    fn non_ground_foundation_walls_keep_their_full_area_and_adjacency() {
        let xml = include_str!("../../../../tests/fixtures/resstock/2025.1/bldg0000013/home.xml");
        let building = crate::hpxml::parse_hpxml_str(xml).expect("the fixture parses");
        let party = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall2")
            .expect("the party foundation wall is in the model");
        assert!(super::is_adiabatic_party_parent(party));
        assert!((party.area_m2 - 186.4 * 0.092_903_04).abs() < 1e-6);
        assert_eq!(party.foundation_wall_spec, None);
        assert_eq!(party.foundation_depth_m, None);
        assert!(
            building
                .boundaries
                .iter()
                .all(|b| b.id != "FoundationWall2__above_grade")
        );
    }

    /// A walkout wall (`DepthBelowGrade == 0`) becomes a single outdoor
    /// boundary, and a fully buried wall (`DepthBelowGrade == Height`) keeps a
    /// single below-grade boundary with no above-grade sibling.
    #[test]
    fn walkout_and_full_burial_limits_split_cleanly() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let walkout = base.replace(
            "<DepthBelowGrade>7.0</DepthBelowGrade>",
            "<DepthBelowGrade>0.0</DepthBelowGrade>",
        );
        assert_ne!(walkout, base, "the walkout edit applies");
        let building = crate::hpxml::parse_hpxml_str(&walkout).expect("the walkout parses");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1")
            .expect("the walkout wall is in the model");
        assert_eq!(wall.exterior, ZoneRef::Outdoor);
        assert!(
            building
                .boundaries
                .iter()
                .all(|b| b.id != "FoundationWall1__above_grade")
        );

        let buried = base.replace(
            "<DepthBelowGrade>7.0</DepthBelowGrade>",
            "<DepthBelowGrade>8.0</DepthBelowGrade>",
        );
        let building = crate::hpxml::parse_hpxml_str(&buried).expect("the buried wall parses");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1")
            .expect("the buried wall is in the model");
        assert_eq!(wall.exterior, ZoneRef::Ground);
        assert!(
            building
                .boundaries
                .iter()
                .all(|b| b.id != "FoundationWall1__above_grade")
        );
    }

    /// A positive subsurface area with no above-grade host fails closed naming
    /// the wall rather than silently losing the aperture or the opaque area.
    #[test]
    fn subsurface_area_without_an_above_grade_host_fails_closed() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>100.0</Area>\
                      <Azimuth>0</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.0</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = base
            .replace(
                "<DepthBelowGrade>7.0</DepthBelowGrade>",
                "<DepthBelowGrade>7.9</DepthBelowGrade>",
            )
            .replace("</Windows>", &format!("{window}</Windows>"));
        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("an unhosted subsurface must fail closed");
        let shown = err.to_string();
        assert!(shown.contains("FoundationWall1"), "{shown}");
    }

    /// Zero exposed perimeter leaves no above-grade host at all. A real
    /// aperture must fail closed rather than becoming outdoor through a zero
    /// exposed subsurface area.
    #[test]
    fn subsurface_with_zero_exposed_perimeter_fails_closed() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml").replace(
            "<ExposedPerimeter>150.0</ExposedPerimeter>",
            "<ExposedPerimeter>0.0</ExposedPerimeter>",
        );
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>10.0</Area>\
                      <Azimuth>0</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = base.replace("</Windows>", &format!("{window}</Windows>"));

        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("an aperture with no exposed host must fail closed");
        assert!(err.to_string().contains("FoundationWall1"), "{err}");
    }

    /// An attached basement window reattaches to the above-grade sibling so it
    /// keeps an outdoor parent.
    #[test]
    fn a_basement_window_reattaches_to_the_above_grade_sibling() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>10.0</Area>\
                      <Azimuth>0</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = base.replace("</Windows>", &format!("{window}</Windows>"));
        assert_ne!(xml, base, "the window edit applies");
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let window = building
            .windows
            .iter()
            .find(|w| w.id == "BasementWindow")
            .expect("the basement window is parsed");
        assert_eq!(
            window.attached_to_wall_id.as_deref(),
            Some("FoundationWall1__above_grade")
        );
    }

    /// Perimeter apportionment scales the opaque notch, not the aperture
    /// itself. OpenStudio-HPXML creates the full-size window beside the
    /// exposed wall's scaled subsurface notch, so the two areas deliberately
    /// differ when the exposed fraction is below one.
    #[test]
    fn an_aperture_on_an_apportioned_wall_keeps_its_full_area() {
        let base = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml"
        );
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>10.0</Area>\
                      <Azimuth>45</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = base.replace("</Windows>", &format!("{window}</Windows>"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");

        let ft2 = 0.092_903_04;
        // At f = 0.8, the 120 ft2 above-grade gross less the 8 ft2 notch
        // leaves 112 ft2; the below-grade opaque area is 840 ft2.
        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the above-grade sibling is emitted");
        assert!((above.area_m2 - 112.0 * ft2).abs() < 1e-9);
        assert!((above.subsurface_area_m2 - 8.0 * ft2).abs() < 1e-9);
        let below = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1")
            .expect("the below-grade wall is emitted");
        assert!((below.area_m2 - 840.0 * ft2).abs() < 1e-9);
        assert!(
            (below.area_m2 + above.area_m2 - 1190.0 * 0.8 * ft2).abs() < 1e-9,
            "the exposed net opaque area is conserved"
        );

        let window = building
            .windows
            .iter()
            .find(|w| w.id == "BasementWindow")
            .expect("the basement window is parsed");
        assert!((window.area_m2 - 10.0 * ft2).abs() < 1e-9);
        assert_eq!(
            window.attached_to_wall_id.as_deref(),
            Some("FoundationWall1__above_grade")
        );
    }

    /// A window that fills the above-grade strip leaves no opaque area there,
    /// but still needs the outdoor sibling as its parent.
    #[test]
    fn window_covering_the_above_grade_strip_keeps_an_outdoor_parent() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace("<Area>1200.0</Area>", "<Area units='m2'>8.0</Area>")
            .replace("<Height>8.0</Height>", "<Height units='m'>8.0</Height>")
            .replace(
                "<DepthBelowGrade>7.0</DepthBelowGrade>",
                "<DepthBelowGrade units='m'>7.0</DepthBelowGrade>",
            );
        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area units='m2'>1.0</Area>\
                      <Azimuth>45</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = base.replace("</Windows>", &format!("{window}</Windows>"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");

        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the aperture retains its above-grade host");
        assert_eq!(above.area_m2, 0.0);
        assert_eq!(above.exterior, ZoneRef::Outdoor);
        let window = building
            .windows
            .iter()
            .find(|w| w.id == "BasementWindow")
            .expect("the basement window is parsed");
        assert_eq!(
            window.attached_to_wall_id.as_deref(),
            Some("FoundationWall1__above_grade")
        );
    }

    /// A walkout keeps its original ID, so its attached door needs no new
    /// parent ID but must still follow the parent's new outdoor adjacency.
    #[test]
    fn a_walkout_door_follows_the_outdoor_parent() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let door = "<Door><SystemIdentifier id='WalkoutDoor'/>\
                    <AttachedToWall idref='FoundationWall1'/><Area>10.0</Area>\
                    <Azimuth>0</Azimuth><RValue>4.4</RValue></Door>";
        let xml = base
            .replace(
                "<DepthBelowGrade>7.0</DepthBelowGrade>",
                "<DepthBelowGrade>0.0</DepthBelowGrade>",
            )
            .replace("</Doors>", &format!("{door}</Doors>"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the walkout parses");

        let door = building
            .boundaries
            .iter()
            .find(|b| b.id == "WalkoutDoor")
            .expect("the walkout door is parsed");
        assert_eq!(door.exterior, ZoneRef::Outdoor);
    }

    /// An existing surface may already use the sibling's deterministic ID.
    /// Accepting the collision would make an aperture's reattached parent
    /// ambiguous, so the split fails closed instead.
    #[test]
    fn above_grade_sibling_id_collision_fails_closed() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let existing = "<Wall><SystemIdentifier id='FoundationWall1__above_grade'/>\
                        <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
                        <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\
                        <Area>1.0</Area></Wall>";
        let xml = base.replace("</Walls>", &format!("{existing}</Walls>"));

        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("a generated sibling ID must not collide with a declared surface");
        assert!(
            err.to_string().contains("FoundationWall1__above_grade"),
            "{err}"
        );
    }

    /// An attached basement door reattaches to the above-grade sibling: its
    /// exterior zone becomes Outdoor rather than the wall's ground adjacency.
    #[test]
    fn a_basement_door_reattaches_to_the_above_grade_sibling() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let door = "<Door><SystemIdentifier id='BasementDoor'/>\
                    <AttachedToWall idref='FoundationWall1'/><Area>10.0</Area>\
                    <Azimuth>0</Azimuth><RValue>4.4</RValue></Door>";
        let xml = base.replace("</Doors>", &format!("{door}</Doors>"));
        assert_ne!(xml, base, "the door edit applies");
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let door = building
            .boundaries
            .iter()
            .find(|b| b.id == "BasementDoor")
            .expect("the basement door is parsed");
        assert_eq!(door.exterior, ZoneRef::Outdoor);
    }

    /// Multiple attached doors without a SystemIdentifier all share the
    /// fallback ID "unknown". Reattaching through each door's boundary index
    /// ensures every door on a split foundation wall moves to Outdoor instead
    /// of updating only the first match.
    #[test]
    fn multiple_unidentified_doors_on_a_split_foundation_wall_all_become_outdoor() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let doors = "<Door><AttachedToWall idref='FoundationWall1'/><Area>10.0</Area>\
                     <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
                     <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
                     <Azimuth>0</Azimuth><RValue>4.4</RValue></Door>\
                     <Door><AttachedToWall idref='FoundationWall1'/><Area>12.0</Area>\
                     <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\
                     <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\
                     <Azimuth>90</Azimuth><RValue>4.4</RValue></Door>";
        let xml = base.replace("</Doors>", &format!("{doors}</Doors>"));
        assert_ne!(xml, base, "the door edit applies");
        let building =
            crate::hpxml::parse_hpxml_str(&xml).expect("the fixture with two doors parses");
        let unidentified_doors: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Door && b.id == "unknown")
            .collect();
        assert_eq!(unidentified_doors.len(), 2, "both unidentified doors stay");
        for door in unidentified_doors {
            assert_eq!(
                door.exterior,
                ZoneRef::Outdoor,
                "each unidentified door on a split foundation wall must become Outdoor"
            );
        }
        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the above-grade sibling is emitted");
        let ft2 = 0.092_903_04;
        assert!(
            (above.subsurface_area_m2 - 22.0 * ft2).abs() < 1e-9,
            "both doors' areas must be subtracted from the above-grade strip"
        );
    }

    /// Dropping an unidentified door on an adiabatic party wall must remove
    /// only that door, while remaining unidentified doors still inherit zones
    /// and reattach to their split foundation wall's above-grade sibling.
    #[test]
    fn unidentified_adiabatic_door_preserves_other_unidentified_doors() {
        let base = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let party_wall = "<Wall><SystemIdentifier id='PartyWall1'/>\
                          <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
                          <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>\
                          <Area>100.0</Area></Wall>";
        let doors = "<Door><AttachedToWall idref='PartyWall1'/><Area>20.0</Area>\
                     <Azimuth>0</Azimuth><RValue>4.4</RValue></Door>\
                     <Door><AttachedToWall idref='FoundationWall1'/><Area>8.0</Area>\
                     <Azimuth>0</Azimuth><RValue>4.4</RValue></Door>\
                     <Door><AttachedToWall idref='FoundationWall1'/><Area>14.0</Area>\
                     <Azimuth>90</Azimuth><RValue>4.4</RValue></Door>";
        let xml = base
            .replace("</Walls>", &format!("{party_wall}</Walls>"))
            .replace("</Doors>", &format!("{doors}</Doors>"));
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let unidentified_doors: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Door && b.id == "unknown")
            .collect();
        assert_eq!(
            unidentified_doors.len(),
            2,
            "only the adiabatic party door is dropped"
        );
        for door in &unidentified_doors {
            assert_eq!(door.interior, ZoneRef::modelled("conditioned"));
            assert_eq!(door.exterior, ZoneRef::Outdoor);
        }
        let above = building
            .boundaries
            .iter()
            .find(|b| b.id == "FoundationWall1__above_grade")
            .expect("the above-grade sibling is emitted");
        let ft2 = 0.092_903_04;
        assert!(
            (above.subsurface_area_m2 - 22.0 * ft2).abs() < 1e-9,
            "each kept door contributes its own area to the above-grade strip"
        );
    }

    /// Site soil properties parsed from `<Site><Soil>` reach the `Building`.
    #[test]
    fn site_soil_properties_reach_the_building() {
        let xml = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"
        )
        .replace(
            "<SiteType>suburban</SiteType>",
            "<SiteType>suburban</SiteType>\
             <Soil><Conductivity>1.1</Conductivity>\
             <extension><Diffusivity>0.02288</Diffusivity></extension></Soil>",
        );
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the site soil must parse");
        assert!((building.soil_conductivity_w_m_k - 1.1 * 1.730_734_666).abs() < 1e-9);
        assert!((building.soil_diffusivity_m2_per_day - 0.051_015).abs() < 1e-6);
    }

    /// A foundation wall whose declared depth exceeds its height fails the
    /// parse naming the wall, rather than scaling its area past the wall.
    #[test]
    fn foundation_wall_depth_above_height_fails_the_parse() {
        let xml = SAMPLE_XML.replace(
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n          </FoundationWall>",
            "<FoundationWall>\n            <SystemIdentifier id=\"FoundationWall1\"/>\n            <InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>\n            <Area units=\"ft2\">60</Area>\n            <Height units=\"ft\">8</Height>\n            <DepthBelowGrade units=\"ft\">10</DepthBelowGrade>\n          </FoundationWall>",
        );
        let err = crate::hpxml::parse_hpxml_str(&xml).expect_err("depth above height must fail");
        let shown = err.to_string();
        assert!(shown.contains("FoundationWall1"), "{shown}");
        assert!(shown.contains("DepthBelowGrade"), "{shown}");
    }

    // ── Furniture boundary auto-generation tests ────────────────────────

    #[test]
    fn furniture_boundaries_generated_for_conditioned_zone() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let furniture: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.id.contains("furniture"))
            .collect();
        // Conditioned zone has floor area → generates furniture boundary.
        assert!(
            furniture.iter().any(|b| b.id == "conditioned_furniture"),
            "conditioned furniture boundary expected"
        );
        let cond_furn = furniture
            .iter()
            .find(|b| b.id == "conditioned_furniture")
            .unwrap();
        // Same-zone: interior == exterior.
        assert_eq!(cond_furn.interior, ZoneRef::modelled("conditioned"));
        assert_eq!(cond_furn.exterior, ZoneRef::modelled("conditioned"));
        // Area = floor_area × 0.4.
        let expected_floor_m2 = 2152.0 * 0.092_903_04;
        assert!(
            (cond_furn.area_m2 - expected_floor_m2 * 0.4).abs() < 0.1,
            "furniture area: got {}, expected {}",
            cond_furn.area_m2,
            expected_floor_m2 * 0.4
        );
    }

    #[test]
    fn furniture_boundary_for_garage() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let garage_furn = building
            .boundaries
            .iter()
            .find(|b| b.id == "garage_furniture");
        assert!(garage_furn.is_some(), "garage furniture boundary expected");
        let gf = garage_furn.unwrap();
        assert_eq!(gf.interior, ZoneRef::modelled("garage"));
        assert_eq!(gf.exterior, ZoneRef::modelled("garage"));
        // Area = 400 ft² × 0.0929 × 0.1
        let expected = 400.0 * 0.092_903_04 * 0.1;
        assert!(
            (gf.area_m2 - expected).abs() < 0.1,
            "garage furniture area: got {}, expected {}",
            gf.area_m2,
            expected
        );
    }

    #[test]
    fn furniture_boundary_for_foundation() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let fnd_furn = building
            .boundaries
            .iter()
            .find(|b| b.id == "foundation_furniture");
        assert!(fnd_furn.is_some(), "foundation furniture boundary expected");
        let ff = fnd_furn.unwrap();
        assert_eq!(ff.interior, ZoneRef::modelled("foundation"));
        assert_eq!(ff.exterior, ZoneRef::modelled("foundation"));
        // Area = 800 ft² × 0.0929 × 0.4
        let expected = 800.0 * 0.092_903_04 * 0.4;
        assert!(
            (ff.area_m2 - expected).abs() < 0.1,
            "foundation furniture area: got {}, expected {}",
            ff.area_m2,
            expected
        );
    }

    #[test]
    fn no_attic_furniture_boundary() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let attic_furn = building
            .boundaries
            .iter()
            .find(|b| b.id == "attic_furniture");
        assert!(
            attic_furn.is_none(),
            "attic should not have furniture boundary"
        );
    }

    #[test]
    fn adjacent_zone_label_parsed() {
        // "other housing unit" parses to the explicit adiabatic condition on
        // the exterior endpoint, leaving the conditioned interior endpoint
        // distinct from a same-key modelled pair.
        let xml = SAMPLE_XML.replace(
            "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>",
            "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        assert_eq!(wall.interior, ZoneRef::modelled("conditioned"));
        assert_eq!(wall.exterior, ZoneRef::Adiabatic);
    }

    #[test]
    fn attic_adjacent_pair_keeps_adiabatic_exterior() {
        // (Attic, Adjacent) keeps the attic interior modelled endpoint and the
        // explicit adiabatic exterior condition. Uses Roof1 whose interior is
        // "attic vented"; change exterior from "outside" to "other housing unit".
        let xml = SAMPLE_XML.replace(
            "<InteriorAdjacentTo>attic vented</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>",
            "<InteriorAdjacentTo>attic vented</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof && b.id == "Roof1")
            .expect("roof expected");
        assert_eq!(roof.interior, ZoneRef::modelled("attic"));
        assert_eq!(roof.exterior, ZoneRef::Adiabatic);
    }

    #[test]
    fn adjacent_interior_keeps_the_adiabatic_condition_separate() {
        // (Adjacent, Attic) keeps the adiabatic interior condition and the
        // modelled attic exterior endpoint (e.g. a party ceiling).
        let xml = SAMPLE_XML.replace(
            "<InteriorAdjacentTo>attic vented</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>",
            "<InteriorAdjacentTo>other housing unit</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof && b.id == "Roof1")
            .expect("roof expected");
        assert_eq!(roof.interior, ZoneRef::Adiabatic);
        assert_eq!(roof.exterior, ZoneRef::modelled("attic"));
    }

    #[test]
    fn adjacent_window_zone_keeps_the_adiabatic_condition_separate() {
        // Window with (Conditioned, Adjacent) keeps the explicit adiabatic
        // exterior endpoint.
        let xml = SAMPLE_XML.replace(
            "<ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            <Area units=\"ft2\">15</Area>\n            <Azimuth>180</Azimuth>\n            <UFactor>0.31</UFactor>\n            <SHGC>0.25</SHGC>",
            "<ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>\n            <Area units=\"ft2\">15</Area>\n            <Azimuth>180</Azimuth>\n            <UFactor>0.31</UFactor>\n            <SHGC>0.25</SHGC>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let window = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Window && b.id == "Window1")
            .expect("window expected");
        assert_eq!(window.interior, ZoneRef::modelled("conditioned"));
        assert_eq!(window.exterior, ZoneRef::Adiabatic);
    }

    #[test]
    fn adjacent_adjacent_boundary_keeps_both_adiabatic_endpoints() {
        // Multi-family party wall between two dwelling units where both sides
        // are "other housing unit": both endpoints carry the explicit
        // adiabatic condition and the boundary is an adiabatic party parent.
        let xml = SAMPLE_XML.replace(
            "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>",
            "<InteriorAdjacentTo>other housing unit</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        assert_eq!(wall.interior, ZoneRef::Adiabatic);
        assert_eq!(wall.exterior, ZoneRef::Adiabatic);
        assert!(super::is_adiabatic_party_parent(wall));
    }

    #[test]
    fn distinct_modelled_zone_endpoints_are_not_an_adiabatic_party_parent() {
        let boundary = super::Boundary {
            interior: ZoneRef::modelled("living"),
            exterior: ZoneRef::modelled("sunroom"),
            ..super::tests::sample_wall_boundary()
        };
        assert!(!super::is_adiabatic_party_parent(&boundary));

        let same_key = super::Boundary {
            interior: ZoneRef::modelled("living"),
            exterior: ZoneRef::modelled("living"),
            ..boundary.clone()
        };
        assert!(super::is_adiabatic_party_parent(&same_key));
    }

    #[test]
    fn equal_non_zone_endpoints_are_not_adiabatic_party_parents() {
        for (interior, exterior) in [
            (ZoneRef::Outdoor, ZoneRef::Outdoor),
            (ZoneRef::Ground, ZoneRef::Ground),
            (
                ZoneRef::Other("unknown".to_string()),
                ZoneRef::Other("unknown".to_string()),
            ),
        ] {
            let boundary = super::Boundary {
                interior,
                exterior,
                ..super::tests::sample_wall_boundary()
            };
            assert!(
                !super::is_adiabatic_party_parent(&boundary),
                "{:?} must not delete party subsurfaces",
                boundary.interior
            );
        }
    }

    #[test]
    fn adjacent_rewrite_maps_only_an_unambiguous_opposite_modelled_endpoint() {
        let (interior, exterior) =
            super::rewrite_adjacent_zone_pair(&ZoneRef::Adiabatic, &ZoneRef::Adiabatic);
        assert_eq!((interior, exterior), (None, None));

        let (interior, exterior) = super::rewrite_adjacent_zone_pair(
            &ZoneRef::modelled("conditioned"),
            &ZoneRef::Adiabatic,
        );
        assert_eq!(
            (interior, exterior),
            (Some(ZoneType::Conditioned), Some(ZoneType::Conditioned))
        );
    }

    fn sample_wall_boundary() -> super::Boundary {
        super::Boundary {
            id: "sample".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 10.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: ZoneRef::modelled("conditioned"),
            exterior: ZoneRef::Outdoor,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
            exterior_override: None,
        }
    }

    // ── Insulation details dispatch tests ───────────────────────────────

    #[test]
    fn wall_has_no_insulation_details() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall)
            .expect("wall expected");
        assert!(
            wall.insulation_details.is_none(),
            "regular walls should not have insulation_details, got {:?}",
            wall.insulation_details
        );
    }

    #[test]
    fn roof_has_no_insulation_details() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof expected");
        assert!(
            roof.insulation_details.is_none(),
            "roofs should not have insulation_details, got {:?}",
            roof.insulation_details
        );
    }

    #[test]
    fn door_has_no_insulation_details() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        for bd in &building.boundaries {
            if bd.boundary_type == BoundaryType::Door {
                assert!(
                    bd.insulation_details.is_none(),
                    "doors should not have insulation_details"
                );
            }
        }
    }

    // ── Wall area reduction tests ───────────────────────────────────────

    #[test]
    fn wall_area_reduced_by_window() {
        // SAMPLE_XML: Wall1 = 100 ft² = 9.290304 m², Window1 = 15 ft² = 1.393546 m²
        // Wall area should be reduced by window area.
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        let original = 100.0 * 0.092_903_04;
        let window = 15.0 * 0.092_903_04;
        assert!(
            (wall.area_m2 - (original - window)).abs() < 0.01,
            "wall area should be reduced: got {}, expected {}",
            wall.area_m2,
            original - window
        );
    }

    #[test]
    fn wall_without_openings_keeps_area() {
        // Remove the window from SAMPLE_XML entirely.
        let xml = SAMPLE_XML.replace(
            "        <Windows>\n          <Window>\n            <SystemIdentifier id=\"Window1\"/>\n            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            <Area units=\"ft2\">15</Area>\n            <Azimuth>180</Azimuth>\n            <UFactor>0.31</UFactor>\n            <SHGC>0.25</SHGC>\n            <FrameType>vinyl</FrameType>\n            <AttachedToWall idref=\"Wall1\"/>\n          </Window>\n        </Windows>",
            "",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        let original = 100.0 * 0.092_903_04;
        assert!(
            (wall.area_m2 - original).abs() < 0.01,
            "wall area unchanged without windows: got {}, expected {}",
            wall.area_m2,
            original
        );
    }

    #[test]
    fn wall_area_plus_subsurface_recovers_gross_exterior_area() {
        // SAMPLE_XML: Wall1 = 100 ft² gross, Window1 = 15 ft² attached.
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        let gross = 100.0 * 0.092_903_04;
        let window = 15.0 * 0.092_903_04;
        assert!(
            (wall.subsurface_area_m2 - window).abs() < 0.01,
            "subsurface_area_m2 should record the attached window, got {}",
            wall.subsurface_area_m2
        );
        assert!(
            (wall.area_m2 + wall.subsurface_area_m2 - gross).abs() < 0.01,
            "net + subsurface should recover the gross wall area, got {} vs {gross}",
            wall.area_m2 + wall.subsurface_area_m2
        );
        // The window's own boundary is a subsurface, not a wall: it records
        // no subsurface area of its own.
        let window_bd = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Window && b.id == "Window1")
            .expect("window boundary expected");
        assert_eq!(window_bd.subsurface_area_m2, 0.0);
    }

    #[test]
    fn oversized_subsurface_keeps_recovered_gross_at_the_declared_wall_area() {
        // A window larger than its parent wall is clamped to a net of 0.0;
        // the recovered gross stays at the wall's declared area instead of
        // inflating with the excess.
        let xml = SAMPLE_XML.replace(
            "<Area units=\"ft2\">15</Area>\n            <Azimuth>180</Azimuth>",
            "<Area units=\"ft2\">150</Area>\n            <Azimuth>180</Azimuth>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Wall && b.id == "Wall1")
            .expect("wall expected");
        let gross = 100.0 * 0.092_903_04;
        assert_eq!(wall.area_m2, 0.0);
        assert!(
            (wall.subsurface_area_m2 - gross).abs() < 0.01,
            "subsurface capped at the declared wall area, got {}",
            wall.subsurface_area_m2
        );
    }

    #[test]
    fn skylight_subtraction_does_not_record_roof_subsurface_area() {
        // A skylight's roof parent records no subsurface area (facade side
        // ratios are a wall-area fact), while its net area still loses the
        // skylight's area.
        let xml = SAMPLE_XML
            .replace(
                "<InteriorAdjacentTo>attic vented</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            <Area units=\"ft2\">120</Area>",
                "<InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>\n            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            <Area units=\"ft2\">120</Area>",
            )
            .replace(
                "</Windows>",
                "</Windows>\n        <Skylights>\n          <Skylight>\n            <SystemIdentifier id=\"Skylight1\"/>\n            <Area units=\"ft2\">12</Area>\n            <Azimuth>180</Azimuth>\n            <UFactor>0.5</UFactor>\n            <SHGC>0.35</SHGC>\n            <AttachedToRoof idref=\"Roof1\"/>\n          </Skylight>\n        </Skylights>",
            );
        let building = parse_building(&xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof && b.id == "Roof1")
            .expect("roof expected");
        let skylight = 12.0 * 0.092_903_04;
        let gross = 120.0 * 0.092_903_04;
        assert_eq!(roof.subsurface_area_m2, 0.0);
        assert!(
            (roof.area_m2 - (gross - skylight)).abs() < 0.01,
            "roof net area loses the skylight, got {}",
            roof.area_m2
        );
    }

    #[test]
    fn skipped_adiabatic_party_door_leaves_no_subsurface_area() {
        // base-bldgtype-multifamily: Wall2 is an adiabatic party surface, so
        // a door attached to it is skipped (never subtracted, never seated).
        // The party wall keeps its declared area with no subsurface record;
        // the exterior wall's subsurface includes its attached door.
        let base = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-bldgtype-multifamily.xml"
        );
        let with_party_door = base.replace(
            "<Doors>\n          <Door>",
            "<Doors>\n          <Door>\n            <SystemIdentifier id='Door2'/>\n            <AttachedToWall idref='Wall2'/>\n            <Area>10.0</Area>\n          </Door>\n          <Door>",
        );
        let building = parse_building(&with_party_door).expect("parse should succeed");
        assert!(
            !building.boundaries.iter().any(|b| b.id == "Door2"),
            "the party door is skipped, not seated"
        );
        let party_wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "Wall2")
            .expect("party wall expected");
        assert_eq!(party_wall.subsurface_area_m2, 0.0);
        let exterior_wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "Wall1")
            .expect("exterior wall expected");
        // The fixture's three windows (35.3 + 35.3 + 52.9 ft²) plus the
        // seated door (20 ft²) all come off Wall1's 685.9 ft².
        let subsurfaces_ft2 = 35.3 + 35.3 + 52.9 + 20.0;
        let gross_ft2 = 685.9;
        assert!(
            (exterior_wall.subsurface_area_m2 - subsurfaces_ft2 * 0.092_903_04).abs() < 0.01,
            "every seated subsurface lands in its wall's record, got {}",
            exterior_wall.subsurface_area_m2
        );
        assert!(
            (exterior_wall.area_m2 + exterior_wall.subsurface_area_m2 - gross_ft2 * 0.092_903_04)
                .abs()
                < 0.01,
            "net + subsurface recovers the gross wall area, got {}",
            exterior_wall.area_m2 + exterior_wall.subsurface_area_m2
        );
    }

    // ── Overhang window height tests ────────────────────────────────────

    /// The window-overhang fragment SAMPLE_XML's Window1 takes, with the
    /// test's own distances: HPXML assumes feet when no unit is stated.
    fn sample_xml_with_overhangs(top_ft: &str, bottom_ft: &str) -> String {
        SAMPLE_XML.replace(
            "<AttachedToWall idref=\"Wall1\"/>\n          </Window>",
            &format!(
                "<Overhangs>\n              <Depth>2.0</Depth>\n              <DistanceToTopOfWindow>{top_ft}</DistanceToTopOfWindow>\n              <DistanceToBottomOfWindow>{bottom_ft}</DistanceToBottomOfWindow>\n            </Overhangs>\n            <AttachedToWall idref=\"Wall1\"/>\n          </Window>"
            ),
        )
    }

    /// The overhang diagnostics render as one clean line: a `\` line
    /// continuation in the literal joins the text, rather than putting a
    /// literal backslash, a newline and its indentation in the message a
    /// user reads when their file is rejected.
    fn assert_single_line_diagnostic(msg: &str) {
        assert!(
            !msg.contains('\\') && !msg.contains('\n'),
            "the diagnostic must render as one clean line, got: {msg:?}"
        );
    }

    #[test]
    fn overhang_window_heights_parse_from_real_fixtures() {
        // The parity fixture's two windows declare 6.22/10.22 and
        // 7.82/11.82 ft: 4.0 ft of aperture each, 1.2192 m.
        let cz4a = include_str!("../../../../tests/fixtures/parity/cz4a_pv_battery/building.xml");
        let building = parse_building(cz4a).expect("the parity fixture parses");
        for window in &building.windows {
            let Some(WindowHeight::Overhang(height)) = window.height else {
                panic!("every cz4a window declares an overhang height");
            };
            assert!(
                (height - 4.0 * 0.3048).abs() < 1e-9,
                "window {} should be 4 ft = 1.2192 m tall, got {height}",
                window.id
            );
        }

        // The ResStock home's Window1 is 12.5 - 9.0 = 3.5 ft and Window3 is
        // 12.1 - 9.0 = 3.1 ft; every window in the home declares an overhang.
        let resstock =
            include_str!("../../../../tests/fixtures/resstock/2025.1/bldg0000022/home.xml");
        let building = parse_building(resstock).expect("the ResStock home parses");
        let height_of = |id: &str| {
            building
                .windows
                .iter()
                .find(|w| w.id == id)
                .unwrap_or_else(|| panic!("{id} exists"))
                .height
        };
        let window1 = height_of("Window1")
            .expect("Window1 declares an overhang")
            .metres();
        assert!((window1 - 3.5 * 0.3048).abs() < 1e-9);
        let window3 = height_of("Window3")
            .expect("Window3 declares an overhang")
            .metres();
        assert!((window3 - 3.1 * 0.3048).abs() < 1e-9);
        assert!(
            matches!(height_of("Window2"), Some(WindowHeight::Overhang(_))),
            "Window2 declares an overhang too (1.0 to 4.5 ft)"
        );
    }

    #[test]
    fn window_without_overhangs_has_no_height() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert_eq!(building.windows.len(), 1);
        assert_eq!(building.windows[0].height, None);
        assert!(
            building
                .parse_warnings
                .iter()
                .all(|warning| !warning.message.to_ascii_lowercase().contains("overhang")),
            "an absent optional Overhangs element must not warn: {:?}",
            building.parse_warnings
        );
    }

    #[test]
    fn overhang_declaring_no_window_distances_leaves_the_height_unset() {
        // HPXML v4's Overhangs requires only Depth: both window distances
        // are optional, so a depth-only overhang is valid input. It cannot
        // shade the window without the aperture, so the geometry degrades to
        // none with a structured warning naming the missing distance.
        let xml = SAMPLE_XML.replace(
            "<AttachedToWall idref=\"Wall1\"/>\n          </Window>",
            "<Overhangs>\n              <Depth>2.0</Depth>\n            </Overhangs>\n            <AttachedToWall idref=\"Wall1\"/>\n          </Window>",
        );
        let building = parse_building(&xml).expect("a depth-only overhang is valid HPXML");
        assert_eq!(building.windows[0].height, None);
        assert_eq!(building.windows[0].overhang, None);
        let warnings = overhang_warnings(&building);
        assert_eq!(
            warnings.len(),
            1,
            "exactly one shading-degraded warning: {warnings:?}"
        );
        assert!(
            warnings[0].contains("Window1") && warnings[0].contains("DistanceToBottomOfWindow"),
            "the warning names the window and the missing distance: {warnings:?}"
        );
    }

    #[test]
    fn overhang_height_equal_to_ceiling_accepts_mixed_units() {
        // SI volume and floor area make the ceiling exactly 8 m, so this
        // exercises equality rather than a value merely close to the bound.
        let xml = sample_xml_with_overhangs("1", "8.3048")
            .replace(
                "<ConditionedFloorArea units=\"ft2\">2152</ConditionedFloorArea>",
                "<ConditionedFloorArea units=\"m2\">100</ConditionedFloorArea>",
            )
            .replace(
                "<ConditionedBuildingVolume units=\"ft3\">17216</ConditionedBuildingVolume>",
                "<ConditionedBuildingVolume units=\"m3\">800</ConditionedBuildingVolume>",
            )
            .replace(
                "<DistanceToTopOfWindow>1</DistanceToTopOfWindow>",
                "<DistanceToTopOfWindow units=\"ft\">1</DistanceToTopOfWindow>",
            )
            .replace(
                "<DistanceToBottomOfWindow>8.3048</DistanceToBottomOfWindow>",
                "<DistanceToBottomOfWindow units=\"m\">8.3048</DistanceToBottomOfWindow>",
            );
        let building = parse_building(&xml).expect("a ceiling-height aperture must parse");
        assert_eq!(building.ceiling_height_m, 8.0);
        assert_eq!(
            building.windows[0].height,
            Some(WindowHeight::Overhang(8.0))
        );
    }

    #[test]
    fn partial_overhang_distances_are_a_parse_error() {
        let cases = [
            (Some("1"), None, "DistanceToBottomOfWindow"),
            (None, Some("4"), "DistanceToTopOfWindow"),
        ];
        for (top, bottom, missing) in cases {
            let xml = SAMPLE_XML.replace(
                "<AttachedToWall idref=\"Wall1\"/>\n          </Window>",
                &format!(
                    "<Overhangs>{}{}</Overhangs>\n            <AttachedToWall idref=\"Wall1\"/>\n          </Window>",
                    top.map_or_else(String::new, |t| format!(
                        "\n              <DistanceToTopOfWindow>{t}</DistanceToTopOfWindow>"
                    )),
                    bottom.map_or_else(String::new, |b| format!(
                        "\n              <DistanceToBottomOfWindow>{b}</DistanceToBottomOfWindow>"
                    ))
                ),
            );
            let err = parse_building(&xml)
                .expect_err("an incomplete overhang declaration must fail the parse");
            let msg = err.to_string();
            assert_single_line_diagnostic(&msg);
            assert!(
                msg.contains("Window1") && msg.contains(missing),
                "error must name the window and the missing element ({missing}), got: {msg}"
            );
        }
    }

    #[test]
    fn non_finite_overhang_distance_is_a_parse_error() {
        for (top, bottom, element, value) in [
            ("nan", "4", "DistanceToTopOfWindow", "nan"),
            ("1", "inf", "DistanceToBottomOfWindow", "inf"),
        ] {
            let xml = sample_xml_with_overhangs(top, bottom);
            let err = parse_building(&xml).expect_err("a non-finite distance must fail the parse");
            let msg = err.to_string();
            assert_single_line_diagnostic(&msg);
            assert!(
                msg.contains("Window1") && msg.contains(element) && msg.contains(value),
                "error must name the window, the element and the value, got: {msg}"
            );
        }
    }

    #[test]
    fn inverted_overhang_distances_are_a_parse_error() {
        for (top, bottom) in [("5", "3"), ("4", "4")] {
            let xml = sample_xml_with_overhangs(top, bottom);
            let err = parse_building(&xml).expect_err("bottom at or below top must fail the parse");
            let msg = err.to_string();
            assert_single_line_diagnostic(&msg);
            assert!(
                msg.contains("Window1") && msg.contains("DistanceToBottomOfWindow"),
                "error must name the window and the element, got: {msg}"
            );
        }
    }

    #[test]
    fn overhang_height_exceeding_ceiling_height_is_a_parse_error() {
        // SAMPLE_XML's conditioned volume over floor area is 8 ft; a 19 ft
        // window aperture cannot fit in it.
        let xml = sample_xml_with_overhangs("1", "20");
        let err = parse_building(&xml).expect_err("a taller-than-ceiling height must fail");
        let msg = err.to_string();
        assert_single_line_diagnostic(&msg);
        assert!(
            msg.contains("Window1")
                && msg.contains("DistanceToBottomOfWindow")
                && msg.contains("DistanceToTopOfWindow")
                && msg.contains("ceiling height"),
            "error must name the window, both distance elements and the ceiling bound, got: {msg}"
        );
    }

    // ── Overhang geometry, shading dedup, and fenestration lookup tests ──

    /// A minimal window document whose single `<Window>` carries `children`
    /// verbatim. The document's conditioned volume over floor area gives a
    /// 2.5 m ceiling.
    fn overhang_window(children: &str) -> String {
        xml_with_window(&format!(
            "<Window>\n                <SystemIdentifier id=\"W1\"/>\n                <Area>10</Area>\n                <UFactor>0.31</UFactor>\n                <SHGC>0.25</SHGC>\n                {children}\n              </Window>"
        ))
    }

    /// An `<Overhangs>` block with `children` verbatim.
    fn overhangs_block(children: &str) -> String {
        format!("<Overhangs>{children}</Overhangs>")
    }

    /// An `<ExteriorShading>` block declaring `shading_type` and the given
    /// summer/winter coefficients.
    fn exterior_shading_block(shading_type: &str, summer: f64, winter: f64) -> String {
        format!(
            "<ExteriorShading><SystemIdentifier id=\"ES1\"/><Type>{shading_type}</Type>\
             <SummerShadingCoefficient>{summer}</SummerShadingCoefficient>\
             <WinterShadingCoefficient>{winter}</WinterShadingCoefficient></ExteriorShading>"
        )
    }

    /// The parse warnings whose message mentions an overhang, in order.
    fn overhang_warnings(building: &Building) -> Vec<&str> {
        building
            .parse_warnings
            .iter()
            .filter(|warning| warning.message.to_ascii_lowercase().contains("overhang"))
            .map(|warning| warning.message.as_str())
            .collect()
    }

    fn collect_xml(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_xml(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "xml") {
                out.push(path);
            }
        }
    }

    #[test]
    fn positive_overhang_builds_geometry_from_depth_and_aperture() {
        let xml = overhang_window(&overhangs_block(
            "<Depth>2.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>",
        ));
        let building = parse_building(&xml).expect("a valid overhang parses");
        let window = &building.windows[0];
        assert_eq!(window.height, Some(WindowHeight::Overhang(3.0 * 0.3048)));
        let overhang = window
            .overhang
            .expect("a positive overhang with both distances is geometry");
        assert!((overhang.depth_m() - 2.0 * 0.3048).abs() < 1e-9);
        assert!((overhang.top_offset_m() - 0.3048).abs() < 1e-9);
        assert!((overhang.height_m() - 3.0 * 0.3048).abs() < 1e-9);
        assert!(overhang.sky_dome_factor() > 0.0 && overhang.sky_dome_factor() <= 1.0);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn flush_head_overhang_with_zero_top_distance_builds_geometry_without_warning() {
        let xml = overhang_window(&overhangs_block(
            "<Depth>2.0</Depth><DistanceToTopOfWindow>0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>",
        ));
        let building = parse_building(&xml).expect("a flush-head overhang with zero top parses");
        let window = &building.windows[0];
        let expected_depth_m = 2.0 * 0.3048;
        let expected_height_m = 4.0 * 0.3048;
        assert_eq!(
            window.height,
            Some(WindowHeight::Overhang(expected_height_m))
        );
        let overhang = window
            .overhang
            .expect("a flush-head overhang with positive depth and zero top is valid geometry");
        assert_eq!(overhang.top_offset_m(), 0.0);
        assert!((overhang.depth_m() - expected_depth_m).abs() < 1e-9);
        assert!((overhang.height_m() - expected_height_m).abs() < 1e-9);
        let expected_sky_dome =
            expected_height_m / (expected_depth_m + expected_depth_m.hypot(expected_height_m));
        assert!((overhang.sky_dome_factor() - expected_sky_dome).abs() < 1e-12);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn overhang_depth_parses_feet_metres_and_inches() {
        let distances = "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                         <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>";
        let cases = [
            ("<Depth>2.0</Depth>", 2.0 * 0.3048),
            ("<Depth units=\"ft\">2.0</Depth>", 2.0 * 0.3048),
            ("<Depth units=\"m\">2.0</Depth>", 2.0),
            ("<Depth units=\"in\">24</Depth>", 24.0 * 0.0254),
        ];
        for (depth, expected_m) in cases {
            let xml = overhang_window(&overhangs_block(&format!("{depth}{distances}")));
            let building = parse_building(&xml).expect("a supported unit parses");
            let overhang = building.windows[0]
                .overhang
                .unwrap_or_else(|| panic!("{depth} must yield geometry"));
            assert!(
                (overhang.depth_m() - expected_m).abs() < 1e-9,
                "{depth}: got {} m, expected {expected_m} m",
                overhang.depth_m()
            );
        }
    }

    #[test]
    fn zero_depth_overhang_without_distances_is_ignored() {
        let xml = overhang_window(&overhangs_block("<Depth>0.0</Depth>"));
        let building = parse_building(&xml).expect("a zero-depth overhang is valid");
        assert_eq!(building.windows[0].height, None);
        assert_eq!(building.windows[0].overhang, None);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn zero_depth_overhang_with_degenerate_distances_is_ignored() {
        let xml = overhang_window(&overhangs_block(
            "<Depth>0.0</Depth><DistanceToTopOfWindow>0.0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>0.0</DistanceToBottomOfWindow>",
        ));
        let building = parse_building(&xml).expect("a degenerate zero-depth overhang is valid");
        assert_eq!(building.windows[0].height, None);
        assert_eq!(building.windows[0].overhang, None);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn zero_depth_overhang_keeps_the_aperture_height() {
        let xml = overhang_window(&overhangs_block(
            "<Depth>0.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>",
        ));
        let building = parse_building(&xml).expect("a zero-depth overhang with an aperture parses");
        assert_eq!(
            building.windows[0].height,
            Some(WindowHeight::NonPositiveOverhang(3.0 * 0.3048))
        );
        assert_eq!(building.windows[0].overhang, None);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn zero_depth_overhang_with_invalid_distances_still_fails_closed() {
        // Zero-depth normalization is only for the inert pairs the contract
        // names (both absent, or 0/0). Every other malformed distance
        // declaration remains a data error even when the depth is zero.
        let cases = [
            (
                "inverted",
                "<DistanceToTopOfWindow>5.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>3.0</DistanceToBottomOfWindow>",
            ),
            (
                "partial",
                "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>",
            ),
            (
                "malformed",
                "<DistanceToTopOfWindow>abc</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>",
            ),
            (
                "non-finite",
                "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>inf</DistanceToBottomOfWindow>",
            ),
            (
                "above ceiling",
                "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>20.0</DistanceToBottomOfWindow>",
            ),
        ];
        for (label, distances) in cases {
            let xml = overhang_window(&overhangs_block(&format!("<Depth>0.0</Depth>{distances}")));
            assert!(
                parse_building(&xml).is_err(),
                "a {label} distance declaration must fail even at zero depth"
            );
        }
    }

    #[test]
    fn unusable_depth_degrades_the_overhang_with_a_warning() {
        let distances = "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                         <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>";
        let cases = [
            ("", "missing"),
            ("<Depth>abc</Depth>", "malformed"),
            ("<Depth>inf</Depth>", "non-finite"),
            ("<Depth>-1.0</Depth>", "negative"),
        ];
        for (depth, label) in cases {
            let xml = overhang_window(&overhangs_block(&format!("{depth}{distances}")));
            let building = parse_building(&xml)
                .unwrap_or_else(|err| panic!("{label} depth must degrade, not fail: {err}"));
            assert_eq!(
                building.windows[0].height,
                Some(WindowHeight::NonPositiveOverhang(3.0 * 0.3048)),
                "{label}"
            );
            assert_eq!(building.windows[0].overhang, None, "{label}");
            let warnings = overhang_warnings(&building);
            assert_eq!(warnings.len(), 1, "{label}: {warnings:?}");
            assert!(
                warnings[0].contains("W1") && warnings[0].contains("Depth"),
                "{label}: {warnings:?}"
            );
        }
    }

    #[test]
    fn negative_top_distance_degrades_the_overhang_with_a_warning() {
        for depth in ["2.0", "0.0"] {
            let xml = overhang_window(&overhangs_block(&format!(
                "<Depth>{depth}</Depth><DistanceToTopOfWindow>-1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
            )));
            let building =
                parse_building(&xml).expect("a negative top distance degrades, not fails");
            let expected = if depth == "0.0" {
                WindowHeight::NonPositiveOverhang(5.0 * 0.3048)
            } else {
                WindowHeight::Overhang(5.0 * 0.3048)
            };
            assert_eq!(building.windows[0].height, Some(expected));
            assert_eq!(building.windows[0].overhang, None);
            let warnings = overhang_warnings(&building);
            assert_eq!(warnings.len(), 1, "depth {depth}: {warnings:?}");
            assert!(
                warnings[0].contains("W1") && warnings[0].contains("DistanceToTopOfWindow"),
                "depth {depth}: {warnings:?}"
            );
        }
    }

    #[test]
    fn unknown_overhang_units_fail_the_parse() {
        let cases = [
            "<Depth units=\"furlongs\">2.0</Depth><DistanceToTopOfWindow>1</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4</DistanceToBottomOfWindow>",
            "<Depth>2.0</Depth><DistanceToTopOfWindow units=\"furlongs\">1</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4</DistanceToBottomOfWindow>",
            "<Depth>2.0</Depth><DistanceToTopOfWindow>1</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow units=\"furlongs\">4</DistanceToBottomOfWindow>",
            "<Depth units=\"furlongs\">abc</Depth><DistanceToTopOfWindow>1</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>4</DistanceToBottomOfWindow>",
            "<Depth>0.0</Depth><DistanceToTopOfWindow units=\"furlongs\">0.0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow>0.0</DistanceToBottomOfWindow>",
            "<Depth>0.0</Depth><DistanceToTopOfWindow>0.0</DistanceToTopOfWindow>\
             <DistanceToBottomOfWindow units=\"furlongs\">0.0</DistanceToBottomOfWindow>",
        ];
        for overhang in cases {
            let xml = overhang_window(&overhangs_block(overhang));
            let err = parse_building(&xml).expect_err("an unknown unit must fail the parse");
            assert!(
                matches!(err, HpxmlError::UnrecognisedUnit { .. }),
                "expected UnrecognisedUnit, got {err:?}"
            );
        }
    }

    #[test]
    fn exterior_shading_external_overhangs_is_suppressed_with_geometric_overhang() {
        let xml = overhang_window(&format!(
            "{}{}",
            overhangs_block(
                "<Depth>2.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
            ),
            exterior_shading_block("external overhangs", 0.3, 0.4)
        ));
        let building = parse_building(&xml).expect("a shaded overhang parses");
        let window = &building.windows[0];
        assert!(window.overhang.is_some());
        assert_eq!(window.exterior_shading_summer, 1.0);
        assert_eq!(window.exterior_shading_winter, 1.0);
        let warnings = overhang_warnings(&building);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("W1") && warnings[0].contains("external overhangs"),
            "{warnings:?}"
        );
    }

    #[test]
    fn skipped_adiabatic_party_window_emits_no_overhang_suppression_warning() {
        // Wall2 in base-bldgtype-multifamily.xml is an adiabatic party wall, so
        // a window attached to it is skipped and must not emit a double-count
        // suppression warning for an overhang that is never kept.
        let base = include_str!(
            "../../../../tests/fixtures/hpxml/ochre_samples/base-bldgtype-multifamily.xml"
        );
        let party_window = format!(
            "<Windows>\n          <Window>\n            <SystemIdentifier id='PartyWindow'/>\n            \
             <Area>15.0</Area>\n            <Azimuth>180</Azimuth>\n            \
             <UFactor>0.31</UFactor>\n            <SHGC>0.25</SHGC>\n            \
             {}\n            {}\n            \
             <AttachedToWall idref='Wall2'/>\n          </Window>\n          <Window>",
            overhangs_block(
                "<Depth>2.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
            ),
            exterior_shading_block("external overhangs", 0.3, 0.4),
        );
        let xml = base.replace("<Windows>\n          <Window>", &party_window);
        assert_ne!(xml, base, "the fixture must receive the party window");
        let building = parse_building(&xml).expect("parse should succeed");
        assert!(
            !building.windows.iter().any(|w| w.id == "PartyWindow"),
            "the party-wall window is skipped"
        );
        assert!(
            overhang_warnings(&building)
                .iter()
                .all(|msg| !msg.contains("PartyWindow")),
            "a skipped party-wall window must not emit an overhang suppression warning: {:?}",
            overhang_warnings(&building)
        );
    }

    #[test]
    fn exterior_shading_awnings_is_suppressed_case_insensitively() {
        let xml = overhang_window(&format!(
            "{}{}",
            overhangs_block(
                "<Depth>2.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
            ),
            exterior_shading_block("  AWNINGS  ", 0.3, 0.4)
        ));
        let building = parse_building(&xml).expect("a shaded overhang parses");
        let window = &building.windows[0];
        assert_eq!(window.exterior_shading_summer, 1.0);
        assert_eq!(window.exterior_shading_winter, 1.0);
        assert_eq!(overhang_warnings(&building).len(), 1);
    }

    #[test]
    fn exterior_shading_other_types_compose_with_geometric_overhang() {
        for shading_type in ["trees", "screens", "shutters", "none"] {
            let xml = overhang_window(&format!(
                "{}{}",
                overhangs_block(
                    "<Depth>2.0</Depth><DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                     <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
                ),
                exterior_shading_block(shading_type, 0.3, 0.4)
            ));
            let building = parse_building(&xml).expect("a shaded overhang parses");
            let window = &building.windows[0];
            assert_eq!(window.exterior_shading_summer, 0.3, "{shading_type}");
            assert_eq!(window.exterior_shading_winter, 0.4, "{shading_type}");
            assert!(overhang_warnings(&building).is_empty(), "{shading_type}");
        }
    }

    #[test]
    fn exterior_shading_is_preserved_when_overhang_geometry_degrades() {
        // A missing depth degrades the geometry, so the exterior shading is
        // not the same obstruction and must not be suppressed.
        let xml = overhang_window(&format!(
            "{}{}",
            overhangs_block(
                "<DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>"
            ),
            exterior_shading_block("external overhangs", 0.3, 0.4)
        ));
        let building = parse_building(&xml).expect("a degraded overhang parses");
        let window = &building.windows[0];
        assert_eq!(window.overhang, None);
        assert_eq!(window.exterior_shading_summer, 0.3);
        assert_eq!(window.exterior_shading_winter, 0.4);
        let warnings = overhang_warnings(&building);
        assert_eq!(warnings.len(), 1, "only the depth warning: {warnings:?}");
        assert!(warnings[0].contains("Depth"), "{warnings:?}");
    }

    #[test]
    fn skylight_overhang_warns_without_suppressing_exterior_shading() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">5.0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
                <Overhangs>
                    <Depth>2.0</Depth>
                    <DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>
                    <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow>
                </Overhangs>
                <ExteriorShading>
                    <SystemIdentifier id="ES1"/>
                    <Type>external overhangs</Type>
                    <SummerShadingCoefficient>0.3</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.4</WinterShadingCoefficient>
                </ExteriorShading>
            </Skylight>"#,
        );
        let building = parse_building(&xml).expect("a skylight overhang parses");
        let skylight = &building.skylights[0];
        assert_eq!(skylight.overhang, None);
        assert_eq!(skylight.exterior_shading_summer, 0.3);
        assert_eq!(skylight.exterior_shading_winter, 0.4);
        let warnings = overhang_warnings(&building);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("SK1") && warnings[0].contains("skylight"),
            "{warnings:?}"
        );
    }

    #[test]
    fn skylight_with_zero_depth_overhang_is_silent() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">5.0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
                <Overhangs><Depth>0.0</Depth></Overhangs>
            </Skylight>"#,
        );
        let building = parse_building(&xml).expect("a zero-depth skylight overhang parses");
        assert_eq!(building.skylights[0].overhang, None);
        assert!(overhang_warnings(&building).is_empty());
    }

    #[test]
    fn skylight_with_unknown_overhang_units_fails_the_parse() {
        let cases = [
            "<Depth units=\"furlongs\">2.0</Depth>",
            "<Depth>2.0</Depth><DistanceToTopOfWindow units=\"furlongs\">1.0</DistanceToTopOfWindow>",
            "<Depth>2.0</Depth><DistanceToBottomOfWindow units=\"furlongs\">4.0</DistanceToBottomOfWindow>",
        ];
        for overhang in cases {
            let xml = xml_with_skylight(&format!(
                r#"<Skylight>
                    <SystemIdentifier id="SK1"/>
                    <AttachedToRoof idref="Roof1"/>
                    <Area units="m2">5.0</Area>
                    <UFactor>0.35</UFactor>
                    <SHGC>0.30</SHGC>
                    <Overhangs>{overhang}</Overhangs>
                </Skylight>"#
            ));
            let err = parse_building(&xml).expect_err("an unknown unit must fail the parse");
            assert!(
                matches!(err, HpxmlError::UnrecognisedUnit { .. }),
                "expected UnrecognisedUnit, got {err:?}"
            );
        }
    }

    #[test]
    fn fenestration_lookup_dispatches_on_boundary_type() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert!(
            building
                .fenestration(&BoundaryType::Window, "Window1")
                .is_some()
        );
        assert!(
            building
                .fenestration(&BoundaryType::Skylight, "Window1")
                .is_none(),
            "a window id must not resolve as a skylight"
        );
        assert!(
            building
                .fenestration(&BoundaryType::Wall, "Window1")
                .is_none()
        );
        assert!(
            building
                .fenestration(&BoundaryType::Window, "missing")
                .is_none()
        );

        let sky_xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">5.0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
            </Skylight>"#,
        );
        let sky = parse_building(&sky_xml).expect("parse should succeed");
        assert!(sky.fenestration(&BoundaryType::Skylight, "SK1").is_some());
        assert!(sky.fenestration(&BoundaryType::Window, "SK1").is_none());

        let mut colliding = parse_building(SAMPLE_XML).expect("parse should succeed");
        let mut same_id_skylight = sky.skylights[0].clone();
        same_id_skylight.id = "Window1".to_string();
        colliding.skylights.push(same_id_skylight);
        assert_eq!(
            colliding
                .fenestration(&BoundaryType::Window, "Window1")
                .map(|window| window.area_m2),
            Some(colliding.windows[0].area_m2)
        );
        assert_eq!(
            colliding
                .fenestration(&BoundaryType::Skylight, "Window1")
                .map(|skylight| skylight.area_m2),
            Some(5.0)
        );
    }

    #[test]
    fn every_committed_overhang_parses_to_valid_geometry() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["tests/fixtures", "data/examples"] {
            collect_xml(&root.join(dir), &mut files);
        }
        files.sort();
        let mut files_with_overhangs = 0;
        let mut overhang_blocks = 0;
        for path in &files {
            let xml = std::fs::read_to_string(path).expect("fixture reads");
            if !xml.contains("<Overhangs>") {
                continue;
            }
            files_with_overhangs += 1;
            let building = parse_building(&xml)
                .unwrap_or_else(|err| panic!("{} must parse: {err}", path.display()));
            for window in building.windows.iter().chain(building.skylights.iter()) {
                if let Some(overhang) = window.overhang {
                    overhang_blocks += 1;
                    assert!(overhang.depth_m() > 0.0 && overhang.depth_m().is_finite());
                    assert!(overhang.height_m() > 0.0 && overhang.height_m().is_finite());
                    assert!(overhang.top_offset_m() >= 0.0 && overhang.top_offset_m().is_finite());
                    assert!(overhang.sky_dome_factor() > 0.0 && overhang.sky_dome_factor() <= 1.0);
                }
            }
            let warnings = overhang_warnings(&building);
            assert!(
                warnings.is_empty(),
                "{} parses with overhang warnings: {warnings:?}",
                path.display()
            );
            let report = crate::hpxml::validation::validate_building_ranges(&building);
            assert!(
                report.warnings.iter().all(|w| w.field != "WindowOverhang"),
                "{} validates with overhang warnings",
                path.display()
            );
        }
        assert!(
            files_with_overhangs >= 47,
            "the overhang corpus shrank below the committed 47 files: {files_with_overhangs}"
        );
        assert!(
            overhang_blocks >= 221,
            "the overhang block count shrank below the committed 221: {overhang_blocks}"
        );
    }

    #[test]
    fn interior_wall_has_correct_lut_name() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let iw = building
            .boundaries
            .iter()
            .find(|b| b.id == "interior_wall")
            .expect("interior wall expected");
        assert_eq!(iw.lut_boundary_name.as_deref(), Some("Interior Wall"));
        assert_eq!(iw.interior, ZoneRef::modelled("conditioned"));
        assert_eq!(iw.exterior, ZoneRef::modelled("conditioned"));
        // The shipped LUT leaves the Interior Wall insulation column blank,
        // so the auto-generated boundary must not stamp a filter value the
        // LUT cannot use.
        assert!(iw.insulation_details.is_none());
    }

    #[test]
    fn furniture_has_correct_lut_name() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let cf = building
            .boundaries
            .iter()
            .find(|b| b.id == "conditioned_furniture")
            .expect("conditioned furniture expected");
        assert_eq!(cf.lut_boundary_name.as_deref(), Some("Indoor Furniture"));

        let gf = building
            .boundaries
            .iter()
            .find(|b| b.id == "garage_furniture")
            .expect("garage furniture expected");
        assert_eq!(gf.lut_boundary_name.as_deref(), Some("Garage Furniture"));

        let ff = building
            .boundaries
            .iter()
            .find(|b| b.id == "foundation_furniture")
            .expect("foundation furniture expected");
        assert_eq!(
            ff.lut_boundary_name.as_deref(),
            Some("Foundation Furniture")
        );

        // The shipped LUT leaves every furniture insulation column blank, so
        // the auto-generated boundaries must not stamp a filter value the
        // LUT cannot use.
        for boundary in &building.boundaries {
            if boundary.id.ends_with("_furniture") {
                assert!(
                    boundary.insulation_details.is_none(),
                    "{} must not carry an insulation_details filter",
                    boundary.id
                );
            }
        }
    }

    #[test]
    fn hpxml_boundaries_have_no_lut_override() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        for bd in &building.boundaries {
            if !bd.id.contains("furniture") && bd.id != "interior_wall" {
                assert!(
                    bd.lut_boundary_name.is_none(),
                    "HPXML boundary {} should not have lut_boundary_name override",
                    bd.id
                );
            }
        }
    }

    #[test]
    fn window_fraction_operable_parsed() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let w = &building.windows[0];
        assert!(
            (w.fraction_operable - 0.67).abs() < f64::EPSILON,
            "default fraction_operable should be 0.67, got {}",
            w.fraction_operable,
        );
    }

    #[test]
    fn window_fraction_operable_custom() {
        let xml = SAMPLE_XML.replace(
            "<SHGC>0.25</SHGC>",
            "<SHGC>0.25</SHGC>\n            <FractionOperable>0.33</FractionOperable>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let w = &building.windows[0];
        assert!(
            (w.fraction_operable - 0.33).abs() < f64::EPSILON,
            "custom fraction_operable, got {}",
            w.fraction_operable,
        );
    }

    #[test]
    fn window_fraction_operable_half() {
        let xml = SAMPLE_XML.replace(
            "<SHGC>0.25</SHGC>",
            "<SHGC>0.25</SHGC>\n            <FractionOperable>0.5</FractionOperable>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let w = &building.windows[0];
        assert!(
            (w.fraction_operable - 0.5).abs() < f64::EPSILON,
            "FractionOperable=0.5 must be parsed exactly, got {}",
            w.fraction_operable,
        );
    }

    /// A present but empty, non-numeric, or non-finite numeric window leaf
    /// fails the parse with a `Parse` naming the element and its raw text,
    /// rather than silently defaulting or reading as absent. Absent leaves
    /// keep their defaults (covered by the shading and operable tests above).
    #[test]
    fn malformed_window_numeric_leaves_fail_closed() {
        for (label, window_xml, element, raw) in [
            (
                "SHGC",
                r#"<Window><SystemIdentifier id="W1"/><Area>10</Area><SHGC>abc</SHGC></Window>"#,
                "SHGC",
                "abc",
            ),
            (
                "FractionOperable",
                r#"<Window><SystemIdentifier id="W1"/><Area>10</Area><SHGC>0.4</SHGC><FractionOperable>nan</FractionOperable></Window>"#,
                "FractionOperable",
                "nan",
            ),
            (
                "InteriorShading/SummerShadingCoefficient",
                r#"<Window><SystemIdentifier id="W1"/><Area>10</Area><SHGC>0.4</SHGC><InteriorShading><SystemIdentifier id="S1"/><SummerShadingCoefficient></SummerShadingCoefficient></InteriorShading></Window>"#,
                "SummerShadingCoefficient",
                "",
            ),
            (
                "ExteriorShading/WinterShadingCoefficient",
                r#"<Window><SystemIdentifier id="W1"/><Area>10</Area><SHGC>0.4</SHGC><ExteriorShading><SystemIdentifier id="E1"/><WinterShadingCoefficient>inf</WinterShadingCoefficient></ExteriorShading></Window>"#,
                "WinterShadingCoefficient",
                "inf",
            ),
        ] {
            let xml = xml_with_window(window_xml);
            let err = parse_building(&xml)
                .expect_err("a malformed numeric window leaf must fail the parse");
            let message = err.to_string();
            assert!(
                message.contains(element) && message.contains(raw),
                "{label}: the error must name the element and raw text {raw:?}, got: {message}"
            );
        }

        let xml = xml_with_skylight(
            r#"<Skylight><SystemIdentifier id="SK1"/><Area>5</Area><SHGC>oops</SHGC></Skylight>"#,
        );
        let err = parse_building(&xml).expect_err("a malformed skylight SHGC must fail the parse");
        let message = err.to_string();
        assert!(
            message.contains("SHGC") && message.contains("oops"),
            "the skylight error must name the element and raw text, got: {message}"
        );
    }

    #[test]
    fn window_winter_shading_coefficient_parsed() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let w = &building.windows[0];
        // No InteriorShading in SAMPLE_XML → defaults to 1.0.
        assert!(
            (w.winter_shading_fraction - 1.0).abs() < f64::EPSILON,
            "no shading → winter=1.0, got {}",
            w.winter_shading_fraction,
        );
    }

    #[test]
    fn window_winter_shading_with_element() {
        let xml = SAMPLE_XML.replace(
            "<SHGC>0.25</SHGC>",
            "<SHGC>0.25</SHGC>\n            <InteriorShading>\n              <SummerShadingCoefficient>0.70</SummerShadingCoefficient>\n              <WinterShadingCoefficient>0.85</WinterShadingCoefficient>\n            </InteriorShading>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let w = &building.windows[0];
        assert!(
            (w.interior_shading_fraction - 0.70).abs() < f64::EPSILON,
            "summer shading, got {}",
            w.interior_shading_fraction,
        );
        assert!(
            (w.winter_shading_fraction - 0.85).abs() < f64::EPSILON,
            "winter shading, got {}",
            w.winter_shading_fraction,
        );
    }

    #[test]
    fn window_exterior_shading_defaults_to_1() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
                <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let w = &building.windows[0];
        assert!(
            (w.exterior_shading_summer - 1.0).abs() < f64::EPSILON,
            "no ExteriorShading → summer=1.0, got {}",
            w.exterior_shading_summer,
        );
        assert!(
            (w.exterior_shading_winter - 1.0).abs() < f64::EPSILON,
            "no ExteriorShading → winter=1.0, got {}",
            w.exterior_shading_winter,
        );
    }

    #[test]
    fn window_exterior_shading_parsed() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
                <ExteriorShading>
                    <SystemIdentifier id="W1ExtShade"/>
                    <SummerShadingCoefficient>0.50</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.80</WinterShadingCoefficient>
                </ExteriorShading>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let w = &building.windows[0];
        assert!(
            (w.exterior_shading_summer - 0.50).abs() < f64::EPSILON,
            "exterior summer=0.50, got {}",
            w.exterior_shading_summer,
        );
        assert!(
            (w.exterior_shading_winter - 0.80).abs() < f64::EPSILON,
            "exterior winter=0.80, got {}",
            w.exterior_shading_winter,
        );
    }

    #[test]
    fn window_exterior_shading_effective_shgc() {
        let xml = xml_with_window(
            r#"<Window>
                <SystemIdentifier id="W1"/>
                <Area>10</Area>
                <SHGC>0.40</SHGC>
                <InteriorShading>
                    <SystemIdentifier id="W1IntShade"/>
                    <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
                </InteriorShading>
                <ExteriorShading>
                    <SystemIdentifier id="W1ExtShade"/>
                    <SummerShadingCoefficient>0.50</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.80</WinterShadingCoefficient>
                </ExteriorShading>
            </Window>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let w = &building.windows[0];
        let base_shgc = w.shgc.unwrap();
        let effective_summer = base_shgc * w.interior_shading_fraction * w.exterior_shading_summer;
        let effective_winter = base_shgc * w.winter_shading_fraction * w.exterior_shading_winter;
        // 0.40 * 0.70 * 0.50 = 0.14
        assert!(
            (effective_summer - 0.14).abs() < 1e-10,
            "effective summer SHGC = 0.40*0.70*0.50 = 0.14, got {}",
            effective_summer,
        );
        // 0.40 * 0.85 * 0.80 = 0.272
        assert!(
            (effective_winter - 0.272).abs() < 1e-10,
            "effective winter SHGC = 0.40*0.85*0.80 = 0.272, got {}",
            effective_winter,
        );
    }

    // ── Skylight tests ──────────────────────────────────────────────────

    #[test]
    fn skylight_parsed_with_correct_type_and_properties() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">5.0</Area>
                <Azimuth>0</Azimuth>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
            </Skylight>"#,
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(building.skylights.len(), 1);
        let s = &building.skylights[0];
        assert!((s.area_m2 - 5.0).abs() < f64::EPSILON);
        // UFactor 0.35 BTU/(hr·ft²·°F) → 0.35 × 5.678 ≈ 1.9874 W/(m²·K)
        assert!((s.u_factor_w_m2_k.unwrap() - 1.9874).abs() < 1e-4);
        assert!((s.shgc.unwrap() - 0.30).abs() < f64::EPSILON);
        // Verify it created a boundary with BoundaryType::Skylight
        let boundary = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Skylight)
            .expect("skylight boundary expected");
        assert_eq!(boundary.id, "SK1");
        assert!((boundary.area_m2 - 5.0).abs() < f64::EPSILON);
        // Skylight tilt defaults to 0° (horizontal roof-mounted)
        assert_eq!(boundary.tilt_deg, Some(0.0));
    }

    #[test]
    fn skylight_missing_area_errors() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
            </Skylight>"#,
        );
        let err = parse_building(&xml).expect_err("skylight missing Area should error");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("skylight 'SK1' is missing required Area element"));
    }

    #[test]
    fn skylight_zero_area_errors() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area>0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
            </Skylight>"#,
        );
        let err = parse_building(&xml).expect_err("skylight with zero area should error");
        assert!(matches!(err, HpxmlError::Parse(_)));
        let msg = err.to_string();
        assert!(msg.contains("skylight 'SK1' has non-positive area"));
    }

    #[test]
    fn skylight_with_summer_shading_coefficient() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">5.0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
                <InteriorShading>
                    <SystemIdentifier id="SK1Shade"/>
                    <SummerShadingCoefficient>0.60</SummerShadingCoefficient>
                    <WinterShadingCoefficient>0.80</WinterShadingCoefficient>
                </InteriorShading>
            </Skylight>"#,
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let s = &building.skylights[0];
        assert!((s.interior_shading_fraction - 0.60).abs() < f64::EPSILON);
        assert!((s.winter_shading_fraction - 0.80).abs() < f64::EPSILON);
    }

    #[test]
    fn skylight_exterior_is_outdoor_without_attached_roof_zones() {
        // Schema-conformant skylight (HPXML v4: WindowInfo group plus
        // AttachedToRoof/AttachedToFloor; no adjacency children): the
        // exterior is outdoors (geometry.rb apply_skylights sets the parent
        // surface's outside boundary condition outdoors, :689) and the
        // interior is the conditioned space via its attached roof.
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Skylights>
          <Skylight>
            <SystemIdentifier id="SK1"/>
            <Area units="m2">5.0</Area>
            <UFactor>0.55</UFactor>
            <SHGC>0.35</SHGC>
            <AttachedToRoof idref="Roof1"/>
          </Skylight>
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("parse should succeed");
        let boundary = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Skylight)
            .expect("skylight boundary expected");
        assert_eq!(boundary.interior, ZoneRef::modelled("conditioned"));
        assert_eq!(boundary.exterior, ZoneRef::Outdoor);
    }

    #[test]
    fn skylight_with_shaft_attached_to_floor_is_conditioned() {
        // A skylight with a shaft through an attic states both
        // AttachedToRoof (the attic roof it penetrates) and AttachedToFloor
        // (the conditioned-space ceiling). The floor decides the skylight's
        // conditioned-ness first (hpxml.rb Skylight#is_conditioned reads the
        // floor when present, then the roof), so the skylight lives in the
        // conditioned space even though its roof is the attic's.
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <FrameFloors>
          <FrameFloor>
            <SystemIdentifier id="AtticFloor1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic - unvented</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Insulation>
              <Layer><NominalRValue>30</NominalRValue></Layer>
            </Insulation>
          </FrameFloor>
        </FrameFloors>
        <Skylights>
          <Skylight>
            <SystemIdentifier id="SK1"/>
            <Area units="m2">5.0</Area>
            <UFactor>0.55</UFactor>
            <SHGC>0.35</SHGC>
            <AttachedToRoof idref="Roof1"/>
            <AttachedToFloor idref="AtticFloor1"/>
          </Skylight>
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("parse should succeed");
        let boundary = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Skylight)
            .expect("skylight boundary expected");
        assert_eq!(
            boundary.interior,
            ZoneRef::modelled("conditioned"),
            "the shaft's floor connects the skylight to the conditioned space"
        );
        assert_eq!(boundary.exterior, ZoneRef::Outdoor);
    }

    #[test]
    fn skylight_on_unconditioned_roof_fails_naming_the_rule() {
        // The OS-HPXML skylight rule: a skylight whose parent surface's
        // interior adjacency is not conditioned fails ("Skylight '...'
        // not connected to conditioned space; if it's a skylight with a
        // shaft, use AttachedToFloor to connect it to conditioned space.",
        // geometry.rb apply_skylights :639-641).
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Skylights>
          <Skylight>
            <SystemIdentifier id="SK1"/>
            <Area units="m2">5.0</Area>
            <UFactor>0.55</UFactor>
            <SHGC>0.35</SHGC>
            <AttachedToRoof idref="Roof1"/>
          </Skylight>
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let err = parse_building(xml)
            .expect_err("a skylight on an unconditioned roof must fail the parse");
        let msg = err.to_string();
        assert!(
            msg.contains("SK1") && msg.contains("not connected to conditioned space"),
            "the error names the skylight and the rule: {msg}"
        );
    }

    #[test]
    fn skylight_without_attached_roof_fails_naming_the_schematron_rule() {
        // The OS-HPXML schematron requires AttachedToRoof on every skylight
        // ("Expected AttachedToRoof", EPvalidator.sch [Skylight]); a
        // skylight naming no parent surface has no zone to derive and the
        // old zone-0 acceptance is gone.
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <Area units="m2">5.0</Area>
                <UFactor>0.55</UFactor>
                <SHGC>0.35</SHGC>
            </Skylight>"#,
        );
        let err = parse_building(&xml)
            .expect_err("a skylight with no AttachedToRoof must fail the parse");
        let msg = err.to_string();
        assert!(
            msg.contains("SK1") && msg.contains("AttachedToRoof"),
            "the error names the skylight and the required element: {msg}"
        );
    }

    #[test]
    fn skylight_dangling_attached_roof_errors_naming_both_ids() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Skylights>
          <Skylight>
            <SystemIdentifier id="SK1"/>
            <Area units="m2">5.0</Area>
            <UFactor>0.55</UFactor>
            <SHGC>0.35</SHGC>
            <AttachedToRoof idref="RoofN"/>
          </Skylight>
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let err = parse_building(xml).expect_err("a dangling AttachedToRoof must fail the parse");
        let msg = err.to_string();
        assert!(
            msg.contains("SK1") && msg.contains("RoofN"),
            "the error names the skylight and the dangling idref: {msg}"
        );
    }

    #[test]
    fn multiple_skylights_parsed() {
        let xml = xml_with_skylight(
            r#"<Skylight>
                <SystemIdentifier id="SK1"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">2.0</Area>
                <UFactor>0.35</UFactor>
                <SHGC>0.30</SHGC>
            </Skylight>
            <Skylight>
                <SystemIdentifier id="SK2"/>
                <AttachedToRoof idref="Roof1"/>
                <Area units="m2">3.0</Area>
                <UFactor>0.55</UFactor>
                <SHGC>0.35</SHGC>
            </Skylight>"#,
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(building.skylights.len(), 2);
        assert_eq!(
            building
                .boundaries
                .iter()
                .filter(|b| b.boundary_type == BoundaryType::Skylight)
                .count(),
            2
        );
    }

    #[test]
    fn skylight_attached_to_roof_subtracts_area_and_seats_conditioned() {
        // Schema-conformant skylight: AttachedToRoof (HPXML v4 XSD;
        // OS-HPXML hpxml.rb Skylight reads attached_to_roof_idref). The
        // skylight's area comes off its parent roof, and its interior zone
        // is the conditioned space its cathedral roof names (the OS-HPXML
        // skylight rule: geometry.rb apply_skylights seats the parent
        // surface unconditionally in the conditioned space, :687-688).
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Skylights>
          <Skylight>
            <SystemIdentifier id="SK1"/>
            <Area units="m2">5.0</Area>
            <UFactor>0.55</UFactor>
            <SHGC>0.35</SHGC>
            <AttachedToRoof idref="Roof1"/>
          </Skylight>
        </Skylights>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof expected");
        assert!(
            (roof.area_m2 - 95.0).abs() < f64::EPSILON,
            "roof area should be reduced by skylight area: expected 95, got {}",
            roof.area_m2
        );
        let boundary = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Skylight)
            .expect("skylight boundary expected");
        assert_eq!(
            boundary.interior,
            ZoneRef::modelled("conditioned"),
            "the skylight seats in the conditioned space its roof names"
        );
        assert_eq!(boundary.exterior, ZoneRef::Outdoor);
    }

    #[test]
    fn floor_or_ceiling_parsed() {
        // SAMPLE_XML doesn't have a <Floor> element at the right level,
        // but we can test the parsing via a FrameFloor with FloorOrCeiling.
        // Verify the field exists on parsed boundaries.
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        // No FloorOrCeiling in SAMPLE_XML → all boundaries have None.
        for bd in &building.boundaries {
            if !bd.id.contains("furniture") && bd.id != "interior_wall" {
                assert!(
                    bd.floor_or_ceiling.is_none(),
                    "boundary {} should have no floor_or_ceiling without element",
                    bd.id
                );
            }
        }
    }

    #[test]
    fn residential_facility_type_parsed() {
        let xml = SAMPLE_XML.replace(
            "</BuildingConstruction>",
            "<ResidentialFacilityType>single-family detached</ResidentialFacilityType>\n        </BuildingConstruction>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.residential_facility_type.as_deref(),
            Some("single-family detached")
        );
    }

    #[test]
    fn residential_facility_type_absent() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert!(building.residential_facility_type.is_none());
    }

    #[test]
    fn infiltration_ach50_parsed_from_sample() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert_eq!(building.infiltration_ach50, Some(5.0));
        assert!(building.infiltration_cfm50.is_none());
        assert!(building.infiltration_ela_cm2.is_none());
    }

    #[test]
    fn infiltration_cfm50_parsed_from_unitofmeasure_cfm() {
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<BuildingAirLeakage>\
               <UnitofMeasure>CFM</UnitofMeasure>\
               <AirLeakage>850.0</AirLeakage>\
             </BuildingAirLeakage>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(building.infiltration_cfm50, Some(850.0));
        assert_eq!(
            building.infiltration_ach50, None,
            "CFM UnitofMeasure must not populate infiltration_ach50"
        );
    }

    #[test]
    fn infiltration_cfm50_parsed_from_units_attribute() {
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"CFM50\">750.0</AirLeakage>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(building.infiltration_cfm50, Some(750.0));
    }

    #[test]
    fn infiltration_ela_parsed_from_sq_in() {
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<EffectiveLeakageArea units=\"sq-in\">10.0</EffectiveLeakageArea>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        // 10 sq-in × 6.4516 = 64.516 cm²
        let ela = building.infiltration_ela_cm2.expect("ELA should be parsed");
        assert!(
            (ela - 64.516).abs() < 0.001,
            "10 sq-in should convert to 64.516 cm², got {ela}"
        );
    }

    #[test]
    fn infiltration_ela_absent_when_not_present() {
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        assert!(building.infiltration_ela_cm2.is_none());
    }

    #[test]
    fn assembly_r_value_nested_under_insulation_is_parsed() {
        // Standard HPXML nests <AssemblyEffectiveRValue> under <Insulation>, not as a
        // direct child of the wall element.  The fix changed child() to first_descendant()
        // at line 910 so this value is no longer silently dropped.
        let xml = SAMPLE_XML.replace(
            "<Insulation>\n              <Layer>\n                <Thickness units=\"in\">5.5</Thickness>\n                <NominalRValue>19</NominalRValue>\n                <Density units=\"lb/ft3\">0.5</Density>\n                <SpecificHeat units=\"Btu/lb-F\">0.2</SpecificHeat>\n              </Layer>\n            </Insulation>",
            "<Insulation>\n              <AssemblyEffectiveRValue Units=\"hr-ft2-F/Btu\">13.0</AssemblyEffectiveRValue>\n              <Layer>\n                <Thickness units=\"in\">5.5</Thickness>\n                <NominalRValue>19</NominalRValue>\n                <Density units=\"lb/ft3\">0.5</Density>\n                <SpecificHeat units=\"Btu/lb-F\">0.2</SpecificHeat>\n              </Layer>\n            </Insulation>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        let wall = building
            .boundaries
            .iter()
            .find(|b| matches!(b.boundary_type, BoundaryType::Wall))
            .expect("wall boundary expected");
        let r_si = wall
            .assembly_r_value_m2_k_w
            .expect("assembly_r_value_m2_k_w should be Some when nested under <Insulation>");
        // 13.0 hr·ft²·°F/Btu × 0.176110 = 2.28943 m²·K/W
        let expected = 13.0 * 0.176_110;
        assert!(
            (r_si - expected).abs() < 1e-3,
            "expected ~{expected} m²·K/W, got {r_si}",
        );
    }

    #[test]
    fn attic_floor_area_includes_garage_ceiling() {
        // When there's a Garage→Attic floor boundary, the attic floor area should
        // include its area. We test this by parsing XML with a garage ceiling.
        use super::parse_building;
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="W1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>0</Azimuth>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <Area units="ft2">600</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Floors>
          <Floor>
            <SystemIdentifier id="AtticFloor"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Floor>
          <Floor>
            <SystemIdentifier id="GarageCeiling"/>
            <InteriorAdjacentTo>garage</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">200</Area>
          </Floor>
        </Floors>
        <Attics>
          <Attic>
            <AtticType><Attic><Vented>true</Vented></Attic></AtticType>
          </Attic>
        </Attics>
        <Garages>
          <Garage>
            <FloorArea units="ft2">200</FloorArea>
          </Garage>
        </Garages>
        <AirInfiltration>
          <AirInfiltrationMeasurement>
            <BuildingAirLeakage>
              <AirLeakage>5.0</AirLeakage>
            </BuildingAirLeakage>
          </AirInfiltrationMeasurement>
        </AirInfiltration>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("parse should succeed");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("attic zone expected");
        // Attic floor area should be 500 + 200 = 700 ft² converted to m²
        let expected_m2 = 700.0 * 0.092_903_04;
        let attic_area = attic.floor_area_m2.expect("attic should have floor area");
        assert!(
            (attic_area - expected_m2).abs() < 0.1,
            "attic floor area should include garage ceiling: got {attic_area}, expected ~{expected_m2}"
        );
    }

    #[test]
    fn attic_garage_walls_are_kept_as_heat_transfer_surfaces() {
        use super::parse_building;
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="W1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>0</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="GarageAtticWall"/>
            <InteriorAdjacentTo>garage</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">40</Area>
            <Azimuth>0</Azimuth>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">600</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Floors>
          <Floor>
            <SystemIdentifier id="AtticFloor"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Floor>
        </Floors>
        <Attics>
          <Attic>
            <AtticType><Attic><Vented>true</Vented></Attic></AtticType>
          </Attic>
        </Attics>
        <Garages>
          <Garage>
            <FloorArea units="ft2">200</FloorArea>
          </Garage>
        </Garages>
        <AirInfiltration>
          <AirInfiltrationMeasurement>
            <BuildingAirLeakage>
              <AirLeakage>5.0</AirLeakage>
            </BuildingAirLeakage>
          </AirInfiltrationMeasurement>
        </AirInfiltration>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("parse should succeed");

        let garage_attic_walls: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| {
                b.boundary_type == BoundaryType::Wall
                    && ((b.interior.is_modelled("garage") && b.exterior.is_modelled("attic"))
                        || (b.interior.is_modelled("attic") && b.exterior.is_modelled("garage")))
            })
            .collect();
        assert_eq!(garage_attic_walls.len(), 1);
        assert!((garage_attic_walls[0].area_m2 - 40.0 * 0.092_903_04).abs() < 1e-9);
    }

    #[test]
    fn convert_conductivity_unrecognized_unit_returns_err() {
        let val = super::convert_conductivity_to_w_m_k(1.5, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_conductivity_none_assumes_ip() {
        let val = super::convert_conductivity_to_w_m_k(1.0, None).unwrap();
        // Should convert from BTU*in/(hr*ft2*F), not return raw
        assert!(val != 1.0);
    }

    #[test]
    fn convert_density_unrecognized_unit_returns_err() {
        let val = super::convert_density_to_kg_m3(2.5, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_density_none_assumes_ip() {
        let val = super::convert_density_to_kg_m3(1.0, None).unwrap();
        assert!(val != 1.0);
    }

    #[test]
    fn convert_specific_heat_unrecognized_unit_returns_err() {
        let val = super::convert_specific_heat_to_j_kg_k(3.0, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_specific_heat_none_assumes_ip() {
        let val = super::convert_specific_heat_to_j_kg_k(1.0, None).unwrap();
        assert!(val != 1.0);
    }

    #[test]
    fn convert_temperature_unrecognized_unit_returns_err() {
        let val = super::convert_temperature_to_c(100.0, Some("kelvin"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_temperature_known_units_work() {
        let c = super::convert_temperature_to_c(212.0, Some("F")).unwrap();
        assert!((c - 100.0).abs() < 0.1);
        let c2 = super::convert_temperature_to_c(25.0, Some("C")).unwrap();
        assert!((c2 - 25.0).abs() < 1e-12);
    }

    #[test]
    fn convert_temperature_none_assumes_ip() {
        let c = super::convert_temperature_to_c(32.0, None).unwrap();
        assert!(
            (c - 0.0).abs() < 0.1,
            "None units should assume F: 32F == 0C, got {c}"
        );
    }

    #[test]
    fn convert_area_unrecognized_unit_returns_err() {
        let val = super::convert_area_to_m2(5.0, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_u_value_unrecognized_unit_returns_err() {
        let val = super::convert_u_to_w_m2_k(2.0, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_r_value_unrecognized_unit_returns_err() {
        let val = super::convert_r_to_m2_k_w(10.0, Some("bogus"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn convert_volume_gal_to_m3() {
        let val = super::convert_volume_to_m3(264.172, Some("gal")).unwrap();
        assert!((val - 1.0).abs() < 0.01);
    }

    #[test]
    fn convert_area_m2_identity() {
        let val = super::convert_area_to_m2(10.0, Some("m2")).unwrap();
        assert!((val - 10.0).abs() < 1e-12);
    }

    #[test]
    fn convert_length_cm_to_m() {
        let val = super::convert_length_to_m(100.0, Some("cm")).unwrap();
        assert!((val - 1.0).abs() < 1e-12);
    }

    #[test]
    fn convert_specific_heat_kj_to_j() {
        let val = super::convert_specific_heat_to_j_kg_k(1.0, Some("kj/(kg*k)")).unwrap();
        assert!((val - 1000.0).abs() < 1e-9);
    }

    #[test]
    fn convert_power_absent_and_btu_h_units_are_identical() {
        let native = super::convert_power_to_w(18_000.0, None).unwrap();
        assert_eq!(native.btu_per_hour, 18_000.0);
        assert!((native.watts - 18_000.0 * 0.293_071_07).abs() < 1e-9);
        for alias in ["btu/h", "btu/hr", "btuh", "btu/hour"] {
            let reading = super::convert_power_to_w(18_000.0, Some(alias)).unwrap();
            assert_eq!(reading.watts, native.watts, "alias {alias}");
            assert_eq!(reading.btu_per_hour, 18_000.0, "alias {alias}");
        }
    }

    #[test]
    fn convert_power_kbtu_h_units_scale_by_a_thousand() {
        let expected = super::convert_power_to_w(18_000.0, None).unwrap();
        for alias in ["kbtu/h", "kbtu/hr", "kbtuh", "kbtu/hour"] {
            let reading = super::convert_power_to_w(18.0, Some(alias)).unwrap();
            assert_eq!(reading.watts, expected.watts, "alias {alias}");
            assert_eq!(reading.btu_per_hour, 18_000.0, "alias {alias}");
        }
    }

    #[test]
    fn convert_power_watt_units_pass_through_and_derive_btu_h() {
        for alias in ["w", "watt", "watts"] {
            let reading = super::convert_power_to_w(18_000.0, Some(alias)).unwrap();
            assert_eq!(reading.watts, 18_000.0, "alias {alias}");
            assert!(
                (reading.btu_per_hour - 18_000.0 / 0.293_071_07).abs() < 1e-6,
                "alias {alias}"
            );
        }
    }

    #[test]
    fn convert_power_kilowatt_units_scale_by_a_thousand() {
        for alias in ["kw", "kilowatt", "kilowatts"] {
            let reading = super::convert_power_to_w(18.0, Some(alias)).unwrap();
            assert_eq!(reading.watts, 18_000.0, "alias {alias}");
        }
    }

    #[test]
    fn convert_power_ambiguous_and_unknown_units_are_rejected() {
        for unit in ["ton", "tons", "hp", "btu"] {
            let err = super::convert_power_to_w(1.0, Some(unit)).unwrap_err();
            assert!(
                matches!(err, HpxmlError::UnrecognisedUnit { .. }),
                "unit {unit}: {err}"
            );
        }
    }

    #[test]
    fn convert_power_rejects_scaled_overflow() {
        for (value, unit) in [(1e306, Some("kw")), (1e306, Some("kbtu/h"))] {
            let err = super::convert_power_to_w(value, unit)
                .expect_err("overflow after unit scaling must return Parse error");
            assert!(
                matches!(err, HpxmlError::Parse(_)),
                "overflow for {value} {unit:?}: {err}"
            );
        }
    }

    #[test]
    fn nominal_r_value_rejects_malformed_and_non_finite_text() {
        for text in ["abc", "", "NaN", "inf", "-inf"] {
            let xml = SAMPLE_XML.replace(
                "<NominalRValue>19</NominalRValue>",
                &format!("<NominalRValue>{text}</NominalRValue>"),
            );
            let err = parse_building(&xml)
                .expect_err("a declared R-value must not become absent when its text is invalid");
            assert!(
                err.to_string().contains("NominalRValue") && err.to_string().contains(text),
                "the error must name the element and its invalid text {text:?}: {err}"
            );
        }
    }

    #[test]
    fn parse_power_reading_rejects_malformed_and_non_finite_text() {
        for text in ["abc", "", "NaN", "inf"] {
            let root = parse_xml_document(&format!("<HeatingCapacity>{text}</HeatingCapacity>"))
                .expect("the document must parse");
            let err = super::parse_power_reading(Some(&root))
                .expect_err("present but unparseable power text must be an error");
            assert!(matches!(err, HpxmlError::Parse(_)), "text {text:?}: {err}");
        }
    }

    #[test]
    fn parse_power_reading_preserves_exact_btu_h_without_a_watt_round_trip() {
        // 250,000 Btu/h does not survive a watts round trip bit-for-bit.
        let root = parse_xml_document("<HeatingCapacity units=\"Btu/h\">250000</HeatingCapacity>")
            .expect("the document must parse");
        let reading = super::parse_power_reading(Some(&root))
            .expect("valid power text")
            .expect("present element");
        assert_eq!(reading.btu_per_hour, 250_000.0);
    }

    #[test]
    fn parse_power_reading_absent_element_yields_none() {
        assert!(super::parse_power_reading(None).unwrap().is_none());
    }

    #[test]
    fn parse_value_with_units_power_converts_watts_and_rejects_malformed() {
        let root = parse_xml_document("<HeatingCapacity units=\"W\">18000</HeatingCapacity>")
            .expect("the document must parse");
        let watts = super::parse_value_with_units(Some(&root), super::ValueKind::Power)
            .unwrap()
            .expect("present element");
        assert_eq!(watts, 18_000.0);

        let bad = parse_xml_document("<HeatingCapacity>abc</HeatingCapacity>")
            .expect("the document must parse");
        assert!(
            super::parse_value_with_units(Some(&bad), super::ValueKind::Power).is_err(),
            "a malformed power value must not fall back to None"
        );
        assert!(
            super::parse_value_with_units(None, super::ValueKind::Power)
                .unwrap()
                .is_none(),
            "an absent element must yield None"
        );
    }

    #[test]
    fn ventilation_rate_requires_text_or_a_nested_value() {
        let empty =
            parse_xml_document(r#"<Attic><VentilationRate UnitofMeasure="ACHnatural"/></Attic>"#)
                .expect("the empty ventilation-rate XML must parse");
        let err = super::parse_ventilation_rate(&empty)
            .expect_err("an empty attribute-form ventilation rate must fail closed");
        assert!(
            matches!(err, HpxmlError::Parse(_)) && err.to_string().contains("VentilationRate"),
            "the error must name the empty numeric element, got: {err}"
        );

        let nested = parse_xml_document(
            r#"<Attic><VentilationRate><Value>0.5</Value><UnitofMeasure>ACHnatural</UnitofMeasure></VentilationRate></Attic>"#,
        )
        .expect("the nested ventilation-rate XML must parse");
        assert_eq!(
            super::parse_ventilation_rate(&nested).expect("a nested value remains valid"),
            (Some(0.5), None)
        );
    }

    #[test]
    fn parse_value_with_units_rejects_bad_numeric_text_for_every_kind() {
        let kinds = [
            ("raw", super::ValueKind::Raw),
            ("area", super::ValueKind::Area),
            ("U-value", super::ValueKind::UValue),
            ("R-value", super::ValueKind::RValue),
            ("conductivity", super::ValueKind::Conductivity),
            ("length", super::ValueKind::Length),
            ("density", super::ValueKind::Density),
            ("specific heat", super::ValueKind::SpecificHeat),
            ("temperature", super::ValueKind::Temperature),
            ("volume", super::ValueKind::Volume),
            ("power", super::ValueKind::Power),
        ];
        for text in ["", "not-a-number", "NaN", "inf"] {
            let root = parse_xml_document(&format!("<Value>{text}</Value>"))
                .expect("the document must parse");
            for (label, kind) in kinds {
                let err = super::parse_value_with_units(Some(&root), kind)
                    .expect_err("a present but unusable numeric leaf must fail closed");
                let message = err.to_string();
                assert!(
                    matches!(err, HpxmlError::Parse(_))
                        && message.contains("Value")
                        && message.contains(&format!("'{text}'")),
                    "{label} with text {text:?}: got {message}"
                );
            }
        }
    }

    #[test]
    fn convert_volume_unrecognized_unit_returns_err() {
        let val = super::convert_volume_to_m3(1.0, Some("barrels"));
        assert!(matches!(val, Err(HpxmlError::UnrecognisedUnit { .. })));
    }

    #[test]
    fn duct_leakage_cfm25_stored_for_deferred_conversion() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1000</ConditionedFloorArea>
          <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure/>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="HVACDist1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakCFM25"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>100</Value>
                    <Units>CFM25</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct"/>
                  <DuctType>supply</DuctType>
                  <DuctSurfaceArea>50</DuctSurfaceArea>
                  <DuctLocation>conditioned space</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).unwrap();
        let supply = building
            .zones
            .iter()
            .flat_map(|z| &z.duct_systems)
            .find(|d| d.duct_type == DuctType::Supply)
            .expect("supply duct expected in conditioned zone");
        assert_eq!(
            supply.leakage_fraction, None,
            "CFM25 cannot be converted to fraction at parse time; leakage_fraction must be None"
        );
        assert_eq!(
            supply.leakage_cfm25,
            Some(100.0),
            "CFM25 raw value must be preserved in leakage_cfm25 for deferred conversion"
        );
    }

    // Regression tests: infiltration_ach50 must reject CFM50 values.

    #[test]
    fn cfm50_inline_attr_does_not_poison_ach50() {
        // <AirLeakage units="CFM50">750.0</AirLeakage> appears directly under
        // AirInfiltrationMeasurement (HPXML 4.x form).  The ACH50 field must be
        // None; the CFM50 field must hold 750.0.
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"CFM50\">750.0</AirLeakage>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.infiltration_cfm50,
            Some(750.0),
            "CFM50 should be captured in infiltration_cfm50"
        );
        assert_eq!(
            building.infiltration_ach50, None,
            "CFM50 input must not be stored as ACH50 (bug: 750 CFM50 stored as 750 ACH50)"
        );
    }

    #[test]
    fn ach50_inline_attr_is_accepted() {
        // <AirLeakage units="ACH50">5.0</AirLeakage> — a valid ACH50 measurement
        // expressed via the HPXML 4.x inline-attribute form.
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"ACH50\">5.0</AirLeakage>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.infiltration_ach50,
            Some(5.0),
            "ACH50 inline-attribute form must be accepted into infiltration_ach50"
        );
        assert!(
            building.infiltration_cfm50.is_none(),
            "ACH50 input must not be stored as CFM50"
        );
    }

    #[test]
    fn unitofmeasure_cfm_wrapper_does_not_set_ach50() {
        // HPXML 3.x wrapper form: <BuildingAirLeakage><UnitofMeasure>CFM</UnitofMeasure>
        // <AirLeakage>850.0</AirLeakage></BuildingAirLeakage>.
        // ACH50 must be None; CFM50 must be 850.0.
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<BuildingAirLeakage>\
               <UnitofMeasure>CFM</UnitofMeasure>\
               <AirLeakage>850.0</AirLeakage>\
             </BuildingAirLeakage>",
        );
        let building = parse_building(&xml).expect("parse should succeed");
        assert_eq!(
            building.infiltration_cfm50,
            Some(850.0),
            "CFM wrapper form should be captured in infiltration_cfm50"
        );
        assert_eq!(
            building.infiltration_ach50, None,
            "CFM wrapper form must not pollute infiltration_ach50"
        );
    }

    #[test]
    fn unrecognised_unitofmeasure_rejects_with_error() {
        // <BuildingAirLeakage><UnitofMeasure>Pa</UnitofMeasure> — "Pa" is used
        // for HousePressure, not AirLeakage.  Parsing must fail loudly, not silently
        // drop the value (which would model the home with zero infiltration).
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<BuildingAirLeakage>\
               <UnitofMeasure>Pa</UnitofMeasure>\
               <AirLeakage>50.0</AirLeakage>\
             </BuildingAirLeakage>",
        );
        let err = parse_building(&xml).expect_err("unrecognised UnitofMeasure must be an error");
        let msg = format!("{err}");
        assert!(
            msg.contains("unrecognised") && msg.contains("'pa'"),
            "error should name 'unrecognised' and the unit 'pa' (normalised), got: {msg}"
        );
    }

    #[test]
    fn unrecognised_units_attr_rejects_with_error() {
        // <AirLeakage units="L/s"> — not a valid HPXML AirLeakage unit.
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"L/s\">12.0</AirLeakage>",
        );
        let err = parse_building(&xml).expect_err("unrecognised units attr must be an error");
        let msg = format!("{err}");
        assert!(
            msg.contains("unrecognised") && msg.contains("'l/s'"),
            "error should name 'unrecognised' and the unit 'l/s' (normalised), got: {msg}"
        );
    }

    #[test]
    fn cfmnatural_wrapper_converts_to_cfm50() {
        // CFMnatural = 1200.0 → CFM50 = 1200.0 × 12.5^0.65 ≈ 6197.22
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<BuildingAirLeakage>\
               <UnitofMeasure>CFMnatural</UnitofMeasure>\
               <AirLeakage>1200.0</AirLeakage>\
             </BuildingAirLeakage>",
        );
        let building = parse_building(&xml).expect("CFMnatural should parse successfully");
        assert!(
            building.infiltration_ach50.is_none(),
            "CFMnatural must not populate infiltration_ach50"
        );
        let cfm50 = building
            .infiltration_cfm50
            .expect("CFMnatural should be converted to CFM50");
        // 1200 × (50/4)^0.65 = 1200 × 12.5^0.65 ≈ 6197.22
        assert!(
            (cfm50 - 6197.22).abs() < 0.5,
            "converted CFM50={cfm50}, expected ~6197.22"
        );
        // Raw natural value should be preserved for diagnostics.
        assert_eq!(
            building.infiltration_cfm_natural,
            Some(1200.0),
            "raw CFMnatural value must be preserved"
        );
    }

    #[test]
    fn cfmnatural_inline_attr_converts_to_cfm50() {
        // HPXML 4.x: <AirLeakage units="CFMnatural">800.0</AirLeakage>
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"CFMnatural\">800.0</AirLeakage>",
        );
        let building = parse_building(&xml).expect("CFMnatural inline attr should parse");
        assert!(building.infiltration_ach50.is_none());
        let cfm50 = building
            .infiltration_cfm50
            .expect("CFMnatural should be converted to CFM50");
        // 800 × 12.5^0.65 ≈ 4131.48
        assert!((cfm50 - 4131.48).abs() < 0.5);
        assert_eq!(building.infiltration_cfm_natural, Some(800.0));
    }

    #[test]
    fn achnatural_wrapper_converts_to_ach50() {
        // ACHnatural = 1.0 → ACH50 = 1.0 × 12.5^0.65 ≈ 5.164
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<BuildingAirLeakage>\
               <UnitofMeasure>ACHnatural</UnitofMeasure>\
               <AirLeakage>1.0</AirLeakage>\
             </BuildingAirLeakage>",
        );
        let building = parse_building(&xml).expect("ACHnatural should parse successfully");
        assert!(
            building.infiltration_cfm50.is_none(),
            "ACHnatural must not populate infiltration_cfm50"
        );
        let ach50 = building
            .infiltration_ach50
            .expect("ACHnatural should be converted to ACH50");
        assert!(
            (ach50 - 5.164).abs() < 0.01,
            "converted ACH50={ach50}, expected ~5.164"
        );
        assert_eq!(
            building.infiltration_ach_natural,
            Some(1.0),
            "raw ACHnatural value must be preserved"
        );
    }

    #[test]
    fn achnatural_inline_attr_converts_to_ach50() {
        // HPXML 4.x: <AirLeakage units="ACHnatural">2.0</AirLeakage>
        let xml = SAMPLE_XML.replace(
            "<AirLeakage>5.0</AirLeakage>",
            "<AirLeakage units=\"ACHnatural\">2.0</AirLeakage>",
        );
        let building = parse_building(&xml).expect("ACHnatural inline attr should parse");
        assert!(building.infiltration_cfm50.is_none());
        let ach50 = building
            .infiltration_ach50
            .expect("ACHnatural should be converted to ACH50");
        // 2.0 × 12.5^0.65 ≈ 10.329
        assert!((ach50 - 10.329).abs() < 0.02);
        assert_eq!(building.infiltration_ach_natural, Some(2.0));
    }

    // -----------------------------------------------------------------
    // assembly_framing_factor unit tests
    // -----------------------------------------------------------------

    /// 2×4 at 16" OC standard framing, 8 ft wall → per ASHRAE HoF Ch. 27
    /// Table 6, assembly = 0.23. Formula: 0.094 + 0.047 + 0.09 ≈ 0.231.
    #[test]
    fn assembly_framing_factor_2x4_16oc_standard_8ft_wall() {
        let ff = assembly_framing_factor(1.5, 16.0, 96.0);
        assert!(
            (ff - 0.23).abs() < 5.0 * 0.23 / 100.0,
            "2×4 at 16\" OC should be within 5% of 0.23, got {ff:.4}"
        );
        assert!((0.21..=0.25).contains(&ff), "got {ff:.4}");
    }

    /// 2×4 at 24" OC advanced framing, 8 ft wall → per ASHRAE HoF Ch. 27
    /// Table 6, assembly ≈ 0.15. Formula: 0.063 + 0.047 + 0.04 ≈ 0.150.
    #[test]
    fn assembly_framing_factor_2x4_24oc_advanced_8ft_wall() {
        let ff = assembly_framing_factor(1.5, 24.0, 96.0);
        let expected =
            (1.5 / 24.0 + 3.0 * 1.5 / 96.0 + 0.09 * (16.0 / 24.0_f64).powi(2)).clamp(0.10, 0.35);
        assert_eq!(
            ff.to_bits(),
            expected.to_bits(),
            "the spacing-ratio square must preserve the legacy bits"
        );
        assert!(
            (ff - 0.15).abs() < 5.0 * 0.15 / 100.0,
            "2×4 at 24\" OC advanced should be within 5% of 0.15, got {ff:.4}"
        );
        assert!((0.13..=0.17).contains(&ff), "got {ff:.4}");
    }

    /// 2×6 at 16" OC standard framing, 8 ft wall. Wider stud increases
    /// stud fraction (1.625/16 = 0.1016) and plate fraction (4.875/96 = 0.0508).
    /// Assembly ≈ 0.1016 + 0.0508 + 0.09 = 0.2424.
    #[test]
    fn assembly_framing_factor_2x6_16oc_standard_8ft_wall() {
        let ff = assembly_framing_factor(1.625, 16.0, 96.0);
        assert!(
            ff > 0.20 && ff < 0.30,
            "2×6 at 16\" OC should exceed 2×4 at same spacing, got {ff:.4}"
        );
    }

    /// 2×4 at 16" OC, 9 ft wall. Taller wall reduces plate fraction:
    /// 4.5/108 = 0.042 (vs 4.5/96 = 0.047). Assembly decreases slightly.
    #[test]
    fn assembly_framing_factor_taller_wall_reduces_framing_fraction() {
        let ff_8ft = assembly_framing_factor(1.5, 16.0, 96.0);
        let ff_9ft = assembly_framing_factor(1.5, 16.0, 108.0);
        assert!(
            ff_9ft < ff_8ft,
            "Taller wall should reduce framing fraction (plate area constant, \
             wall area larger), got 8ft={ff_8ft:.4}, 9ft={ff_9ft:.4}"
        );
    }

    /// Framing fraction is clamped to [0.10, 0.35]. Physically implausible
    /// inputs (e.g. studs touching) should not produce values outside range.
    #[test]
    fn assembly_framing_factor_clamps_to_valid_range() {
        // Very narrow spacing would produce high fraction → clamped to 0.35.
        let ff_narrow = assembly_framing_factor(1.5, 4.0, 96.0);
        assert!(
            ff_narrow <= 0.35,
            "narrow spacing must be clamped, got {ff_narrow:.4}"
        );

        // Very wide spacing would produce low fraction → clamped to 0.10.
        let ff_wide = assembly_framing_factor(0.5, 48.0, 96.0);
        assert!(
            ff_wide >= 0.10,
            "wide spacing must be clamped, got {ff_wide:.4}"
        );
    }

    /// Parsing a wall with `<StudSpacing>`, `<StudWidth>`, and explicit
    /// `<WallHeight units="ft">9</WallHeight>` must use the explicit height.
    #[test]
    fn stud_geometry_with_explicit_wall_height_ft() {
        let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='Wall1'/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <WallType><WoodStud/></WallType>
            <Area units="ft2">240.0</Area>
            <StudSpacing>16.0</StudSpacing>
            <StudWidth>1.5</StudWidth>
            <WallHeight units="ft">9</WallHeight>
            <Insulation>
              <SystemIdentifier id='Wall1Ins'/>
              <AssemblyEffectiveRValue>11.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("should parse");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "Wall1")
            .expect("Wall1 should be present");
        let ff = wall.framing_factor.expect("framing_factor should be set");

        // 9 ft wall → plate fraction = 4.5/(9×12) = 0.0417 (down from 0.0469 at 8 ft)
        let ff_9ft = assembly_framing_factor(1.5, 16.0, 108.0);
        assert!(
            (ff - ff_9ft).abs() < 1e-10,
            "framing_factor should use 9 ft wall height, got {ff:.4}, expected {ff_9ft:.4}"
        );

        // 9 ft wall should give lower ff than 8 ft wall
        let ff_8ft = assembly_framing_factor(1.5, 16.0, 96.0);
        assert!(
            ff < ff_8ft,
            "9 ft wall (ff={ff:.4}) should have lower ff than 8 ft (ff={ff_8ft:.4})"
        );
    }

    /// <WallHeight>0</WallHeight> must be rejected (non-positive) so the
    /// default 96 in (8 ft) applies. Without this guard the parser would
    /// pass 0.0 to assembly_framing_factor, producing ff_plates = ∞ → clamped
    /// to 0.35, a silently wrong value.
    #[test]
    fn stud_geometry_with_zero_wall_height_defaults_to_96in() {
        let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='Wall1'/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <WallType><WoodStud/></WallType>
            <Area units="ft2">240.0</Area>
            <StudSpacing>16.0</StudSpacing>
            <StudWidth>1.5</StudWidth>
            <WallHeight>0</WallHeight>
            <Insulation>
              <SystemIdentifier id='Wall1Ins'/>
              <AssemblyEffectiveRValue>11.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("should parse");
        let wall = building
            .boundaries
            .iter()
            .find(|b| b.id == "Wall1")
            .expect("Wall1 should be present");
        let ff = wall.framing_factor.expect("framing_factor should be set");

        // WallHeight=0 must trigger the default (96 in), yielding ~0.23,
        // NOT 0.35 from division-by-zero clamped infinity.
        let ff_96in = assembly_framing_factor(1.5, 16.0, 96.0);
        assert!(
            (ff - ff_96in).abs() < 1e-10,
            "WallHeight=0 should default to 96 in, got ff={ff:.4}, expected {ff_96in:.4}"
        );
        assert!(
            ff < 0.30,
            "WallHeight=0 should not produce clamped-infinity value 0.35, got {ff:.4}"
        );
    }

    /// <AtticType><FlatRoof/> means no attic cavity (roof sits directly on
    /// conditioned space). HARES must not create an attic thermal zone.
    /// Ref: ResStock 2025.1 uses FlatRoof for slab-on-grade homes.
    #[test]
    fn flat_roof_skips_attic_zone() {
        let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='W1'/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id='R1'/>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <Area units="m2">200</Area>
            <Pitch>0</Pitch>
          </Roof>
        </Roofs>
        <Attics>
          <Attic>
            <AtticType><FlatRoof/></AtticType>
            <AttachedToRoof idref='R1'/>
          </Attic>
        </Attics>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("flat roof HPXML should parse");
        assert!(
            !building.zones.iter().any(|z| z.kind == SpaceKind::Attic),
            "FlatRoof should not create an attic zone"
        );
    }

    /// A minimal conditioned-home document whose enclosure carries the given
    /// additional space and foundation group declarations and no surface
    /// adjacent to either zone.
    fn zones_only_groups_xml(additional_groups: &str, foundation_groups: &str) -> String {
        format!(
            r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='W1'/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
          </Wall>
        </Walls>
        {additional_groups}
        {foundation_groups}
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#
        )
    }

    /// The non-cavity AtticType and FoundationType declarations (a flat
    /// roof, a below-apartment attic, a cathedral ceiling; a slab-on-grade,
    /// ambient, or above-apartment foundation) name no thermal zone: none
    /// creates one, none leaves a phantom for the prune to drop, and none
    /// warns (OCHRE hpxml.py:286 and 577). Each document declares both a
    /// non-cavity attic and a non-cavity foundation, so the missing-
    /// foundations slab-on-grade default warning stays out of the way.
    #[test]
    fn non_cavity_attic_and_foundation_declarations_create_no_zone_and_no_warning() {
        for (attic_groups, foundation_groups) in [
            (
                "<Attics><Attic><SystemIdentifier id='Attic1'/><AtticType><FlatRoof/></AtticType>
                 <FloorArea units='m2'>20</FloorArea></Attic></Attics>",
                "<Foundations><Foundation><SystemIdentifier id='Foundation1'/>
                 <FoundationType><SlabOnGrade/></FoundationType><FloorArea units='m2'>20</FloorArea>
                 </Foundation></Foundations>",
            ),
            (
                "<Attics><Attic><SystemIdentifier id='Attic1'/><AtticType><BelowApartment/></AtticType>
                 <FloorArea units='m2'>20</FloorArea></Attic></Attics>",
                "<Foundations><Foundation><SystemIdentifier id='Foundation1'/>
                 <FoundationType><Ambient/></FoundationType><FloorArea units='m2'>20</FloorArea>
                 </Foundation></Foundations>",
            ),
            (
                "<Attics><Attic><SystemIdentifier id='Attic1'/><AtticType><CathedralCeiling/></AtticType>
                 <FloorArea units='m2'>20</FloorArea></Attic></Attics>",
                "<Foundations><Foundation><SystemIdentifier id='Foundation1'/>
                 <FoundationType><AboveApartment/></FoundationType><FloorArea units='m2'>20</FloorArea>
                 </Foundation></Foundations>",
            ),
        ] {
            let xml = zones_only_groups_xml(attic_groups, foundation_groups);
            let building = parse_building(&xml).expect("non-cavity HPXML should parse");
            assert!(
                !building
                    .zones
                    .iter()
                    .any(|z| matches!(z.kind, SpaceKind::Attic | SpaceKind::Foundation)),
                "{attic_groups} {foundation_groups}: a non-cavity declaration must not create a zone"
            );
            assert!(
                building.parse_warnings.is_empty(),
                "{attic_groups} {foundation_groups}: a non-cavity declaration must not warn, \
                 got {:?}",
                building.parse_warnings
            );
        }
    }

    /// A declared Attic, Garage, or Foundation zone with no floor area, no
    /// ducts, and no touching surface is genuinely broken: the parse reports
    /// each dropped zone once, naming its type and declared
    /// SystemIdentifier, in zone-key sorted order (never `HashMap` order).
    #[test]
    fn empty_declared_zones_are_reported_in_deterministic_order() {
        let xml = zones_only_groups_xml(
            "<Attics>
             <Attic><SystemIdentifier id='Attic1'/><AtticType><Attic/></AtticType></Attic>
             </Attics>",
            // Document order (foundation before garage) differs from the
            // reported order (attic, foundation, garage), which is the
            // zone-key sort.
            "<Foundations>
             <Foundation>
               <SystemIdentifier id='Foundation1'/>
               <FoundationType><Crawlspace/></FoundationType>
             </Foundation>
             </Foundations>
             <Garages>
             <Garage><SystemIdentifier id='Garage1'/></Garage>
             </Garages>",
        );
        let building = parse_building(&xml).expect("the document parses");
        assert!(
            !building.zones.iter().any(|z| matches!(
                z.kind,
                SpaceKind::Attic | SpaceKind::Garage | SpaceKind::Foundation
            )),
            "the empty declared zones are dropped"
        );
        let dropped: Vec<&hares_types::Warning> = building
            .parse_warnings
            .iter()
            .filter(|w| {
                w.message.contains("the empty declared zone is dropped")
                    || w.message.contains("no Foundation thermal zone")
            })
            .collect();
        assert_eq!(
            dropped.len(),
            3,
            "exactly one warning per dropped zone: {:?}",
            building.parse_warnings
        );
        assert!(
            dropped.iter().all(|w| w.source.as_ref() == "hpxml"),
            "every dropped-zone diagnostic is a structured hpxml warning: {dropped:?}"
        );
        assert!(
            dropped[0].message.contains("Attic zone") && dropped[0].message.contains("'Attic1'"),
            "the attic warning comes first and names its SystemIdentifier: {}",
            dropped[0]
        );
        assert!(
            dropped[1].message.contains("foundation type 'Crawlspace'")
                && dropped[1].message.contains("'Foundation1'"),
            "the foundation warning names the type and its SystemIdentifier: {}",
            dropped[1]
        );
        assert!(
            dropped[2].message.contains("Garage zone") && dropped[2].message.contains("'Garage1'"),
            "the garage warning comes last and names its SystemIdentifier: {}",
            dropped[2]
        );
    }

    /// A dropped declared Foundation and `check_foundation_zone_invariant`
    /// describe the same fact. The shared canonical warning and the
    /// `Warning: PartialEq` dedup mean the invariant adds nothing on top of
    /// the parse's warning, so the dwelling's warning log carries exactly
    /// one.
    #[test]
    fn foundation_zone_invariant_defers_to_the_prunes_canonical_warning() {
        let xml = zones_only_groups_xml(
            "",
            "<Foundations>
             <Foundation>
               <SystemIdentifier id='Foundation1'/>
               <FoundationType><Crawlspace/></FoundationType>
             </Foundation>
             </Foundations>",
        );
        let building = parse_building(&xml).expect("the document parses");
        assert_eq!(
            building
                .parse_warnings
                .iter()
                .filter(|w| w.message.contains("no Foundation thermal zone"))
                .count(),
            1,
            "the parse reports the dropped foundation exactly once: {:?}",
            building.parse_warnings
        );
        assert!(
            check_foundation_zone_invariant(&building).is_none(),
            "the invariant must not duplicate the prune's canonical warning"
        );
    }

    #[test]
    fn parse_malformed_xml_includes_position_info() {
        // Illegal bare `<` in text content. The tokenizer reads `< broken</child>`
        // as a start tag and the reader rejects its malformed attribute, which
        // the parse now names at line 3 instead of reaching the later end-tag
        // mismatch on line 4.
        let xml = "<?xml version=\"1.0\"?>\n<root>\n  <child>value < broken</child>\n</root>";
        let err = parse_xml_document(xml).expect_err("malformed XML should fail to parse");
        let msg = err.to_string();
        assert!(
            msg.contains("line 3"),
            "error should include position context, got: {msg}"
        );
    }

    #[test]
    fn parse_document_with_bom_and_malformed_bytes_returns_err() {
        // Fuzzer reproducer: a UTF-8 BOM followed by NUL bytes and a truncated
        // processing instruction. The reader's buffer position lands inside
        // the BOM's bytes, so the diagnostic line/column lookup must not slice
        // at a non-char boundary.
        let xml = "\u{feff}\0<?x\0war\0\0\0ers";
        let err = parse_xml_document(xml).expect_err("malformed XML must return Err");
        assert!(matches!(err, HpxmlError::Parse(_)), "got: {err:?}");
    }

    #[test]
    fn parse_truncated_xml_includes_approximate_location() {
        // Missing closing tag for `<child>`, truncated at `</root>`.
        let xml = "<?xml version=\"1.0\"?>\n<root>\n  <child>value\n</root>";
        let err = parse_xml_document(xml).expect_err("truncated XML should fail to parse");
        let msg = err.to_string();
        assert!(
            msg.contains("line 4"),
            "truncation error should include approximate location, got: {msg}"
        );
    }

    #[test]
    fn parse_error_includes_element_context() {
        // Bare `<` inside a nested element — the error should include the nearest
        // element name from the parse stack.
        let xml = "<?xml version=\"1.0\"?>\n<HPXML>\n  <Building>\n    <BuildingDetails>\n      <BuildingSummary>\n        <Site><Elevation>100 <broken</Elevation></Site>\n      </BuildingSummary>\n    </BuildingDetails>\n  </Building>\n</HPXML>";
        let err = parse_xml_document(xml).expect_err("malformed XML with bare < should fail");
        let msg = err.to_string();
        assert!(
            msg.contains("line 6"),
            "error should include position context, got: {msg}"
        );
        assert!(
            msg.contains("near element <"),
            "error should include nearest element name, got: {msg}"
        );
    }

    #[test]
    fn duplicate_duct_leakage_measurement_last_value_wins() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="Leak1"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.12</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="Leak2"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.08</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct"/>
                  <DuctType>supply</DuctType>
                  <DuctInsulationRValue>8</DuctInsulationRValue>
                  <DuctSurfaceArea>50</DuctSurfaceArea>
                  <DuctLocation>conditioned space</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("parse should succeed");
        let supply = building
            .zones
            .iter()
            .flat_map(|z| &z.duct_systems)
            .find(|d| d.duct_type == DuctType::Supply)
            .expect("supply duct expected");

        assert_eq!(
            supply.leakage_fraction,
            Some(0.08),
            "duplicate supply DuctLeakageMeasurement: second value 0.08 must win"
        );
    }

    // -------------------------------------------------------------------
    // Duct leakage measurement contracts: fractional Percent/Fraction
    // passthrough, per-AirDistribution scoping, and fail-closed validation.
    // -------------------------------------------------------------------

    /// A minimal parseable HPXML document whose HVAC carries each given
    /// `<AirDistribution>` in its own `<HVACDistribution>`. Every other
    /// section is minimal but valid, so a duct-leakage failure is the parse's
    /// only possible error.
    fn duct_leakage_document(air_distributions: &[&str]) -> String {
        duct_system_document("", air_distributions)
    }

    /// One `<DuctLeakageMeasurement>` with the given `<DuctLeakage>` body, so
    /// a test can shape its children (including omitting a required one).
    fn measurement(id: &str, duct_type: &str, leakage_body: &str) -> String {
        format!(
            "<DuctLeakageMeasurement>\
               <SystemIdentifier id=\"{id}\"/>\
               <DuctType>{duct_type}</DuctType>\
               <DuctLeakage>{leakage_body}</DuctLeakage>\
             </DuctLeakageMeasurement>"
        )
    }

    /// A `<DuctLeakage>` body with a `to outside` direction.
    fn to_outside(units: &str, value: &str) -> String {
        format!(
            "<Value>{value}</Value><Units>{units}</Units>\
             <TotalOrToOutside>to outside</TotalOrToOutside>"
        )
    }

    /// A `<DuctLeakage>` body with a `total` direction.
    fn total(units: &str, value: &str) -> String {
        format!(
            "<Value>{value}</Value><Units>{units}</Units>\
             <TotalOrToOutside>total</TotalOrToOutside>"
        )
    }

    fn duct(id: &str, duct_type: &str) -> String {
        format!(
            "<Ducts><SystemIdentifier id=\"{id}\"/>\
             <DuctType>{duct_type}</DuctType><DuctSurfaceArea>50</DuctSurfaceArea>\
             <DuctLocation>conditioned space</DuctLocation></Ducts>"
        )
    }

    fn air_distribution(measurements: &[String]) -> String {
        format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurements.concat(),
            duct("SupplyDuct", "supply"),
        )
    }

    fn parsed_duct(building: &super::Building, duct_type: DuctType) -> &super::DuctSystem {
        building
            .zones
            .iter()
            .flat_map(|z| &z.duct_systems)
            .find(|d| d.duct_type == duct_type)
            .unwrap_or_else(|| panic!("{duct_type:?} duct expected"))
    }

    fn duct_error(air_dist: &str) -> HpxmlError {
        parse_building(&duct_leakage_document(&[air_dist])).expect_err("the parse must fail")
    }

    fn assert_error_variant(err: HpxmlError, expected: &str, label: &str) {
        let actual = match &err {
            HpxmlError::MissingField { .. } => "MissingField",
            HpxmlError::InvalidField { .. } => "InvalidField",
            HpxmlError::UnrecognisedUnit { .. } => "UnrecognisedUnit",
            HpxmlError::Parse(_) => "Parse",
            other => panic!("{label}: unexpected error {other:?}"),
        };
        assert_eq!(actual, expected, "{label}: wrong error variant: {err}");
    }

    /// HPXML `Percent` (and the HARES `Fraction` alias) is already a
    /// dimensionless fraction in `[0, 1)`: the parser stores it verbatim and
    /// never divides by 100.
    #[test]
    fn duct_leakage_percent_and_fraction_pass_through_verbatim() {
        for units in ["Percent", "Fraction"] {
            for value in ["0.0", "0.06", "0.067", "0.133", "0.2", "0.99"] {
                let air_dist =
                    air_distribution(&[measurement("Leak1", "supply", &to_outside(units, value))]);
                let building = parse_building(&duct_leakage_document(&[&air_dist]))
                    .unwrap_or_else(|err| panic!("{units} {value} must parse: {err}"));
                let supply = parsed_duct(&building, DuctType::Supply);
                assert_eq!(
                    supply.leakage_fraction,
                    Some(value.parse::<f64>().unwrap()),
                    "{units} {value} must pass through verbatim"
                );
                assert_eq!(
                    supply.leakage_cfm25, None,
                    "{units} {value} must not set a CFM25 value"
                );
            }
        }
    }

    #[test]
    fn duct_leakage_fraction_out_of_range_is_rejected() {
        for units in ["Percent", "Fraction"] {
            for value in ["-0.01", "1.0", "1.01", "12.0", "100.0"] {
                let air_dist =
                    air_distribution(&[measurement("Leak1", "supply", &to_outside(units, value))]);
                assert_error_variant(
                    duct_error(&air_dist),
                    "InvalidField",
                    &format!("{units} {value}"),
                );
            }
        }
    }

    /// Unit and range validation run before map insertion, so an invalid
    /// earlier duplicate is never masked by a valid later one.
    #[test]
    fn duct_leakage_invalid_earlier_duplicate_is_not_masked() {
        let air_dist = air_distribution(&[
            measurement("Leak1", "supply", &to_outside("Percent", "1.5")),
            measurement("Leak2", "supply", &to_outside("Percent", "0.08")),
        ]);
        assert_error_variant(
            duct_error(&air_dist),
            "InvalidField",
            "invalid earlier duplicate",
        );
    }

    #[test]
    fn duct_leakage_missing_required_elements_fail_closed() {
        let cases = [
            (
                "missing TotalOrToOutside",
                "<Value>0.12</Value><Units>Percent</Units>",
                "MissingField",
            ),
            (
                "missing Units",
                "<Value>0.12</Value><TotalOrToOutside>to outside</TotalOrToOutside>",
                "MissingField",
            ),
            (
                "empty Units",
                "<Value>0.12</Value><Units></Units>\
                 <TotalOrToOutside>to outside</TotalOrToOutside>",
                "MissingField",
            ),
            (
                "missing Value",
                "<Units>Percent</Units><TotalOrToOutside>to outside</TotalOrToOutside>",
                "MissingField",
            ),
            (
                "non-numeric Value",
                "<Value>abc</Value><Units>Percent</Units>\
                 <TotalOrToOutside>to outside</TotalOrToOutside>",
                "Parse",
            ),
            (
                "NaN Value",
                "<Value>NaN</Value><Units>Percent</Units>\
                 <TotalOrToOutside>to outside</TotalOrToOutside>",
                "Parse",
            ),
            (
                "infinite Value",
                "<Value>inf</Value><Units>Percent</Units>\
                 <TotalOrToOutside>to outside</TotalOrToOutside>",
                "Parse",
            ),
        ];
        for (label, body, expected) in cases {
            let air_dist = air_distribution(&[measurement("Leak1", "supply", body)]);
            assert_error_variant(duct_error(&air_dist), expected, label);
        }
    }

    #[test]
    fn duct_leakage_cfm25_stores_raw_and_rejects_negative() {
        for value in ["0", "100"] {
            let valid =
                air_distribution(&[measurement("Leak1", "supply", &to_outside("CFM25", value))]);
            let building = parse_building(&duct_leakage_document(&[&valid]))
                .unwrap_or_else(|err| panic!("CFM25 {value} must parse: {err}"));
            let supply = parsed_duct(&building, DuctType::Supply);
            assert_eq!(
                supply.leakage_cfm25,
                Some(value.parse::<f64>().unwrap()),
                "CFM25 {value} must be stored raw"
            );
            assert_eq!(
                supply.leakage_fraction, None,
                "CFM25 {value} must not set a fractional leakage"
            );
        }

        let negative =
            air_distribution(&[measurement("Leak1", "supply", &to_outside("CFM25", "-1"))]);
        assert_error_variant(duct_error(&negative), "InvalidField", "negative CFM25");
    }

    /// A paired `total` audit record (here with `CFM50`, which is not a
    /// supported leakage unit) is warned about and skipped: it neither
    /// overwrites the `to outside` measurement nor trips a unit error.
    #[test]
    fn duct_leakage_total_record_is_ignored_when_paired_with_to_outside() {
        let total_then_outside = [
            measurement("LeakTotal", "supply", &total("CFM50", "50")),
            measurement("LeakOutside", "supply", &to_outside("Percent", "0.12")),
        ];
        let outside_then_total = [
            measurement("LeakOutside", "supply", &to_outside("Percent", "0.12")),
            measurement("LeakTotal", "supply", &total("CFM50", "50")),
        ];
        for (label, measurements) in [
            ("total then to outside", total_then_outside),
            ("to outside then total", outside_then_total),
        ] {
            let air_dist = air_distribution(&measurements);
            let xml = duct_leakage_document(&[&air_dist]);
            let mut parsed = None;
            let logs = crate::hpxml::test_support::captured_warnings(|| {
                parsed = Some(
                    parse_building(&xml).unwrap_or_else(|err| panic!("{label} must parse: {err}")),
                );
            });
            assert!(
                logs.contains("LeakTotal"),
                "{label}: the 'total' audit record must be reported, got: {logs}"
            );
            let building = parsed.expect("the parse ran under the capturing subscriber");
            let supply = parsed_duct(&building, DuctType::Supply);
            assert_eq!(
                supply.leakage_fraction,
                Some(0.12),
                "{label}: the 'to outside' measurement must win"
            );
        }
    }

    #[test]
    fn duct_leakage_total_only_or_unrecognized_fails_closed() {
        let total_only = air_distribution(&[measurement(
            "LeakTotal",
            "supply",
            &total("Percent", "0.12"),
        )]);
        assert_error_variant(duct_error(&total_only), "InvalidField", "total-only");

        let total_distribution = format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurement("LeakTotal", "supply", &total("CFM50", "50")),
            duct("TotalDuct", "supply")
        );
        let outside_distribution = format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurement("LeakOutside", "supply", &to_outside("Percent", "0.12")),
            duct("OutsideDuct", "supply")
        );
        let err = parse_building(&duct_leakage_document(&[
            &total_distribution,
            &outside_distribution,
        ]))
        .expect_err("a total audit record cannot pair across distributions");
        assert_error_variant(
            err,
            "InvalidField",
            "a total audit record cannot pair with another distribution's measurement",
        );

        let unrecognized = air_distribution(&[measurement(
            "Leak1",
            "supply",
            "<Value>0.12</Value><Units>Percent</Units>\
             <TotalOrToOutside>somewhere</TotalOrToOutside>",
        )]);
        assert_error_variant(
            duct_error(&unrecognized),
            "InvalidField",
            "unrecognized TotalOrToOutside",
        );
    }

    #[test]
    fn duct_leakage_unrecognized_unit_is_rejected() {
        let air_dist =
            air_distribution(&[measurement("Leak1", "supply", &to_outside("CFM50", "50"))]);
        assert_error_variant(
            duct_error(&air_dist),
            "UnrecognisedUnit",
            "CFM50 on 'to outside'",
        );
    }

    /// Two `<AirDistribution>` systems in one building isolate their leakage
    /// maps, so each measurement attaches only to its own child `<Ducts>`.
    #[test]
    fn air_distributions_scope_their_duct_leakage_independently() {
        let first = format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurement("LeakA", "supply", &to_outside("Percent", "0.06")),
            duct("SupplyDuctA", "supply"),
        );
        let second = format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurement("LeakB", "supply", &to_outside("Percent", "0.15")),
            duct("SupplyDuctB", "supply"),
        );
        let building = parse_building(&duct_leakage_document(&[&first, &second]))
            .expect("both distributions must parse");
        let find = |id: &str| {
            building
                .zones
                .iter()
                .flat_map(|z| &z.duct_systems)
                .find(|d| d.id == id)
                .unwrap_or_else(|| panic!("{id} duct expected"))
        };
        assert_eq!(
            find("SupplyDuctA").leakage_fraction,
            Some(0.06),
            "the first distribution's measurement must not leak into the second"
        );
        assert_eq!(
            find("SupplyDuctB").leakage_fraction,
            Some(0.15),
            "the second distribution's measurement must not overwrite the first"
        );
    }

    /// Overwriting a duct type with the opposite unit clears the stale
    /// cross-unit entry, so a duct never carries both a fraction and a CFM25.
    #[test]
    fn duct_leakage_cross_unit_overwrite_clears_the_other_unit() {
        let fraction_then_cfm25 = air_distribution(&[
            measurement("LeakPercent", "supply", &to_outside("Percent", "0.12")),
            measurement("LeakCfm25", "supply", &to_outside("CFM25", "100")),
        ]);
        let building = parse_building(&duct_leakage_document(&[&fraction_then_cfm25]))
            .expect("fraction then CFM25 must parse");
        let supply = parsed_duct(&building, DuctType::Supply);
        assert_eq!(supply.leakage_cfm25, Some(100.0));
        assert_eq!(
            supply.leakage_fraction, None,
            "a CFM25 overwrite must clear the stale fraction"
        );

        let cfm25_then_fraction = air_distribution(&[
            measurement("LeakCfm25", "supply", &to_outside("CFM25", "100")),
            measurement("LeakPercent", "supply", &to_outside("Percent", "0.12")),
        ]);
        let building = parse_building(&duct_leakage_document(&[&cfm25_then_fraction]))
            .expect("CFM25 then fraction must parse");
        let supply = parsed_duct(&building, DuctType::Supply);
        assert_eq!(supply.leakage_fraction, Some(0.12));
        assert_eq!(
            supply.leakage_cfm25, None,
            "a fraction overwrite must clear the stale CFM25"
        );
    }

    // -------------------------------------------------------------------
    // Per-AirDistribution multi-duct leakage apportionment.
    // -------------------------------------------------------------------

    /// One `<Ducts>` with optional geometry, so a test can shape a
    /// distribution's children without repeating the element scaffolding.
    /// Synthetic areas are `m2` so the expected values are exact.
    fn duct_with(
        id: &str,
        duct_type: &str,
        location: &str,
        surface_area_m2: Option<&str>,
        fraction_duct_area: Option<&str>,
        multiplier: Option<&str>,
    ) -> String {
        let area = surface_area_m2
            .map(|area| format!("<DuctSurfaceArea units=\"m2\">{area}</DuctSurfaceArea>"))
            .unwrap_or_default();
        let fraction = fraction_duct_area
            .map(|fraction| format!("<FractionDuctArea>{fraction}</FractionDuctArea>"))
            .unwrap_or_default();
        let multiplier = multiplier
            .map(|multiplier| {
                format!(
                    "<extension><DuctSurfaceAreaMultiplier>{multiplier}</DuctSurfaceAreaMultiplier></extension>"
                )
            })
            .unwrap_or_default();
        format!(
            "<Ducts><SystemIdentifier id=\"{id}\"/><DuctType>{duct_type}</DuctType>\
             <DuctLocation>{location}</DuctLocation>{area}{fraction}{multiplier}</Ducts>"
        )
    }

    /// One `<AirDistribution>` from its measurements and child `<Ducts>`.
    fn distribution_with(measurements: &[String], ducts: &[String]) -> String {
        format!(
            "<AirDistribution>{}{}</AirDistribution>",
            measurements.concat(),
            ducts.concat()
        )
    }

    /// A minimal parseable HPXML whose `<Enclosure>` body is `enclosure` and
    /// whose HVAC carries each given `<AirDistribution>` in its own
    /// `<HVACDistribution>`.
    fn duct_system_document(enclosure: &str, air_distributions: &[&str]) -> String {
        let hvac_distributions = air_distributions
            .iter()
            .map(|air_distribution| {
                format!(
                    "<HVACDistribution><DistributionSystemType>\
                     {air_distribution}</DistributionSystemType></HVACDistribution>"
                )
            })
            .collect::<String>();
        format!(
            r#"<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1000</ConditionedFloorArea>
          <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>{enclosure}</Enclosure>
      <Systems>
        <HVAC>{hvac_distributions}</HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn duct_by_id<'a>(building: &'a super::Building, id: &str) -> &'a super::DuctSystem {
        building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .find(|duct| duct.id == id)
            .unwrap_or_else(|| panic!("duct '{id}' expected"))
    }

    /// The sum of every duct's assigned leakage for one side across all
    /// zones: the parsed model's conservation check.
    fn total_leakage(building: &super::Building, duct_type: DuctType) -> (f64, f64) {
        let mut fraction = 0.0;
        let mut cfm25 = 0.0;
        for duct in building.zones.iter().flat_map(|zone| &zone.duct_systems) {
            if duct.duct_type == duct_type {
                fraction += duct.leakage_fraction.unwrap_or(0.0);
                cfm25 += duct.leakage_cfm25.unwrap_or(0.0);
            }
        }
        (fraction, cfm25)
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    /// Two unconditioned same-side ducts split both a `Percent` and a `CFM25`
    /// measurement in proportion to effective area and conserve the raw
    /// measurement across `building.zones`.
    #[test]
    fn duct_apportionment_splits_percent_and_cfm25_by_effective_area() {
        let enclosure = format!("{ATTIC_ENCLOSURE}{FOUNDATION_ENCLOSURE}");
        for (units, value) in [("Percent", "0.10"), ("CFM25", "100")] {
            let dist = distribution_with(
                &[measurement("Leak", "supply", &to_outside(units, value))],
                &[
                    duct_with(
                        "AtticDuct",
                        "supply",
                        "attic - unvented",
                        Some("60"),
                        None,
                        None,
                    ),
                    duct_with(
                        "CrawlDuct",
                        "supply",
                        "crawlspace - vented",
                        Some("40"),
                        None,
                        None,
                    ),
                ],
            );
            let building = parse_building(&duct_system_document(&enclosure, &[&dist]))
                .unwrap_or_else(|err| panic!("{units}: {err:?}"));
            let attic = duct_by_id(&building, "AtticDuct");
            let crawl = duct_by_id(&building, "CrawlDuct");
            assert_eq!(attic.surface_area_m2, Some(60.0), "{units}");
            assert_eq!(crawl.surface_area_m2, Some(40.0), "{units}");
            let (fraction, cfm25) = total_leakage(&building, DuctType::Supply);
            if units == "Percent" {
                assert_close(attic.leakage_fraction.unwrap(), 0.06);
                assert_close(crawl.leakage_fraction.unwrap(), 0.04);
                assert_eq!(attic.leakage_cfm25, None);
                assert_close(fraction, 0.10);
            } else {
                assert_close(attic.leakage_cfm25.unwrap(), 60.0);
                assert_close(crawl.leakage_cfm25.unwrap(), 40.0);
                assert_eq!(attic.leakage_fraction, None);
                assert_close(cfm25, 100.0);
            }
        }
    }

    /// Explicit areas determine the shares when rounded fractions declare a
    /// different split on the same ducts.
    #[test]
    fn duct_apportionment_explicit_area_takes_precedence_over_fractions() {
        let dist = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    Some("60"),
                    Some("0.5"),
                    None,
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    Some("40"),
                    Some("0.5"),
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect("the parse must succeed");
        assert_close(duct_by_id(&building, "DuctA").leakage_cfm25.unwrap(), 60.0);
        assert_close(duct_by_id(&building, "DuctB").leakage_cfm25.unwrap(), 40.0);
    }

    /// A conditioned sibling receives no share when an outside-conditioned
    /// sibling exists; the whole measurement stays in the outside pool.
    #[test]
    fn duct_apportionment_excludes_conditioned_siblings_when_outside_exists() {
        let dist = distribution_with(
            &[measurement(
                "Leak",
                "supply",
                &to_outside("Percent", "0.10"),
            )],
            &[
                duct_with(
                    "AtticDuct",
                    "supply",
                    "attic - unvented",
                    Some("60"),
                    None,
                    None,
                ),
                duct_with(
                    "ConditionedDuct",
                    "supply",
                    "conditioned space",
                    Some("40"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect("the parse must succeed");
        assert_eq!(
            duct_by_id(&building, "AtticDuct").leakage_fraction,
            Some(0.10)
        );
        let conditioned = duct_by_id(&building, "ConditionedDuct");
        assert_eq!(conditioned.leakage_fraction, None);
        assert_eq!(conditioned.leakage_cfm25, None);
        let (fraction, _) = total_leakage(&building, DuctType::Supply);
        assert_close(fraction, 0.10);
    }

    /// An all-conditioned side conserves the measurement: a single duct keeps
    /// it verbatim, and several split it by effective area.
    #[test]
    fn duct_apportionment_all_conditioned_pools_conserve_the_measurement() {
        let single = distribution_with(
            &[measurement(
                "Leak",
                "supply",
                &to_outside("Percent", "0.10"),
            )],
            &[duct_with(
                "ConditionedDuct",
                "supply",
                "conditioned space",
                Some("50"),
                None,
                None,
            )],
        );
        let building = parse_building(&duct_system_document("", &[&single]))
            .expect("a single conditioned duct must parse");
        assert_eq!(
            duct_by_id(&building, "ConditionedDuct").leakage_fraction,
            Some(0.10)
        );

        let pair = distribution_with(
            &[measurement(
                "Leak",
                "supply",
                &to_outside("Percent", "0.10"),
            )],
            &[
                duct_with(
                    "ConditionedA",
                    "supply",
                    "conditioned space",
                    Some("75"),
                    None,
                    None,
                ),
                duct_with(
                    "ConditionedB",
                    "supply",
                    "conditioned space",
                    Some("75"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document("", &[&pair]))
            .expect("two conditioned ducts must parse");
        assert_close(
            duct_by_id(&building, "ConditionedA")
                .leakage_fraction
                .unwrap(),
            0.05,
        );
        assert_close(
            duct_by_id(&building, "ConditionedB")
                .leakage_fraction
                .unwrap(),
            0.05,
        );
        let (fraction, _) = total_leakage(&building, DuctType::Supply);
        assert_close(fraction, 0.10);
    }

    /// A nonthermal outside-conditioned sibling stays in the apportionment
    /// denominator before the nonthermal warn-and-skip: the retained attic
    /// duct keeps `0.75 * raw`, never renormalized to `1.0 * raw`.
    #[test]
    fn duct_apportionment_includes_nonthermal_sibling_in_the_denominator() {
        let dist = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "AtticDuct",
                    "supply",
                    "attic - unvented",
                    Some("60"),
                    None,
                    None,
                ),
                duct_with(
                    "WallDuct",
                    "supply",
                    "exterior wall",
                    Some("20"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect("the parse must succeed");
        assert_close(
            duct_by_id(&building, "AtticDuct").leakage_cfm25.unwrap(),
            75.0,
        );
        assert!(
            building
                .zones
                .iter()
                .flat_map(|zone| &zone.duct_systems)
                .all(|duct| duct.id != "WallDuct"),
            "the nonthermal duct must not be retained"
        );
        let warnings = duct_warnings(&building);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("duct 'WallDuct' has DuctLocation 'exterior wall'"),
            "{}",
            warnings[0]
        );
        let (_, cfm25) = total_leakage(&building, DuctType::Supply);
        assert_close(cfm25, 75.0);
    }

    /// An interleaved nonthermal and omitted-location child warns in exact
    /// document order, with the retained attic duct last.
    #[test]
    fn duct_apportionment_location_warnings_stay_in_document_order() {
        let dist = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "WallDuct",
                    "supply",
                    "exterior wall",
                    Some("20"),
                    None,
                    None,
                ),
                "<Ducts><SystemIdentifier id=\"NoLocationDuct\"/><DuctType>supply</DuctType>\
                 <DuctSurfaceArea units=\"m2\">20</DuctSurfaceArea></Ducts>"
                    .to_string(),
                duct_with(
                    "AtticDuct",
                    "supply",
                    "attic - unvented",
                    Some("60"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect("the parse must succeed");
        let warnings = duct_warnings(&building);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].starts_with("duct 'WallDuct' has DuctLocation 'exterior wall'"),
            "{}",
            warnings[0]
        );
        assert!(
            warnings[1].starts_with("duct 'NoLocationDuct' omits DuctLocation"),
            "{}",
            warnings[1]
        );
    }

    /// `DuctSurfaceAreaMultiplier` scales both the stored surface area and the
    /// apportionment weight; a zero multiplier is an explicit zero weight and
    /// a unit multiplier passes the parsed area through unchanged.
    #[test]
    fn duct_apportionment_multiplier_scales_weights_and_surface_area() {
        let scaled = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    Some("150"),
                    None,
                    Some("0.5"),
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    Some("50"),
                    None,
                    Some("1.5"),
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&scaled]))
            .expect("the parse must succeed");
        assert_eq!(duct_by_id(&building, "DuctA").surface_area_m2, Some(75.0));
        assert_eq!(duct_by_id(&building, "DuctB").surface_area_m2, Some(75.0));
        assert_close(duct_by_id(&building, "DuctA").leakage_cfm25.unwrap(), 50.0);
        assert_close(duct_by_id(&building, "DuctB").leakage_cfm25.unwrap(), 50.0);

        let zero = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "ZeroDuct",
                    "supply",
                    "attic - unvented",
                    Some("50"),
                    None,
                    Some("0"),
                ),
                duct_with(
                    "FullDuct",
                    "supply",
                    "attic - unvented",
                    Some("50"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&zero]))
            .expect("the parse must succeed");
        assert_eq!(duct_by_id(&building, "ZeroDuct").surface_area_m2, Some(0.0));
        assert_eq!(duct_by_id(&building, "ZeroDuct").leakage_cfm25, Some(0.0));
        assert_eq!(duct_by_id(&building, "FullDuct").leakage_cfm25, Some(100.0));

        let doubled = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DoubleDuct",
                    "supply",
                    "attic - unvented",
                    Some("50"),
                    None,
                    Some("2.0"),
                ),
                duct_with(
                    "UnitDuct",
                    "supply",
                    "attic - unvented",
                    Some("50"),
                    None,
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&doubled]))
            .expect("the parse must succeed");
        assert_eq!(
            duct_by_id(&building, "DoubleDuct").surface_area_m2,
            Some(100.0)
        );
        assert_eq!(
            duct_by_id(&building, "UnitDuct").surface_area_m2,
            Some(50.0)
        );
        assert_close(
            duct_by_id(&building, "DoubleDuct").leakage_cfm25.unwrap(),
            100.0 * (100.0 / 150.0),
        );
        assert_close(
            duct_by_id(&building, "UnitDuct").leakage_cfm25.unwrap(),
            100.0 * (50.0 / 150.0),
        );

        for multiplier in [None, Some("1.0")] {
            let unit = distribution_with(
                &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
                &[duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    Some("33.333333333333336"),
                    None,
                    multiplier,
                )],
            );
            let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&unit]))
                .expect("the parse must succeed");
            assert_eq!(
                duct_by_id(&building, "DuctA")
                    .surface_area_m2
                    .unwrap()
                    .to_bits(),
                33.333333333333336_f64.to_bits(),
                "multiplier {multiplier:?} must pass the parsed area through bitwise"
            );
        }
    }

    /// A single duct with positive leakage and an explicit zero area, area
    /// fraction, or multiplier fails closed.
    #[test]
    fn duct_apportionment_single_duct_with_explicit_zero_weight_fails_closed() {
        let cases = [
            ("zero area", Some("0"), None, None, "Ducts/DuctSurfaceArea"),
            (
                "zero fraction",
                None,
                Some("0"),
                None,
                "Ducts/FractionDuctArea",
            ),
            (
                "zero multiplier",
                Some("50"),
                None,
                Some("0"),
                "Ducts/extension/DuctSurfaceAreaMultiplier",
            ),
        ];
        for (label, area, fraction, multiplier, expected_path) in cases {
            let dist = distribution_with(
                &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
                &[duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    area,
                    fraction,
                    multiplier,
                )],
            );
            let err =
                parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist])).expect_err(label);
            match err {
                HpxmlError::InvalidField {
                    path, system_id, ..
                } => {
                    assert_eq!(path, expected_path, "{label}");
                    assert_eq!(system_id, "DuctA", "{label}");
                }
                other => panic!("{label}: expected InvalidField, got {other:?}"),
            }
        }
    }

    /// An effective area that overflows finite range fails closed instead of
    /// storing `inf`, including a single-duct configuration.
    #[test]
    fn duct_apportionment_rejects_effective_area_overflow() {
        let dist = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[duct_with(
                "DuctA",
                "supply",
                "attic - unvented",
                Some("1e308"),
                None,
                Some("2"),
            )],
        );
        let err = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect_err("effective-area overflow must fail closed");
        assert_error_variant(err, "InvalidField", "effective area overflow");
    }

    /// Finite individual weights whose sum overflows finite range fail closed
    /// instead of producing zero shares from an infinite denominator.
    #[test]
    fn duct_apportionment_rejects_total_weight_overflow() {
        let cases = [
            ("effective areas", Some("1e308"), None, None),
            (
                "fraction multiplier weights",
                None,
                Some("1.0"),
                Some("1e308"),
            ),
        ];
        for (label, area, fraction, multiplier) in cases {
            let dist = distribution_with(
                &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
                &[
                    duct_with(
                        "DuctA",
                        "supply",
                        "attic - unvented",
                        area,
                        fraction,
                        multiplier,
                    ),
                    duct_with(
                        "DuctB",
                        "supply",
                        "attic - unvented",
                        area,
                        fraction,
                        multiplier,
                    ),
                ],
            );
            let err =
                parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist])).expect_err(label);
            assert_error_variant(err, "InvalidField", label);
        }
    }

    /// A uniform `FractionDuctArea` pool apportions by `fraction * multiplier`
    /// without synthesizing a conductive `surface_area_m2`.
    #[test]
    fn duct_apportionment_fraction_only_pool_uses_fraction_times_multiplier() {
        let plain = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.75"),
                    None,
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.25"),
                    None,
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&plain]))
            .expect("the parse must succeed");
        let a = duct_by_id(&building, "DuctA");
        let b = duct_by_id(&building, "DuctB");
        assert_close(a.leakage_cfm25.unwrap(), 75.0);
        assert_close(b.leakage_cfm25.unwrap(), 25.0);
        assert_eq!(a.surface_area_m2, None, "no conductive area is synthesized");
        assert_eq!(b.surface_area_m2, None, "no conductive area is synthesized");

        let weighted = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.5"),
                    Some("2.0"),
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.5"),
                    Some("1.0"),
                ),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&weighted]))
            .expect("the parse must succeed");
        assert_close(
            duct_by_id(&building, "DuctA").leakage_cfm25.unwrap(),
            100.0 * (1.0 / 1.5),
        );
        assert_close(
            duct_by_id(&building, "DuctB").leakage_cfm25.unwrap(),
            100.0 * (0.5 / 1.5),
        );
    }

    /// A mixed explicit-area plus fraction-only pool fails closed: an explicit
    /// area is never replaced by a rounded `FractionDuctArea`.
    #[test]
    fn duct_apportionment_rejects_mixed_area_and_fraction_basis() {
        let area_only = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    Some("60"),
                    None,
                    None,
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.4"),
                    None,
                ),
            ],
        );
        assert_error_variant(
            parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&area_only]))
                .expect_err("area-only plus fraction-only"),
            "MissingField",
            "area-only plus fraction-only",
        );

        let area_and_fraction = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    Some("120"),
                    Some("0.5"),
                    None,
                ),
                duct_with(
                    "DuctB",
                    "supply",
                    "attic - unvented",
                    None,
                    Some("0.5"),
                    None,
                ),
            ],
        );
        assert_error_variant(
            parse_building(&duct_system_document(
                ATTIC_ENCLOSURE,
                &[&area_and_fraction],
            ))
            .expect_err("area+fraction plus fraction-only"),
            "MissingField",
            "area+fraction plus fraction-only",
        );
    }

    /// Two or more ducts with positive leakage and no area or fraction basis
    /// fail closed, as does a basis whose weights sum to zero.
    #[test]
    fn duct_apportionment_missing_or_zero_basis_fails_closed() {
        let no_basis = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with("DuctA", "supply", "attic - unvented", None, None, None),
                duct_with("DuctB", "supply", "attic - unvented", None, None, None),
            ],
        );
        assert_error_variant(
            parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&no_basis]))
                .expect_err("no basis"),
            "MissingField",
            "two ducts with no area or fraction",
        );

        let zero_total = distribution_with(
            &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with("DuctA", "supply", "attic - unvented", Some("0"), None, None),
                duct_with("DuctB", "supply", "attic - unvented", Some("0"), None, None),
            ],
        );
        let xml = duct_system_document(ATTIC_ENCLOSURE, &[&zero_total]).replacen(
            "<HVACDistribution>",
            "<HVACDistribution><SystemIdentifier id=\"AtticDistribution\"/>",
            1,
        );
        let err = parse_building(&xml).expect_err("zero total weight");
        match err {
            HpxmlError::InvalidField {
                path, system_id, ..
            } => {
                assert_eq!(path, "AirDistribution");
                assert_eq!(system_id, "AtticDistribution");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// An explicit zero measurement is assigned verbatim to every participant
    /// across two or more ducts, including zero-area ducts, with no division
    /// or geometry requirement.
    #[test]
    fn duct_apportionment_explicit_zero_leakage_preserves_presence() {
        for (units, value, cfm25_units) in [("Percent", "0.0", false), ("CFM25", "0", true)] {
            let dist = distribution_with(
                &[measurement("Leak", "supply", &to_outside(units, value))],
                &[
                    duct_with("DuctA", "supply", "attic - unvented", Some("0"), None, None),
                    duct_with("DuctB", "supply", "attic - unvented", None, None, None),
                ],
            );
            let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
                .unwrap_or_else(|err| panic!("{units}: {err:?}"));
            let a = duct_by_id(&building, "DuctA");
            let b = duct_by_id(&building, "DuctB");
            if cfm25_units {
                assert_eq!(a.leakage_cfm25, Some(0.0), "{units}");
                assert_eq!(b.leakage_cfm25, Some(0.0), "{units}");
                assert_eq!(a.leakage_fraction, None, "{units}");
            } else {
                assert_eq!(a.leakage_fraction, Some(0.0), "{units}");
                assert_eq!(b.leakage_fraction, Some(0.0), "{units}");
                assert_eq!(a.leakage_cfm25, None, "{units}");
            }
        }
    }

    /// A single duct with positive leakage and no geometry keeps the raw
    /// measurement verbatim.
    #[test]
    fn duct_apportionment_single_duct_without_geometry_keeps_measurement() {
        let dist = distribution_with(
            &[measurement(
                "Leak",
                "supply",
                &to_outside("Percent", "0.10"),
            )],
            &[duct_with(
                "DuctA",
                "supply",
                "attic - unvented",
                None,
                None,
                None,
            )],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
            .expect("the parse must succeed");
        let a = duct_by_id(&building, "DuctA");
        assert_eq!(a.leakage_fraction, Some(0.10));
        assert_eq!(a.surface_area_m2, None);
    }

    /// Out-of-range geometry fails closed with a typed error.
    #[test]
    fn duct_apportionment_rejects_invalid_geometry() {
        let cases = [
            ("negative area", Some("-1"), None, None, "InvalidField"),
            (
                "out-of-range fraction",
                None,
                Some("1.5"),
                None,
                "InvalidField",
            ),
            (
                "negative fraction",
                None,
                Some("-0.1"),
                None,
                "InvalidField",
            ),
            (
                "negative multiplier",
                Some("50"),
                None,
                Some("-1"),
                "InvalidField",
            ),
            (
                "non-finite multiplier",
                Some("50"),
                None,
                Some("inf"),
                "Parse",
            ),
        ];
        for (label, area, fraction, multiplier, expected) in cases {
            let dist = distribution_with(
                &[measurement("Leak", "supply", &to_outside("CFM25", "100"))],
                &[duct_with(
                    "DuctA",
                    "supply",
                    "attic - unvented",
                    area,
                    fraction,
                    multiplier,
                )],
            );
            assert_error_variant(
                parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist])).expect_err(label),
                expected,
                label,
            );
        }
    }

    /// Geometry is validated even when no leakage needs apportionment and the
    /// child will later be warned and skipped as nonthermal or unlocated.
    #[test]
    fn duct_apportionment_validates_geometry_before_pool_selection() {
        for (label, location) in [("nonthermal", "outside"), ("omitted", "")] {
            let duct = if location.is_empty() {
                "<Ducts><SystemIdentifier id=\"DuctA\"/><DuctType>supply</DuctType>\
                 <DuctSurfaceArea units=\"m2\">-1</DuctSurfaceArea></Ducts>"
                    .to_string()
            } else {
                duct_with("DuctA", "supply", location, Some("-1"), None, None)
            };
            let dist = distribution_with(&[], &[duct]);
            let err =
                parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist])).expect_err(label);
            assert_error_variant(err, "InvalidField", label);
        }
    }

    /// When both sides have an invalid basis, normalized return is reported
    /// before supply regardless of their child document order.
    #[test]
    fn duct_apportionment_multi_side_errors_are_order_independent() {
        let measurements = [
            measurement("SupplyLeak", "supply", &to_outside("CFM25", "100")),
            measurement("ReturnLeak", "return", &to_outside("CFM25", "50")),
        ];
        let supply_a = duct_with("SupplyA", "supply", "attic - unvented", None, None, None);
        let supply_b = duct_with("SupplyB", "supply", "attic - unvented", None, None, None);
        let return_a = duct_with("ReturnA", "return", "attic - unvented", None, None, None);
        let return_b = duct_with("ReturnB", "return", "attic - unvented", None, None, None);
        for ducts in [
            vec![
                supply_a.clone(),
                supply_b.clone(),
                return_a.clone(),
                return_b.clone(),
            ],
            vec![return_a, supply_a, return_b, supply_b],
        ] {
            let dist = distribution_with(&measurements, &ducts);
            let err = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&dist]))
                .expect_err("both sides lack an apportionment basis");
            match err {
                HpxmlError::MissingField {
                    path, system_id, ..
                } => {
                    assert_eq!(path, "Ducts/FractionDuctArea");
                    assert_eq!(system_id, "ReturnA");
                }
                other => panic!("expected MissingField, got {other:?}"),
            }
        }
    }

    /// Two `<AirDistribution>` systems apportion independently and sum
    /// additively across systems.
    #[test]
    fn duct_apportionment_distributions_are_independent() {
        let first = distribution_with(
            &[measurement("LeakA", "supply", &to_outside("CFM25", "100"))],
            &[
                duct_with("A1", "supply", "attic - unvented", Some("60"), None, None),
                duct_with("A2", "supply", "attic - unvented", Some("40"), None, None),
            ],
        );
        let second = distribution_with(
            &[measurement("LeakB", "supply", &to_outside("CFM25", "50"))],
            &[
                duct_with("B1", "supply", "attic - unvented", Some("10"), None, None),
                duct_with("B2", "supply", "attic - unvented", Some("10"), None, None),
            ],
        );
        let building = parse_building(&duct_system_document(ATTIC_ENCLOSURE, &[&first, &second]))
            .expect("both distributions must parse");
        assert_close(duct_by_id(&building, "A1").leakage_cfm25.unwrap(), 60.0);
        assert_close(duct_by_id(&building, "A2").leakage_cfm25.unwrap(), 40.0);
        assert_close(duct_by_id(&building, "B1").leakage_cfm25.unwrap(), 25.0);
        assert_close(duct_by_id(&building, "B2").leakage_cfm25.unwrap(), 25.0);
        let (_, cfm25) = total_leakage(&building, DuctType::Supply);
        assert_close(cfm25, 150.0);
    }

    /// A garage with a declared floor area, no slab and no foundation walls
    /// takes OS-HPXML's 8 ft garage height (geometry.rb
    /// `calculate_zone_height`); there is no roof augmentation (OS-HPXML
    /// sizes the garage by its slab and walls only).
    #[test]
    fn garage_without_slab_or_walls_takes_the_assumed_height() {
        use super::parse_building;
        use hares_physics::units as conv;
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Attics>
          <Attic>
            <SystemIdentifier id="Attic1"/>
            <AtticType><Attic><Vented>false</Vented></Attic></AtticType>
            <AttachedToRoof idref="Roof1"/>
          </Attic>
        </Attics>
        <Garages>
          <Garage>
            <SystemIdentifier id="Garage1"/>
            <FloorArea units="ft2">600</FloorArea>
          </Garage>
        </Garages>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>
            <Area>1500</Area>
            <Pitch>6.0</Pitch>
          </Roof>
        </Roofs>
        <Walls>
          <Wall>
            <SystemIdentifier id="GarageExtWallA"/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>garage</InteriorAdjacentTo>
            <Area>240</Area>
            <Azimuth>0</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="GarageExtWallB"/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>garage</InteriorAdjacentTo>
            <Area>200</Area>
            <Azimuth>90</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="AttachedWall"/>
            <ExteriorAdjacentTo>garage</ExteriorAdjacentTo>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <Area>180</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("garage HPXML should parse");
        let garage_zone = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Garage)
            .expect("must have garage zone");

        let volume = garage_zone
            .volume_m3
            .expect("garage zone must have a computed volume");
        let expected = conv::area_ft2_to_m2(600.0) * conv::length_ft_to_m(8.0);
        assert!(
            (volume - expected).abs() < 1e-9,
            "garage volume {volume}, expected {expected}"
        );
        assert_eq!(garage_zone.height_m, Some(conv::length_ft_to_m(8.0)));
        assert!(
            !building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("'garage'")),
            "a garage's height has no HPXML input, so 8 ft is the model, not a \
             substitution to warn about; got {:?}",
            building.parse_warnings
        );
    }

    // ── Roof Pitch tests ─────────────────────────────────────────────────

    #[test]
    fn roof_missing_pitch_defaults_to_4_12_not_zero() {
        // A Roof element without <Pitch> defaults to 4:12 pitch (~18.4°)
        // rather than 0° (flat). This prevents misclassification of sloped
        // roofs as flat roofs when Pitch data is absent from the HPXML input.
        // HPXML v4.0: Roof/Pitch is optional (0..1 per hpxml-elements.md).
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">100</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">800</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Roof>
        </Roofs>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("HPXML with roof missing Pitch should parse");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("must have a Roof boundary");
        let expected = (4.0_f64 / 12.0).atan().to_degrees();
        let tilt = roof.tilt_deg.expect("roof must have tilt_deg");
        assert!(
            (tilt - expected).abs() < 0.01,
            "Roof without <Pitch> must default to 4:12 tilt (~{expected}°), got {tilt}"
        );
    }

    #[test]
    fn roof_with_explicit_pitch_produces_correct_tilt() {
        // A Roof element with <Pitch>6</Pitch> produces tilt = atan(6/12) ≈ 26.565°.
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">100</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">800</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("HPXML with pitched roof should parse");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("must have a Roof boundary");
        let expected_tilt = (6.0_f64 / 12.0).atan().to_degrees();
        assert!(
            (roof.tilt_deg.unwrap() - expected_tilt).abs() < 1e-6,
            "Roof with Pitch=6 must produce tilt={expected_tilt}°, got {:?}",
            roof.tilt_deg
        );
    }

    #[test]
    fn pitched_roof_produces_attic_volume() {
        // Regression: pitched-roof HPXML with explicit <Pitch> must produce
        // non-zero attic volume (not zero from absent-pitch default).
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">600</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
        <Walls>
          <Wall>
            <SystemIdentifier id="W1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>0</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="W2"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>
        <Floors>
          <Floor>
            <SystemIdentifier id="AtticFloor"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Floor>
        </Floors>
        <Attics>
          <Attic>
            <AtticType><Attic><Vented>true</Vented></Attic></AtticType>
          </Attic>
        </Attics>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("HPXML with pitched roof should parse");
        let attic_zone = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Attic)
            .expect("must have an Attic zone");
        assert!(
            attic_zone.volume_m3.is_some(),
            "Attic zone must have volume when pitched roof is specified"
        );
        assert!(
            attic_zone.volume_m3.unwrap() > 0.0,
            "Attic volume must be positive for a pitched roof"
        );
    }

    #[test]
    fn roof_missing_pitch_defaults_to_4_12_tilt() {
        // When <Pitch> is absent, the boundary should default to 4:12 pitch
        // (~18.4°), not 0° (flat). SAMPLE_XML has a <Roof> without <Pitch>.
        let building = parse_building(SAMPLE_XML).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof expected");
        let tilt = roof.tilt_deg.expect("roof must have tilt_deg");
        let expected = (4.0_f64 / 12.0).atan().to_degrees();
        assert!(
            (tilt - expected).abs() < 0.01,
            "roof without <Pitch> should default to 4:12 tilt (~{expected}°), got {tilt}"
        );
    }

    #[test]
    fn roof_with_explicit_pitch_uses_provided_value() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">600</Area>
            <Pitch>6</Pitch>
          </Roof>
        </Roofs>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof expected");
        let tilt = roof.tilt_deg.expect("roof must have tilt_deg");
        let expected = (6.0_f64 / 12.0).atan().to_degrees(); // ~26.6°
        assert!(
            (tilt - expected).abs() < 0.01,
            "roof with Pitch=6 should have 6:12 tilt (~{expected}°), got {tilt}"
        );
    }

    #[test]
    fn roof_missing_pitch_gets_geometric_inference_with_gable_walls() {
        // When <Pitch> is absent and gable end walls + attic floor exist,
        // tilt should be inferred from geometry rather than the 4:12 default.
        // Attic floor = 500 ft² ≈ 46.45 m², gable walls 100 ft² each ≈ 9.29 m².
        // tan(tilt) = 4 * gable_area / floor_area = 4 * 9.29 / 46.45 ≈ 0.80
        // tilt ≈ atan(0.80) ≈ 38.7°
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="R1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">600</Area>
          </Roof>
        </Roofs>
        <Walls>
          <Wall>
            <SystemIdentifier id="W1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>0</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="W2"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>
        <Floors>
          <Floor>
            <SystemIdentifier id="AtticFloor"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Floor>
        </Floors>
        <Attics>
          <Attic>
            <AtticType><Attic><Vented>true</Vented></Attic></AtticType>
          </Attic>
        </Attics>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
        let building = parse_building(xml).expect("parse should succeed");
        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof)
            .expect("roof expected");
        let tilt = roof.tilt_deg.expect("roof must have tilt_deg");
        // The gable inference should produce a tilt > the 4:12 default (~18.4°)
        // since gable_area / floor_area ratio suggests a steeper roof.
        let default_4_12 = (4.0_f64 / 12.0).atan().to_degrees();
        assert!(
            tilt > default_4_12 + 1.0,
            "geometric inference should produce tilt > {default_4_12}° (4:12 default), got {tilt}"
        );
        // tan(tilt) = 4 * 9.2903 / 46.4515 ≈ 0.80, tilt ≈ 38.7°
        let expected_approx = 38.7;
        assert!(
            (tilt - expected_approx).abs() < 2.0,
            "geometric inference should produce tilt ~{expected_approx}°, got {tilt}"
        );
    }

    #[test]
    fn missing_floors_above_grade_is_a_parse_error() {
        let xml = SAMPLE_XML.replace(
            "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
            "",
        );
        let err = parse_building(&xml).expect_err("expected missing-field failure");
        let msg = err.to_string();
        assert!(
            msg.contains("NumberofConditionedFloorsAboveGrade"),
            "error must name the element, got: {msg}"
        );
        assert!(
            msg.contains("no silent default permitted"),
            "error must state the strictness rule, got: {msg}"
        );
    }

    #[test]
    fn floors_above_grade_accepts_positive_fractional_storeys() {
        for value in ["1.0", "1.5", "2.0", "2.5"] {
            let xml = SAMPLE_XML.replace(
                "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
                &format!(
                    "<NumberofConditionedFloorsAboveGrade>{value}</NumberofConditionedFloorsAboveGrade>"
                ),
            );
            let building = parse_building(&xml)
                .unwrap_or_else(|err| panic!("{value} storeys must parse: {err}"));
            let expected: f64 = value.parse().expect("the loop's own literal");
            assert!(
                (building.floors_above_grade - expected).abs() < 1e-9,
                "floors_above_grade should be {expected}, got {}",
                building.floors_above_grade
            );
        }
    }

    #[test]
    fn non_positive_floors_above_grade_is_a_parse_error() {
        for value in ["0", "0.0", "-1", "-2.5"] {
            let xml = SAMPLE_XML.replace(
                "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
                &format!(
                    "<NumberofConditionedFloorsAboveGrade>{value}</NumberofConditionedFloorsAboveGrade>"
                ),
            );
            let err =
                parse_building(&xml).expect_err("a non-positive storey count must fail the parse");
            let msg = err.to_string();
            // The typed error reports the parsed value, so match its Display.
            let reported = value
                .parse::<f64>()
                .expect("the loop's own literal")
                .to_string();
            assert!(
                msg.contains("NumberofConditionedFloorsAboveGrade") && msg.contains(&reported),
                "error must name the element and the value, got: {msg}"
            );
            assert!(
                msg.contains("must be positive"),
                "error must state the constraint, got: {msg}"
            );
        }
    }

    #[test]
    fn non_finite_floors_above_grade_is_a_parse_error() {
        for value in ["nan", "inf", "-inf"] {
            let xml = SAMPLE_XML.replace(
                "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
                &format!(
                    "<NumberofConditionedFloorsAboveGrade>{value}</NumberofConditionedFloorsAboveGrade>"
                ),
            );
            let err =
                parse_building(&xml).expect_err("a non-finite storey count must fail the parse");
            let msg = err.to_string();
            assert!(
                msg.contains("NumberofConditionedFloorsAboveGrade") && msg.contains(value),
                "error must name the element and the value, got: {msg}"
            );
        }
    }

    #[test]
    fn floors_above_grade_exceeding_total_conditioned_floors_is_a_parse_error() {
        let with_total = |above_grade: &str, total: &str| {
            SAMPLE_XML.replace(
                "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
                &format!(
                    "<NumberofConditionedFloors>{total}</NumberofConditionedFloors>\
                     <NumberofConditionedFloorsAboveGrade>{above_grade}</NumberofConditionedFloorsAboveGrade>"
                ),
            )
        };
        let xml = with_total("2.5", "2");
        let err = parse_building(&xml)
            .expect_err("above-grade storeys past the total must fail the parse");
        let msg = err.to_string();
        assert!(
            msg.contains("NumberofConditionedFloorsAboveGrade")
                && msg.contains("NumberofConditionedFloors")
                && msg.contains("2.5"),
            "error must name both elements and the value, got: {msg}"
        );
        // Equal counts stay valid: a single-storey home declares 1 of 1.
        let xml = with_total("1", "1");
        parse_building(&xml).expect("above-grade equal to total must parse");
    }

    #[test]
    fn excessive_floors_above_grade_is_a_parse_error() {
        // The storey count drives per-storey AFN aperture expansion, so an
        // implausible value must fail closed at the input boundary rather than
        // expand into an unbounded number of apertures.
        for value in ["11", "12.5", "1000000"] {
            let xml = SAMPLE_XML.replace(
                "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
                &format!(
                    "<NumberofConditionedFloorsAboveGrade>{value}</NumberofConditionedFloorsAboveGrade>"
                ),
            );
            let err =
                parse_building(&xml).expect_err("an implausible storey count must fail the parse");
            let msg = err.to_string();
            assert!(
                msg.contains("NumberofConditionedFloorsAboveGrade") && msg.contains(value),
                "error must name the element and the value, got: {msg}"
            );
            assert!(
                msg.contains("must not exceed"),
                "error must state the constraint, got: {msg}"
            );
        }
        // The cap is inclusive: ten conditioned storeys still parse.
        let xml = SAMPLE_XML.replace(
            "<NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>",
            "<NumberofConditionedFloorsAboveGrade>10</NumberofConditionedFloorsAboveGrade>",
        );
        parse_building(&xml).expect("ten storeys is within the cap");
    }

    #[test]
    fn unknown_shielding_or_site_type_is_a_parse_error() {
        let shielding = SAMPLE_XML.replace(
            "<ShieldingofHome>normal</ShieldingofHome>",
            "<ShieldingofHome>windy</ShieldingofHome>",
        );
        let err = parse_building(&shielding).expect_err("expected parse failure");
        let msg = err.to_string();
        assert!(
            msg.contains("ShieldingofHome") && msg.contains("windy"),
            "error must name the element and the value, got: {msg}"
        );
        assert!(
            msg.contains("normal") && msg.contains("exposed") && msg.contains("well-shielded"),
            "error must name the allowed values, got: {msg}"
        );

        let site_type = SAMPLE_XML.replace(
            "<SiteType>suburban</SiteType>",
            "<SiteType>coastal</SiteType>",
        );
        let err = parse_building(&site_type).expect_err("expected parse failure");
        let msg = err.to_string();
        assert!(
            msg.contains("SiteType") && msg.contains("coastal"),
            "error must name the element and the value, got: {msg}"
        );
        assert!(
            msg.contains("rural") && msg.contains("suburban") && msg.contains("urban"),
            "error must name the allowed values, got: {msg}"
        );
    }

    #[test]
    fn xsd_boolean_accepts_one_and_zero() {
        let with_flue = |v: &str| {
            SAMPLE_XML.replacen(
                "        </AirInfiltrationMeasurement>",
                &format!(
                    "          <extension><HasFlueOrChimneyInConditionedSpace>{v}</HasFlueOrChimneyInConditionedSpace></extension>\n        </AirInfiltrationMeasurement>"
                ),
                1,
            )
        };

        let building = parse_building(&with_flue("1")).expect("parse should succeed");
        assert_eq!(
            building.has_flue_or_chimney,
            Some(true),
            "xsd:boolean 1 is true"
        );
        let building = parse_building(&with_flue("0")).expect("parse should succeed");
        assert_eq!(
            building.has_flue_or_chimney,
            Some(false),
            "xsd:boolean 0 is false"
        );

        let err = parse_building(&with_flue("yes")).expect_err("yes is outside the lexical space");
        let msg = err.to_string();
        assert!(
            msg.contains("HasFlueOrChimneyInConditionedSpace") && msg.contains("yes"),
            "error must name the element and the value, got: {msg}"
        );
    }

    #[test]
    fn legacy_flue_element_names_its_replacement() {
        let xml = SAMPLE_XML.replacen(
            "        </AirInfiltrationMeasurement>",
            "          <extension><HasFlueOrChimney>false</HasFlueOrChimney></extension>\n        </AirInfiltrationMeasurement>",
            1,
        );
        let err = parse_building(&xml).expect_err("the deprecated element must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("HasFlueOrChimneyInConditionedSpace"),
            "error must name the current element, got: {msg}"
        );
    }

    fn parse_sample_with(from: &str, to: &str) -> Result<super::Building, HpxmlError> {
        assert!(SAMPLE_XML.contains(from), "SAMPLE_XML lacks {from}");
        parse_building(&SAMPLE_XML.replace(from, to))
    }

    fn zone_vented(building: &super::Building, zone_type: ZoneType) -> bool {
        building
            .zones
            .iter()
            .find(|z| zone_matches_legacy_type(z, &zone_type))
            .expect("zone")
            .vented
    }

    const EMPTY_FOUNDATION: &str = "<Foundation>\n            <FloorArea units=\"ft2\">800</FloorArea>\n          </Foundation>";
    const EMPTY_ATTIC: &str =
        "<Attic>\n            <FloorArea units=\"ft2\">500</FloorArea>\n          </Attic>";
    const BARE_SLAB: &str = "<Area units=\"ft2\">80</Area>\n          </Slab>";
    const BARE_ROOF: &str = "<Area units=\"ft2\">120</Area>\n          </Roof>";

    #[test]
    fn flue_or_chimney_is_an_xs_boolean() {
        assert_reads_xs_boolean("extension/HasFlueOrChimneyInConditionedSpace", |v| {
            parse_sample_with(
                "<Enclosure>",
                &format!(
                    "<extension><HasFlueOrChimneyInConditionedSpace>{v}\
                     </HasFlueOrChimneyInConditionedSpace></extension><Enclosure>"
                ),
            )
            .map(|b| b.has_flue_or_chimney)
        });
    }

    #[test]
    fn basement_conditioned_is_an_xs_boolean() {
        assert_reads_xs_boolean("Basement/Conditioned", |v| {
            parse_sample_with(
                EMPTY_FOUNDATION,
                &format!(
                    "<Foundation><FoundationType><Basement><Conditioned>{v}</Conditioned>\
                     </Basement></FoundationType><FloorArea units=\"ft2\">800</FloorArea></Foundation>"
                ),
            )
            .map(|b| b.foundation_name)
        });
    }

    #[test]
    fn radiant_barrier_is_an_xs_boolean() {
        assert_reads_xs_boolean("RadiantBarrier", |v| {
            parse_sample_with(
                BARE_ROOF,
                &format!(
                    "<Area units=\"ft2\">120</Area><RadiantBarrier>{v}</RadiantBarrier></Roof>"
                ),
            )
            .map(|b| {
                b.boundaries
                    .iter()
                    .find(|r| r.boundary_type == BoundaryType::Roof)
                    .expect("roof")
                    .has_radiant_barrier
            })
        });
    }

    #[test]
    fn slab_spans_entire_slab_is_an_xs_boolean() {
        assert_reads_xs_boolean("UnderSlabInsulation/Layer/InsulationSpansEntireSlab", |v| {
            parse_sample_with(
                BARE_SLAB,
                &format!(
                    "<Area units=\"ft2\">80</Area><UnderSlabInsulation><Layer>\
                     <NominalRValue>10</NominalRValue>\
                     <InsulationSpansEntireSlab>{v}</InsulationSpansEntireSlab>\
                     </Layer></UnderSlabInsulation></Slab>"
                ),
            )
            .map(|b| {
                b.boundaries
                    .iter()
                    .find(|s| s.boundary_type == BoundaryType::Slab)
                    .expect("slab")
                    .insulation_details
                    .clone()
            })
        });
    }

    #[test]
    fn attic_vented_is_an_xs_boolean() {
        assert_reads_xs_boolean("Attic/AtticType/Attic/Vented", |v| {
            parse_sample_with(
                EMPTY_ATTIC,
                &format!(
                    "<Attic><AtticType><Attic><Vented>{v}</Vented></Attic></AtticType>\
                     <FloorArea units=\"ft2\">500</FloorArea></Attic>"
                ),
            )
            .map(|b| zone_vented(&b, ZoneType::Attic))
        });
    }

    #[test]
    fn attic_conditioned_is_an_xs_boolean() {
        assert_reads_xs_boolean("Attic/AtticType/Attic/Conditioned", |v| {
            let xml = zones_only_groups_xml(
                &format!(
                    "<Attics><Attic><SystemIdentifier id='Attic1'/>\
                     <AtticType><Attic><Conditioned>{v}</Conditioned></Attic></AtticType>\
                     <FloorArea units='m2'>20</FloorArea></Attic></Attics>"
                ),
                SLAB_ON_GRADE_FOUNDATION,
            );
            parse_building(&xml).map(|b| b.zones.iter().any(|z| z.kind == SpaceKind::Attic))
        });
    }

    #[test]
    fn garage_conditioned_is_an_xs_boolean() {
        assert_reads_xs_boolean("Garage/GarageType/Conditioned", |v| {
            let xml = zones_only_groups_xml(
                &format!(
                    "<Garages><Garage><SystemIdentifier id='Garage1'/>\
                     <GarageType><Conditioned>{v}</Conditioned></GarageType>\
                     <FloorArea units='m2'>30</FloorArea></Garage></Garages>"
                ),
                SLAB_ON_GRADE_FOUNDATION,
            );
            parse_building(&xml).map(|b| (b.models_garage(), b.conditioned_garage_merged))
        });
    }

    #[test]
    fn foundation_vented_is_an_xs_boolean() {
        assert_reads_xs_boolean("Foundation/FoundationType/Vented", |v| {
            parse_sample_with(
                EMPTY_FOUNDATION,
                &format!(
                    "<Foundation><FoundationType><Crawlspace><Vented>{v}</Vented></Crawlspace>\
                     </FoundationType><FloorArea units=\"ft2\">800</FloorArea></Foundation>"
                ),
            )
            .map(|b| zone_vented(&b, ZoneType::Foundation))
        });
    }

    // -------------------------------------------------------------------
    // HPXML DuctLocation classification and zone routing.
    //
    // Every HPXML XSD `DuctLocation_simple` value classifies through one
    // exact-match helper; a value the schema does not enumerate, an empty
    // value, or a modeled zone the building does not declare fails the
    // parse rather than silently dropping the duct. A valid nonthermal
    // location and an omitted location warn and exclude the duct.
    // -------------------------------------------------------------------

    /// A minimal parseable HPXML whose `<Enclosure>` body is `enclosure` and
    /// whose single supply `<Ducts>` carries `location_element` (the raw
    /// `<DuctLocation>`/`<Location>` markup, or nothing for an omitted
    /// location).
    fn duct_location_document(enclosure: &str, location_element: &str) -> String {
        format!(
            r#"<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1000</ConditionedFloorArea>
          <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>{enclosure}</Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakSupply"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.10</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="Duct1"/>
                  <DuctType>supply</DuctType>
                  <DuctSurfaceArea units="ft2">50</DuctSurfaceArea>
                  {location_element}
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    const ATTIC_ENCLOSURE: &str =
        "<Attics><Attic><FloorArea units=\"ft2\">500</FloorArea></Attic></Attics>";
    const GARAGE_ENCLOSURE: &str =
        "<Garages><Garage><FloorArea units=\"ft2\">400</FloorArea></Garage></Garages>";
    const FOUNDATION_ENCLOSURE: &str = "<Foundations><Foundation><FloorArea units=\"ft2\">800</FloorArea></Foundation></Foundations>";

    fn zone_of(building: &super::Building, zone_type: ZoneType) -> &super::Zone {
        building
            .zones
            .iter()
            .find(|zone| zone_matches_legacy_type(zone, &zone_type))
            .unwrap_or_else(|| panic!("no {zone_type:?} zone"))
    }

    fn duct_warnings(building: &super::Building) -> Vec<&str> {
        building
            .parse_warnings
            .iter()
            .filter(|warning| warning.message.starts_with("duct '"))
            .map(|warning| warning.message.as_str())
            .collect()
    }

    fn assert_invalid_duct_location(err: HpxmlError, value: &str, reason: &str) {
        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                reason: actual_reason,
            } => {
                assert_eq!(path, "Ducts/DuctLocation");
                assert_eq!(system_kind, "Ducts");
                assert_eq!(system_id, "Duct1");
                assert_eq!(value_received, value);
                assert_eq!(actual_reason, reason);
            }
            other => panic!("expected InvalidField for '{value}', got {other:?}"),
        }
    }

    #[test]
    fn all_29_hpxml_duct_locations_classify_exactly() {
        use super::{classify_duct_location, is_modelled_thermal_zone};

        // (labels, loss class, zone type, is a modeled thermal zone)
        let groups: [(&[&str], DuctLocation, ZoneType, bool); 11] = [
            (
                &[
                    "conditioned space",
                    "living space",
                    "basement - conditioned",
                    "crawlspace - conditioned",
                    "attic - conditioned",
                    "garage - conditioned",
                ],
                DuctLocation::InsideConditionedSpace,
                ZoneType::Conditioned,
                true,
            ),
            (
                &[
                    "attic",
                    "attic - unconditioned",
                    "attic - unvented",
                    "attic - vented",
                ],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Attic,
                true,
            ),
            (
                &["garage", "garage - unconditioned"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Garage,
                true,
            ),
            (
                &[
                    "basement",
                    "basement - unconditioned",
                    "crawlspace",
                    "crawlspace - unconditioned",
                    "crawlspace - unvented",
                    "crawlspace - vented",
                ],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Foundation,
                true,
            ),
            (
                &["outside", "roof deck"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Outdoor,
                false,
            ),
            (
                &["under slab"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Ground,
                false,
            ),
            (
                &[
                    "other heated space",
                    "other housing unit",
                    "other multifamily buffer space",
                    "other non-freezing space",
                ],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Adjacent,
                false,
            ),
            (
                &["exterior wall"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Other("exterior wall".to_string()),
                false,
            ),
            (
                &["manufactured home belly"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Other("manufactured home belly".to_string()),
                false,
            ),
            (
                &["interstitial space"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Other("interstitial space".to_string()),
                false,
            ),
            (
                &["unconditioned space"],
                DuctLocation::OutsideConditionedSpace,
                ZoneType::Other("unconditioned space".to_string()),
                false,
            ),
        ];

        let mut count = 0;
        for (labels, location, zone_type, modelled) in groups {
            for &text in labels {
                count += 1;
                let classified = classify_duct_location(text)
                    .unwrap_or_else(|| panic!("'{text}' must classify"));
                assert_eq!(classified.location, location, "'{text}' location");
                assert_eq!(classified.zone_type, zone_type, "'{text}' zone type");
                assert_eq!(
                    is_modelled_thermal_zone(&classified.zone_type),
                    modelled,
                    "'{text}' modelled"
                );
            }
        }
        assert_eq!(
            count, 29,
            "the HPXML DuctLocation_simple enumeration has 29 values"
        );
    }

    #[test]
    fn duct_location_classification_normalizes_trim_and_case() {
        use super::classify_duct_location;
        for (text, zone_type) in [
            ("  ATTIC - VENTED  ", ZoneType::Attic),
            ("Living Space", ZoneType::Conditioned),
            ("\tBasement - Unconditioned\n", ZoneType::Foundation),
            ("Under Slab", ZoneType::Ground),
        ] {
            let classified =
                classify_duct_location(text).unwrap_or_else(|| panic!("'{text}' must classify"));
            assert_eq!(classified.zone_type, zone_type, "'{text}'");
        }
    }

    #[test]
    fn unrecognized_or_empty_duct_locations_fail_closed() {
        for value in [
            "",
            "   ",
            "not conditioned",
            "unknown_space",
            "attic vented",
        ] {
            let err = parse_building(&duct_location_document(
                "",
                &format!("<DuctLocation>{value}</DuctLocation>"),
            ))
            .expect_err("the parse must fail closed");
            assert_invalid_duct_location(
                err,
                value.trim(),
                "unrecognized HPXML DuctLocation value",
            );
        }
    }

    #[test]
    fn duct_targeting_an_undeclared_zone_fails_closed() {
        for (location, key) in [
            ("attic - unconditioned", "attic"),
            ("basement - unconditioned", "foundation"),
            ("garage - unconditioned", "garage"),
        ] {
            let err = parse_building(&duct_location_document(
                "",
                &format!("<DuctLocation>{location}</DuctLocation>"),
            ))
            .expect_err("the parse must fail closed");
            assert_invalid_duct_location(
                err,
                location,
                &format!("the building models no '{key}' thermal zone for this duct location"),
            );
        }
    }

    #[test]
    fn unconditioned_basement_duct_on_slab_on_grade_fails_closed() {
        let enclosure = "<Foundations><Foundation><FoundationType><SlabOnGrade/></FoundationType>\
             <FloorArea units=\"ft2\">800</FloorArea></Foundation></Foundations>";
        let err = parse_building(&duct_location_document(
            enclosure,
            "<DuctLocation>basement - unconditioned</DuctLocation>",
        ))
        .expect_err("a slab-on-grade foundation builds no foundation zone");
        assert_invalid_duct_location(
            err,
            "basement - unconditioned",
            "the building models no 'foundation' thermal zone for this duct location",
        );
    }

    #[test]
    fn unconditioned_duct_locations_attach_to_their_modeled_zone() {
        for (location, enclosure, zone_type) in [
            (
                "basement - unconditioned",
                FOUNDATION_ENCLOSURE,
                ZoneType::Foundation,
            ),
            ("attic - unconditioned", ATTIC_ENCLOSURE, ZoneType::Attic),
            ("garage - unconditioned", GARAGE_ENCLOSURE, ZoneType::Garage),
        ] {
            let building = parse_building(&duct_location_document(
                enclosure,
                &format!("<DuctLocation>{location}</DuctLocation>"),
            ))
            .unwrap_or_else(|e| panic!("{location}: {e:?}"));
            let zone = zone_of(&building, zone_type);
            assert_eq!(zone.duct_systems.len(), 1, "{location}");
            assert_eq!(
                zone.duct_systems[0].location,
                DuctLocation::OutsideConditionedSpace,
                "{location}"
            );
            assert!(
                zone_of(&building, ZoneType::Conditioned)
                    .duct_systems
                    .is_empty(),
                "{location}: an unconditioned duct must never attach to the conditioned zone"
            );
            assert!(duct_warnings(&building).is_empty(), "{location}");
        }
    }

    #[test]
    fn unconditioned_crawlspace_duct_keeps_the_vented_foundation_zone() {
        let enclosure = "<Foundations><Foundation><FoundationType><Crawlspace><Vented>true</Vented>\
             </Crawlspace></FoundationType><FloorArea units=\"ft2\">800</FloorArea></Foundation></Foundations>";
        let building = parse_building(&duct_location_document(
            enclosure,
            "<DuctLocation>crawlspace - unconditioned</DuctLocation>",
        ))
        .expect("the parse must succeed");
        let zone = zone_of(&building, ZoneType::Foundation);
        assert!(
            zone.vented,
            "the crawlspace's declared Vented flag must survive"
        );
        assert_eq!(zone.duct_systems.len(), 1);
        assert_eq!(
            zone.duct_systems[0].location,
            DuctLocation::OutsideConditionedSpace
        );
    }

    #[test]
    fn conditioned_duct_locations_attach_to_the_conditioned_zone() {
        for location in [
            "conditioned space",
            "living space",
            "basement - conditioned",
            "crawlspace - conditioned",
            "attic - conditioned",
            "garage - conditioned",
        ] {
            let building = parse_building(&duct_location_document(
                ATTIC_ENCLOSURE,
                &format!("<DuctLocation>{location}</DuctLocation>"),
            ))
            .unwrap_or_else(|e| panic!("{location}: {e:?}"));
            let zone = zone_of(&building, ZoneType::Conditioned);
            assert_eq!(zone.duct_systems.len(), 1, "{location}");
            assert_eq!(
                zone.duct_systems[0].location,
                DuctLocation::InsideConditionedSpace,
                "{location}"
            );
            assert!(
                duct_warnings(&building).is_empty(),
                "{location}: {:?}",
                duct_warnings(&building)
            );
        }
    }

    #[test]
    fn nonthermal_duct_locations_warn_and_build_no_zone() {
        for location in [
            "outside",
            "roof deck",
            "under slab",
            "other heated space",
            "other housing unit",
            "other multifamily buffer space",
            "other non-freezing space",
            "exterior wall",
            "manufactured home belly",
            "interstitial space",
            "unconditioned space",
        ] {
            let building = parse_building(&duct_location_document(
                "",
                &format!("<DuctLocation>{location}</DuctLocation>"),
            ))
            .unwrap_or_else(|e| panic!("{location}: {e:?}"));
            assert_eq!(
                building.zones.len(),
                1,
                "{location}: only the conditioned zone may remain"
            );
            assert!(
                building.zones.iter().all(|zone| {
                    zone.kind == SpaceKind::Indoor
                        && zone.is_conditioned()
                        && zone.duct_systems.is_empty()
                }),
                "{location}: no nonthermal zone may be fabricated to host the duct"
            );
            let warnings = duct_warnings(&building);
            assert_eq!(warnings.len(), 1, "{location}: {warnings:?}");
            let expected = format!(
                "duct 'Duct1' has DuctLocation '{location}'; this location has no modeled \
                 thermal zone, so the duct is excluded from ASHRAE 152 DSE"
            );
            assert_eq!(warnings[0], expected.as_str(), "{location}");
            assert_eq!(
                building
                    .parse_warnings
                    .iter()
                    .find(|warning| warning.message.starts_with("duct '"))
                    .map(|warning| warning.source.as_ref()),
                Some("hpxml"),
                "{location}: the duct warning must name the hpxml producer"
            );
        }
    }

    fn sample_with_defrost_model_type(value: Option<&str>) -> Result<Building, HpxmlError> {
        let software_info = value
            .map(|value| {
                format!(
                    "  <SoftwareInfo><extension><SimulationControl><AdvancedResearchFeatures>\
                     <DefrostModelType>{value}</DefrostModelType>\
                     </AdvancedResearchFeatures></SimulationControl></extension></SoftwareInfo>\n"
                )
            })
            .unwrap_or_default();
        let xml = SAMPLE_XML.replace("</HPXML>", &format!("{software_info}</HPXML>"));
        parse_building(&xml)
    }

    #[test]
    fn defrost_model_type_parses_fail_closed() {
        assert_eq!(
            sample_with_defrost_model_type(None)
                .expect("the absent element parses")
                .defrost_model_type,
            None
        );
        assert_eq!(
            sample_with_defrost_model_type(Some("standard"))
                .expect("standard parses")
                .defrost_model_type,
            Some(DefrostModelType::Standard)
        );
        assert_eq!(
            sample_with_defrost_model_type(Some("advanced"))
                .expect("advanced parses")
                .defrost_model_type,
            Some(DefrostModelType::Advanced)
        );

        for bad in ["enhanced", "", " advanced-ems "] {
            let err = sample_with_defrost_model_type(Some(bad))
                .expect_err("unknown DefrostModelType text must fail the parse");
            assert!(
                matches!(err, HpxmlError::Parse(_)),
                "{bad:?} must be a parse error, got {err:?}"
            );
            let message = err.to_string();
            assert!(
                message.contains("DefrostModelType") && message.contains("standard"),
                "the error must name the element and allowed values, got: {message}"
            );
            if !bad.is_empty() {
                assert!(
                    message.contains(bad.trim()),
                    "the error must name the value received, got: {message}"
                );
            }
        }

        let xml = include_str!("../../../../tests/fixtures/resstock/2025.1/bldg0000004/home.xml")
            .replace(
                "<DefrostModelType>standard</DefrostModelType>",
                "<DefrostModelType>enhanced</DefrostModelType>",
            );
        let err = crate::hpxml::parse_hpxml_str(&xml)
            .expect_err("the public HPXML entry rejects unknown defrost text");
        assert!(
            matches!(err, HpxmlError::Parse(_)),
            "the public HPXML entry must return a parse error, got: {err:?}"
        );
    }

    #[test]
    fn omitted_duct_location_warns_and_is_excluded() {
        let building = parse_building(&duct_location_document("", ""))
            .expect("an omitted location must parse");
        assert_eq!(
            building.zones.len(),
            1,
            "only the conditioned zone may remain"
        );
        assert!(
            building.zones.iter().all(|zone| {
                zone.kind == SpaceKind::Indoor
                    && zone.is_conditioned()
                    && zone.duct_systems.is_empty()
            }),
            "an omitted location must not fabricate a zone"
        );
        let warnings = duct_warnings(&building);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let expected = "duct 'Duct1' omits DuctLocation; no location default is applied, \
             so the duct is excluded from ASHRAE 152 DSE";
        assert_eq!(warnings[0], expected);
        assert_eq!(
            building
                .parse_warnings
                .iter()
                .find(|warning| warning.message == expected)
                .map(|warning| warning.source.as_ref()),
            Some("hpxml"),
            "the omitted-location warning must name the hpxml producer"
        );
    }

    #[test]
    fn legacy_location_element_is_read_when_duct_location_is_absent() {
        let building = parse_building(&duct_location_document(
            ATTIC_ENCLOSURE,
            "<Location>attic - unconditioned</Location>",
        ))
        .expect("a legacy Location must classify");
        assert_eq!(zone_of(&building, ZoneType::Attic).duct_systems.len(), 1);
        assert!(duct_warnings(&building).is_empty());
    }

    #[test]
    fn duct_location_takes_precedence_over_the_legacy_location() {
        let enclosure = format!("{ATTIC_ENCLOSURE}{GARAGE_ENCLOSURE}");
        let building = parse_building(&duct_location_document(
            &enclosure,
            "<DuctLocation>attic - unconditioned</DuctLocation>\
             <Location>garage - unconditioned</Location>",
        ))
        .expect("the parse must succeed");
        assert_eq!(zone_of(&building, ZoneType::Attic).duct_systems.len(), 1);
        assert!(zone_of(&building, ZoneType::Garage).duct_systems.is_empty());
    }

    #[test]
    fn present_but_empty_duct_location_does_not_fall_through_to_location() {
        let err = parse_building(&duct_location_document(
            ATTIC_ENCLOSURE,
            "<DuctLocation></DuctLocation><Location>attic - unconditioned</Location>",
        ))
        .expect_err("a present but empty DuctLocation must fail closed");
        assert_invalid_duct_location(err, "", "unrecognized HPXML DuctLocation value");
    }

    fn indoor_zone(key: &str, conditioning: hares_types::Conditioning) -> super::Zone {
        super::Zone {
            key: hares_types::ZoneKey::from(key),
            kind: SpaceKind::Indoor,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }
    }

    #[test]
    fn legacy_single_zone_building_is_not_multi_zone() {
        let building = parse_building(SAMPLE_XML).expect("the legacy fixture parses");
        assert!(
            !building.is_multi_zone(),
            "one conditioned indoor zone plus unconditioned attic, garage, and foundation \
             stays on the single-zone path"
        );
        let conditioned = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor)
            .expect("conditioned zone");
        assert_eq!(conditioned.key.as_str(), "conditioned");
        assert_eq!(conditioned.derived_zone_type(), ZoneType::Conditioned);
        assert!(
            building
                .zones
                .iter()
                .all(|zone| zone.display_name.is_none())
        );
    }

    #[test]
    fn configured_doorway_makes_building_multi_zone() {
        let mut building = parse_building(SAMPLE_XML).expect("the legacy fixture parses");
        assert!(!building.is_multi_zone());
        building.doorways.push(super::Doorway {
            connection_id: "conditioned-attic-hatch".to_string(),
            zone_a: hares_types::ZoneKey::from("conditioned"),
            zone_b: hares_types::ZoneKey::from("attic"),
            width_m: 0.9,
            height_m: 2.1,
            discharge_coefficient: 0.6,
            opening: super::DoorwayOpening::Constant(1.0),
            permanent_opening: false,
            sizing_open_fraction: Some(1.0),
        });
        assert!(
            building.is_multi_zone(),
            "any configured doorway activates the multi-zone path, even to a non-indoor attic"
        );
    }

    #[test]
    fn two_conditioned_indoor_zones_are_multi_zone() {
        let mut building = parse_building(SAMPLE_XML).expect("the legacy fixture parses");
        building.zones = vec![
            indoor_zone("living", hares_types::Conditioning::Conditioned),
            indoor_zone("bedroom", hares_types::Conditioning::Conditioned),
        ];
        assert!(building.is_multi_zone());
        assert_eq!(
            building.zone_index_by_key(&hares_types::ZoneKey::from("bedroom")),
            Some(1)
        );
        assert_eq!(
            building
                .zone_by_key(&hares_types::ZoneKey::from("living"))
                .map(|zone| zone.derived_zone_type()),
            Some(ZoneType::Conditioned)
        );
    }

    #[test]
    fn floating_unconditioned_indoor_zone_is_multi_zone_but_keeps_derived_conditioned_type() {
        let mut building = parse_building(SAMPLE_XML).expect("the legacy fixture parses");
        building.zones = vec![
            indoor_zone("living", hares_types::Conditioning::Conditioned),
            indoor_zone("sunroom", hares_types::Conditioning::Unconditioned),
        ];
        assert!(
            building.is_multi_zone(),
            "a floating unconditioned indoor room needs the multi-zone path"
        );
        let sunroom = building
            .zone_by_key(&hares_types::ZoneKey::from("sunroom"))
            .expect("sunroom record");
        assert!(!sunroom.is_conditioned());
        assert_eq!(
            sunroom.derived_zone_type(),
            ZoneType::Conditioned,
            "indoor spaces share interior construction lookup and still-air films"
        );
        assert_eq!(
            building
                .conditioned_zone_index()
                .expect("one conditioned zone"),
            Some(0),
            "the floating room must not compete for the conditioned zone index"
        );
    }

    #[test]
    fn building_estimator_is_positive_and_monotonic() {
        let mut building = parse_building(SAMPLE_XML).expect("the fixture parses");
        let base = building.estimated_memory_bytes();
        assert!(base > 0);
        building.details_xml.children.push(super::XmlNode {
            name: "Extra".to_string(),
            attrs: std::collections::HashMap::new(),
            text: "x".repeat(128),
            children: Vec::new(),
        });
        assert!(building.estimated_memory_bytes() > base);
        let mut with_zone = parse_building(SAMPLE_XML).expect("the fixture parses");
        with_zone
            .parse_warnings
            .push(hares_types::Warning::new("test", "a warning"));
        assert!(with_zone.estimated_memory_bytes() > base);
    }

    #[test]
    fn building_estimator_counts_owned_string_capacity() {
        let mut building = parse_building(SAMPLE_XML).expect("the fixture parses");
        building.details_xml.name = "x".to_string();
        let before = building.estimated_memory_bytes();
        let capacity_before = building.details_xml.name.capacity();
        building.details_xml.name.reserve(before + 4096);
        let added_capacity = building.details_xml.name.capacity() - capacity_before;

        assert!(
            building.estimated_memory_bytes() >= before + added_capacity,
            "reserving owned string storage must grow the conservative estimate"
        );
    }

    #[test]
    fn building_estimator_counts_doorway_schedule_storage() {
        let mut building = parse_building(SAMPLE_XML).expect("the fixture parses");
        let zone_a = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Indoor)
            .expect("an indoor zone")
            .key
            .clone();
        let zone_b = building
            .zones
            .iter()
            .find(|zone| zone.kind == SpaceKind::Attic)
            .expect("an attic zone")
            .key
            .clone();
        building.doorways = vec![super::Doorway {
            connection_id: "door".to_string(),
            zone_a,
            zone_b,
            width_m: 1.0,
            height_m: 2.0,
            discharge_coefficient: 0.6,
            opening: super::DoorwayOpening::Constant(1.0),
            permanent_opening: false,
            sizing_open_fraction: Some(1.0),
        }];
        let base = building.estimated_memory_bytes();
        let windows = (0..4)
            .map(|index| {
                hares_types::TimeWindow::new(
                    hares_types::DayFilter::Any,
                    index * 60,
                    index * 60 + 60,
                    0.5,
                )
            })
            .collect::<Vec<_>>();
        let added_payload = std::mem::size_of::<hares_types::ScheduleSourceConfig>()
            + windows.capacity() * std::mem::size_of::<hares_types::TimeWindow>();
        building.doorways[0].opening = super::DoorwayOpening::ScheduleConfig(Box::new(
            hares_types::ScheduleSourceConfig::TimeWindows {
                windows,
                default: Some(0.0),
                seed: None,
            },
        ));

        assert!(
            building.estimated_memory_bytes() >= base + added_payload,
            "the boxed schedule and its time-window allocation must be counted"
        );
    }
}
