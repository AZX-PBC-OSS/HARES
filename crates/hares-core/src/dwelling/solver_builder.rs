//! Solver construction for the dwelling orchestrator.

use std::collections::{BTreeMap, HashMap};

use hares_envelope::{
    BoundaryCategory, BoundaryDiagnostic, BoundaryDiagnosticInfo, BoundaryInput, BuildingRC,
    DoorwayConfig, DoorwayOpenFraction, DrivingTemp, EMISSIVITY_DEFAULT,
    EMISSIVITY_RADIANT_BARRIER, EMISSIVITY_WINDOW, ElectricalSolver, ElectricalSolverConfig,
    EnvelopeDiagnostics, ExteriorSurfaceInfo, ExteriorTarget, FloatingSurfaceSchurMap,
    GroundDriver, GroundInterface, GroundInterfaceReconstruction, HumiditySolver,
    HumiditySolverConfig, INTERIOR_SOLAR_ABSORPTANCE_DEFAULT, InteriorConvectionSurface,
    InteriorExchangeConfig, InteriorRadiationEnclosure, InteriorRadiationSurface,
    InteriorSolarSurfaceInfo, InteriorSolarZoneConfig, NaturalVentilationConfig,
    NaturalVentilationPolicy, NodeId, SOLAR_ABSORPTANCE_DEFAULT, SOLAR_ABSORPTANCE_RADIANT_BARRIER,
    StateSpaceWiring, SurfaceLayerInfo, ThermalSolver, ThermalSolverConfig, VentilationFlowModel,
    WindowInteriorConvectionSurface, WindowSolarProperties,
    assemble_building_rc_with_schur_and_outer_targets, derive_zone_capacitances, skin_rad_coupling,
    star_mesh_window_interior_convection_w_m2_k,
};
use hares_input::{
    Building, DefaultsStore, EquipmentSpec, ExternalWeatherConfig, SimulationConfig,
    WeatherTimeSeries,
};
use hares_physics::constants::CP_DRY_AIR_J_KG_K;
#[cfg(feature = "observe")]
use hares_physics::film_coefficients::{SurfaceRoughness, film_resistances};
use hares_physics::infiltration::{ShieldingClass, TerrainClass};
use hares_physics::natural_ventilation::{DEFAULT_DISCHARGE_COEFFICIENT, OpeningSpec};
use hares_physics::solar::OverhangGeometry;
use hares_types::{BoundaryPolicy, EnvironmentState, HaresError, ScheduleSource, ZoneId};

use serde_json::Value;

use super::Result;
#[cfg(feature = "observe")]
use super::conversions::zone_type_to_label;
use super::conversions::{
    boundary_endpoint_zone_types, boundary_is_indoor_interzone, building_to_zone_inputs,
    check_multi_unit_zones, has_vented_crawlspace, interior_face_tilt, opposite_face_normal,
    resolve_interior_zone_idx, shielding_to_class, site_type_to_terrain,
};
use super::envelope_lut::{BoundaryConversionSite, convert_building_boundaries_with_site};
use super::physics_plan::{
    ExpectedConvectionSurface, ExpectedRadiationEnclosure, ExpectedWindowSurface, PhysicsPlan,
    PhysicsWiringExpectations,
};
use super::surface_geometry::BoundaryExteriorConditions;
use crate::environment::effective_overhang;
use crate::resolved::{AssembledOpening, SideRatioSource, WindowHeightSource};

/// Dynamic thermal-state count above which assembly records an observability
/// warning. It is a review threshold, not a hard zone or state cap.
const STATE_COUNT_WARNING_THRESHOLD: usize = 256;

// ── Intermediate representation ─────────────────────────────────────────────

struct RCContext<'a> {
    layer_info: &'a HashMap<usize, SurfaceLayerInfo>,
    node_index: &'a HashMap<NodeId, usize>,
    envelope_diagnostics: &'a EnvelopeDiagnostics,
    n_zones: usize,
    n_ext: usize,
}

struct NodeWiring {
    state_row: usize,
    b_col: usize,
}

/// An eligible exact-Schur surface: the boundary's dedicated interior input
/// column and the floating-surface Schur map that column is wired from.
struct SchurSurface<'a> {
    input_col: usize,
    map: &'a FloatingSurfaceSchurMap,
}

struct WindowSolarData {
    base_shgc: f64,
    shgc_summer: f64,
    shgc_winter: f64,
    u_factor_w_m2_k: f64,
    window_area_m2: f64,
    transmittance_summer: f64,
    transmittance_winter: f64,
    radiation_frac: f64,
    /// The effective geometric overhang shading this window, already gated to
    /// vertical windows. Carried into [`WindowSolarProperties`] for the
    /// autosizing loops and the resolved read-back, and its sky-dome factor
    /// into [`ExteriorSurfaceInfo`] for the window exterior LWR correction.
    overhang: Option<OverhangGeometry>,
}

struct SolverBoundary {
    surface_idx: usize,
    surface_id: u32,
    area_m2: f64,
    boundary_category: Option<BoundaryCategory>,
    /// Tilt [°] of the face this boundary presents to its interior zone —
    /// differs from the boundary's outward convention when the interior
    /// zone lies BELOW the boundary: an attic floor presents a ceiling
    /// (tilt 0) to the conditioned zone beneath it. Drives the cosine
    /// beam-solar distribution and interior TARP convection.
    tilt_deg: f64,
    azimuth_deg: f64,
    zone_id: ZoneId,
    zone_idx: usize,
    is_exterior: bool,
    /// The interior endpoint is a `SpaceKind::Indoor` zone, conditioned or
    /// floating unconditioned. Interior-face convection, LWR, solar
    /// distribution, TARP metadata, and diagnostics all key on this rather
    /// than on the legacy zone type, so a floating indoor room participates
    /// exactly like a conditioned one.
    is_indoor_interior: bool,
    /// The exterior endpoint is a distinct `SpaceKind::Indoor` zone. Such a
    /// boundary is a two-sided inter-zone partition whose adjacent face also
    /// needs interior-face wiring in the adjacent zone.
    exterior_is_indoor_zone: bool,
    /// The adjacent zone this boundary faces on its exterior side, when
    /// that side is a non-same-zone interior zone (`ExteriorTarget::Zone`).
    /// `None` for outdoor- and ground-facing boundaries and for same-zone
    /// internal mass. Drives the exterior-face registration.
    inter_zone_idx: Option<usize>,
    exterior_emissivity: f64,
    exterior_solar_absorptance: f64,
    attic_emissivity: f64,
    /// Interior solar absorptance for this surface.
    ///
    /// For attic surfaces with radiant barrier: 0.05.
    /// Otherwise: per-surface value from HPXML `SolarAbsorptance`, or
    /// `INTERIOR_SOLAR_ABSORPTANCE_DEFAULT` (0.70, EnergyPlus Material IDD default).
    interior_solar_absorptance: f64,
    outer_wiring: Option<NodeWiring>,
    inner_wiring: Option<NodeWiring>,
    /// Whether the interior face has a floating StarMesh surface node (the
    /// node an exact Schur map requires). A same-zone precomputed fin folds
    /// its interior film without one and is not an exact-metadata face.
    has_surface_node: bool,
    /// Whether a non-same-zone interior face has its floating exterior
    /// surface node.
    has_outer_surface_node: bool,
    exterior_rad_frac: f64,
    exterior_rad_res_k_w: f64,
    interior_rad_frac: f64,
    r_film_int_m2_k_w: f64,
    window_solar: Option<WindowSolarData>,
    diagnostic_r_zone_to_inner: Option<f64>,
    r_film_exterior_m2_k_w: f64,
    exterior_local_wind_factor: f64,
    exterior_roughness_factor: f64,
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

// Exterior and interior skin couplings are constructed by the shared
// `hares_envelope::skin_rad_coupling` — the single derivation of the
// eliminated-skin (Thévenin) resistance, with the exactness proof and
// divergence ledger entry in its doc comment. Routing for the no-material
// case (`None`) is decided at each call site below.

/// Build the intermediate `SolverBoundary` representations from building data.
///
/// Returns `(solver_boundaries, n_ext_surface_inputs, n_int_surface_inputs)`.
fn build_solver_boundaries(
    building: &Building,
    boundary_inputs: &[BoundaryInput],
    exterior_conditions: &[BoundaryExteriorConditions],
    rc: &RCContext<'_>,
    env: &EnvironmentState,
    weather_avgs: &WeatherAverages,
    interior_lwr_method: hares_envelope::InteriorLwrMethod,
) -> Result<(Vec<SolverBoundary>, usize, usize)> {
    if exterior_conditions.len() != building.boundaries.len() {
        return Err(HaresError::Dwelling(format!(
            "exterior surface conditions have {} entries for {} boundaries",
            exterior_conditions.len(),
            building.boundaries.len()
        )));
    }

    // `weather_avgs` is consumed only by the `#[cfg(feature = "observe")]`
    // TARP diagnostic block.  Suppress the dead-parameter warning in
    // builds that do not enable the observe feature.
    #[cfg(not(feature = "observe"))]
    {
        let _ = weather_avgs;
    }

    // Index diagnostics by boundary_idx for O(1) lookup.
    let diag_by_idx: HashMap<usize, &BoundaryDiagnostic> = rc
        .envelope_diagnostics
        .boundaries
        .iter()
        .map(|d| (d.boundary_idx, d))
        .collect();

    // Pre-count exterior surface columns so inner column offsets can be
    // computed in one pass. In ScriptF mode a non-same-zone inter-zone
    // boundary also receives an exterior-face column (its face into the
    // adjacent zone's radiosity), so the count must include it or the
    // interior columns would collide with the inter-zone exterior columns.
    let is_scriptf = interior_lwr_method == hares_envelope::InteriorLwrMethod::ScriptF;
    let n_ext_surface_inputs: usize = building
        .boundaries
        .iter()
        .enumerate()
        .filter(|(idx, bd)| {
            let is_exterior = bd.exterior == hares_types::ZoneRef::Outdoor;
            let is_inter_zone = match boundary_inputs[*idx].exterior {
                ExteriorTarget::Zone(ext_idx) => boundary_inputs[*idx].interior_zone_idx != ext_idx,
                ExteriorTarget::Outdoor | ExteriorTarget::Ground => false,
            };
            let is_indoor_interzone = boundary_is_indoor_interzone(
                building,
                boundary_inputs[*idx].interior_zone_idx,
                boundary_inputs[*idx].exterior,
            );
            (is_exterior || (is_inter_zone && (is_scriptf || is_indoor_interzone)))
                && rc.layer_info.get(idx).is_some()
        })
        .count();

    let mut solver_boundaries = Vec::with_capacity(building.boundaries.len());
    let mut ext_col_counter = 0_usize;
    let mut int_col_counter = 0_usize;

    for (surface_idx, boundary) in building.boundaries.iter().enumerate() {
        let surface_id = u32::try_from(surface_idx).unwrap_or(u32::MAX);
        let exterior_condition = &exterior_conditions[surface_idx];
        // The converted boundary carries the effective conductive area: a
        // linked constant-open door has already scaled its area by
        // `1 - open_fraction`, and every exterior/interior surface
        // registration and film coupling reads this area, not the raw
        // geometric door area.
        let area_m2 = boundary_inputs[surface_idx].area_m2;
        let (interior_zone_type, exterior_zone_type) =
            boundary_endpoint_zone_types(building, boundary)?;

        let is_exterior = boundary.exterior == hares_types::ZoneRef::Outdoor;

        let zone_idx = resolve_interior_zone_idx(building, boundary, rc.n_zones)?;
        let interior_zone_kind = building
            .zones
            .get(zone_idx)
            .map(|z| z.kind)
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "surface {surface_idx} ('{}'): interior zone index {zone_idx} has no \
                     building zone record",
                    boundary.id
                ))
            })?;
        let is_indoor_interior = interior_zone_kind == hares_types::SpaceKind::Indoor;
        let exterior_is_indoor_zone =
            boundary_is_indoor_interzone(building, zone_idx, boundary_inputs[surface_idx].exterior);
        // A non-same-zone interior adjacency on the exterior side: the
        // boundary presents a second face to that adjacent zone.
        let inter_zone_idx = match boundary_inputs[surface_idx].exterior {
            ExteriorTarget::Zone(ext_idx)
                if ext_idx != boundary_inputs[surface_idx].interior_zone_idx =>
            {
                Some(ext_idx)
            }
            _ => None,
        };

        if inter_zone_idx.is_some()
            && interior_lwr_method == hares_envelope::InteriorLwrMethod::StarMesh
            && boundary
                .exterior_override
                .as_ref()
                .and_then(|overrides| overrides.solar_absorptance)
                .is_some()
        {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}': exterior_override.solar_absorptance is not supported on an \
                 inter-zone face with the StarMesh interior longwave method because its exterior \
                 face has no StarMesh solar enclosure; remove the override or use the ScriptF \
                 interior longwave method",
                boundary.id
            )));
        }

        let zone_id = env.zones.get(zone_idx).map(|z| z.id).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "surface {surface_idx} ('{}'): interior zone index {zone_idx} is missing \
                     from the environment zone state",
                boundary.id
            ))
        })?;

        // Outer wiring: exterior boundaries with RC layers, plus the exterior
        // face a non-same-zone inter-zone boundary presents to its adjacent
        // zone. ScriptF wires every inter-zone adjacent face; StarMesh wires
        // the adjacent face of an indoor-to-indoor partition so the face can
        // receive interior solar distribution there (star-mesh radiation
        // itself is already baked into the A-matrix).
        let include_outer_wiring =
            is_exterior || (inter_zone_idx.is_some() && (is_scriptf || exterior_is_indoor_zone));
        let outer_wiring = if include_outer_wiring {
            rc.layer_info.get(&surface_idx).and_then(|info| {
                rc.node_index.get(&info.outer_node).map(|&state_row| {
                    let b_col = rc.n_ext + ext_col_counter;
                    ext_col_counter += 1;
                    NodeWiring { state_row, b_col }
                })
            })
        } else {
            None
        };

        // Invariant: wired exterior faces with layer_info must resolve through
        // node_index; a layer_info entry whose outer node is missing from
        // node_index loses the exterior injection: a typed error.
        if include_outer_wiring
            && let Some(info) = rc.layer_info.get(&surface_idx)
            && outer_wiring.is_none()
        {
            return Err(HaresError::Dwelling(format!(
                "surface {surface_idx}: outer_node {:?} missing from node_index; \
                 exterior injection lost",
                info.outer_node
            )));
        }
        if exterior_is_indoor_zone
            && !is_scriptf
            && let Some(info) = rc.layer_info.get(&surface_idx)
            && (info.outer_surface_node.is_none() || info.exterior_zone_idx != inter_zone_idx)
        {
            return Err(HaresError::Dwelling(format!(
                "surface {surface_idx}: indoor inter-zone partition metadata is incomplete \
                 (outer_surface_node={:?}, exterior_zone_idx={:?}, expected zone index {:?})",
                info.outer_surface_node, info.exterior_zone_idx, inter_zone_idx
            )));
        }

        // Inner wiring: interior boundaries with RC layers whose interior
        // zone participates in interior LWR. Production StarMesh wires every
        // indoor zone; ScriptF extends the material
        // node to the unconditioned enclosed zones (attic, foundation,
        // garage) so their surfaces radiate with their real temperature.
        let include_inner_wiring = if is_scriptf {
            is_indoor_interior || zone_participates_in_interior_lwr(Some(&interior_zone_type))
        } else {
            is_indoor_interior
        };
        let inner_wiring = if include_inner_wiring {
            rc.layer_info.get(&surface_idx).and_then(|info| {
                rc.node_index.get(&info.inner_node).map(|&state_row| {
                    let b_col = rc.n_ext + n_ext_surface_inputs + int_col_counter;
                    int_col_counter += 1;
                    NodeWiring { state_row, b_col }
                })
            })
        } else {
            None
        };
        let has_surface_node = rc
            .layer_info
            .get(&surface_idx)
            .is_some_and(|info| info.surface_node.is_some());
        let has_outer_surface_node = rc
            .layer_info
            .get(&surface_idx)
            .is_some_and(|info| info.outer_surface_node.is_some());

        // Invariant: wired interior faces with layer_info must resolve through
        // node_index; a layer_info entry whose inner node is missing from
        // node_index loses the interior wiring: a typed error.
        if include_inner_wiring
            && let Some(info) = rc.layer_info.get(&surface_idx)
            && inner_wiring.is_none()
        {
            return Err(HaresError::Dwelling(format!(
                "surface {surface_idx}: inner_node {:?} missing from node_index; \
                 interior wiring lost",
                info.inner_node
            )));
        }

        #[cfg(feature = "observe")]
        tracing::info!(
            surface_idx = surface_idx,
            has_layer_info = rc.layer_info.contains_key(&surface_idx),
            is_exterior = is_exterior,
            is_indoor_interior = is_indoor_interior,
            outer_wiring_resolved = outer_wiring.is_some(),
            inner_wiring_resolved = inner_wiring.is_some(),
            "surface wiring resolution"
        );

        // Boundary category.
        // Same-zone boundaries (interior == exterior) are internal thermal mass.
        // A distinct indoor-to-indoor boundary is a two-sided inter-zone
        // partition; other adjacent zones (attic, garage, foundation) keep
        // their established wall/floor/roof category.
        let is_same_zone = boundary_is_same_zone(boundary);
        let boundary_category = if is_same_zone {
            Some(BoundaryCategory::InternalMass)
        } else if exterior_is_indoor_zone {
            Some(BoundaryCategory::InterzonePartition)
        } else {
            match boundary.boundary_type {
                    hares_input::hpxml::BoundaryType::Wall
                    | hares_input::hpxml::BoundaryType::FoundationWall
                    | hares_input::hpxml::BoundaryType::RimJoist
                    // Doors conduct to the conditioned zone like walls;
                    // OCHRE's COMPONENT_LOAD_MAP groups Door under Wall.
                    | hares_input::hpxml::BoundaryType::Door => Some(BoundaryCategory::Wall),
                    hares_input::hpxml::BoundaryType::Roof => Some(BoundaryCategory::Roof),
                    hares_input::hpxml::BoundaryType::Floor | hares_input::hpxml::BoundaryType::Slab => {
                        // Attic floor (exterior = Attic) represents heat flow from roof/attic
                        // path into the conditioned zone -- categorize as Roof for OCHRE parity.
                        let is_attic_floor =
                            exterior_zone_type == hares_input::hpxml::ZoneType::Attic;
                        if is_attic_floor {
                            Some(BoundaryCategory::Roof)
                        } else {
                            Some(BoundaryCategory::Floor)
                        }
                    }
                    hares_input::hpxml::BoundaryType::Window
                    | hares_input::hpxml::BoundaryType::Skylight => Some(BoundaryCategory::Window),
                    hares_input::hpxml::BoundaryType::Other(_) => None,
                }
        };

        // Interior-face tilt: the declared value when present, else the
        // boundary-type default, with the ceiling override. Film conversion
        // uses this default only for a plain tiltless slab; other boundaries
        // keep their established film behavior. A boundary whose interior
        // zone lies BELOW it (HPXML FloorOrCeiling = "ceiling": attic
        // floors, floors over crawlspaces) presents a ceiling face to that
        // zone, so the cosine beam
        // distribution never deposits direct beam on it.
        let tilt_deg = interior_face_tilt(boundary);

        // Azimuth: use parsed value from HPXML, fall back to 180° (south).
        let azimuth_deg = boundary.azimuth_deg.unwrap_or(180.0);

        // Keep radiant-barrier properties on the attic-interior side only.
        // Exterior solar/thermal properties remain physical or explicitly set by HPXML.
        let exterior_emissivity = exterior_emissivity(boundary);
        let exterior_solar_absorptance = exterior_solar_absorptance(boundary);
        let attic_emissivity = attic_interior_emissivity(boundary, &interior_zone_type);
        let interior_solar_abs = interior_solar_absorptance(boundary, &interior_zone_type);

        let bd_input = &boundary_inputs[surface_idx];
        let r_film_ext = bd_input.r_film_exterior_m2_k_w;
        let r_film_int = bd_input.r_film_interior_m2_k_w;

        let r_outermost_half = diag_by_idx
            .get(&surface_idx)
            .and_then(|d| d.r_outer_half_m2_k_w)
            .unwrap_or(0.0);
        // Exterior skin coupling (shared derivation, see
        // `hares_envelope::skin_rad_coupling`). Verified end-to-end by
        // `iterative_skin_temperature_satisfies_exact_skin_balance`
        // (hares-envelope, thermal_solver::longwave::tests) and
        // `tests/exterior_skin_balance.rs`.
        //
        // Fallback-R exterior boundaries (no construction data): the skin
        // sits between the exterior film and the fallback resistance leading
        // to zone air, so the SAME divider applies — absorbed solar and LWR
        // enter with rad_frac ≈ R_film/(R_film + R_fallback) instead of being
        // injected 100 % directly into the zone sensible column (the
        // pre-fix behavior inflated solar gains by ~1/rad_frac ≈ 80× and
        // put exterior-wall solar where only window solar belongs).
        // No shipped fixture hits this path (the parse-time warning fired
        // zero times across the full suite); it is fidelity work for
        // HPXMLs with missing construction data, pinned by the fallback
        // case in tests/exterior_skin_balance.rs.
        let fallback_beyond = diag_by_idx
            .get(&surface_idx)
            .filter(|d| d.path == hares_envelope::RCPath::FallbackR)
            .map(|d| (d.r_total_m2_k_w - r_film_ext).max(1e-6));
        let skin_beyond = fallback_beyond.unwrap_or(r_outermost_half);
        // `None` (no material beyond the film at all) routes the surface
        // through the non-iterative linearized path.
        let (exterior_rad_frac, exterior_rad_res_k_w) =
            skin_rad_coupling(r_film_ext, skin_beyond, area_m2)
                .map_or((0.0, 0.0), |c| (c.rad_frac, c.rad_res_k_w));

        let r_inner_half = diag_by_idx
            .get(&surface_idx)
            .and_then(|d| d.r_inner_half_m2_k_w)
            .unwrap_or(0.0);
        // OCHRE "full" mode: radiation_frac = R_film_conv / (R_film_conv + R_inner_half).
        // R_film is convection-only (1/h_conv from TARP). LWR is handled
        // entirely by the explicit ScriptF injection module.
        //
        // Derivation (current-divider at the inner surface node):
        //   The interior surface node sees two parallel conductive paths:
        //     G_conv = 1 / R_film_conv   (convection → zone air)
        //     G_wall = 1 / R_inner_half  (conduction → wall mass RC node)
        //   The fraction of an injected flux routing to the wall mass node is:
        //     radiation_frac = G_wall / (G_wall + G_conv)
        //                    = r_film_int / (r_film_int + r_inner_half)
        //   The complement (r_inner_half / (r_film_int + r_inner_half)) routes
        //   to zone air.  This matches OCHRE Envelope.py:254:
        //     surface.radiation_frac = res_film / (res_film + res_material)
        //   and is algebraically equivalent to the conductance-based current
        //   divider for two parallel paths from a common node.
        //
        //   When R_inner_half = 0 (no RC node, e.g. steady-state boundary):
        //   radiation_frac → 1.0 (the nearest "node" is the surface itself;
        //   all flux goes to the RC node because there is no intermediate
        //   material resistance).
        //
        //   Reference: ASHRAE HoF 2021 Ch.4 "Heat Transfer at Surfaces" —
        //   convection and radiation combine in parallel from a surface node.
        //   OCHRE Envelope.py:254 for the formula; the HARES test
        //   `radiation_frac_impulse_response_matches_closed_form` validates
        //   the split against an assembled state-space model.
        let interior_rad_frac =
            skin_rad_coupling(r_film_int, r_inner_half, area_m2).map_or(1.0, |c| c.rad_frac);

        // Window / Skylight solar data -- fenestration boundary types that
        // share the same physics (U-factor, SHGC, solar transmittance).
        // Wall boundaries receive opaque solar via ExteriorSurfaceInfo.absorptance.
        let is_fenestration = matches!(
            boundary.boundary_type,
            hares_input::hpxml::BoundaryType::Window | hares_input::hpxml::BoundaryType::Skylight
        );
        let window_solar = if is_exterior && is_fenestration {
            // Look up the fenestration by boundary type and id so a cross-type
            // id collision cannot pair the boundary with the wrong record.
            let fen = building.fenestration(&boundary.boundary_type, &boundary.id);
            if let Some(win) = fen {
                let fen_type = match boundary.boundary_type {
                    hares_input::hpxml::BoundaryType::Skylight => "skylight",
                    _ => "window",
                };
                let u_factor = win.u_factor_w_m2_k.ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "{fen_type} '{}' is missing required u_factor_w_m2_k (U-factor); \
                         <UFactor> must be present for every <Window>/<Skylight> element per HPXML §6.5",
                        win.id
                    ))
                })?;
                if u_factor <= 0.0 {
                    return Err(HaresError::Dwelling(format!(
                        "{fen_type} '{}' has invalid U-factor {u_factor} W/m²·K; \
                         <UFactor> must be a positive value per HPXML §6.5",
                        win.id
                    )));
                }
                let base_shgc = win.shgc.ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "{fen_type} '{}' is missing required shgc (SHGC); \
                         <SHGC> must be present for every <Window>/<Skylight> element per HPXML §6.5",
                        win.id
                    ))
                })?;
                let shgc_summer =
                    base_shgc * win.interior_shading_fraction * win.exterior_shading_summer;
                let shgc_winter =
                    base_shgc * win.winter_shading_fraction * win.exterior_shading_winter;
                // Read by the film-model divergence telemetry in observe builds.
                #[cfg(feature = "observe")]
                let r_total = 1.0 / u_factor.max(0.01);
                // r_glass from the E+ Step 1 polynomial, computed once in
                // building_to_boundary_inputs (conversions.rs) and stored as
                // fallback_r_m2_k_w for fenestration boundaries. Re-using the
                // stored value instead of recomputing (r_total - r_film_int -
                // r_film_ext) eliminates a duplicated computation path that
                // could produce inconsistent values if film_resistances()
                // (TARP/DOE-2) diverges from the E+ polynomial.
                let r_glass = bd_input.fallback_r_m2_k_w;

                #[cfg(debug_assertions)]
                {
                    // Invariant: the stored r_glass must equal the r_glass
                    // recomputed from the Step-1 interior film and the shared
                    // NFRC Step-1 exterior film. The boundary input's
                    // exterior film carries the site-average combined film for
                    // outdoor fenestration, so the identity reads the Step-1
                    // film directly from its single source of truth.
                    //
                    // Gated on u_factor > 0.0: when the U-factor is
                    // non-positive, conversions.rs fell through to the TARP
                    // fallback and fallback_r_m2_k_w is a generic material R,
                    // not an E+ r_glass — comparison would be meaningless.
                    // With the validation error above, this path is only
                    // reachable after a future refactor removes the error.
                    //
                    // This check is NOT intended to detect divergence between
                    // the E+ polynomial and TARP/DOE-2 film models — those two
                    // models have different base assumptions and consistently
                    // differ by >> 0.01 m²·K/W at all wind speeds.  That
                    // divergence is tracked by the `#[cfg(feature = "observe")]`
                    // diagnostic block below, which calls film_resistances()
                    // (TARP) directly for comparison telemetry.
                    if u_factor > 0.0 {
                        let r_glass_recomputed = (1.0 / u_factor
                            - r_film_int
                            - hares_physics::solar::window_exterior_film_r_nfrc(u_factor))
                        .max(0.0);
                        if (r_glass - r_glass_recomputed).abs() > 0.01 {
                            panic!(
                                "r_glass divergence for {} '{}': \
                                 stored r_glass={r_glass:.6}, \
                                 recomputed from film={r_glass_recomputed:.6}, \
                                 diff={:.6} m²·K/W",
                                fen_type,
                                win.id,
                                (r_glass - r_glass_recomputed).abs(),
                            );
                        }
                    }
                }

                #[cfg(feature = "observe")]
                {
                    // Diagnostic: compare the stored E+ polynomial r_glass
                    // against a TARP/DOE-2 recomputation to track the
                    // divergence between the two film-coefficient models.
                    // The TARP model is wind-speed-dependent; the E+
                    // polynomial is not.  At NFRC conditions (≈2 m/s wind),
                    // the models disagree by 40–50%; at high wind (15 m/s),
                    // the gap widens further.  This telemetry column makes
                    // that divergence observable.
                    // The zone labels here cannot carry a None zone type:
                    // `zone_type_to_label`'s None arm maps to Outdoor, but
                    // this block only runs after
                    // `building_to_boundary_inputs` (which every solver
                    // build calls first, with n_zones >= 1) has errored on
                    // every boundary whose interior zone names neither its
                    // adjacency nor a surface to derive it from. A None
                    // interior zone reaching this diagnostic would mean
                    // that gate passed a None through, which it cannot.
                    let interior_label = zone_type_to_label(&boundary.id, &interior_zone_type)?;
                    let exterior_label = zone_type_to_label(&boundary.id, &exterior_zone_type)?;
                    let (r_film_int_tarp, r_film_ext_tarp) = film_resistances(
                        tilt_deg,
                        interior_label,
                        exterior_label,
                        weather_avgs.avg_wind_m_s,
                        weather_avgs.avg_ground_c,
                        weather_avgs.avg_ambient_c,
                        // Glass, the Engineering Reference's Very Smooth example.
                        SurfaceRoughness::VerySmooth,
                    );
                    let r_glass_tarp = (r_total - r_film_int_tarp - r_film_ext_tarp).max(0.0);
                    let diff_pct = if r_glass > 0.0 {
                        ((r_glass - r_glass_tarp) / r_glass).abs() * 100.0
                    } else {
                        0.0
                    };
                    tracing::info!(
                        target: "observe",
                        fen_type,
                        window_id = %win.id,
                        window_r_glass_step1 = r_glass,
                        window_r_glass_tarp_recomputed = r_glass_tarp,
                        window_r_glass_diff_pct = diff_pct,
                        "window r_glass diagnostic"
                    );
                }

                let (transmittance_summer, radiation_frac) =
                    hares_physics::solar::calculate_window_parameters(
                        shgc_summer,
                        u_factor,
                        r_glass,
                    );
                let (transmittance_winter, _) = hares_physics::solar::calculate_window_parameters(
                    shgc_winter,
                    u_factor,
                    r_glass,
                );
                // Fenestration boundary: use its own area directly.
                // (The host-boundary summation path for wall-attached windows
                // was removed — it was unreachable dead code because the outer
                // condition already filters on fenestration boundary types.)
                let total_window_area = area_m2;
                Some(WindowSolarData {
                    base_shgc,
                    shgc_summer,
                    shgc_winter,
                    u_factor_w_m2_k: u_factor,
                    window_area_m2: total_window_area,
                    transmittance_summer,
                    transmittance_winter,
                    radiation_frac,
                    overhang: effective_overhang(building, boundary),
                })
            } else {
                None
            }
        } else {
            None
        };

        // Diagnostic r_zone_to_inner from envelope diagnostics.
        let diagnostic_r_zone_to_inner = diag_by_idx
            .get(&surface_idx)
            .and_then(|d| d.r_zone_to_inner_m2_k_w);

        solver_boundaries.push(SolverBoundary {
            surface_idx,
            surface_id,
            area_m2,
            boundary_category,
            tilt_deg,
            azimuth_deg,
            zone_id,
            zone_idx,
            is_exterior,
            is_indoor_interior,
            exterior_is_indoor_zone,
            inter_zone_idx,
            exterior_emissivity,
            exterior_solar_absorptance,
            attic_emissivity,
            interior_solar_absorptance: interior_solar_abs,
            outer_wiring,
            inner_wiring,
            has_surface_node,
            has_outer_surface_node,
            exterior_rad_frac,
            exterior_rad_res_k_w,
            interior_rad_frac,
            r_film_int_m2_k_w: r_film_int,
            window_solar,
            diagnostic_r_zone_to_inner,
            r_film_exterior_m2_k_w: r_film_ext,
            exterior_local_wind_factor: exterior_condition.local_wind_factor,
            exterior_roughness_factor: exterior_condition.roughness.factor(),
        });
    }

    Ok((solver_boundaries, n_ext_surface_inputs, int_col_counter))
}

fn surface_emissivity(boundary: &hares_input::hpxml::Boundary) -> f64 {
    if matches!(
        boundary.boundary_type,
        hares_input::hpxml::BoundaryType::Window | hares_input::hpxml::BoundaryType::Skylight
    ) {
        boundary.emittance.unwrap_or(EMISSIVITY_WINDOW)
    } else {
        boundary.emittance.unwrap_or(EMISSIVITY_DEFAULT)
    }
}

fn exterior_emissivity(boundary: &hares_input::hpxml::Boundary) -> f64 {
    boundary
        .exterior_override
        .as_ref()
        .and_then(|over| over.emittance)
        .unwrap_or_else(|| surface_emissivity(boundary))
}

fn attic_interior_emissivity(
    boundary: &hares_input::hpxml::Boundary,
    interior_zone_type: &hares_input::hpxml::ZoneType,
) -> f64 {
    if boundary.has_radiant_barrier && *interior_zone_type == hares_input::hpxml::ZoneType::Attic {
        EMISSIVITY_RADIANT_BARRIER
    } else {
        surface_emissivity(boundary)
    }
}

/// Whether a boundary's two endpoints denote one zone (a same-zone internal
/// mass surface or an adiabatic party surface).
fn boundary_is_same_zone(boundary: &hares_input::hpxml::Boundary) -> bool {
    use hares_types::ZoneRef;
    match (&boundary.interior, &boundary.exterior) {
        (ZoneRef::Modelled(a), ZoneRef::Modelled(b)) => a == b,
        (ZoneRef::Modelled(_), ZoneRef::Adiabatic)
        | (ZoneRef::Adiabatic, ZoneRef::Modelled(_))
        | (ZoneRef::Adiabatic, ZoneRef::Adiabatic) => true,
        _ => false,
    }
}

fn exterior_solar_absorptance(boundary: &hares_input::hpxml::Boundary) -> f64 {
    boundary
        .exterior_override
        .as_ref()
        .and_then(|over| over.solar_absorptance)
        .or(boundary.solar_absorptance)
        .unwrap_or(SOLAR_ABSORPTANCE_DEFAULT)
}

/// Solar absorptance of the face a boundary presents to `facing`: a radiant
/// barrier on the attic side is 0.05 (OCHRE `Envelope.py:220-228`), else the
/// surface's own HPXML `SolarAbsorptance` or the EnergyPlus Material IDD
/// default 0.70.
fn face_solar_absorptance(
    boundary: &hares_input::hpxml::Boundary,
    facing: &hares_input::hpxml::ZoneType,
) -> f64 {
    if boundary.has_radiant_barrier && *facing == hares_input::hpxml::ZoneType::Attic {
        SOLAR_ABSORPTANCE_RADIANT_BARRIER
    } else {
        boundary
            .solar_absorptance
            .unwrap_or(INTERIOR_SOLAR_ABSORPTANCE_DEFAULT)
    }
}

fn interior_solar_absorptance(
    boundary: &hares_input::hpxml::Boundary,
    interior_zone_type: &hares_input::hpxml::ZoneType,
) -> f64 {
    face_solar_absorptance(boundary, interior_zone_type)
}

/// Solar absorptance of the face a non-same-zone inter-zone boundary
/// presents to its adjacent zone.
fn exterior_face_solar_absorptance(
    boundary: &hares_input::hpxml::Boundary,
    exterior_zone_type: &hares_input::hpxml::ZoneType,
) -> f64 {
    boundary
        .exterior_override
        .as_ref()
        .and_then(|over| over.solar_absorptance)
        .unwrap_or_else(|| face_solar_absorptance(boundary, exterior_zone_type))
}

/// Whether a boundary whose interior face lies in `zone` participates in
/// that zone's interior longwave and solar distribution.
///
/// The conditioned zone and the unconditioned enclosed zones (attic,
/// foundation, garage) each form a real radiation enclosure: their
/// surfaces carry a material RC node and must radiate with their own
/// temperature. Outdoor, ground, adjacent-unit and unrecognised zones do
/// not. Matched exhaustively on the owned enum so a new `ZoneType` variant
/// is a compile error here rather than a silent exclusion.
fn zone_participates_in_interior_lwr(zone: Option<&hares_input::hpxml::ZoneType>) -> bool {
    use hares_input::hpxml::ZoneType;
    match zone {
        Some(ZoneType::Conditioned)
        | Some(ZoneType::Attic)
        | Some(ZoneType::Foundation)
        | Some(ZoneType::Garage) => true,
        Some(ZoneType::Outdoor)
        | Some(ZoneType::Ground)
        | Some(ZoneType::Adjacent)
        | Some(ZoneType::Other(_))
        | None => false,
    }
}

fn include_interior_lwr(
    is_window: bool,
    is_exterior: bool,
    interior_zone: Option<&hares_input::hpxml::ZoneType>,
    area_m2: f64,
) -> bool {
    if area_m2 <= 0.0 {
        return false;
    }
    if is_window {
        return is_exterior;
    }
    zone_participates_in_interior_lwr(interior_zone)
}

/// The rim-joist-plus-subfloor height added per storey above the first
/// (OpenStudio-HPXML `defaults.rb`: a 2x6 rim joist at 5.5 in plus a half-inch
/// subfloor), in metres.
const RIM_JOIST_PER_STOREY_M: f64 = 0.1524;

/// Build the per-facade, per-storey AFN apertures for a dwelling's operable
/// windows.
///
/// Each operable window attached to an exterior conditioned wall becomes one
/// aperture per storey band: the window's openable area
/// (`area * fraction_operable * 0.5`, the ANSI/RESNET/ICC 301 sash share) is
/// distributed across `ceil(floors_above_grade)` bands with weights
/// `min(1, f - k) / f`, and each band's centred sill sits at
/// `z_fnd + k (H_c + H_rim) + (H_c - H_w) / 2`. The pressure-coefficient side
/// ratio is the gross facade area over the orthogonal wall area (the width
/// ratio, since every conditioned exterior wall spans one storey height),
/// falling back to `1.0` when facade or orthogonal wall geometry is unavailable.
/// A window whose
/// facade azimuth is unknown is skipped; standard resolved defaults (the 4 ft
/// aperture, side ratio 1, a centred sill) log at `debug` and raise no warning,
/// so the fleet's `HomeStatus::Degraded` check never fires on an ordinary
/// dwelling.
fn build_natural_ventilation_openings(
    building: &Building,
    ceiling_height_m: f64,
) -> Result<Vec<AssembledOpening>> {
    let floors = building.floors_above_grade;
    if !(floors.is_finite() && floors > 0.0) {
        return Err(HaresError::Dwelling(format!(
            "natural ventilation needs a positive floors_above_grade, got {floors}"
        )));
    }
    // The parser bounds `floors_above_grade` to a small, finite count
    // (`MAX_CONDITIONED_FLOORS_ABOVE_GRADE`), so this expansion cannot run
    // away on hostile input; the check above only guards a directly built
    // `Building`.
    let n_bands = floors.ceil().max(1.0) as usize;
    let z_fnd =
        hares_input::hpxml::infiltration_geometry::foundation_top_m(building).map_err(|err| {
            HaresError::Dwelling(format!("natural ventilation foundation top: {err}"))
        })?;

    // Gross exterior conditioned wall areas, keyed by azimuth: the facade and
    // its orthogonal neighbour set the pressure-coefficient side ratio. The
    // gross area recovers the wall width ratio the side ratio needs, because
    // every conditioned exterior wall spans the same storey height.
    let walls: Vec<(f64, f64)> = building
        .boundaries
        .iter()
        .filter(|b| {
            b.boundary_type == hares_input::hpxml::BoundaryType::Wall
                && boundary_endpoint_zone_types(building, b).is_ok_and(|(interior, exterior)| {
                    interior == hares_input::hpxml::ZoneType::Conditioned
                        && exterior == hares_input::hpxml::ZoneType::Outdoor
                })
        })
        .filter_map(|b| {
            b.azimuth_deg
                .map(|az| (az, (b.area_m2 + b.subsurface_area_m2).max(0.0)))
        })
        .collect();

    let mut openings = Vec::new();
    for window in &building.windows {
        let Some(wall) = window
            .attached_to_wall_id
            .as_deref()
            .and_then(|id| building.boundaries.iter().find(|b| b.id == id))
        else {
            continue;
        };
        if !boundary_endpoint_zone_types(building, wall).is_ok_and(|(interior, exterior)| {
            interior == hares_input::hpxml::ZoneType::Conditioned
                && exterior == hares_input::hpxml::ZoneType::Outdoor
        }) {
            continue;
        }
        let Some(azimuth_deg) = window.azimuth_deg.or(wall.azimuth_deg) else {
            continue;
        };
        let openable_area_m2 = window.area_m2
            * window.fraction_operable
            * NaturalVentilationConfig::OPENABLE_AREA_FRACTION;
        if !(openable_area_m2.is_finite() && openable_area_m2 > 0.0) {
            continue;
        }
        let (height_m, height_source) = match window.height {
            Some(
                hares_input::hpxml::WindowHeight::Overhang(height_m)
                | hares_input::hpxml::WindowHeight::NonPositiveOverhang(height_m),
            ) => (height_m.min(ceiling_height_m), WindowHeightSource::Overhang),
            Some(hares_input::hpxml::WindowHeight::Configured(height_m)) => (
                height_m.min(ceiling_height_m),
                WindowHeightSource::Configured,
            ),
            None => (
                NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M.min(ceiling_height_m),
                WindowHeightSource::Default,
            ),
        };
        if !(height_m.is_finite() && height_m > 0.0) {
            continue;
        }
        let (side_ratio, side_ratio_source) = facade_side_ratio(azimuth_deg, &walls);
        let centered_sill_m = (ceiling_height_m - height_m) / 2.0;
        for band in 0..n_bands {
            let weight = (floors - band as f64).min(1.0) / floors;
            if weight <= 0.0 {
                continue;
            }
            openings.push(AssembledOpening {
                spec: OpeningSpec {
                    azimuth_deg,
                    openable_area_m2: openable_area_m2 * weight,
                    height_m,
                    z_bot_m: z_fnd
                        + band as f64 * (ceiling_height_m + RIM_JOIST_PER_STOREY_M)
                        + centered_sill_m,
                    side_ratio,
                    discharge_coefficient: DEFAULT_DISCHARGE_COEFFICIENT,
                },
                height_source,
                side_ratio_source,
            });
        }
    }
    if !openings.is_empty() {
        tracing::debug!(
            target: "envelope",
            opening_count = openings.len(),
            floors_above_grade = floors,
            ?openings,
            "resolved natural ventilation openings"
        );
    }
    Ok(openings)
}

/// The Swami & Chandra side ratio `S = W_facade / W_adj` for a facade at
/// `facade_azimuth_deg`: the total gross exterior wall area on that azimuth
/// over the total area of the wider orthogonal side. Every conditioned
/// exterior wall spans the same storey height, so the area ratio is the width
/// ratio; summing a facade's wall segments recovers the full projected width,
/// and a rectangle's two orthogonal sides have equal width. Falls back to
/// `1.0` when either side is unavailable.
fn facade_side_ratio(facade_azimuth_deg: f64, walls: &[(f64, f64)]) -> (f64, SideRatioSource) {
    const TOL_DEG: f64 = 1.0e-6;
    let mut facade_area = 0.0;
    let mut orthogonal_90_area = 0.0;
    let mut orthogonal_270_area = 0.0;
    for &(azimuth, area) in walls {
        // The signed turn from the facade normal distinguishes the two
        // orthogonal sides (90 and 270 degrees), which the absolute incidence
        // angle cannot.
        let turn = (azimuth - facade_azimuth_deg).rem_euclid(360.0);
        if turn <= TOL_DEG || turn >= 360.0 - TOL_DEG {
            facade_area += area;
        } else if (turn - 90.0).abs() <= TOL_DEG {
            orthogonal_90_area += area;
        } else if (turn - 270.0).abs() <= TOL_DEG {
            orthogonal_270_area += area;
        }
    }
    let adjacent_area = orthogonal_90_area.max(orthogonal_270_area);
    if facade_area > 0.0 && adjacent_area > 0.0 {
        (facade_area / adjacent_area, SideRatioSource::GrossWallArea)
    } else {
        (1.0, SideRatioSource::Fallback)
    }
}

/// Convert the validated natural-ventilation override into the envelope's
/// typed policy, resolving every stateless schedule into its runtime form.
///
/// The schedule's derivation identity is fixed because the override admits
/// only stateless schedules: a noisy `TimeWindows` source (the one shape that
/// reads the identity) is rejected at validation, so the derivation never
/// runs. `NoVent` carries no fields.
fn natural_ventilation_policy(
    control: &hares_input::NaturalVentilationControlConfig,
) -> Result<NaturalVentilationPolicy> {
    use hares_input::NaturalVentilationMode;
    let runtime_schedule = |source: &hares_types::ScheduleSourceConfig| {
        source
            .clone()
            .into_runtime("", "natural_ventilation:schedule")
    };
    Ok(match control.mode {
        NaturalVentilationMode::AutomaticComfort => NaturalVentilationPolicy::AutomaticComfort {
            t_base_c: control
                .t_base_c
                .unwrap_or(NaturalVentilationConfig::DEFAULT_T_BASE_C),
            max_outdoor_humidity_ratio: control.max_outdoor_humidity_ratio,
            min_outdoor_temp_c: control.min_outdoor_temp_c,
            max_outdoor_temp_c: control.max_outdoor_temp_c,
            schedule: control.schedule.as_ref().map(runtime_schedule),
        },
        NaturalVentilationMode::Scheduled => NaturalVentilationPolicy::Scheduled {
            schedule: control
                .schedule
                .as_ref()
                .map(runtime_schedule)
                .ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "the '{}' override's scheduled mode has no schedule",
                        hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
                    ))
                })?,
            max_outdoor_humidity_ratio: control.max_outdoor_humidity_ratio,
            min_outdoor_temp_c: control.min_outdoor_temp_c,
            max_outdoor_temp_c: control.max_outdoor_temp_c,
        },
        NaturalVentilationMode::ForcedOpen => NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: control.max_outdoor_humidity_ratio,
            min_outdoor_temp_c: control.min_outdoor_temp_c,
            max_outdoor_temp_c: control.max_outdoor_temp_c,
        },
        NaturalVentilationMode::NoVent => NaturalVentilationPolicy::NoVent,
    })
}

/// Annual weather averages needed for film coefficient computation.
#[derive(Clone)]
pub(crate) struct WeatherAverages {
    pub(crate) avg_wind_m_s: f64,
    pub(crate) avg_ambient_c: f64,
    pub(crate) avg_ground_c: f64,
    /// ASHRAE 62.2 weather and shielding factor (`hares_input::wsf`), computed
    /// only for a building with a vented crawlspace, the one zone whose air
    /// exchange reads it.
    pub(crate) wsf: Option<f64>,
}

/// Daily weather samples for Kiva ground-domain initialization: either a
/// complete annual calendar, a non-annual (truncated or empty) file history
/// that takes the explicitly approximate harmonic fallback with a warning, or
/// a file-free external-weather source whose harmonic initialization is
/// intentional and warning-free.
#[derive(Debug, Clone)]
pub(crate) enum DailyWeatherHistory {
    /// A complete consecutive 365- or 366-day annual history whose slot
    /// calendar matches the source file.
    Annual {
        /// Aggregated daily means in source order.
        days: Vec<hares_physics::kiva_2d::DailyWeather>,
        /// One-based day of the run start in `days`.
        start_day_of_year: f64,
    },
    /// A file history that does not cover one consecutive annual calendar
    /// (or carries no days): the harmonic fallback is approximate and warns.
    NonAnnual {
        /// Aggregated daily means in source order.
        days: Vec<hares_physics::kiva_2d::DailyWeather>,
    },
    /// External weather has no daily file history: harmonic initialization
    /// from the explicit climate summary is the intended path and warns not.
    ExternalHarmonic,
}

impl Default for DailyWeatherHistory {
    fn default() -> Self {
        Self::NonAnnual { days: Vec::new() }
    }
}

/// Aggregate the source weather series into daily Kiva initialization
/// samples: daily mean dry-bulb and sky temperature and the daily mean wind
/// mapped to the 0.03 m grade centroid height.
///
/// Stamped records preserve their calendar dates; the history is annual only
/// when those dates cover one complete consecutive year (or, for an
/// undated series, when the step chunks cover exactly 365 or 366 whole days).
/// An actual-year file with a missing day therefore yields a non-annual
/// history and takes the labeled harmonic fallback instead of shifting the
/// start slot against the wrong calendar. The annual start day uses
/// [`hares_input::WeatherAddressing::typical_day_index`], the same mapping the
/// weather manager uses for typical and actual years.
pub(crate) fn daily_weather_history(
    weather: &WeatherTimeSeries,
    building: &Building,
    weather_year: hares_input::WeatherYear,
    start_date: chrono::NaiveDate,
) -> Result<DailyWeatherHistory> {
    use chrono::Datelike as _;
    use hares_physics::kiva_2d::DailyWeather;

    let len = weather
        .len()
        .min(weather.sky_temp_c.len())
        .min(weather.wind_speed_m_s.len());
    if len == 0 {
        return Ok(DailyWeatherHistory::NonAnnual { days: Vec::new() });
    }
    let terrain = site_type_to_terrain(building.site.site_type.as_ref());
    let local_wind_factor = super::surface_geometry::local_wind_factor(
        terrain,
        hares_physics::kiva_2d::DEFAULT_GRADE_WIND_HEIGHT_M,
    );

    let mut day_ranges: Vec<(usize, usize)> = Vec::new();
    let mut dated_days: Option<Vec<chrono::NaiveDate>> = None;
    let mut full_step_days = true;
    if weather.stamps.len() == weather.len() && !weather.stamps.is_empty() {
        let mut dates = Vec::new();
        let mut start = 0usize;
        while start < len {
            let date = weather.stamps[start].date();
            let mut end = start + 1;
            while end < len && weather.stamps[end].date() == date {
                end += 1;
            }
            day_ranges.push((start, end));
            dates.push(date);
            start = end;
        }
        dated_days = Some(dates);
    } else {
        let step = weather.meta.source_step_secs;
        let samples_per_day = if step > 0 && 86_400 % step == 0 {
            (86_400 / step) as usize
        } else {
            0
        };
        if samples_per_day == 0 {
            full_step_days = false;
            day_ranges.push((0, len));
        } else {
            let mut start = 0usize;
            while start < len {
                let end = (start + samples_per_day).min(len);
                if end - start != samples_per_day {
                    full_step_days = false;
                }
                day_ranges.push((start, end));
                start = end;
            }
        }
    }

    let is_annual = match &dated_days {
        Some(dates) => {
            let full_year = matches!(dates.len(), 365 | 366)
                && dates
                    .first()
                    .is_some_and(|date| (date.month(), date.day()) == (1, 1))
                && dates
                    .last()
                    .is_some_and(|date| (date.month(), date.day()) == (12, 31));
            if !full_year {
                false
            } else if weather_year == hares_input::WeatherYear::Actual {
                dates
                    .windows(2)
                    .all(|pair| pair[0].succ_opt() == Some(pair[1]))
            } else {
                // Typical TMY files draw each month from a different year;
                // check the month/day sequence on the file's own calendar.
                let reference_year = if dates
                    .iter()
                    .any(|date| (date.month(), date.day()) == (2, 29))
                {
                    2020
                } else {
                    2019
                };
                dates
                    .iter()
                    .map(|date| {
                        chrono::NaiveDate::from_ymd_opt(reference_year, date.month(), date.day())
                    })
                    .collect::<Option<Vec<_>>>()
                    .is_some_and(|canonical| {
                        canonical
                            .windows(2)
                            .all(|pair| pair[0].succ_opt() == Some(pair[1]))
                    })
            }
        }
        None => full_step_days && matches!(day_ranges.len(), 365 | 366),
    };

    let mean = |values: &[f64], start: usize, end: usize| -> f64 {
        let count = (end - start) as f64;
        values[start..end].iter().sum::<f64>() / count
    };
    let days: Vec<DailyWeather> = day_ranges
        .into_iter()
        .map(|(start, end)| DailyWeather {
            outdoor_air_temp_c: mean(&weather.dry_bulb_c, start, end),
            sky_temp_c: mean(&weather.sky_temp_c, start, end),
            local_wind_speed_m_s: mean(&weather.wind_speed_m_s, start, end) * local_wind_factor,
        })
        .collect();

    if is_annual {
        let addressing = hares_input::WeatherAddressing::new(weather, weather_year)
            .map_err(|err| HaresError::Io(format!("weather history addressing failed: {err}")))?;
        let start_day_of_year = f64::from(addressing.typical_day_index(start_date)) + 1.0;
        Ok(DailyWeatherHistory::Annual {
            days,
            start_day_of_year,
        })
    } else {
        Ok(DailyWeatherHistory::NonAnnual { days })
    }
}

/// The weather averages of a file-free external weather source: the
/// explicit climate summary supplies the ambient, ground and wind averages,
/// and the ASHRAE 62.2 weather and shielding factor is required whenever the
/// building's ventilation needs it, failing closed when absent.
pub(crate) fn compute_external_weather_averages(
    config: &ExternalWeatherConfig,
    building: &Building,
) -> Result<WeatherAverages> {
    let wsf = if building.zones.iter().any(needs_wsf) {
        Some(config.climate.ashrae_622_wsf.ok_or_else(|| {
            HaresError::Dwelling(
                "external weather requires annual climate `ashrae_622_wsf` because the \
                 building's ventilation (a vented crawlspace or attic SLA/ACH) needs the \
                 ASHRAE 62.2 weather and shielding factor"
                    .to_string(),
            )
        })?)
    } else {
        None
    };
    Ok(WeatherAverages {
        avg_wind_m_s: config.climate.annual_mean_wind_speed_m_s,
        avg_ambient_c: config.climate.annual_mean_temp_c,
        avg_ground_c: config.climate.annual_mean_temp_c,
        wsf,
    })
}

pub(crate) fn compute_weather_averages(
    weather: &WeatherTimeSeries,
    building: &Building,
) -> Result<WeatherAverages> {
    let n = weather.len().max(1) as f64;
    let wsf = if building.zones.iter().any(needs_wsf) {
        Some(
            hares_input::wsf::ashrae_622_wsf(weather)
                .map_err(|err| HaresError::Io(format!("weather and shielding factor: {err}")))?,
        )
    } else {
        None
    };
    Ok(WeatherAverages {
        avg_wind_m_s: weather.wind_speed_m_s.iter().sum::<f64>() / n,
        avg_ambient_c: weather.dry_bulb_c.iter().sum::<f64>() / n,
        avg_ground_c: weather.ground_temp_c.iter().sum::<f64>() / n,
        wsf,
    })
}

const VENTED_CRAWLSPACE: &str = "crawlspace - vented";

/// Whether `zone`'s air exchange derives from the weather's WSF: a vented
/// crawlspace's ACH from its SLA, and a vented attic's SLA from a given ACH.
fn needs_wsf(zone: &hares_input::hpxml::Zone) -> bool {
    zone.hpxml_location.as_deref() == Some(VENTED_CRAWLSPACE)
        || (zone.kind == hares_types::SpaceKind::Attic
            && zone.ventilation_sla.is_none()
            && zone.ventilation_ach.is_some())
}

pub(crate) struct SolverBundle {
    pub thermal: ThermalSolver,
    pub humidity: HumiditySolver,
    pub electrical: ElectricalSolver,
    pub ventilation_baseline: super::ventilation_roster::VentilationBaseline,
    pub zone_capacitances_j_k: Vec<(ZoneId, f64)>,
    /// The envelope's resolved-parameter read-back: the assembled
    /// boundaries' effective R, C and layers, and the resolved windows.
    /// Computed from the same boundary inputs and RC diagnostics every
    /// build profile already makes, read by `Dwelling::resolved_model` and
    /// `DwellingBlueprint::validate`.
    pub resolved_envelope: crate::resolved::ResolvedEnvelope,
    /// The infiltration read-back: the measurement the AIM-2 model ran
    /// from and the evaluated defaults (the height and flue the model ran
    /// at, the shielding every method read), `None` where the declared
    /// input stood.
    pub resolved_infiltration: crate::resolved::ResolvedInfiltration,
    /// The natural-ventilation read-back: the assembled AFN configuration
    /// and per-aperture geometry/provenance, `None` on a dwelling with no
    /// operable windows unless it declares an explicit `NoVent` policy.
    pub resolved_natural_ventilation: Option<crate::resolved::ResolvedNaturalVentilation>,
    /// The effective physics profile and interior-exchange models the built
    /// solver uses, resolved from plan validation and built solver metadata.
    pub resolved_physics: crate::resolved::ResolvedPhysics,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub envelope_diagnostics: EnvelopeDiagnostics,
}

/// The thermal solver's primary indoor zone state.
///
/// A legacy building has exactly one conditioned indoor zone. A multi-zone
/// building may have several: the lowest `ZoneId` conditioned indoor zone
/// supplies the solver's legacy scalar slots (primary-zone infiltration
/// aliases, ventilation schedule, natural ventilation, and single-zone
/// balance diagnostics), in deterministic building order. Every per-zone
/// physics configuration (surface wiring, diagnostics, infiltration) is
/// configured per zone independently, so this selection never routes
/// equipment, controls, or loads.
fn indoor_zone<'a>(
    building: &Building,
    env: &'a EnvironmentState,
) -> Result<&'a hares_types::ZoneState> {
    let idx = building
        .zones
        .iter()
        .enumerate()
        .find(|(_, zone)| {
            zone.kind == hares_types::SpaceKind::Indoor
                && zone.conditioning == hares_types::Conditioning::Conditioned
        })
        .map(|(idx, _)| idx)
        .ok_or_else(|| {
            HaresError::Dwelling(
                "the building has no conditioned zone to serve as the thermal solver's indoor zone"
                    .to_string(),
            )
        })?;
    let id = ZoneId(u16::try_from(idx + 1).map_err(|_| {
        HaresError::Dwelling(format!(
            "conditioned zone index {idx} exceeds the zone id range"
        ))
    })?);
    env.zones.iter().find(|z| z.id == id).ok_or_else(|| {
        HaresError::Dwelling(format!(
            "conditioned zone {} is missing from the environment's zone state",
            id.0
        ))
    })
}

/// The data sources the default solvers are built from, beside the live
/// environment state and the sim config: the building, the defaults tree,
/// the weather averages, the equipment specs, the site elevation and the
/// envelope scales.
pub(crate) struct SolverInputs<'a> {
    pub building: &'a Building,
    pub defaults: &'a DefaultsStore,
    pub weather_avgs: &'a WeatherAverages,
    /// Daily weather history for Kiva ground-domain initialization; empty or
    /// non-annual history takes the labeled approximate fallback.
    pub daily_weather_history: &'a DailyWeatherHistory,
    pub equipment_specs: &'a [EquipmentSpec],
    /// The dwelling-level equipment overrides, which the flue rule reads
    /// the systems' post-merge efficiencies through (`None` is the empty
    /// map).
    pub overrides: Option<&'a Value>,
    /// The validated natural-ventilation override, when the dwelling declares
    /// one; `None` keeps the assembled default `AutomaticComfort` policy.
    pub natural_ventilation: Option<&'a hares_input::NaturalVentilationControlConfig>,
    pub site_elevation_m: f64,
    pub envelope_scales: &'a hares_input::EnvelopeScales,
    /// The schedule's column-name lookup, used to resolve manifest doorway and
    /// mechanical-ventilation schedule columns fail-closed.
    pub schedule_column_index: &'a HashMap<String, usize>,
    /// The interior-LWR method the assembly bakes in. The production
    /// construction passes the solver-builder's StarMesh constant; the
    /// residual-attribution study's experimental construction (the
    /// `experimental-scriptf` feature) may name the other variant
    /// explicitly. No config field, schema surface or TOML key selects
    /// the method, so the production default cannot switch silently.
    pub interior_lwr_method: hares_envelope::InteriorLwrMethod,
}

/// Resolve the schedule column a manifest named, fail-closed.
fn schedule_column_index(
    index: &HashMap<String, usize>,
    column: &str,
    owner: &str,
) -> Result<usize> {
    if let Some(&idx) = index.get(column) {
        return Ok(idx);
    }
    if let Some((_, idx)) = index
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(column))
    {
        return Ok(*idx);
    }
    Err(HaresError::Dwelling(format!(
        "{owner}: schedule column '{column}' is not present in the schedule"
    )))
}

/// Build the thermal solver's doorway connections from the building manifest.
fn build_doorway_configs(
    building: &Building,
    env: &EnvironmentState,
    columns: &HashMap<String, usize>,
) -> Result<Vec<DoorwayConfig>> {
    let mut doorways = Vec::with_capacity(building.doorways.len());
    for doorway in &building.doorways {
        let idx_a = building.zone_index_by_key(&doorway.zone_a).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "doorway '{}': zone_a '{}' matches no modelled zone",
                doorway.connection_id, doorway.zone_a
            ))
        })?;
        let idx_b = building.zone_index_by_key(&doorway.zone_b).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "doorway '{}': zone_b '{}' matches no modelled zone",
                doorway.connection_id, doorway.zone_b
            ))
        })?;
        let zone_a = ZoneId(u16::try_from(idx_a + 1).map_err(|_| {
            HaresError::Dwelling(format!(
                "doorway '{}': zone_a id overflow",
                doorway.connection_id
            ))
        })?);
        let zone_b = ZoneId(u16::try_from(idx_b + 1).map_err(|_| {
            HaresError::Dwelling(format!(
                "doorway '{}': zone_b id overflow",
                doorway.connection_id
            ))
        })?);
        if !env.zones.iter().any(|zone| zone.id == zone_a)
            || !env.zones.iter().any(|zone| zone.id == zone_b)
        {
            return Err(HaresError::Dwelling(format!(
                "doorway '{}': its zones are missing from the environment state",
                doorway.connection_id
            )));
        }
        let open_fraction = match &doorway.opening {
            hares_input::hpxml::DoorwayOpening::Constant(fraction) => {
                DoorwayOpenFraction::Constant(*fraction)
            }
            hares_input::hpxml::DoorwayOpening::ScheduleColumn(name) => {
                let col = schedule_column_index(
                    columns,
                    name,
                    &format!("doorway '{}'", doorway.connection_id),
                )?;
                DoorwayOpenFraction::Schedule(Box::new(ScheduleSource::ColumnRef {
                    col_idx: col,
                    boundary: BoundaryPolicy::Wrap,
                }))
            }
            hares_input::hpxml::DoorwayOpening::ScheduleConfig(config) => {
                let runtime = config
                    .as_ref()
                    .clone()
                    .into_runtime("doorway", &doorway.connection_id);
                DoorwayOpenFraction::Schedule(Box::new(runtime))
            }
        };
        if !open_fraction.is_stateless() {
            return Err(HaresError::Dwelling(format!(
                "doorway '{}': its opening-fraction schedule must be stateless",
                doorway.connection_id
            )));
        }
        let sizing_open_fraction = match (doorway.sizing_open_fraction, doorway.permanent_opening) {
            (Some(fraction), _) => fraction,
            (None, true) => match &doorway.opening {
                hares_input::hpxml::DoorwayOpening::Constant(fraction) => *fraction,
                _ => {
                    return Err(HaresError::Dwelling(format!(
                        "doorway '{}': a permanent opening needs a constant open_fraction or an explicit sizing_open_fraction for design-day sizing",
                        doorway.connection_id
                    )));
                }
            },
            (None, false) => 0.0,
        };
        if !sizing_open_fraction.is_finite() || !(0.0..=1.0).contains(&sizing_open_fraction) {
            return Err(HaresError::Dwelling(format!(
                "doorway '{}': sizing_open_fraction must be finite and in [0, 1], got {sizing_open_fraction}",
                doorway.connection_id
            )));
        }
        doorways.push(DoorwayConfig {
            connection_id: doorway.connection_id.clone(),
            zone_a,
            zone_b,
            width_m: doorway.width_m,
            height_m: doorway.height_m,
            discharge_coefficient: doorway.discharge_coefficient,
            open_fraction,
            sizing_open_fraction,
        });
    }
    Ok(doorways)
}

/// Apply per-zone constant and scheduled mechanical ventilation from the
/// manifest zones to the solver configuration.
fn apply_zone_ventilation_config(
    building: &Building,
    env: &EnvironmentState,
    primary_zone: ZoneId,
    columns: &HashMap<String, usize>,
    thermal_cfg: &mut ThermalSolverConfig,
) -> Result<BTreeMap<ZoneId, hares_types::ZoneKey>> {
    let mut active_manifest_flows = BTreeMap::new();
    for (idx, zone) in building.zones.iter().enumerate() {
        if zone.kind != hares_types::SpaceKind::Indoor {
            continue;
        }
        let zone_id = env.zones.get(idx).map(|state| state.id).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "zone '{}' has no matching environment zone for ventilation",
                zone.key
            ))
        })?;
        if let Some(flow) = zone.ventilation_flow_m3_s
            && flow > 0.0
        {
            if zone_id == primary_zone {
                thermal_cfg.ventilation_flow_m3_s = flow;
            } else {
                thermal_cfg.ventilation.zone_flow_m3_s.insert(zone_id, flow);
            }
            active_manifest_flows.insert(zone_id, zone.key.clone());
        }
        if let Some(name) = &zone.ventilation_schedule_column {
            let col = schedule_column_index(
                columns,
                name,
                &format!("zone '{}' mechanical ventilation", zone.key),
            )?;
            if zone_id == primary_zone
                && let Some(global_col) = building.ventilation_flow_schedule_col
            {
                if col == global_col {
                    // The primary zone's declaration names the synthetic
                    // global column itself: the legacy global schedule path
                    // already represents it bit-for-bit.
                    continue;
                }
                return Err(HaresError::Dwelling(format!(
                    "zone '{}' declares ventilation_schedule_column '{name}' but the building already declares a different global ventilation flow schedule column",
                    zone.key
                )));
            }
            thermal_cfg
                .ventilation
                .zone_flow_schedule_cols
                .push((zone_id, col));
        }
    }
    Ok(active_manifest_flows)
}

/// Outdoor-facing envelope-area infiltration weights for each indoor zone of
/// a multi-zone building. Explicit manifest weights win; otherwise the weight
/// is the zone's share of the outdoor-facing boundary area. Positive leakage
/// with no exterior exposure basis fails closed.
fn compute_indoor_infiltration_weights(
    building: &Building,
    positive_leakage: bool,
) -> Result<HashMap<usize, f64>> {
    let indoor: Vec<(usize, &hares_input::hpxml::Zone)> = building
        .zones
        .iter()
        .enumerate()
        .filter(|(_, zone)| zone.kind == hares_types::SpaceKind::Indoor)
        .collect();
    if indoor.is_empty() {
        return Ok(HashMap::new());
    }
    let explicit: Vec<Option<f64>> = indoor
        .iter()
        .map(|(_, zone)| zone.infiltration_weight)
        .collect();
    let any_explicit = explicit.iter().any(Option::is_some);
    if any_explicit {
        if explicit.iter().any(Option::is_none) {
            return Err(HaresError::Dwelling(
                "infiltration_weight must be declared for every indoor zone or none".to_string(),
            ));
        }
        let mut weights = HashMap::new();
        let mut sum = 0.0;
        for ((idx, zone), weight) in indoor.iter().zip(explicit) {
            let weight = weight.expect("all weights present");
            if !weight.is_finite() || weight < 0.0 {
                return Err(HaresError::Dwelling(format!(
                    "zone '{}': infiltration_weight must be finite and non-negative, got {weight}",
                    zone.key
                )));
            }
            sum += weight;
            weights.insert(*idx, weight);
        }
        if (sum - 1.0).abs() > 1e-6 {
            return Err(HaresError::Dwelling(format!(
                "infiltration_weight values must sum to 1.0 within 1e-6, got {sum}"
            )));
        }
        return Ok(weights);
    }
    let mut exposure: HashMap<usize, f64> = indoor.iter().map(|(idx, _)| (*idx, 0.0)).collect();
    for boundary in &building.boundaries {
        match (&boundary.interior, &boundary.exterior) {
            (hares_types::ZoneRef::Modelled(key), hares_types::ZoneRef::Outdoor) => {
                if let Some((idx, _)) = indoor.iter().find(|(_, zone)| zone.key == *key) {
                    *exposure.entry(*idx).or_default() += boundary.area_m2;
                }
            }
            (hares_types::ZoneRef::Outdoor, hares_types::ZoneRef::Modelled(key)) => {
                if let Some((idx, _)) = indoor.iter().find(|(_, zone)| zone.key == *key) {
                    *exposure.entry(*idx).or_default() += boundary.area_m2;
                }
            }
            _ => {}
        }
    }
    let total: f64 = exposure.values().sum();
    if total <= 0.0 {
        if positive_leakage {
            return Err(HaresError::Dwelling(
                "the building declares positive whole-building air leakage but no indoor zone has outdoor-facing envelope area to weight it by"
                    .to_string(),
            ));
        }
        return Ok(exposure.into_keys().map(|idx| (idx, 0.0)).collect());
    }
    Ok(exposure
        .into_iter()
        .map(|(idx, area)| (idx, area / total))
        .collect())
}

/// Derive the independent Accurate wiring expectations from the assembled
/// solver boundaries before metadata is populated, so a missing map, column,
/// or metadata entry fails closed instead of silently dropping a surface.
fn physics_wiring_expectations(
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

pub(crate) fn build_default_solvers(
    env: &EnvironmentState,
    sim_config: &SimulationConfig,
    inputs: SolverInputs<'_>,
    warnings: &mut super::WarningLog,
) -> Result<SolverBundle> {
    use hares_envelope::state_space::{OutputMapping, StateSpaceModel};
    use nalgebra::DMatrix;

    let SolverInputs {
        building,
        defaults,
        weather_avgs,
        daily_weather_history,
        equipment_specs,
        overrides,
        natural_ventilation,
        site_elevation_m,
        envelope_scales,
        schedule_column_index,
        interior_lwr_method,
    } = inputs;
    let plan = PhysicsPlan::for_assembly(sim_config, interior_lwr_method);
    let n_zones = env.zones.len().max(1);

    // Log info when multiple zones share the same ZoneType (multi-unit building).
    check_multi_unit_zones(building);

    // Convert building data to envelope-crate input types.
    let zone_inputs = building_to_zone_inputs(building, n_zones);
    // The construction-table policy the run selects: strict_envelope_lut
    // fails a lookup that cannot select a construction, the default relaxes
    // to the legacy fallback with a structured warning.
    let lut_policy = if sim_config.strict_envelope_lut {
        hares_input::LutFilterPolicy::FailClosed
    } else {
        hares_input::LutFilterPolicy::RelaxAndWarn
    };
    // Resolve the site terrain once, before boundary conversion: the static
    // exterior film baseline and the infiltration wind coefficients read the
    // same TerrainClass.
    let terrain = site_type_to_terrain(building.site.site_type.as_ref());
    let boundary_conversion = convert_building_boundaries_with_site(
        building,
        n_zones,
        defaults,
        BoundaryConversionSite {
            avg_wind_m_s: weather_avgs.avg_wind_m_s,
            avg_ambient_c: weather_avgs.avg_ambient_c,
            avg_ground_c: weather_avgs.avg_ground_c,
            terrain,
            envelope_scales: *envelope_scales,
        },
        lut_policy,
    )?;
    // The envelope warnings merge immediately so a later assembly failure
    // cannot discard the warnings that led to it.
    for warning in boundary_conversion.warnings {
        warnings.push_warning(warning);
    }
    let mut boundary_inputs = boundary_conversion.inputs;
    let lut_provenance = boundary_conversion.lut_provenance;
    let exterior_conditions = boundary_conversion.exterior_conditions;
    if let DailyWeatherHistory::NonAnnual { days } = daily_weather_history
        && !boundary_conversion.ground_domains.is_empty()
    {
        warnings.push_warning(hares_types::Warning::new(
            "envelope",
            format!(
                "non-annual ground weather history ({} days) for {} ground domain(s): \
                 using the explicitly approximate harmonic initialization fallback",
                days.len(),
                boundary_conversion.ground_domains.len(),
            ),
        ));
    }
    let ground_domains: Vec<hares_envelope::KivaGroundDomainConfig> = boundary_conversion
        .ground_domains
        .into_iter()
        .enumerate()
        .map(|(index, setup)| {
            let harmonic = || {
                hares_envelope::GroundDomainInitialization::ApproximateHarmonic(
                    hares_physics::kiva_2d::HarmonicWeather {
                        mean_ground_temp_c: env.weather.ground_t_mean_c,
                        amplitude_c: env.weather.ground_t_amplitude_c,
                        phase_day: env.weather.ground_phase_day,
                        day_of_year: env.weather.day_of_year,
                    },
                )
            };
            let initialization = match daily_weather_history {
                DailyWeatherHistory::Annual {
                    days,
                    start_day_of_year,
                } => hares_envelope::GroundDomainInitialization::WeatherHistory {
                    days: days.clone(),
                    start_day_of_year: *start_day_of_year,
                },
                DailyWeatherHistory::NonAnnual { days } => {
                    tracing::warn!(
                        ground_domain = index,
                        days = days.len(),
                        "non-annual ground weather history; using the explicitly approximate \
                         harmonic initialization fallback"
                    );
                    harmonic()
                }
                DailyWeatherHistory::ExternalHarmonic => harmonic(),
            };
            hares_envelope::KivaGroundDomainConfig {
                domain: setup.domain,
                initialization,
                floor_surface_resistance_m2_k_w: setup.floor_surface_resistance_m2_k_w,
                wall_surface_resistance_m2_k_w: setup.wall_surface_resistance_m2_k_w,
                local_wind_factor: setup.local_wind_factor,
            }
        })
        .collect();
    // The envelope scales, after the row selection: the LUT row (or the
    // input's own material layers) is chosen on the declared R unscaled,
    // then the selected layers multiply by the scales.
    super::conversions::apply_envelope_scales(building, &mut boundary_inputs, envelope_scales);

    // Zone air node capacitances [J/K].
    // Use ISA standard atmosphere pressure from the resolved site
    // elevation (the blueprint's resolution of the HPXML site, the
    // weather header and the config's override; the shared parse's
    // building carries its own site only).
    // Cite: ASHRAE HoF 2021 §1.8 Eq.28; ISA 1976 / ICAO Doc 7488.
    let site_pressure_pa = hares_physics::air_properties::standard_pressure_pa(site_elevation_m);
    let zone_capacitances = derive_zone_capacitances(&zone_inputs, site_pressure_pa)
        .map_err(|e| HaresError::Envelope(e.to_string()))?;

    // Build the RC network from material layers where available.
    // StarMesh mode bakes linearized inter-surface radiation conductances
    // into the A-matrix at construction time. ScriptF mode preserves the
    // iterative T⁴ radiosity injection path. The method arrives on the
    // inputs: the production construction names StarMesh, the
    // residual-attribution study's experimental construction names the
    // variant it studies.
    // Every indoor interior RC surface consumes a StarMesh
    // floating-surface Schur map below, and every positive-area fenestration
    // needs its glass-node map for the dynamic ISO 15099 window projection.
    // Requesting the reduction only for those boundaries avoids factoring
    // floating blocks for unconditioned non-ground opaque zones and
    // outdoor-only non-slab opaque surfaces. The PhysicsPlan selects the
    // exact-wiring target set (or the Fast slab-only legacy set) once here.
    let schur_boundary_indices = plan.schur_target_indices(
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
    );
    let outer_schur_boundary_indices = plan.outer_schur_target_indices(|| {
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
    });
    let (rc, envelope_diagnostics) = assemble_building_rc_with_schur_and_outer_targets(
        &boundary_inputs,
        n_zones,
        &zone_capacitances,
        interior_lwr_method,
        Some(&schur_boundary_indices),
        outer_schur_boundary_indices.as_deref(),
    )
    .map_err(HaresError::Envelope)?;

    let BuildingRC {
        a_c,
        b_ext,
        node_index,
        zone_state_rows,
        layer_info,
        outdoor_col,
        ground_cols,
        n_ext,
        node_capacitances,
        surface_schur_maps,
        outer_surface_schur_maps,
        ..
    } = rc;
    let n_states = a_c.nrows();
    if n_states > STATE_COUNT_WARNING_THRESHOLD {
        warnings.push_warning(hares_types::Warning::new(
            "envelope",
            format!(
                "the assembled envelope has {n_states} dynamic thermal states, above the \
                 {STATE_COUNT_WARNING_THRESHOLD}-state review threshold; dense step cost grows \
                 with the square of the state count"
            ),
        ));
    }

    // Build the intermediate SolverBoundary representations.
    let rc_ctx = RCContext {
        layer_info: &layer_info,
        node_index: &node_index,
        envelope_diagnostics: &envelope_diagnostics,
        n_zones,
        n_ext,
    };
    let (solver_boundaries, n_ext_surface_inputs, n_int_surface_inputs) = build_solver_boundaries(
        building,
        &boundary_inputs,
        &exterior_conditions,
        &rc_ctx,
        env,
        weather_avgs,
        interior_lwr_method,
    )?;

    if plan.populates_exact_interior_exchange() {
        for sb in &solver_boundaries {
            if requires_exact_inner_schur(sb) && !sb.has_surface_node {
                return Err(plan.wiring_error(format!(
                    "surface {} ('{}') interior face is missing its floating StarMesh surface \
                     node; the exact interior-convection wiring cannot reconstruct it",
                    sb.surface_idx, building.boundaries[sb.surface_idx].id
                )));
            }
            if requires_exact_inner_schur(sb) && !surface_schur_maps.contains_key(&sb.surface_idx) {
                return Err(plan.wiring_error(format!(
                    "surface {} ('{}') interior face is missing its floating-surface Schur map; \
                     the exact interior-convection wiring did not produce it",
                    sb.surface_idx, building.boundaries[sb.surface_idx].id
                )));
            }
            if sb.exterior_is_indoor_zone
                && sb.outer_wiring.is_some()
                && sb.has_outer_surface_node
                && !outer_surface_schur_maps.contains_key(&sb.surface_idx)
            {
                return Err(plan.wiring_error(format!(
                    "surface {} ('{}') adjacent indoor face is missing its outer floating-surface \
                     Schur map; the exact interior-convection wiring did not produce it",
                    sb.surface_idx, building.boundaries[sb.surface_idx].id
                )));
            }
        }
    }

    // Exact StarMesh Schur/Norton injection is wired for every indoor
    // interior RC surface: it carries an interior RC node (`inner_wiring`) and,
    // in StarMesh mode, a floating-surface Schur map. `surface_schur_maps` is
    // empty in ScriptF mode, so the map's presence is itself the StarMesh gate.
    // ScriptF, non-indoor-zone surfaces, massless boundaries, and the Fast
    // plan's non-slab surfaces keep the two-path convection divider untouched.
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
    let outer_schur_surfaces: HashMap<usize, SchurSurface<'_>> = if plan.uses_outer_schur_surfaces()
    {
        solver_boundaries
            .iter()
            .filter(|sb| {
                sb.exterior_is_indoor_zone && sb.outer_wiring.is_some() && sb.has_outer_surface_node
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
    // Indoor exterior windows carry one dedicated glass-node input
    // column (Norton weights from the floating-surface map) for the dynamic
    // ISO 15099 interior convection transfer and the exact-T^4 longwave
    // source. Column layout extends the existing interior-surface columns.
    // ScriptF mode and the Fast plan keep their static window film and add no
    // window glass-node columns.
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
                "window boundary {} ('{}') has no floating-surface Schur map; the fenestration \
                 Schur target reduction did not produce it",
                sb.surface_idx, building.boundaries[sb.surface_idx].id
            )));
        }
    }
    let n_window_inputs = window_boundary_indices.len();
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
        for sb in &solver_boundaries {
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
    for sb in &solver_boundaries {
        if let Some(&col) = window_input_col_by_surface.get(&sb.surface_idx) {
            inner_face_col_by_boundary.insert(sb.surface_idx, col);
        } else if let Some(schur) = schur_surfaces.get(&sb.surface_idx) {
            inner_face_col_by_boundary.insert(sb.surface_idx, schur.input_col);
        }
        if let Some(schur) = outer_schur_surfaces.get(&sb.surface_idx) {
            outer_face_col_by_boundary.insert(sb.surface_idx, schur.input_col);
        }
    }

    // Augment B_c: [B_ext | ext-surface columns | int-surface columns | window glass-node columns | zone sensible heat].
    let n_total_inputs =
        n_ext + n_ext_surface_inputs + n_int_surface_inputs + n_window_inputs + n_zones;
    let mut b_c = DMatrix::<f64>::zeros(n_states, n_total_inputs);

    // Copy B_ext columns.
    for row in 0..n_states {
        for col in 0..n_ext {
            b_c[(row, col)] = b_ext[(row, col)];
        }
    }

    // Per-exterior-surface injection columns: gain = 1/C_outer_node.
    for sb in &solver_boundaries {
        if let Some(ref ow) = sb.outer_wiring {
            let info = &layer_info[&sb.surface_idx];
            let c_node = node_capacitances
                .get(&info.outer_node)
                .copied()
                .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K)
                .max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
            b_c[(ow.state_row, ow.b_col)] = 1.0 / c_node;
        }
    }

    // Per-interior-surface injection columns: gain = 1/C_inner_node.
    for sb in &solver_boundaries {
        if let Some(ref iw) = sb.inner_wiring {
            let info = &layer_info[&sb.surface_idx];
            let c_node = node_capacitances
                .get(&info.inner_node)
                .copied()
                .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K)
                .max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
            b_c[(iw.state_row, iw.b_col)] = 1.0 / c_node;
        }
    }

    // Eligible surfaces: replace the single surface-node injection with the
    // exact eliminated-network Norton weights `W_I[:, s] / C_i`. A source
    // deposited at the surface's floating node reaches the zone air and the
    // neighbouring surfaces through the true radiation network, not through
    // the convection-only two-path divider the single-entry column encodes.
    if !schur_surfaces.is_empty() {
        let mut c_by_row = vec![0.0_f64; n_states];
        for (&node, &row) in &node_index {
            c_by_row[row] = node_capacitances
                .get(&node)
                .copied()
                .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K)
                .max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
        }
        for sb in &solver_boundaries {
            if let Some(schur) = schur_surfaces.get(&sb.surface_idx)
                && let Some(iw) = sb.inner_wiring.as_ref()
            {
                for row in 0..n_states {
                    b_c[(row, iw.b_col)] = 0.0;
                }
                for &(row, weight) in &schur.map.state_weights {
                    b_c[(row, iw.b_col)] = weight / c_by_row[row];
                }
            }
            if let Some(schur) = outer_schur_surfaces.get(&sb.surface_idx)
                && let Some(ow) = sb.outer_wiring.as_ref()
            {
                for row in 0..n_states {
                    b_c[(row, ow.b_col)] = 0.0;
                }
                for &(row, weight) in &schur.map.state_weights {
                    b_c[(row, ow.b_col)] = weight / c_by_row[row];
                }
            }
        }
    }

    // Window glass-node Norton injection columns, from each window's
    // floating-surface Schur map.
    if !window_input_col_by_surface.is_empty() {
        let mut c_by_row = vec![0.0_f64; n_states];
        for (&node, &row) in &node_index {
            c_by_row[row] = node_capacitances
                .get(&node)
                .copied()
                .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K)
                .max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
        }
        for &window_idx in &window_boundary_indices {
            let sb = &solver_boundaries[window_idx];
            let col = window_input_col_by_surface[&sb.surface_idx];
            let map = surface_schur_maps.get(&sb.surface_idx).ok_or_else(|| {
                HaresError::Envelope(format!(
                    "window boundary {} has no floating-surface Schur map",
                    sb.surface_idx
                ))
            })?;
            b_c.column_mut(col).fill(0.0);
            for &(row, weight) in &map.state_weights {
                b_c[(row, col)] = weight / c_by_row[row];
            }
        }
    }

    // Zone sensible heat columns.
    let zone_input_offset = n_ext + n_ext_surface_inputs + n_int_surface_inputs + n_window_inputs;
    for (zone_idx, &state_row) in zone_state_rows.iter().enumerate() {
        b_c[(state_row, zone_input_offset + zone_idx)] =
            1.0 / zone_capacitances[zone_idx].max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
    }

    let output_mapping = OutputMapping {
        output_count: n_zones,
        node_to_output: zone_state_rows
            .iter()
            .enumerate()
            .map(|(out_idx, &state_row)| (state_row, out_idx, 1.0))
            .collect(),
        input_to_output: Vec::new(),
    };

    let dt_s = sim_config.time_res.num_milliseconds() as f64 / 1000.0;
    let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt_s, &output_mapping)
        .map_err(|err| HaresError::Envelope(format!("state-space setup failed: {err}")))?;

    // --- ThermalSolverConfig ---
    let mut wiring = StateSpaceWiring::default();
    let indoor = indoor_zone(building, env)?;
    let multi_zone = building.is_multi_zone();
    let conditioned_zone_ids: Vec<hares_types::ZoneId> = building
        .zones
        .iter()
        .enumerate()
        .filter(|(_, zone)| {
            zone.is_conditioned()
                && zone.kind != hares_types::SpaceKind::Foundation
                && (zone.kind == hares_types::SpaceKind::Indoor || multi_zone)
        })
        .filter_map(|(idx, _)| env.zones.get(idx).map(|zone| zone.id))
        .collect();
    let mut thermal_cfg = ThermalSolverConfig {
        interior_lwr_method,
        soil_diffusivity_m2_per_day: building.soil_diffusivity_m2_per_day,
        ground_domains,
        multi_zone,
        ..ThermalSolverConfig::new(indoor.id)
    };
    thermal_cfg.doorways = build_doorway_configs(building, env, schedule_column_index)?;
    let manifest_ventilation_flows = apply_zone_ventilation_config(
        building,
        env,
        indoor.id,
        schedule_column_index,
        &mut thermal_cfg,
    )?;
    for (zone_idx, zone) in env.zones.iter().enumerate() {
        wiring
            .zone_state_indices
            .insert(zone.id, zone_state_rows[zone_idx]);
        wiring.zone_output_indices.insert(zone.id, zone_idx);
        wiring
            .zone_sensible_input_indices
            .insert(zone.id, zone_input_offset + zone_idx);
    }
    if let Some(col) = outdoor_col {
        wiring.outdoor_temp_input_indices = vec![col];
    } else {
        wiring.outdoor_temp_input_indices = vec![];
    }
    // Populate ground input indices and their typed drivers. Legacy columns
    // evaluate Kusuda-Achenbach at each depth; Kiva columns read the coupled
    // domain-face interface temperature at each timestep.
    wiring.ground_temp_input_indices = ground_cols.iter().map(|(_, col)| *col).collect();
    wiring.ground_drivers = ground_cols.iter().map(|(driver, _)| *driver).collect();

    // Populate per-zone thermal capacitances [J/K] for energy balance closure check.
    for (zone_idx, zone) in env.zones.iter().enumerate() {
        let cap = zone_capacitances
            .get(zone_idx)
            .copied()
            .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
        wiring.c_zone_j_k.insert(
            zone.id,
            cap.max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K),
        );
    }

    // Forward the full per-node capacitance and index maps to the solver.
    // node_capacitances and node_index are consumed from BuildingRC above;
    // they are no longer borrowed after the B-matrix column normalisation
    // and RCContext usage complete. The solver uses these for full-system
    // energy balance checks (Σ C_i × ΔT_i/dt over all thermal nodes).
    wiring.node_capacitances = node_capacitances;
    wiring.node_index = node_index;

    // Single pass: populate exterior surfaces, window properties, interior surfaces, diagnostics.
    // Zone order is persisted positionally in the thermal snapshot's nested
    // radiation warm-start vectors. Keep it stable across independently built
    // solvers so a checkpoint restored in another process addresses the same
    // zone rather than failing length validation or loading another zone's
    // temperatures.
    let mut surfaces_by_zone: BTreeMap<ZoneId, Vec<hares_envelope::InteriorSurfaceInfo>> =
        BTreeMap::new();
    let diag_by_idx: HashMap<usize, &BoundaryDiagnostic> = envelope_diagnostics
        .boundaries
        .iter()
        .map(|d| (d.boundary_idx, d))
        .collect();

    for sb in &solver_boundaries {
        let ground_driver = boundary_inputs[sb.surface_idx].ground_driver;
        if sb.area_m2 > 0.0
            && boundary_inputs[sb.surface_idx].exterior == ExteriorTarget::Ground
            && let GroundDriver::KivaInterface { .. } = ground_driver
        {
            let driver = ground_driver;
            let diag = diag_by_idx.get(&sb.surface_idx).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "surface {}: Kiva ground interface has no boundary diagnostic",
                    sb.surface_idx
                ))
            })?;
            let (state_index, conductance_w_k, reconstruction) = match layer_info
                .get(&sb.surface_idx)
            {
                Some(info) => {
                    let outer_row = wiring
                        .node_index
                        .get(&info.outer_node)
                        .copied()
                        .ok_or_else(|| {
                            HaresError::Dwelling(format!(
                                "surface {}: Kiva ground outer node {:?} missing from node index",
                                sb.surface_idx, info.outer_node
                            ))
                        })?;
                    let r_outer_half = diag.r_outer_half_m2_k_w.ok_or_else(|| {
                        HaresError::Dwelling(format!(
                            "surface {}: Kiva ground RC path has no outer-half resistance",
                            sb.surface_idx
                        ))
                    })?;
                    let r_ext = diag.r_film_ext_m2_k_w + r_outer_half;
                    if !(r_ext.is_finite() && r_ext > 0.0) {
                        return Err(HaresError::Dwelling(format!(
                            "surface {}: Kiva ground exterior-face resistance must be finite and \
                             positive, got {r_ext}",
                            sb.surface_idx
                        )));
                    }
                    (outer_row, sb.area_m2 / r_ext, None)
                }
                None => {
                    let zone_row = wiring
                        .zone_state_indices
                        .get(&sb.zone_id)
                        .copied()
                        .ok_or_else(|| {
                            HaresError::Dwelling(format!(
                                "surface {}: direct Kiva ground zone {:?} has no state row",
                                sb.surface_idx, sb.zone_id
                            ))
                        })?;
                    let r_ground = diag.r_total_m2_k_w - diag.r_film_int_m2_k_w;
                    if !r_ground.is_finite() {
                        return Err(HaresError::Dwelling(format!(
                            "surface {}: Kiva ground exterior-face resistance must be finite, \
                             got {r_ground}",
                            sb.surface_idx
                        )));
                    }
                    let r_ground = r_ground.max(1e-6);
                    // A massless StarMesh ground edge starts at the floating
                    // surface, not at zone air. Its Schur reconstruction keeps
                    // the soil flux equal and opposite to the full RC network's
                    // convective plus radiative exchange.
                    let reconstruction = if interior_lwr_method
                        == hares_envelope::InteriorLwrMethod::StarMesh
                    {
                        let map = surface_schur_maps.get(&sb.surface_idx).ok_or_else(|| {
                            HaresError::Dwelling(format!(
                                "surface {}: massless StarMesh Kiva boundary has no floating-surface map",
                                sb.surface_idx
                            ))
                        })?;
                        Some(GroundInterfaceReconstruction {
                            temp_from_state: map.state_weights.clone(),
                            temp_from_ext: map.ext_weights.clone(),
                            cross_sources: map
                                .cross_r_th_k_w
                                .iter()
                                .filter_map(|&(sibling_bd, weight)| {
                                    inner_face_col_by_boundary
                                        .get(&sibling_bd)
                                        .copied()
                                        .map(|col| (col, weight))
                                })
                                .chain(map.cross_outer_r_th_k_w.iter().filter_map(
                                    |&(sibling_bd, weight)| {
                                        outer_face_col_by_boundary
                                            .get(&sibling_bd)
                                            .copied()
                                            .map(|col| (col, weight))
                                    },
                                ))
                                .collect(),
                        })
                    } else {
                        None
                    };
                    let conductance_w_k =
                        if interior_lwr_method == hares_envelope::InteriorLwrMethod::StarMesh {
                            sb.area_m2 / r_ground
                        } else {
                            diag.ua_w_per_k
                        };
                    (zone_row, conductance_w_k, reconstruction)
                }
            };
            thermal_cfg.ground_interfaces.push(GroundInterface {
                driver,
                state_index,
                conductance_w_k,
                reconstruction,
            });
        }

        if sb.is_exterior {
            // Dead boundaries carry no nodes and no flux: the RC assembly
            // already skips them (`bd.area_m2 <= 0.0 → continue`), so the
            // solver config must too — otherwise construction-time
            // validation rejects the dead entry (area must be positive) and
            // per-area diagnostics would be meaningless. Minimal test
            // fixtures legitimately contain zero-area placeholder
            // boundaries.
            if sb.area_m2 <= 0.0 {
                continue;
            }
            // Resolve state/input indices: use outer wiring if available, else zone air.
            let (state_index, input_index) = if let Some(ref ow) = sb.outer_wiring {
                (ow.state_row, ow.b_col)
            } else {
                let si = *wiring.zone_state_indices.get(&sb.zone_id).unwrap_or(&0);
                let ii = *wiring
                    .zone_sensible_input_indices
                    .get(&sb.zone_id)
                    .unwrap_or(&(zone_input_offset + sb.zone_idx));
                (si, ii)
            };

            thermal_cfg.exterior_surfaces.push(ExteriorSurfaceInfo {
                surface_id: sb.surface_id,
                state_index,
                input_index,
                area_m2: sb.area_m2,
                emissivity: sb.exterior_emissivity,
                tilt_deg: sb.tilt_deg,
                azimuth_deg: sb.azimuth_deg,
                rad_frac: sb.exterior_rad_frac,
                rad_res_k_w: sb.exterior_rad_res_k_w,
                local_wind_factor: sb.exterior_local_wind_factor,
                roughness_factor: sb.exterior_roughness_factor,
                baseline_conductance_w_k: if sb.r_film_exterior_m2_k_w > 0.0 {
                    sb.area_m2 / sb.r_film_exterior_m2_k_w
                } else {
                    0.0
                },
                absorptance: sb.exterior_solar_absorptance,
                boundary_category: sb.boundary_category,
                sky_dome_factor: sb
                    .window_solar
                    .as_ref()
                    .and_then(|ws| ws.overhang)
                    .map_or(1.0, OverhangGeometry::sky_dome_factor),
                u_factor_w_m2_k: sb
                    .window_solar
                    .as_ref()
                    .map(|ws| ws.u_factor_w_m2_k)
                    .unwrap_or(0.0),
                h_out_w_m2_k: if sb.r_film_exterior_m2_k_w > 1e-9 {
                    1.0 / sb.r_film_exterior_m2_k_w
                } else {
                    hares_physics::film_coefficients::H_OUT_ASHRAE_PEAK
                },
            });
            wiring
                .solar_input_indices
                .insert(sb.surface_id, input_index);

            if let Some(ref ws) = sb.window_solar {
                thermal_cfg.window_properties.insert(
                    sb.surface_id,
                    WindowSolarProperties {
                        shgc: ws.shgc_summer,
                        winter_shgc: ws.shgc_winter,
                        u_factor_w_m2_k: ws.u_factor_w_m2_k,
                        area_m2: ws.window_area_m2,
                        transmittance: ws.transmittance_summer,
                        winter_transmittance: ws.transmittance_winter,
                        radiation_frac: ws.radiation_frac,
                        glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(
                            ws.u_factor_w_m2_k,
                            ws.base_shgc,
                        ),
                        tilt_deg: sb.tilt_deg,
                        azimuth_deg: sb.azimuth_deg,
                        overhang: ws.overhang,
                    },
                );
                thermal_cfg
                    .window_zone_ids
                    .insert(sb.surface_id, sb.zone_id);
            }
        }

        // Add interior surfaces for LWR and solar distribution.
        //
        // Opaque surfaces: R_film_int is convection-only (1/h_conv from TARP).
        // The full LWR flux q is split by the radiation_frac divider:
        //   q × radiation_frac       → surface RC node
        //   q × (1 − radiation_frac) → zone air
        // No double-counting since R_film does not include h_rad.
        //
        // Window surfaces: no RC node (t_idx=None in OCHRE). Only
        // q × (1 − radiation_frac) → zone air. The radiation_frac
        // portion is carried by the window U-factor conduction path.
        let is_window = sb.boundary_category == Some(BoundaryCategory::Window);
        let (interior_zone_type, _) =
            boundary_endpoint_zone_types(building, &building.boundaries[sb.surface_idx])?;
        let include_in_lwr = include_interior_lwr(
            is_window,
            sb.is_exterior,
            Some(&interior_zone_type),
            sb.area_m2,
        );
        if include_in_lwr {
            let (state_idx, input_idx) = if let Some(ref iw) = sb.inner_wiring {
                (iw.state_row, iw.b_col)
            } else {
                let si = *wiring.zone_state_indices.get(&sb.zone_id).unwrap_or(&0);
                let ii = *wiring
                    .zone_sensible_input_indices
                    .get(&sb.zone_id)
                    .unwrap_or(&(zone_input_offset + sb.zone_idx));
                (si, ii)
            };

            let is_floor = if sb.boundary_category == Some(BoundaryCategory::InterzonePartition) {
                (sb.tilt_deg - 180.0).abs() < 1e-9
            } else {
                sb.boundary_category == Some(BoundaryCategory::Floor)
            };

            let (emissivity, solar_absorptance, radiation_frac, rad_res_k_w, driving_temp) =
                if is_window {
                    // Window LWR: emissivity=0.9 per ASHRAE 140-2017 §5.3.1.9
                    // Table 24: ε_ir = 0.9 for ALL interior surfaces including windows.
                    // The 0.84 value is the NFRC glass thermal emissivity for U-factor
                    // rating only; for interior LWR exchange ASHRAE 140 specifies 0.9.
                    // Surface temp driven by outdoor conduction.
                    // radiation_frac from the E+ interior film decomposition
                    // (`hares_physics::solar::window_interior_film_r`):
                    //   res_int = Ri,w(U)
                    //   radiation_frac = res_int / (1/U)
                    const WINDOW_EMISSIVITY: f64 = 0.9;
                    // The interior LWR split belongs to the rated Step-1
                    // U-factor decomposition, not the assembled resistance:
                    // the latter now includes the site exterior film baseline
                    // while the interior film and the glazing stack it divides
                    // against remain the rated U-factor's.
                    let diag = diag_by_idx.get(&sb.surface_idx);
                    let r_total = sb
                        .window_solar
                        .as_ref()
                        .filter(|ws| ws.u_factor_w_m2_k > 0.0)
                        .map(|ws| 1.0 / ws.u_factor_w_m2_k)
                        .or_else(|| diag.map(|d| d.r_total_m2_k_w))
                        .unwrap_or(0.5);
                    let u_window = if r_total > 1e-9 { 1.0 / r_total } else { 2.0 };
                    let res_int = hares_physics::solar::window_interior_film_r(u_window);
                    let rad_frac = (res_int / r_total).clamp(0.0, 1.0);
                    // Exact eliminated-skin resistance for the window
                    // interior film — the shared derivation
                    // (`hares_envelope::skin_rad_coupling`): the window skin
                    // sits between the interior film `res_int` and the rest
                    // of the glazing stack, so the exact coupling is the
                    // parallel combination, not the bare film (which
                    // over-drives the ScriptF window skin when the remaining
                    // stack resistance is comparable to the film).
                    let rad_res = skin_rad_coupling(
                        res_int,
                        (r_total - res_int).max(0.0),
                        sb.area_m2.max(1e-9),
                    )
                    .map_or(res_int / sb.area_m2.max(1e-9), |c| c.rad_res_k_w);
                    (
                        WINDOW_EMISSIVITY,
                        0.0,
                        rad_frac,
                        rad_res,
                        Some(DrivingTemp::Outdoor),
                    )
                } else {
                    // Opaque interior skin: exact parallel form via the
                    // shared constructor (`hares_envelope::skin_rad_coupling`).
                    // When there is no inner half-layer the skin coincides
                    // with the RC node (rad_frac = 1) and the film alone is
                    // the coupling resistance.
                    let r_inner_half = diag_by_idx
                        .get(&sb.surface_idx)
                        .and_then(|d| d.r_inner_half_m2_k_w)
                        .unwrap_or(0.0);
                    let rad_res =
                        skin_rad_coupling(sb.r_film_int_m2_k_w, r_inner_half, sb.area_m2.max(1e-9))
                            .map_or(sb.r_film_int_m2_k_w / sb.area_m2.max(1e-9), |c| {
                                c.rad_res_k_w
                            });
                    (
                        sb.attic_emissivity,
                        sb.interior_solar_absorptance,
                        sb.interior_rad_frac,
                        rad_res,
                        None,
                    )
                };

            // An exact-Schur slab receives all of its absorbed solar and
            // radiant gain at its floating surface node (the input column the
            // Norton weights distribute from), so the divider split is 1.0.
            // Every other surface keeps its computed divider fraction.
            let radiation_frac = if schur_surfaces.contains_key(&sb.surface_idx) {
                1.0
            } else {
                radiation_frac
            };

            surfaces_by_zone.entry(sb.zone_id).or_default().push(
                hares_envelope::InteriorSurfaceInfo {
                    state_index: state_idx,
                    input_index: input_idx,
                    area_m2: sb.area_m2,
                    emissivity,
                    radiation_frac,
                    rad_res_k_w,
                    solar_absorptance,
                    is_floor,
                    tilt_deg: sb.tilt_deg,
                    azimuth_deg: sb.azimuth_deg,
                    driving_temp,
                },
            );
        }

        // Adjacent-zone face: a non-same-zone inter-zone boundary presents a
        // second face to the adjacent zone. Register it in that zone's
        // radiosity (ScriptF) and interior solar distribution (both modes),
        // with its own material node and B-matrix column where one exists.
        // The adjacent face of an indoor-to-indoor partition is wired in
        // StarMesh too so its interior solar gains reach that zone; the other
        // adjacent zones (attic, garage, foundation) keep their established
        // ScriptF-only exterior registration for single-zone parity.
        let register_exterior_face = match sb.inter_zone_idx {
            Some(_) if interior_lwr_method == hares_envelope::InteriorLwrMethod::ScriptF => {
                sb.outer_wiring.is_some() || sb.exterior_is_indoor_zone
            }
            Some(_) => sb.exterior_is_indoor_zone,
            None => false,
        };
        if register_exterior_face
            && let Some(ext_idx) = sb.inter_zone_idx
            && let Some(ext_zone) = env.zones.get(ext_idx)
        {
            let (state_row, b_col) = if let Some(ref ow) = sb.outer_wiring {
                (ow.state_row, ow.b_col)
            } else {
                let si = *wiring.zone_state_indices.get(&ext_zone.id).ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "surface {}: adjacent zone {} has no thermal state row for its \
                         inter-zone partition face",
                        sb.surface_idx, ext_zone.id.0
                    ))
                })?;
                let ii = *wiring
                    .zone_sensible_input_indices
                    .get(&ext_zone.id)
                    .ok_or_else(|| {
                        HaresError::Dwelling(format!(
                            "surface {}: adjacent zone {} has no sensible input column for its \
                             inter-zone partition face",
                            sb.surface_idx, ext_zone.id.0
                        ))
                    })?;
                (si, ii)
            };
            let r_outer_half = diag_by_idx
                .get(&sb.surface_idx)
                .and_then(|d| d.r_outer_half_m2_k_w)
                .unwrap_or(0.0);
            let (radiation_frac, rad_res_k_w) =
                skin_rad_coupling(sb.r_film_exterior_m2_k_w, r_outer_half, sb.area_m2).map_or(
                    (1.0, sb.r_film_exterior_m2_k_w / sb.area_m2.max(1e-9)),
                    |c| (c.rad_frac, c.rad_res_k_w),
                );
            let radiation_frac = if outer_schur_surfaces.contains_key(&sb.surface_idx) {
                1.0
            } else {
                radiation_frac
            };
            // The face's outward normal is the opposite of the boundary's
            // zone-facing normal: flipping both the tilt and the azimuth keeps
            // the cosine beam distribution correct for the adjacent zone.
            let (exterior_tilt_deg, exterior_azimuth_deg) =
                opposite_face_normal(sb.tilt_deg, sb.azimuth_deg);
            surfaces_by_zone.entry(ext_zone.id).or_default().push(
                hares_envelope::InteriorSurfaceInfo {
                    state_index: state_row,
                    input_index: b_col,
                    area_m2: sb.area_m2,
                    emissivity: boundary_inputs[sb.surface_idx].exterior_emissivity,
                    radiation_frac,
                    rad_res_k_w,
                    solar_absorptance: {
                        let bd = &building.boundaries[sb.surface_idx];
                        let (_, exterior_type) = boundary_endpoint_zone_types(building, bd)?;
                        exterior_face_solar_absorptance(bd, &exterior_type)
                    },
                    is_floor: (exterior_tilt_deg - 180.0).abs() < 1e-9,
                    tilt_deg: exterior_tilt_deg,
                    azimuth_deg: exterior_azimuth_deg,
                    driving_temp: None,
                },
            );
        }

        if let Some(cat) = sb.boundary_category {
            let mut pushed_interior_face = false;
            if sb.is_indoor_interior
                && let Some(ref iw) = sb.inner_wiring
            {
                let r_film = sb.r_film_int_m2_k_w;
                let r_zone_to_inner = sb.diagnostic_r_zone_to_inner.unwrap_or(r_film);
                let radiation_frac = if r_zone_to_inner > 0.0 {
                    r_film / r_zone_to_inner
                } else {
                    1.0
                };
                thermal_cfg
                    .boundary_diagnostics
                    .push(BoundaryDiagnosticInfo::RCNode {
                        inner_state_index: iw.state_row,
                        zone_id: sb.zone_id,
                        area_m2: sb.area_m2,
                        tilt_deg: sb.tilt_deg,
                        radiation_frac,
                        category: cat,
                    });
                pushed_interior_face = true;
            } else if !sb.is_indoor_interior
                && let Some(d) = diag_by_idx.get(&sb.surface_idx)
            {
                // A boundary without an RC interior node: a conditioned
                // boundary (a window or fallback-R surface), or an
                // unconditioned ground-coupled surface such as a massless
                // dirt crawlspace floor. The ground case keeps the floor's
                // conduction to the ground node visible as a steady-state
                // diagnostic even though it has no capacitor of its own.
                let is_unconditioned_ground =
                    matches!(d.exterior_target, ExteriorTarget::Ground) && d.n_rc_nodes == 0;
                if (sb.is_exterior && cat == BoundaryCategory::Window) || is_unconditioned_ground {
                    let driving_temp = match d.exterior_target {
                        ExteriorTarget::Outdoor => DrivingTemp::Outdoor,
                        ExteriorTarget::Zone(ext_idx) => {
                            let driving_zone = env.zones.get(ext_idx).ok_or_else(|| {
                                HaresError::Dwelling(format!(
                                    "boundary '{}' exterior zone index {ext_idx} is outside \
                                     the {}-zone environment",
                                    building.boundaries[sb.surface_idx].id,
                                    env.zones.len()
                                ))
                            })?;
                            DrivingTemp::Zone(driving_zone.id)
                        }
                        ExteriorTarget::Ground => DrivingTemp::Ground(d.ground_driver),
                    };
                    thermal_cfg
                        .boundary_diagnostics
                        .push(BoundaryDiagnosticInfo::SteadyState {
                            zone_id: sb.zone_id,
                            ua_w_k: d.ua_w_per_k,
                            driving_temp,
                            category: cat,
                            surface_id: (sb.is_exterior && cat == BoundaryCategory::Window)
                                .then_some(sb.surface_id),
                        });
                    pushed_interior_face = true;
                }
            }
            if !pushed_interior_face
                && sb.is_indoor_interior
                && let Some(d) = diag_by_idx.get(&sb.surface_idx)
            {
                let driving_temp = match d.exterior_target {
                    ExteriorTarget::Ground => DrivingTemp::Ground(d.ground_driver),
                    ExteriorTarget::Outdoor => DrivingTemp::Outdoor,
                    ExteriorTarget::Zone(ext_idx) => {
                        let ext_id = env.zones.get(ext_idx).map(|z| z.id).ok_or_else(|| {
                            HaresError::Dwelling(format!(
                                "surface {}: exterior diagnostic zone index {} is missing from \
                                 the environment zone state",
                                sb.surface_idx, ext_idx
                            ))
                        })?;
                        DrivingTemp::Zone(ext_id)
                    }
                };
                thermal_cfg
                    .boundary_diagnostics
                    .push(BoundaryDiagnosticInfo::SteadyState {
                        zone_id: sb.zone_id,
                        ua_w_k: d.ua_w_per_k,
                        driving_temp,
                        category: cat,
                        surface_id: (sb.is_exterior && cat == BoundaryCategory::Window)
                            .then_some(sb.surface_id),
                    });
            }
            // The adjacent face of an indoor-to-indoor partition carries its
            // own per-zone diagnostic in the adjacent zone.
            if sb.exterior_is_indoor_zone
                && let Some(ext_idx) = sb.inter_zone_idx
                && let Some(ext_zone) = env.zones.get(ext_idx)
            {
                if let Some(ref ow) = sb.outer_wiring {
                    let r_film = sb.r_film_exterior_m2_k_w;
                    let r_outer_half = diag_by_idx
                        .get(&sb.surface_idx)
                        .and_then(|d| d.r_outer_half_m2_k_w)
                        .unwrap_or(0.0);
                    let denom = r_film + r_outer_half;
                    let radiation_frac = if denom > 0.0 { r_film / denom } else { 1.0 };
                    let (exterior_tilt_deg, _) = opposite_face_normal(sb.tilt_deg, sb.azimuth_deg);
                    thermal_cfg
                        .boundary_diagnostics
                        .push(BoundaryDiagnosticInfo::RCNode {
                            inner_state_index: ow.state_row,
                            zone_id: ext_zone.id,
                            area_m2: sb.area_m2,
                            tilt_deg: exterior_tilt_deg,
                            radiation_frac,
                            category: cat,
                        });
                } else if let Some(d) = diag_by_idx.get(&sb.surface_idx) {
                    thermal_cfg
                        .boundary_diagnostics
                        .push(BoundaryDiagnosticInfo::SteadyState {
                            zone_id: ext_zone.id,
                            ua_w_k: d.ua_w_per_k,
                            driving_temp: DrivingTemp::Zone(sb.zone_id),
                            category: cat,
                            surface_id: None,
                        });
                }
            }
        }
    }

    // The diffuse distribution's window shares accumulate in surface-id
    // order: the map's per-process iteration order would vary the float
    // accumulation bit by bit and break the bit-exact goldens.
    thermal_cfg.window_ids_sorted = {
        let mut ids: Vec<u32> = thermal_cfg.window_zone_ids.keys().copied().collect();
        ids.sort_unstable();
        ids
    };

    // Always populate interior_solar_zones so that solar distribution works
    // in both StarMesh and ScriptF modes. In StarMesh mode, interior_lwr_zones
    // is empty but solar still needs surface metadata for the radiation_frac split.
    for (zid, surfaces) in &surfaces_by_zone {
        let solar_surfaces: Vec<InteriorSolarSurfaceInfo> = surfaces
            .iter()
            .map(|s| InteriorSolarSurfaceInfo {
                input_index: Some(s.input_index),
                area_m2: s.area_m2,
                solar_absorptance: s.solar_absorptance,
                radiation_frac: s.radiation_frac,
                is_floor: s.is_floor,
                tilt_deg: s.tilt_deg, // interior-face tilt (interior LWR surface)
                azimuth_deg: s.azimuth_deg,
            })
            .collect();
        if !solar_surfaces.is_empty() {
            thermal_cfg
                .interior_solar_zones
                .push(InteriorSolarZoneConfig {
                    zone_id: *zid,
                    surfaces: solar_surfaces,
                });
        }
    }

    if plan.populates_exact_interior_exchange() {
        // -- Two-sided StarMesh interior TARP convection metadata -----------------
        // Every indoor interior RC surface registers the reconstructed
        // surface temperature (the Schur reconstruction weights), its orientation,
        // and the static film the A-matrix carries. The surface-input column is the
        // same column the surface's solar and radiant gain lands in, so the
        // projection's source swap and the base conduction share one column.
        // ScriptF and non-Schur surfaces keep the frozen static film.
        for sb in &solver_boundaries {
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
            let cross_surface_inputs: Vec<(usize, f64)> =
                schur
                    .map
                    .cross_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        inner_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    })
                    .chain(schur.map.cross_outer_r_th_k_w.iter().filter_map(
                        |&(sibling_bd, weight)| {
                            outer_face_col_by_boundary
                                .get(&sibling_bd)
                                .copied()
                                .map(|col| (col, weight))
                        },
                    ))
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
        for sb in &solver_boundaries {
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
            let cross_surface_inputs: Vec<(usize, f64)> =
                schur
                    .map
                    .cross_r_th_k_w
                    .iter()
                    .filter_map(|&(sibling_bd, weight)| {
                        inner_face_col_by_boundary
                            .get(&sibling_bd)
                            .copied()
                            .map(|col| (col, weight))
                    })
                    .chain(schur.map.cross_outer_r_th_k_w.iter().filter_map(
                        |&(sibling_bd, weight)| {
                            outer_face_col_by_boundary
                                .get(&sibling_bd)
                                .copied()
                                .map(|col| (col, weight))
                        },
                    ))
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
        for sb in &solver_boundaries {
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
            let Some(&input_col) = face_col_by_zone_boundary.get(&(sb.zone_id, sb.surface_idx))
            else {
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
                let cross_surface_inputs = outer_map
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
                    radiation_surface_index_by_boundary
                        .insert(surface_idx, radiation_surfaces.len());
                }
                radiation_surfaces.push(surface);
            }
            radiation_enclosures.push(InteriorRadiationEnclosure {
                surface_start,
                surface_len: radiation_surfaces.len() - surface_start,
            });
        }
        let mut window_surfaces = Vec::with_capacity(window_boundary_indices.len());
        for &window_idx in &window_boundary_indices {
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
    }

    // Group surfaces_by_zone into interior_lwr_zones.
    // Only populate when using ScriptF mode — StarMesh bakes radiation
    // conductances into the A-matrix at construction time, so per-timestep
    // ScriptF injection is not needed (and would double-count).
    if interior_lwr_method == hares_envelope::InteriorLwrMethod::ScriptF {
        for (zid, surfaces) in surfaces_by_zone {
            if surfaces.len() >= 2 {
                let mut zone_cfg = hares_envelope::InteriorLwrZoneConfig {
                    zone_id: zid,
                    surfaces,
                    scriptf: None,
                };
                zone_cfg.compute_scriptf();
                thermal_cfg.interior_lwr_zones.push(zone_cfg);
            }
        }
    }

    // --- Site-level terrain and shielding ---
    // These drive terrain-corrected wind coefficients for all ELA
    // infiltration (the conditioned zone uses them via
    // aim2_coefficients_from_ach50; attic and garage via the
    // parameterized convenience functions). A missing site type or
    // shielding takes OS-HPXML's default;
    // `conversions::envelope_input_warnings` reports it. The shielding
    // resolves where a method consumes it: the conditioned zone's AIM-2
    // record, a vented attic's ELA coefficients and a garage's ELA
    // coefficients; an unvented attic exchanges its 0.1 ACH and reads
    // neither the shielding nor the facility type its default reads.
    let shielding_of = || {
        shielding_to_class(
            building.site.shielding_of_home.as_ref(),
            building.residential_facility_type.as_deref(),
        )
    };

    // The AIM-2's evaluated defaults, recorded on the bundle when the
    // conditioned zone's AIM-2 path runs: the height and flue the model
    // actually ran at, and the shielding it read.
    let mut aim2_record: Option<crate::resolved::Aim2Defaults> = None;
    // The natural-ventilation read-back, built from the assembled AFN
    // configuration and the geometry provenance recorded above. `None` on a
    // dwelling with no operable windows.
    let mut resolved_natural_ventilation: Option<crate::resolved::ResolvedNaturalVentilation> =
        None;

    // --- Per-zone infiltration (Walker-Wilson 1998 / ASHRAE HOF Ch. 16) ---
    // Each zone gets a physics-appropriate infiltration method.
    // Conditioned zone uses AIM-2 model when ACH50 (or a convertible metric) is available.
    // Priority: ACH50 > CFM50 > ELA.
    {
        use hares_envelope::InfiltrationMethod;
        use hares_physics::infiltration::{
            Aim2Params, FoundationLeakageClass, N_I_DEFAULT, aim2_coefficients_from_ach50,
        };

        use hares_input::hpxml::infiltration_geometry::{foundation_top_m, walls_top_m};
        let exterior_ach50 = unit_exterior_ach50(building)?;
        let multi_zone_weights = if building.is_multi_zone() {
            let positive_leakage = exterior_ach50.is_some_and(|ach| ach > 0.0)
                || building
                    .infiltration_constant_ach
                    .is_some_and(|ach| ach > 0.0);
            Some(compute_indoor_infiltration_weights(
                building,
                positive_leakage,
            )?)
        } else {
            None
        };
        let height_above_grade =
            |height: std::result::Result<f64, hares_input::hpxml::HpxmlError>| {
                height.map_err(|err| HaresError::Dwelling(format!("height above grade: {err}")))
            };
        for (zone_idx, bz) in building.zones.iter().enumerate() {
            let zone_id = env.zones.get(zone_idx).map(|z| z.id).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "building zone {zone_idx} (key '{}') has no matching environment zone; the \
                         environment must declare a zone for every building zone",
                    bz.key
                ))
            })?;

            let method = if let Some(weights) = multi_zone_weights.as_ref()
                && bz.kind == hares_types::SpaceKind::Indoor
            {
                let weight = weights.get(&zone_idx).copied().unwrap_or(0.0);
                if let Some(ach) = building.infiltration_constant_ach {
                    InfiltrationMethod::Ach { ach: ach * weight }
                } else if let Some(ach50_total) = exterior_ach50 {
                    if weight == 0.0 {
                        InfiltrationMethod::Ach { ach: 0.0 }
                    } else {
                        let volume = bz.volume_m3.ok_or_else(|| {
                            HaresError::Dwelling(format!(
                                "indoor zone {} (key '{}') has no volume for per-zone infiltration",
                                zone_id.0, bz.key
                            ))
                        })?;
                        let foundation = if has_vented_crawlspace(building) {
                            FoundationLeakageClass::VentedCrawlspace
                        } else {
                            FoundationLeakageClass::Other
                        };
                        let h = match building.infiltration_height_m {
                            Some(height_m) => height_m,
                            None => hares_input::hpxml::infiltration_geometry::infiltration_height_estimate_m(building)
                                .map_err(|err| HaresError::Dwelling(format!("infiltration height: {err}")))?,
                        };
                        let flue = match building.has_flue_or_chimney {
                            Some(has_flue) => has_flue,
                            None => {
                                let empty_root = Value::Object(serde_json::Map::new());
                                let overrides_root = overrides.unwrap_or(&empty_root);
                                super::conversions::flue_or_chimney_in_conditioned_space(
                                    env,
                                    building,
                                    equipment_specs,
                                    overrides_root,
                                )?
                            }
                        };
                        let shielding = shielding_of()?;
                        if aim2_record.is_none() {
                            aim2_record = Some(crate::resolved::Aim2Defaults {
                                height_m: h,
                                has_flue: flue,
                                shielding,
                            });
                        }
                        let ach50 =
                            ach50_total * weight * (building.conditioned_volume_m3 / volume);
                        let coeffs = aim2_coefficients_from_ach50(&Aim2Params {
                            ach50,
                            volume_m3: volume,
                            infiltration_height_m: h,
                            foundation,
                            shielding,
                            terrain,
                            has_flue: flue,
                            n_i: N_I_DEFAULT,
                            floors_above_grade: building.floors_above_grade,
                        });
                        InfiltrationMethod::AshraeWindStack {
                            c_s: coeffs.c_s,
                            c_w: coeffs.c_w,
                            shielding_coeff: coeffs.shelter_coeff,
                            n_i: coeffs.n_i,
                        }
                    }
                } else if bz.conditioning == hares_types::Conditioning::Unconditioned {
                    InfiltrationMethod::Ach { ach: 0.0 }
                } else {
                    return Err(HaresError::Dwelling(
                        "the building declares no air infiltration measurement and no \
                         constant air changes rate: OS-HPXML errors on the missing \
                         measurement (airflow.rb:124, 'Could not find air infiltration \
                         measurement.'); declare an infiltration measurement (ACH, CFM, \
                         ELA or SLA) or a constant ACH"
                            .into(),
                    ));
                }
            } else {
                match (bz.kind, bz.conditioning) {
                    (hares_types::SpaceKind::Indoor, hares_types::Conditioning::Conditioned) => {
                        if let Some(ach) = building.infiltration_constant_ach {
                            InfiltrationMethod::Ach { ach }
                        } else if let Some(ach50) = exterior_ach50 {
                            let foundation = if has_vented_crawlspace(building) {
                                FoundationLeakageClass::VentedCrawlspace
                            } else {
                                FoundationLeakageClass::Other
                            };
                            // The infiltration height the AIM-2 model runs at:
                            // the declared `<InfiltrationHeight>`, else
                            // OS-HPXML's estimate (defaults.rb:5789-5856,
                            // `get_infiltration_height_and_volume`).
                            let h = match building.infiltration_height_m {
                                Some(height_m) => height_m,
                                None => {
                                    let estimated = hares_input::hpxml::infiltration_geometry::infiltration_height_estimate_m(building).map_err(|err| {
                                    HaresError::Dwelling(format!("infiltration height: {err}"))
                                })?;
                                    tracing::debug!(
                                        infiltration_height_m = estimated,
                                        "the HPXML declares no InfiltrationHeight; the AIM-2 height is the OpenStudio-HPXML estimate"
                                    );
                                    estimated
                                }
                            };
                            // The flue flag the AIM-2 model runs at: the
                            // declared element, else OS-HPXML's rule
                            // (defaults.rb:5096-5132) over the systems'
                            // post-merge efficiencies.
                            let flue = match building.has_flue_or_chimney {
                                Some(has_flue) => has_flue,
                                None => {
                                    let empty_root = Value::Object(serde_json::Map::new());
                                    let overrides_root = overrides.unwrap_or(&empty_root);
                                    let has_flue =
                                        super::conversions::flue_or_chimney_in_conditioned_space(
                                            env,
                                            building,
                                            equipment_specs,
                                            overrides_root,
                                        )?;
                                    tracing::debug!(
                                        has_flue,
                                        "the HPXML declares no HasFlueOrChimneyInConditionedSpace; the AIM-2 flue flag is the OpenStudio-HPXML rule over the resolved heating systems and water heaters"
                                    );
                                    has_flue
                                }
                            };
                            let shielding = shielding_of()?;
                            aim2_record = Some(crate::resolved::Aim2Defaults {
                                height_m: h,
                                has_flue: flue,
                                shielding,
                            });
                            let coeffs = aim2_coefficients_from_ach50(&Aim2Params {
                                ach50,
                                volume_m3: building.conditioned_volume_m3,
                                infiltration_height_m: h,
                                foundation,
                                shielding,
                                terrain,
                                has_flue: flue,
                                n_i: N_I_DEFAULT,
                                floors_above_grade: building.floors_above_grade,
                            });

                            #[cfg(feature = "observe")]
                            tracing::info!(
                                target: "observe",
                                zone_type = "conditioned",
                                ?shielding,
                                ?terrain,
                                zone_idx,
                                c_s = coeffs.c_s,
                                c_w = coeffs.c_w,
                                shelter_coeff = coeffs.shelter_coeff,
                                n_i = coeffs.n_i,
                                "conditioned zone AIM-2 infiltration coefficients"
                            );

                            InfiltrationMethod::AshraeWindStack {
                                c_s: coeffs.c_s,
                                c_w: coeffs.c_w,
                                shielding_coeff: coeffs.shelter_coeff,
                                n_i: coeffs.n_i,
                            }
                        } else {
                            return Err(HaresError::Dwelling(
                                "the building declares no air infiltration measurement and no \
                             constant air changes rate: OS-HPXML errors on the missing \
                             measurement (airflow.rb:124, 'Could not find air infiltration \
                             measurement.'); declare an infiltration measurement (ACH, CFM, \
                             ELA or SLA) or a constant ACH"
                                    .into(),
                            ));
                        }
                    }
                    (hares_types::SpaceKind::Attic, _) => attic_infiltration_method(
                        bz,
                        || height_above_grade(walls_top_m(building)),
                        weather_avgs.wsf,
                        shielding_of,
                        terrain,
                        zone_idx,
                    )?,
                    (hares_types::SpaceKind::Garage, _) => garage_infiltration_method(
                        bz,
                        exterior_ach50,
                        height_above_grade(foundation_top_m(building))?,
                        shielding_of,
                        terrain,
                        zone_idx,
                    )?,
                    (hares_types::SpaceKind::Foundation, _) => {
                        foundation_infiltration_method(bz, weather_avgs.wsf)?
                    }
                    (hares_types::SpaceKind::Indoor, hares_types::Conditioning::Unconditioned) => {
                        continue;
                    }
                }
            };

            thermal_cfg.infiltration.push((zone_id, method));
        }
    }

    // --- Mechanical ventilation from equipment specs ---
    // With no ventilation fan or scheduled flow configured the mechanical
    // baseline is zero on both sides, which is a balanced baseline. A raw
    // schedule with nonzero flow has no direction declaration, so it retains
    // the Unknown fallback rather than masquerading as balanced. A configured
    // fan overwrites this from its own resolved direction.
    if building
        .ventilation_flow_schedule_values
        .iter()
        .all(|&flow| flow == 0.0)
    {
        thermal_cfg.ventilation.mechanical_direction =
            hares_physics::duct_model::MechanicalVentilationDirection::Balanced;
    }
    let multi_zone = building.is_multi_zone();
    let baseline_ventilation_physics = super::ventilation_roster::from_config(&thermal_cfg);
    let ventilation_baseline = super::ventilation_roster::VentilationBaseline {
        roster: hares_envelope::VentilationRosterUpdate::from_solver_config(&thermal_cfg),
        manifest_flows: manifest_ventilation_flows,
    };
    let mut ventilation_fan_roster = Vec::new();
    for vent_spec in equipment_specs
        .iter()
        .filter(|s| s.name == "Ventilation Fan")
        .take(if multi_zone { usize::MAX } else { 1 })
    {
        let typed_zone = vent_spec
            .typed_config
            .as_ref()
            .and_then(|tc| tc.typed::<hares_equipment::VentilationConfig>().ok())
            .and_then(|cfg| cfg.zone_id);
        let param_zone = vent_spec
            .parameters
            .get("zone_id")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok());
        let vent_zone = if let Some(zone_id) = typed_zone.or(param_zone) {
            ZoneId(zone_id)
        } else if let Some(key) = vent_spec.zone_key.as_ref() {
            let idx = building.zone_index_by_key(key).ok_or_else(|| {
                HaresError::Dwelling(format!("Ventilation Fan references unknown zone '{}'", key))
            })?;
            ZoneId(u16::try_from(idx + 1).map_err(|_| {
                HaresError::Dwelling(format!("zone '{}' id exceeds the u16 zone range", key))
            })?)
        } else {
            indoor.id
        };
        let typed_cfg = vent_spec
            .typed_config
            .as_ref()
            .map(|config| config.typed::<hares_equipment::VentilationConfig>())
            .transpose()
            .map_err(|err| {
                HaresError::Dwelling(format!(
                    "Ventilation Fan typed config could not be read: {err}"
                ))
            })?;
        let physics = if let Some(config) = typed_cfg.as_ref() {
            super::ventilation_roster::from_typed(config)
        } else {
            super::ventilation_roster::from_raw(&vent_spec.parameters, baseline_ventilation_physics)
        };
        super::ventilation_roster::validate_manifest_zone_exclusivity(
            vent_spec.effective_instance_name(),
            vent_zone,
            &ventilation_baseline.manifest_flows,
        )?;
        if multi_zone {
            ventilation_fan_roster.push((
                vent_spec.effective_instance_name().to_string(),
                vent_zone,
                physics,
            ));
        }
        if let Some(cfg) = typed_cfg {
            if vent_zone == indoor.id {
                thermal_cfg.ventilation_flow_m3_s = cfg.flow_rate_m3_s;
            } else {
                thermal_cfg
                    .ventilation
                    .zone_flow_m3_s
                    .insert(vent_zone, cfg.flow_rate_m3_s);
            }
        } else {
            let flow = vent_spec
                .parameters
                .get("flow_rate_m3_s")
                .and_then(Value::as_f64);
            if vent_zone == indoor.id {
                if let Some(flow_m3_s) = flow {
                    thermal_cfg.ventilation_flow_m3_s = flow_m3_s;
                }
            } else {
                thermal_cfg
                    .ventilation
                    .zone_flow_m3_s
                    .insert(vent_zone, flow.unwrap_or(0.0));
            }
        }
        super::ventilation_roster::apply(physics, &mut thermal_cfg);
    }
    if multi_zone {
        super::ventilation_roster::validate_fan_roster(&ventilation_fan_roster)?;
    }

    // --- Scheduled mechanical ventilation (the synthetic fixture's fan schedule) ---
    // The building's flow-schedule column is the synthetic builder's
    // emission: the fixture's `[ventilation] flow_schedule_m3_s` expanded
    // to per-step values. The solver reads the column's value from the
    // schedule payload every step, so the flow is a runtime input; the
    // equipment-spec constants above remain the default when no column is
    // declared.
    // The scheduled fan's airflow combination: Quadrature unless the
    // building's fixture declares the additive night-ventilation mode.
    thermal_cfg.ventilation.scheduled_combination = building.ventilation_flow_schedule_combination;
    if let Some(col) = building.ventilation_flow_schedule_col {
        thermal_cfg.ventilation.flow_schedule_col = Some(col);

        // The scheduled flow's discretized variants: each distinct non-zero
        // rate's sensible conductance joins the continuous matrices on the
        // indoor zone's air row (and its outdoor driving column) before the
        // zero-order-hold discretization, so the step's within-step dynamics
        // move the surface nodes against the fan-pinned zone air: the exact
        // ZOH of the linear airflow coupling. Without a variant the surfaces
        // integrate against a fan-free air node (they equilibrate with it,
        // losing the purge's mass discharge) and the fan's conductance rides
        // only the zone row's post-step diagonal. OCHRE's
        // `linearize_infiltration` mode (Envelope.py
        // `add_infiltration_resistances`) puts the same conductance in its RC
        // network; the full-column Woodbury coupling keeps the residual.
        // The conductance uses the construction-time operating density (the
        // ISA pressure at the site elevation, the annual-mean ambient, dry
        // air); the per-step density's ratio and the infiltration and
        // natural-ventilation shares stay on the coupling. For the thermal
        // state the combination mode enters through h_inf_w_k; the coupling
        // subtracts the variant's baked fan conductance from it, so neither
        // combination double-counts the fan or drops the remaining share.
        if !building.ventilation_flow_schedule_values.is_empty() {
            let zone_idx = env
                .zones
                .iter()
                .position(|z| z.id == indoor.id)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "the ventilation flow schedule's zone {} is not in the env's zones",
                        indoor.id.0
                    ))
                })?;
            let zone_row = zone_state_rows[zone_idx];
            let c_zone_j_k =
                zone_capacitances[zone_idx].max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
            let rho_nominal_kg_m3 = hares_physics::air_properties::moist_air_density_kg_m3(
                site_pressure_pa,
                weather_avgs.avg_ambient_c,
                0.0,
            );
            // The fan's driving temperature is the outdoor dry bulb: the same
            // external column the envelope's other outdoor couplings read. A
            // building with no outdoor-facing boundary has no outdoor column
            // and cannot declare a fan schedule (the envelope assembly would
            // have nothing to ventilate against).
            let outdoor_col_idx = outdoor_col.ok_or_else(|| {
                HaresError::Envelope(
                    "the building declares a ventilation flow schedule but the RC network \
                     has no outdoor driving column"
                        .to_string(),
                )
            })?;
            for &flow_m3_s in &building.ventilation_flow_schedule_values {
                let unrecovered_conductance_w_k = rho_nominal_kg_m3 * flow_m3_s * CP_DRY_AIR_J_KG_K;
                let forced_conductance_w_k = unrecovered_conductance_w_k;
                let mut a_c_with_flow = a_c.clone();
                let mut b_c_with_flow = b_c.clone();
                a_c_with_flow[(zone_row, zone_row)] -= forced_conductance_w_k / c_zone_j_k;
                b_c_with_flow[(zone_row, outdoor_col_idx)] += forced_conductance_w_k / c_zone_j_k;
                let variant_model = StateSpaceModel::from_continuous(
                    &a_c_with_flow,
                    &b_c_with_flow,
                    dt_s,
                    &output_mapping,
                )
                .map_err(|err| {
                    HaresError::Envelope(format!(
                        "ventilation flow variant {flow_m3_s} m3/s discretization \
                                 failed: {err}"
                    ))
                })?;
                thermal_cfg
                    .ventilation
                    .flow_models
                    .push(VentilationFlowModel {
                        flow_m3_s,
                        forced_conductance_w_k,
                        unrecovered_conductance_w_k,
                        model: variant_model,
                    });
            }
        }
    }

    // --- Natural ventilation through operable windows ---
    // Per-facade, per-storey AFN apertures from the parsed window and wall
    // geometry. The openable area is the window area times its operable
    // fraction times the sash share; the solver's AFN model applies the
    // runtime open fraction, yielding OpenStudio-HPXML's
    // `area * fraction_operable * 0.5 * 0.2`.
    {
        let ceiling_height_m = building_ceiling_height_m(building)?;
        let assembled = build_natural_ventilation_openings(building, ceiling_height_m)?;
        // The policy: the validated override when the dwelling declares one,
        // else the canonical default override resolved once.
        let default_control;
        let control = match natural_ventilation {
            Some(control) => control,
            None => {
                default_control = hares_input::NaturalVentilationOverride::default().resolve()?;
                &default_control
            }
        };
        let policy = natural_ventilation_policy(control)?;
        let open_fraction = control.open_fraction;
        let close_on_hvac = control.close_on_hvac;
        let max_ach = control.max_ach;
        // An active mode needs operable area to open; `NoVent` is legal with
        // none, and still reports a resolved `no_vent` entry.
        if assembled.is_empty()
            && !matches!(policy, NaturalVentilationPolicy::NoVent)
            && natural_ventilation.is_some()
        {
            return Err(HaresError::Dwelling(format!(
                "the '{}' override requests an active mode but the dwelling has no \
                 operable window area",
                hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
            )));
        }
        if !assembled.is_empty() || natural_ventilation.is_some() {
            let config = NaturalVentilationConfig {
                openings: assembled.iter().map(|opening| opening.spec).collect(),
                terrain,
                open_fraction,
                max_ach,
                close_on_hvac,
                policy,
            };
            resolved_natural_ventilation = Some(crate::resolved::resolved_natural_ventilation(
                &config, &assembled,
            ));
            thermal_cfg.natural_ventilation = vec![(indoor.id, config)];
        }
    }

    let non_window_input_count = n_ext + n_ext_surface_inputs + n_int_surface_inputs + n_zones;
    let expectations = physics_wiring_expectations(
        plan,
        building,
        &solver_boundaries,
        &wiring,
        env,
        &window_input_col_by_surface,
        non_window_input_count,
    )?;
    plan.validate(&thermal_cfg, n_total_inputs, &expectations)?;

    let initial_temp = indoor.temperature_c;
    let thermal_solver = ThermalSolver::new_with_conditioned_zones(
        model,
        wiring,
        thermal_cfg,
        dt_s,
        env,
        initial_temp,
        &conditioned_zone_ids,
    )
    .map_err(|err| HaresError::Envelope(format!("thermal solver init failed: {err}")))?;
    let resolved_physics = plan.resolved_physics(thermal_solver.config());

    let humidity_solver = HumiditySolver::new(HumiditySolverConfig::default(), env);
    let electrical_solver = ElectricalSolver::new(ElectricalSolverConfig::default())
        .map_err(|err| HaresError::Envelope(format!("electrical solver init failed: {err}")))?;
    // The fluid solver is constructed after equipment instantiation, from the
    // equipment's own fluid port declarations (see the assembly site in
    // `Dwelling::new`); the loop-type map cannot be built here from specs
    // without name matching.

    let zone_caps: Vec<(ZoneId, f64)> = env
        .zones
        .iter()
        .enumerate()
        .map(|(i, z)| {
            let cap = zone_capacitances
                .get(i)
                .copied()
                .unwrap_or(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K);
            (
                z.id,
                cap.max(hares_envelope::boundary_rc::MIN_CAPACITANCE_J_K),
            )
        })
        .collect();

    // The envelope's resolved-parameter read-back: the assembled
    // boundaries and windows, from the same inputs and diagnostics the RC
    // network was built from. The solver's config owns the resolved
    // window properties after construction.
    let resolved_envelope = crate::resolved::resolved_envelope(
        building,
        &boundary_inputs,
        &envelope_diagnostics.boundaries,
        &thermal_solver.config().window_properties,
        &thermal_solver.config().window_ids_sorted,
        &lut_provenance,
    )?;

    let resolved_infiltration =
        crate::resolved::resolved_infiltration(building, aim2_record.as_ref(), shielding_of().ok());

    Ok(SolverBundle {
        thermal: thermal_solver,
        humidity: humidity_solver,
        electrical: electrical_solver,
        ventilation_baseline,
        zone_capacitances_j_k: zone_caps,
        resolved_envelope,
        resolved_infiltration,
        resolved_natural_ventilation,
        resolved_physics,
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        envelope_diagnostics,
    })
}

/// Applies a raw-parameter ventilation fan's fields to the thermal solver's
/// ventilation configuration. A declared `ventilation_type` uses the typed
/// config's direction inference. Without a type, only an explicit balanced
/// declaration establishes direction; other raw configs stay `Unknown` so
/// the dynamic duct model fails closed to its static path.
#[cfg(test)]
fn apply_raw_ventilation_params(
    params: &serde_json::Map<String, Value>,
    thermal_cfg: &mut ThermalSolverConfig,
) {
    if let Some(flow_m3_s) = params.get("flow_rate_m3_s").and_then(Value::as_f64) {
        thermal_cfg.ventilation_flow_m3_s = flow_m3_s;
    }
    let baseline = super::ventilation_roster::from_config(thermal_cfg);
    let physics = super::ventilation_roster::from_raw(params, baseline);
    super::ventilation_roster::apply(physics, thermal_cfg);
}

/// Air changes of an unvented crawlspace, unconditioned basement or unvented
/// attic (OS-HPXML airflow.rb:10, `UnventedSpaceACH`).
const UNVENTED_SPACE_ACH: f64 = 0.1;

/// ASHRAE 62.2 reference height, ft (OS-HPXML airflow.rb:11).
const ASHRAE_622_REFERENCE_HEIGHT_FT: f64 = 8.202;

/// A foundation zone's air exchange as OS-HPXML models it
/// (airflow.rb:1617-1655): a vented crawlspace runs at the annual-average ACH
/// its specific leakage area gives, `1000 sla (h / 8.202 ft)^0.4 WSF`
/// (`get_infiltration_ACH_from_SLA`, airflow.rb:2781-2797, with the space's
/// height and the reference height as the average ceiling); an unvented
/// crawlspace or unconditioned basement at 0.1 ACH. A conditioned basement
/// or crawlspace is conditioned space in OS-HPXML, inside the dwelling's
/// own infiltration volume, so it has no exchange of its own.
fn foundation_infiltration_method(
    zone: &hares_input::hpxml::Zone,
    wsf: Option<f64>,
) -> Result<hares_envelope::InfiltrationMethod> {
    use hares_envelope::InfiltrationMethod;

    if let Some(ach) = zone.ventilation_ach {
        return Ok(InfiltrationMethod::Ach { ach });
    }
    let location = zone.hpxml_location.as_deref().ok_or_else(|| {
        HaresError::Dwelling("a foundation zone has no HPXML location to infiltrate by".into())
    })?;
    let ach = match location {
        VENTED_CRAWLSPACE => {
            let wsf = wsf.ok_or_else(|| {
                HaresError::Dwelling(format!("'{location}' needs the weather's WSF"))
            })?;
            let sla = zone.ventilation_sla.ok_or_else(|| {
                HaresError::Dwelling(format!("'{location}' has no specific leakage area"))
            })?;
            let height_ft = hares_physics::units::length_m_to_ft(
                zone.height_m
                    .ok_or_else(|| HaresError::Dwelling(format!("'{location}' has no height")))?,
            );
            1000.0 * sla * libm::pow(height_ft / ASHRAE_622_REFERENCE_HEIGHT_FT, 0.4) * wsf
        }
        "crawlspace - unvented" | "basement - unconditioned" => UNVENTED_SPACE_ACH,
        "crawlspace - conditioned" | "basement - conditioned" => 0.0,
        other => {
            return Err(HaresError::Dwelling(format!(
                "no infiltration rule for foundation location '{other}'"
            )));
        }
    };

    #[cfg(feature = "observe")]
    tracing::info!(
        target: "observe",
        zone_type = "foundation",
        location,
        ach,
        wsf,
        "foundation infiltration"
    );

    Ok(InfiltrationMethod::Ach { ach })
}

/// The conditioned space's ceiling height: an HPXML home's comes from its
/// conditioned volume over its floor area (or OS-HPXML's derivation), a
/// synthetic building's from its zone's volume over its floor area. A
/// height that is not finite and positive is an error, not an assumed 2.5 m.
fn building_ceiling_height_m(building: &Building) -> Result<f64> {
    let height_m = building.ceiling_height_m;
    if height_m.is_finite() && height_m > 0.0 {
        Ok(height_m)
    } else {
        Err(HaresError::Dwelling(format!(
            "the building gives no usable ceiling height ({height_m} m)"
        )))
    }
}

/// An attic's air exchange as OS-HPXML's (airflow.rb:1666-1712): a vented
/// attic leaks through its specific leakage area (given, OS-HPXML's 1/300
/// default applied at parse, or the one its natural ACH gives at the
/// reference height, ACH / (1000 WSF)) times its floor area, driven by
/// stack and wind at its own height above the walls top; an unvented
/// attic exchanges 0.1 ACH.
fn attic_infiltration_method(
    zone: &hares_input::hpxml::Zone,
    walls_top_m: impl FnOnce() -> Result<f64>,
    wsf: Option<f64>,
    shielding: impl FnOnce() -> Result<ShieldingClass>,
    terrain: TerrainClass,
    _zone_idx: usize,
) -> Result<hares_envelope::InfiltrationMethod> {
    use hares_envelope::InfiltrationMethod;
    use hares_physics::infiltration::attic_ela_coefficients;

    let sla = match (zone.ventilation_sla, zone.ventilation_ach) {
        (Some(sla), _) => sla,
        (None, Some(ach)) => {
            let wsf = wsf.ok_or_else(|| {
                HaresError::Dwelling("a vented attic's ACH needs the weather's WSF".into())
            })?;
            ach / (1000.0 * wsf)
        }
        (None, None) => {
            // An unvented attic exchanges its 0.1 ACH: no ELA coefficients,
            // so no shielding is resolved (a missing ShieldingofHome and a
            // missing facility type behind its default cost nothing here).
            return Ok(InfiltrationMethod::Ach {
                ach: UNVENTED_SPACE_ACH,
            });
        }
    };
    let (floor_area_m2, attic_height_m) =
        zone.floor_area_m2.zip(zone.height_m).ok_or_else(|| {
            HaresError::Dwelling(
                "a vented attic has no floor area or height to infiltrate by".into(),
            )
        })?;
    let shielding = shielding()?;
    let ela_m2 = sla * floor_area_m2;
    let (stack_coeff, wind_coeff) =
        attic_ela_coefficients(attic_height_m, walls_top_m()?, shielding, terrain)?;

    #[cfg(feature = "observe")]
    tracing::info!(
        target: "observe",
        zone_type = "attic",
        ?shielding,
        ?terrain,
        zone_idx = _zone_idx,
        stack_coeff,
        wind_coeff,
        "attic infiltration coefficients"
    );

    Ok(InfiltrationMethod::Ela {
        ela_m2,
        stack_coeff,
        wind_coeff,
    })
}

/// The unit's blower-door ACH50, from whichever leakage input it has, times
/// the exterior share of that leakage: the leakage OS-HPXML infiltrates the
/// dwelling and its garage by (airflow.rb:1597, 2633). CFM50 converts over
/// the conditioned volume; an ELA in cm² converts to CFM50 by
/// Sherman-Grimsrud at n = 0.65 (`ela_cm2 × 0.0524 × 50^0.65`, the ELA at
/// 4 Pa with Cd = 1 scaled to 50 Pa).
fn unit_exterior_ach50(building: &Building) -> Result<Option<f64>> {
    use hares_physics::infiltration::N_I_DEFAULT;

    let cfm50 = building.infiltration_cfm50.or_else(|| {
        building
            .infiltration_ela_cm2
            .map(|ela_cm2| ela_cm2 * 0.0524 * libm::pow(50.0_f64, N_I_DEFAULT))
    });
    let Some(ach50) = building.infiltration_ach50.or_else(|| {
        cfm50.map(|cfm50| {
            cfm50 * 60.0 / hares_physics::units::volume_m3_to_ft3(building.conditioned_volume_m3)
        })
    }) else {
        return Ok(None);
    };
    let exterior_share =
        hares_input::hpxml::infiltration_geometry::exterior_leakage_fraction(building)
            .map_err(|err| HaresError::Dwelling(format!("exterior share of the leakage: {err}")))?;
    Ok(Some(ach50 * exterior_share))
}

/// A garage's air exchange as OS-HPXML's (airflow.rb:1586-1608,
/// `apply_infiltration_to_garage`): the specific leakage area the unit's
/// exterior ACH50 gives at the garage's own average height
/// (`get_infiltration_SLA_from_ACH50`), times its floor area, driven by
/// stack and wind with 0.4 of the leakage horizontal and the neutral level
/// at mid-height (DOE-2's defaults) at its height above the foundation top.
/// The floor area is the garage's volume over its height, its slab area
/// when it has slabs, as OS-HPXML's space floor area is.
fn garage_infiltration_method(
    zone: &hares_input::hpxml::Zone,
    unit_exterior_ach50: Option<f64>,
    foundation_top_m: f64,
    shielding: impl FnOnce() -> Result<ShieldingClass>,
    terrain: TerrainClass,
    zone_idx: usize,
) -> Result<hares_envelope::InfiltrationMethod> {
    use hares_envelope::InfiltrationMethod;
    use hares_physics::infiltration::{N_I_DEFAULT, garage_ela_coefficients, sla_from_ach50};

    if zone.ventilation_ach.is_some() || zone.ventilation_sla.is_some() {
        return Err(HaresError::Dwelling(format!(
            "garage zone {zone_idx} carries a ventilation rate; a garage's leakage derives \
             from the unit's ACH50"
        )));
    }
    let ach50 = unit_exterior_ach50.ok_or_else(|| {
        HaresError::Dwelling(format!(
            "garage zone {zone_idx}: the garage's leakage derives from the unit's ACH50, \
             and the input gives no air leakage"
        ))
    })?;
    let (volume_m3, garage_height_m) = zone.volume_m3.zip(zone.height_m).ok_or_else(|| {
        HaresError::Dwelling(format!(
            "garage zone {zone_idx} has no volume or height to infiltrate by"
        ))
    })?;
    let floor_area_m2 = volume_m3 / garage_height_m;

    let shielding = shielding()?;
    let ela_m2 = sla_from_ach50(ach50, garage_height_m, N_I_DEFAULT) * floor_area_m2;
    let (stack_coeff, wind_coeff) =
        garage_ela_coefficients(garage_height_m, foundation_top_m, shielding, terrain)?;

    #[cfg(feature = "observe")]
    tracing::info!(
        target: "observe",
        zone_type = "garage",
        ?shielding,
        ?terrain,
        zone_idx,
        stack_coeff,
        wind_coeff,
        "garage infiltration coefficients"
    );

    Ok(InfiltrationMethod::Ela {
        ela_m2,
        stack_coeff,
        wind_coeff,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        apply_raw_ventilation_params, attic_infiltration_method, attic_interior_emissivity,
        exterior_emissivity, exterior_face_solar_absorptance, exterior_solar_absorptance,
        facade_side_ratio, foundation_infiltration_method, garage_infiltration_method,
        include_interior_lwr, interior_solar_absorptance, needs_wsf, opposite_face_normal,
        skin_rad_coupling, unit_exterior_ach50,
    };
    use crate::resolved::SideRatioSource;
    use hares_envelope::INTERIOR_SOLAR_ABSORPTANCE_DEFAULT;
    use hares_envelope::InfiltrationMethod;
    use hares_input::hpxml::{
        Boundary, BoundaryType, DuctLocation, DuctSystem, DuctType, Window, Zone, ZoneType,
    };
    use hares_physics::infiltration::{
        N_I_DEFAULT, ShieldingClass, TerrainClass, attic_ela_coefficients,
    };
    use hares_types::ZoneId;

    fn test_exterior_conditions(
        building: &hares_input::Building,
    ) -> Vec<super::BoundaryExteriorConditions> {
        building
            .boundaries
            .iter()
            .map(|_| super::BoundaryExteriorConditions {
                terrain: TerrainClass::Suburban,
                centroid_height_m: 1.0,
                local_wind_factor: 0.5,
                roughness: hares_physics::film_coefficients::SurfaceRoughness::Rough,
            })
            .collect()
    }

    fn legacy_zone_ref(zone_type: &ZoneType) -> hares_types::ZoneRef {
        match zone_type {
            ZoneType::Conditioned => hares_types::ZoneRef::modelled("conditioned"),
            ZoneType::Attic => hares_types::ZoneRef::modelled("attic"),
            ZoneType::Garage => hares_types::ZoneRef::modelled("garage"),
            ZoneType::Foundation => hares_types::ZoneRef::modelled("foundation"),
            ZoneType::Outdoor => hares_types::ZoneRef::Outdoor,
            ZoneType::Ground => hares_types::ZoneRef::Ground,
            ZoneType::Adjacent => hares_types::ZoneRef::Adiabatic,
            ZoneType::Other(raw) => hares_types::ZoneRef::Other(raw.clone()),
        }
    }

    fn zone_identity(
        zone_type: &ZoneType,
    ) -> (
        hares_types::ZoneKey,
        hares_types::SpaceKind,
        hares_types::Conditioning,
    ) {
        match zone_type {
            ZoneType::Conditioned => (
                hares_types::ZoneKey::from("conditioned"),
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ),
            ZoneType::Attic => (
                hares_types::ZoneKey::from("attic"),
                hares_types::SpaceKind::Attic,
                hares_types::Conditioning::Unconditioned,
            ),
            ZoneType::Garage => (
                hares_types::ZoneKey::from("garage"),
                hares_types::SpaceKind::Garage,
                hares_types::Conditioning::Unconditioned,
            ),
            ZoneType::Foundation => (
                hares_types::ZoneKey::from("foundation"),
                hares_types::SpaceKind::Foundation,
                hares_types::Conditioning::Unconditioned,
            ),
            other => panic!("{other:?} is not a modelled zone type"),
        }
    }

    fn zone_of_type(zone_type: ZoneType) -> Zone {
        let (key, kind, conditioning) = zone_identity(&zone_type);
        Zone {
            key,
            kind,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: Some(100.0),
            attached_wall_ids: vec![],
            duct_systems: vec![],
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

    fn building_with_zones(zones: Vec<Zone>) -> hares_input::Building {
        hares_input::Building {
            site: hares_input::hpxml::Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones,
            boundaries: vec![],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: Some("single-family detached".to_string()),
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: "root".into(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    /// One-hour simulation window at one-minute resolution: the assembly
    /// tests' standard window.
    fn hourly_sim_config() -> hares_input::SimulationConfig {
        use chrono::TimeZone;

        hares_input::SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: chrono::FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
                .single()
                .expect("timestamp"),
            duration: chrono::Duration::hours(1),
            time_res: chrono::Duration::minutes(1),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 128,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: hares_input::SiteLocationOverride::default(),
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::Disabled,
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::default(),
        }
    }

    fn env_with_zone_temps(temps_c: &[f64]) -> hares_types::EnvironmentState {
        let mut env = crate::actor::testing::TestEnvBuilder::new().build();
        env.zones = temps_c
            .iter()
            .enumerate()
            .map(|(idx, &temperature_c)| hares_types::ZoneState {
                id: ZoneId(u16::try_from(idx + 1).unwrap()),
                temperature_c,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            })
            .collect();
        env
    }

    /// A programmatic massless dirt crawlspace floor slab, buried 0.6 m.
    fn dirt_floor_boundary() -> Boundary {
        Boundary {
            exterior_override: None,
            id: "crawlspace-floor".to_string(),
            boundary_type: BoundaryType::Slab,
            area_m2: 60.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("foundation"),
            exterior: hares_types::ZoneRef::Ground,
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(180.0),
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: Some(32.0),
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: Some(0.6),
            slab_spec: Some(hares_input::hpxml::SlabThermalSpec {
                connected_space: None,
                burial_depth_m: 0.6,
                exposed_perimeter_m: 32.0,
                thickness_m: 0.0,
                carpet_fraction: 0.0,
                carpet_r_m2_k_w: 0.0,
                perimeter_insulation_r_m2_k_w: 0.0,
                perimeter_insulation_depth_m: 0.0,
                under_slab_insulation_r_m2_k_w: 0.0,
                under_slab_insulation_width_m: 0.0,
                under_slab_insulation_spans_entire_slab: false,
                exterior_horizontal_insulation_r_m2_k_w: 0.0,
                exterior_horizontal_insulation_width_m: 0.0,
                wall_thickness_m: 0.30,
            }),
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    #[test]
    fn sibling_slab_gain_reaches_the_massless_ground_interface() {
        use hares_types::{PortSlots, ThermalAccumulator};

        let mut dirt = dirt_floor_boundary();
        dirt.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![dirt, concrete_slab_boundary()];
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let defaults = hares_input::DefaultsStore::empty();
        let mut bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let before_x = bundle.thermal.state_vector().to_vec();
        let ground_interfaces = bundle.thermal.config().ground_interfaces.clone();
        let massless = ground_interfaces
            .iter()
            .find(|interface| interface.reconstruction.is_some())
            .expect("the dirt slab has the massless ground interface");
        let reconstruction = massless.reconstruction.as_ref().unwrap();
        assert_eq!(
            reconstruction.temp_from_ext.len(),
            1,
            "the slab-only radiation star has one environmental ground input"
        );
        let (ground_col, _) = reconstruction.temp_from_ext[0];
        assert_eq!(
            reconstruction.cross_sources.len(),
            1,
            "the concrete sibling contributes one cross-Thevenin source"
        );
        let source_col = reconstruction.cross_sources[0].0;
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        ports.thermal[0].radiant_gain_w = 2_000.0;
        let env = env_with_zone_temps(&[22.0]);
        bundle
            .thermal
            .prepare_inputs(&ports, &env)
            .expect("the connected slab dwelling prepares");
        let prepared = bundle.thermal.snapshot_state();
        let source_w = prepared.last_u[source_col];
        assert!(source_w > 0.0, "the concrete slab receives radiant gain");

        let domain = bundle.thermal.ground_domain(0).unwrap();
        let soil_conductance_w_k = domain
            .face_flux_conductance_w_k(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let soil_temperature_c = domain
            .face_cell_temperature_c(hares_physics::kiva_2d::FoundationFace::Floor)
            .unwrap();
        let mut rhs = soil_conductance_w_k * soil_temperature_c;
        let mut diagonal = soil_conductance_w_k;
        for interface in ground_interfaces
            .iter()
            .filter(|interface| interface.driver == massless.driver)
        {
            diagonal += interface.conductance_w_k;
            if let Some(reconstruction) = &interface.reconstruction {
                let mut base_c = 0.0;
                for &(row, weight) in &reconstruction.temp_from_state {
                    base_c += weight * before_x[row];
                }
                for &(col, weight) in &reconstruction.temp_from_ext {
                    if col == ground_col {
                        diagonal -= interface.conductance_w_k * weight;
                    } else {
                        base_c += weight * prepared.last_u[col];
                    }
                }
                for &(col, weight) in &reconstruction.cross_sources {
                    base_c += weight * prepared.last_u[col];
                }
                rhs += interface.conductance_w_k * base_c;
            } else {
                rhs += interface.conductance_w_k * before_x[interface.state_index];
            }
        }
        let expected_c = rhs / diagonal;
        assert!(
            (prepared.last_u[ground_col] - expected_c).abs() < 1e-9,
            "the massless interface must include the sibling's {source_w} W source: got {} C, expected {expected_c} C",
            prepared.last_u[ground_col]
        );
    }

    #[test]
    fn buoyancy_corrected_sibling_gain_refreshes_the_massless_ground_interface() {
        use hares_types::{PortSlots, ThermalAccumulator};

        let mut dirt = dirt_floor_boundary();
        dirt.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = vec![dirt, concrete_slab_boundary()];
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let defaults = hares_input::DefaultsStore::empty();
        let mut bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let before_x = bundle.thermal.state_vector().to_vec();
        let ground_interfaces = bundle.thermal.config().ground_interfaces.clone();
        let massless = ground_interfaces
            .iter()
            .find(|interface| interface.reconstruction.is_some())
            .expect("the dirt slab has the massless ground interface");
        let reconstruction = massless.reconstruction.as_ref().unwrap();
        let (ground_col, _) = reconstruction.temp_from_ext[0];
        let source_col = reconstruction.cross_sources[0].0;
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
                if let Some(reconstruction) = &interface.reconstruction {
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
                    for &(col, weight) in &reconstruction.cross_sources {
                        base_c += weight * snapshot.last_u[col];
                    }
                    rhs += interface.conductance_w_k * base_c;
                } else {
                    rhs += interface.conductance_w_k * before_x[interface.state_index];
                }
            }
            rhs / diagonal
        };
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..Default::default()
        };
        // A strong radiant pulse keeps the concrete sibling above the upward
        // buoyancy threshold on both phases, rather than letting the regression
        // pass through the no-op branch.
        ports.thermal[0].radiant_gain_w = 50_000.0;
        let env = env_with_zone_temps(&[22.0]);
        bundle
            .thermal
            .prepare_inputs(&ports, &env)
            .expect("the buoyancy-active slab prepares");
        let prepared = bundle.thermal.snapshot_state();
        assert!(
            prepared.floor_buoyancy_pre_u[source_col] != prepared.last_u[source_col],
            "the fixture must apply a nonzero buoyancy transfer on prepare"
        );
        let expected_prepared = expected_ground_temperature(&prepared);
        assert!(
            (prepared.last_u[ground_col] - expected_prepared).abs() < 1.0e-9,
            "prepare must refresh the ground driver after buoyancy: got {}, expected {expected_prepared}",
            prepared.last_u[ground_col]
        );

        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .integrate(&ports, &env, &mut out)
            .expect("the buoyancy-active slab integrates");
        let integrated = bundle.thermal.snapshot_state();
        assert!(
            integrated.floor_buoyancy_pre_u[source_col] != integrated.last_u[source_col],
            "the fixture must apply a nonzero buoyancy transfer on integrate"
        );
        let expected_integrated = expected_ground_temperature(&integrated);
        assert!(
            (integrated.last_u[ground_col] - expected_integrated).abs() < 1.0e-9,
            "integrate must refresh the ground driver after buoyancy: got {}, expected {expected_integrated}",
            integrated.last_u[ground_col]
        );
    }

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
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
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
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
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
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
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

    /// The site's soil diffusivity reaches the thermal solver config, and an
    /// unconditioned ground-coupled dirt floor (no RC interior node) emits a
    /// `SteadyState` diagnostic driven by the equivalent ground depth, so its
    /// conduction stays visible instead of dropping out of the diagnostics.
    #[test]
    fn unconditioned_dirt_floor_emits_a_ground_steady_state_diagnostic() {
        use hares_envelope::thermal_solver::{BoundaryDiagnosticInfo, DrivingTemp};

        let mut building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Foundation),
        ]);
        building.zones[1].hpxml_location = Some("crawlspace - vented".to_string());
        building.zones[1].ventilation_sla = Some(0.0003);
        building.zones[1].height_m = Some(1.0);
        building.boundaries = vec![dirt_floor_boundary()];
        building.soil_diffusivity_m2_per_day = 0.07;
        let env = env_with_zone_temps(&[21.0, 12.0]);
        let sim_config = hares_input::SimulationConfig::from_toml(
            "start_time = \"2026-01-01T12:00:00Z\"\n\
             duration = 3600\n\
             time_res = 60\n\
             warmup = \"disabled\"\n",
        )
        .expect("the solver config parses");
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let mut warnings = crate::dwelling::WarningLog::new();
        let bundle = super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        )
        .expect("the dirt-floor dwelling assembles");

        assert_eq!(
            bundle.thermal.config().soil_diffusivity_m2_per_day,
            0.07,
            "the site's soil diffusivity reaches the thermal solver config"
        );
        assert!(
            bundle
                .thermal
                .config()
                .interior_convection_surfaces
                .is_empty(),
            "an unconditioned massless slab stays out of upward buoyancy"
        );
        let ground_domains = &bundle.thermal.config().ground_domains;
        assert_eq!(
            ground_domains.len(),
            1,
            "the dirt slab assembles one Kiva ground domain"
        );
        assert_eq!(
            bundle.thermal.ground_domain_initialization_mode(0),
            Some(hares_physics::kiva_2d::InitializationMode::ApproximateHarmonic),
            "an empty or non-annual history uses the explicitly labeled approximate fallback"
        );
        assert_eq!(ground_domains[0].domain.area_m2, 60.0);
        assert_eq!(ground_domains[0].domain.exposed_perimeter_m, 32.0);
        assert_eq!(ground_domains[0].domain.below_grade_depth_m, 0.6);
        assert_eq!(
            bundle.thermal.config().ground_interfaces.len(),
            1,
            "the dirt floor has one Kiva ground interface"
        );
        assert!(
            bundle.thermal.config().ground_interfaces[0]
                .reconstruction
                .is_some(),
            "the massless StarMesh floor carries its exact floating-surface reconstruction"
        );
        let resolved_floor = &bundle.resolved_envelope.boundaries[0];
        assert!(
            resolved_floor.r_effective_m2k_w > 0.0,
            "the dirt floor keeps its positive film resistance"
        );
        let ua_w_per_k = resolved_floor.area_m2 / resolved_floor.r_effective_m2k_w;
        // The dirt floor is massless: the envelope reports no RC node.
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        {
            let floor_diag = bundle
                .envelope_diagnostics
                .boundaries
                .iter()
                .find(|d| d.boundary_idx == 0)
                .expect("the dirt floor has an envelope diagnostic");
            assert_eq!(floor_diag.n_rc_nodes, 0, "the dirt floor is massless");
            assert!(
                floor_diag.r_total_m2_k_w > 0.0,
                "the dirt floor reports a positive resistance"
            );
            assert_eq!(
                floor_diag.ua_w_per_k.to_bits(),
                ua_w_per_k.to_bits(),
                "diagnostic UA matches resolved envelope area / R"
            );
            assert!(matches!(
                floor_diag.ground_driver,
                hares_envelope::GroundDriver::KivaInterface { domain: 0, .. }
            ));
        }
        // The solver carries a ground-driven SteadyState diagnostic for it.
        let ground_drivers: Vec<hares_envelope::GroundDriver> = bundle
            .thermal
            .config()
            .boundary_diagnostics
            .iter()
            .filter_map(|d| match d {
                BoundaryDiagnosticInfo::SteadyState {
                    driving_temp: DrivingTemp::Ground(driver),
                    ..
                } => Some(*driver),
                _ => None,
            })
            .collect();
        assert_eq!(
            ground_drivers.len(),
            1,
            "the unconditioned dirt floor emits exactly one ground steady-state diagnostic"
        );
        assert!(matches!(
            ground_drivers[0],
            hares_envelope::GroundDriver::KivaInterface {
                domain: 0,
                face: hares_physics::kiva_2d::FoundationFace::Floor
            }
        ));

        // The flux uses the crawlspace air, not the conditioned zone's air.
        // With only this floor in the component ledger, the expected gain is
        // its diagnostic UA times ground minus the crawlspace's solved air.
        use hares_types::{DomainSolver, DomainUpdate, PortSlots, ThermalAccumulator};
        let mut thermal = bundle.thermal;
        let ports = PortSlots {
            thermal: env
                .zones
                .iter()
                .map(|zone| ThermalAccumulator::new(zone.id))
                .collect(),
            ..Default::default()
        };
        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        thermal
            .resolve(
                &ports,
                &env,
                std::time::Duration::from_secs(60),
                &mut update,
            )
            .expect("the two-zone dwelling steps");
        let crawlspace_temp_c = update
            .zone_temperatures_c
            .iter()
            .find(|(zone, _)| *zone == ZoneId(2))
            .map(|(_, temp)| *temp)
            .expect("the crawlspace has a solved temperature");
        let expected_floor_w =
            ua_w_per_k * (thermal.component_gains().driving_ground_temp_c - crawlspace_temp_c);
        assert!(
            (thermal.component_gains().floor_heat_gain_w - expected_floor_w).abs() < 1e-9,
            "the dirt-floor flux must use crawlspace air {crawlspace_temp_c} C, not conditioned air: got {} W, expected {expected_floor_w} W",
            thermal.component_gains().floor_heat_gain_w
        );
    }

    #[test]
    fn non_annual_weather_history_emits_structured_ground_initialization_warning() {
        let mut building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Foundation),
        ]);
        building.zones[1].hpxml_location = Some("crawlspace - vented".to_string());
        building.zones[1].ventilation_sla = Some(0.0003);
        building.zones[1].height_m = Some(1.0);
        building.boundaries = vec![dirt_floor_boundary()];
        let env = env_with_zone_temps(&[21.0, 12.0]);
        let sim_config = hares_input::SimulationConfig::from_toml(
            "start_time = \"2026-01-01T12:00:00Z\"\n\
             duration = 3600\n\
             time_res = 60\n\
             warmup = \"disabled\"\n",
        )
        .expect("the solver config parses");
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let day = hares_physics::kiva_2d::DailyWeather {
            outdoor_air_temp_c: 10.0,
            sky_temp_c: 8.0,
            local_wind_speed_m_s: 1.5,
        };
        let non_annual = super::DailyWeatherHistory::NonAnnual {
            days: vec![day; 30],
        };
        let mut warnings = crate::dwelling::WarningLog::new();
        super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &non_annual,
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        )
        .expect("non-annual ground history assembles with fallback");

        let pending = warnings.pending_warnings();
        let ground_warnings: Vec<_> = pending
            .iter()
            .filter(|w| w.message.contains("harmonic") && w.message.contains("30"))
            .collect();
        assert_eq!(
            ground_warnings.len(),
            1,
            "non-annual weather history must emit one structured warning naming the day count and harmonic fallback; got {pending:?}"
        );
        assert_eq!(ground_warnings[0].source.as_ref(), "envelope");
        assert!(ground_warnings[0].message.contains("1 ground domain"));

        let annual = super::DailyWeatherHistory::Annual {
            days: vec![day; 365],
            start_day_of_year: 1.0,
        };
        let mut annual_warnings = crate::dwelling::WarningLog::new();
        super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &annual,
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut annual_warnings,
        )
        .expect("annual ground history assembles");
        assert!(
            annual_warnings
                .pending_warnings()
                .iter()
                .all(|w| !w.message.contains("harmonic")),
            "annual weather history must not emit the non-annual harmonic fallback warning"
        );
    }

    /// A window between two zones reports conduction against the adjacent
    /// zone's solved air temperature, not against outdoor weather.
    #[test]
    fn interzone_window_diagnostic_uses_adjacent_zone_temperature() {
        use hares_envelope::thermal_solver::BoundaryDiagnosticInfo;

        let window_id = "living-attic-window";
        let mut building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Attic),
        ]);
        building.boundaries = vec![Boundary {
            exterior_override: None,
            id: window_id.to_string(),
            boundary_type: BoundaryType::Window,
            area_m2: 4.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: legacy_zone_ref(&ZoneType::Conditioned),
            exterior: legacy_zone_ref(&ZoneType::Attic),
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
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
        }];
        building.windows = vec![Window {
            id: window_id.to_string(),
            area_m2: 4.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(3.0),
            shgc: Some(0.6),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: None,
            height: None,
            overhang: None,
        }];
        let env = env_with_zone_temps(&[21.0, 5.0]);
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };
        let mut warnings = crate::dwelling::WarningLog::new();
        let bundle = super::build_default_solvers(
            &env,
            &hourly_sim_config(),
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        )
        .expect("the inter-zone window assembles");
        let ua_w_k = bundle
            .thermal
            .config()
            .boundary_diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                BoundaryDiagnosticInfo::SteadyState { ua_w_k, .. } => Some(*ua_w_k),
                _ => None,
            })
            .expect("the inter-zone window has a steady-state diagnostic");

        use hares_types::{DomainSolver, DomainUpdate, PortSlots, ThermalAccumulator};
        let mut thermal = bundle.thermal;
        let ports = PortSlots {
            thermal: env
                .zones
                .iter()
                .map(|zone| ThermalAccumulator::new(zone.id))
                .collect(),
            ..Default::default()
        };
        let mut update = DomainUpdate::empty(hares_types::THERMAL);
        thermal
            .resolve(
                &ports,
                &env,
                std::time::Duration::from_secs(60),
                &mut update,
            )
            .expect("the inter-zone window steps");
        let zone_temp = |zone_id| {
            update
                .zone_temperatures_c
                .iter()
                .find(|(id, _)| *id == zone_id)
                .map(|(_, temp)| *temp)
                .expect("the zone has a solved temperature")
        };
        let expected_w = ua_w_k * (zone_temp(ZoneId(2)) - zone_temp(ZoneId(1)));
        assert!(
            (thermal.component_gains().window_heat_gain_w - expected_w).abs() < 1e-9,
            "window flux must use attic minus conditioned air: got {} W, expected {expected_w} W",
            thermal.component_gains().window_heat_gain_w
        );
    }

    /// A programmatic concrete slab in the conditioned zone: one concrete
    /// capacitor coupled to the Kiva soil domain, with an interior RC node so
    /// the StarMesh floating-surface map resolves.
    fn concrete_slab_boundary() -> Boundary {
        let mut slab = dirt_floor_boundary();
        slab.id = "conditioned-slab".to_string();
        slab.interior = hares_types::ZoneRef::modelled("conditioned");
        if let Some(spec) = slab.slab_spec.as_mut() {
            spec.thickness_m = 0.1016;
        }
        slab
    }

    /// The floating-surface Schur map the production builder must copy for
    /// each eligible boundary, assembled independently over the same boundary
    /// inputs the builder converts.
    fn reference_surface_schur_maps(
        building: &hares_input::Building,
        defaults: &hares_input::DefaultsStore,
        weather_avgs: &super::WeatherAverages,
    ) -> std::collections::HashMap<usize, hares_envelope::FloatingSurfaceSchurMap> {
        let conversion = crate::dwelling::envelope_lut::convert_building_boundaries(
            building,
            1,
            defaults,
            weather_avgs.avg_wind_m_s,
            weather_avgs.avg_ambient_c,
            weather_avgs.avg_ground_c,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the reference conversion succeeds");
        let mut reference_inputs = conversion.inputs;
        crate::dwelling::conversions::apply_envelope_scales(
            building,
            &mut reference_inputs,
            &hares_input::EnvelopeScales::default(),
        );
        let zone_inputs = crate::dwelling::conversions::building_to_zone_inputs(building, 1);
        let zone_caps = hares_envelope::derive_zone_capacitances(
            &zone_inputs,
            hares_physics::air_properties::standard_pressure_pa(0.0),
        )
        .expect("the reference zone capacitances derive");
        let (reference_rc, _) = hares_envelope::assemble_building_rc(
            &reference_inputs,
            1,
            &zone_caps,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("the reference RC network assembles");
        reference_rc.surface_schur_maps
    }

    /// Builds the default solvers for a one-zone building with the given
    /// boundaries, through the production entry point.
    fn slab_bundle(
        building: &hares_input::Building,
        defaults: &hares_input::DefaultsStore,
        weather_avgs: &super::WeatherAverages,
    ) -> super::SolverBundle {
        slab_bundle_with_method(
            building,
            defaults,
            weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
    }

    fn slab_bundle_with_method(
        building: &hares_input::Building,
        defaults: &hares_input::DefaultsStore,
        weather_avgs: &super::WeatherAverages,
        interior_lwr_method: hares_envelope::InteriorLwrMethod,
    ) -> super::SolverBundle {
        slab_bundle_with_method_and_profile(
            building,
            defaults,
            weather_avgs,
            interior_lwr_method,
            hares_input::PhysicsProfile::default(),
        )
    }

    fn slab_bundle_with_method_and_profile(
        building: &hares_input::Building,
        defaults: &hares_input::DefaultsStore,
        weather_avgs: &super::WeatherAverages,
        interior_lwr_method: hares_envelope::InteriorLwrMethod,
        physics_profile: hares_input::PhysicsProfile,
    ) -> super::SolverBundle {
        let env = env_with_zone_temps(&[22.0]);
        let mut sim_config = hourly_sim_config();
        sim_config.physics_profile = physics_profile;
        let mut warnings = crate::dwelling::WarningLog::new();
        super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building,
                defaults,
                weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method,
                natural_ventilation: None,
            },
            &mut warnings,
        )
        .expect("the slab dwelling assembles")
    }

    /// The production builder carries the resolved exterior conditions and
    /// baseline film resistance into every `ExteriorSurfaceInfo`.
    #[test]
    fn exterior_surface_info_carries_terrain_wind_roughness_and_baseline_film() {
        use hares_input::hpxml::MaterialLayer;

        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.site.site_type = Some(hares_input::hpxml::SiteType::Rural);
        building.boundaries = vec![Boundary {
            exterior_override: None,
            id: "wall-1".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: vec![MaterialLayer {
                thickness_m: 0.1,
                conductivity_w_m_k: 0.04,
                density_kg_m3: 30.0,
                specific_heat_j_kg_k: 1000.0,
            }],
            construction_type: None,
            finish_type: Some("wood siding".to_string()),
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
        }];

        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 3.5,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };
        let defaults = hares_input::DefaultsStore::empty();
        let conversion = crate::dwelling::envelope_lut::convert_building_boundaries(
            &building,
            1,
            &defaults,
            weather_avgs.avg_wind_m_s,
            weather_avgs.avg_ambient_c,
            weather_avgs.avg_ground_c,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the reference conversion succeeds");
        let expected_condition = &conversion.exterior_conditions[0];
        let expected_r_film_ext = conversion.inputs[0].r_film_exterior_m2_k_w;
        assert!(expected_r_film_ext > 0.0);

        let bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let surface = &bundle.thermal.config().exterior_surfaces[0];
        assert_eq!(
            surface.local_wind_factor.to_bits(),
            expected_condition.local_wind_factor.to_bits(),
            "production must wire the resolved local wind factor"
        );
        assert_eq!(
            surface.roughness_factor.to_bits(),
            expected_condition.roughness.factor().to_bits(),
            "production must wire the resolved roughness factor"
        );
        assert_eq!(
            surface.baseline_conductance_w_k.to_bits(),
            (20.0 / expected_r_film_ext).to_bits(),
            "production must wire the baseline film conductance from r_film_ext"
        );
    }

    /// A real conditioned-zone StarMesh slab dwelling wires the slab's interior
    /// input column through the exact Schur/Norton weights (not the
    /// convection-only two-path divider), deposits all of its absorbed gain at
    /// the floating surface node, and registers it for two-sided interior
    /// convection. The expected weights come from an independently assembled RC
    /// network over the same boundary inputs.
    #[test]
    fn star_mesh_slab_wires_exact_schur_injection_and_interior_convection() {
        let building = {
            let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
            building.boundaries = vec![concrete_slab_boundary()];
            building
        };
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let defaults = hares_input::DefaultsStore::empty();
        let bundle = slab_bundle(&building, &defaults, &weather_avgs);

        let reference_maps = reference_surface_schur_maps(&building, &defaults, &weather_avgs);
        let reference = reference_maps
            .get(&0)
            .expect("the slab carries a floating-surface Schur map");

        assert_eq!(
            bundle.resolved_physics.interior_longwave,
            crate::resolved::InteriorLongwaveModel::StarMeshLinearized293K,
            "a single-face zone has no emitted multi-face enclosure, so the read-back reports \
             the effective linearized longwave"
        );
        assert_eq!(
            bundle.resolved_physics.interior_convection,
            crate::resolved::InteriorConvectionModel::TarpPerStep
        );
        assert_eq!(
            bundle.resolved_physics.window_interior_convection,
            crate::resolved::WindowInteriorConvectionModel::StaticUFactorFilm
        );
        let cfg = bundle.thermal.config();
        assert!(
            cfg.interior_exchange.radiation_enclosures.is_empty(),
            "no single-face longwave enclosure is emitted"
        );
        assert_eq!(
            cfg.interior_convection_surfaces.len(),
            1,
            "the conditioned slab is the dwelling's only interior convection surface"
        );
        let surface = &cfg.interior_convection_surfaces[0];

        // All of the slab's absorbed gain lands at its floating surface node:
        // the divider fraction is 1.0 and the column is the one the buoyancy
        // projection swaps the source on.
        let slab_solar = cfg
            .interior_solar_zones
            .iter()
            .flat_map(|zone| &zone.surfaces)
            .find(|s| s.is_floor)
            .expect("the slab registers an interior solar surface");
        assert_eq!(
            slab_solar.radiation_frac, 1.0,
            "the exact-Schur slab must receive its whole gain at the surface node"
        );
        assert_eq!(slab_solar.input_index, Some(surface.surface_input_col));

        // The wiring copies the exact Schur reconstruction and Thevenin terms.
        assert_eq!(surface.r_th_k_w.to_bits(), reference.r_th_k_w.to_bits());
        assert_eq!(surface.temp_from_state, reference.state_weights);
        assert_eq!(surface.temp_from_ext, reference.ext_weights);
        assert!(
            surface.temp_from_state.len() >= 2,
            "the slab reconstruction reads the concrete mass and the zone air"
        );

        // The exact Norton column drives the continuous zone-air row
        // directly. The two-path divider leaves that B_c entry at zero;
        // discrete B_d would also include ordinary within-step conduction.
        let (zone_row, zone_col, _, _) = bundle
            .thermal
            .b_d_zone_sensible_debug()
            .expect("the zone sensible wiring resolves");
        assert_eq!(surface.zone_state_row, zone_row);
        assert_eq!(surface.zone_input_col, zone_col);
        let b_c_row = bundle
            .thermal
            .b_c_zone_row_debug()
            .expect("the continuous zone input row resolves");
        let reference_zone_weight = reference
            .state_weights
            .iter()
            .find_map(|&(row, weight)| (row == zone_row).then_some(weight))
            .expect("the reference Schur map reaches zone air");
        let expected = reference_zone_weight * b_c_row[zone_col];
        assert!(
            (b_c_row[surface.surface_input_col] - expected).abs() < 1e-15,
            "the direct zone-air coefficient must be the exact Schur weight divided by \
             zone capacitance: got {}, expected {expected}",
            b_c_row[surface.surface_input_col]
        );

        // The surface's orientation and frozen static film reach the solver.
        assert!(
            (surface.tilt_deg - 180.0).abs() < 1e-12,
            "the conditioned slab presents a downward-facing floor (tilt 180), got {}",
            surface.tilt_deg
        );
        assert!(
            (surface.h_static_w_m2_k - 0.948).abs() < 1e-6,
            "the frozen winter downward floor film is 0.948, got {}",
            surface.h_static_w_m2_k
        );
        assert!((surface.area_m2 - 60.0).abs() < 1e-12);
    }

    /// Two conditioned slabs sharing one zone: each interior convection surface
    /// carries the sibling's `G_FF^-1` cross term on the sibling's input
    /// column, so the coupled projection reads the sources the step will.
    #[test]
    fn two_conditioned_slabs_carry_cross_surface_coupling() {
        let building = {
            let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
            let mut second = concrete_slab_boundary();
            second.id = "conditioned-slab-2".to_string();
            building.boundaries = vec![concrete_slab_boundary(), second];
            building
        };
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let defaults = hares_input::DefaultsStore::empty();
        let bundle = slab_bundle(&building, &defaults, &weather_avgs);
        let reference_maps = reference_surface_schur_maps(&building, &defaults, &weather_avgs);

        let cfg = bundle.thermal.config();
        assert_eq!(
            cfg.interior_convection_surfaces.len(),
            2,
            "both conditioned slabs register for interior convection"
        );
        for (index, surface) in cfg.interior_convection_surfaces.iter().enumerate() {
            let reference = reference_maps
                .get(&index)
                .expect("each slab carries a floating-surface Schur map");
            assert!(
                !reference.cross_r_th_k_w.is_empty(),
                "slab {index} shares the zone radiation star with its sibling"
            );
            let sibling_col = cfg
                .interior_convection_surfaces
                .iter()
                .find(|other| other.surface_input_col != surface.surface_input_col)
                .expect("the sibling slab is wired")
                .surface_input_col;
            assert_eq!(
                surface.cross_surface_inputs,
                vec![(sibling_col, reference.cross_r_th_k_w[0].1)],
                "slab {index} carries its sibling's cross-surface input column"
            );
        }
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
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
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
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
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

    /// Exact StarMesh Schur/Norton injection and the two-sided interior
    /// convection projection cover every indoor interior RC surface, while
    /// ScriptF and unconditioned or massless boundaries keep the two-path
    /// divider.
    #[test]
    fn exact_schur_and_interior_convection_cover_conditioned_rc_surfaces() {
        let building = {
            let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
            let mut floor = concrete_slab_boundary();
            floor.id = "conditioned-floor".to_string();
            floor.boundary_type = BoundaryType::Floor;
            floor.slab_spec = None;
            floor.material_layers = vec![hares_input::hpxml::MaterialLayer {
                thickness_m: 0.1016,
                conductivity_w_m_k: hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K,
                density_kg_m3: hares_physics::constants::CONCRETE_DENSITY_KG_M3,
                specific_heat_j_kg_k: hares_physics::constants::CONCRETE_CP_J_KG_K,
            }];
            let mut wall = concrete_slab_boundary();
            wall.id = "conditioned-wall".to_string();
            wall.boundary_type = BoundaryType::Wall;
            wall.exterior = hares_types::ZoneRef::Outdoor;
            wall.tilt_deg = Some(90.0);
            wall.slab_spec = None;
            wall.material_layers = floor.material_layers.clone();
            let mut roof = wall.clone();
            roof.id = "conditioned-roof".to_string();
            roof.boundary_type = BoundaryType::Roof;
            roof.tilt_deg = Some(0.0);
            building.boundaries = vec![concrete_slab_boundary(), floor, wall, roof];
            building
        };
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: Some(0.3),
        };
        let defaults = hares_input::DefaultsStore::empty();

        let star_mesh = slab_bundle(&building, &defaults, &weather_avgs);
        let star_cfg = star_mesh.thermal.config();
        assert_eq!(
            star_cfg.interior_convection_surfaces.len(),
            4,
            "floor, wall, and roof RC surfaces all register for the interior TARP projection"
        );
        let orientation_and_static_film: Vec<(f64, f64)> = star_cfg
            .interior_convection_surfaces
            .iter()
            .map(|surface| (surface.tilt_deg, surface.h_static_w_m2_k))
            .collect();
        for ((tilt_deg, h_static), (expected_tilt, expected_h)) in orientation_and_static_film
            .iter()
            .zip([(180.0, 0.948), (180.0, 0.948), (90.0, 3.076), (0.0, 4.040)])
        {
            assert!(
                (tilt_deg - expected_tilt).abs() < 1e-12,
                "surface tilt {tilt_deg} does not match {expected_tilt}"
            );
            assert!(
                (h_static - expected_h).abs() < 1e-12,
                "surface static film {h_static} does not match {expected_h}"
            );
        }
        let schur_cols: Vec<usize> = star_cfg
            .interior_convection_surfaces
            .iter()
            .map(|surface| surface.surface_input_col)
            .collect();
        assert!(
            star_cfg
                .interior_solar_zones
                .iter()
                .flat_map(|zone| &zone.surfaces)
                .all(|surface| surface.radiation_frac == 1.0),
            "every exact-Schur conditioned surface receives its whole absorbed gain at the surface node"
        );
        let star_b_c_row = star_mesh
            .thermal
            .b_c_zone_row_debug()
            .expect("the StarMesh continuous zone input row resolves");
        for col in schur_cols {
            assert_ne!(
                star_b_c_row[col], 0.0,
                "the exact Schur/Norton column {col} must inject directly into zone air"
            );
        }

        let script_f = slab_bundle_with_method(
            &building,
            &defaults,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::ScriptF,
        );
        let script_cfg = script_f.thermal.config();
        assert!(script_cfg.interior_convection_surfaces.is_empty());
        assert!(
            script_cfg
                .interior_solar_zones
                .iter()
                .flat_map(|zone| &zone.surfaces)
                .all(|surface| surface.radiation_frac < 1.0),
            "ScriptF keeps every surface on the two-path divider"
        );
        let script_b_c_row = script_f
            .thermal
            .b_c_zone_row_debug()
            .expect("the ScriptF continuous zone input row resolves");
        for surface in script_cfg
            .interior_solar_zones
            .iter()
            .flat_map(|zone| &zone.surfaces)
        {
            let col = surface
                .input_index
                .expect("each concrete surface has a dedicated interior input");
            assert_eq!(
                script_b_c_row[col], 0.0,
                "ScriptF must not inject a surface column directly into zone air"
            );
        }
    }

    /// The thermal solver's indoor zone is the conditioned zone, found by
    /// type wherever it sits in the zone list, not the first zone.
    #[test]
    fn indoor_zone_is_the_conditioned_zone_not_the_first_zone() {
        let building = building_with_zones(vec![
            zone_of_type(ZoneType::Foundation),
            zone_of_type(ZoneType::Conditioned),
        ]);
        let env = env_with_zone_temps(&[12.0, 21.5]);
        let indoor = super::indoor_zone(&building, &env).unwrap();
        assert_eq!((indoor.id, indoor.temperature_c), (ZoneId(2), 21.5));
    }

    /// No conditioned zone leaves no primary indoor zone; several conditioned
    /// zones resolve deterministically to the first in building order so the
    /// legacy scalar solver slots have one owner while every per-zone surface,
    /// infiltration, and diagnostic configuration stays explicit.
    #[test]
    fn indoor_zone_selects_the_first_conditioned_zone_and_rejects_a_missing_one() {
        let env = env_with_zone_temps(&[12.0, 21.5]);
        let building = building_with_zones(vec![zone_of_type(ZoneType::Foundation)]);
        super::indoor_zone(&building, &env)
            .expect_err("a building with no conditioned zone has no primary indoor zone");

        let mut second = zone_of_type(ZoneType::Conditioned);
        second.key = hares_types::ZoneKey::from("zone_b");
        let building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned), second]);
        let indoor = super::indoor_zone(&building, &env).expect("a conditioned zone exists");
        assert_eq!(indoor.id, ZoneId(1));
    }

    /// A building zone with no matching environment zone fails solver
    /// construction naming the zone index; the `ZoneId(zone_idx)` fallback
    /// that silently wired the zone to a wrong id is gone.
    #[test]
    fn zone_without_environment_zone_is_an_assembly_error() {
        let building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Attic),
        ]);
        let env = env_with_zone_temps(&[21.0]);

        let sim_config = hourly_sim_config();
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: None,
        };

        let mut warnings = crate::dwelling::WarningLog::new();
        let err = match super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        ) {
            Err(err) => err,
            Ok(_) => panic!("a zone without an environment zone must fail assembly"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("zone 1"),
            "error must name the zone index, got: {msg}"
        );
        assert!(
            msg.contains("no matching environment zone"),
            "error must state the cause, got: {msg}"
        );
    }

    /// Conversion warnings join the caller's log before later solver assembly,
    /// so a subsequent zone-wiring failure retains the construction context.
    #[test]
    fn envelope_warnings_survive_a_later_solver_assembly_error() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let xml = std::fs::read_to_string(
            root.join("tests/fixtures/resstock/2025.1/bldg0176227/home.xml"),
        )
        .expect("the fixture reads");
        let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let defaults = hares_input::DefaultsStore::load(&root.join("python/hares/defaults"))
            .expect("the defaults tree loads");
        let sim_config = hares_input::SimulationConfig::from_toml(
            "start_time = \"2026-01-01T12:00:00Z\"\n\
             duration = 3600\n\
             time_res = 60\n\
             warmup = \"disabled\"\n",
        )
        .expect("the solver config parses");
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: None,
        };
        let env = env_with_zone_temps(&[21.0]);
        let mut warnings = crate::dwelling::WarningLog::new();
        let result = super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &defaults,
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        );
        assert!(
            result.is_err(),
            "the base building has more zones than the environment"
        );
        assert!(
            warnings.iter().any(|warning| {
                warning.source.as_ref() == "envelope"
                    && warning.message.starts_with("envelope_lut.unmatched_filter")
                    && warning.message.contains("Roof1")
            }),
            "the relaxed construction warning survives the later error: {:?}",
            warnings.iter().collect::<Vec<_>>()
        );
    }

    /// A conditioned zone with no infiltration measurement and no constant
    /// air changes rate fails the build: OS-HPXML errors on the missing
    /// measurement (airflow.rb:124, "Could not find air infiltration
    /// measurement."), it does not run the zone airtight.
    #[test]
    fn infiltration_with_no_measurement_and_no_constant_ach_is_a_build_error() {
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        // The helper declares its own 0 ACH; the strict site needs the
        // un-declared building.
        building.infiltration_constant_ach = None;
        let env = env_with_zone_temps(&[21.0]);

        let sim_config = hourly_sim_config();
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: None,
        };

        let mut warnings = crate::dwelling::WarningLog::new();
        let err = match super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        ) {
            Err(err) => err,
            Ok(_) => panic!(
                "a conditioned zone with no infiltration measurement and no constant ACH must fail the build"
            ),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("infiltration"),
            "error must name infiltration, got: {msg}"
        );
        assert!(
            msg.contains("airflow.rb:124"),
            "error must cite the reference, got: {msg}"
        );
    }

    /// The eliminated-skin radiative resistance must be the PARALLEL
    /// combination of film and material half-layer resistances, not the bare
    /// film resistance. Physics: exact Thévenin resistance of the skin node;
    /// see `skin_rad_coupling` docs and the end-to-end closure test
    /// `iterative_skin_temperature_satisfies_exact_skin_balance`.
    #[test]
    fn skin_rad_coupling_uses_parallel_resistance() {
        // Thin-skin regime (R_half ≈ R_film): bare-film form would give
        // 0.03/20 = 1.5e-3 K/W; the exact parallel form gives 9.375e-4 K/W.
        let c = skin_rad_coupling(0.03, 0.05, 20.0).expect("coupling exists");
        assert!(
            (c.rad_frac - 0.375).abs() < 1e-15,
            "rad_frac={}",
            c.rad_frac
        );
        assert!(
            (c.rad_res_k_w - 9.375e-4).abs() < 1e-12,
            "rad_res must be the parallel combination (R_f·R_h)/(R_f+R_h)/A, got {}",
            c.rad_res_k_w
        );
        // Algebraic identity: R_par/A == rad_frac·R_h/A.
        assert!(
            (c.rad_res_k_w - c.rad_frac * 0.05 / 20.0).abs() < 1e-15,
            "identity rad_res == rad_frac·R_half/A violated"
        );

        // Massive-skin regime (R_half >> R_film): parallel → film, so the two
        // forms converge — this is why OCHRE's approximation holds for heavy
        // construction and fails for thin skins.
        let c_m = skin_rad_coupling(0.03, 3.0, 20.0).expect("coupling exists");
        assert!((c_m.rad_res_k_w - 0.03 / 20.0).abs() / (0.03 / 20.0) < 0.01);
        assert!(c_m.rad_frac < 0.01);

        // No material half-layer or non-positive area: `None` — the caller
        // owns routing (exterior → non-iterative path; interior → skin
        // coincides with the RC node).
        assert!(skin_rad_coupling(0.03, 0.0, 20.0).is_none());
        assert!(skin_rad_coupling(0.03, 0.05, 0.0).is_none());
        assert!(skin_rad_coupling(0.0, 0.05, 20.0).is_none());
    }

    /// CFM50 → ACH50 conversion: ach50 = (cfm50 × 60) / volume_ft3.
    /// For a 400 m³ house: volume_ft3 = 400 × 35.3147 = 14125.88 ft³.
    /// cfm50 = 1000 → ach50 = 60000 / 14125.88 ≈ 4.247.
    #[test]
    fn cfm50_to_ach50_conversion() {
        let volume_m3 = 400.0_f64;
        let cfm50 = 1000.0_f64;
        let volume_ft3 = volume_m3 * 35.3147;
        let ach50 = (cfm50 * 60.0) / volume_ft3;
        let expected = (1000.0 * 60.0) / (400.0 * 35.3147);
        assert!(
            (ach50 - expected).abs() < 1e-6,
            "CFM50→ACH50 mismatch: {ach50} vs {expected}"
        );
        assert!(
            ach50 > 4.0 && ach50 < 5.0,
            "CFM50=1000 on 400m³ should give ~4.2 ACH50, got {ach50}"
        );
    }

    /// ELA cm² → CFM50 (Sherman-Grimsrud at 50 Pa, n=0.65):
    ///   cfm50 = ela_cm2 × 0.0524 × 50^0.65
    /// Verify the formula is monotone and produces physically plausible values.
    #[test]
    fn ela_to_cfm50_conversion() {
        // 100 cm² ELA -- typical for a moderately leaky house
        let ela_cm2 = 100.0_f64;
        let cfm50 = ela_cm2 * 0.0524 * 50.0_f64.powf(N_I_DEFAULT);
        assert!(
            cfm50 > 50.0 && cfm50 < 500.0,
            "100 cm² ELA should produce 50–500 CFM50, got {cfm50:.1}"
        );

        // Larger ELA → more CFM50
        let cfm50_large = 200.0_f64 * 0.0524 * 50.0_f64.powf(N_I_DEFAULT);
        assert!(
            cfm50_large > cfm50,
            "larger ELA should produce larger CFM50: {cfm50_large} vs {cfm50}"
        );
    }

    /// ELA cm² → ACH50 round-trip: verify priority ordering.
    /// When ACH50 is present, CFM50 and ELA are ignored.
    /// When only CFM50 is present, ELA is ignored.
    #[test]
    fn infiltration_input_priority_ach50_wins() {
        let volume_m3 = 300.0_f64;
        let volume_ft3 = volume_m3 * 35.3147;

        // All three provided: ACH50 should win.
        let ach50_direct = Some(7.0_f64);
        let cfm50 = Some(500.0_f64);
        let ela_cm2 = Some(200.0_f64);

        let resolved = ach50_direct.or_else(|| {
            let cfm50_val =
                cfm50.or_else(|| ela_cm2.map(|ela| ela * 0.0524 * 50.0_f64.powf(N_I_DEFAULT)))?;
            Some((cfm50_val * 60.0) / volume_ft3)
        });
        assert_eq!(
            resolved,
            Some(7.0),
            "ACH50 should win when all three are present"
        );

        // Only CFM50 provided.
        let resolved_cfm = None::<f64>.or_else(|| {
            let cfm50_val = Some(600.0_f64)
                .or_else(|| None::<f64>.map(|ela| ela * 0.0524 * 50.0_f64.powf(N_I_DEFAULT)))?;
            Some((cfm50_val * 60.0) / volume_ft3)
        });
        let expected_from_cfm = (600.0 * 60.0) / volume_ft3;
        assert!(
            (resolved_cfm.unwrap() - expected_from_cfm).abs() < 1e-9,
            "CFM50-only path mismatch"
        );

        // Only ELA provided.
        let resolved_ela = None::<f64>.or_else(|| {
            let cfm50_val = None::<f64>
                .or_else(|| Some(150.0_f64).map(|ela| ela * 0.0524 * 50.0_f64.powf(N_I_DEFAULT)))?;
            Some((cfm50_val * 60.0) / volume_ft3)
        });
        let cfm50_from_ela = 150.0_f64 * 0.0524 * 50.0_f64.powf(N_I_DEFAULT);
        let expected_from_ela = (cfm50_from_ela * 60.0) / volume_ft3;
        assert!(
            (resolved_ela.unwrap() - expected_from_ela).abs() < 1e-9,
            "ELA-only path mismatch"
        );
    }

    fn attic_roof_boundary(
        solar_absorptance: Option<f64>,
        emittance: Option<f64>,
        has_radiant_barrier: bool,
    ) -> Boundary {
        Boundary {
            exterior_override: None,
            id: "Roof1".to_string(),
            boundary_type: BoundaryType::Roof,
            area_m2: 100.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("attic"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier,
            solar_absorptance,
            emittance,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            tilt_deg: Some(15.0),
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
    fn attic_radiant_barrier_keeps_exterior_roof_physics() {
        let boundary = attic_roof_boundary(None, None, true);

        assert_eq!(exterior_solar_absorptance(&boundary), 0.70);
        assert_eq!(
            interior_solar_absorptance(&boundary, &ZoneType::Attic),
            0.05
        );
        assert_eq!(exterior_emissivity(&boundary), 0.90);
        assert_eq!(attic_interior_emissivity(&boundary, &ZoneType::Attic), 0.05);
    }

    #[test]
    fn explicit_roof_optics_are_preserved_for_exterior_path() {
        let boundary = attic_roof_boundary(Some(0.72), Some(0.88), true);

        assert_eq!(exterior_solar_absorptance(&boundary), 0.72);
        assert_eq!(
            interior_solar_absorptance(&boundary, &ZoneType::Attic),
            0.05
        );
        assert_eq!(exterior_emissivity(&boundary), 0.88);
        assert_eq!(attic_interior_emissivity(&boundary, &ZoneType::Attic), 0.05);
    }

    /// Interior solar absorptance for a conditioned surface without explicit
    /// `solar_absorptance` must default to 0.70 (EnergyPlus Material IDD default),
    /// not the old hardcoded 0.6.
    #[test]
    fn conditioned_interior_solar_absorptance_defaults_to_ep_value() {
        let boundary = Boundary {
            exterior_override: None,
            id: "Wall1".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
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
        };
        assert_eq!(
            interior_solar_absorptance(&boundary, &ZoneType::Conditioned),
            INTERIOR_SOLAR_ABSORPTANCE_DEFAULT,
            "interior solar absorptance without explicit HPXML value must default to E+ 0.70"
        );
    }

    /// BESTEST fixtures set `solar_absorptance = 0.6` explicitly; that value must
    /// flow through to the interior side unchanged.
    #[test]
    fn explicit_solar_absorptance_flows_to_interior_side() {
        let boundary = Boundary {
            exterior_override: None,
            id: "Wall1".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: Vec::new(),
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: Some(0.6),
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
        };
        assert_eq!(
            interior_solar_absorptance(&boundary, &ZoneType::Conditioned),
            0.6,
            "BESTEST 0.6 must pass through to interior solar absorptance"
        );
    }

    #[test]
    fn inter_zone_exterior_solar_override_leaves_the_interior_face_unchanged() {
        let mut boundary = attic_roof_boundary(Some(0.6), None, false);
        boundary.interior = hares_types::ZoneRef::modelled("conditioned");
        boundary.exterior = hares_types::ZoneRef::modelled("attic");
        boundary.exterior_override = Some(hares_input::hpxml::BoundaryExteriorOverride {
            solar_absorptance: Some(0.0),
            emittance: None,
            roughness: None,
            wind_factor: None,
        });

        assert_eq!(
            exterior_face_solar_absorptance(&boundary, &ZoneType::Attic),
            0.0
        );
        assert_eq!(
            interior_solar_absorptance(&boundary, &ZoneType::Conditioned),
            0.6
        );
    }

    #[test]
    fn attic_interior_surfaces_participate_in_lwr() {
        assert!(include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Attic),
            12.0
        ));
    }

    #[test]
    fn conditioned_interior_behavior_is_unchanged() {
        assert!(include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Conditioned),
            12.0
        ));
        assert!(!include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Conditioned),
            0.0
        ));
    }

    /// Foundation-interior surfaces (conditioned basements/crawlspaces)
    /// participate: their slabs and walls are real interior faces — a
    /// conditioned basement's floor must be in the beam distribution.
    #[test]
    fn foundation_interior_surfaces_participate_in_lwr() {
        assert!(include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Foundation),
            12.0
        ));
        assert!(!include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Foundation),
            0.0
        ));
    }

    /// Garage-interior surfaces form an enclosed radiation enclosure too:
    /// the garage's ceiling and attached walls radiate with their own
    /// material temperature, so they participate alongside the conditioned,
    /// attic and foundation zones.
    #[test]
    fn garage_interior_surfaces_participate_in_lwr() {
        assert!(include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Garage),
            12.0
        ));
        assert!(!include_interior_lwr(
            false,
            false,
            Some(&ZoneType::Garage),
            0.0
        ));
    }

    /// In ScriptF mode the garage joins the enclosed-zone radiosity: its
    /// material surface inputs receive their area-and-emissivity-weighted
    /// share of the zone's radiant gain. Production StarMesh keeps enclosed
    /// non-indoor zones on their zone-air input, so there the gain stays on the zone
    /// air input (pinned by
    /// `scriptf_wires_unconditioned_and_inter_zone_faces_without_column_collisions`).
    #[cfg(feature = "experimental-scriptf")]
    #[test]
    fn scriptf_garage_radiant_gain_reaches_material_surface_inputs() {
        use hares_types::{PortSlots, ThermalAccumulator};

        let xml = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml"),
        )
        .expect("the garage fixture reads");
        let building = hares_input::hpxml::parse_hpxml_str(&xml)
            .expect("the garage fixture parses through the production HPXML boundary");
        let garage_idx = building
            .zones
            .iter()
            .position(|zone| zone.kind == hares_types::SpaceKind::Garage)
            .expect("the fixture has a garage");
        let garage_zone = ZoneId(u16::try_from(garage_idx + 1).unwrap());
        let env = env_with_zone_temps(&vec![20.0; building.zones.len()]);
        let defaults = hares_input::DefaultsStore::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        )
        .expect("the production defaults load");
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };
        let build = |warnings: &mut crate::dwelling::WarningLog| {
            super::build_default_solvers(
                &env,
                &hourly_sim_config(),
                super::SolverInputs {
                    building: &building,
                    defaults: &defaults,
                    weather_avgs: &weather_avgs,
                    daily_weather_history: &super::DailyWeatherHistory::default(),
                    equipment_specs: &[],
                    overrides: None,
                    natural_ventilation: None,
                    site_elevation_m: 0.0,
                    envelope_scales: &hares_input::EnvelopeScales::default(),
                    schedule_column_index: &std::collections::HashMap::new(),
                    interior_lwr_method: hares_envelope::InteriorLwrMethod::ScriptF,
                },
                warnings,
            )
            .expect("the production ScriptF garage dwelling assembles")
        };
        // Two independent solvers so both `prepare_inputs` calls start from the
        // same ScriptF interior fixed-point warm start: the difference then
        // isolates the port radiant distribution from the warm start's drift.
        let mut zero = build(&mut crate::dwelling::WarningLog::new());
        let mut loaded = build(&mut crate::dwelling::WarningLog::new());

        let air_idx = zero.thermal.wiring().zone_sensible_input_indices[&garage_zone];
        let garage_surfaces = zero
            .thermal
            .config()
            .interior_lwr_zones
            .iter()
            .find(|zone| zone.zone_id == garage_zone)
            .expect("the garage has an interior radiosity")
            .surfaces
            .clone();
        assert!(
            garage_surfaces.len() > 1,
            "the real garage fixture has several radiant-receiving surfaces"
        );
        assert!(
            garage_surfaces
                .iter()
                .any(|surface| surface.input_index != air_idx),
            "ScriptF must wire the garage's material surface inputs, not only the air input"
        );

        let zero_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(garage_zone)],
            ..Default::default()
        };
        let mut loaded_ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(garage_zone)],
            ..Default::default()
        };
        loaded_ports.thermal[0].radiant_gain_w = 100.0;

        zero.thermal
            .prepare_inputs(&zero_ports, &env)
            .expect("the zero-gain inputs prepare");
        loaded
            .thermal
            .prepare_inputs(&loaded_ports, &env)
            .expect("the garage radiant-gain inputs prepare");
        let baseline = zero.thermal.last_u_debug();
        let radiant = loaded.thermal.last_u_debug();

        let material_delta_w: f64 = radiant
            .iter()
            .zip(baseline)
            .enumerate()
            .filter(|(idx, _)| *idx != air_idx)
            .map(|(_, (after, before))| after - before)
            .sum();
        assert!(
            material_delta_w > 0.0,
            "the garage's radiant gain must reach its material surface inputs in ScriptF"
        );
        let total_weight: f64 = garage_surfaces
            .iter()
            .filter(|surface| surface.driving_temp.is_none())
            .map(|surface| surface.area_m2 * surface.emissivity)
            .sum();
        let expected_material_w: f64 = garage_surfaces
            .iter()
            .filter(|surface| surface.driving_temp.is_none() && surface.input_index != air_idx)
            .map(|surface| {
                let weight = surface.area_m2 * surface.emissivity;
                100.0 * weight / total_weight * surface.radiation_frac
            })
            .sum();
        assert!(
            (material_delta_w - expected_material_w).abs() < 1e-9,
            "the garage's material surface inputs must receive the area-and-emissivity-weighted \
             share {expected_material_w} W, got {material_delta_w} W"
        );
    }

    /// Outdoor-, ground- and adjacent-unit-facing interior faces are not
    /// radiation-enclosure surfaces.
    #[test]
    fn non_enclosed_interior_zones_are_excluded_from_lwr() {
        for zone in [
            Some(ZoneType::Outdoor),
            Some(ZoneType::Ground),
            Some(ZoneType::Adjacent),
            Some(ZoneType::Other("crawlspace".to_string())),
            None,
        ] {
            assert!(
                !include_interior_lwr(false, false, zone.as_ref(), 12.0),
                "zone {zone:?} must not participate in interior LWR"
            );
        }
    }

    #[test]
    fn window_behavior_is_unchanged() {
        assert!(include_interior_lwr(true, true, None, 8.0));
        assert!(!include_interior_lwr(true, false, None, 8.0));
    }

    /// The opposite-side face's normal flips the tilt about horizontal and
    /// rotates the azimuth by 180 degrees: an attic floor's opposite face is
    /// the attic's floor, and a garage wall's opposite face points back
    /// toward the conditioned zone.
    #[test]
    fn opposite_face_normal_flips_tilt_and_azimuth() {
        assert_eq!(opposite_face_normal(0.0, 180.0), (180.0, 0.0));
        assert_eq!(opposite_face_normal(90.0, 180.0), (90.0, 0.0));
        assert_eq!(opposite_face_normal(180.0, 90.0), (0.0, 270.0));
        assert_eq!(opposite_face_normal(30.0, 270.0), (150.0, 90.0));
    }

    /// Window boundaries without explicit emittance default to EMISSIVITY_WINDOW (0.84)
    /// per EnergyPlus, not EMISSIVITY_DEFAULT (0.90) which is for opaque surfaces.
    /// NFRC standard emissivity for clear glass is 0.84.
    #[test]
    fn window_exterior_emissivity_defaults_to_glass_value() {
        use hares_envelope::EMISSIVITY_WINDOW;
        let window = Boundary {
            exterior_override: None,
            id: "Win1".to_string(),
            boundary_type: BoundaryType::Window,
            area_m2: 12.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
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
        };
        assert_eq!(
            exterior_emissivity(&window),
            EMISSIVITY_WINDOW,
            "window without explicit emittance should default to 0.84 (NFRC clear glass)"
        );
    }

    #[test]
    fn facade_side_ratio_divides_gross_facade_area_by_orthogonal_area() {
        // Gross areas: north/south 16 m2, east/west 4 m2.
        let walls = [(0.0, 16.0), (90.0, 4.0), (180.0, 16.0), (270.0, 4.0)];
        let (ratio, source) = facade_side_ratio(0.0, &walls);
        assert!((ratio - 4.0).abs() < 1e-12);
        assert_eq!(source, SideRatioSource::GrossWallArea);
        let (ratio, _) = facade_side_ratio(90.0, &walls);
        assert!((ratio - 0.25).abs() < 1e-12);
        let (ratio, _) = facade_side_ratio(180.0, &walls);
        assert!((ratio - 4.0).abs() < 1e-12);
        let (ratio, _) = facade_side_ratio(270.0, &walls);
        assert!((ratio - 0.25).abs() < 1e-12);
    }

    #[test]
    fn facade_side_ratio_marks_a_computed_neutral_ratio_as_gross_wall_area() {
        let walls = [(0.0, 16.0), (90.0, 16.0), (180.0, 16.0), (270.0, 16.0)];

        let (ratio, source) = facade_side_ratio(0.0, &walls);

        assert_eq!(ratio, 1.0);
        assert_eq!(source, SideRatioSource::GrossWallArea);
    }

    #[test]
    fn facade_side_ratio_sums_a_facade_split_into_segments() {
        // A north facade split into two collinear segments (10 m2 + 6 m2)
        // against a 4 m2 east wall: the total 16 m2 over 4 m2 is the width
        // ratio, not the widest segment's 10 m2.
        let walls = [
            (0.0, 10.0),
            (0.0, 6.0),
            (90.0, 4.0),
            (180.0, 16.0),
            (270.0, 4.0),
        ];
        let (ratio, source) = facade_side_ratio(0.0, &walls);
        assert!((ratio - 4.0).abs() < 1e-12);
        assert_eq!(source, SideRatioSource::GrossWallArea);
    }

    #[test]
    fn facade_side_ratio_falls_back_to_one_without_an_orthogonal_wall() {
        // A facade whose azimuth matches no wall, and one with no orthogonal
        // neighbour, both fall back to S = 1.
        let walls = [(0.0, 16.0), (45.0, 9.0)];
        for azimuth in [123.0, 45.0, 0.0] {
            let (ratio, source) = facade_side_ratio(azimuth, &walls);
            assert!((ratio - 1.0).abs() < 1e-12);
            assert_eq!(source, SideRatioSource::Fallback);
        }
    }

    fn space_zone(
        zone_type: ZoneType,
        location: Option<&str>,
        floor_area_m2: Option<f64>,
        height_m: Option<f64>,
        ventilation_ach: Option<f64>,
        ventilation_sla: Option<f64>,
    ) -> Zone {
        let (key, kind, conditioning) = zone_identity(&zone_type);
        Zone {
            key,
            kind,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2,
            volume_m3: floor_area_m2.zip(height_m).map(|(a, h)| a * h),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach,
            ventilation_sla,
            height_m,
            hpxml_location: location.map(str::to_string),
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }
    }

    /// A vented crawlspace runs at OS-HPXML's annual-average ACH from its
    /// SLA and height: 1000 x 0.006667 x (4 ft / 8.202 ft)^0.4 x WSF 0.59
    /// = 2.951 ACH (airflow.rb `get_infiltration_ACH_from_SLA`).
    #[test]
    fn vented_crawlspace_ach_follows_its_sla_and_height() {
        let zone = space_zone(
            ZoneType::Foundation,
            Some("crawlspace - vented"),
            Some(125.4),
            Some(hares_physics::units::length_ft_to_m(4.0)),
            None,
            Some(0.006667),
        );
        let InfiltrationMethod::Ach { ach } =
            foundation_infiltration_method(&zone, Some(0.59)).expect("vented crawlspace")
        else {
            panic!("a vented crawlspace runs at a constant ACH");
        };
        let expected = 1000.0 * 0.006667 * (4.0_f64 / 8.202).powf(0.4) * 0.59;
        assert!(
            (ach - expected).abs() < 1e-9,
            "{ach} ACH, expected {expected}"
        );
        assert!((ach - 2.951).abs() < 1e-3, "{ach} ACH");
    }

    /// Unvented crawlspaces and unconditioned basements exchange 0.1 ACH
    /// (OS-HPXML `UnventedSpaceACH`); a conditioned basement is conditioned
    /// space with no exchange of its own; a given ACH wins.
    #[test]
    fn foundation_air_exchange_by_location() {
        for (location, ach_in, expected) in [
            ("crawlspace - unvented", None, 0.1),
            ("basement - unconditioned", None, 0.1),
            ("basement - conditioned", None, 0.0),
            ("crawlspace - vented", Some(3.0), 3.0),
        ] {
            let zone = space_zone(
                ZoneType::Foundation,
                Some(location),
                Some(50.0),
                Some(2.4),
                ach_in,
                Some(0.0002),
            );
            assert_eq!(
                foundation_infiltration_method(&zone, Some(0.59)).expect("method"),
                InfiltrationMethod::Ach { ach: expected },
                "{location}"
            );
        }
    }

    /// A vented crawlspace with no SLA or no height, or a foundation with no
    /// location, is an error rather than a constant exchange.
    #[test]
    fn foundation_without_its_inputs_errors() {
        for zone in [
            space_zone(
                ZoneType::Foundation,
                Some("crawlspace - vented"),
                Some(50.0),
                Some(1.2),
                None,
                None,
            ),
            space_zone(
                ZoneType::Foundation,
                Some("crawlspace - vented"),
                Some(50.0),
                None,
                None,
                Some(0.006667),
            ),
            space_zone(
                ZoneType::Foundation,
                None,
                Some(50.0),
                Some(1.2),
                None,
                None,
            ),
        ] {
            foundation_infiltration_method(&zone, Some(0.59))
                .expect_err("missing foundation inputs must fail");
        }
    }

    /// A vented attic's leakage area is its SLA times its floor area, driven
    /// at the height its geometry carries (not one re-derived from the
    /// volume) above the walls top.
    #[test]
    fn vented_attic_uses_its_carried_height() {
        let zone = space_zone(
            ZoneType::Attic,
            Some("attic - vented"),
            Some(100.0),
            Some(1.7),
            None,
            Some(0.003333),
        );
        let method = attic_infiltration_method(
            &zone,
            || Ok(5.0),
            None,
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            3,
        )
        .expect("vented attic");
        let (expected_stack, expected_wind) =
            attic_ela_coefficients(1.7, 5.0, ShieldingClass::Normal, TerrainClass::Suburban)
                .expect("coefficients");
        let InfiltrationMethod::Ela {
            ela_m2,
            stack_coeff,
            wind_coeff,
        } = method
        else {
            panic!("a vented attic leaks through its ELA, got {method:?}");
        };
        assert!((ela_m2 - 0.003333 * 100.0).abs() < 1e-12, "{ela_m2}");
        assert_eq!((stack_coeff, wind_coeff), (expected_stack, expected_wind));
    }

    /// A gable attic leaks by its geometric ridge rise, not OS-HPXML's hip
    /// height: the stack coefficient grows with the attic's height and the
    /// wind coefficient with its top above grade (airflow.rb:2749-2771,
    /// which OS-HPXML feeds the hip height of geometry.rb:1362). BEopt's
    /// 30 x 40 ft gable at 6:12 rises 7.5 ft; its hip would be 7.746 ft.
    #[test]
    fn a_gable_attic_leaks_by_its_geometric_rise() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/examples/BEopt_example.xml");
        let building = hares_input::parse_hpxml(&path).expect("BEopt example parses");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == hares_types::SpaceKind::Attic)
            .expect("an attic");
        let rise_m = hares_physics::units::length_ft_to_m(7.5);
        let hip_m =
            hares_physics::units::length_ft_to_m(0.5 * (0.5_f64).atan().sin() * 1200.0_f64.sqrt());
        let walls_top_m = 2.44;
        let method = attic_infiltration_method(
            attic,
            || Ok(walls_top_m),
            None,
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            0,
        )
        .expect("vented attic");
        let InfiltrationMethod::Ela {
            stack_coeff,
            wind_coeff,
            ..
        } = method
        else {
            panic!("a vented attic leaks through its ELA, got {method:?}");
        };
        let coefficients = |height_m| {
            attic_ela_coefficients(
                height_m,
                walls_top_m,
                ShieldingClass::Normal,
                TerrainClass::Suburban,
            )
            .expect("coefficients")
        };
        let (rise_stack, rise_wind) = coefficients(rise_m);
        assert!(
            (stack_coeff - rise_stack).abs() < 1e-6 * rise_stack,
            "{stack_coeff} against the rise's {rise_stack}"
        );
        assert!(
            (wind_coeff - rise_wind).abs() < 1e-6 * rise_wind,
            "{wind_coeff}"
        );
        let (hip_stack, _) = coefficients(hip_m);
        assert!(
            (stack_coeff - hip_stack).abs() > 0.01 * hip_stack,
            "the gable's stack coefficient must not be the hip's"
        );
    }

    /// An attic with no ventilation rate is unvented: 0.1 ACH. The
    /// shielding resolves only where a method consumes it, so the
    /// unvented attic's closure is never called: a missing ShieldingofHome
    /// behind its default costs the build nothing here.
    #[test]
    fn attic_without_a_rate_is_unvented() {
        let zone = space_zone(
            ZoneType::Attic,
            Some("attic - unvented"),
            Some(100.0),
            Some(1.7),
            None,
            None,
        );
        assert_eq!(
            attic_infiltration_method(
                &zone,
                || Ok(5.0),
                None,
                || panic!("the unvented attic must not resolve the shielding"),
                TerrainClass::Suburban,
                3
            )
            .expect("method"),
            InfiltrationMethod::Ach { ach: 0.1 }
        );
    }

    /// A vented attic given an ACH leaks through the SLA that ACH gives at
    /// the reference height, ACH / (1000 WSF) (airflow.rb:1676-1681,
    /// `get_infiltration_SLA_from_ACH` with both heights 8.202 ft): 2 ACH
    /// at WSF 0.5 is 0.004, or 0.4 m2 over a 100 m2 floor. Without the WSF
    /// it is an error.
    #[test]
    fn vented_attic_ach_becomes_its_sla() {
        let zone = space_zone(
            ZoneType::Attic,
            Some("attic - vented"),
            Some(100.0),
            Some(1.7),
            Some(2.0),
            None,
        );
        let method = attic_infiltration_method(
            &zone,
            || Ok(5.0),
            Some(0.5),
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            3,
        )
        .expect("vented attic");
        let InfiltrationMethod::Ela { ela_m2, .. } = method else {
            panic!("a vented attic leaks through its ELA, got {method:?}");
        };
        assert!((ela_m2 - 0.4).abs() < 1e-12, "{ela_m2}");
        attic_infiltration_method(
            &zone,
            || Ok(5.0),
            None,
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            3,
        )
        .expect_err("an ACH without the WSF must fail");
        assert!(needs_wsf(&zone), "the weather must give this attic its WSF");
        assert!(!needs_wsf(&Zone {
            ventilation_sla: Some(0.003333),
            ..zone
        }));
    }

    /// A vented attic with no geometry is an error, not a 100 m2, 1.5 m attic.
    #[test]
    fn vented_attic_without_geometry_errors() {
        let zone = space_zone(
            ZoneType::Attic,
            Some("attic - vented"),
            None,
            None,
            None,
            Some(0.003333),
        );
        attic_infiltration_method(
            &zone,
            || Ok(5.0),
            None,
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            3,
        )
        .expect_err("missing geometry must fail");
    }

    #[test]
    fn raw_ventilation_parameters_map_direction_and_recovery() {
        use hares_envelope::ThermalSolverConfig;
        use hares_physics::duct_model::MechanicalVentilationDirection as Direction;
        use serde_json::json;

        let mut cfg = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({
            "flow_rate_m3_s": 0.04,
            "balanced": false,
            "sensible_effectiveness": 0.6,
            "latent_effectiveness": 0.2
        });
        apply_raw_ventilation_params(params.as_object().expect("object parameters"), &mut cfg);
        assert_eq!(cfg.ventilation_flow_m3_s, 0.04);
        assert!(!cfg.ventilation.balanced);
        assert_eq!(cfg.ventilation.mechanical_direction, Direction::Unknown);
        assert_eq!(cfg.ventilation.sensible_recovery_efficiency, 0.6);
        assert_eq!(cfg.ventilation.latent_recovery_efficiency, 0.2);

        let mut typed_direction = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({
            "flow_rate_m3_s": 0.04,
            "balanced": false,
            "ventilation_type": "supply only"
        });
        apply_raw_ventilation_params(
            params.as_object().expect("object parameters"),
            &mut typed_direction,
        );
        assert_eq!(
            typed_direction.ventilation.mechanical_direction,
            Direction::Supply
        );

        let mut exhaust_direction = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({"balanced": false, "ventilation_type": "exhaust_fan"});
        apply_raw_ventilation_params(
            params.as_object().expect("object parameters"),
            &mut exhaust_direction,
        );
        assert_eq!(
            exhaust_direction.ventilation.mechanical_direction,
            Direction::Exhaust
        );

        let mut balanced = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({"flow_rate_m3_s": 0.03, "balanced": true});
        apply_raw_ventilation_params(
            params.as_object().expect("object parameters"),
            &mut balanced,
        );
        assert!(balanced.ventilation.balanced);
        assert_eq!(
            balanced.ventilation.mechanical_direction,
            Direction::Balanced
        );

        let mut inferred_balanced = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({"flow_rate_m3_s": 0.03, "ventilation_type": "hrv"});
        apply_raw_ventilation_params(
            params.as_object().expect("object parameters"),
            &mut inferred_balanced,
        );
        assert_eq!(
            inferred_balanced.ventilation.mechanical_direction,
            Direction::Balanced
        );

        let mut typeless = ThermalSolverConfig::new(ZoneId(1));
        let params = json!({"flow_rate_m3_s": 0.03});
        apply_raw_ventilation_params(
            params.as_object().expect("object parameters"),
            &mut typeless,
        );
        assert_eq!(
            typeless.ventilation.mechanical_direction,
            Direction::Unknown
        );
    }

    #[test]
    fn ventilation_effectiveness_keys_map_to_recovery_efficiency() {
        use hares_envelope::MechanicalVentilationParams;
        use hares_equipment::{EquipmentConfig, VentilationConfig};

        let cfg = VentilationConfig {
            equipment_id: None,
            zone_id: None,
            flow_rate_m3_s: 0.035,
            fan_power_w: None,
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness: Some(0.75),
            latent_effectiveness: Some(0.65),
            bypass_temp_min_c: None,
            bypass_temp_max_c: None,
            bypass_indoor_min_temp_c: None,
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: Some("erv".to_string()),
            balanced: Some(true),
            hours_in_operation: None,
        };

        let ec = EquipmentConfig::from_typed(
            "Ventilation Fan".to_string(),
            "Ventilation Fan".to_string(),
            cfg.clone(),
        )
        .unwrap();
        let recovered: VentilationConfig = ec.typed().unwrap();

        let ventilation = MechanicalVentilationParams {
            balanced: recovered.balanced.unwrap_or(false),
            sensible_recovery_efficiency: recovered.sensible_effectiveness.unwrap_or_default(),
            latent_recovery_efficiency: recovered.latent_effectiveness.unwrap_or_default(),
            ..Default::default()
        };

        assert!(ventilation.balanced);
        assert!(
            (ventilation.sensible_recovery_efficiency - 0.75).abs() < 1e-12,
            "sensible recovery should be 0.75, got {}",
            ventilation.sensible_recovery_efficiency
        );
        assert!(
            (ventilation.latent_recovery_efficiency - 0.65).abs() < 1e-12,
            "latent recovery should be 0.65, got {}",
            ventilation.latent_recovery_efficiency
        );
    }

    fn garage_zone(floor_area_m2: Option<f64>, height_m: Option<f64>) -> Zone {
        space_zone(
            ZoneType::Garage,
            Some("garage"),
            floor_area_m2,
            height_m,
            None,
            None,
        )
    }

    /// A garage leaks as OS-HPXML's does (airflow.rb:1596-1608): the SLA the
    /// unit's exterior ACH50 gives at the garage's own height, here 4 ACH50
    /// at 2.4 m (RESNET 301 Eq. 16), times its 28 m2 floor, driven by stack
    /// and wind with 0.4 of the leakage horizontal at its height above the
    /// 0.3 m foundation top.
    #[test]
    fn garage_leaks_by_the_units_exterior_ach50() {
        let zone = garage_zone(Some(28.0), Some(2.4));
        let method = garage_infiltration_method(
            &zone,
            Some(4.0),
            0.3,
            || Ok(ShieldingClass::Normal),
            TerrainClass::Suburban,
            0,
        )
        .expect("garage");
        let height_ft = 2.4 / 0.3048;
        let sla =
            4.0 * 0.283316 * 4.0_f64.powf(0.65) * height_ft / (50.0_f64.powf(0.65) * 60.0 * 144.0);
        let (expected_stack, expected_wind) =
            hares_physics::infiltration::calculate_ela_coefficients(
                0.4,
                2.4,
                0.3,
                TerrainClass::Suburban,
                hares_physics::infiltration::SHIELDING_NORMAL,
            );
        let InfiltrationMethod::Ela {
            ela_m2,
            stack_coeff,
            wind_coeff,
        } = method
        else {
            panic!("a garage leaks through its ELA, got {method:?}");
        };
        assert!(
            (ela_m2 - sla * 28.0).abs() < 1e-15,
            "{ela_m2} m2, expected {}",
            sla * 28.0
        );
        assert!((stack_coeff - expected_stack).abs() < 1e-15);
        assert!((wind_coeff - expected_wind).abs() < 1e-15);
    }

    /// A garage's leakage derives from the unit's ACH50 and its own
    /// geometry. Without either it is an error, and so is a garage
    /// ventilation rate, an input OS-HPXML's garage has no place for.
    #[test]
    fn garage_without_its_inputs_errors() {
        let complete = garage_zone(Some(28.0), Some(2.4));
        for (zone, ach50) in [
            (complete.clone(), None),
            (garage_zone(None, Some(2.4)), Some(4.0)),
            (garage_zone(Some(28.0), None), Some(4.0)),
            (
                Zone {
                    ventilation_ach: Some(5.0),
                    ..complete.clone()
                },
                Some(4.0),
            ),
            (
                Zone {
                    ventilation_sla: Some(0.0003),
                    ..complete
                },
                Some(4.0),
            ),
        ] {
            let error = garage_infiltration_method(
                &zone,
                ach50,
                0.0,
                || panic!("the shielding must not resolve before the garage's own inputs"),
                TerrainClass::Suburban,
                0,
            )
            .expect_err("a garage without its inputs must fail");
            let _ = error;
        }
    }

    /// The unit's ACH50 scaled to the exterior share of its leakage, as
    /// OS-HPXML scales it for the dwelling and its garage (airflow.rb:1597,
    /// 2633): the attached-unit sample's 3.57 ACH50 unit total is 0.84014
    /// exterior.
    #[test]
    fn unit_exterior_ach50_takes_the_exterior_share() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../vendors/OCHRE/test/OS-HPXML Sample Files/\
             base-bldgtype-attached-infil-compartmentalization-test.xml",
        );
        let building = hares_input::hpxml::parse_hpxml(&path).expect("sample parses");
        let ach50 = unit_exterior_ach50(&building)
            .expect("exterior share")
            .expect("an ACH50");
        assert!((ach50 - 3.57 * 0.84014).abs() < 1e-12, "{ach50}");
    }

    #[test]
    fn attic_adjacent_boundary_rewritten_to_same_zone_internal_mass() {
        let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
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
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>
            <Area units="ft2">120</Area>
          </Roof>
        </Roofs>
        <Attics>
          <Attic>
            <FloorArea units="ft2">500</FloorArea>
          </Attic>
        </Attics>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;

        let building =
            hares_input::hpxml::building::parse_building(xml).expect("parse should succeed");

        let roof = building
            .boundaries
            .iter()
            .find(|b| b.boundary_type == BoundaryType::Roof && b.id == "Roof1")
            .expect("roof expected");

        assert_eq!(
            roof.interior,
            hares_types::ZoneRef::modelled("attic"),
            "the roof interior is the modelled attic zone"
        );
        assert_eq!(
            roof.exterior,
            hares_types::ZoneRef::Adiabatic,
            "the adjacent-unit exterior stays the explicit adiabatic condition"
        );
    }

    /// When a surface has a `layer_info` entry but the referenced `outer_node`
    /// is not present in `node_index`, the wiring produces `None`, and the
    /// construction check must reject it with a typed error, ungated.
    #[test]
    fn missing_node_id_is_a_typed_error_in_wiring() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};
        use chrono::TimeZone;
        use hares_envelope::{
            BoundaryDiagnostic, BoundaryInput, EnvelopeDiagnostics, ExteriorTarget, NodeId, RCPath,
            SurfaceLayerInfo,
        };
        use hares_input::hpxml::{Boundary, BoundaryType, Building, Site, Zone};
        use hares_types::{EnvironmentState, GridState, ZoneState};
        use std::collections::HashMap;

        let building = Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: None,
                volume_m3: None,
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Wall1".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 100.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
            }],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        let boundary_inputs = vec![BoundaryInput {
            area_m2: 100.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![],
            precomputed_rc: vec![],
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 1.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];

        // layer_info maps surface 0 to a NodeId(999) that does NOT exist in node_index.
        let layer_info: HashMap<usize, SurfaceLayerInfo> = HashMap::from([(
            0,
            SurfaceLayerInfo {
                outer_node: NodeId(999),
                inner_node: NodeId(999),
                surface_node: None,
                interior_zone_idx: 0,
                outer_surface_node: None,
                exterior_zone_idx: None,
            },
        )]);
        let node_index: HashMap<NodeId, usize> = HashMap::new();

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 100.0,
                r_film_int_m2_k_w: 0.12,
                r_film_ext_m2_k_w: 0.03,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.9,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: hares_types::PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let err = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .map(|_| ())
        .expect_err(
            "a layer_info entry whose node is missing from node_index must be a typed error",
        );
        assert!(
            err.to_string().contains("surface 0"),
            "the error must name the surface, got: {err}"
        );
    }

    /// A surface with no `layer_info` entry (fallback-R) correctly produces
    /// `None` for both outer_wiring and inner_wiring without triggering
    /// the invariant assertions.
    #[test]
    fn legitimate_none_wiring_for_fallback_r() {
        use chrono::TimeZone;
        use hares_envelope::{
            BoundaryDiagnostic, BoundaryInput, EnvelopeDiagnostics, ExteriorTarget, NodeId, RCPath,
        };
        use hares_input::hpxml::{Boundary, BoundaryType, Building, Site, Zone};
        use hares_types::{EnvironmentState, GridState, ZoneState};
        use std::collections::HashMap;

        use super::{RCContext, WeatherAverages, build_solver_boundaries};

        let building = Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: None,
                volume_m3: None,
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Wall1".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 100.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
            }],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        let boundary_inputs = vec![BoundaryInput {
            area_m2: 100.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![],
            precomputed_rc: vec![],
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 1.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];

        // No layer_info entry for this surface (fallback-R path).
        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<NodeId, usize> = HashMap::new();

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 100.0,
                r_film_int_m2_k_w: 0.12,
                r_film_ext_m2_k_w: 0.03,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.9,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: hares_types::PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, ext_cols, int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed for fallback-R surface");

        assert_eq!(boundaries.len(), 1);
        assert!(
            boundaries[0].outer_wiring.is_none(),
            "fallback-R surface must have no outer_wiring"
        );
        assert!(
            boundaries[0].inner_wiring.is_none(),
            "fallback-R surface must have no inner_wiring"
        );
        assert_eq!(ext_cols, 0, "no exterior surface columns for fallback-R");
        assert_eq!(int_cols, 0, "no interior surface columns for fallback-R");
    }

    /// A four-zone wiring fixture: conditioned (zone 0), attic (zone 1),
    /// garage (zone 2), and foundation (zone 3), with an outdoor wall and
    /// inter-zone boundaries whose exterior faces land in the unconditioned
    /// zones. Each boundary carries a material node pair so the wiring resolves.
    struct InterZoneWiringFixture {
        building: hares_input::Building,
        boundary_inputs: Vec<hares_envelope::BoundaryInput>,
        layer_info: std::collections::HashMap<usize, hares_envelope::SurfaceLayerInfo>,
        node_index: std::collections::HashMap<hares_envelope::NodeId, usize>,
        envelope_diagnostics: hares_envelope::EnvelopeDiagnostics,
        env: hares_types::EnvironmentState,
    }

    fn inter_zone_wiring_fixture() -> InterZoneWiringFixture {
        use hares_envelope::{
            BoundaryDiagnostic, BoundaryInput, EnvelopeDiagnostics, ExteriorTarget,
            SurfaceLayerInfo,
        };
        use hares_input::hpxml::{Boundary, BoundaryType, ZoneType};
        use std::collections::HashMap;

        let boundary = |id: &str,
                        boundary_type: BoundaryType,
                        area_m2: f64,
                        interior: ZoneType,
                        exterior: ZoneType| Boundary {
            exterior_override: None,
            id: id.to_string(),
            boundary_type,
            area_m2,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: legacy_zone_ref(&interior),
            exterior: legacy_zone_ref(&exterior),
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
        };
        let mut building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Attic),
            zone_of_type(ZoneType::Garage),
            zone_of_type(ZoneType::Foundation),
        ]);
        building.boundaries = vec![
            boundary(
                "living-wall",
                BoundaryType::Wall,
                50.0,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
            ),
            boundary(
                "attic-floor",
                BoundaryType::Floor,
                80.0,
                ZoneType::Conditioned,
                ZoneType::Attic,
            ),
            boundary(
                "garage-wall",
                BoundaryType::Wall,
                30.0,
                ZoneType::Conditioned,
                ZoneType::Garage,
            ),
            boundary(
                "attic-wall",
                BoundaryType::Wall,
                20.0,
                ZoneType::Attic,
                ZoneType::Outdoor,
            ),
            boundary(
                "garage-exterior-wall",
                BoundaryType::Wall,
                40.0,
                ZoneType::Garage,
                ZoneType::Outdoor,
            ),
            boundary(
                "foundation-exterior-wall",
                BoundaryType::Wall,
                35.0,
                ZoneType::Foundation,
                ZoneType::Outdoor,
            ),
        ];

        // Interior-zone index and exterior target per boundary, in boundary
        // order: living-wall (outdoor), attic-floor (zone 1), garage-wall
        // (zone 2), attic-wall (outdoor), garage-exterior-wall (outdoor), and
        // foundation-exterior-wall (outdoor).
        let specs = [
            (0usize, ExteriorTarget::Outdoor),
            (0, ExteriorTarget::Zone(1)),
            (0, ExteriorTarget::Zone(2)),
            (1, ExteriorTarget::Outdoor),
            (2, ExteriorTarget::Outdoor),
            (3, ExteriorTarget::Outdoor),
        ];
        let mut boundary_inputs = Vec::with_capacity(specs.len());
        let mut layer_info = HashMap::new();
        let mut node_index = HashMap::new();
        let mut diagnostics = Vec::with_capacity(specs.len());
        for (idx, &(interior_zone_idx, exterior)) in specs.iter().enumerate() {
            let outer_node = hares_envelope::NodeId(1000 + 2 * idx as u32);
            let inner_node = hares_envelope::NodeId(1001 + 2 * idx as u32);
            node_index.insert(outer_node, 2 * idx);
            node_index.insert(inner_node, 2 * idx + 1);
            layer_info.insert(
                idx,
                SurfaceLayerInfo {
                    outer_node,
                    inner_node,
                    surface_node: None,
                    interior_zone_idx,
                    outer_surface_node: None,
                    exterior_zone_idx: None,
                },
            );
            boundary_inputs.push(BoundaryInput {
                area_m2: building.boundaries[idx].area_m2,
                interior_zone_idx,
                exterior,
                material_layers: vec![],
                precomputed_rc: vec![
                    hares_envelope::PrecomputedRCLayer {
                        resistance_m2_k_w: 0.5,
                        capacitance_kj_m2_k: 30.0,
                    },
                    hares_envelope::PrecomputedRCLayer {
                        resistance_m2_k_w: 0.5,
                        capacitance_kj_m2_k: 30.0,
                    },
                ],
                exterior_extra_r_m2_k_w: 0.0,
                fallback_r_m2_k_w: 1.0,
                r_film_interior_m2_k_w: 0.12,
                r_film_exterior_m2_k_w: 0.03,
                framing_factor: None,
                interior_emissivity: 0.9,
                exterior_emissivity: 0.9,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                reported_r_total_m2_k_w: None,
                #[cfg(feature = "observe")]
                used_default_r: false,
            });
            diagnostics.push(BoundaryDiagnostic {
                boundary_idx: idx,
                ua_w_per_k: building.boundaries[idx].area_m2 / 1.15,
                r_total_m2_k_w: 1.15,
                capacitance_j_k: 60_000.0 * building.boundaries[idx].area_m2,
                n_rc_nodes: 2,
                interior_zone_idx,
                exterior_target: exterior,
                area_m2: building.boundaries[idx].area_m2,
                r_film_int_m2_k_w: 0.12,
                r_film_ext_m2_k_w: 0.03,
                r_zone_to_inner_m2_k_w: Some(0.37),
                r_outer_half_m2_k_w: Some(0.25),
                r_inner_half_m2_k_w: Some(0.25),
                path: hares_envelope::RCPath::Precomputed,
                inner_node: Some(inner_node),
                interior_emissivity: 0.9,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            });
        }

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: diagnostics,
            zone_capacitances_j_k: vec![1000.0; 4],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let env = env_with_zone_temps(&[21.0, 5.0, 8.0, 12.0]);

        InterZoneWiringFixture {
            building,
            boundary_inputs,
            layer_info,
            node_index,
            envelope_diagnostics,
            env,
        }
    }

    /// ScriptF extends `inner_wiring` to unconditioned enclosed zones and
    /// `outer_wiring` to non-same-zone inter-zone boundaries; StarMesh keeps
    /// enclosed non-indoor zones on zone-air inputs. The returned column counts
    /// grow by exactly the newly wired faces, and every assigned column is
    /// unique so no `B_c` offset collides.
    #[test]
    fn scriptf_wires_unconditioned_and_inter_zone_faces_without_column_collisions() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};

        let InterZoneWiringFixture {
            building,
            boundary_inputs,
            layer_info,
            node_index,
            envelope_diagnostics,
            env,
        } = inter_zone_wiring_fixture();
        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let run = |method| {
            let rc = RCContext {
                layer_info: &layer_info,
                node_index: &node_index,
                envelope_diagnostics: &envelope_diagnostics,
                n_zones: 4,
                n_ext: 1,
            };
            build_solver_boundaries(
                &building,
                &boundary_inputs,
                &test_exterior_conditions(&building),
                &rc,
                &env,
                &weather_avgs,
                method,
            )
            .expect("the four-zone fixture wires")
        };

        let (star, star_ext, star_int) = run(hares_envelope::InteriorLwrMethod::StarMesh);
        // StarMesh: outdoor faces only (living-wall, attic-wall,
        // garage-exterior-wall, foundation-exterior-wall) and indoor
        // interiors only (living-wall, attic-floor, garage-wall).
        assert_eq!(star_ext, 4, "StarMesh exterior columns are outdoor-only");
        assert_eq!(star_int, 3, "StarMesh interior columns are indoor-only");
        assert!(star[1].outer_wiring.is_none(), "attic-floor is inter-zone");
        assert!(star[2].outer_wiring.is_none(), "garage-wall is inter-zone");
        assert!(
            star[3].inner_wiring.is_none(),
            "attic-wall is unconditioned"
        );
        assert!(
            star[4].inner_wiring.is_none(),
            "garage-exterior-wall is unconditioned"
        );

        let (script, script_ext, script_int) = run(hares_envelope::InteriorLwrMethod::ScriptF);
        assert_eq!(
            script_ext,
            star_ext + 2,
            "ScriptF adds one exterior column per inter-zone boundary"
        );
        assert_eq!(
            script_int,
            star_int + 3,
            "ScriptF adds one interior column per unconditioned enclosed boundary"
        );
        assert!(
            script[1].outer_wiring.is_some(),
            "ScriptF wires the attic-floor exterior face"
        );
        assert!(
            script[2].outer_wiring.is_some(),
            "ScriptF wires the garage-wall exterior face"
        );
        assert!(
            script[3].inner_wiring.is_some(),
            "ScriptF wires the attic-wall material node"
        );
        assert!(
            script[4].inner_wiring.is_some(),
            "ScriptF wires the garage-exterior-wall material node"
        );
        assert!(
            script[5].inner_wiring.is_some(),
            "ScriptF wires the foundation-exterior-wall material node"
        );

        // Every assigned column is unique and inside the assembled input
        // width `n_ext + ext + int`.
        let n_ext = 1usize;
        let width = n_ext + script_ext + script_int;
        let mut cols = Vec::new();
        for sb in &script {
            if let Some(ref ow) = sb.outer_wiring {
                cols.push(ow.b_col);
            }
            if let Some(ref iw) = sb.inner_wiring {
                cols.push(iw.b_col);
            }
        }
        let unique: std::collections::HashSet<usize> = cols.iter().copied().collect();
        assert_eq!(
            unique.len(),
            cols.len(),
            "every ScriptF surface column must be distinct, got {cols:?}"
        );
        assert!(
            cols.iter().all(|&col| col >= n_ext && col < width),
            "every column lies in the surface-input range [{n_ext}, {width}), got {cols:?}"
        );
        // The interior columns begin after every exterior column, so an
        // inter-zone exterior column can never overlap a material-node
        // column.
        for sb in &script {
            if let Some(ref iw) = sb.inner_wiring {
                assert!(
                    iw.b_col >= n_ext + script_ext,
                    "interior columns start after all exterior columns"
                );
            }
        }
    }

    /// A radiant barrier on the attic side of an inter-zone attic floor
    /// reaches the ScriptF exterior face with OCHRE's 0.05 emissivity
    /// (Envelope.py:220-228), while the conditioned-side face keeps the
    /// opaque 0.90. The two faces of one boundary carry different
    /// emissivities, so the barrier applies to the attic side only.
    #[test]
    fn scriptf_registers_the_radiant_barrier_attic_face_with_the_barrier_emissivity() {
        use hares_envelope::EMISSIVITY_RADIANT_BARRIER;
        use hares_input::hpxml::MaterialLayer;

        let material = || MaterialLayer {
            thickness_m: 0.1,
            conductivity_w_m_k: 0.04,
            density_kg_m3: 30.0,
            specific_heat_j_kg_k: 1000.0,
        };
        let boundary = |id: &str,
                        boundary_type: BoundaryType,
                        area_m2: f64,
                        interior: ZoneType,
                        exterior: ZoneType,
                        has_radiant_barrier: bool| {
            Boundary {
                exterior_override: None,
                id: id.to_string(),
                boundary_type,
                area_m2,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: legacy_zone_ref(&interior),
                exterior: legacy_zone_ref(&exterior),
                material_layers: vec![material()],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                tilt_deg: Some(0.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }
        };

        let mut building = building_with_zones(vec![
            zone_of_type(ZoneType::Conditioned),
            zone_of_type(ZoneType::Attic),
        ]);
        building.boundaries = vec![
            boundary(
                "attic-floor",
                BoundaryType::Floor,
                80.0,
                ZoneType::Conditioned,
                ZoneType::Attic,
                true,
            ),
            boundary(
                "attic-roof",
                BoundaryType::Roof,
                100.0,
                ZoneType::Attic,
                ZoneType::Outdoor,
                false,
            ),
            boundary(
                "living-wall",
                BoundaryType::Wall,
                50.0,
                ZoneType::Conditioned,
                ZoneType::Outdoor,
                false,
            ),
        ];

        let env = env_with_zone_temps(&[21.0, 5.0]);
        let sim_config = hourly_sim_config();
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };
        let mut warnings = crate::dwelling::WarningLog::new();
        let mut bundle = super::build_default_solvers(
            &env,
            &sim_config,
            super::SolverInputs {
                building: &building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::ScriptF,
            },
            &mut warnings,
        )
        .expect("the radiant-barrier attic dwelling assembles in ScriptF mode");

        let cfg = bundle.thermal.config();
        let attic = cfg
            .interior_lwr_zones
            .iter()
            .find(|zone| zone.zone_id != cfg.indoor_zone_id)
            .expect("the attic zone joins the ScriptF radiosity");
        let floor_face = attic
            .surfaces
            .iter()
            .find(|surface| (surface.area_m2 - 80.0).abs() < 1e-9)
            .expect("the attic floor's exterior face is registered in the attic zone");
        assert!(
            (floor_face.emissivity - EMISSIVITY_RADIANT_BARRIER).abs() < 1e-12,
            "the radiant-barrier attic face must use {} on its exterior star edge, got {}",
            EMISSIVITY_RADIANT_BARRIER,
            floor_face.emissivity
        );
        assert!(
            (floor_face.solar_absorptance - hares_envelope::SOLAR_ABSORPTANCE_RADIANT_BARRIER)
                .abs()
                < 1e-12,
            "the radiant-barrier attic face keeps the barrier's low solar absorptance, got {}",
            floor_face.solar_absorptance
        );

        // The conditioned-side face of the same boundary keeps the opaque
        // 0.90: the barrier applies to the attic side alone.
        let conditioned = cfg
            .interior_lwr_zones
            .iter()
            .find(|zone| zone.zone_id == cfg.indoor_zone_id)
            .expect("the conditioned zone joins the ScriptF radiosity");
        let conditioned_face = conditioned
            .surfaces
            .iter()
            .find(|surface| (surface.area_m2 - 80.0).abs() < 1e-9)
            .expect("the conditioned-side face is registered in the conditioned zone");
        assert!(
            (conditioned_face.emissivity - hares_envelope::EMISSIVITY_DEFAULT).abs() < 1e-12,
            "the conditioned-side face keeps the opaque emissivity, got {}",
            conditioned_face.emissivity
        );

        // The unconditioned attic roof carries `inner_wiring` for the LWR
        // radiosity, but it must stay out of the conditioned diagnostics and
        // the StarMesh interior convection projection. Only the two conditioned
        // boundaries qualify, and ScriptF carries no Schur maps at all.
        assert_eq!(
            cfg.boundary_diagnostics.len(),
            2,
            "only the two conditioned boundaries emit diagnostics, got {:?}",
            cfg.boundary_diagnostics
        );
        assert!(
            cfg.interior_convection_surfaces.is_empty(),
            "ScriptF carries no Schur-wired interior convection surfaces"
        );

        // With no windows and zero equipment gains, the two dedicated
        // inter-zone columns receive input only from interior LWR. Check the
        // actual prepared inputs as well as the registered face metadata.
        let conditioned_input = conditioned_face.input_index;
        let attic_input = floor_face.input_index;
        bundle
            .thermal
            .prepare_inputs(&hares_types::PortSlots::default(), &env)
            .expect("the zero-port ScriptF inputs prepare");
        let inputs = bundle.thermal.last_u_debug();
        assert!(
            inputs[conditioned_input].abs() > 0.0,
            "the conditioned face must receive interior LWR input"
        );
        assert!(
            inputs[attic_input].abs() > 0.0,
            "the attic-facing exterior face must receive interior LWR input"
        );
    }

    /// A Floor boundary whose exterior zone is the attic is the conditioned
    /// zone's CEILING: its interior face points down, and the beam model
    /// (`beam_cosine_factor`: "ceilings never receive direct beam") must
    /// never light it. The tilt handed to the interior solar distribution
    /// must therefore present it as a ceiling (0° in this convention), not
    /// as the 180° floor the type-based default assigns to every
    /// `BoundaryType::Floor`. The repository's own gate fixture
    /// (`data/examples/BEopt_example.xml`, `Floor1`) is exactly this shape:
    /// ExteriorAdjacentTo "attic - vented", `FloorOrCeiling` = ceiling, no
    /// tilt element — so the default fires there, and the zone's largest
    /// interior surface (~111 m²) sun-shares as a floor.
    ///
    /// The category arm three lines below the tilt default already
    /// discriminates this exact case (`is_attic_floor` → `Roof`); the tilt
    /// default must not undo that discrimination for the beam geometry.
    #[test]
    fn attic_floor_boundary_tilt_presents_ceiling_to_beam_distribution() {
        use chrono::TimeZone;
        use hares_envelope::{
            BoundaryDiagnostic, BoundaryInput, EnvelopeDiagnostics, ExteriorTarget, NodeId, RCPath,
        };
        use hares_input::hpxml::building::FloorOrCeiling;
        use hares_input::hpxml::{Boundary, BoundaryType, Building, Site, Zone};
        use hares_types::{EnvironmentState, GridState, ZoneState};
        use std::collections::HashMap;

        use super::{RCContext, WeatherAverages, build_solver_boundaries};

        let building = Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![
                Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: None,
                    volume_m3: None,
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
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
                Zone {
                    key: hares_types::ZoneKey::from("attic"),
                    kind: hares_types::SpaceKind::Attic,
                    conditioning: hares_types::Conditioning::Unconditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: None,
                    volume_m3: None,
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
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
            ],
            // Floor1 of BEopt_example.xml: Floor type, interior = living
            // space, exterior = vented attic, FloorOrCeiling = ceiling, no
            // tilt element, 1200 ft².
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Floor1".to_string(),
                boundary_type: BoundaryType::Floor,
                area_m2: 111.45,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::modelled("attic"),
                material_layers: vec![],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: Some(FloorOrCeiling::Ceiling),
                tilt_deg: None,
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        // Production resolves an attic exterior zone to ExteriorTarget::Zone
        // (conversions::resolve_exterior); the attic is zone index 1.
        let boundary_inputs = vec![BoundaryInput {
            area_m2: 111.45,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Zone(1),
            material_layers: vec![],
            precomputed_rc: vec![],
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 1.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];

        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<NodeId, usize> = HashMap::new();

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Zone(1),
                area_m2: 111.45,
                r_film_int_m2_k_w: 0.12,
                r_film_ext_m2_k_w: 0.03,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.9,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0, 1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 2,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![
                ZoneState {
                    id: ZoneId(1),
                    temperature_c: 20.0,
                    humidity_ratio: 0.01,
                    volume_m3: 250.0,
                },
                ZoneState {
                    id: ZoneId(2),
                    temperature_c: 30.0,
                    humidity_ratio: 0.01,
                    volume_m3: 100.0,
                },
            ],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: hares_types::PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, _ext_cols, _int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed for the attic-floor boundary");

        assert_eq!(boundaries.len(), 1);
        // The attic floor's interior face is the conditioned zone's ceiling;
        // in the HARES tilt convention a ceiling presents tilt 0 (the beam
        // cosine factor is identically zero for it — "ceilings never receive
        // direct beam"). tilt 180 would make the zone's largest interior
        // surface sun-lit as a floor.
        assert!(
            (boundaries[0].tilt_deg - 0.0).abs() < 1e-9,
            "attic-floor boundary (Floor type, exterior Attic, \
             FloorOrCeiling=ceiling) must present tilt 0 (ceiling) to the \
             beam distribution — its interior face points down and can never \
             receive direct beam — got tilt {} (floor): the conditioned \
             zone's ceiling is sun-lit as a floor",
            boundaries[0].tilt_deg
        );
    }

    /// A high-U window uses the linear Step 1 interior-film branch in the
    /// longwave coupling emitted into the thermal solver configuration.
    #[test]
    fn high_u_window_longwave_split_uses_linear_film_branch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("high-u-window.toml");
        std::fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[[windows]]
id = "Win1"
area_m2 = 4.0
azimuth_deg = 180
u_factor_w_m2_k = 6.5
shgc = 0.6

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let dwelling = crate::dwelling::Dwelling::from_toml_config(&toml_path)
            .expect("U=6.5 is inside the Step 1 domain");
        let window_surface = dwelling
            .thermal_solver()
            .config()
            .interior_solar_zones
            .iter()
            .flat_map(|zone| &zone.surfaces)
            .find(|surface| {
                surface.solar_absorptance == 0.0 && (surface.area_m2 - 4.0).abs() < 1e-12
            })
            .expect("the window must have an interior longwave coupling");

        let u_factor = 6.5_f64;
        let linear_film_r = 1.0 / (1.788041 * u_factor - 2.886625);
        let expected_rad_frac = linear_film_r * u_factor;
        assert!(
            (window_surface.radiation_frac - expected_rad_frac).abs() < 1e-12,
            "the emitted window split must use the linear film: got {}, expected {expected_rad_frac}",
            window_surface.radiation_frac
        );
    }

    /// Skylight solar data comes from `building.skylights`, not from a
    /// same-ID record in `building.windows`. The colliding window has different
    /// optics, so an ID-only scan across both collections fails the assertions
    /// below instead of silently attributing the wrong solar gain.
    #[test]
    fn skylight_window_solar_populated_in_solver_boundaries() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};
        use chrono::TimeZone;
        use hares_envelope::{
            BoundaryCategory, BoundaryDiagnostic, EnvelopeDiagnostics, ExteriorTarget,
        };
        use hares_input::hpxml::{Boundary, BoundaryType, Site};
        use hares_types::{EnvironmentState, GridState, PriceSignal, ZoneId, ZoneState};
        use std::collections::HashMap;

        let skylight_id = "SK1";

        let mut building = hares_input::Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: None,
                volume_m3: None,
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: skylight_id.to_string(),
                boundary_type: BoundaryType::Skylight,
                area_m2: 2.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
                tilt_deg: Some(0.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![],
            skylights: vec![Window {
                id: skylight_id.to_string(),
                area_m2: 2.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(2.0),
                shgc: Some(0.5),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        building.windows.push(Window {
            area_m2: 99.0,
            u_factor_w_m2_k: Some(6.0),
            shgc: Some(0.9),
            ..building.skylights[0].clone()
        });

        let (r_glass, r_film_int, r_film_ext) =
            hares_physics::solar::window_u_factor_decomposition(2.0)
                .expect("U=2.0 is a valid window U-factor");

        let boundary_inputs = crate::dwelling::building_to_boundary_inputs(
            &building,
            1,
            &hares_input::DefaultsStore::empty(),
            2.0,
            10.0,
            10.0,
        )
        .expect("the real boundary conversion resolves the skylight");
        assert_eq!(
            boundary_inputs[0].fallback_r_m2_k_w.to_bits(),
            r_glass.to_bits(),
            "the boundary conversion must use the skylight's U-factor, not the same-ID window's"
        );

        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<hares_envelope::NodeId, usize> = HashMap::new();

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 2.0,
                r_film_int_m2_k_w: r_film_int,
                r_film_ext_m2_k_w: r_film_ext,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: hares_envelope::RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.84,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, _ext_cols, _int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed for skylight fenestration");

        assert_eq!(
            boundaries.len(),
            1,
            "building has one boundary (the skylight)"
        );
        let sb = &boundaries[0];

        assert_eq!(
            sb.boundary_category,
            Some(BoundaryCategory::Window),
            "skylight must map to BoundaryCategory::Window"
        );
        assert!(
            (sb.tilt_deg - 0.0).abs() < 1e-9,
            "skylight tilt must default to 0° (horizontal); got {}",
            sb.tilt_deg
        );
        assert!(
            (sb.azimuth_deg - 180.0).abs() < 1e-9,
            "skylight azimuth must be 180°; got {}",
            sb.azimuth_deg
        );

        let ws = sb.window_solar.as_ref().expect(
            "skylight window_solar must be Some — the fenestration was found in \
             building.skylights and had valid U-factor/SHGC",
        );

        assert!(
            (ws.base_shgc - 0.5).abs() < 1e-9,
            "skylight base_shgc must be 0.5; got {}",
            ws.base_shgc
        );
        assert!(
            (ws.u_factor_w_m2_k - 2.0).abs() < 1e-9,
            "skylight u_factor_w_m2_k must be 2.0; got {}",
            ws.u_factor_w_m2_k
        );
        assert!(
            (ws.window_area_m2 - 2.0).abs() < 1e-9,
            "skylight window_area_m2 must be 2.0; got {}",
            ws.window_area_m2
        );
        assert!(
            ws.shgc_summer > 0.0,
            "summer SHGC must be > 0 for non-zero solar gain; got {}",
            ws.shgc_summer
        );
        assert!(
            ws.shgc_winter > 0.0,
            "winter SHGC must be > 0 for non-zero solar gain; got {}",
            ws.shgc_winter
        );
        assert!(
            ws.transmittance_summer > 0.0,
            "summer transmittance must be > 0; got {}",
            ws.transmittance_summer
        );
        assert!(
            ws.transmittance_winter > 0.0,
            "winter transmittance must be > 0; got {}",
            ws.transmittance_winter
        );
        assert!(
            ws.radiation_frac >= 0.0,
            "radiation_frac must be >= 0; got {}",
            ws.radiation_frac
        );
    }

    /// Verify that `build_solver_boundaries` passes the E+ Step 1 polynomial
    /// r_glass (stored as `fallback_r_m2_k_w` on the boundary input) through to
    /// `calculate_window_parameters` rather than recomputing it independently.
    ///
    /// This is a regression test: if the independent recomputation path is ever
    /// re-introduced and the stored r_glass differs from the recomputed value,
    /// the `shgc_summer` and `shgc_winter` parameters would still use
    /// `calculate_window_parameters`, but with a different r_glass — and this
    /// test would catch the divergence through mismatched transmittance values.
    #[test]
    fn window_solar_uses_boundary_r_glass_not_recomputed() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};
        use chrono::TimeZone;
        use hares_envelope::{
            BoundaryDiagnostic, BoundaryInput, EnvelopeDiagnostics, ExteriorTarget,
        };
        use hares_input::hpxml::{Boundary, BoundaryType, Site};
        use hares_types::{EnvironmentState, GridState, PriceSignal, ZoneId, ZoneState};
        use std::collections::HashMap;

        let window_id = "W1";

        // U-factor 1.8 W/(m²·K), SHGC 0.40 — typical double-pane low-e.
        let u_factor = 1.8;
        let shgc = 0.40;

        let building = hares_input::Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: None,
                volume_m3: None,
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: window_id.to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
            }],
            windows: vec![Window {
                id: window_id.to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(u_factor),
                shgc: Some(shgc),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        // r_glass and film resistances from the E+ Step 1 polynomial for U=1.8.
        // These are the exact values computed by window_u_factor_decomposition,
        // ensuring the invariant check (E+ vs recomputed) passes with zero diff.
        let (r_glass, r_film_int, r_film_ext) =
            hares_physics::solar::window_u_factor_decomposition(u_factor)
                .expect("U=1.8 is a valid window U-factor");

        let boundary_inputs = vec![BoundaryInput {
            area_m2: 4.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![],
            precomputed_rc: vec![],
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: r_glass,
            r_film_interior_m2_k_w: r_film_int,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: None,
            interior_emissivity: 0.84,
            exterior_emissivity: 0.84,
            ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];

        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<hares_envelope::NodeId, usize> = HashMap::new();

        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 4.0,
                r_film_int_m2_k_w: r_film_int,
                r_film_ext_m2_k_w: r_film_ext,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: hares_envelope::RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.84,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, _ext_cols, _int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed");

        assert_eq!(boundaries.len(), 1);
        let sb = &boundaries[0];
        let ws = sb.window_solar.as_ref().expect("window_solar must be Some");

        // Verify that the solver builder used the boundary's stored r_glass
        // by computing the expected transmittance and radiation_frac directly
        // from calculate_window_parameters with the same r_glass value.
        let (expected_transmittance, expected_radiation_frac) =
            hares_physics::solar::calculate_window_parameters(
                shgc * 1.0 * 1.0, // shgc * interior_shading_fraction * exterior_shading_summer
                u_factor,
                r_glass,
            );
        assert!(
            (ws.transmittance_summer - expected_transmittance).abs() < 1e-12,
            "transmittance_summer must match calculate_window_parameters(shgc, u={u_factor}, r_glass={r_glass:.6}): \
             got {:.12}, expected {:.12}",
            ws.transmittance_summer,
            expected_transmittance,
        );
        assert!(
            (ws.radiation_frac - expected_radiation_frac).abs() < 1e-12,
            "radiation_frac must match calculate_window_parameters(shgc, u={u_factor}, r_glass={r_glass:.6}): \
             got {:.12}, expected {:.12}",
            ws.radiation_frac,
            expected_radiation_frac,
        );

        // The recomputed r_glass (1/U - r_film_int - r_film_ext) must equal r_glass
        // to within 1e-12 for E+ polynomial consistency — if it doesn't, the
        // invariant check in build_solver_boundaries would catch it.
        let r_total = 1.0 / u_factor;
        let r_glass_recomputed = (r_total - r_film_int - r_film_ext).max(0.0);
        assert!(
            (r_glass - r_glass_recomputed).abs() < 1e-12,
            "boundary input r_glass must match recomputed r_glass at standard conditions: \
             stored={r_glass:.12}, recomputed={r_glass_recomputed:.12}"
        );
    }

    /// Integration test: exercises the full window boundary construction →
    /// build_solver_boundaries pipeline and verifies that the `r_glass` value
    /// in RC network matches the one used for SHGC decomposition at NFRC
    /// conditions (wind=2 m/s, moderate ΔT).
    ///
    /// This is the acceptance-criterion test from the ticket's `## Tests`
    /// section. It chains `building_to_boundary_inputs` → `build_solver_boundaries`
    /// rather than constructing `BoundaryInput` by hand, so the real pipeline
    /// (including the E+ polynomial override in `conversions.rs`) is exercised.
    ///
    /// At NFRC conditions, the E+ polynomial and TARP/DOE-2 film resistances
    /// are consistent, so the invariant check passes.
    #[test]
    fn window_pipeline_uses_stored_r_glass_at_nfrc_conditions() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};
        use chrono::TimeZone;
        use hares_envelope::ExteriorTarget;
        use hares_envelope::{BoundaryDiagnostic, EnvelopeDiagnostics};
        use hares_input::hpxml::{Boundary, BoundaryType, Site, Window, Zone};
        use hares_types::{EnvironmentState, GridState, PriceSignal, ZoneId, ZoneState};
        use std::collections::HashMap;

        let defaults_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python/hares/defaults");
        let store = hares_input::DefaultsStore::load(&defaults_path)
            .expect("DefaultsStore must be loadable from project defaults/ directory");

        let u_factor = 1.8;
        let shgc = 0.40;
        let window_id = "W_NFRC";

        let building = hares_input::Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: window_id.to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
            }],
            windows: vec![Window {
                id: window_id.to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(u_factor),
                shgc: Some(shgc),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        // NFRC conditions: moderate wind (2 m/s), moderate ΔT.
        let boundary_inputs =
            crate::dwelling::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
                .expect("building_to_boundary_inputs should succeed");

        assert_eq!(boundary_inputs.len(), 1, "expected 1 boundary input");

        // Fetch E+ polynomial values for comparison.
        let (expected_r_glass, expected_r_int, expected_r_ext) =
            hares_physics::solar::window_u_factor_decomposition(u_factor).expect("valid U-factor");

        // The boundary input carries the Step-1 glass and interior film and the
        // site combined exterior film.
        let bi = &boundary_inputs[0];
        assert!(
            (bi.fallback_r_m2_k_w - expected_r_glass).abs() < 1e-5,
            "fallback_r must be E+ r_glass {expected_r_glass:.6}, got {:.6}",
            bi.fallback_r_m2_k_w
        );
        assert!(
            (bi.r_film_interior_m2_k_w - expected_r_int).abs() < 1e-5,
            "r_film_int must be E+ polynomial value"
        );
        assert!(
            (bi.r_film_exterior_m2_k_w - expected_r_ext).abs() > 1e-4,
            "r_film_ext must follow the site combined film, not the NFRC rating"
        );

        // Minimal RC context — fenestration boundaries do not need layer info.
        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<hares_envelope::NodeId, usize> = HashMap::new();
        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 4.0,
                r_film_int_m2_k_w: expected_r_int,
                r_film_ext_m2_k_w: expected_r_ext,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: hares_envelope::RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.84,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, _ext_cols, _int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed");

        assert_eq!(boundaries.len(), 1);
        let sb = &boundaries[0];
        let ws = sb.window_solar.as_ref().expect("window_solar must be Some");

        assert!(
            (sb.r_film_exterior_m2_k_w - expected_r_ext).abs() > 1e-4,
            "outdoor window exterior film must differ from the NFRC Step-1 rating value"
        );
        assert_eq!(
            sb.r_film_exterior_m2_k_w.to_bits(),
            bi.r_film_exterior_m2_k_w.to_bits(),
            "the solver carries the converted site combined window exterior film"
        );

        // Verify that the solver builder used the boundary's stored r_glass
        // by comparing transmittance against calculate_window_parameters
        // with the same r_glass value.
        let (expected_transmittance, expected_radiation_frac) =
            hares_physics::solar::calculate_window_parameters(
                shgc * 1.0 * 1.0,
                u_factor,
                expected_r_glass,
            );
        assert!(
            (ws.transmittance_summer - expected_transmittance).abs() < 1e-12,
            "transmittance_summer must match calculate_window_parameters with stored r_glass"
        );
        assert!(
            (ws.radiation_frac - expected_radiation_frac).abs() < 1e-12,
            "radiation_frac must match calculate_window_parameters with stored r_glass"
        );
    }

    /// Integration test at non-NFRC conditions (extreme ΔT, high wind=15 m/s).
    ///
    /// Verifies that the boundary input carries E+ polynomial film resistances
    /// (not TARP) even when weather conditions would produce very different
    /// TARP values. At 15 m/s wind, TARP exterior film R is ≈0.01–0.02 m²·K/W
    /// while the E+ polynomial is ≈0.034 m²·K/W. The invariant check in
    /// build_solver_boundaries compares the stored r_glass against the stored
    /// film resistances (which are E+ polynomial values for fenestration), so
    /// the check passes — the pipeline correctly uses the single source of
    /// truth for both the RC network and SHGC decomposition.
    ///
    /// If a future refactor routes TARP film_resistances() output into the
    /// fenestration boundary film fields instead of the E+ polynomial values,
    /// the invariant check will fire because 1/U − r_film_int(TARP) −
    /// r_film_ext(TARP) ≠ r_glass(E+).
    #[test]
    fn window_pipeline_uses_stored_r_glass_at_high_wind() {
        use super::{RCContext, WeatherAverages, build_solver_boundaries};
        use chrono::TimeZone;
        use hares_envelope::ExteriorTarget;
        use hares_envelope::{BoundaryDiagnostic, EnvelopeDiagnostics};
        use hares_input::hpxml::{Boundary, BoundaryType, Site, Window, Zone};
        use hares_types::{EnvironmentState, GridState, PriceSignal, ZoneId, ZoneState};
        use std::collections::HashMap;

        let defaults_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python/hares/defaults");
        let store = hares_input::DefaultsStore::load(&defaults_path)
            .expect("DefaultsStore must be loadable from project defaults/ directory");

        let u_factor = 1.8;
        let shgc = 0.40;
        let window_id = "W_HIGHWIND";

        let building = hares_input::Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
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
            }],
            boundaries: vec![Boundary {
                exterior_override: None,
                id: window_id.to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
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
            }],
            windows: vec![Window {
                id: window_id.to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(u_factor),
                shgc: Some(shgc),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml: hares_input::hpxml::building::XmlNode {
                name: String::new(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        // High wind (15 m/s) — boundary_input still carries E+ polynomial values.
        let boundary_inputs =
            crate::dwelling::building_to_boundary_inputs(&building, 1, &store, 15.0, 35.0, 10.0)
                .expect("building_to_boundary_inputs should succeed");

        assert_eq!(boundary_inputs.len(), 1);

        let (expected_r_glass, expected_r_int, expected_r_ext) =
            hares_physics::solar::window_u_factor_decomposition(u_factor).expect("valid U-factor");

        let bi = &boundary_inputs[0];
        assert!(
            (bi.fallback_r_m2_k_w - expected_r_glass).abs() < 1e-5,
            "fallback_r must be E+ r_glass even at high wind"
        );
        assert!(
            (bi.r_film_interior_m2_k_w - expected_r_int).abs() < 1e-5,
            "r_film_int must be E+ polynomial value even at high wind"
        );
        assert!(
            (bi.r_film_exterior_m2_k_w - expected_r_ext).abs() > 1e-4,
            "r_film_ext must follow the high-wind site combined film, not the NFRC rating"
        );
        let low_wind =
            crate::dwelling::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
                .expect("low-wind conversion succeeds");
        assert!(
            bi.r_film_exterior_m2_k_w < low_wind[0].r_film_exterior_m2_k_w,
            "high wind must lower the window combined exterior film"
        );

        let layer_info: HashMap<usize, hares_envelope::SurfaceLayerInfo> = HashMap::new();
        let node_index: HashMap<hares_envelope::NodeId, usize> = HashMap::new();
        let envelope_diagnostics = EnvelopeDiagnostics {
            boundaries: vec![BoundaryDiagnostic {
                boundary_idx: 0,
                ua_w_per_k: 0.0,
                r_total_m2_k_w: 0.0,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: 0,
                exterior_target: ExteriorTarget::Outdoor,
                area_m2: 4.0,
                r_film_int_m2_k_w: expected_r_int,
                r_film_ext_m2_k_w: expected_r_ext,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: hares_envelope::RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: 0.84,
                ground_driver: hares_envelope::GroundDriver::legacy_kusuda(0.0),
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            }],
            zone_capacitances_j_k: vec![1000.0],
            total_ua_w_per_k: 0.0,
            #[cfg(feature = "observe")]
            default_r_fallback_count: 0,
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        };

        let rc = RCContext {
            layer_info: &layer_info,
            node_index: &node_index,
            envelope_diagnostics: &envelope_diagnostics,
            n_zones: 1,
            n_ext: 1,
        };

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 20.0,
                humidity_ratio: 0.01,
                volume_m3: 250.0,
            }],
            weather: Default::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: chrono::Duration::minutes(1),
            price_signal: PriceSignal {
                electricity_price: None,
                export_price: None,
                ghg_intensity: None,
            },
            electrical: Default::default(),
        };

        // High wind: the invariant check compares stored r_glass against
        // r_glass recomputed from stored film values (which are E+ polynomial
        // values for fenestration).  Both agree → the check passes.
        let weather_avgs = WeatherAverages {
            avg_wind_m_s: 15.0,
            avg_ambient_c: 35.0,
            avg_ground_c: 10.0,
            wsf: None,
        };

        let (boundaries, _ext_cols, _int_cols) = build_solver_boundaries(
            &building,
            &boundary_inputs,
            &test_exterior_conditions(&building),
            &rc,
            &env,
            &weather_avgs,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
        .expect("build_solver_boundaries should succeed at high wind");

        assert_eq!(boundaries.len(), 1);
        let sb = &boundaries[0];
        let ws = sb.window_solar.as_ref().expect("window_solar must be Some");
        assert!(
            (sb.r_film_exterior_m2_k_w - expected_r_ext).abs() > 1e-4,
            "at high wind the outdoor window film must differ from the NFRC rating"
        );
        assert_eq!(
            sb.r_film_exterior_m2_k_w.to_bits(),
            bi.r_film_exterior_m2_k_w.to_bits(),
            "the solver carries the converted high-wind window exterior film"
        );

        // Verify that the solver builder used the boundary's stored r_glass
        // even at high wind conditions.
        let (expected_transmittance, expected_radiation_frac) =
            hares_physics::solar::calculate_window_parameters(
                shgc * 1.0 * 1.0,
                u_factor,
                expected_r_glass,
            );
        assert!(
            (ws.transmittance_summer - expected_transmittance).abs() < 1e-12,
            "at high wind, transmittance_summer must match calculate_window_parameters with stored r_glass"
        );
        assert!(
            (ws.radiation_frac - expected_radiation_frac).abs() < 1e-12,
            "at high wind, radiation_frac must match calculate_window_parameters with stored r_glass"
        );
    }

    #[test]
    fn conflicting_port_fluid_types_are_a_construction_error() {
        use hares_envelope::fluid_solver::{FluidSolver, FluidSolverConfig};
        use hares_types::{FluidType, LoopId, PortDeclaration};

        // Two fluid ports on loop_id=1 declaring different fluid types, as
        // two pieces of equipment wired to the same loop would.
        let declarations = vec![
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::fluid(LoopId(1), FluidType::Glycol),
        ];
        let loops = hares_types::ports::fluid_loop_declarations(&declarations);
        assert_eq!(
            loops.len(),
            2,
            "both (loop_id=1, Water) and (loop_id=1, Glycol) should be collected"
        );

        // Passing both conflicting pairs to the fluid solver constructor
        // must produce a hard error.
        let result = FluidSolver::new(FluidSolverConfig::default(), &loops);
        assert!(
            result.is_err(),
            "FluidSolver::new must reject same-loop-id with different fluid types"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("conflicting fluid types"),
            "error must mention conflicting fluid types, got: {err_msg}"
        );
    }

    fn duct_system(
        id: &str,
        duct_type: DuctType,
        location: DuctLocation,
        leakage_fraction: f64,
    ) -> DuctSystem {
        DuctSystem {
            id: id.to_string(),
            leakage_fraction: Some(leakage_fraction),
            leakage_cfm25: None,
            insulation_r_value_m2_k_w: None,
            effective_r_value_m2_k_w: None,
            surface_area_m2: None,
            location,
            duct_type,
        }
    }

    /// Builds the dwelling's solvers for `building` against an environment
    /// with one zone per building zone at `temps_c`, and returns the thermal
    /// solver's assembled config.
    fn build_thermal_config(
        building: &hares_input::Building,
        temps_c: &[f64],
    ) -> hares_envelope::ThermalSolverConfig {
        let env = env_with_zone_temps(temps_c);
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 12.0,
            wsf: None,
        };
        let mut warnings = crate::dwelling::WarningLog::new();
        let bundle = super::build_default_solvers(
            &env,
            &hourly_sim_config(),
            super::SolverInputs {
                building,
                defaults: &hares_input::DefaultsStore::empty(),
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
            },
            &mut warnings,
        )
        .unwrap_or_else(|err| panic!("the dwelling's solvers assemble: {err}"));
        bundle.thermal.config().clone()
    }

    /// A programmatic `Building` with unconditioned ducts and an HVAC capacity
    /// no longer populates the standalone dynamic duct-leakage fields: HPXML
    /// duct leakage is owned solely by the ASHRAE 152 DSE path.
    #[test]
    fn programmatic_unconditioned_duct_leakage_stays_out_of_dynamic_infiltration() {
        for duct_type in [DuctType::Supply, DuctType::Return, DuctType::Unknown] {
            let mut building = building_with_zones(vec![
                zone_of_type(ZoneType::Conditioned),
                Zone {
                    duct_systems: vec![
                        duct_system(
                            "DuctsInside",
                            duct_type,
                            DuctLocation::InsideConditionedSpace,
                            0.3,
                        ),
                        duct_system(
                            "DuctsOutside",
                            duct_type,
                            DuctLocation::OutsideConditionedSpace,
                            0.2,
                        ),
                    ],
                    ..zone_of_type(ZoneType::Attic)
                },
            ]);
            building.hvac_capacity_w = Some(36_000.0);

            let config = build_thermal_config(&building, &[21.0, 35.0]);
            assert_eq!(
                config.supply_duct_leakage_m3_s, 0.0,
                "{duct_type:?}: HPXML ducts must not reach the standalone supply field"
            );
            assert_eq!(
                config.return_duct_leakage_m3_s, 0.0,
                "{duct_type:?}: HPXML ducts must not reach the standalone return field"
            );
        }
    }

    /// The sample's leakage XML with the two CFM25 measurements rewritten as
    /// explicit Percent fractions (supply, return) and the ducts' location
    /// replaced by `duct_location`.
    fn unconditioned_basement_building(
        leakage_supply: &str,
        leakage_return: &str,
        duct_location: &str,
    ) -> hares_input::Building {
        let xml = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../vendors/OCHRE/test/OS-HPXML Sample Files/\
             base-foundation-unconditioned-basement.xml",
        ))
        .expect("the unconditioned-basement sample reads");
        let xml = xml
            .replace("<Units>CFM25</Units>", "<Units>Percent</Units>")
            .replace(
                "<Value>75.0</Value>",
                &format!("<Value>{leakage_supply}</Value>"),
            )
            .replace(
                "<Value>25.0</Value>",
                &format!("<Value>{leakage_return}</Value>"),
            )
            .replace(
                "<DuctLocation>basement - unconditioned</DuctLocation>",
                &format!("<DuctLocation>{duct_location}</DuctLocation>"),
            );
        hares_input::hpxml::parse_hpxml_str(&xml)
            .unwrap_or_else(|err| panic!("the edited sample parses: {err}"))
    }

    /// Through the real HPXML parse and dwelling composition, the
    /// unconditioned-basement sample's fractional duct leakage is owned solely
    /// by the ASHRAE 152 DSE path: the thermal solver's standalone dynamic
    /// duct-leakage fields stay at zero.
    #[test]
    fn unconditioned_basement_duct_leakage_stays_out_of_dynamic_infiltration() {
        let building = unconditioned_basement_building("0.30", "0.20", "basement - unconditioned");
        // The parser sorts zones conditioned, attic, foundation.
        let config = build_thermal_config(&building, &[21.0, 35.0, 15.0]);
        assert_eq!(
            config.supply_duct_leakage_m3_s, 0.0,
            "HPXML supply duct leakage must not reach the standalone field"
        );
        assert_eq!(
            config.return_duct_leakage_m3_s, 0.0,
            "HPXML return duct leakage must not reach the standalone field"
        );
    }

    /// The same dwelling with the ducts moved into conditioned space, via
    /// either HPXML label that maps there, adds no leakage infiltration on
    /// either side.
    #[test]
    fn ducts_in_conditioned_locations_add_no_leakage_infiltration() {
        for location in ["living space", "basement - conditioned"] {
            let building = unconditioned_basement_building("0.30", "0.20", location);
            let config = build_thermal_config(&building, &[21.0, 35.0, 15.0]);
            assert_eq!(
                config.supply_duct_leakage_m3_s, 0.0,
                "{location}: supply leakage must be zero"
            );
            assert_eq!(
                config.return_duct_leakage_m3_s, 0.0,
                "{location}: return leakage must be zero"
            );
        }
    }

    fn test_material_layer(
        thickness_m: f64,
        conductivity_w_m_k: f64,
        density_kg_m3: f64,
        specific_heat_j_kg_k: f64,
    ) -> hares_input::hpxml::MaterialLayer {
        hares_input::hpxml::MaterialLayer {
            thickness_m,
            conductivity_w_m_k,
            density_kg_m3,
            specific_heat_j_kg_k,
        }
    }

    fn test_indoor_zone(
        key: &str,
        conditioning: hares_types::Conditioning,
        floor_area_m2: f64,
        volume_m3: f64,
    ) -> Zone {
        Zone {
            key: hares_types::ZoneKey::from(key),
            kind: hares_types::SpaceKind::Indoor,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(floor_area_m2),
            volume_m3: Some(volume_m3),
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

    fn test_boundary(
        id: &str,
        boundary_type: BoundaryType,
        area_m2: f64,
        interior: hares_types::ZoneRef,
        exterior: hares_types::ZoneRef,
    ) -> Boundary {
        Boundary {
            id: id.to_string(),
            boundary_type,
            area_m2,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior,
            exterior,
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

    fn test_window(id: &str, attached_wall: &str) -> Window {
        Window {
            id: id.to_string(),
            area_m2: 3.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(1.8),
            shgc: Some(0.4),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: Some(attached_wall.to_string()),
            height: None,
            overhang: None,
        }
    }

    fn symmetric_partition_layers() -> Vec<hares_input::hpxml::MaterialLayer> {
        vec![
            test_material_layer(0.0127, 0.16, 801.0, 840.0),
            test_material_layer(0.0889, 0.39, 83.0, 1200.0),
            test_material_layer(0.0127, 0.16, 801.0, 840.0),
        ]
    }

    /// Two indoor zones joined by one explicit three-layer partition, each
    /// with an identical exterior wall and window. `swap` exchanges the zones'
    /// identities and flips the partition endpoints and orientation; `solar`
    /// adds diffuse irradiance on both windows.
    fn two_zone_partition_fixture(
        first_key: &str,
        first_conditioning: hares_types::Conditioning,
        second_key: &str,
        second_conditioning: hares_types::Conditioning,
        swap: bool,
        solar: bool,
    ) -> (hares_input::Building, hares_types::EnvironmentState) {
        use hares_types::{SpaceKind, ZoneRef};

        let first_zone = test_indoor_zone(first_key, first_conditioning, 50.0, 125.0);
        let second_zone = test_indoor_zone(second_key, second_conditioning, 50.0, 125.0);
        let zones = vec![first_zone, second_zone];

        let wall_layers = vec![test_material_layer(0.1, 0.5, 1000.0, 800.0)];
        let mut wall_a = test_boundary(
            &format!("wall_{first_key}"),
            BoundaryType::Wall,
            20.0,
            ZoneRef::modelled(first_key),
            ZoneRef::Outdoor,
        );
        wall_a.material_layers = wall_layers.clone();
        let mut wall_b = test_boundary(
            &format!("wall_{second_key}"),
            BoundaryType::Wall,
            20.0,
            ZoneRef::modelled(second_key),
            ZoneRef::Outdoor,
        );
        wall_b.material_layers = wall_layers;
        let (interior_key, exterior_key, tilt_deg, azimuth_deg) = if swap {
            (second_key, first_key, 120.0, 210.0)
        } else {
            (first_key, second_key, 60.0, 30.0)
        };
        let mut partition = test_boundary(
            "partition",
            BoundaryType::Wall,
            12.0,
            ZoneRef::modelled(interior_key),
            ZoneRef::modelled(exterior_key),
        );
        partition.tilt_deg = Some(tilt_deg);
        partition.azimuth_deg = Some(azimuth_deg);
        partition.material_layers = symmetric_partition_layers();
        let win_a = test_boundary(
            &format!("win_{first_key}"),
            BoundaryType::Window,
            3.0,
            ZoneRef::modelled(first_key),
            ZoneRef::Outdoor,
        );
        let win_b = test_boundary(
            &format!("win_{second_key}"),
            BoundaryType::Window,
            3.0,
            ZoneRef::modelled(second_key),
            ZoneRef::Outdoor,
        );

        let mut building = building_with_zones(zones);
        building.boundaries = vec![wall_a, wall_b, partition, win_a, win_b];
        building.windows = vec![
            test_window(&format!("win_{first_key}"), &format!("wall_{first_key}")),
            test_window(&format!("win_{second_key}"), &format!("wall_{second_key}")),
        ];
        assert_eq!(
            building
                .zones
                .iter()
                .filter(|z| z.kind == SpaceKind::Indoor)
                .count(),
            2
        );
        assert!(building.is_multi_zone());

        let mut env = env_with_zone_temps(&[20.0, 20.0]);
        env.weather.outdoor_temp_c = 5.0;
        env.weather.sky_temp_c = -5.0;
        env.weather.wind_speed_m_s = 0.0;
        env.weather.ground_temp_c = 10.0;
        if solar {
            env.weather.solar_irradiance = vec![
                hares_types::SurfaceIrradiance {
                    surface_id: 3,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 300.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 1.0,
                },
                hares_types::SurfaceIrradiance {
                    surface_id: 4,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 300.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 1.0,
                },
            ];
            env.weather.ghi_w_m2 = 300.0;
            env.weather.dhi_w_m2 = 300.0;
            env.weather.solar_altitude_deg = 30.0;
            env.weather.solar_azimuth_deg = 180.0;
        }
        (building, env)
    }

    fn build_solvers_for(
        building: &hares_input::Building,
        env: &hares_types::EnvironmentState,
        method: hares_envelope::InteriorLwrMethod,
    ) -> (super::SolverBundle, crate::dwelling::WarningLog) {
        build_solvers_for_profile(
            building,
            env,
            method,
            hares_input::PhysicsProfile::default(),
        )
    }

    fn build_solvers_for_profile(
        building: &hares_input::Building,
        env: &hares_types::EnvironmentState,
        method: hares_envelope::InteriorLwrMethod,
        physics_profile: hares_input::PhysicsProfile,
    ) -> (super::SolverBundle, crate::dwelling::WarningLog) {
        let weather_avgs = super::WeatherAverages {
            avg_wind_m_s: 2.0,
            avg_ambient_c: 10.0,
            avg_ground_c: 10.0,
            wsf: None,
        };
        let defaults = hares_input::DefaultsStore::empty();
        let mut warnings = crate::dwelling::WarningLog::new();
        let mut sim_config = hourly_sim_config();
        sim_config.physics_profile = physics_profile;
        let bundle = super::build_default_solvers(
            env,
            &sim_config,
            super::SolverInputs {
                building,
                defaults: &defaults,
                weather_avgs: &weather_avgs,
                daily_weather_history: &super::DailyWeatherHistory::default(),
                equipment_specs: &[],
                overrides: None,
                natural_ventilation: None,
                site_elevation_m: 0.0,
                envelope_scales: &hares_input::EnvelopeScales::default(),
                schedule_column_index: &std::collections::HashMap::new(),
                interior_lwr_method: method,
            },
            &mut warnings,
        )
        .expect("the multi-zone fixture assembles");
        (bundle, warnings)
    }

    fn zone_id_by_key(
        building: &hares_input::Building,
    ) -> std::collections::HashMap<String, ZoneId> {
        building
            .zones
            .iter()
            .enumerate()
            .map(|(idx, zone)| (zone.key.0.clone(), ZoneId(u16::try_from(idx + 1).unwrap())))
            .collect()
    }

    fn step_with_zone_heat(
        bundle: &mut super::SolverBundle,
        env: &mut hares_types::EnvironmentState,
        zone_id: ZoneId,
        sensible_gain_w: f64,
    ) {
        let mut ports = hares_types::PortSlots {
            thermal: env
                .zones
                .iter()
                .map(|zone| hares_types::ThermalAccumulator::new(zone.id))
                .collect(),
            ..Default::default()
        };
        let acc = ports
            .thermal
            .iter_mut()
            .find(|acc| acc.zone == zone_id)
            .expect("the gaining zone has a thermal port");
        acc.sensible_gain_w = sensible_gain_w;
        bundle
            .thermal
            .prepare_inputs(&ports, env)
            .expect("the step prepares");
        let mut out = hares_types::DomainUpdate::empty(hares_types::THERMAL);
        bundle
            .thermal
            .integrate(&ports, env, &mut out)
            .expect("the step integrates");
        crate::dwelling::conversions::apply_thermal_update_to_zones(env, &out);
    }

    fn temperatures_by_key(
        building: &hares_input::Building,
        bundle: &super::SolverBundle,
    ) -> std::collections::HashMap<String, f64> {
        let ids = zone_id_by_key(building);
        let temps: std::collections::HashMap<ZoneId, f64> =
            bundle.thermal.zone_temperatures_c().into_iter().collect();
        ids.into_iter().map(|(key, id)| (key, temps[&id])).collect()
    }

    fn partition_face_surface_temps_by_key(
        building: &hares_input::Building,
        bundle: &super::SolverBundle,
    ) -> std::collections::HashMap<String, f64> {
        use hares_envelope::thermal_solver::{BoundaryCategory, BoundaryDiagnosticInfo};
        let ids = zone_id_by_key(building);
        let id_to_key: std::collections::HashMap<ZoneId, String> =
            ids.iter().map(|(k, id)| (*id, k.clone())).collect();
        let temps: std::collections::HashMap<ZoneId, f64> =
            bundle.thermal.zone_temperatures_c().into_iter().collect();
        let x = bundle.thermal.state_vector();
        let mut out = std::collections::HashMap::new();
        for diag in &bundle.thermal.config().boundary_diagnostics {
            if let BoundaryDiagnosticInfo::RCNode {
                inner_state_index,
                zone_id,
                radiation_frac,
                category: BoundaryCategory::InterzonePartition,
                ..
            } = diag
            {
                let t_zone = temps[zone_id];
                let t_surface =
                    radiation_frac * x[*inner_state_index] + (1.0 - radiation_frac) * t_zone;
                out.insert(id_to_key[zone_id].clone(), t_surface);
            }
        }
        out
    }

    fn partition_diagnostics_by_key(
        building: &hares_input::Building,
        bundle: &super::SolverBundle,
    ) -> std::collections::HashMap<String, (f64, f64)> {
        use hares_envelope::thermal_solver::{BoundaryCategory, BoundaryDiagnosticInfo};
        let ids = zone_id_by_key(building);
        let id_to_key: std::collections::HashMap<ZoneId, String> =
            ids.iter().map(|(k, id)| (*id, k.clone())).collect();
        let mut out = std::collections::HashMap::new();
        for diag in &bundle.thermal.config().boundary_diagnostics {
            if let BoundaryDiagnosticInfo::RCNode {
                zone_id,
                tilt_deg,
                radiation_frac,
                category: BoundaryCategory::InterzonePartition,
                ..
            } = diag
            {
                out.insert(id_to_key[zone_id].clone(), (*tilt_deg, *radiation_frac));
            }
        }
        out
    }

    fn lwr_by_key(
        building: &hares_input::Building,
        bundle: &super::SolverBundle,
    ) -> std::collections::HashMap<String, f64> {
        let ids = zone_id_by_key(building);
        let mut out = std::collections::HashMap::new();
        for (key, zone_id) in ids {
            let value = bundle
                .thermal
                .component_gains()
                .interior_lwr_by_zone
                .iter()
                .find(|(id, _)| *id == zone_id)
                .map_or(0.0, |(_, value)| *value);
            out.insert(key, value);
        }
        out
    }

    /// An explicit inter-zone partition is a two-sided InterzonePartition with
    /// symmetric temperatures, surface temperatures, interior solar gains,
    /// ScriptF LWR, TARP metadata, and per-zone diagnostics under a Zone
    /// A <-> Zone B swap in both StarMesh and ScriptF, with neither face
    /// registered as a sky-exposed exterior surface.
    #[test]
    fn interzone_partition_is_symmetric_under_zone_swap_in_star_mesh_and_script_f() {
        use hares_envelope::InteriorLwrMethod;
        use hares_envelope::thermal_solver::BoundaryDiagnosticInfo;

        for method in [InteriorLwrMethod::StarMesh, InteriorLwrMethod::ScriptF] {
            let (building, mut env) = two_zone_partition_fixture(
                "a",
                hares_types::Conditioning::Conditioned,
                "b",
                hares_types::Conditioning::Conditioned,
                false,
                true,
            );
            let (swapped_building, mut swapped_env) = two_zone_partition_fixture(
                "a",
                hares_types::Conditioning::Conditioned,
                "b",
                hares_types::Conditioning::Conditioned,
                true,
                true,
            );
            let (mut bundle, _) = build_solvers_for(&building, &env, method);
            let (mut swapped_bundle, _) =
                build_solvers_for(&swapped_building, &swapped_env, method);

            let config = bundle.thermal.config();
            assert!(
                config
                    .exterior_surfaces
                    .iter()
                    .all(|surface| surface.surface_id != 2),
                "{method:?}: the partition must not be a sky-exposed exterior surface"
            );
            let diagnostics = partition_diagnostics_by_key(&building, &bundle);
            assert_eq!(
                diagnostics.len(),
                2,
                "{method:?}: both faces carry diagnostics"
            );
            assert!((diagnostics["a"].0 - 60.0).abs() < 1e-9);
            assert!((diagnostics["b"].0 - 120.0).abs() < 1e-9);
            assert!(
                diagnostics["a"].1 > 0.0 && diagnostics["b"].1 > 0.0,
                "{method:?}: both face radiation dividers must be positive"
            );

            let swapped_diagnostics =
                partition_diagnostics_by_key(&swapped_building, &swapped_bundle);
            assert!((swapped_diagnostics["a"].0 - diagnostics["a"].0).abs() < 1e-9);
            assert!((swapped_diagnostics["b"].0 - diagnostics["b"].0).abs() < 1e-9);
            assert!(
                (swapped_diagnostics["a"].1 - diagnostics["a"].1).abs() < 1e-12,
                "{method:?}: zone A face radiation divider must match under swap"
            );
            assert!(
                (swapped_diagnostics["b"].1 - diagnostics["b"].1).abs() < 1e-12,
                "{method:?}: zone B face radiation divider must match under swap"
            );

            // Both faces are registered in their owning zone's interior solar
            // distribution, and the partition is absent from the exterior list.
            for key in ["a", "b"] {
                let zone_id = zone_id_by_key(&building)[key];
                let solar_zone = config
                    .interior_solar_zones
                    .iter()
                    .find(|zone| zone.zone_id == zone_id)
                    .unwrap_or_else(|| {
                        panic!("{method:?}: zone {key} has interior solar surfaces")
                    });
                assert!(
                    solar_zone
                        .surfaces
                        .iter()
                        .any(|surface| (surface.area_m2 - 12.0).abs() < 1e-9
                            && surface.solar_absorptance > 0.0),
                    "{method:?}: zone {key} must receive the partition face in its interior solar distribution"
                );
            }
            if method == InteriorLwrMethod::ScriptF {
                for key in ["a", "b"] {
                    let zone_id = zone_id_by_key(&building)[key];
                    let lwr_zone = config
                        .interior_lwr_zones
                        .iter()
                        .find(|zone| zone.zone_id == zone_id)
                        .unwrap_or_else(|| {
                            panic!("zone {key} joins the ScriptF radiation enclosure")
                        });
                    assert!(lwr_zone.surfaces.len() >= 3);
                    assert!(
                        lwr_zone
                            .surfaces
                            .iter()
                            .any(|surface| (surface.area_m2 - 12.0).abs() < 1e-9),
                        "zone {key} must register the partition face in its ScriptF enclosure"
                    );
                }
            }

            // In StarMesh, TARP metadata covers both faces with distinct
            // surface and zone couplings and opposite tilts. ScriptF carries
            // no Schur-wired interior convection surfaces.
            let tarp: Vec<_> = config
                .interior_convection_surfaces
                .iter()
                .filter(|surface| (surface.area_m2 - 12.0).abs() < 1e-9)
                .collect();
            if method == InteriorLwrMethod::StarMesh {
                assert_eq!(
                    tarp.len(),
                    2,
                    "{method:?}: both partition faces carry TARP metadata"
                );
                assert_ne!(tarp[0].surface_input_col, tarp[1].surface_input_col);
                assert_ne!(tarp[0].zone_state_row, tarp[1].zone_state_row);
                assert!(tarp.iter().all(|surface| surface.h_static_w_m2_k > 0.0
                    && surface.r_th_k_w > 0.0
                    && surface.zone_input_col != surface.surface_input_col));
                let mut tilts: Vec<f64> = tarp.iter().map(|surface| surface.tilt_deg).collect();
                tilts.sort_by(f64::total_cmp);
                assert!((tilts[0] - 60.0).abs() < 1e-9 && (tilts[1] - 120.0).abs() < 1e-9);
            } else {
                assert!(tarp.is_empty());
            }
            // Every partition face diagnostic is an RCNode tagged with its own
            // zone, never the single indoor-zone fallback.
            assert!(config.boundary_diagnostics.iter().any(|diag| matches!(
                diag,
                BoundaryDiagnosticInfo::RCNode {
                    category: hares_envelope::thermal_solver::BoundaryCategory::InterzonePartition,
                    ..
                }
            )));

            let ids = zone_id_by_key(&building);
            let swapped_ids = zone_id_by_key(&swapped_building);
            step_with_zone_heat(&mut bundle, &mut env, ids["a"], 2000.0);
            step_with_zone_heat(&mut bundle, &mut env, ids["a"], 2000.0);
            step_with_zone_heat(
                &mut swapped_bundle,
                &mut swapped_env,
                swapped_ids["a"],
                2000.0,
            );
            step_with_zone_heat(
                &mut swapped_bundle,
                &mut swapped_env,
                swapped_ids["a"],
                2000.0,
            );

            let temps = temperatures_by_key(&building, &bundle);
            let swapped_temps = temperatures_by_key(&swapped_building, &swapped_bundle);
            for key in ["a", "b"] {
                assert!(
                    (temps[key] - swapped_temps[key]).abs() < 1e-8,
                    "{method:?}: zone {key} temperature must be swap-symmetric: {} vs {}",
                    temps[key],
                    swapped_temps[key]
                );
            }
            let surface_temps = partition_face_surface_temps_by_key(&building, &bundle);
            let swapped_surface_temps =
                partition_face_surface_temps_by_key(&swapped_building, &swapped_bundle);
            for key in ["a", "b"] {
                assert!(
                    (surface_temps[key] - swapped_surface_temps[key]).abs() < 1e-8,
                    "{method:?}: zone {key} partition face temperature must be swap-symmetric: {} vs {}",
                    surface_temps[key],
                    swapped_surface_temps[key]
                );
            }
            assert!(
                bundle.thermal.component_gains().window_solar_w > 0.0,
                "{method:?}: the windows' transmitted solar must be applied"
            );
            if method == InteriorLwrMethod::ScriptF {
                let lwr = lwr_by_key(&building, &bundle);
                let swapped_lwr = lwr_by_key(&swapped_building, &swapped_bundle);
                assert!(lwr["a"] > 0.0 && lwr["b"] > 0.0);
                for key in ["a", "b"] {
                    assert!(
                        (lwr[key] - swapped_lwr[key]).abs() < 1e-6,
                        "{method:?}: zone {key} ScriptF LWR exchange must be swap-symmetric: {} vs {}",
                        lwr[key],
                        swapped_lwr[key]
                    );
                }
            }
        }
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

    /// A floating unconditioned indoor room coupled to a conditioned zone
    /// through a partition participates in interior convection, LWR, and
    /// interior solar distribution, and a window belonging to it resolves its
    /// owning zone explicitly.
    #[test]
    fn floating_indoor_room_participates_in_interior_convection_lwr_and_solar() {
        use hares_envelope::InteriorLwrMethod;
        use hares_envelope::thermal_solver::BoundaryDiagnosticInfo;

        let (building, env) = two_zone_partition_fixture(
            "living",
            hares_types::Conditioning::Conditioned,
            "sunroom",
            hares_types::Conditioning::Unconditioned,
            false,
            true,
        );
        let ids = zone_id_by_key(&building);
        let sunroom = ids["sunroom"];
        let living = ids["living"];
        let (star_bundle, _) = build_solvers_for(&building, &env, InteriorLwrMethod::StarMesh);
        {
            let star_config = star_bundle.thermal.config();
            assert_eq!(
                star_config.window_zone_ids.get(&4).copied(),
                Some(sunroom),
                "the floating room's exterior window must resolve its owning zone"
            );
            let sunroom_solar = star_config
                .interior_solar_zones
                .iter()
                .find(|zone| zone.zone_id == sunroom)
                .expect("the floating room joins interior solar distribution");
            assert!(
                sunroom_solar
                    .surfaces
                    .iter()
                    .any(|surface| (surface.area_m2 - 12.0).abs() < 1e-9
                        && surface.solar_absorptance > 0.0),
                "the partition face must distribute solar into the floating room"
            );
            assert!(
                star_config.boundary_diagnostics.iter().any(|diag| matches!(
                    diag,
                    BoundaryDiagnosticInfo::RCNode { zone_id, category: hares_envelope::thermal_solver::BoundaryCategory::InterzonePartition, .. }
                        if *zone_id == sunroom
                )),
                "the floating room's partition face must have its own RCNode diagnostic"
            );
            let sunroom_tarp: Vec<_> = star_config
                .interior_convection_surfaces
                .iter()
                .filter(|surface| (surface.area_m2 - 12.0).abs() < 1e-9)
                .collect();
            assert_eq!(
                sunroom_tarp.len(),
                2,
                "both partition faces, including the floating room's, carry TARP metadata"
            );
            assert!(
                sunroom_tarp
                    .iter()
                    .all(|surface| surface.h_static_w_m2_k > 0.0 && surface.r_th_k_w > 0.0)
            );
        }

        // Heating the conditioned room warms the floating room through the
        // partition; the floating room is not isolated.
        let (mut baseline_bundle, _) =
            build_solvers_for(&building, &env, InteriorLwrMethod::StarMesh);
        let mut baseline_env = env.clone();
        let (mut heated_bundle, _) =
            build_solvers_for(&building, &env, InteriorLwrMethod::StarMesh);
        let mut heated_env = env.clone();
        for _ in 0..30 {
            step_with_zone_heat(&mut baseline_bundle, &mut baseline_env, living, 0.0);
            step_with_zone_heat(&mut heated_bundle, &mut heated_env, living, 2000.0);
        }
        let baseline_temps = temperatures_by_key(&building, &baseline_bundle);
        let heated_temps = temperatures_by_key(&building, &heated_bundle);
        let baseline_sunroom = baseline_temps["sunroom"];
        let heated_sunroom = heated_temps["sunroom"];
        assert!(
            heated_sunroom > baseline_sunroom + 1e-5,
            "the heated conditioned zone must warm the floating room through the partition: \
             baseline sunroom {baseline_sunroom} living {} vs heated sunroom {heated_sunroom} living {}",
            baseline_temps["living"],
            heated_temps["living"]
        );

        let (mut script_bundle, _) = build_solvers_for(&building, &env, InteriorLwrMethod::ScriptF);
        {
            let script_config = script_bundle.thermal.config();
            let sunroom_lwr_zone = script_config
                .interior_lwr_zones
                .iter()
                .find(|zone| zone.zone_id == sunroom)
                .expect("the floating room joins the ScriptF radiation enclosure");
            assert!(sunroom_lwr_zone.surfaces.len() >= 2);
        }
        let mut script_env = env;
        for _ in 0..2 {
            step_with_zone_heat(&mut script_bundle, &mut script_env, living, 2000.0);
        }
        let lwr = lwr_by_key(&building, &script_bundle);
        assert!(
            lwr["sunroom"] > 0.0,
            "the floating room must exchange interior LWR radiation, got {}",
            lwr["sunroom"]
        );
    }

    /// A partition between two distinct indoor zones keeps its full reduced
    /// multi-layer RC stack (no same-zone fin cut) and is classified as
    /// InterzonePartition, while same-key internal mass remains InternalMass.
    #[test]
    fn distinct_indoor_partition_keeps_full_stack_and_interzone_category() {
        use hares_envelope::InteriorLwrMethod;
        use hares_envelope::thermal_solver::BoundaryCategory;
        let (building, env) = two_zone_partition_fixture(
            "a",
            hares_types::Conditioning::Conditioned,
            "b",
            hares_types::Conditioning::Conditioned,
            false,
            false,
        );
        let (bundle, _) = build_solvers_for(&building, &env, InteriorLwrMethod::StarMesh);
        let config = bundle.thermal.config();
        let interzone_diagnostics: Vec<_> = config
            .boundary_diagnostics
            .iter()
            .filter(|diag| {
                matches!(
                    diag,
                    hares_envelope::thermal_solver::BoundaryDiagnosticInfo::RCNode {
                        category: BoundaryCategory::InterzonePartition,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(interzone_diagnostics.len(), 2);
        let resolved_partition = bundle
            .resolved_envelope
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "partition")
            .expect("the partition resolves");
        assert!(!resolved_partition.same_zone);
        assert_eq!(
            resolved_partition.layers.len(),
            3,
            "the full three-layer partition stack must be retained"
        );
    }

    /// A building whose assembled dynamic state count exceeds the 256-state
    /// review threshold emits a structured envelope warning without imposing a
    /// hard cap.
    #[test]
    fn state_count_above_review_threshold_emits_a_structured_warning() {
        let mut layers = Vec::new();
        for _ in 0..5 {
            layers.push(test_material_layer(0.1, 0.5, 2400.0, 900.0));
        }
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        building.boundaries = (0..14)
            .map(|idx| {
                let mut boundary = test_boundary(
                    &format!("wall-{idx}"),
                    BoundaryType::Wall,
                    20.0,
                    hares_types::ZoneRef::modelled("conditioned"),
                    hares_types::ZoneRef::Outdoor,
                );
                boundary.material_layers = layers.clone();
                boundary
            })
            .collect();
        let env = env_with_zone_temps(&[21.0]);
        let (bundle, warnings) =
            build_solvers_for(&building, &env, hares_envelope::InteriorLwrMethod::StarMesh);
        assert!(
            bundle.thermal.state_vector().len() > 256,
            "the fixture must exercise the review threshold"
        );
        assert!(
            warnings
                .pending_warnings()
                .iter()
                .any(|warning| warning.source.as_ref() == "envelope"
                    && warning.message.contains("dynamic thermal states")
                    && warning.message.contains("256-state review threshold")),
            "a state count above 256 must emit the structured envelope warning"
        );
    }

    /// A fallback-R inter-zone partition (no RC nodes) diagnoses each face
    /// against the other zone's air temperature rather than the outdoor
    /// environment.
    #[test]
    fn fallback_r_interzone_partition_diagnoses_each_face_against_the_other_zone() {
        use hares_envelope::InteriorLwrMethod;
        use hares_envelope::thermal_solver::{
            BoundaryCategory, BoundaryDiagnosticInfo, DrivingTemp,
        };

        let (mut building, mut env) = two_zone_partition_fixture(
            "a",
            hares_types::Conditioning::Conditioned,
            "b",
            hares_types::Conditioning::Conditioned,
            false,
            false,
        );
        let partition = building
            .boundaries
            .iter_mut()
            .find(|boundary| boundary.id == "partition")
            .expect("the partition exists");
        partition.material_layers.clear();
        let ids = zone_id_by_key(&building);
        let (mut bundle, _) = build_solvers_for(&building, &env, InteriorLwrMethod::StarMesh);
        let config = bundle.thermal.config();
        let mut steady_faces = Vec::new();
        for diagnostic in &config.boundary_diagnostics {
            if let BoundaryDiagnosticInfo::SteadyState {
                zone_id,
                driving_temp,
                category: BoundaryCategory::InterzonePartition,
                ..
            } = diagnostic
            {
                let DrivingTemp::Zone(other) = driving_temp else {
                    panic!("an inter-zone fallback-R diagnostic must be driven by the other zone");
                };
                assert_ne!(zone_id, other);
                steady_faces.push((*zone_id, *other));
            }
        }
        assert_eq!(steady_faces.len(), 2);
        assert!(steady_faces.contains(&(ids["a"], ids["b"])));
        assert!(steady_faces.contains(&(ids["b"], ids["a"])));
        for key in ["a", "b"] {
            let zone_id = ids[key];
            let solar_zone = config
                .interior_solar_zones
                .iter()
                .find(|zone| zone.zone_id == zone_id)
                .unwrap_or_else(|| panic!("zone {key} keeps interior solar surfaces"));
            assert!(
                solar_zone
                    .surfaces
                    .iter()
                    .any(|surface| (surface.area_m2 - 12.0).abs() < 1e-9)
            );
        }
        assert!(
            config
                .exterior_surfaces
                .iter()
                .all(|surface| surface.surface_id != 2)
        );

        // With the two zones at different temperatures the two face fluxes
        // are computed against each other's zone air and cancel exactly; an
        // outdoor driving temperature would leave a large nonzero residual.
        env.zones[0].temperature_c = 25.0;
        env.zones[1].temperature_c = 15.0;
        step_with_zone_heat(&mut bundle, &mut env, ids["a"], 0.0);
        assert!(
            bundle
                .thermal
                .component_gains()
                .internal_mass_heat_gain_w
                .abs()
                < 1e-8,
            "the two inter-zone face diagnostics must cancel against each other"
        );
    }

    /// A linked constant-open conductive door reaches solver assembly with
    /// its scaled conductive area on both the exterior surface and the
    /// resolved read-back.
    #[test]
    fn linked_conductive_door_scaled_area_reaches_solver_surfaces() {
        let mut building = building_with_zones(vec![zone_of_type(ZoneType::Conditioned)]);
        let mut door = test_boundary(
            "linked-door",
            BoundaryType::Door,
            2.0,
            hares_types::ZoneRef::modelled("conditioned"),
            hares_types::ZoneRef::Outdoor,
        );
        door.material_layers = vec![test_material_layer(0.05, 0.2, 500.0, 1000.0)];
        door.conductive_door_link = Some(hares_input::hpxml::ConductiveDoorLink::Constant {
            open_fraction: 0.25,
        });
        building.boundaries = vec![door];
        let env = env_with_zone_temps(&[21.0]);
        let (bundle, _) =
            build_solvers_for(&building, &env, hares_envelope::InteriorLwrMethod::StarMesh);
        let surface = bundle
            .thermal
            .config()
            .exterior_surfaces
            .iter()
            .find(|surface| surface.surface_id == 0)
            .expect("the door is an exterior surface");
        assert!((surface.area_m2 - 1.5).abs() < 1e-12);
        let resolved = bundle
            .resolved_envelope
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "linked-door")
            .expect("the door resolves");
        assert!((resolved.area_m2 - 1.5).abs() < 1e-12);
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
