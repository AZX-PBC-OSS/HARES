//! Standard HPXML v4.2 `<Zones>/<Spaces>` declarations and enclosure-surface
//! endpoint resolution.

use std::collections::HashMap;

use hares_types::{Conditioning, SpaceKind, Warning, ZoneKey, ZoneRef, normalize_ascii};

use super::HpxmlError;
use super::building::{
    ManualJDesignInputs, ValueKind, XmlNode, Zone, ZoneType, is_conditioned_label,
    parse_value_with_units, parse_zone_label, zone_ref_from_legacy_type, zone_sort_key,
};
use super::elements::*;
use super::xml_helpers::element_id;

/// The declared HPXML v4.2 `<Zones>/<Spaces>` context: each zone's identity
/// and the space-id-to-zone lookup that enclosure surfaces resolve through.
pub(super) struct DeclaredZones {
    pub(super) zones: Vec<Zone>,
    pub(super) space_manual_j_inputs: Vec<(ZoneKey, ManualJDesignInputs)>,
    space_zones: HashMap<String, ZoneKey>,
    space_name_zones: HashMap<String, Vec<ZoneKey>>,
}

/// Parse one space's `<extension><ManualJInputs>` block. Every present
/// numeric value must be finite and non-negative.
fn parse_space_manual_j_inputs(
    space_node: &XmlNode,
    space_id: &str,
    conditioned: bool,
) -> Result<Option<ManualJDesignInputs>, HpxmlError> {
    let Some(manual_j) = space_node
        .child(&super::elements::EXTENSION)
        .and_then(|extension| extension.child(&super::elements::MANUAL_J_INPUTS))
    else {
        return Ok(None);
    };
    if !conditioned {
        return Err(HpxmlError::InvalidField {
            path: "BuildingDetails/Zones/Zone/Spaces/Space/extension/ManualJInputs",
            system_kind: "Space",
            system_id: space_id.to_string(),
            value_received: "ManualJInputs".to_string(),
            reason: "Manual J design loads apply only to conditioned spaces".into(),
        });
    }
    let sensible_w = parse_value_with_units(
        manual_j.child(&super::elements::INTERNAL_LOADS_SENSIBLE),
        ValueKind::Power,
    )?;
    let latent_w = parse_value_with_units(
        manual_j.child(&super::elements::INTERNAL_LOADS_LATENT),
        ValueKind::Power,
    )?;
    let occupants = parse_value_with_units(
        manual_j.child(&super::elements::NUMBEROF_OCCUPANTS),
        ValueKind::Raw,
    )?;
    for (field, value) in [
        ("InternalLoadsSensible", sensible_w),
        ("InternalLoadsLatent", latent_w),
        ("NumberofOccupants", occupants),
    ] {
        if let Some(value) = value
            && (!value.is_finite() || value < 0.0)
        {
            return Err(HpxmlError::InvalidField {
                path: "BuildingDetails/Zones/Zone/Spaces/Space/extension/ManualJInputs",
                system_kind: "Space",
                system_id: space_id.to_string(),
                value_received: value.to_string(),
                reason: format!("{field} must be finite and non-negative").into(),
            });
        }
    }
    if sensible_w.is_none() && latent_w.is_none() && occupants.is_none() {
        return Ok(None);
    }
    Ok(Some(ManualJDesignInputs {
        sensible_w,
        latent_w,
        occupants,
    }))
}

impl DeclaredZones {
    /// Resolve one enclosure surface endpoint through the `<Zones>/<Spaces>`
    /// declarations.
    pub(super) fn resolve_endpoint(
        &self,
        node: &XmlNode,
        adjacency: &'static super::elements::HpxmlElement,
        attached_space: bool,
        surface_id: &str,
        side: &str,
    ) -> Result<Option<ZoneRef>, HpxmlError> {
        if attached_space && let Some(attached) = node.child(&ATTACHED_TO_SPACE) {
            let idref = attached
                .attrs
                .get("idref")
                .map(String::as_str)
                .ok_or_else(|| {
                    HpxmlError::Parse(
                        format!(
                            "surface '{surface_id}': AttachedToSpace has no idref, so its owning space cannot be resolved"
                        )
                        .into(),
                    )
                })?;
            let key = self.space_zones.get(idref).ok_or_else(|| {
                HpxmlError::Parse(
                    format!(
                        "surface '{surface_id}': AttachedToSpace idref '{idref}' matches no declared space in <Zones>/<Spaces>"
                    )
                    .into(),
                )
            })?;
            return Ok(Some(ZoneRef::Modelled(key.clone())));
        }
        let Some(label) = node.child(adjacency) else {
            return Ok(None);
        };
        let text = label.text.trim();
        let legacy = parse_zone_label(text);
        let zone_ref = match &legacy {
            ZoneType::Outdoor => ZoneRef::Outdoor,
            ZoneType::Ground => ZoneRef::Ground,
            ZoneType::Adjacent => ZoneRef::Adiabatic,
            ZoneType::Conditioned => {
                let candidates: Vec<&Zone> = self
                    .zones
                    .iter()
                    .filter(|z| {
                        z.kind == SpaceKind::Indoor && z.conditioning == Conditioning::Conditioned
                    })
                    .collect();
                match candidates.as_slice() {
                    [zone] => ZoneRef::Modelled(zone.key.clone()),
                    _ => {
                        return Err(HpxmlError::Parse(
                            format!(
                                "surface '{surface_id}': {side} adjacency '{}' is ambiguous with declared zones ({} candidates: {}); name the owning space with <AttachedToSpace idref=...>",
                                text,
                                candidates.len(),
                                candidates
                                    .iter()
                                    .map(|z| z.key.0.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                            .into(),
                        ));
                    }
                }
            }
            ZoneType::Other(raw) => {
                let norm = normalize_ascii(raw);
                let is_unconditioned_label =
                    norm.contains("condition") && !is_conditioned_label(&norm);
                let space_matched = self.space_name_zones.get(raw.trim());
                let mut candidates: Vec<&Zone> = self
                    .zones
                    .iter()
                    .filter(|z| {
                        z.kind == SpaceKind::Indoor
                            && (is_unconditioned_label
                                && z.conditioning == Conditioning::Unconditioned
                                || z.key.0 == raw.trim()
                                || z.display_name.as_deref() == Some(raw.trim())
                                || space_matched.is_some_and(|keys| keys.contains(&z.key)))
                    })
                    .collect();
                candidates.sort_by(|a, b| a.key.cmp(&b.key));
                candidates.dedup_by(|a, b| a.key == b.key);
                match candidates.as_slice() {
                    [zone] => ZoneRef::Modelled(zone.key.clone()),
                    [] => {
                        return Err(HpxmlError::Parse(
                            format!(
                                "surface '{surface_id}': {side} adjacency '{}' matches no declared zone in <Zones>",
                                text
                            )
                            .into(),
                        ));
                    }
                    _ => {
                        return Err(HpxmlError::Parse(
                            format!(
                                "surface '{surface_id}': {side} adjacency '{}' matches multiple declared zones",
                                text
                            )
                            .into(),
                        ));
                    }
                }
            }
            ZoneType::Attic | ZoneType::Garage | ZoneType::Foundation => {
                // Legacy Attic, Garage, and Foundation declarations remain
                // their own legacy zones beside declared indoor zones.
                zone_ref_from_legacy_type(&legacy)
            }
        };
        Ok(Some(zone_ref))
    }
}

/// Parse the standard HPXML v4.2 `<Zones>/<Zone>/<Spaces>/<Space>` declarations.
/// Returns `None` when the document has no `<Zones>` element, keeping the
/// legacy single-zone construction untouched.
pub(super) fn parse_declared_zones(
    details: &XmlNode,
    conditioned_floor_area_m2: f64,
    given_conditioned_volume_m3: Option<f64>,
    building_ceiling_height_m: f64,
    warnings: &mut Vec<Warning>,
) -> Result<Option<DeclaredZones>, HpxmlError> {
    let Some(zones_node) = details.child(&ZONES) else {
        return Ok(None);
    };
    let mut zones = Vec::new();
    let mut keys = std::collections::HashSet::new();
    let mut space_zones = HashMap::new();
    let mut space_name_zones = HashMap::new();
    let mut manual_j_by_zone: Vec<(ZoneKey, ManualJDesignInputs)> = Vec::new();
    let mut conditioned_spaces = 0usize;
    let mut spaces_with_sensible = 0usize;
    let mut spaces_with_latent = 0usize;
    let mut spaces_with_occupants = 0usize;
    for zone_node in zones_node.children_named(&ZONE) {
        let zone_id = element_id(zone_node).ok_or_else(|| HpxmlError::MissingField {
            path: "BuildingDetails/Zones/Zone/SystemIdentifier",
            system_kind: "Zone",
            system_id: "zone".to_string(),
            reason: "every declared zone needs a SystemIdentifier/@id for its canonical key and binding references",
        })?;
        let key = ZoneKey::from(zone_id.clone());
        if !keys.insert(key.clone()) {
            return Err(HpxmlError::Parse(
                format!("declared zone key '{zone_id}' is duplicated in <Zones>").into(),
            ));
        }
        let display_name = zone_node
            .child(&ZONE_NAME)
            .map(|n| n.text.trim().to_string())
            .filter(|name| !name.is_empty());
        let zone_type_node =
            zone_node
                .child(&HPXML_ZONE_TYPE)
                .ok_or_else(|| HpxmlError::MissingField {
                    path: "BuildingDetails/Zones/Zone/ZoneType",
                    system_kind: "Zone",
                    system_id: zone_id.clone(),
                    reason: "a declared zone must state whether it is conditioned or unconditioned",
                })?;
        let conditioning = match normalize_ascii(zone_type_node.text.trim()).as_str() {
            "conditioned" => Conditioning::Conditioned,
            "unconditioned" => Conditioning::Unconditioned,
            other => {
                return Err(HpxmlError::InvalidField {
                    path: "BuildingDetails/Zones/Zone/ZoneType",
                    system_kind: "Zone",
                    system_id: zone_id.clone(),
                    value_received: other.to_string(),
                    reason: "ZoneType must be 'conditioned' or 'unconditioned'".into(),
                });
            }
        };
        let spaces_node = zone_node.child(&SPACES).ok_or_else(|| HpxmlError::MissingField {
            path: "BuildingDetails/Zones/Zone/Spaces",
            system_kind: "Zone",
            system_id: zone_id.clone(),
            reason: "a declared zone must carry its Spaces so its floor area and volume can be aggregated",
        })?;
        let mut total_area = 0.0;
        let mut total_volume = 0.0;
        let mut space_count = 0usize;
        for space_node in spaces_node.children_named(&SPACE) {
            space_count += 1;
            let space_id = element_id(space_node)
                .unwrap_or_else(|| format!("{}_space_{}", zone_id, space_count));
            if let Some(name) = space_node
                .child(&SPACE_NAME)
                .map(|n| n.text.trim().to_string())
                .filter(|name| !name.is_empty())
            {
                space_name_zones
                    .entry(name)
                    .or_insert_with(Vec::new)
                    .push(key.clone());
            }
            if let Some(existing) = space_zones.insert(space_id.clone(), key.clone()) {
                return Err(HpxmlError::Parse(
                    if existing != key {
                        format!(
                            "space SystemIdentifier '{space_id}' is declared in more than one zone"
                        )
                    } else {
                        format!("space SystemIdentifier '{space_id}' is declared more than once")
                    }
                    .into(),
                ));
            }
            let area = parse_value_with_units(space_node.child(&FLOOR_AREA), ValueKind::Area)?
                .ok_or_else(|| HpxmlError::MissingField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/FloorArea",
                    system_kind: "Space",
                    system_id: space_id.clone(),
                    reason: "a declared space needs a FloorArea for geometry and infiltration weighting",
                })?;
            if !area.is_finite() || area <= 0.0 {
                return Err(HpxmlError::InvalidField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/FloorArea",
                    system_kind: "Space",
                    system_id: space_id.clone(),
                    value_received: area.to_string(),
                    reason: "FloorArea must be finite and positive".into(),
                });
            }
            let explicit_volume =
                parse_value_with_units(space_node.child(&VOLUME), ValueKind::Volume)?;
            let explicit_height =
                parse_value_with_units(space_node.child(&CEILING_HEIGHT), ValueKind::Length)?;
            if let Some(value) = explicit_volume
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(HpxmlError::InvalidField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/Volume",
                    system_kind: "Space",
                    system_id: space_id.clone(),
                    value_received: value.to_string(),
                    reason: "Volume must be finite and positive".into(),
                });
            }
            if let Some(value) = explicit_height
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(HpxmlError::InvalidField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/CeilingHeight",
                    system_kind: "Space",
                    system_id: space_id.clone(),
                    value_received: value.to_string(),
                    reason: "CeilingHeight must be finite and positive".into(),
                });
            }
            if let (Some(volume), Some(height)) = (explicit_volume, explicit_height) {
                let expected = area * height;
                if !expected.is_finite()
                    || (volume - expected).abs()
                        > crate::zone_manifest::GEOMETRY_CONSISTENCY_TOLERANCE
                            * expected.max(volume)
                {
                    return Err(HpxmlError::InvalidField {
                        path: "BuildingDetails/Zones/Zone/Spaces/Space/Volume",
                        system_kind: "Space",
                        system_id: space_id.clone(),
                        value_received: volume.to_string(),
                        reason: format!(
                            "Volume {volume} is inconsistent with FloorArea {area} * CeilingHeight {height} = {expected}"
                        )
                        .into(),
                    });
                }
            }
            let volume = if let Some(volume) = explicit_volume {
                volume
            } else if let Some(height) = explicit_height {
                area * height
            } else if conditioning == Conditioning::Conditioned {
                warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "space '{space_id}' declares no Volume or CeilingHeight; using the building average ceiling height {building_ceiling_height_m:.3} m"
                    ),
                ));
                area * building_ceiling_height_m
            } else {
                return Err(HpxmlError::MissingField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/Volume",
                    system_kind: "Space",
                    system_id: space_id,
                    reason: "an unconditioned floating space must declare its Volume or CeilingHeight; no building-average fallback is permitted",
                });
            };
            if !volume.is_finite() || volume <= 0.0 {
                return Err(HpxmlError::InvalidField {
                    path: "BuildingDetails/Zones/Zone/Spaces/Space/Volume",
                    system_kind: "Space",
                    system_id: space_id.clone(),
                    value_received: volume.to_string(),
                    reason: "derived space volume must be finite and positive".into(),
                });
            }
            if conditioning == Conditioning::Conditioned {
                conditioned_spaces += 1;
                if let Some(inputs) = parse_space_manual_j_inputs(space_node, &space_id, true)? {
                    if inputs.sensible_w.is_some() {
                        spaces_with_sensible += 1;
                    }
                    if inputs.latent_w.is_some() {
                        spaces_with_latent += 1;
                    }
                    if inputs.occupants.is_some() {
                        spaces_with_occupants += 1;
                    }
                    if let Some((_, aggregate)) = manual_j_by_zone
                        .iter_mut()
                        .find(|(zone_key, _)| *zone_key == key)
                    {
                        aggregate.sensible_w = match (aggregate.sensible_w, inputs.sensible_w) {
                            (Some(total), Some(value)) => Some(total + value),
                            (None, Some(value)) => Some(value),
                            (existing, None) => existing,
                        };
                        aggregate.latent_w = match (aggregate.latent_w, inputs.latent_w) {
                            (Some(total), Some(value)) => Some(total + value),
                            (None, Some(value)) => Some(value),
                            (existing, None) => existing,
                        };
                        aggregate.occupants = match (aggregate.occupants, inputs.occupants) {
                            (Some(total), Some(value)) => Some(total + value),
                            (None, Some(value)) => Some(value),
                            (existing, None) => existing,
                        };
                    } else {
                        manual_j_by_zone.push((key.clone(), inputs));
                    }
                }
            } else {
                let _ = parse_space_manual_j_inputs(space_node, &space_id, false)?;
            }
            total_area += area;
            total_volume += volume;
        }
        if space_count == 0 {
            return Err(HpxmlError::MissingField {
                path: "BuildingDetails/Zones/Zone/Spaces/Space",
                system_kind: "Zone",
                system_id: zone_id.clone(),
                reason: "a declared zone must contain at least one Space",
            });
        }
        zones.push(Zone {
            key,
            kind: SpaceKind::Indoor,
            conditioning,
            display_name,
            residual_partition_mass_area_m2: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            floor_area_m2: Some(total_area),
            volume_m3: Some(total_volume),
            height_m: Some(total_volume / total_area),
            hpxml_location: None,
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
        });
    }
    if zones.is_empty() {
        return Err(HpxmlError::Parse(
            "<Zones> declares no <Zone>; remove the empty declaration or declare zones".into(),
        ));
    }
    let conditioned_area: f64 = zones
        .iter()
        .filter(|z| z.conditioning == Conditioning::Conditioned)
        .filter_map(|z| z.floor_area_m2)
        .sum();
    if conditioned_floor_area_m2 > 0.0 {
        let relative =
            (conditioned_area - conditioned_floor_area_m2).abs() / conditioned_floor_area_m2;
        if relative > crate::zone_manifest::CONDITIONED_AREA_TOLERANCE {
            return Err(HpxmlError::InvalidField {
                path: "BuildingDetails/Zones/Zone/Spaces/Space/FloorArea",
                system_kind: "Building",
                system_id: "conditioned_floor_area".to_string(),
                value_received: conditioned_area.to_string(),
                reason: format!(
                    "declared conditioned zone floor area {conditioned_area} differs from ConditionedFloorArea {conditioned_floor_area_m2} by more than 1 percent"
                )
                .into(),
            });
        }
    }
    if let Some(building_volume) = given_conditioned_volume_m3
        && building_volume > 0.0
    {
        let conditioned_volume: f64 = zones
            .iter()
            .filter(|z| z.conditioning == Conditioning::Conditioned)
            .filter_map(|z| z.volume_m3)
            .sum();
        let relative = (conditioned_volume - building_volume).abs() / building_volume;
        if relative > crate::zone_manifest::CONDITIONED_AREA_TOLERANCE {
            return Err(HpxmlError::InvalidField {
                path: "BuildingDetails/BuildingSummary/BuildingConstruction/ConditionedBuildingVolume",
                system_kind: "Building",
                system_id: "conditioned_volume".to_string(),
                value_received: conditioned_volume.to_string(),
                reason: format!(
                    "declared conditioned zone volume {conditioned_volume} differs from ConditionedBuildingVolume {building_volume} by more than 1 percent"
                )
                .into(),
            });
        }
    }
    zones.sort_by(|a, b| {
        zone_sort_key(a)
            .cmp(&zone_sort_key(b))
            .then_with(|| a.key.cmp(&b.key))
    });
    let declared_fields = [
        ("InternalLoadsSensible", spaces_with_sensible),
        ("InternalLoadsLatent", spaces_with_latent),
        ("NumberofOccupants", spaces_with_occupants),
    ];
    let any_declared = declared_fields.iter().any(|(_, count)| *count > 0);
    if any_declared {
        for (field, count) in declared_fields {
            if count != conditioned_spaces {
                return Err(HpxmlError::Parse(
                    format!(
                        "Manual J design inputs: {field} is declared for {count} of {conditioned_spaces} conditioned spaces; provide consistent per-space Manual J values for every conditioned space or none"
                    )
                    .into(),
                ));
            }
        }
    } else {
        manual_j_by_zone.clear();
    }
    Ok(Some(DeclaredZones {
        zones,
        space_manual_j_inputs: manual_j_by_zone,
        space_zones,
        space_name_zones,
    }))
}
