//! Applying a validated `ZoneManifest` over a parsed building.

use super::*;
use hares_types::{Conditioning, HaresError, SpaceKind, ZoneKey};

use crate::hpxml::building::{
    Boundary, BoundaryType, Building, ConductiveDoorLink, Doorway, DoorwayOpening, MaterialLayer,
    Zone, zone_sort_key,
};

fn is_generated_partition_mass_boundary(boundary: &Boundary) -> bool {
    boundary.id.ends_with("interior_wall")
        && boundary.lut_boundary_name.as_deref() == Some("Interior Wall")
}

fn is_generated_furniture_boundary(boundary: &Boundary) -> bool {
    boundary.id.ends_with("_furniture")
        && matches!(
            boundary.lut_boundary_name.as_deref(),
            Some("Indoor Furniture" | "Foundation Furniture" | "Garage Furniture")
        )
}

/// Append regenerated boundaries only when every generated id is fresh; a
/// collision leaves `staged` untouched because the caller only commits it on
/// success.
fn extend_generated_boundaries(
    staged: &mut Vec<Boundary>,
    existing_ids: &mut std::collections::BTreeSet<String>,
    generated: Vec<Boundary>,
) -> Result<(), HaresError> {
    for boundary in &generated {
        if !existing_ids.insert(boundary.id.clone()) {
            return Err(HaresError::Dwelling(format!(
                "generated boundary id '{}' duplicates an existing boundary id",
                boundary.id
            )));
        }
    }
    staged.extend(generated);
    Ok(())
}

/// Apply a validated manifest over a parsed [`Building`].
///
/// A manifest with `zones` replaces the building's indoor zones (retaining
/// any legacy non-indoor attic, garage, or foundation zones), attaches the
/// previous indoor envelope to the host zone, materializes explicit
/// partitions and doorways, and records the occupancy assignments. The
/// overlay preserves the manifest's declared zone identities; equivalent
/// one-zone normalization happens at the dwelling composition boundary after
/// equipment resolution, when the building, manifest references, and resolved
/// equipment zone keys are normalized together. An empty manifest leaves the
/// building untouched and returns `Ok(())`.
pub fn apply_zone_manifest(
    building: &mut Building,
    manifest: &ZoneManifest,
) -> Result<(), HaresError> {
    manifest.validate()?;
    if manifest.zones.is_empty() {
        return Ok(());
    }
    if manifest.apportion_by_floor_area && building.is_multi_zone() {
        return Err(HaresError::Dwelling(
            "apportion_by_floor_area is only supported when splitting a single-zone HPXML source; the input building is already multi-zone"
                .to_string(),
        ));
    }
    let mut staged = building.clone();
    let old_indoor: Vec<Zone> = staged
        .zones
        .iter()
        .filter(|zone| zone.kind == SpaceKind::Indoor)
        .cloned()
        .collect();
    let old_indoor_keys: Vec<ZoneKey> = old_indoor.iter().map(|zone| zone.key.clone()).collect();
    let host_key = manifest
        .conditioned_host_key()
        .or_else(|| manifest.zones.first().map(|zone| &zone.key))
        .cloned()
        .expect("zones is non-empty");

    // Conditioned floor area check against the existing conditioned zone
    // when the overlay partitions an existing building.
    let existing_indoor_area: f64 = old_indoor
        .iter()
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    let declared_indoor_area: f64 = manifest
        .zones
        .iter()
        .filter(|zone| zone.kind == SpaceKind::Indoor)
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    let declared_total_area: f64 = manifest
        .zones
        .iter()
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    if existing_indoor_area > 0.0 && declared_total_area > 0.0 {
        // Additional non-indoor zones are valid, and reclassifying part of
        // the source's indoor area as attic, garage, or foundation preserves
        // the total. Reject unexplained indoor growth or net area loss rather
        // than requiring indoor area to stay identical in either direction.
        if declared_indoor_area - existing_indoor_area
            > CONDITIONED_AREA_TOLERANCE * existing_indoor_area
        {
            return Err(HaresError::Dwelling(format!(
                "zone manifest indoor floor area {declared_indoor_area} exceeds the building indoor floor area {existing_indoor_area} by more than 1 percent"
            )));
        }
        if existing_indoor_area - declared_total_area
            > CONDITIONED_AREA_TOLERANCE * existing_indoor_area
        {
            return Err(HaresError::Dwelling(format!(
                "zone manifest total floor area {declared_total_area} is below the building indoor floor area {existing_indoor_area} by more than 1 percent"
            )));
        }
    }

    // Reject manifest keys that collide with retained legacy non-indoor
    // zones before mutating the building: overwriting one would detach the
    // legacy envelope boundaries referencing that key.
    for mz in &manifest.zones {
        if let Some(retained) = staged
            .zones
            .iter()
            .find(|zone| zone.kind != SpaceKind::Indoor && zone.key == mz.key)
        {
            let kind = match retained.kind {
                SpaceKind::Indoor => "indoor",
                SpaceKind::Attic => "attic",
                SpaceKind::Garage => "garage",
                SpaceKind::Foundation => "foundation",
            };
            return Err(HaresError::Dwelling(format!(
                "zone manifest zone '{}' collides with the retained legacy {kind} zone of the same key",
                mz.key
            )));
        }
    }

    let single_indoor = manifest.zones.len() == 1 && old_indoor.len() == 1;
    let existing_single = old_indoor.first();
    let mut new_zones = Vec::with_capacity(manifest.zones.len());
    for mz in &manifest.zones {
        let inherit = if single_indoor { existing_single } else { None };
        let floor_area = mz
            .floor_area_m2
            .or_else(|| inherit.and_then(|zone| zone.floor_area_m2))
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "zone manifest zone '{}' must declare floor_area_m2",
                    mz.key
                ))
            })?;
        let inherited_height = inherit.and_then(|zone| zone.height_m);
        let inherited_volume = inherit.and_then(|zone| zone.volume_m3);
        let floor_area_changed = inherit
            .and_then(|zone| zone.floor_area_m2)
            .is_some_and(|inherited| inherited != floor_area);
        let height = mz
            .height_m
            .or_else(|| mz.volume_m3.map(|volume| volume / floor_area))
            .or(inherited_height)
            .or_else(|| inherited_volume.map(|volume| volume / floor_area))
            .or_else(|| {
                (mz.conditioning == Conditioning::Conditioned).then_some(staged.ceiling_height_m)
            });
        let volume = mz
            .volume_m3
            .or_else(|| mz.height_m.map(|height| floor_area * height))
            .or_else(|| {
                if floor_area_changed {
                    height.map(|height| floor_area * height)
                } else {
                    inherited_volume
                }
            })
            .or_else(|| height.map(|height| floor_area * height))
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "zone manifest zone '{}' is unconditioned and declares no volume_m3 or height_m; a floating unconditioned zone needs explicit geometry",
                    mz.key
                ))
            })?;
        if !volume.is_finite() || volume <= 0.0 {
            return Err(HaresError::Dwelling(format!(
                "zone manifest zone '{}': derived volume_m3 {volume} must be finite and positive",
                mz.key
            )));
        }
        let height = height.unwrap_or(volume / floor_area);
        if !height.is_finite() || height <= 0.0 {
            return Err(HaresError::Dwelling(format!(
                "zone manifest zone '{}': derived height_m {height} must be finite and positive",
                mz.key
            )));
        }
        // Re-validate the final resolved triple so inherited or derived
        // components obey the same invariant as fully declared zones.
        validate_geometry_consistency(&mz.key, floor_area, height, volume)?;
        new_zones.push(Zone {
            key: mz.key.clone(),
            kind: mz.kind,
            conditioning: mz.conditioning,
            display_name: mz.display_name.clone(),
            residual_partition_mass_area_m2: mz
                .residual_partition_mass_area_m2
                .or_else(|| inherit.and_then(|zone| zone.residual_partition_mass_area_m2)),
            infiltration_weight: mz.infiltration_weight,
            ventilation_flow_m3_s: mz.ventilation_flow_m3_s,
            ventilation_schedule_column: mz.ventilation_schedule_column.clone(),
            heating_setpoint_c: ZoneManifest::zone_heating_setpoint_c(mz),
            cooling_setpoint_c: ZoneManifest::zone_cooling_setpoint_c(mz),
            floor_area_m2: Some(floor_area),
            volume_m3: Some(volume),
            height_m: Some(height),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            hpxml_location: None,
        });
    }

    // Carry the previous host zone's ducts onto the new host zone when the
    // previous indoor zone is replaced.
    let mut host_ducts = Vec::new();
    if let Some(old_host) = old_indoor
        .iter()
        .find(|zone| zone.key == host_key)
        .or_else(|| {
            old_indoor
                .iter()
                .find(|zone| zone.conditioning == Conditioning::Conditioned)
        })
        .or_else(|| old_indoor.first())
    {
        host_ducts = old_host.duct_systems.clone();
    }
    if let Some(host) = new_zones.iter_mut().find(|zone| zone.key == host_key) {
        host.duct_systems = host_ducts;
    }

    // Remap Manual J design inputs through the overlay identity mapping
    // before mutating the building; an incompatible overlay fails closed.
    let remapped_manual_j =
        remap_manual_j_inputs(&old_indoor, &new_zones, &staged.space_manual_j_inputs)?;

    // Retain non-indoor zones and append the manifest's indoor zones.
    staged.zones.retain(|zone| zone.kind != SpaceKind::Indoor);
    staged.zones.extend(new_zones);
    staged.zones.sort_by(|a, b| {
        zone_sort_key(a)
            .cmp(&zone_sort_key(b))
            .then_with(|| a.key.cmp(&b.key))
    });

    // Remap existing indoor endpoints to the new host zone unless the
    // manifest declares the same key.
    let declared_keys: std::collections::BTreeSet<ZoneKey> =
        manifest.zones.iter().map(|zone| zone.key.clone()).collect();
    let remap = |endpoint: &mut hares_types::ZoneRef| {
        if let hares_types::ZoneRef::Modelled(key) = endpoint
            && !declared_keys.contains(key)
            && old_indoor_keys.contains(key)
        {
            *key = host_key.clone();
        }
    };
    for boundary in &mut staged.boundaries {
        remap(&mut boundary.interior);
        remap(&mut boundary.exterior);
    }
    // Recompute attached wall ids on the new zones from the remapped boundaries.
    for zone in &mut staged.zones {
        zone.attached_wall_ids.clear();
    }
    for boundary in &staged.boundaries {
        if !matches!(
            boundary.boundary_type,
            BoundaryType::Wall | BoundaryType::FoundationWall
        ) {
            continue;
        }
        for endpoint in [&boundary.interior, &boundary.exterior] {
            if let Some(key) = endpoint.as_modelled_key()
                && let Some(zone) = staged.zones.iter_mut().find(|zone| zone.key == *key)
                && !zone.attached_wall_ids.iter().any(|id| id == &boundary.id)
            {
                zone.attached_wall_ids.push(boundary.id.clone());
            }
        }
    }

    // Remove the auto-generated partition-mass and furniture boundaries so
    // they can be regenerated against the manifest's zones, explicit
    // partitions, and residual partition-mass areas.
    let had_generated_partition = staged
        .boundaries
        .iter()
        .any(is_generated_partition_mass_boundary);
    let had_generated_furniture = staged
        .boundaries
        .iter()
        .any(is_generated_furniture_boundary);
    staged
        .boundaries
        .retain(|boundary| !is_generated_partition_mass_boundary(boundary));
    staged
        .boundaries
        .retain(|boundary| !is_generated_furniture_boundary(boundary));

    // Explicit inter-zone partitions become two-sided Wall boundaries.
    let mut existing_ids: std::collections::BTreeSet<String> =
        staged.boundaries.iter().map(|b| b.id.clone()).collect();
    for (index, partition) in manifest.partitions.iter().enumerate() {
        let id = match &partition.id {
            Some(id) if !id.trim().is_empty() => id.clone(),
            _ => format!(
                "partition-{}-{}-{}",
                partition.zone_a, partition.zone_b, index
            ),
        };
        if !existing_ids.insert(id.clone()) {
            return Err(HaresError::Dwelling(format!(
                "manifest partition id '{id}' duplicates an existing boundary id"
            )));
        }
        let material_layers: Vec<MaterialLayer> = partition
            .material_layers
            .iter()
            .map(|layer| MaterialLayer {
                thickness_m: layer.thickness_m,
                conductivity_w_m_k: layer.conductivity_w_m_k,
                density_kg_m3: layer.density_kg_m3,
                specific_heat_j_kg_k: layer.specific_heat_j_kg_k,
            })
            .collect();
        let construction_only = material_layers.is_empty()
            && partition.r_value_m2_k_w.is_none()
            && partition.construction.is_some();
        let derived_r = if material_layers.is_empty() {
            partition.r_value_m2_k_w.unwrap_or(0.0)
        } else {
            material_layers
                .iter()
                .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
                .sum()
        };
        let r_value = partition.r_value_m2_k_w.unwrap_or(derived_r);
        let r_value_layers = if partition.material_layers.is_empty() {
            vec![r_value]
        } else {
            material_layers
                .iter()
                .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
                .collect()
        };
        staged.boundaries.push(Boundary {
            id,
            boundary_type: BoundaryType::Wall,
            area_m2: partition.area_m2,
            azimuth_deg: partition.azimuth_deg,
            assembly_r_value_m2_k_w: if construction_only {
                None
            } else {
                Some(r_value)
            },
            r_value_layers_m2_k_w: if construction_only {
                Vec::new()
            } else {
                r_value_layers
            },
            interior: hares_types::ZoneRef::Modelled(partition.zone_a.clone()),
            exterior: hares_types::ZoneRef::Modelled(partition.zone_b.clone()),
            material_layers,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: partition.solar_absorptance,
            emittance: partition.emittance,
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: partition.construction.clone(),
            partition_finish: None,
            conductive_door_link: None,
            exterior_override: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        });
    }

    // Regenerate partition wall mass for the manifest zones and explicit
    // partitions whenever the source building carried generated partition
    // mass or the manifest declares explicit residual zone areas.
    let manifest_has_residual = manifest
        .zones
        .iter()
        .any(|zone| zone.residual_partition_mass_area_m2.is_some());
    let hpxml_enclosure = staged
        .details_xml
        .path(&[&crate::hpxml::elements::ENCLOSURE])
        .is_some();
    if had_generated_partition
        || manifest_has_residual
        || (hpxml_enclosure && !manifest.partitions.is_empty())
    {
        let conditioned_area: f64 = staged
            .zones
            .iter()
            .filter(|zone| {
                zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
            })
            .filter_map(|zone| zone.floor_area_m2)
            .sum();
        let budget = if conditioned_area > 0.0 {
            let partition = crate::hpxml::partition_wall_mass::parse_partition_wall_mass(
                &staged.details_xml,
                existing_indoor_area.max(conditioned_area),
            )
            .map_err(|err| HaresError::Dwelling(format!("partition wall mass: {err}")))?;
            if let Some(warning) = partition.warning {
                staged.parse_warnings.push(warning);
            }
            (partition.area_m2 > 0.0).then_some(crate::hpxml::thermal_mass::PartitionMassBudget {
                area_m2: partition.area_m2,
                finish: partition.partition_finish,
            })
        } else {
            None
        };
        let generated = crate::hpxml::thermal_mass::generate_partition_wall_mass_boundaries(
            &staged.zones,
            &staged.boundaries,
            budget,
        )
        .map_err(|err| HaresError::Dwelling(format!("partition wall mass: {err}")))?;
        extend_generated_boundaries(&mut staged.boundaries, &mut existing_ids, generated)?;
    }
    if had_generated_furniture {
        let furniture_fraction = staged
            .details_xml
            .path(&[
                &crate::hpxml::elements::ENCLOSURE,
                &crate::hpxml::elements::EXTENSION,
                &crate::hpxml::elements::FURNITURE_MASS,
                &crate::hpxml::elements::AREA_FRACTION,
            ])
            .map(crate::hpxml::building::XmlNode::text_as_f64)
            .transpose()
            .map_err(|err| HaresError::Dwelling(format!("furniture mass: {err}")))?;
        let generated = crate::hpxml::thermal_mass::generate_furniture_boundaries(
            &staged.zones,
            furniture_fraction,
        );
        extend_generated_boundaries(&mut staged.boundaries, &mut existing_ids, generated)?;
    }

    // Explicit doorways record the runtime buoyancy connections and link
    // constant-open doorways to their conductive Door boundary.
    staged.doorways.clear();
    let mut linked_doors = std::collections::BTreeSet::new();
    for doorway in &manifest.doorways {
        if let Some(fraction) = doorway.open_fraction
            && let Some(door_id) = doorway.door_id.as_deref()
        {
            if !linked_doors.insert(door_id.to_string()) {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': door_id '{}' is already linked by another doorway",
                    doorway.connection_id, door_id
                )));
            }
            let door = staged
                .boundaries
                .iter_mut()
                .find(|boundary| boundary.id == door_id)
                .ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "doorway '{}': door_id '{}' matches no boundary",
                        doorway.connection_id, door_id
                    ))
                })?;
            if door.boundary_type != BoundaryType::Door {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': door_id '{}' names a {:?} boundary, not a Door",
                    doorway.connection_id, door_id, door.boundary_type
                )));
            }
            let connects_declared_zones = match (&door.interior, &door.exterior) {
                (
                    hares_types::ZoneRef::Modelled(interior),
                    hares_types::ZoneRef::Modelled(exterior),
                ) => {
                    (*interior == doorway.zone_a && *exterior == doorway.zone_b)
                        || (*interior == doorway.zone_b && *exterior == doorway.zone_a)
                }
                _ => false,
            };
            if !connects_declared_zones {
                return Err(HaresError::Dwelling(format!(
                    "doorway '{}': door_id '{}' connects zones '{}' and '{}' (modelled endpoints {:?} and {:?}), not the doorway's declared zones '{}' and '{}'",
                    doorway.connection_id,
                    door_id,
                    doorway.zone_a,
                    doorway.zone_b,
                    door.interior,
                    door.exterior,
                    doorway.zone_a,
                    doorway.zone_b,
                )));
            }
            door.conductive_door_link = Some(ConductiveDoorLink::Constant {
                open_fraction: fraction,
            });
        }
        let opening = match doorway.open_fraction {
            Some(fraction) => DoorwayOpening::Constant(fraction),
            None => {
                if let Some(column) = doorway.schedule_column.as_ref() {
                    DoorwayOpening::ScheduleColumn(column.clone())
                } else if let Some(schedule) = doorway.schedule.clone() {
                    DoorwayOpening::ScheduleConfig(Box::new(schedule))
                } else {
                    unreachable!("validated doorway declares an open fraction or schedule")
                }
            }
        };
        staged.doorways.push(Doorway {
            connection_id: doorway.connection_id.clone(),
            zone_a: doorway.zone_a.clone(),
            zone_b: doorway.zone_b.clone(),
            width_m: doorway.width_m,
            height_m: doorway.height_m,
            discharge_coefficient: doorway.discharge_coeff,
            opening,
            permanent_opening: doorway.permanent_opening,
            sizing_open_fraction: doorway.sizing_open_fraction,
        });
    }
    let occupancy_bindings = manifest.resolved_occupancy()?;
    let conditioned_zones: Vec<&Zone> = staged
        .zones
        .iter()
        .filter(|zone| {
            zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
        })
        .collect();
    if conditioned_zones.is_empty() {
        return Err(HaresError::Dwelling(
            "zone manifest must declare at least one conditioned indoor zone to derive the building conditioned volume and ceiling height"
                .to_string(),
        ));
    }
    let conditioned_floor_area: f64 = conditioned_zones
        .iter()
        .filter_map(|zone| zone.floor_area_m2)
        .sum();
    let conditioned_volume: f64 = conditioned_zones
        .iter()
        .filter_map(|zone| zone.volume_m3)
        .sum();
    if !conditioned_floor_area.is_finite()
        || conditioned_floor_area <= 0.0
        || !conditioned_volume.is_finite()
        || conditioned_volume <= 0.0
    {
        return Err(HaresError::Dwelling(format!(
            "zone manifest derived conditioned building geometry is invalid (conditioned volume {conditioned_volume} m3, conditioned floor area {conditioned_floor_area} m2); conditioned indoor zones need finite positive geometry"
        )));
    }
    staged.conditioned_volume_m3 = conditioned_volume;
    staged.ceiling_height_m = conditioned_volume / conditioned_floor_area;
    staged.occupancy_bindings = occupancy_bindings;
    staged.space_manual_j_inputs = remapped_manual_j;
    staged.has_zone_manifest = true;
    *building = staged;
    Ok(())
}

/// Remap retained Manual J design inputs onto the overlay's conditioned
/// zones. Identity-preserving overlays keep their keys; a single-zone
/// rename maps to the sole new conditioned zone. Any other mismatch fails
/// closed so user-declared design loads are never silently dropped.
fn remap_manual_j_inputs(
    old_indoor: &[Zone],
    new_zones: &[Zone],
    inputs: &[(ZoneKey, crate::hpxml::building::ManualJDesignInputs)],
) -> Result<Vec<(ZoneKey, crate::hpxml::building::ManualJDesignInputs)>, HaresError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let new_conditioned: std::collections::BTreeSet<ZoneKey> = new_zones
        .iter()
        .filter(|zone| {
            zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
        })
        .map(|zone| zone.key.clone())
        .collect();
    let sole_new_key = if old_indoor.len() == 1 && new_conditioned.len() == 1 {
        new_conditioned.iter().next().cloned()
    } else {
        None
    };
    let mut remapped = Vec::with_capacity(inputs.len());
    let mut seen = std::collections::BTreeSet::new();
    for (old_key, design) in inputs {
        let target = if new_conditioned.contains(old_key) {
            old_key.clone()
        } else if old_indoor.len() == 1
            && old_indoor[0].key == *old_key
            && let Some(sole) = &sole_new_key
        {
            sole.clone()
        } else {
            return Err(HaresError::Dwelling(format!(
                "zone manifest cannot place Manual J design inputs for conditioned zone '{old_key}': the overlay does not preserve that zone unambiguously"
            )));
        };
        if !seen.insert(target.clone()) {
            return Err(HaresError::Dwelling(format!(
                "zone manifest maps more than one Manual J design input record onto zone '{target}'"
            )));
        }
        remapped.push((target, *design));
    }
    for key in &new_conditioned {
        if !seen.contains(key) {
            return Err(HaresError::Dwelling(format!(
                "zone manifest introduces conditioned zone '{key}' without a Manual J design input record; declare Manual J inputs for every conditioned space or none"
            )));
        }
    }
    Ok(remapped)
}
