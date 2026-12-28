//! The canonical multi-zone manifest schema shared by the HPXML sidecar and
//! the synthetic TOML input.
//!
//! One `serde` schema (`schema_version = 1`, `deny_unknown_fields`) declares
//! zones, explicit inter-zone partitions, buoyancy doorways, HVAC bindings,
//! occupancy assignments, and zone-heat load bindings. The HPXML sidecar and
//! the synthetic builder both validate through [`ZoneManifest::validate`] so
//! no input surface can acquire a different physics definition.

use hares_physics::constants::{COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C};
use hares_types::{Conditioning, HaresError, SpaceKind, ZoneKey};
use serde::{Deserialize, Serialize};

use crate::schedule_resolve::setpoint_value_is_implausible;

pub const ZONE_MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Tolerance for occupancy shares summing to one, matching the runtime rule.
pub const OCCUPANCY_SHARE_TOLERANCE: f64 = 1e-6;
/// Tolerance for declared conditioned zone floor areas against the building's
/// conditioned floor area, as a fraction of the building total.
pub const CONDITIONED_AREA_TOLERANCE: f64 = 0.01;
/// Relative tolerance for a zone's declared `volume_m3` against
/// `floor_area_m2 * height_m`.
pub const GEOMETRY_CONSISTENCY_TOLERANCE: f64 = 1e-3;
pub const DEFAULT_DOORWAY_DISCHARGE_COEFF: f64 =
    hares_physics::constants::DEFAULT_DOORWAY_DISCHARGE_COEFF;

/// Check that a resolved `volume_m3` agrees with `floor_area_m2 * height_m`
/// within [`GEOMETRY_CONSISTENCY_TOLERANCE`].
pub(crate) fn validate_geometry_consistency(
    key: &ZoneKey,
    floor_area_m2: f64,
    height_m: f64,
    volume_m3: f64,
) -> Result<(), HaresError> {
    let expected = floor_area_m2 * height_m;
    if !expected.is_finite()
        || (volume_m3 - expected).abs() > GEOMETRY_CONSISTENCY_TOLERANCE * expected.max(volume_m3)
    {
        return Err(HaresError::Dwelling(format!(
            "zone '{}': volume_m3 {volume_m3} is inconsistent with floor_area_m2 {floor_area_m2} * height_m {height_m} = {expected}",
            key
        )));
    }
    Ok(())
}

fn default_space_kind() -> SpaceKind {
    SpaceKind::Indoor
}

fn default_doorway_discharge_coeff() -> f64 {
    DEFAULT_DOORWAY_DISCHARGE_COEFF
}

/// One canonical zone manifest, parsed from TOML or JSON content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub apportion_by_floor_area: bool,
    #[serde(default)]
    pub zones: Vec<ManifestZone>,
    #[serde(default)]
    pub partitions: Vec<ManifestPartition>,
    #[serde(default)]
    pub doorways: Vec<ManifestDoorway>,
    #[serde(default)]
    pub hvac_bindings: Vec<ManifestHvacBinding>,
    #[serde(default)]
    pub occupancy: Vec<ManifestOccupancy>,
    #[serde(default)]
    pub zone_loads: Vec<ManifestZoneLoad>,
}

/// Optional per-zone setpoint block, accepted either nested or as the flat
/// `heating_setpoint_c` / `cooling_setpoint_c` fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestZoneSetpoints {
    #[serde(default, alias = "heating_setpoint_c")]
    pub heating_c: Option<f64>,
    #[serde(default, alias = "cooling_setpoint_c")]
    pub cooling_c: Option<f64>,
}

/// One zone declared by the manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestZone {
    pub key: ZoneKey,
    #[serde(default = "default_space_kind")]
    pub kind: SpaceKind,
    pub conditioning: Conditioning,
    #[serde(default, alias = "name")]
    pub display_name: Option<String>,
    #[serde(default, alias = "floor_area")]
    pub floor_area_m2: Option<f64>,
    #[serde(default, alias = "volume")]
    pub volume_m3: Option<f64>,
    #[serde(default, alias = "height")]
    pub height_m: Option<f64>,
    #[serde(default, alias = "residual_partition_mass_m2")]
    pub residual_partition_mass_area_m2: Option<f64>,
    #[serde(default, alias = "infiltration_weight_override")]
    pub infiltration_weight: Option<f64>,
    #[serde(default)]
    pub heating_setpoint_c: Option<f64>,
    #[serde(default)]
    pub cooling_setpoint_c: Option<f64>,
    #[serde(default)]
    pub setpoints: Option<ManifestZoneSetpoints>,
    #[serde(
        default,
        alias = "ventilation_flow",
        alias = "mechanical_ventilation_flow_m3_s"
    )]
    pub ventilation_flow_m3_s: Option<f64>,
    #[serde(
        default,
        alias = "ventilation_schedule",
        alias = "mechanical_ventilation_schedule_column"
    )]
    pub ventilation_schedule_column: Option<String>,
}

/// One explicit two-sided interior partition between two modelled zones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPartition {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(alias = "from")]
    pub zone_a: ZoneKey,
    #[serde(alias = "to")]
    pub zone_b: ZoneKey,
    #[serde(alias = "area")]
    pub area_m2: f64,
    #[serde(default, alias = "orientation_deg")]
    pub azimuth_deg: Option<f64>,
    #[serde(default)]
    pub construction: Option<String>,
    #[serde(default, alias = "r_value")]
    pub r_value_m2_k_w: Option<f64>,
    #[serde(default)]
    pub material_layers: Vec<ManifestMaterialLayer>,
    #[serde(default)]
    pub solar_absorptance: Option<f64>,
    #[serde(default)]
    pub emittance: Option<f64>,
}

/// One opaque layer of a manifest partition construction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestMaterialLayer {
    pub thickness_m: f64,
    pub conductivity_w_m_k: f64,
    #[serde(default)]
    pub density_kg_m3: f64,
    #[serde(default)]
    pub specific_heat_j_kg_k: f64,
}

/// One doorway or open partition between two modelled zones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDoorway {
    #[serde(alias = "key", alias = "id")]
    pub connection_id: String,
    #[serde(alias = "from")]
    pub zone_a: ZoneKey,
    #[serde(alias = "to")]
    pub zone_b: ZoneKey,
    #[serde(alias = "width")]
    pub width_m: f64,
    #[serde(alias = "height")]
    pub height_m: f64,
    #[serde(
        default = "default_doorway_discharge_coeff",
        alias = "discharge_coefficient"
    )]
    pub discharge_coeff: f64,
    #[serde(default)]
    pub open_fraction: Option<f64>,
    #[serde(default)]
    pub schedule_column: Option<String>,
    /// Stateless schedule source driving the opening fraction, the canonical
    /// typed equipment-schedule representation.
    #[serde(default, alias = "open_fraction_schedule")]
    pub schedule: Option<hares_types::ScheduleSourceConfig>,
    #[serde(default)]
    pub permanent_opening: bool,
    #[serde(default)]
    pub sizing_open_fraction: Option<f64>,
    #[serde(default)]
    pub door_id: Option<String>,
}

/// One explicit equipment-to-zone HVAC binding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestHvacBinding {
    #[serde(alias = "system_id", alias = "name")]
    pub equipment: String,
    #[serde(alias = "zone")]
    pub zone_key: ZoneKey,
    #[serde(default)]
    pub heating_setpoint_c: Option<f64>,
    #[serde(default)]
    pub cooling_setpoint_c: Option<f64>,
}

/// One explicit occupancy assignment for a zone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestOccupancy {
    #[serde(alias = "zone", alias = "key")]
    pub zone_key: ZoneKey,
    #[serde(default, alias = "schedule_col")]
    pub schedule_column: Option<String>,
    #[serde(alias = "fraction")]
    pub share: f64,
}

/// One explicit zone-heat load binding for a named load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestZoneLoad {
    #[serde(
        alias = "equipment",
        alias = "system_id",
        alias = "name",
        alias = "key"
    )]
    pub load: String,
    #[serde(alias = "zone")]
    pub zone_key: ZoneKey,
}

/// Parse manifest content from a path, text, or byte source: JSON when the
/// content starts with `{`, TOML otherwise.
pub fn parse_zone_manifest(
    source: &crate::InputSource,
    document: &str,
) -> Result<ZoneManifest, HaresError> {
    let text = source.read_text()?;
    parse_zone_manifest_str(&text, document)
}

/// Parse manifest content from text and validate it.
pub fn parse_zone_manifest_str(text: &str, document: &str) -> Result<ZoneManifest, HaresError> {
    let trimmed = text.trim_start();
    let manifest: ZoneManifest = if trimmed.starts_with('{') {
        serde_json::from_str(text)
            .map_err(|err| HaresError::Io(format!("{document} JSON parse failed: {err}")))?
    } else {
        toml::from_str(text)
            .map_err(|err| HaresError::Io(format!("{document} TOML parse failed: {err}")))?
    };
    manifest.validate()?;
    Ok(manifest)
}

impl ZoneManifest {
    /// Validate every structural invariant of the schema that does not need
    /// the parsed building or equipment list.
    pub fn validate(&self) -> Result<(), HaresError> {
        if self.schema_version != ZONE_MANIFEST_SCHEMA_VERSION {
            return Err(HaresError::Dwelling(format!(
                "zone manifest schema_version {} is unsupported; only schema_version = {ZONE_MANIFEST_SCHEMA_VERSION} is accepted",
                self.schema_version
            )));
        }
        let mut keys = std::collections::BTreeSet::new();
        for zone in &self.zones {
            if zone.key.0.trim().is_empty() {
                return Err(HaresError::Dwelling(
                    "zone manifest zone key must not be empty".to_string(),
                ));
            }
            if !keys.insert(zone.key.clone()) {
                return Err(HaresError::Dwelling(format!(
                    "zone manifest declares duplicate zone key '{}'",
                    zone.key
                )));
            }
            if zone
                .display_name
                .as_deref()
                .is_some_and(|name| name.trim().is_empty())
            {
                return Err(HaresError::Dwelling(format!(
                    "zone '{}': display_name must not be blank",
                    zone.key
                )));
            }
            if zone.kind != SpaceKind::Indoor {
                let kind = match zone.kind {
                    SpaceKind::Indoor => "indoor",
                    SpaceKind::Attic => "attic",
                    SpaceKind::Garage => "garage",
                    SpaceKind::Foundation => "foundation",
                };
                if zone.conditioning == Conditioning::Conditioned {
                    return Err(HaresError::Dwelling(format!(
                        "zone '{}': conditioning = \"conditioned\" is only supported on indoor zones; a {kind} zone cannot be conditioned",
                        zone.key
                    )));
                }
                for (field, present) in [
                    (
                        "residual_partition_mass_area_m2",
                        zone.residual_partition_mass_area_m2.is_some(),
                    ),
                    ("infiltration_weight", zone.infiltration_weight.is_some()),
                    (
                        "ventilation_flow_m3_s",
                        zone.ventilation_flow_m3_s.is_some(),
                    ),
                    (
                        "ventilation_schedule_column",
                        zone.ventilation_schedule_column.is_some(),
                    ),
                ] {
                    if present {
                        return Err(HaresError::Dwelling(format!(
                            "zone '{}': {field} is only supported on indoor zones; a {kind} zone cannot declare it",
                            zone.key
                        )));
                    }
                }
                for (field, present) in [
                    ("heating_setpoint_c", zone.heating_setpoint_c.is_some()),
                    ("cooling_setpoint_c", zone.cooling_setpoint_c.is_some()),
                    ("setpoints", zone.setpoints.is_some()),
                ] {
                    if present {
                        return Err(HaresError::Dwelling(format!(
                            "zone '{}': {field} is only supported on conditioned indoor zones; a {kind} zone cannot declare it",
                            zone.key
                        )));
                    }
                }
            } else if zone.conditioning != Conditioning::Conditioned {
                for (field, present) in [
                    ("heating_setpoint_c", zone.heating_setpoint_c.is_some()),
                    ("cooling_setpoint_c", zone.cooling_setpoint_c.is_some()),
                    ("setpoints", zone.setpoints.is_some()),
                ] {
                    if present {
                        return Err(HaresError::Dwelling(format!(
                            "zone '{}': {field} is only supported on conditioned indoor zones; an unconditioned indoor zone cannot declare it",
                            zone.key
                        )));
                    }
                }
            }
            for (field, value) in [
                ("floor_area_m2", zone.floor_area_m2),
                ("volume_m3", zone.volume_m3),
                ("height_m", zone.height_m),
            ] {
                if let Some(value) = value
                    && (!value.is_finite() || value <= 0.0)
                {
                    return Err(HaresError::Dwelling(format!(
                        "zone '{}': {field} must be finite and positive, got {value}",
                        zone.key
                    )));
                }
            }
            if let (Some(area), Some(height), Some(volume)) =
                (zone.floor_area_m2, zone.height_m, zone.volume_m3)
            {
                validate_geometry_consistency(&zone.key, area, height, volume)?;
            }
            for (field, value) in [
                (
                    "residual_partition_mass_area_m2",
                    zone.residual_partition_mass_area_m2,
                ),
                ("infiltration_weight", zone.infiltration_weight),
                ("ventilation_flow_m3_s", zone.ventilation_flow_m3_s),
            ] {
                if let Some(value) = value
                    && (!value.is_finite() || value < 0.0)
                {
                    return Err(HaresError::Dwelling(format!(
                        "zone '{}': {field} must be finite and non-negative, got {value}",
                        zone.key
                    )));
                }
            }
            for (field, value, disabled_setpoint_c) in [
                (
                    "heating_setpoint_c",
                    zone.heating_setpoint_c,
                    HEATING_DISABLED_SETPOINT_C,
                ),
                (
                    "cooling_setpoint_c",
                    zone.cooling_setpoint_c,
                    COOLING_DISABLED_SETPOINT_C,
                ),
                (
                    "setpoints.heating_c",
                    zone.setpoints
                        .as_ref()
                        .and_then(|setpoints| setpoints.heating_c),
                    HEATING_DISABLED_SETPOINT_C,
                ),
                (
                    "setpoints.cooling_c",
                    zone.setpoints
                        .as_ref()
                        .and_then(|setpoints| setpoints.cooling_c),
                    COOLING_DISABLED_SETPOINT_C,
                ),
            ] {
                if let Some(value) = value
                    && setpoint_value_is_implausible(value, disabled_setpoint_c)
                {
                    return Err(HaresError::Dwelling(format!(
                        "zone '{}': {field} {value} is outside the plausible setpoint band",
                        zone.key
                    )));
                }
            }
            if let Some(setpoints) = &zone.setpoints {
                for (flat_name, flat, nested_name, nested) in [
                    (
                        "heating_setpoint_c",
                        zone.heating_setpoint_c,
                        "setpoints.heating_c",
                        setpoints.heating_c,
                    ),
                    (
                        "cooling_setpoint_c",
                        zone.cooling_setpoint_c,
                        "setpoints.cooling_c",
                        setpoints.cooling_c,
                    ),
                ] {
                    if flat.is_some() && nested.is_some() {
                        return Err(HaresError::Dwelling(format!(
                            "zone '{}': declare either {flat_name} or {nested_name}, not both",
                            zone.key
                        )));
                    }
                }
            }
            if zone
                .ventilation_schedule_column
                .as_deref()
                .is_some_and(|name| name.trim().is_empty())
            {
                return Err(HaresError::Dwelling(format!(
                    "zone '{}': ventilation_schedule_column must not be empty",
                    zone.key
                )));
            }
        }
        // Infiltration weights are all-or-none across indoor zones and sum to one.
        let indoor_zones: Vec<&ManifestZone> = self
            .zones
            .iter()
            .filter(|zone| zone.kind == SpaceKind::Indoor)
            .collect();
        if !self.zones.is_empty() && indoor_zones.is_empty() {
            return Err(HaresError::Dwelling(
                "zone manifest must declare at least one indoor zone; a non-empty manifest cannot contain only attic, garage, or foundation zones"
                    .to_string(),
            ));
        }
        let residual_supplied = indoor_zones
            .iter()
            .filter(|zone| zone.residual_partition_mass_area_m2.is_some())
            .count();
        if residual_supplied > 0 && residual_supplied != indoor_zones.len() {
            return Err(HaresError::Dwelling(
                "zone manifest declares residual_partition_mass_area_m2 for some indoor zones but not all; supply one residual area for every indoor zone or none"
                    .to_string(),
            ));
        }
        let weighted = indoor_zones
            .iter()
            .filter(|zone| zone.infiltration_weight.is_some())
            .count();
        if weighted > 0 {
            if weighted != indoor_zones.len() {
                return Err(HaresError::Dwelling(
                    "zone manifest declares infiltration_weight for some indoor zones but not all; supply one weight for every indoor zone or none"
                        .to_string(),
                ));
            }
            let sum: f64 = indoor_zones
                .iter()
                .filter_map(|zone| zone.infiltration_weight)
                .sum();
            if (sum - 1.0).abs() > OCCUPANCY_SHARE_TOLERANCE {
                return Err(HaresError::Dwelling(format!(
                    "zone manifest infiltration_weight values must sum to 1.0 within {OCCUPANCY_SHARE_TOLERANCE}, got {sum}"
                )));
            }
        }
        let mut partition_ids = std::collections::BTreeSet::new();
        for partition in &self.partitions {
            if let Some(id) = partition.id.as_deref()
                && !id.trim().is_empty()
                && !partition_ids.insert(id)
            {
                return Err(HaresError::Dwelling(format!(
                    "zone manifest declares duplicate partition id '{id}'"
                )));
            }
            self.require_zone(&partition.zone_a, "partition zone_a")?;
            self.require_zone(&partition.zone_b, "partition zone_b")?;
            if partition.zone_a == partition.zone_b {
                return Err(HaresError::Dwelling(format!(
                    "partition connects zone '{}' to itself",
                    partition.zone_a
                )));
            }
            if !partition.area_m2.is_finite() || partition.area_m2 <= 0.0 {
                return Err(HaresError::Dwelling(format!(
                    "partition '{}'-'{}': area_m2 must be finite and positive, got {}",
                    partition.zone_a, partition.zone_b, partition.area_m2
                )));
            }
            if let Some(azimuth) = partition.azimuth_deg
                && !azimuth.is_finite()
            {
                return Err(HaresError::Dwelling(format!(
                    "partition '{}'-'{}': azimuth_deg must be finite, got {azimuth}",
                    partition.zone_a, partition.zone_b
                )));
            }
            if let Some(r) = partition.r_value_m2_k_w
                && (!r.is_finite() || r <= 0.0)
            {
                return Err(HaresError::Dwelling(format!(
                    "partition '{}'-'{}': r_value_m2_k_w must be finite and positive, got {r}",
                    partition.zone_a, partition.zone_b
                )));
            }
            if !partition.material_layers.is_empty() {
                for layer in &partition.material_layers {
                    if !layer.thickness_m.is_finite() || layer.thickness_m <= 0.0 {
                        return Err(HaresError::Dwelling(format!(
                            "partition '{}'-'{}': layer thickness_m must be finite and positive, got {}",
                            partition.zone_a, partition.zone_b, layer.thickness_m
                        )));
                    }
                    if !layer.conductivity_w_m_k.is_finite() || layer.conductivity_w_m_k <= 0.0 {
                        return Err(HaresError::Dwelling(format!(
                            "partition '{}'-'{}': layer conductivity_w_m_k must be finite and positive, got {}",
                            partition.zone_a, partition.zone_b, layer.conductivity_w_m_k
                        )));
                    }
                    if !layer.density_kg_m3.is_finite() || layer.density_kg_m3 < 0.0 {
                        return Err(HaresError::Dwelling(format!(
                            "partition '{}'-'{}': layer density_kg_m3 must be finite and non-negative, got {}",
                            partition.zone_a, partition.zone_b, layer.density_kg_m3
                        )));
                    }
                    if !layer.specific_heat_j_kg_k.is_finite() || layer.specific_heat_j_kg_k < 0.0 {
                        return Err(HaresError::Dwelling(format!(
                            "partition '{}'-'{}': layer specific_heat_j_kg_k must be finite and non-negative, got {}",
                            partition.zone_a, partition.zone_b, layer.specific_heat_j_kg_k
                        )));
                    }
                }
            }
            let construction_named = partition
                .construction
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty());
            let construction_forms = usize::from(construction_named)
                + usize::from(partition.r_value_m2_k_w.is_some())
                + usize::from(!partition.material_layers.is_empty());
            if construction_forms == 0 {
                return Err(HaresError::Dwelling(format!(
                    "partition '{}'-'{}': declare r_value_m2_k_w or material_layers",
                    partition.zone_a, partition.zone_b
                )));
            }
            if construction_forms > 1 {
                return Err(HaresError::Dwelling(format!(
                    "partition '{}'-'{}': declare exactly one of construction, r_value_m2_k_w, or material_layers; conflicting construction forms are not composable",
                    partition.zone_a, partition.zone_b
                )));
            }
            for (field, value) in [
                ("solar_absorptance", partition.solar_absorptance),
                ("emittance", partition.emittance),
            ] {
                if let Some(value) = value
                    && (!value.is_finite() || !(0.0..=1.0).contains(&value))
                {
                    return Err(HaresError::Dwelling(format!(
                        "partition '{}'-'{}': {field} must be finite and in [0, 1], got {value}",
                        partition.zone_a, partition.zone_b
                    )));
                }
            }
        }
        let mut connections = std::collections::BTreeSet::new();
        for doorway in &self.doorways {
            if doorway.connection_id.trim().is_empty() {
                return Err(HaresError::Dwelling(
                    "doorway connection_id must not be empty".to_string(),
                ));
            }
            if !connections.insert(doorway.connection_id.clone()) {
                return Err(HaresError::Dwelling(format!(
                    "zone manifest declares duplicate doorway connection_id '{}'",
                    doorway.connection_id
                )));
            }
            self.require_zone(&doorway.zone_a, "doorway zone_a")?;
            self.require_zone(&doorway.zone_b, "doorway zone_b")?;
            if doorway.zone_a == doorway.zone_b {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': connects zone '{}' to itself",
                    doorway.connection_id, doorway.zone_a
                )));
            }
            if !doorway.width_m.is_finite() || doorway.width_m <= 0.0 {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': width_m must be finite and positive, got {}",
                    doorway.connection_id, doorway.width_m
                )));
            }
            if !doorway.height_m.is_finite() || doorway.height_m <= 0.0 {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': height_m must be finite and positive, got {}",
                    doorway.connection_id, doorway.height_m
                )));
            }
            if !doorway.discharge_coeff.is_finite()
                || doorway.discharge_coeff <= 0.0
                || doorway.discharge_coeff > 1.0
            {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': discharge_coeff must be finite and in (0, 1], got {}",
                    doorway.connection_id, doorway.discharge_coeff
                )));
            }
            let schedule_sources = usize::from(doorway.schedule_column.is_some())
                + usize::from(doorway.schedule.is_some());
            match (doorway.open_fraction, schedule_sources) {
                (Some(_), 1..) => {
                    return Err(HaresError::Dwelling(format!(
                        "doorway '{}': declare either open_fraction or a schedule, not both",
                        doorway.connection_id
                    )));
                }
                (None, 0) => {
                    return Err(HaresError::Dwelling(format!(
                        "doorway '{}': declare open_fraction or a stateless schedule",
                        doorway.connection_id
                    )));
                }
                (None, 2) => {
                    return Err(HaresError::Dwelling(format!(
                        "doorway '{}': declare schedule_column or schedule, not both",
                        doorway.connection_id
                    )));
                }
                (Some(fraction), 0) => {
                    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
                        return Err(HaresError::Dwelling(format!(
                            "doorway '{}': open_fraction must be finite and in [0, 1], got {fraction}",
                            doorway.connection_id
                        )));
                    }
                }
                (None, 1) => {
                    if let Some(column) = doorway.schedule_column.as_deref()
                        && column.trim().is_empty()
                    {
                        return Err(HaresError::Dwelling(format!(
                            "doorway '{}': schedule_column must not be empty",
                            doorway.connection_id
                        )));
                    }
                    if let Some(schedule) = &doorway.schedule {
                        let runtime = schedule
                            .clone()
                            .into_runtime("doorway", &doorway.connection_id);
                        if !runtime.is_stateless() {
                            return Err(HaresError::Dwelling(format!(
                                "doorway '{}': its opening-fraction schedule must be stateless",
                                doorway.connection_id
                            )));
                        }
                    }
                    if doorway.door_id.is_some() {
                        return Err(HaresError::Dwelling(format!(
                            "doorway '{}': a scheduled opening cannot link a conductive door; only a constant open_fraction may link door_id",
                            doorway.connection_id
                        )));
                    }
                }
                _ => unreachable!("schedule source count is at most two"),
            }
            if let Some(sizing) = doorway.sizing_open_fraction
                && (!sizing.is_finite() || !(0.0..=1.0).contains(&sizing))
            {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': sizing_open_fraction must be finite and in [0, 1], got {sizing}",
                    doorway.connection_id
                )));
            }
            if doorway
                .door_id
                .as_deref()
                .is_some_and(|id| id.trim().is_empty())
            {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': door_id must not be empty",
                    doorway.connection_id
                )));
            }
        }
        let mut bound_equipment = std::collections::BTreeSet::new();
        for binding in &self.hvac_bindings {
            if binding.equipment.trim().is_empty() {
                return Err(HaresError::Dwelling(
                    "hvac_bindings entry must name the equipment it binds".to_string(),
                ));
            }
            if !bound_equipment.insert(binding.equipment.clone()) {
                return Err(HaresError::Dwelling(format!(
                    "hvac_bindings declares duplicate binding for equipment '{}'",
                    binding.equipment
                )));
            }
            self.require_zone(&binding.zone_key, "hvac binding")?;
            for (field, value, disabled_setpoint_c) in [
                (
                    "heating_setpoint_c",
                    binding.heating_setpoint_c,
                    HEATING_DISABLED_SETPOINT_C,
                ),
                (
                    "cooling_setpoint_c",
                    binding.cooling_setpoint_c,
                    COOLING_DISABLED_SETPOINT_C,
                ),
            ] {
                if let Some(value) = value
                    && setpoint_value_is_implausible(value, disabled_setpoint_c)
                {
                    return Err(HaresError::Dwelling(format!(
                        "hvac_bindings equipment '{}': {field} {value} is outside the plausible setpoint band",
                        binding.equipment
                    )));
                }
            }
        }
        let mut occupancy_zones = std::collections::BTreeSet::new();
        let mut share_sum = 0.0;
        for occupancy in &self.occupancy {
            self.require_zone(&occupancy.zone_key, "occupancy assignment")?;
            if !occupancy_zones.insert(occupancy.zone_key.clone()) {
                return Err(HaresError::Dwelling(format!(
                    "occupancy declares duplicate assignment for zone '{}'",
                    occupancy.zone_key
                )));
            }
            if !occupancy.share.is_finite() || !(0.0..=1.0).contains(&occupancy.share) {
                return Err(HaresError::Dwelling(format!(
                    "occupancy zone '{}': share must be finite and in [0, 1], got {}",
                    occupancy.zone_key, occupancy.share
                )));
            }
            if occupancy
                .schedule_column
                .as_deref()
                .is_some_and(|name| name.trim().is_empty())
            {
                return Err(HaresError::Dwelling(format!(
                    "occupancy zone '{}': schedule_column must not be empty",
                    occupancy.zone_key
                )));
            }
            share_sum += occupancy.share;
        }
        if !self.occupancy.is_empty() && (share_sum - 1.0).abs() > OCCUPANCY_SHARE_TOLERANCE {
            return Err(HaresError::Dwelling(format!(
                "occupancy shares must sum to 1.0 within {OCCUPANCY_SHARE_TOLERANCE}, got {share_sum}"
            )));
        }
        if self.apportion_by_floor_area && self.occupancy.is_empty() {
            for zone in &self.zones {
                if zone.kind == SpaceKind::Indoor && zone.floor_area_m2.is_none() {
                    return Err(HaresError::Dwelling(format!(
                        "apportion_by_floor_area requires floor_area_m2 on every indoor zone; zone '{}' declares none",
                        zone.key
                    )));
                }
            }
        }
        let mut bound_loads = std::collections::BTreeSet::new();
        for binding in &self.zone_loads {
            if binding.load.trim().is_empty() {
                return Err(HaresError::Dwelling(
                    "zone_loads entry must name the load it binds".to_string(),
                ));
            }
            if !bound_loads.insert(binding.load.clone()) {
                return Err(HaresError::Dwelling(format!(
                    "duplicate zone_loads binding for load '{}'",
                    binding.load
                )));
            }
            self.require_zone(&binding.zone_key, "zone load binding")?;
        }
        Ok(())
    }

    /// Effective heating setpoint of a manifest zone, flat or nested.
    #[must_use]
    pub fn zone_heating_setpoint_c(zone: &ManifestZone) -> Option<f64> {
        zone.heating_setpoint_c.or_else(|| {
            zone.setpoints
                .as_ref()
                .and_then(|setpoints| setpoints.heating_c)
        })
    }

    /// Effective cooling setpoint of a manifest zone, flat or nested.
    #[must_use]
    pub fn zone_cooling_setpoint_c(zone: &ManifestZone) -> Option<f64> {
        zone.cooling_setpoint_c.or_else(|| {
            zone.setpoints
                .as_ref()
                .and_then(|setpoints| setpoints.cooling_c)
        })
    }

    /// The manifest zone with `key`, if any.
    #[must_use]
    pub fn zone(&self, key: &ZoneKey) -> Option<&ManifestZone> {
        self.zones.iter().find(|zone| zone.key == *key)
    }

    /// The single host zone the overlay attaches the legacy envelope to and
    /// the ruled home for single-instance zone-sited appliances: the indoor
    /// zone keyed `conditioned` when it is conditioned, else the first
    /// conditioned indoor zone. `None` when the manifest declares no
    /// conditioned indoor zone.
    #[must_use]
    pub fn conditioned_host_zone(&self) -> Option<&ManifestZone> {
        self.zones
            .iter()
            .find(|zone| {
                zone.kind == SpaceKind::Indoor
                    && zone.key.0 == "conditioned"
                    && zone.conditioning == Conditioning::Conditioned
            })
            .or_else(|| {
                self.zones.iter().find(|zone| {
                    zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
                })
            })
    }

    /// The key of [`Self::conditioned_host_zone`].
    #[must_use]
    pub fn conditioned_host_key(&self) -> Option<&ZoneKey> {
        self.conditioned_host_zone().map(|zone| &zone.key)
    }

    fn require_zone(&self, key: &ZoneKey, consumer: &'static str) -> Result<(), HaresError> {
        if self.zone(key).is_none() {
            return Err(HaresError::Dwelling(format!(
                "{consumer}: unknown zone '{}'",
                key
            )));
        }
        Ok(())
    }

    /// Normalize an equivalent one-zone declaration and all of its references
    /// to the legacy conditioned-zone identity. Returns the replaced zone key
    /// when normalization applied.
    pub fn normalize_single_zone_identity(&mut self) -> Option<ZoneKey> {
        if self.zones.len() != 1
            || self.zones[0].kind != SpaceKind::Indoor
            || self.zones[0].conditioning != Conditioning::Conditioned
            || !self.doorways.is_empty()
        {
            return None;
        }
        let legacy = ZoneKey::from("conditioned");
        let old = std::mem::replace(&mut self.zones[0].key, legacy.clone());
        self.zones[0].display_name = None;
        if self.zones[0].infiltration_weight == Some(1.0) {
            self.zones[0].infiltration_weight = None;
        }
        let normalize_key = |key: &mut ZoneKey| {
            if *key == old {
                *key = legacy.clone();
            }
        };
        for partition in &mut self.partitions {
            normalize_key(&mut partition.zone_a);
            normalize_key(&mut partition.zone_b);
        }
        for doorway in &mut self.doorways {
            normalize_key(&mut doorway.zone_a);
            normalize_key(&mut doorway.zone_b);
        }
        for binding in &mut self.hvac_bindings {
            normalize_key(&mut binding.zone_key);
        }
        for occupancy in &mut self.occupancy {
            normalize_key(&mut occupancy.zone_key);
        }
        for load in &mut self.zone_loads {
            normalize_key(&mut load.zone_key);
        }
        Some(old)
    }

    /// The explicit occupancy assignments with shares materialized, applying
    /// the opt-in floor-area expansion helper when `apportion_by_floor_area`
    /// is set and no explicit occupancy section was declared.
    pub fn resolved_occupancy(&self) -> Result<Vec<ManifestOccupancy>, HaresError> {
        if !self.occupancy.is_empty() {
            return Ok(self.occupancy.clone());
        }
        if !self.apportion_by_floor_area {
            return Ok(Vec::new());
        }
        let candidates: Vec<&ManifestZone> = self
            .zones
            .iter()
            .filter(|zone| zone.kind == SpaceKind::Indoor)
            .collect();
        if candidates.is_empty() {
            return Err(HaresError::Dwelling(
                "apportion_by_floor_area requires at least one indoor zone with a floor area"
                    .to_string(),
            ));
        }
        let total_area: f64 = candidates
            .iter()
            .map(|zone| {
                zone.floor_area_m2.ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "apportion_by_floor_area requires floor_area_m2 on zone '{}'",
                        zone.key
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .sum();
        if !total_area.is_finite() || total_area <= 0.0 {
            return Err(HaresError::Dwelling(
                "apportion_by_floor_area requires positive total indoor floor area".to_string(),
            ));
        }
        let mut assignments: Vec<ManifestOccupancy> = Vec::new();
        let mut allocated = 0.0;
        for (index, zone) in candidates.iter().enumerate() {
            let area = zone.floor_area_m2.expect("checked above");
            let share = if index + 1 == candidates.len() {
                1.0 - allocated
            } else {
                area / total_area
            };
            allocated += share;
            assignments.push(ManifestOccupancy {
                zone_key: zone.key.clone(),
                schedule_column: None,
                share,
            });
        }
        Ok(assignments)
    }
}

mod apply;
pub use apply::apply_zone_manifest;
