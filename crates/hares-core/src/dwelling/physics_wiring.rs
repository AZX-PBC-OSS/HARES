//! Profile-specific solver wiring: target selection, fail-closed wiring
//! expectations, and the exact interior-exchange metadata a profile populates.

use std::collections::{BTreeMap, HashMap};

use hares_envelope::{
    BoundaryCategory, BoundaryDiagnosticInfo, BoundaryInput, ExteriorTarget,
    FloatingSurfaceSchurMap, InteriorConvectionSurface, InteriorExchangeConfig,
    InteriorRadiationEnclosure, InteriorRadiationSurface, NaturalVentilationConfig,
    StateSpaceWiring, ThermalSolverConfig, WindowInteriorConvectionSurface,
    star_mesh_window_interior_convection_w_m2_k,
};
use hares_input::Building;
use hares_types::{EnvironmentState, HaresError, ZoneId};

use super::Result;
use super::conversions::{boundary_is_indoor_interzone, resolve_interior_zone_idx};
use super::physics_plan::{
    ExpectedConvectionSurface, ExpectedRadiationEnclosure, ExpectedWindowSurface, PhysicsPlan,
    PhysicsWiringExpectations,
};
use super::solver_boundary::SolverBoundary;

/// An eligible exact-Schur surface: the boundary's dedicated interior input
/// column and the floating-surface Schur map that column is wired from.
pub(super) struct SchurSurface<'a> {
    pub(super) input_col: usize,
    pub(super) map: &'a FloatingSurfaceSchurMap,
}

/// The exact interior-exchange maps and per-boundary input columns selected
/// once from the assembly plan before the thermal input matrix is assembled.
pub(super) struct ExactInteriorWiring<'a> {
    pub(super) schur_surfaces: HashMap<usize, SchurSurface<'a>>,
    pub(super) outer_schur_surfaces: HashMap<usize, SchurSurface<'a>>,
    pub(super) window_boundary_indices: Vec<usize>,
    pub(super) window_input_col_by_surface: HashMap<usize, usize>,
    pub(super) face_col_by_zone_boundary: HashMap<(ZoneId, usize), usize>,
    pub(super) inner_face_col_by_boundary: HashMap<usize, usize>,
    pub(super) outer_face_col_by_boundary: HashMap<usize, usize>,
}

impl<'a> ExactInteriorWiring<'a> {
    /// Resolves the eligible exact-Schur surfaces, window glass-node columns,
    /// and face input columns for `plan`, failing closed when a required map
    /// is missing.
    #[expect(
        clippy::too_many_arguments,
        reason = "the resolver borrows the assembled boundaries and Schur maps separately to keep ownership at the builder"
    )]
    pub(super) fn resolve(
        plan: PhysicsPlan,
        building: &Building,
        solver_boundaries: &[SolverBoundary],
        surface_schur_maps: &'a HashMap<usize, FloatingSurfaceSchurMap>,
        outer_surface_schur_maps: &'a HashMap<usize, FloatingSurfaceSchurMap>,
        env: &EnvironmentState,
        n_ext: usize,
        n_ext_surface_inputs: usize,
        n_int_surface_inputs: usize,
    ) -> Result<Self> {
        if plan.populates_exact_interior_exchange() {
            for sb in solver_boundaries {
                if requires_exact_inner_schur(sb) && !sb.has_surface_node {
                    return Err(plan.wiring_error(format!(
                        "surface {} ('{}') interior face is missing its floating StarMesh surface \
                         node; the exact interior-convection wiring cannot reconstruct it",
                        sb.surface_idx, building.boundaries[sb.surface_idx].id
                    )));
                }
                if requires_exact_inner_schur(sb)
                    && !surface_schur_maps.contains_key(&sb.surface_idx)
                {
                    return Err(plan.wiring_error(format!(
                        "surface {} ('{}') interior face is missing its floating-surface Schur \
                         map; the exact interior-convection wiring did not produce it",
                        sb.surface_idx, building.boundaries[sb.surface_idx].id
                    )));
                }
                if sb.exterior_is_indoor_zone
                    && sb.outer_wiring.is_some()
                    && sb.has_outer_surface_node
                    && !outer_surface_schur_maps.contains_key(&sb.surface_idx)
                {
                    return Err(plan.wiring_error(format!(
                        "surface {} ('{}') adjacent indoor face is missing its outer \
                         floating-surface Schur map; the exact interior-convection wiring did \
                         not produce it",
                        sb.surface_idx, building.boundaries[sb.surface_idx].id
                    )));
                }
            }
        }

        // Exact StarMesh Schur/Norton injection is wired for every indoor
        // interior RC surface: it carries an interior RC node (`inner_wiring`)
        // and, in StarMesh mode, a floating-surface Schur map.
        // `surface_schur_maps` is empty in ScriptF mode, so the map's presence
        // is itself the StarMesh gate. ScriptF, non-indoor-zone surfaces,
        // massless boundaries, and the Fast plan's non-slab surfaces keep the
        // two-path convection divider untouched.
        let schur_surfaces: HashMap<usize, SchurSurface<'_>> = solver_boundaries
            .iter()
            .filter(|sb| {
                sb.is_indoor_interior
                    && sb.inner_wiring.is_some()
                    && sb.has_surface_node
                    && plan.includes_primary_schur_surface(
                        &building.boundaries[sb.surface_idx].boundary_type,
                    )
            })
            .filter_map(|sb| {
                let iw = sb.inner_wiring.as_ref()?;
                surface_schur_maps.get(&sb.surface_idx).map(|map| {
                    (
                        sb.surface_idx,
                        SchurSurface {
                            input_col: iw.b_col,
                            map,
                        },
                    )
                })
            })
            .collect();
        let outer_schur_surfaces: HashMap<usize, SchurSurface<'_>> =
            if plan.uses_outer_schur_surfaces() {
                solver_boundaries
                    .iter()
                    .filter(|sb| {
                        sb.exterior_is_indoor_zone
                            && sb.outer_wiring.is_some()
                            && sb.has_outer_surface_node
                    })
                    .filter_map(|sb| {
                        let ow = sb.outer_wiring.as_ref()?;
                        outer_surface_schur_maps.get(&sb.surface_idx).map(|map| {
                            (
                                sb.surface_idx,
                                SchurSurface {
                                    input_col: ow.b_col,
                                    map,
                                },
                            )
                        })
                    })
                    .collect()
            } else {
                HashMap::new()
            };
        // Indoor exterior windows carry one dedicated glass-node input column
        // (Norton weights from the floating-surface map) for the dynamic
        // ISO 15099 interior convection transfer and the exact-T^4 longwave
        // source. Column layout extends the existing interior-surface columns.
        // ScriptF mode and the Fast plan keep their static window film and add
        // no window glass-node columns.
        let window_boundary_indices: Vec<usize> = if plan.uses_window_glass_columns() {
            solver_boundaries
                .iter()
                .enumerate()
                .filter_map(|(idx, sb)| {
                    (sb.is_indoor_interior
                        && sb.is_exterior
                        && sb.boundary_category == Some(BoundaryCategory::Window)
                        && sb.area_m2 > 0.0)
                        .then_some(idx)
                })
                .collect()
        } else {
            Vec::new()
        };
        for &window_idx in &window_boundary_indices {
            let sb = &solver_boundaries[window_idx];
            if !surface_schur_maps.contains_key(&sb.surface_idx) {
                return Err(plan.wiring_error(format!(
                    "window boundary {} ('{}') has no floating-surface Schur map; the \
                     fenestration Schur target reduction did not produce it",
                    sb.surface_idx, building.boundaries[sb.surface_idx].id
                )));
            }
        }
        let window_input_col_by_surface: HashMap<usize, usize> = window_boundary_indices
            .iter()
            .enumerate()
            .map(|(slot, &sb_idx)| {
                (
                    solver_boundaries[sb_idx].surface_idx,
                    n_ext + n_ext_surface_inputs + n_int_surface_inputs + slot,
                )
            })
            .collect();

        let face_col_by_zone_boundary: HashMap<(ZoneId, usize), usize> = {
            let mut map = HashMap::new();
            for sb in solver_boundaries {
                if let Some(&col) = window_input_col_by_surface.get(&sb.surface_idx) {
                    map.insert((sb.zone_id, sb.surface_idx), col);
                } else if let Some(schur) = schur_surfaces.get(&sb.surface_idx) {
                    map.insert((sb.zone_id, sb.surface_idx), schur.input_col);
                }
                if let Some(schur) = outer_schur_surfaces.get(&sb.surface_idx)
                    && let Some(ext_idx) = sb.inter_zone_idx
                    && let Some(ext_zone) = env.zones.get(ext_idx)
                {
                    map.insert((ext_zone.id, sb.surface_idx), schur.input_col);
                }
            }
            map
        };
        let mut inner_face_col_by_boundary: HashMap<usize, usize> = HashMap::new();
        let mut outer_face_col_by_boundary: HashMap<usize, usize> = HashMap::new();
        for sb in solver_boundaries {
            if let Some(&col) = window_input_col_by_surface.get(&sb.surface_idx) {
                inner_face_col_by_boundary.insert(sb.surface_idx, col);
            } else if let Some(schur) = schur_surfaces.get(&sb.surface_idx) {
                inner_face_col_by_boundary.insert(sb.surface_idx, schur.input_col);
            }
            if let Some(schur) = outer_schur_surfaces.get(&sb.surface_idx) {
                outer_face_col_by_boundary.insert(sb.surface_idx, schur.input_col);
            }
        }
        Ok(Self {
            schur_surfaces,
            outer_schur_surfaces,
            window_boundary_indices,
            window_input_col_by_surface,
            face_col_by_zone_boundary,
            inner_face_col_by_boundary,
            outer_face_col_by_boundary,
        })
    }

    pub(super) fn n_window_inputs(&self) -> usize {
        self.window_boundary_indices.len()
    }
}

/// Selects the primary floating-surface Schur targets for `plan`.
pub(super) fn primary_schur_target_indices(
    plan: PhysicsPlan,
    building: &Building,
    boundary_inputs: &[BoundaryInput],
    n_zones: usize,
) -> Vec<usize> {
    plan.schur_target_indices(
        || {
            building
                .boundaries
                .iter()
                .enumerate()
                .filter(|(idx, b)| {
                    let is_indoor = resolve_interior_zone_idx(building, b, n_zones)
                        .ok()
                        .and_then(|zone_idx| building.zones.get(zone_idx))
                        .is_some_and(|zone| zone.kind == hares_types::SpaceKind::Indoor);
                    let is_ground = boundary_inputs[*idx].exterior == ExteriorTarget::Ground;
                    let is_slab = b.boundary_type == hares_input::hpxml::BoundaryType::Slab;
                    let is_fenestration = matches!(
                        b.boundary_type,
                        hares_input::hpxml::BoundaryType::Window
                            | hares_input::hpxml::BoundaryType::Skylight
                    );
                    boundary_inputs[*idx].area_m2 > 0.0
                        && (is_indoor || is_ground || is_slab || is_fenestration)
                })
                .map(|(idx, _)| idx)
                .collect()
        },
        || {
            // Fast's primary interior injection stays slab-only. A massless ground
            // foundation wall also needs its map for Kiva reconstruction; it has no
            // interior RC node, so it cannot become a primary Schur surface.
            building
                .boundaries
                .iter()
                .enumerate()
                .filter(|(idx, boundary)| {
                    boundary.boundary_type == hares_input::hpxml::BoundaryType::Slab
                        || (boundary.boundary_type
                            == hares_input::hpxml::BoundaryType::FoundationWall
                            && !boundary_inputs[*idx].precomputed_rc.is_empty()
                            && boundary_inputs[*idx]
                                .precomputed_rc
                                .iter()
                                .all(|layer| layer.capacitance_kj_m2_k == 0.0))
                })
                .map(|(idx, _)| idx)
                .collect()
        },
    )
}

/// Selects the outer adjacent-indoor-face Schur targets for `plan`.
pub(super) fn outer_schur_target_indices(
    plan: PhysicsPlan,
    building: &Building,
    boundary_inputs: &[BoundaryInput],
    n_zones: usize,
) -> Option<Vec<usize>> {
    plan.outer_schur_target_indices(|| {
        building
            .boundaries
            .iter()
            .enumerate()
            .filter_map(|(idx, boundary)| {
                let interior_idx = resolve_interior_zone_idx(building, boundary, n_zones).ok()?;
                boundary_is_indoor_interzone(building, interior_idx, boundary_inputs[idx].exterior)
                    .then_some(idx)
            })
            .collect()
    })
}

/// Whether an Accurate interior face must carry a floating-surface Schur map.
/// A same-zone precomputed fin folds its film without that node and is the one
/// deliberate exception; every other wired face must fail closed if the node
/// or map is absent rather than silently dropping exact exchange.
fn requires_exact_inner_schur(boundary: &SolverBoundary) -> bool {
    boundary.is_indoor_interior
        && boundary.inner_wiring.is_some()
        && (boundary.has_surface_node
            || boundary.boundary_category != Some(BoundaryCategory::InternalMass))
}

/// Derive the independent Accurate wiring expectations from the assembled
/// solver boundaries before metadata is populated, so a missing map, column,
/// or metadata entry fails closed instead of silently dropping a surface.
pub(super) fn physics_wiring_expectations(
    plan: PhysicsPlan,
    building: &Building,
    solver_boundaries: &[SolverBoundary],
    wiring: &StateSpaceWiring,
    env: &EnvironmentState,
    window_input_col_by_surface: &HashMap<usize, usize>,
    non_window_input_count: usize,
) -> Result<PhysicsWiringExpectations> {
    let mut expectations = PhysicsWiringExpectations {
        non_window_input_count,
        ..PhysicsWiringExpectations::default()
    };
    if !plan.populates_exact_interior_exchange() {
        return Ok(expectations);
    }
    for sb in solver_boundaries {
        let boundary_id = &building.boundaries[sb.surface_idx].id;
        if requires_exact_inner_schur(sb)
            && let Some(iw) = &sb.inner_wiring
        {
            let zone_state_row = wiring
                .zone_state_indices
                .get(&sb.zone_id)
                .copied()
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "surface {} ('{}') interior face: zone {:?} has no thermal state row",
                        sb.surface_idx, boundary_id, sb.zone_id
                    ))
                })?;
            let zone_input_col = wiring
                .zone_sensible_input_indices
                .get(&sb.zone_id)
                .copied()
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "surface {} ('{}') interior face: zone {:?} has no sensible input column",
                        sb.surface_idx, boundary_id, sb.zone_id
                    ))
                })?;
            expectations.convection.push(ExpectedConvectionSurface {
                label: format!(
                    "surface {} ('{}') interior face",
                    sb.surface_idx, boundary_id
                ),
                surface_input_col: iw.b_col,
                zone_state_row,
                zone_input_col,
            });
        }
        if sb.exterior_is_indoor_zone
            && sb.has_outer_surface_node
            && let Some(ow) = &sb.outer_wiring
        {
            let ext_idx = sb.inter_zone_idx.ok_or_else(|| {
                plan.wiring_error(format!(
                    "surface {} ('{}') adjacent face has no adjacent zone index",
                    sb.surface_idx, boundary_id
                ))
            })?;
            let ext_zone = env.zones.get(ext_idx).ok_or_else(|| {
                plan.wiring_error(format!(
                    "surface {} ('{}') adjacent face names zone index {ext_idx}, outside the \
                     {}-zone environment",
                    sb.surface_idx,
                    boundary_id,
                    env.zones.len()
                ))
            })?;
            let zone_state_row = wiring
                .zone_state_indices
                .get(&ext_zone.id)
                .copied()
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "surface {} ('{}') adjacent face: zone {:?} has no thermal state row",
                        sb.surface_idx, boundary_id, ext_zone.id
                    ))
                })?;
            let zone_input_col = wiring
                .zone_sensible_input_indices
                .get(&ext_zone.id)
                .copied()
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "surface {} ('{}') adjacent face: zone {:?} has no sensible input column",
                        sb.surface_idx, boundary_id, ext_zone.id
                    ))
                })?;
            expectations.convection.push(ExpectedConvectionSurface {
                label: format!(
                    "surface {} ('{}') adjacent face",
                    sb.surface_idx, boundary_id
                ),
                surface_input_col: ow.b_col,
                zone_state_row,
                zone_input_col,
            });
        }
    }
    for sb in solver_boundaries {
        if sb.is_indoor_interior
            && sb.is_exterior
            && sb.boundary_category == Some(BoundaryCategory::Window)
            && sb.area_m2 > 0.0
        {
            let boundary_id = &building.boundaries[sb.surface_idx].id;
            let surface_input_col = window_input_col_by_surface
                .get(&sb.surface_idx)
                .copied()
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "window boundary {} ('{}') is missing its dedicated glass-node input column",
                        sb.surface_idx, boundary_id
                    ))
                })?;
            let zone_state_row = *wiring.zone_state_indices.get(&sb.zone_id).ok_or_else(|| {
                plan.wiring_error(format!(
                    "window boundary {} ('{}'): zone {:?} has no thermal state row",
                    sb.surface_idx, boundary_id, sb.zone_id
                ))
            })?;
            let zone_input_col = *wiring
                .zone_sensible_input_indices
                .get(&sb.zone_id)
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "window boundary {} ('{}'): zone {:?} has no sensible input column",
                        sb.surface_idx, boundary_id, sb.zone_id
                    ))
                })?;
            expectations.windows.push(ExpectedWindowSurface {
                label: format!("surface {} ('{}')", sb.surface_idx, boundary_id),
                surface_input_col,
                zone_state_row,
                zone_input_col,
            });
        }
    }
    let mut radiation_per_zone: BTreeMap<ZoneId, (Vec<usize>, bool)> = BTreeMap::new();
    for sb in solver_boundaries {
        if sb.boundary_category == Some(BoundaryCategory::InternalMass) {
            continue;
        }
        let has_window = window_input_col_by_surface.contains_key(&sb.surface_idx);
        if (requires_exact_inner_schur(sb) || has_window) && sb.is_indoor_interior {
            let input_col = window_input_col_by_surface
                .get(&sb.surface_idx)
                .copied()
                .or_else(|| sb.inner_wiring.as_ref().map(|wiring| wiring.b_col))
                .ok_or_else(|| {
                    plan.wiring_error(format!(
                        "surface {} ('{}') is missing its radiation input column",
                        sb.surface_idx, building.boundaries[sb.surface_idx].id
                    ))
                })?;
            let entry = radiation_per_zone.entry(sb.zone_id).or_default();
            entry.0.push(input_col);
            entry.1 |= has_window;
        }
        if sb.exterior_is_indoor_zone
            && let Some(outer_wiring) = &sb.outer_wiring
            && sb.has_outer_surface_node
            && let Some(ext_idx) = sb.inter_zone_idx
            && let Some(ext_zone) = env.zones.get(ext_idx)
        {
            let entry = radiation_per_zone.entry(ext_zone.id).or_default();
            entry.0.push(outer_wiring.b_col);
        }
    }
    for (zone_id, (surface_input_cols, has_window)) in radiation_per_zone {
        let surface_len = surface_input_cols.len();
        if surface_len < 2 && !has_window {
            continue;
        }
        expectations.enclosures.push(ExpectedRadiationEnclosure {
            zone_id,
            surface_len,
        });
        expectations
            .radiation_surface_input_cols
            .extend(surface_input_cols);
    }
    Ok(expectations)
}

/// Populates the exact interior-convection, radiation-enclosure, and dynamic
/// window-exchange metadata for profiles that use the exact interior exchange.
#[expect(
    clippy::too_many_arguments,
    reason = "the metadata pass borrows the assembled boundaries, RC maps, wiring, and profile plan separately to keep ownership at the builder"
)]
pub(super) fn populate_exact_interior_exchange_metadata(
    plan: PhysicsPlan,
    thermal_cfg: &mut ThermalSolverConfig,
    building: &Building,
    boundary_inputs: &[BoundaryInput],
    solver_boundaries: &[SolverBoundary],
    wiring: &StateSpaceWiring,
    env: &EnvironmentState,
    surface_schur_maps: &HashMap<usize, FloatingSurfaceSchurMap>,
    outer_surface_schur_maps: &HashMap<usize, FloatingSurfaceSchurMap>,
    exact_wiring: &ExactInteriorWiring<'_>,
) -> Result<()> {
    if !plan.populates_exact_interior_exchange() {
        return Ok(());
    }
    let ExactInteriorWiring {
        schur_surfaces,
        outer_schur_surfaces,
        window_boundary_indices,
        window_input_col_by_surface,
        face_col_by_zone_boundary,
        inner_face_col_by_boundary,
        outer_face_col_by_boundary,
    } = exact_wiring;
    // -- Two-sided StarMesh interior TARP convection metadata -----------------
    // Every indoor interior RC surface registers the reconstructed
    // surface temperature (the Schur reconstruction weights), its orientation,
    // and the static film the A-matrix carries. The surface-input column is the
    // same column the surface's solar and radiant gain lands in, so the
    // projection's source swap and the base conduction share one column.
    // ScriptF and non-Schur surfaces keep the frozen static film.
    for sb in solver_boundaries {
        let Some(schur) = schur_surfaces.get(&sb.surface_idx) else {
            continue;
        };
        let Some(inner_wiring) = sb.inner_wiring.as_ref() else {
            continue;
        };
        let Some(&zone_state_row) = wiring.zone_state_indices.get(&sb.zone_id) else {
            continue;
        };
        let Some(&zone_input_col) = wiring.zone_sensible_input_indices.get(&sb.zone_id) else {
            continue;
        };
        let h_static_w_m2_k = 1.0 / sb.r_film_int_m2_k_w;
        let cross_surface_inputs: Vec<(usize, f64)> = schur
            .map
            .cross_r_th_k_w
            .iter()
            .filter_map(|&(sibling_bd, weight)| {
                inner_face_col_by_boundary
                    .get(&sibling_bd)
                    .copied()
                    .map(|col| (col, weight))
            })
            .chain(
                schur
                    .map
                    .cross_outer_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        outer_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    }),
            )
            .collect();
        let diagnostic_index = thermal_cfg
            .boundary_diagnostics
            .iter()
            .position(|diagnostic| match diagnostic {
                BoundaryDiagnosticInfo::RCNode {
                    inner_state_index, ..
                } => *inner_state_index == inner_wiring.state_row,
                BoundaryDiagnosticInfo::SteadyState { .. } => false,
            });
        thermal_cfg
            .interior_convection_surfaces
            .push(InteriorConvectionSurface {
                surface_input_col: schur.input_col,
                zone_state_row,
                zone_input_col,
                diagnostic_index,
                area_m2: sb.area_m2,
                tilt_deg: sb.tilt_deg,
                h_static_w_m2_k,
                r_th_k_w: schur.map.r_th_k_w,
                temp_from_state: schur.map.state_weights.clone(),
                temp_from_ext: schur.map.ext_weights.clone(),
                cross_surface_inputs,
            });
    }
    for sb in solver_boundaries {
        let Some(schur) = outer_schur_surfaces.get(&sb.surface_idx) else {
            continue;
        };
        let Some(outer_wiring) = sb.outer_wiring.as_ref() else {
            continue;
        };
        let Some(ext_idx) = sb.inter_zone_idx else {
            continue;
        };
        let Some(ext_zone) = env.zones.get(ext_idx) else {
            continue;
        };
        let Some(&zone_state_row) = wiring.zone_state_indices.get(&ext_zone.id) else {
            continue;
        };
        let Some(&zone_input_col) = wiring.zone_sensible_input_indices.get(&ext_zone.id) else {
            continue;
        };
        let h_static_w_m2_k = 1.0 / sb.r_film_exterior_m2_k_w;
        let cross_surface_inputs: Vec<(usize, f64)> = schur
            .map
            .cross_r_th_k_w
            .iter()
            .filter_map(|&(sibling_bd, weight)| {
                inner_face_col_by_boundary
                    .get(&sibling_bd)
                    .copied()
                    .map(|col| (col, weight))
            })
            .chain(
                schur
                    .map
                    .cross_outer_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        outer_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    }),
            )
            .collect();
        let diagnostic_index = thermal_cfg
            .boundary_diagnostics
            .iter()
            .position(|diagnostic| match diagnostic {
                BoundaryDiagnosticInfo::RCNode {
                    inner_state_index,
                    zone_id,
                    ..
                } => *inner_state_index == outer_wiring.state_row && *zone_id == ext_zone.id,
                BoundaryDiagnosticInfo::SteadyState { .. } => false,
            });
        thermal_cfg
            .interior_convection_surfaces
            .push(InteriorConvectionSurface {
                surface_input_col: outer_wiring.b_col,
                zone_state_row,
                zone_input_col,
                diagnostic_index,
                area_m2: sb.area_m2,
                tilt_deg: 180.0 - sb.tilt_deg,
                h_static_w_m2_k,
                r_th_k_w: schur.map.r_th_k_w,
                temp_from_state: schur.map.state_weights.clone(),
                temp_from_ext: schur.map.ext_weights.clone(),
                cross_surface_inputs,
            });
    }

    // -- Exact-T^4 interior longwave and dynamic ISO 15099 window exchange ----
    // Every indoor interior RC surface and every indoor exterior
    // window glass node carries a floating-surface Schur map and an input
    // column. Group them into one radiation enclosure per zone (contiguous
    // ranges in the flat surface list) and record each window's dynamic
    // convection metadata against its own glass node.
    let mut radiation_by_zone: BTreeMap<ZoneId, Vec<(usize, InteriorRadiationSurface)>> =
        BTreeMap::new();
    let mut radiation_surface_count = 0_usize;
    for sb in solver_boundaries {
        // Same-zone internal mass is conductive storage coupled to the same
        // zone air, not a face of the zone's radiation enclosure: boundary_rc
        // excludes it from the StarMesh radiation star, so the exact-T^4
        // correction must use the same surface set. It keeps its TARP
        // convection projection.
        if sb.boundary_category == Some(hares_envelope::BoundaryCategory::InternalMass) {
            continue;
        }
        let Some(map) = surface_schur_maps.get(&sb.surface_idx) else {
            continue;
        };
        let Some(&input_col) = face_col_by_zone_boundary.get(&(sb.zone_id, sb.surface_idx)) else {
            continue;
        };
        let cross_surface_inputs = map
            .cross_r_th_k_w
            .iter()
            .filter_map(|&(sibling_bd, weight)| {
                inner_face_col_by_boundary
                    .get(&sibling_bd)
                    .copied()
                    .map(|col| (col, weight))
            })
            .chain(
                map.cross_outer_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        outer_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    }),
            )
            .collect();
        radiation_surface_count += 1;
        radiation_by_zone.entry(sb.zone_id).or_default().push((
            sb.surface_idx,
            InteriorRadiationSurface {
                input_col,
                area_m2: sb.area_m2,
                emissivity: boundary_inputs[sb.surface_idx].interior_emissivity,
                r_th_k_w: map.r_th_k_w,
                temp_from_state: map.state_weights.clone(),
                temp_from_ext: map.ext_weights.clone(),
                cross_surface_inputs,
            },
        ));
        if let Some(outer_map) = outer_surface_schur_maps.get(&sb.surface_idx)
            && let Some(ow) = sb.outer_wiring.as_ref()
            && let Some(ext_idx) = sb.inter_zone_idx
            && let Some(ext_zone) = env.zones.get(ext_idx)
        {
            let cross_surface_inputs =
                outer_map
                    .cross_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        inner_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    })
                    .chain(outer_map.cross_outer_r_th_k_w.iter().filter_map(
                        |&(sibling_bd, weight)| {
                            outer_face_col_by_boundary
                                .get(&sibling_bd)
                                .copied()
                                .map(|col| (col, weight))
                        },
                    ))
                    .collect();
            radiation_surface_count += 1;
            radiation_by_zone.entry(ext_zone.id).or_default().push((
                sb.surface_idx,
                InteriorRadiationSurface {
                    input_col: ow.b_col,
                    area_m2: sb.area_m2,
                    emissivity: boundary_inputs[sb.surface_idx].exterior_emissivity,
                    r_th_k_w: outer_map.r_th_k_w,
                    temp_from_state: outer_map.state_weights.clone(),
                    temp_from_ext: outer_map.ext_weights.clone(),
                    cross_surface_inputs,
                },
            ));
        }
    }
    let mut radiation_surfaces: Vec<InteriorRadiationSurface> =
        Vec::with_capacity(radiation_surface_count);
    let mut radiation_enclosures: Vec<InteriorRadiationEnclosure> = Vec::new();
    let mut radiation_surface_index_by_boundary: HashMap<usize, usize> = HashMap::new();
    for entries in radiation_by_zone.into_values() {
        let has_window = entries
            .iter()
            .any(|(surface_idx, _)| window_input_col_by_surface.contains_key(surface_idx));
        // Exact-T^4 longwave requires a multi-face enclosure. A single-face
        // zone has no longwave exchange (its exact correction is identically
        // zero); only a lone window keeps a one-face carrier for its ISO 15099
        // glass-node convection, and the read-back still reports linearized
        // longwave because no enclosure has at least two surfaces.
        if entries.len() < 2 && !has_window {
            continue;
        }
        let surface_start = radiation_surfaces.len();
        for (surface_idx, surface) in entries {
            if window_input_col_by_surface.contains_key(&surface_idx) {
                radiation_surface_index_by_boundary.insert(surface_idx, radiation_surfaces.len());
            }
            radiation_surfaces.push(surface);
        }
        radiation_enclosures.push(InteriorRadiationEnclosure {
            surface_start,
            surface_len: radiation_surfaces.len() - surface_start,
        });
    }
    let mut window_surfaces = Vec::with_capacity(window_boundary_indices.len());
    for &window_idx in window_boundary_indices {
        let sb = &solver_boundaries[window_idx];
        let radiation_surface_index = *radiation_surface_index_by_boundary
            .get(&sb.surface_idx)
            .ok_or_else(|| {
                HaresError::Envelope(format!(
                    "window boundary {} is missing from the interior radiation surfaces",
                    sb.surface_idx
                ))
            })?;
        let zone_state_row = *wiring.zone_state_indices.get(&sb.zone_id).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "window zone {:?} has no zone state row",
                sb.zone_id
            ))
        })?;
        let zone_input_col = *wiring
            .zone_sensible_input_indices
            .get(&sb.zone_id)
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "window zone {:?} has no zone sensible input column",
                    sb.zone_id
                ))
            })?;
        let surface_input_col = *window_input_col_by_surface
            .get(&sb.surface_idx)
            .ok_or_else(|| {
                HaresError::Envelope(format!(
                    "window boundary {} has no dedicated glass-node input column",
                    sb.surface_idx
                ))
            })?;
        let boundary = &building.boundaries[sb.surface_idx];
        let height_m = building
            .fenestration(&boundary.boundary_type, &boundary.id)
            .and_then(|window| window.height)
            .map(|height| height.metres())
            .unwrap_or(NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M);
        let h_static_w_m2_k =
            star_mesh_window_interior_convection_w_m2_k(1.0 / sb.r_film_int_m2_k_w);
        let diagnostic_index = thermal_cfg
            .boundary_diagnostics
            .iter()
            .position(|diagnostic| match diagnostic {
                BoundaryDiagnosticInfo::SteadyState {
                    surface_id: Some(surface_id),
                    ..
                } => *surface_id == sb.surface_id,
                _ => false,
            });
        window_surfaces.push(WindowInteriorConvectionSurface {
            zone_id: sb.zone_id,
            zone_state_row,
            zone_input_col,
            surface_input_col,
            radiation_surface_index,
            diagnostic_index,
            area_m2: sb.area_m2,
            tilt_deg: sb.tilt_deg,
            height_m,
            h_static_w_m2_k,
        });
    }
    thermal_cfg.interior_exchange = InteriorExchangeConfig {
        radiation_surfaces,
        radiation_enclosures,
        window_surfaces,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwelling::solver_test_fixtures::{
        build_solvers_for_profile, building_with_zones, concrete_slab_boundary,
        dirt_floor_boundary, env_with_zone_temps, partition_diagnostics_by_key,
        reference_surface_schur_maps, slab_bundle, slab_bundle_with_method_and_profile,
        step_with_zone_heat, test_boundary, test_window, two_zone_partition_fixture,
        weather_averages, zone_id_by_key, zone_of_type,
    };
    use hares_input::hpxml::{BoundaryType, ZoneType};

    /// A conditioned window's nonlinear glass-node correction is a source on
    /// the same radiation star as a massless Kiva slab. The ground driver's
    /// implicit interface solve must include that source after the interior
    /// exchange projection, just as it includes an opaque sibling's source.
    #[test]
    fn window_corrected_source_refreshes_the_massless_ground_interface() {
        use hares_types::PortSlots;

        let mut dirt = dirt_floor_boundary();
        dirt.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut window = dirt_floor_boundary();
        window.id = "south-window".to_string();
        window.boundary_type = BoundaryType::Window;
        window.area_m2 = 12.0;
        window.interior = hares_types::ZoneRef::modelled("conditioned");
        window.exterior = hares_types::ZoneRef::Outdoor;
        window.tilt_deg = Some(90.0);
        window.perimeter_m = None;
        window.foundation_depth_m = None;
        window.slab_spec = None;
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![dirt, window];
        building.windows = vec![hares_input::hpxml::Window {
            id: "south-window".to_string(),
            area_m2: 12.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(3.0),
            shgc: Some(0.769),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: None,
            height: None,
            overhang: None,
        }];
        let weather_avgs = weather_averages(2.0, 10.0, 12.0, Some(0.3));
        let defaults = hares_input::DefaultsStore::empty();
        let reference_maps = reference_surface_schur_maps(&building, &defaults, &weather_avgs);
        let window_cross_weight = reference_maps
            .get(&0)
            .and_then(|map| {
                map.cross_r_th_k_w
                    .iter()
                    .find_map(|&(sibling, weight)| (sibling == 1).then_some(weight))
            })
            .expect("the massless slab and window share a radiation-star cross term");
        assert!(window_cross_weight.abs() > 0.0);

        let mut bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let before_x = bundle.thermal.state_vector().to_vec();
        let ground_interfaces = bundle.thermal.config().ground_interfaces.clone();
        let massless = ground_interfaces
            .iter()
            .find(|interface| interface.reconstruction.is_some())
            .expect("the dirt slab has the massless ground interface");
        let reconstruction = massless.reconstruction.as_ref().unwrap();
        let (ground_col, _) = reconstruction.temp_from_ext[0];
        let window_col =
            bundle.thermal.config().interior_exchange.window_surfaces[0].surface_input_col;
        let domain = bundle.thermal.ground_domain(0).unwrap();
        let soil_conductance_w_k = domain
            .face_flux_conductance_w_k(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let soil_temperature_c = domain
            .face_cell_temperature_c(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let expected_ground_temperature = |snapshot: &hares_envelope::ThermalSnapshot| {
            let mut rhs = soil_conductance_w_k * soil_temperature_c;
            let mut diagonal = soil_conductance_w_k;
            for interface in ground_interfaces
                .iter()
                .filter(|interface| interface.driver == massless.driver)
            {
                diagonal += interface.conductance_w_k;
                let reconstruction = interface.reconstruction.as_ref().unwrap();
                let mut base_c = 0.0;
                for &(row, weight) in &reconstruction.temp_from_state {
                    base_c += weight * before_x[row];
                }
                for &(col, weight) in &reconstruction.temp_from_ext {
                    if col == ground_col {
                        diagonal -= interface.conductance_w_k * weight;
                    } else {
                        base_c += weight * snapshot.last_u[col];
                    }
                }
                base_c += window_cross_weight * snapshot.last_u[window_col];
                rhs += interface.conductance_w_k * base_c;
            }
            rhs / diagonal
        };

        let ports = PortSlots::default();
        let env = env_with_zone_temps(&[22.0]);
        bundle
            .thermal
            .prepare_inputs(&ports, &env)
            .expect("the window and massless slab prepare");
        let prepared = bundle.thermal.snapshot_state();
        assert!(
            prepared.floor_buoyancy_pre_u[window_col] != prepared.last_u[window_col],
            "the fixture must apply a nonzero window exchange correction"
        );
        let expected = expected_ground_temperature(&prepared);
        assert!(
            (prepared.last_u[ground_col] - expected).abs() < 1.0e-9,
            "the ground driver must include the corrected window source: got {} C, expected {expected} C",
            prepared.last_u[ground_col]
        );

        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .integrate(&ports, &env, &mut out)
            .expect("the window and massless slab integrate");
        let integrated = bundle.thermal.snapshot_state();
        let expected = expected_ground_temperature(&integrated);
        assert!(
            (integrated.last_u[ground_col] - expected).abs() < 1.0e-9,
            "integrate must refresh the same window-driven ground source: got {} C, expected {expected} C",
            integrated.last_u[ground_col]
        );
    }

    /// A lone window keeps its dynamic glass-node convection carrier without
    /// claiming a multi-face exact-longwave enclosure.
    #[test]
    fn lone_window_reports_linearized_longwave_and_dynamic_window_convection() {
        use hares_types::{DomainSolver, PortSlots};

        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![test_boundary(
            "south-window",
            BoundaryType::Window,
            3.0,
            hares_types::ZoneRef::modelled("conditioned"),
            hares_types::ZoneRef::Outdoor,
        )];
        building.windows = vec![hares_input::hpxml::Window {
            attached_to_wall_id: None,
            ..test_window("south-window", "conditioned-wall")
        }];
        let weather_avgs = weather_averages(2.0, 10.0, 12.0, Some(0.3));
        let defaults = hares_input::DefaultsStore::empty();
        let mut bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let config = bundle.thermal.config();
        assert_eq!(config.interior_exchange.radiation_surfaces.len(), 1);
        assert_eq!(config.interior_exchange.radiation_enclosures.len(), 1);
        assert_eq!(
            config.interior_exchange.radiation_enclosures[0].surface_len,
            1
        );
        assert_eq!(config.interior_exchange.window_surfaces.len(), 1);
        assert_eq!(
            bundle.resolved_physics,
            crate::resolved::ResolvedPhysics {
                profile: crate::resolved::ResolvedPhysicsProfile::Accurate,
                interior_longwave: crate::resolved::InteriorLongwaveModel::StarMeshLinearized293K,
                interior_convection: crate::resolved::InteriorConvectionModel::AshraeSimpleFrozen,
                window_interior_convection:
                    crate::resolved::WindowInteriorConvectionModel::Iso15099,
            }
        );

        let env = env_with_zone_temps(&[22.0]);
        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .resolve(
                &PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
                &mut out,
            )
            .expect("the lone-window dwelling steps through its dynamic window projection");
        assert!(out.zone_temperatures_c[0].1.is_finite());
        assert!(
            bundle
                .thermal
                .component_gains()
                .zone_air_balance_residual_w
                .abs()
                < 1e-6
        );
    }

    /// Massless multi-zone window solves use the raw pre-exchange background,
    /// including after the restore scratch has been rebuilt.
    #[test]
    fn massless_multi_zone_window_capacity_uses_raw_exchange_background() {
        let (mut building, env) = two_zone_partition_fixture(
            "living",
            hares_types::Conditioning::Conditioned,
            "sunroom",
            hares_types::Conditioning::Conditioned,
            false,
            false,
        );
        for boundary in &mut building.boundaries {
            boundary.material_layers.clear();
        }
        let (mut bundle, _) = build_solvers_for_profile(
            &building,
            &env,
            hares_envelope::InteriorLwrMethod::StarMesh,
            hares_input::PhysicsProfile::Accurate,
        );
        assert!(
            bundle
                .thermal
                .config()
                .interior_convection_surfaces
                .is_empty()
        );
        assert!(
            !bundle
                .thermal
                .config()
                .interior_exchange
                .window_surfaces
                .is_empty()
        );
        bundle
            .thermal
            .prepare_inputs(&hares_types::PortSlots::default(), &env)
            .expect("the massless zones prepare");
        let snapshot = bundle.thermal.snapshot_state();
        assert!(
            bundle
                .thermal
                .config()
                .interior_exchange
                .window_surfaces
                .iter()
                .any(
                    |window| snapshot.floor_buoyancy_pre_u[window.surface_input_col]
                        != snapshot.last_u[window.surface_input_col]
                ),
            "the fixture must distinguish raw and exchange-corrected inputs"
        );
        let living = zone_id_by_key(&building)["living"];

        for restore in [false, true] {
            let mut scalar = bundle.thermal.clone();
            let expected = scalar.solve_ideal_capacity_for_target(living, 22.0);
            let mut joint = bundle.thermal.clone();
            if restore {
                joint
                    .restore_state(&snapshot)
                    .expect("the prepared massless-zone state restores");
            }
            let mut solved = Vec::new();
            joint
                .solve_ideal_capacities_for_targets(
                    &[hares_envelope::IdealCapacityRequest::fixed(living, 22.0)],
                    &mut solved,
                )
                .expect("the joint massless-zone capacity solve succeeds");
            assert_eq!(solved.len(), 1);
            assert!(
                (solved[0].1 - expected).abs() < 1e-3,
                "restore={restore}: joint capacity {} W must match the scalar raw-background result {expected} W",
                solved[0].1
            );
        }
    }

    /// The window heat-gain diagnostic includes the same dynamic interior
    /// convection and longwave corrections that moved the committed glass-node
    /// and zone-air state, evaluated at the committed temperatures.
    #[test]
    fn window_heat_gain_includes_dynamic_interior_exchange() {
        use hares_envelope::thermal_solver::{BoundaryDiagnosticInfo, DrivingTemp};
        use hares_physics::window_convection::WindowInteriorConvectionPrepared;
        use hares_types::{DomainSolver, PortSlots};

        let mut window = dirt_floor_boundary();
        window.id = "south-window".to_string();
        window.boundary_type = BoundaryType::Window;
        window.area_m2 = 12.0;
        window.interior = hares_types::ZoneRef::modelled("conditioned");
        window.exterior = hares_types::ZoneRef::Outdoor;
        window.tilt_deg = Some(90.0);
        window.perimeter_m = None;
        window.foundation_depth_m = None;
        window.slab_spec = None;
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![concrete_slab_boundary(), window];
        building.windows = vec![hares_input::hpxml::Window {
            id: "south-window".to_string(),
            area_m2: 12.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(3.0),
            shgc: Some(0.769),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: None,
            height: None,
            overhang: None,
        }];
        let weather_avgs = weather_averages(2.0, 10.0, 12.0, Some(0.3));
        let defaults = hares_input::DefaultsStore::empty();
        let mut bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let mut env = env_with_zone_temps(&[22.0]);
        env.weather.outdoor_temp_c = 10.0;
        env.weather.sky_temp_c = 10.0;
        env.weather.wind_speed_m_s = 2.0;
        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .resolve(
                &PortSlots::default(),
                &env,
                std::time::Duration::from_secs(60),
                &mut out,
            )
            .expect("the window step resolves");

        let snapshot = bundle.thermal.snapshot_state();
        let config = bundle.thermal.config();
        let window = &config.interior_exchange.window_surfaces[0];
        let surface_temperature = |surface: &hares_envelope::InteriorRadiationSurface| {
            let mut temperature = surface.r_th_k_w * snapshot.last_u[surface.input_col];
            for &(row, weight) in &surface.temp_from_state {
                temperature += weight * snapshot.x[row];
            }
            for &(col, weight) in &surface.temp_from_ext {
                temperature += weight * snapshot.last_u[col];
            }
            for &(col, weight) in &surface.cross_surface_inputs {
                temperature += weight * snapshot.last_u[col];
            }
            temperature
        };
        let glass_c = surface_temperature(
            &config.interior_exchange.radiation_surfaces[window.radiation_surface_index],
        );
        let zone_c = snapshot.x[window.zone_state_row];
        let h_live = WindowInteriorConvectionPrepared::new(window.height_m, window.tilt_deg)
            .h_w_m2_k(
                glass_c,
                zone_c,
                env.weather.pressure_pa(),
                env.zones[0].humidity_ratio,
            );
        let convection_w = (h_live - window.h_static_w_m2_k) * window.area_m2 * (glass_c - zone_c);
        let geometry: Vec<hares_envelope::InteriorSurface> = config
            .interior_exchange
            .radiation_surfaces
            .iter()
            .map(|surface| hares_envelope::InteriorSurface {
                area_m2: surface.area_m2,
                emissivity: surface.emissivity,
            })
            .collect();
        let temperatures: Vec<f64> = config
            .interior_exchange
            .radiation_surfaces
            .iter()
            .map(surface_temperature)
            .collect();
        let coefficients =
            hares_envelope::longwave_radiation::ScriptFCoefficients::compute(&geometry);
        let mut exact_w = vec![0.0; geometry.len()];
        coefficients.net_flux_w_into_slice(&temperatures, &mut exact_w);
        let mut linear_w = vec![0.0; geometry.len()];
        hares_envelope::longwave_radiation::interior_longwave_linearised_w_into_slice(
            &geometry,
            &temperatures,
            20.0,
            &mut linear_w,
        );
        let longwave_w =
            exact_w[window.radiation_surface_index] - linear_w[window.radiation_surface_index];
        let dynamic_w = convection_w + longwave_w;
        assert!(
            dynamic_w.abs() > 1.0e-6,
            "the fixture must exercise the dynamic films"
        );
        let (ua_w_k, outdoor_c) = config
            .boundary_diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                BoundaryDiagnosticInfo::SteadyState {
                    ua_w_k,
                    driving_temp: DrivingTemp::Outdoor,
                    category: hares_envelope::BoundaryCategory::Window,
                    ..
                } => Some((*ua_w_k, env.weather.outdoor_temp_c)),
                _ => None,
            })
            .expect("the window has a steady-state diagnostic");
        let exterior = config
            .exterior_surfaces
            .iter()
            .find(|surface| {
                surface.boundary_category == Some(hares_envelope::BoundaryCategory::Window)
            })
            .expect("the window has an exterior surface");
        let exterior_live_w: f64 = snapshot
            .last_coupling
            .iter()
            .filter(|coupling| {
                coupling.state_idx == exterior.state_index
                    && coupling.input_col == exterior.input_index
            })
            .map(|coupling| {
                coupling.conductance_w_k * (outdoor_c - snapshot.x[exterior.state_index])
            })
            .sum();
        let expected_w = ua_w_k * (outdoor_c - zone_c) + exterior_live_w + dynamic_w;
        assert!(
            (bundle.thermal.component_gains().window_heat_gain_w - expected_w).abs() < 1.0e-8,
            "window diagnostic {} W must include the dynamic correction {dynamic_w} W; expected {expected_w} W",
            bundle.thermal.component_gains().window_heat_gain_w
        );
    }

    /// The Fast profile keeps the concrete slab's exact Schur injection and
    /// massless sibling ground reconstruction while carrying no exact
    /// interior-exchange metadata or per-step projection.
    #[test]
    fn fast_profile_slab_keeps_schur_injection_without_exact_metadata() {
        use hares_types::DomainSolver as _;
        use hares_types::{DomainUpdate, PortSlots, ThermalAccumulator};

        let mut dirt = dirt_floor_boundary();
        dirt.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![dirt, concrete_slab_boundary()];
        let weather_avgs = weather_averages(2.0, 10.0, 12.0, Some(0.3));
        let defaults = hares_input::DefaultsStore::empty();
        let mut bundle = slab_bundle_with_method_and_profile(
            &building,
            &defaults,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
            hares_input::PhysicsProfile::Fast,
        );
        let cfg = bundle.thermal.config();
        assert!(
            cfg.interior_convection_surfaces.is_empty(),
            "Fast carries no exact interior convection metadata"
        );
        assert!(!cfg.interior_exchange.is_active());
        assert_eq!(
            bundle.resolved_physics,
            crate::resolved::ResolvedPhysics {
                profile: crate::resolved::ResolvedPhysicsProfile::Fast,
                interior_longwave: crate::resolved::InteriorLongwaveModel::StarMeshLinearized293K,
                interior_convection: crate::resolved::InteriorConvectionModel::AshraeSimpleFrozen,
                window_interior_convection:
                    crate::resolved::WindowInteriorConvectionModel::StaticUFactorFilm,
            }
        );
        assert!(
            cfg.ground_interfaces
                .iter()
                .any(|interface| interface.reconstruction.is_some()),
            "the massless slab keeps its Fast StarMesh ground reconstruction"
        );
        let slab_solar = cfg
            .interior_solar_zones
            .iter()
            .flat_map(|zone| &zone.surfaces)
            .find(|surface| surface.is_floor)
            .expect("the slab registers an interior solar surface");
        assert_eq!(
            slab_solar.radiation_frac, 1.0,
            "the Fast slab-linear injection keeps the whole-gain divider"
        );

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].radiant_gain_w = 2_000.0;
        let env = env_with_zone_temps(&[22.0]);
        let mut out = DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .resolve(&ports, &env, std::time::Duration::from_secs(60), &mut out)
            .expect("the Fast slab dwelling resolves its step");
        assert!(out.zone_temperatures_c[0].1.is_finite());
    }

    /// A massless below-grade wall still needs its StarMesh ground-face
    /// reconstruction under Fast, even though it is not a primary slab Schur target.
    #[test]
    fn fast_profile_massless_ground_wall_keeps_ground_reconstruction() {
        let mut wall = dirt_floor_boundary();
        wall.id = "massless-foundation-wall".to_string();
        wall.boundary_type = BoundaryType::FoundationWall;
        wall.interior = hares_types::ZoneRef::modelled("conditioned");
        wall.tilt_deg = Some(90.0);
        wall.slab_spec = None;
        wall.foundation_wall_spec = Some(hares_input::hpxml::FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 0.6,
            height_m: 2.5,
            layers: vec![hares_input::hpxml::FoundationWallLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 0.0,
            }],
        });
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![wall];
        let weather_avgs = weather_averages(2.0, 10.0, 12.0, Some(0.3));
        let defaults = hares_input::DefaultsStore::empty();
        let bundle = slab_bundle_with_method_and_profile(
            &building,
            &defaults,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
            hares_input::PhysicsProfile::Fast,
        );
        assert!(
            bundle
                .thermal
                .config()
                .ground_interfaces
                .iter()
                .any(|interface| interface.reconstruction.is_some()),
            "the massless ground wall keeps its Fast StarMesh reconstruction"
        );
        assert!(!bundle.thermal.config().has_nonlinear_interior_exchange());
    }

    /// Fast keeps both faces of an indoor partition connected through the
    /// simplified linear model without constructing any exact-exchange metadata.
    #[test]
    fn fast_profile_keeps_indoor_partition_faces_connected_without_exact_exchange() {
        let (building, mut env) = two_zone_partition_fixture(
            "living",
            hares_types::Conditioning::Conditioned,
            "sunroom",
            hares_types::Conditioning::Unconditioned,
            false,
            true,
        );
        let (accurate, _) = build_solvers_for_profile(
            &building,
            &env,
            hares_envelope::InteriorLwrMethod::StarMesh,
            hares_input::PhysicsProfile::Accurate,
        );
        let (mut fast, _) = build_solvers_for_profile(
            &building,
            &env,
            hares_envelope::InteriorLwrMethod::StarMesh,
            hares_input::PhysicsProfile::Fast,
        );
        let config = fast.thermal.config();
        assert!(config.interior_convection_surfaces.is_empty());
        assert!(!config.interior_exchange.is_active());
        assert!(config.interior_lwr_zones.is_empty());
        assert_eq!(
            fast.resolved_physics,
            crate::resolved::ResolvedPhysics {
                profile: crate::resolved::ResolvedPhysicsProfile::Fast,
                interior_longwave: crate::resolved::InteriorLongwaveModel::StarMeshLinearized293K,
                interior_convection: crate::resolved::InteriorConvectionModel::AshraeSimpleFrozen,
                window_interior_convection:
                    crate::resolved::WindowInteriorConvectionModel::StaticUFactorFilm,
            }
        );
        assert_eq!(
            fast.thermal.model_dims().1,
            accurate.thermal.model_dims().1 - 2,
            "only the two windows' dedicated glass-node columns disappear"
        );

        let diagnostics = partition_diagnostics_by_key(&building, &fast);
        assert_eq!(diagnostics.len(), 2, "both partition faces stay wired");
        assert!(
            diagnostics
                .values()
                .all(|(_, radiation_frac)| *radiation_frac < 1.0),
            "neither partition face uses the exact Schur whole-gain divider"
        );
        let living = zone_id_by_key(&building)["living"];
        step_with_zone_heat(&mut fast, &mut env, living, 2_000.0);
        assert!(
            fast.thermal
                .zone_temperatures_c()
                .iter()
                .all(|(_, temperature)| temperature.is_finite())
        );
        assert!(
            fast.thermal
                .component_gains()
                .zone_air_balance_residual_w
                .abs()
                < 1e-6
        );
    }

    /// A conditioned same-zone internal-mass wall is excluded from the
    /// StarMesh exact-T^4 radiation enclosure (matching boundary_rc's star)
    /// while retaining its TARP convection projection. Changing only its
    /// interior emittance therefore cannot change the delivered longwave
    /// exchange or the zone trajectory.
    #[test]
    fn conditioned_same_zone_internal_mass_is_excluded_from_the_radiation_enclosure() {
        use crate::dwelling::Dwelling;
        use std::fmt::Write as _;
        use std::fs;

        fn fixture_toml(internal_mass_emittance: f64) -> String {
            let mut toml = String::from(
                r#"building_id = 1
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 300
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[weather]
outdoor_temp_c = 0.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#,
            );
            let faces = [
                ("south-wall", "Wall", 10.0, 180.0, 90.0),
                ("north-wall", "Wall", 10.0, 0.0, 90.0),
                ("east-wall", "Wall", 10.0, 90.0, 90.0),
                ("west-wall", "Wall", 10.0, 270.0, 90.0),
                ("roof", "Roof", 40.0, 0.0, 0.0),
                ("floor", "Floor", 40.0, 0.0, 180.0),
            ];
            for (id, kind, area, azimuth, tilt) in faces {
                write!(
                    toml,
                    r#"
[[boundaries]]
id = "{id}"
boundary_type = "{kind}"
area_m2 = {area}
azimuth_deg = {azimuth}
tilt_deg = {tilt}
solar_absorptance = 0.6
emittance = 0.9
interior_zone = "Conditioned"
exterior_zone = "Outdoor"
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.1
density_kg_m3 = 1000.0
specific_heat_j_kg_k = 1000.0
"#
                )
                .expect("write face");
            }
            write!(
                toml,
                r#"
[[boundaries]]
id = "internal-mass-wall"
boundary_type = "Wall"
area_m2 = 24.0
azimuth_deg = 90.0
tilt_deg = 90.0
solar_absorptance = 0.6
emittance = {internal_mass_emittance}
interior_zone = "Conditioned"
exterior_zone = "Conditioned"
[[boundaries.material_layers]]
thickness_m = 0.2
conductivity_w_m_k = 0.5
density_kg_m3 = 2000.0
specific_heat_j_kg_k = 1000.0
"#
            )
            .expect("write internal mass");
            toml
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let path_a = dir.path().join("internal-mass-radiating.toml");
        let path_b = dir.path().join("internal-mass-nonradiating.toml");
        fs::write(&path_a, fixture_toml(0.9)).expect("write radiating fixture");
        fs::write(&path_b, fixture_toml(0.0)).expect("write nonradiating fixture");

        let dwelling_a = Dwelling::from_toml_config(&path_a).expect("radiating fixture builds");
        let dwelling_b = Dwelling::from_toml_config(&path_b).expect("nonradiating fixture builds");
        let config = dwelling_a.thermal_solver().config();
        let radiation_areas: Vec<f64> = config
            .interior_exchange
            .radiation_surfaces
            .iter()
            .map(|surface| surface.area_m2)
            .collect();
        assert_eq!(radiation_areas.len(), 6);
        assert!(
            radiation_areas
                .iter()
                .all(|area| (*area - 24.0).abs() > 1e-9),
            "the same-zone internal mass must not enter the radiation enclosure: {radiation_areas:?}"
        );
        assert!(
            (radiation_areas.iter().sum::<f64>() - 120.0).abs() < 1e-9,
            "the radiation enclosure carries only the six exterior faces: {radiation_areas:?}"
        );
        assert_eq!(config.interior_exchange.radiation_enclosures.len(), 1);
        assert_eq!(
            config.interior_exchange.radiation_enclosures[0].surface_len,
            6
        );
        let convection_areas: Vec<f64> = config
            .interior_convection_surfaces
            .iter()
            .map(|surface| surface.area_m2)
            .collect();
        assert_eq!(convection_areas.len(), 7);
        assert!(
            convection_areas
                .iter()
                .any(|area| (*area - 24.0).abs() < 1e-9),
            "the internal mass keeps its TARP convection projection: {convection_areas:?}"
        );

        let mut dwelling_a = dwelling_a;
        let mut dwelling_b = dwelling_b;
        for _ in 0..5 {
            dwelling_a.run_timestep(false).expect("radiating step");
            dwelling_b.run_timestep(false).expect("nonradiating step");
        }
        let state_a = dwelling_a.thermal_solver().snapshot_state();
        let state_b = dwelling_b.thermal_solver().snapshot_state();
        assert_eq!(
            state_a.x, state_b.x,
            "a surface excluded from the radiation enclosure must not affect the state"
        );
        let gains_a = dwelling_a.thermal_solver().component_gains();
        let gains_b = dwelling_b.thermal_solver().component_gains();
        assert_eq!(
            gains_a.wall_heat_gain_w.to_bits(),
            gains_b.wall_heat_gain_w.to_bits()
        );
        assert_eq!(
            gains_a.roof_heat_gain_w.to_bits(),
            gains_b.roof_heat_gain_w.to_bits()
        );
        assert_eq!(
            gains_a.floor_heat_gain_w.to_bits(),
            gains_b.floor_heat_gain_w.to_bits()
        );
        assert_eq!(
            gains_a.internal_mass_heat_gain_w.to_bits(),
            gains_b.internal_mass_heat_gain_w.to_bits()
        );
    }
}
