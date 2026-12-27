//! Auto-generated internal thermal-mass boundaries: partition wall mass and
//! furniture.
//!
//! A whole-building partition-mass budget comes from
//! `<PartitionWallMass>/<AreaFraction>` over the conditioned floor area. An
//! explicit inter-zone partition of one-face area `A` already carries the
//! thermal mass of both its faces, and the partition-mass budget counts both
//! sides, so each explicit inter-zone partition consumes `2A` of the budget.
//! The non-negative remainder is distributed by floor area across the indoor
//! zones, or replaced by explicit per-zone residual areas when the input
//! supplies them. An overdraw fails closed instead of clamping to zero, which
//! would silently hide double-counted thermal mass.

use hares_types::{Conditioning, SpaceKind, ZoneRef};

use super::HpxmlError;
use super::building::{Boundary, BoundaryType, Zone};
use super::partition_wall_mass::PartitionWallFinish;

/// The tolerance for treating a partition-mass overdraft as floating-point
/// roundoff rather than a configuration error [m2].
const PARTITION_OVERDRAW_TOLERANCE_M2: f64 = 1e-9;

/// The furniture mass area fraction for conditioned indoor space.
const INDOOR_FURNITURE_FRACTION: f64 = 0.4;
/// The furniture mass area fraction for a foundation zone.
const FOUNDATION_FURNITURE_FRACTION: f64 = 0.4;
/// The furniture mass area fraction for a garage zone.
const GARAGE_FURNITURE_FRACTION: f64 = 0.1;

/// The resolved whole-building partition wall mass target and its finish.
pub(crate) struct PartitionMassBudget {
    /// The total partition wall area [m2] the building's partition-mass
    /// declaration allocates across both faces of all interior partitions.
    pub(crate) area_m2: f64,
    /// The non-default interior finish the auto-generated partition mass
    /// boundaries carry, or `None` for the shipped `Interior Wall` row.
    pub(crate) finish: Option<PartitionWallFinish>,
}

fn rank(zone: &Zone) -> u8 {
    match (zone.kind, zone.conditioning) {
        (SpaceKind::Indoor, _) => 0,
        (SpaceKind::Foundation, _) => 1,
        (SpaceKind::Garage, _) => 2,
        (SpaceKind::Attic, _) => 3,
    }
}

fn sorted_zones(zones: &[Zone]) -> Vec<&Zone> {
    let mut sorted: Vec<&Zone> = zones.iter().collect();
    sorted.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.key.cmp(&b.key)));
    sorted
}

/// Whether `boundary` is an explicit opaque partition between two distinct
/// modelled indoor zones. Fenestration and doors are openings in a partition
/// rather than partition wall mass.
fn is_explicit_indoor_partition(boundary: &Boundary, zones: &[Zone]) -> bool {
    if matches!(
        boundary.boundary_type,
        BoundaryType::Window | BoundaryType::Skylight | BoundaryType::Door
    ) || boundary.area_m2 <= 0.0
    {
        return false;
    }
    let (ZoneRef::Modelled(a), ZoneRef::Modelled(b)) = (&boundary.interior, &boundary.exterior)
    else {
        return false;
    };
    if a == b {
        return false;
    }
    let is_indoor = |key: &hares_types::ZoneKey| {
        zones
            .iter()
            .find(|zone| zone.key == *key)
            .is_some_and(|zone| zone.kind == SpaceKind::Indoor)
    };
    is_indoor(a) && is_indoor(b)
}

fn mass_boundary(
    id: String,
    zone: &Zone,
    area_m2: f64,
    lut_name: &str,
    partition_finish: Option<PartitionWallFinish>,
) -> Boundary {
    let zone_ref = zone.zone_ref();
    Boundary {
        id,
        boundary_type: BoundaryType::Wall,
        area_m2,
        azimuth_deg: None,
        assembly_r_value_m2_k_w: None,
        r_value_layers_m2_k_w: Vec::new(),
        interior: zone_ref.clone(),
        exterior: zone_ref,
        material_layers: Vec::new(),
        construction_type: None,
        finish_type: None,
        insulation_details: None,
        has_radiant_barrier: false,
        solar_absorptance: None,
        emittance: None,
        lut_boundary_name: Some(lut_name.to_string()),
        partition_finish,
        conductive_door_link: None,
        exterior_override: None,
        floor_or_ceiling: None,
        tilt_deg: Some(90.0),
        framing_factor: None,
        perimeter_m: None,
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: None,
        slab_spec: None,
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
    }
}

/// Generate the auto-generated partition wall mass boundaries.
///
/// The budget target minus twice the explicit inter-zone partition area is
/// the remaining auto-generated area. When any indoor zone carries an explicit
/// residual partition-mass area, every indoor zone must carry one; those areas
/// replace the floor-area distribution and may not exceed the remaining
/// budget. Otherwise the remainder is split across the indoor zones by floor
/// area. A negative remainder beyond floating-point tolerance fails closed.
pub(crate) fn generate_partition_wall_mass_boundaries(
    zones: &[Zone],
    explicit_boundaries: &[Boundary],
    budget: Option<PartitionMassBudget>,
) -> Result<Vec<Boundary>, HpxmlError> {
    let Some(budget) = budget else {
        return Ok(Vec::new());
    };
    if !(budget.area_m2.is_finite() && budget.area_m2 >= 0.0) {
        return Err(HpxmlError::Parse(
            format!(
                "partition wall mass target area must be finite and non-negative, got {} m2",
                budget.area_m2
            )
            .into(),
        ));
    }

    let indoor: Vec<&Zone> = sorted_zones(zones)
        .into_iter()
        .filter(|zone| zone.kind == SpaceKind::Indoor)
        .collect();
    if indoor.is_empty() {
        return Ok(Vec::new());
    }

    let explicit_area_m2: f64 = explicit_boundaries
        .iter()
        .filter(|boundary| is_explicit_indoor_partition(boundary, zones))
        .map(|boundary| boundary.area_m2)
        .sum();
    let remaining_m2 = budget.area_m2 - 2.0 * explicit_area_m2;
    if remaining_m2 < -PARTITION_OVERDRAW_TOLERANCE_M2 {
        return Err(HpxmlError::Parse(
            format!(
                "partition wall mass budget overdraw: the declared target is {:.6} m2, \
                 explicit inter-zone partitions add {:.6} m2 of one-face area and consume \
                 {:.6} m2 of the budget (both faces), leaving {:.6} m2; reduce the explicit \
                 partition area or increase the partition wall mass allocation",
                budget.area_m2,
                explicit_area_m2,
                2.0 * explicit_area_m2,
                remaining_m2
            )
            .into(),
        ));
    }
    let remaining_m2 = remaining_m2.max(0.0);

    let explicit_residual: Vec<Option<f64>> = indoor
        .iter()
        .map(|zone| zone.residual_partition_mass_area_m2)
        .collect();
    let any_explicit = explicit_residual.iter().any(Option::is_some);
    let mut zone_areas: Vec<f64> = Vec::with_capacity(indoor.len());
    if any_explicit {
        let mut total_explicit = 0.0;
        for (zone, residual) in indoor.iter().zip(explicit_residual.iter()) {
            let Some(area) = residual else {
                return Err(HpxmlError::Parse(
                    format!(
                        "zone '{}': explicit residual partition mass areas must be supplied for \
                         every indoor zone or for none; '{}' leaves the residual area unset",
                        zone.key, zone.key
                    )
                    .into(),
                ));
            };
            if !(area.is_finite() && *area >= 0.0) {
                return Err(HpxmlError::Parse(
                    format!(
                        "zone '{}': residual partition mass area must be finite and non-negative, \
                         got {area} m2",
                        zone.key
                    )
                    .into(),
                ));
            }
            total_explicit += *area;
            zone_areas.push(*area);
        }
        if total_explicit - remaining_m2 > PARTITION_OVERDRAW_TOLERANCE_M2 {
            return Err(HpxmlError::Parse(
                format!(
                    "partition wall mass budget overdraw: explicit residual partition areas total \
                     {total_explicit:.6} m2 but only {remaining_m2:.6} m2 remains after \
                     subtracting {:.6} m2 for explicit inter-zone partitions",
                    2.0 * explicit_area_m2
                )
                .into(),
            ));
        }
    } else if remaining_m2 > 0.0 {
        if indoor.len() == 1 {
            zone_areas.push(remaining_m2);
        } else {
            let total_floor_area: f64 = indoor
                .iter()
                .map(|zone| zone.floor_area_m2.unwrap_or(0.0).max(0.0))
                .sum();
            if !(total_floor_area.is_finite() && total_floor_area > 0.0) {
                return Err(HpxmlError::Parse(
                    format!(
                        "cannot distribute {remaining_m2:.6} m2 of partition wall mass across the \
                         indoor zones: their total floor area is {total_floor_area} m2; declare \
                         floor areas or explicit per-zone residual partition mass areas"
                    )
                    .into(),
                ));
            }
            for zone in &indoor {
                let floor_area = zone.floor_area_m2.unwrap_or(0.0).max(0.0);
                zone_areas.push(remaining_m2 * floor_area / total_floor_area);
            }
        }
    } else {
        zone_areas.resize(indoor.len(), 0.0);
    }

    let multi_zone = super::building::is_multi_zone_parts(zones, explicit_boundaries);
    let mut generated = Vec::new();
    for (zone, area_m2) in indoor.iter().zip(zone_areas.iter()) {
        if *area_m2 <= 0.0 {
            continue;
        }
        let id = if multi_zone {
            format!("{}_interior_wall", zone.key.0)
        } else {
            "interior_wall".to_string()
        };
        generated.push(mass_boundary(
            id,
            zone,
            *area_m2,
            "Interior Wall",
            budget.finish,
        ));
    }
    Ok(generated)
}

/// Generate the auto-generated furniture mass boundaries for every zone that
/// carries furniture mass: indoor spaces (conditioned and floating
/// unconditioned), foundations, and garages. Attics carry none.
///
/// The `FurnitureMass/AreaFraction` override applies only to conditioned
/// indoor zones; a floating unconditioned indoor room keeps the default
/// indoor fraction. Multi-zone boundary IDs are scoped by canonical zone key;
/// single-zone boundaries keep their legacy derived-zone IDs.
pub(crate) fn generate_furniture_boundaries(
    zones: &[Zone],
    furniture_fraction_override: Option<f64>,
) -> Vec<Boundary> {
    let multi_zone = super::building::is_multi_zone_parts(zones, &[]);
    let mut generated = Vec::new();
    for zone in sorted_zones(zones) {
        let (lut_name, default_fraction) = match (zone.kind, zone.conditioning) {
            (SpaceKind::Indoor, _) => ("Indoor Furniture", INDOOR_FURNITURE_FRACTION),
            (SpaceKind::Foundation, _) => ("Foundation Furniture", FOUNDATION_FURNITURE_FRACTION),
            (SpaceKind::Garage, _) => ("Garage Furniture", GARAGE_FURNITURE_FRACTION),
            (SpaceKind::Attic, _) => continue,
        };
        let fraction =
            if zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned {
                furniture_fraction_override.unwrap_or(default_fraction)
            } else {
                default_fraction
            };
        let Some(floor_area) = zone.floor_area_m2 else {
            continue;
        };
        let furniture_area = floor_area * fraction;
        if furniture_area > 0.0 {
            let key = if multi_zone {
                zone.key.0.clone()
            } else {
                super::building::zone_key(&zone.derived_zone_type())
            };
            generated.push(mass_boundary(
                format!("{key}_furniture"),
                zone,
                furniture_area,
                lut_name,
                None,
            ));
        }
    }
    generated
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::{ZoneKey, ZoneRef};

    fn zone(key: &str, kind: SpaceKind, conditioning: Conditioning, area: f64) -> Zone {
        Zone {
            key: ZoneKey::from(key),
            kind,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(area),
            volume_m3: Some(area * 2.5),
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

    fn partition(id: &str, a: &str, b: &str, area_m2: f64) -> Boundary {
        Boundary {
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: ZoneRef::modelled(a),
            exterior: ZoneRef::modelled(b),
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
            exterior_override: None,
        exterior_override: None,
            floor_or_ceiling: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    #[test]
    fn legacy_single_zone_budget_keeps_the_legacy_boundary_id() {
        let zones = vec![zone(
            "conditioned",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
            100.0,
        )];
        let generated = generate_partition_wall_mass_boundaries(
            &zones,
            &[],
            Some(PartitionMassBudget {
                area_m2: 60.0,
                finish: None,
            }),
        )
        .expect("the budget plans");
        assert_eq!(generated.len(), 1);
        assert_eq!(generated[0].id, "interior_wall");
        assert_eq!(generated[0].area_m2, 60.0);
        assert_eq!(generated[0].interior, ZoneRef::modelled("conditioned"));
    }

    #[test]
    fn explicit_interzone_partition_consumes_twice_its_face_area() {
        let zones = vec![
            zone("a", SpaceKind::Indoor, Conditioning::Conditioned, 60.0),
            zone("b", SpaceKind::Indoor, Conditioning::Unconditioned, 40.0),
        ];
        let explicit = vec![partition("partition", "a", "b", 10.0)];
        let generated = generate_partition_wall_mass_boundaries(
            &zones,
            &explicit,
            Some(PartitionMassBudget {
                area_m2: 100.0,
                finish: None,
            }),
        )
        .expect("the budget nets the explicit partition");
        assert_eq!(generated.len(), 2);
        assert_eq!(generated[0].id, "a_interior_wall");
        assert_eq!(generated[1].id, "b_interior_wall");
        assert!((generated[0].area_m2 - 48.0).abs() < 1e-12);
        assert!((generated[1].area_m2 - 32.0).abs() < 1e-12);
        let total: f64 = generated.iter().map(|bd| bd.area_m2).sum();
        assert!((total - 80.0).abs() < 1e-12);
    }

    #[test]
    fn partition_mass_overdraw_fails_closed() {
        let zones = [
            zone("a", SpaceKind::Indoor, Conditioning::Conditioned, 60.0),
            zone("b", SpaceKind::Indoor, Conditioning::Unconditioned, 40.0),
        ];
        let explicit = vec![partition("partition", "a", "b", 10.0)];
        let err = generate_partition_wall_mass_boundaries(
            &zones,
            &explicit,
            Some(PartitionMassBudget {
                area_m2: 15.0,
                finish: None,
            }),
        )
        .expect_err("2 x 10 m2 overdraws a 15 m2 budget");
        let message = err.to_string();
        assert!(message.contains("overdraw"), "{message}");
        assert!(message.contains("15.000000"), "{message}");
        assert!(message.contains("-5.000000"), "{message}");
    }

    #[test]
    fn explicit_residual_partition_areas_replace_the_floor_area_distribution() {
        let mut a = zone("a", SpaceKind::Indoor, Conditioning::Conditioned, 60.0);
        a.residual_partition_mass_area_m2 = Some(12.0);
        let mut b = zone("b", SpaceKind::Indoor, Conditioning::Unconditioned, 40.0);
        b.residual_partition_mass_area_m2 = Some(8.0);
        let generated = generate_partition_wall_mass_boundaries(
            &[a, b],
            &[],
            Some(PartitionMassBudget {
                area_m2: 100.0,
                finish: None,
            }),
        )
        .expect("explicit residual areas are honored");
        assert_eq!(generated[0].area_m2, 12.0);
        assert_eq!(generated[1].area_m2, 8.0);
    }

    #[test]
    fn explicit_residual_area_requires_every_indoor_zone() {
        let mut a = zone("a", SpaceKind::Indoor, Conditioning::Conditioned, 60.0);
        a.residual_partition_mass_area_m2 = Some(12.0);
        let b = zone("b", SpaceKind::Indoor, Conditioning::Unconditioned, 40.0);
        let err = generate_partition_wall_mass_boundaries(
            &[a, b],
            &[],
            Some(PartitionMassBudget {
                area_m2: 100.0,
                finish: None,
            }),
        )
        .expect_err("a partial explicit residual specification must fail closed");
        assert!(err.to_string().contains("every indoor zone"), "{err}");
    }

    #[test]
    fn explicit_residual_area_overdraw_fails_closed() {
        let mut a = zone("a", SpaceKind::Indoor, Conditioning::Conditioned, 60.0);
        a.residual_partition_mass_area_m2 = Some(30.0);
        let mut b = zone("b", SpaceKind::Indoor, Conditioning::Unconditioned, 40.0);
        b.residual_partition_mass_area_m2 = Some(20.0);
        let err = generate_partition_wall_mass_boundaries(
            &[a, b],
            &[partition("partition", "a", "b", 30.0)],
            Some(PartitionMassBudget {
                area_m2: 100.0,
                finish: None,
            }),
        )
        .expect_err("explicit residuals may not exceed the remaining budget");
        assert!(err.to_string().contains("overdraw"), "{err}");
    }

    #[test]
    fn furniture_is_generated_for_each_indoor_zone_with_key_scoped_ids() {
        let zones = vec![
            zone("living", SpaceKind::Indoor, Conditioning::Conditioned, 50.0),
            zone(
                "sunroom",
                SpaceKind::Indoor,
                Conditioning::Unconditioned,
                20.0,
            ),
            zone("attic", SpaceKind::Attic, Conditioning::Unconditioned, 50.0),
        ];
        let generated = generate_furniture_boundaries(&zones, Some(0.25));
        assert_eq!(generated.len(), 2);
        assert_eq!(generated[0].id, "living_furniture");
        assert_eq!(generated[0].area_m2, 12.5);
        assert_eq!(
            generated[0].lut_boundary_name.as_deref(),
            Some("Indoor Furniture")
        );
        assert_eq!(generated[1].id, "sunroom_furniture");
        assert_eq!(generated[1].area_m2, 8.0);
        assert_eq!(
            generated[1].lut_boundary_name.as_deref(),
            Some("Indoor Furniture")
        );
    }

    #[test]
    fn single_zone_furniture_keeps_the_legacy_id_with_a_canonical_custom_key() {
        let zones = vec![zone(
            "living",
            SpaceKind::Indoor,
            Conditioning::Conditioned,
            100.0,
        )];
        let generated = generate_furniture_boundaries(&zones, None);
        assert_eq!(generated.len(), 1);
        assert_eq!(generated[0].id, "conditioned_furniture");
        assert_eq!(generated[0].interior, ZoneRef::modelled("living"));
    }

    #[test]
    fn legacy_furniture_order_and_ids_are_preserved() {
        let zones = vec![
            zone(
                "conditioned",
                SpaceKind::Indoor,
                Conditioning::Conditioned,
                100.0,
            ),
            zone(
                "foundation",
                SpaceKind::Foundation,
                Conditioning::Unconditioned,
                40.0,
            ),
            zone(
                "garage",
                SpaceKind::Garage,
                Conditioning::Unconditioned,
                20.0,
            ),
        ];
        let generated = generate_furniture_boundaries(&zones, None);
        let ids: Vec<&str> = generated.iter().map(|bd| bd.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "conditioned_furniture",
                "foundation_furniture",
                "garage_furniture"
            ]
        );
        assert_eq!(generated[0].area_m2, 40.0);
        assert_eq!(generated[1].area_m2, 16.0);
        assert_eq!(generated[2].area_m2, 2.0);
    }
}
