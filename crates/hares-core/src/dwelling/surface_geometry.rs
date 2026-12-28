//! Exterior surface centroid heights and terrain-corrected local wind.
//!
//! Heights follow the OpenStudio-HPXML v1.12.0 surface placement
//! (`HPXMLtoOpenStudio/resources/geometry.rb`) and EnergyPlus's surface-centroid
//! semantics (`DataSurfaces.cc` `CalcSurfaceCentroid`: the area-weighted vertex
//! centroid for a rectangular surface). HARES stores parsed surface dimensions
//! rather than vertices, so each surface type resolves to the centroid of the
//! rectangle or pitched plane OpenStudio-HPXML constructs for it:
//!
//! - Walls (including gable-end attic walls): from the foundation top up
//!   `8 ft * NumberofConditionedFloorsAboveGrade`, centroid at its midpoint.
//! - Roofs and skylights: `z_origin = walls_top + 0.5 * sin(tilt) * sqrt(area)`,
//!   the mean height of the pitched rectangular plane, which is `walls_top`
//!   for a flat roof.
//! - Floors: the foundation top, or the walls top when either adjacency is the
//!   attic.
//! - Rim joists: the foundation top plus half of the OpenStudio-HPXML 1 ft
//!   rim-joist height.
//! - Above-grade foundation walls: half the exposed above-grade height for a
//!   rectangle, or the EnergyPlus vertex-average centroid when an attached
//!   subsurface notches the polygon.
//! - Doors: the foundation top plus half of the OpenStudio-HPXML 6.67 ft door
//!   height.
//! - Windows: the foundation top plus half the aperture height declared by a
//!   positive-depth overhang, or the 4 ft OpenStudio-HPXML default.
//! - Ground-contact surfaces (slabs and ground-coupled walls): the EnergyPlus
//!   Kiva grade wind height, 0.03 m, the grade aerodynamic roughness length
//!   OpenStudio-HPXML sets on the ground surface
//!   (`constructions.rb` `setGroundSurfaceRoughness(0.03)`) and EnergyPlus
//!   evaluates wind at (`HeatBalanceKivaManager.cc` `WindSpeedAt(grade.roughness)`).
//!
//! The local wind factor is `terrain_wind_speed_for_class(1.0, terrain,
//! centroid_height)` so a site's annual-average meteorological wind speed maps
//! to the local wind speed at each surface's centroid.

use hares_input::hpxml::infiltration_geometry as infil_geom;
use hares_input::hpxml::{Boundary, BoundaryType, Building, WindowHeight};
use hares_physics::film_coefficients::SurfaceRoughness;
use hares_physics::infiltration::{TerrainClass, terrain_wind_speed_for_class};
use hares_physics::units::length_ft_to_m;
use hares_types::HaresError;

/// EnergyPlus Kiva's grade wind reference height [m]: the grade aerodynamic
/// roughness length OpenStudio-HPXML assigns to the ground surface.
const GRADE_WIND_HEIGHT_M: f64 = 0.03;

/// OpenStudio-HPXML's wall height per conditioned storey above grade [ft].
const WALL_STOREY_HEIGHT_FT: f64 = 8.0;
/// OpenStudio-HPXML's rim-joist height [ft].
const RIM_JOIST_HEIGHT_FT: f64 = 1.0;
/// OpenStudio-HPXML's door height [ft].
const DOOR_HEIGHT_FT: f64 = 6.67;
/// OpenStudio-HPXML's default window aperture height [ft].
const WINDOW_DEFAULT_HEIGHT_FT: f64 = 4.0;
/// Height left below an oversized foundation-wall subsurface notch [m]
/// (OpenStudio-HPXML `geometry.rb::create_wall_vertices` clamps in metres:
/// `sub_height = height - 0.1`).
const FOUNDATION_NOTCH_REMAINDER_M: f64 = 0.1;

/// Per-boundary exterior geometry and construction-derived convection inputs
/// resolved once during boundary conversion.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundaryExteriorConditions {
    /// Site terrain class the local wind factor takes.
    pub terrain: TerrainClass,
    /// Exterior surface centroid height above grade `[m]`, or the grade wind
    /// reference height for a ground-contact surface.
    pub centroid_height_m: f64,
    /// Terrain power-law wind factor from meteorological wind to the local
    /// wind at `centroid_height_m` [-].
    pub local_wind_factor: f64,
    /// DOE-2 outside convective roughness class (`D-010`).
    pub roughness: SurfaceRoughness,
}

/// The building-height anchors the surface centroid rules share.
pub(crate) struct BuildingHeights {
    foundation_top_m: f64,
    walls_top_m: f64,
}

impl BuildingHeights {
    /// Resolve the foundation and walls tops once per building: the parsed
    /// HPXML values when the document declares them, else the programmatic
    /// building fields (`floors_above_grade` and `ceiling_height_m`).
    pub(crate) fn resolve(building: &Building) -> super::Result<Self> {
        let foundation_top_m =
            infil_geom::foundation_top_with_defaults_m(building).map_err(|err| {
                HaresError::Dwelling(format!("exterior surface foundation top: {err}"))
            })?;
        let walls_top_m = match infil_geom::walls_top_with_defaults_m(building)
            .map_err(|err| HaresError::Dwelling(format!("exterior surface walls top: {err}")))?
        {
            Some(walls_top_m) => walls_top_m,
            None => {
                foundation_top_m + building.ceiling_height_m * building.floors_above_grade.max(0.0)
            }
        };
        Ok(Self {
            foundation_top_m,
            walls_top_m,
        })
    }
}

/// Whether the boundary contacts grade on its exterior side.
fn is_ground_contact(boundary: &Boundary) -> bool {
    boundary.boundary_type == BoundaryType::Slab
        || boundary.exterior == hares_types::ZoneRef::Ground
}

/// Exterior surface centroid height above grade [m] for `boundary`.
pub(crate) fn exterior_surface_centroid_height_m(
    building: &Building,
    boundary: &Boundary,
    heights: &BuildingHeights,
) -> f64 {
    if is_ground_contact(boundary) {
        return GRADE_WIND_HEIGHT_M;
    }
    match boundary.boundary_type {
        BoundaryType::Wall => {
            let wall_height_m =
                length_ft_to_m(WALL_STOREY_HEIGHT_FT) * building.floors_above_grade.max(0.0);
            heights.foundation_top_m + 0.5 * wall_height_m
        }
        BoundaryType::Roof => pitched_plane_centroid_height_m(boundary, boundary.tilt_deg, heights),
        BoundaryType::Skylight => {
            let roof_tilt_deg = building
                .fenestration(&BoundaryType::Skylight, &boundary.id)
                .and_then(|skylight| skylight.attached_to_wall_id.as_deref())
                .and_then(|roof_id| {
                    building.boundaries.iter().find(|candidate| {
                        candidate.id == roof_id && candidate.boundary_type == BoundaryType::Roof
                    })
                })
                .and_then(|roof| roof.tilt_deg)
                .or(boundary.tilt_deg);
            pitched_plane_centroid_height_m(boundary, roof_tilt_deg, heights)
        }
        BoundaryType::Floor => {
            let adjacent_to_attic = |zone_ref: &hares_types::ZoneRef| {
                zone_ref
                    .as_modelled_key()
                    .and_then(|key| building.zone_by_key(key))
                    .is_some_and(|zone| zone.kind == hares_types::SpaceKind::Attic)
            };
            if adjacent_to_attic(&boundary.interior) || adjacent_to_attic(&boundary.exterior) {
                heights.walls_top_m
            } else {
                heights.foundation_top_m
            }
        }
        BoundaryType::RimJoist => {
            heights.foundation_top_m + 0.5 * length_ft_to_m(RIM_JOIST_HEIGHT_FT)
        }
        BoundaryType::FoundationWall => match boundary.foundation_wall_spec.as_ref() {
            Some(spec) => {
                let above_grade_m = (spec.height_m - spec.depth_below_grade_m).max(0.0);
                if above_grade_m > 0.0 {
                    above_grade_foundation_wall_centroid_height_m(boundary, above_grade_m)
                } else {
                    GRADE_WIND_HEIGHT_M
                }
            }
            // A programmatic outdoor foundation wall without a strip spec takes
            // the wall geometry rule; a ground-coupled one returned above.
            None => {
                let wall_height_m =
                    length_ft_to_m(WALL_STOREY_HEIGHT_FT) * building.floors_above_grade.max(0.0);
                heights.foundation_top_m + 0.5 * wall_height_m
            }
        },
        BoundaryType::Door => heights.foundation_top_m + 0.5 * length_ft_to_m(DOOR_HEIGHT_FT),
        BoundaryType::Window => {
            let window_height_m = building
                .fenestration(&BoundaryType::Window, &boundary.id)
                .and_then(|window| window.height)
                .map_or(
                    length_ft_to_m(WINDOW_DEFAULT_HEIGHT_FT),
                    |height| match height {
                        WindowHeight::Overhang(height_m) | WindowHeight::Configured(height_m) => {
                            height_m
                        }
                        WindowHeight::NonPositiveOverhang(_) => {
                            length_ft_to_m(WINDOW_DEFAULT_HEIGHT_FT)
                        }
                    },
                );
            heights.foundation_top_m + 0.5 * window_height_m
        }
        BoundaryType::Slab => GRADE_WIND_HEIGHT_M,
        BoundaryType::Other(_) => {
            let wall_height_m =
                length_ft_to_m(WALL_STOREY_HEIGHT_FT) * building.floors_above_grade.max(0.0);
            heights.foundation_top_m + 0.5 * wall_height_m
        }
    }
}

/// Centroid height of an above-grade foundation wall with OpenStudio-HPXML's
/// optional subsurface notch. A plain rectangle's centroid is half its height.
/// With a notch, EnergyPlus `CalcSurfaceCentroid` averages the six vertices:
/// two at grade, two at the wall top, and two at the notch's bottom edge.
fn above_grade_foundation_wall_centroid_height_m(
    boundary: &Boundary,
    exposed_height_m: f64,
) -> f64 {
    let notch_area_m2 = boundary.subsurface_area_m2;
    if notch_area_m2 <= 0.0 {
        return 0.5 * exposed_height_m;
    }

    let gross_area_m2 = boundary.area_m2 + notch_area_m2;
    let wall_length_m = gross_area_m2 / exposed_height_m;
    let notch_length_m = wall_length_m / 10.0;
    let mut notch_height_m = notch_area_m2 / notch_length_m;
    if notch_height_m >= exposed_height_m {
        notch_height_m = exposed_height_m - FOUNDATION_NOTCH_REMAINDER_M;
    }
    (2.0 * exposed_height_m - notch_height_m) / 3.0
}

/// Centroid height of an OpenStudio-HPXML pitched rectangular surface:
/// `z_origin = walls_top + 0.5 * sin(tilt) * sqrt(area)`, with the rectangle's
/// vertices symmetric about `z_origin` so its centroid is `z_origin`.
fn pitched_plane_centroid_height_m(
    boundary: &Boundary,
    tilt_deg: Option<f64>,
    heights: &BuildingHeights,
) -> f64 {
    let tilt_rad = tilt_deg.unwrap_or(0.0).to_radians();
    let width_m = boundary.area_m2.max(0.0).sqrt();
    heights.walls_top_m + 0.5 * libm::sin(tilt_rad) * width_m
}

/// Terrain power-law factor from meteorological wind speed to the local wind
/// speed at `centroid_height_m` [-].
pub(crate) fn local_wind_factor(terrain: TerrainClass, centroid_height_m: f64) -> f64 {
    terrain_wind_speed_for_class(1.0, terrain, centroid_height_m)
}
