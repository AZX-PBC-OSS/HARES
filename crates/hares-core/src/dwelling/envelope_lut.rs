//! Boundary-to-envelope conversion and envelope construction-table (LUT)
//! resolution with typed provenance and structured warnings.

use hares_envelope::longwave_radiation::{
    EMISSIVITY_DEFAULT, EMISSIVITY_RADIANT_BARRIER, EMISSIVITY_WINDOW,
};
use hares_envelope::{BoundaryInput, ExteriorTarget, LayerInput};
use hares_input::{
    Building, DefaultsStore, EnvelopeLookup, EnvelopeLookupError, EnvelopeLookupFilters,
    EnvelopeLutProvenance, FilterOutcome, LutFilterPolicy, RowSelection,
};
use hares_physics::constants::{CELSIUS_TO_KELVIN, linearised_h_rad};
use hares_physics::ground::{
    ISO13370_CONCRETE_CONDUCTIVITY_W_M_K, ISO13370_DEFAULT_SLAB_THICKNESS_M,
    ISO13370_DEFAULT_WALL_THICKNESS_M, ISO13370_R_SI_M2_K_W, ISO13370_R_SI_WALL_M2_K_W,
    SlabEdgeInsulation, SlabGroundInput, iso13370_slab_ground,
};
use hares_physics::kiva_2d::{
    FoundationFace, FoundationInsulation, GradeProperties, GroundDomain2DConfig, MeshConfig,
};
use hares_types::{HaresError, Warning};

use super::Result;
use super::conversions::{
    boundary_endpoint_zone_types, boundary_is_indoor_interzone, boundary_outside_roughness,
    derive_partition_finish_layers, interior_face_tilt, opposite_face_normal, resolve_exterior,
    resolve_interior_zone_idx, site_type_to_terrain, zone_type_to_label,
};
use super::surface_geometry::{self, BoundaryExteriorConditions, BuildingHeights};

const DEFAULT_R_M2_K_W: f64 = hares_envelope::boundary_rc::DEFAULT_R_M2_K_W;

/// One connected foundation group's solver-owned 2D Kiva ground domain:
/// the validated domain geometry/soil/grade inputs and the construction
/// scalars the thermal solver attaches at initialization.
#[derive(Debug, Clone)]
pub struct FoundationGroundDomain {
    /// Validated geometry, soil, foundation insulation and grade inputs.
    pub domain: GroundDomain2DConfig,
    /// Indoor-air-to-floor-face resistance used during weather-history
    /// warm-up: the ISO 13370 floor interior film plus the real slab
    /// construction resistance [m^2*K/W].
    pub floor_surface_resistance_m2_k_w: f64,
    /// Indoor-air-to-wall-face resistance used during weather-history
    /// warm-up: the ISO 13370 wall interior film plus the real wall
    /// construction resistance [m^2*K/W].
    pub wall_surface_resistance_m2_k_w: f64,
    /// Terrain wind factor from meteorological wind to the 0.03 m grade
    /// centroid.
    pub local_wind_factor: f64,
}

/// The result of converting a building's boundaries: the envelope-crate
/// inputs, their index-aligned LUT provenance and exterior conditions, the
/// solver-owned Kiva foundation domains in deterministic construction order,
/// and the structured envelope warnings the conversion raised.
#[derive(Debug)]
pub struct BoundaryConversion {
    /// The envelope-crate boundary inputs, one per `building.boundaries` entry.
    pub inputs: Vec<BoundaryInput>,
    /// The selected envelope LUT row's provenance per boundary, `None` when
    /// the boundary selected no LUT row (fenestration, a coupled ground model,
    /// explicit material layers, an absent LUT, or a relaxed unknown/unresolved
    /// boundary-name fallback). Relaxed filter misses, ambiguity, and
    /// high-R minimal fallbacks still select a row and carry populated
    /// provenance.
    pub lut_provenance: Vec<Option<EnvelopeLutProvenance>>,
    /// The structured `envelope` warnings the conversion raised.
    pub warnings: Vec<Warning>,
    /// Per-boundary exterior centroid height, terrain wind factor and
    /// roughness, index-aligned with `inputs` and `building.boundaries`.
    pub exterior_conditions: Vec<BoundaryExteriorConditions>,
    /// Solver-owned Kiva foundation domains, one per connected foundation
    /// group in deterministic boundary construction order.
    pub ground_domains: Vec<FoundationGroundDomain>,
}

/// Convert building boundaries to envelope-crate `BoundaryInput`, resolving
/// each through the envelope LUT under the legacy relaxed policy.
///
/// This is the compatibility wrapper for callers that do not need the LUT
/// provenance, exterior conditions, or structured warnings. Production
/// assembly runs the same conversion with the policy the run's
/// `strict_envelope_lut` selects and terrain resolved before the call.
pub fn building_to_boundary_inputs(
    building: &Building,
    n_zones: usize,
    defaults: &DefaultsStore,
    avg_wind_m_s: f64,
    avg_ambient_c: f64,
    avg_ground_c: f64,
) -> Result<Vec<BoundaryInput>> {
    Ok(convert_building_boundaries(
        building,
        n_zones,
        defaults,
        avg_wind_m_s,
        avg_ambient_c,
        avg_ground_c,
        LutFilterPolicy::RelaxAndWarn,
    )?
    .inputs)
}

/// Convert building boundaries to envelope-crate `BoundaryInput` with
/// pre-resolved zone indices, resolving each boundary through the envelope
/// LUT under `policy`.
///
/// When the defaults store contains an envelope LUT, attempts to resolve
/// each opaque boundary to OCHRE pre-computed RC layers. Fenestration
/// (`Window`/`Skylight`) bypasses the LUT above name resolution: its
/// resistance comes from the Window struct's U-factor decomposition.
/// Under [`LutFilterPolicy::RelaxAndWarn`] a lookup that cannot select a
/// construction keeps the legacy fallback and reports a structured warning;
/// under [`LutFilterPolicy::FailClosed`] it fails the conversion naming the
/// HPXML boundary. A missing material stack and a non-finite declared
/// R-value fail closed in both policies.
pub fn convert_building_boundaries(
    building: &Building,
    n_zones: usize,
    defaults: &DefaultsStore,
    avg_wind_m_s: f64,
    avg_ambient_c: f64,
    avg_ground_c: f64,
    policy: LutFilterPolicy,
) -> Result<BoundaryConversion> {
    let site = BoundaryConversionSite {
        avg_wind_m_s,
        avg_ambient_c,
        avg_ground_c,
        terrain: site_type_to_terrain(building.site.site_type.as_ref()),
        envelope_scales: hares_input::EnvelopeScales::default(),
    };
    convert_building_boundaries_with_site(building, n_zones, defaults, site, policy)
}

/// The site and annual weather inputs the static exterior film baseline reads.
pub(crate) struct BoundaryConversionSite {
    pub(crate) avg_wind_m_s: f64,
    pub(crate) avg_ambient_c: f64,
    pub(crate) avg_ground_c: f64,
    pub(crate) terrain: hares_physics::infiltration::TerrainClass,
    /// The reserved `envelope` override, whose soil capacity mode and
    /// optional numeric capacity resolve the Kiva ground domains' soil
    /// volumetric heat capacity together with the building's own field.
    pub(crate) envelope_scales: hares_input::EnvelopeScales,
}

/// [`convert_building_boundaries`] with the site's terrain class resolved by
/// the caller, so solver assembly resolves the site terrain once before both
/// boundary conversion and infiltration.
pub(crate) fn convert_building_boundaries_with_site(
    building: &Building,
    n_zones: usize,
    defaults: &DefaultsStore,
    site: BoundaryConversionSite,
    policy: LutFilterPolicy,
) -> Result<BoundaryConversion> {
    let BoundaryConversionSite {
        avg_wind_m_s,
        avg_ambient_c,
        avg_ground_c,
        terrain,
        envelope_scales,
    } = site;
    use hares_input::hpxml::{BoundaryType, ZoneType};
    use hares_physics::film_coefficients::film_resistances;
    use hares_physics::solar::window_u_factor_decomposition;

    let envelope_lut = defaults.envelope_lut();
    let heights = BuildingHeights::resolve(building)?;

    let mut inputs = Vec::with_capacity(building.boundaries.len());
    let mut lut_provenance = Vec::with_capacity(building.boundaries.len());
    let mut warnings = Vec::new();
    let mut exterior_conditions = Vec::with_capacity(building.boundaries.len());

    // Resolve every slab once before the boundary loop and plan one Kiva
    // ground domain per connected foundation group. The plan assigns each
    // ground boundary its deterministic domain/face driver in boundary
    // construction order and validates the slab/group geometry fail-closed.
    let mut slab_resolutions = std::collections::HashMap::new();
    for (index, bd) in building.boundaries.iter().enumerate() {
        if bd.boundary_type != BoundaryType::Slab || bd.area_m2 <= 0.0 {
            continue;
        }
        let resolved = resolve_slab_ground_input(building, bd)
            .map_err(|err| HaresError::Dwelling(format!("slab boundary '{}': {err}", bd.id)))?;
        slab_resolutions.insert(index, resolved);
    }
    let effective_soil_capacity = envelope_scales
        .resolve_soil_volumetric_heat_capacity(building.soil_volumetric_heat_capacity_j_m3_k)?;
    let (ground_domains, ground_drivers_by_boundary) = plan_kiva_ground_domains(
        building,
        &slab_resolutions,
        effective_soil_capacity,
        avg_ground_c,
        surface_geometry::local_wind_factor(
            terrain,
            hares_physics::kiva_2d::DEFAULT_GRADE_WIND_HEIGHT_M,
        ),
    )?;

    for (boundary_index, bd) in building.boundaries.iter().enumerate() {
        let interior_zone_idx = resolve_interior_zone_idx(building, bd, n_zones)?;
        let exterior = resolve_exterior(building, bd, n_zones)?;
        let (interior_zone_type, exterior_zone_type) = boundary_endpoint_zone_types(building, bd)?;
        let is_indoor_interzone =
            boundary_is_indoor_interzone(building, interior_zone_idx, exterior);

        // A linked conductive door carries the opening state of an inter-zone
        // air path. A constant opening scales the door's conductive area by
        // `1 - open_fraction`; a scheduled opening cannot enter the frozen
        // zero-order-hold matrices and fails closed here.
        let effective_area_m2 = match bd.conductive_door_link {
            None => bd.area_m2,
            Some(link) => {
                if bd.boundary_type != BoundaryType::Door {
                    return Err(HaresError::Dwelling(format!(
                        "boundary '{}': a conductive door link is only valid on a Door boundary, \
                         got {:?}",
                        bd.id, bd.boundary_type
                    )));
                }
                match link {
                    hares_input::hpxml::ConductiveDoorLink::Constant { open_fraction } => {
                        if !(open_fraction.is_finite() && (0.0..=1.0).contains(&open_fraction)) {
                            return Err(HaresError::Dwelling(format!(
                                "boundary '{}': conductive door open_fraction must be finite and \
                                 in [0, 1], got {open_fraction}",
                                bd.id
                            )));
                        }
                        bd.area_m2 * (1.0 - open_fraction)
                    }
                    hares_input::hpxml::ConductiveDoorLink::Scheduled => {
                        return Err(HaresError::Dwelling(format!(
                            "boundary '{}': a scheduled linked conductive door is not supported; \
                             a time-varying open fraction would change the conductive area \
                             inside the frozen envelope discretization",
                            bd.id
                        )));
                    }
                }
            }
        };
        if let Some(overrides) = &bd.exterior_override {
            for (field, value) in [
                (
                    "exterior_override.solar_absorptance",
                    overrides.solar_absorptance,
                ),
                ("exterior_override.emittance", overrides.emittance),
            ] {
                if let Some(value) = value
                    && !(value.is_finite() && (0.0..=1.0).contains(&value))
                {
                    return Err(HaresError::Dwelling(format!(
                        "boundary '{}': {field} must be finite and in [0, 1], got {value}",
                        bd.id
                    )));
                }
            }
            if let Some(value) = overrides.wind_factor
                && !(value.is_finite() && value >= 0.0)
            {
                return Err(HaresError::Dwelling(format!(
                    "boundary '{}': exterior_override.wind_factor must be finite and \
                     non-negative, got {value}",
                    bd.id
                )));
            }
        }

        // Film resistances first -- needed to strip from assembly R-value.
        // Only a plain tiltless slab needs the type-default horizontal interior
        // film for the two-sided convection projection. Every non-slab boundary
        // keeps its established interior film conversion; in particular, a real attic
        // floor with `FloorOrCeiling = ceiling` must not have its interior film
        // changed by the solver's interior-face geometry.
        let interior_tilt_deg = if bd.boundary_type == BoundaryType::Slab
            && bd.tilt_deg.is_none()
            && bd.floor_or_ceiling.is_none()
        {
            interior_face_tilt(bd)
        } else {
            bd.tilt_deg.unwrap_or(90.0)
        };
        let interior_label = zone_type_to_label(&bd.id, &interior_zone_type)?;
        let exterior_label = zone_type_to_label(&bd.id, &exterior_zone_type)?;
        let is_outdoor = exterior_label == hares_physics::film_coefficients::ZoneLabel::Outdoor;
        let (material_roughness, _) = boundary_outside_roughness(bd, exterior_label)?;
        // `BoundaryExteriorOverride` scopes convective roughness and wind to
        // `Outdoor` exterior films; inter-zone faces keep their material
        // roughness and terrain/height wind factor.
        let roughness = if is_outdoor {
            bd.exterior_override
                .as_ref()
                .and_then(|over| over.roughness)
                .unwrap_or(material_roughness)
        } else {
            material_roughness
        };
        let centroid_height_m =
            surface_geometry::exterior_surface_centroid_height_m(building, bd, &heights);
        let local_wind_factor = if is_outdoor {
            bd.exterior_override
                .as_ref()
                .and_then(|over| over.wind_factor)
                .unwrap_or_else(|| surface_geometry::local_wind_factor(terrain, centroid_height_m))
        } else {
            surface_geometry::local_wind_factor(terrain, centroid_height_m)
        };
        let local_wind_speed_m_s = avg_wind_m_s * local_wind_factor;
        // Outdoor boundaries evaluate live DOE-2 exterior convection using
        // `interior_face_tilt(bd)` in `solver_builder::build_solver_boundaries`,
        // so the static exterior baseline film must use that same orientation
        // even when a programmatic boundary omits `tilt_deg`. Calling
        // `film_resistances` once at `live_tilt_deg` avoids double-counting
        // exterior clamp census events while preserving `interior_tilt_deg` for
        // the interior film.
        let (r_film_int, r_film_ext) = if is_outdoor {
            let live_tilt_deg = interior_face_tilt(bd);
            let (live_r_int, live_r_ext) = film_resistances(
                live_tilt_deg,
                interior_label,
                exterior_label,
                local_wind_speed_m_s,
                avg_ground_c,
                avg_ambient_c,
                roughness,
            );
            let r_int = if live_tilt_deg.to_bits() == interior_tilt_deg.to_bits() {
                live_r_int
            } else {
                1.0 / hares_physics::film_coefficients::ashrae_simple_interior_h_conv(
                    interior_tilt_deg,
                )
            };
            (r_int, live_r_ext)
        } else if is_indoor_interzone {
            // Each face of an indoor-to-indoor partition resolves an
            // interior still-air film from its own orientation: the zone A
            // face at the boundary's declared tilt and the zone B face at
            // the flipped tilt, with zero wind.
            let (r_int, _) = film_resistances(
                interior_tilt_deg,
                interior_label,
                exterior_label,
                local_wind_speed_m_s,
                avg_ground_c,
                avg_ambient_c,
                roughness,
            );
            let (flipped_tilt_deg, _) =
                opposite_face_normal(interior_tilt_deg, bd.azimuth_deg.unwrap_or(180.0));
            let (r_flipped, _) = film_resistances(
                flipped_tilt_deg,
                exterior_label,
                interior_label,
                0.0,
                avg_ground_c,
                avg_ambient_c,
                roughness,
            );
            (r_int, r_flipped)
        } else {
            film_resistances(
                interior_tilt_deg,
                interior_label,
                exterior_label,
                local_wind_speed_m_s,
                avg_ground_c,
                avg_ambient_c,
                roughness,
            )
        };
        exterior_conditions.push(BoundaryExteriorConditions {
            terrain,
            centroid_height_m,
            local_wind_factor,
            roughness,
        });

        // The envelope's own view of the material layers, mapped once so the
        // RC planner and this module's path ownership and fallback decisions
        // read the same usable-layer predicate.
        let material_layers: Vec<LayerInput> = bd
            .material_layers
            .iter()
            .map(|l| LayerInput {
                thickness_m: l.thickness_m,
                conductivity_w_m_k: l.conductivity_w_m_k,
                density_kg_m3: l.density_kg_m3,
                specific_heat_j_kg_k: l.specific_heat_j_kg_k,
                area_m2: effective_area_m2,
            })
            .collect();
        let has_valid_material_layers = material_layers.iter().any(LayerInput::is_usable);

        // Decide boundary resistance ownership once so standard-film
        // validation, material-R / fallback-R stripping, and precomputed RC
        // dispatch share one source of truth. Usable explicit material
        // layers, fenestration Step 1, Kiva-coupled slabs and ground foundation
        // walls, and typed foundation walls own their resistance and bypass standard-film
        // stripping and validation.
        let resistance_path =
            BoundaryResistancePath::classify(bd, has_valid_material_layers, &exterior_zone_type);
        let standard_films = standard_air_film_sum(bd, &exterior_zone_type);
        let standard_film_owned = resistance_path.uses_standard_air_film();
        if standard_film_owned && let Some(declared) = bd.assembly_r_value_m2_k_w {
            validate_declared_r_above_standard_films(&bd.id, declared, standard_films)?;
        }

        // fallback_r is material-only R (no film). HPXML AssemblyEffectiveRValue
        // includes the standard films per spec, so the standard-film-bound
        // paths strip the computed standard AirFilm sum; usable explicit
        // material layers keep the legacy runtime-film subtraction so their
        // path is untouched. NominalRValue layers are already material-only. Film R
        // is added back in boundary_rc.rs for all three construction paths.
        //
        // The declared assembly R is the opaque-R precedence's winner
        // (the numeric-fixes ledger's opaque-R precedence entry): on the
        // LUT path it sets the matched row's layer resistances below, and
        // here it feeds the single-resistor fallback. On these
        // standard-film-owned paths the old `.max(1e-6)` clamp is gone: a
        // declared R that leaves no material resistance is a film-sum error,
        // not a silent near-zero.
        let material_r = match bd.assembly_r_value_m2_k_w {
            Some(r) if standard_film_owned => Some(r - standard_films),
            Some(r) => Some(r - r_film_int - r_film_ext),
            None => {
                let sum: f64 = bd.r_value_layers_m2_k_w.iter().sum();
                if sum > 0.0 { Some(sum) } else { None }
            }
        };

        // A boundary whose material layers carry a usable resistance derives
        // its resistance from them, so the 2.5 m²·K/W default is never
        // selected. A boundary with no usable R data at all takes the default.
        // The decision itself waits until the slab, LUT, and fenestration
        // resolutions below have had their chance to supply the resistance.
        let mut fallback_r = match material_r {
            Some(r) if standard_film_owned => r,
            // Paths that own their resistance keep the legacy clamp on this
            // auxiliary field; the standard-film paths above reject instead.
            Some(r) => r.max(1e-6),
            None => DEFAULT_R_M2_K_W,
        };

        // Ground-coupled slabs and below-grade foundation walls assemble real
        // construction RC layers (concrete, carpet, gypsum, insulation, and
        // the slab's whole-slab layer) without the ISO fictitious soil or
        // equivalent depth; the coupled 2D Kiva domain owns soil heat flow.
        let (precomputed_rc, precomputed_lut, precomputed_warnings) = match resistance_path {
            BoundaryResistancePath::Slab => {
                if bd.area_m2 <= 0.0 {
                    fallback_r = 0.0;
                    (Vec::new(), None, Vec::new())
                } else {
                    let resolution = slab_resolutions.get(&boundary_index).ok_or_else(|| {
                        HaresError::Dwelling(format!(
                            "slab boundary '{}' has no resolved Kiva ground input",
                            bd.id
                        ))
                    })?;
                    let layers = kiva_slab_layers(&resolution.input);
                    if layers.is_empty() {
                        fallback_r = 0.0;
                    }
                    tracing::trace!(
                        slab_id = %bd.id,
                        area_m2 = bd.area_m2,
                        exposed_perimeter_m = resolution.input.exposed_perimeter_m,
                        burial_depth_m = resolution.input.burial_depth_m,
                        rc_layer_count = layers.len(),
                        "slab Kiva 2D ground model (real RC layers, no ISO fictitious soil)"
                    );

                    (layers, None, Vec::new())
                }
            }
            BoundaryResistancePath::GroundFoundationWall => {
                let layers = foundation_wall_material_layers(bd);
                tracing::trace!(
                    wall_id = %bd.id,
                    area_m2 = bd.area_m2,
                    rc_layer_count = layers.len(),
                    "below-grade foundation wall Kiva 2D ground model (real RC layers, no ISO fictitious soil)"
                );

                (layers, None, Vec::new())
            }
            BoundaryResistancePath::TypedFoundationWall => {
                // An above-grade outdoor sibling, or an inert zero-area ground
                // wall: real typed material layers without the ISO fictitious soil.
                (foundation_wall_material_layers(bd), None, Vec::new())
            }
            BoundaryResistancePath::UsableExplicitMaterialLayers => {
                // Skip LUT when the boundary has usable explicit material
                // layers (BESTEST synthetic configs define their own layer
                // stack).
                (Vec::new(), None, Vec::new())
            }
            BoundaryResistancePath::UnusableExplicitMaterialLayersFallback => {
                // Non-empty but all-unusable material layers also skip the LUT:
                // plan_material_layers filters them out and leaves the boundary
                // on the standard-film FallbackR contract validated above.
                (Vec::new(), None, Vec::new())
            }
            BoundaryResistancePath::Fenestration => {
                // Fenestration bypasses the construction table above name
                // resolution: its resistance comes from the Window struct's
                // U-factor decomposition below, so no LUT lookup (nor name
                // resolution) runs for a window or skylight.
                (Vec::new(), None, Vec::new())
            }
            BoundaryResistancePath::LutOrFallback => {
                // The opaque-R precedence (the numeric-fixes ledger's
                // opaque-R precedence entry): by the construction and finish filters,
                // the row whose assembly R plus the computed standard film sum is
                // nearest the declared R is selected - and a declared
                // `AssemblyEffectiveRValue` then sets the matched row's resistance:
                // every layer resistance of the row is multiplied by
                // `k = (declared R - standard films) / sum(row layer
                // resistances)`, so the layers plus the standard films equal the
                // declared R in the convention the declaration and the row
                // selection speak. The row's layer capacitances are kept (they are
                // mass, not resistance). The standard films come from the
                // OpenStudio-HPXML v1.9 AirFilm table, not the weather's
                // convection-only films: the declared assembly R includes the
                // standard films per HPXML, and HARES's convection-only film sums
                // (the radiative part rides the LWR network) exceed legitimate
                // declared assembly R values - the corpus's low-R roofs and floors
                // among them - so the network's films cannot be the scaling's or
                // the error's measure.
                //
                // A same-zone (adiabatic) opaque surface must resolve a
                // construction; a silent empty layer stack would drop its
                // thermal mass without a trace. Fenestration has already
                // taken its own U-factor path above.
                let is_same_zone = matches!(exterior, ExteriorTarget::Zone(zone_idx) if zone_idx == interior_zone_idx);
                match envelope_lut {
                    Some(lut) => {
                        let boundary_name = bd.lut_boundary_name.clone().or_else(|| {
                            lut.resolve_name(
                                &bd.boundary_type,
                                Some(&interior_zone_type),
                                Some(&exterior_zone_type),
                                bd.floor_or_ceiling,
                            )
                            .map(str::to_string)
                        });
                        resolve_boundary_lut_layers(
                            &bd.id,
                            boundary_name.as_deref(),
                            bd,
                            lut,
                            standard_films,
                            policy,
                            is_same_zone,
                        )?
                    }
                    None => {
                        // A non-default partition finish has no source of truth
                        // without the construction table: its faces and core
                        // derive from the loaded `Interior Wall,Standard` rows,
                        // so an absent LUT must fail closed rather than drop
                        // the partition's thermal mass.
                        if bd.partition_finish.is_some() {
                            return Err(HaresError::Dwelling(format!(
                                "boundary '{}': a non-default partition finish requires the \
                                     envelope construction table to derive its layers, but no \
                                     envelope LUT is loaded",
                                bd.id
                            )));
                        }
                        (Vec::new(), None, Vec::new())
                    }
                }
            }
        };

        // Window / Skylight U-factor decomposition: EnergyPlus Simple Window
        // Model Step 1. Overrides fallback_r and film resistances for
        // fenestration boundaries.
        let is_fenestration = resistance_path == BoundaryResistancePath::Fenestration;
        let (fallback_r, r_film_int, r_film_ext) = if is_fenestration {
            let u_factor = building
                .fenestration(&bd.boundary_type, &bd.id)
                .and_then(|w| w.u_factor_w_m2_k);
            if let Some(u) = u_factor.filter(|&u| u > 0.0) {
                let (r_glass, r_int, r_ext) = window_u_factor_decomposition(u)?;
                // Outdoor fenestration uses the site's combined exterior film
                // (DOE-2 convection at the terrain/height-corrected local wind
                // plus linearised radiation at the site mean ambient, using the
                // programmatically supplied Boundary emittance and defaulting to
                // the 0.84 glass value like the live skin; HPXML and synthetic
                // windows currently always use the default) as the static
                // baseline; the runtime solver tracks the live film per step.
                // Step-1 Ro,w stays the rating decomposition and the inter-zone
                // exterior face film, where no outdoor film applies.
                let r_ext = if is_outdoor {
                    let site_emissivity = bd.emittance.unwrap_or(EMISSIVITY_WINDOW);
                    let h_rad_site = linearised_h_rad(
                        site_emissivity,
                        (avg_ambient_c + CELSIUS_TO_KELVIN).max(1.0),
                    );
                    1.0 / (1.0 / r_film_ext + h_rad_site)
                } else {
                    r_ext
                };
                (r_glass, r_int, r_ext)
            } else {
                return Err(HaresError::Dwelling(format!(
                    "fenestration boundary '{}' has missing or non-positive U-factor; \
                         <UFactor> must be present with a positive value per HPXML §6.5",
                    bd.id
                )));
            }
        } else {
            (fallback_r, r_film_int, r_film_ext)
        };

        // For slab-on-grade boundaries, zero the exterior film resistance.
        // The Kiva soil domain owns the slab-to-soil pathway and no
        // convective exterior film applies to the coupled interface.
        let r_film_ext = if bd.boundary_type == BoundaryType::Slab
            || (bd.boundary_type == BoundaryType::FoundationWall
                && exterior_zone_type == ZoneType::Ground)
        {
            0.0
        } else {
            r_film_ext
        };

        // Interior-facing longwave emissivity for star-mesh LWR conductance.
        // The E+ Simple Window Model Step 1 polynomial (E+ Eng.Ref
        // §Window Heat Transfer Calculations) was derived at glass thermal
        // emissivity ε = 0.84 (NFRC rating value). For total interior
        // coupling = h_si exactly, both the R_conv decomposition
        // (boundary_rc.rs) and the star-mesh radiation conductance
        // must use the same ε that was implicit in h_si. Using ε = 0.9
        // for the star-mesh would over-couple the window by
        // h_rad(0.9) − h_rad(0.84) ≈ 0.34 W/(m²·K).
        //
        // ASHRAE 140-2017 §5.3.1.9 specifies ε_ir = 0.9 for ALL interior
        // surfaces, but this applies to opaque surfaces with ε = 0.9.
        // Glass has a physical infrared emissivity of 0.84; specifying
        // 0.9 for glass LWR exchange is inconsistent with the U-factor
        // model that underlies the window boundary.
        // Reference: E+ Eng.Ref §Window Heat Transfer Calculations;
        // OCHRE Envelope.py uses ε = 0.84 for window radiation_frac.
        let interior_emissivity = if matches!(
            bd.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        ) {
            EMISSIVITY_WINDOW // 0.84 glass thermal emissivity (NFRC)
        } else if bd.has_radiant_barrier && interior_zone_type == ZoneType::Attic {
            EMISSIVITY_RADIANT_BARRIER
        } else {
            bd.emittance.unwrap_or(EMISSIVITY_DEFAULT)
        };

        // Exterior-facing longwave emissivity, used by the star-mesh exterior
        // edge when this boundary's exterior side faces another zone. OCHRE
        // applies the same emissivity rule to both faces (Envelope.py:220-228):
        // the radiant barrier's 0.05 whenever the facing zone is the Attic, and
        // the glass value for fenestration. Only the radiant-barrier zone side
        // differs from the interior value, so it keys on the exterior endpoint.
        let exterior_emissivity = bd
            .exterior_override
            .as_ref()
            .and_then(|over| over.emittance)
            .unwrap_or_else(|| {
                if matches!(
                    bd.boundary_type,
                    BoundaryType::Window | BoundaryType::Skylight
                ) {
                    EMISSIVITY_WINDOW
                } else if bd.has_radiant_barrier && exterior_zone_type == ZoneType::Attic {
                    EMISSIVITY_RADIANT_BARRIER
                } else {
                    bd.emittance.unwrap_or(EMISSIVITY_DEFAULT)
                }
            });

        // Guard: SteelFrame without geometry on LUT-miss path.
        // ASHRAE HoF 2021 Ch. 27 requires the zone method for metal
        // framing. Without explicit <StudSpacing>, <StudWidth>, or
        // <FramingFactor>, and when the pre-computed construction LUT
        // does not match, the parallel-path method (which uses softwood
        // conductivity) cannot be applied correctly. Fail loudly rather
        // than silently understate the steel thermal bridge.
        if bd.construction_type.as_deref() == Some("SteelFrame")
            && bd.framing_factor.is_none()
            && precomputed_rc.is_empty()
        {
            return Err(HaresError::Io(format!(
                "SteelFrame boundary '{}' requires explicit <StudSpacing> and <StudWidth> \
                     for the ASHRAE zone method (HoF 2021 Ch. 27); no stud geometry provided, \
                     no explicit <FramingFactor> found, and the pre-computed construction LUT \
                     did not match this assembly",
                bd.id,
            )));
        }

        // The default 2.5 m²·K/W resistance is wired only when no other
        // path supplies one: a fenestration boundary takes its U-factor
        // decomposition, a slab its real Kiva-coupled RC layers, and a LUT
        // match its row's layers. Only a positive-area, non-same-zone boundary has a
        // lumped fallback branch; assembly skips zero-area boundaries and
        // rejects an unusable same-zone stack. Deciding after all three,
        // and after the fail-closed guards above, keeps the warning and the
        // observe-mode count off boundaries that never use the default.
        let same_zone = matches!(
            exterior,
            ExteriorTarget::Zone(zone_idx) if zone_idx == interior_zone_idx
        );
        let uses_default_r = effective_area_m2 > 0.0
            && !same_zone
            && !is_fenestration
            && !matches!(
                resistance_path,
                BoundaryResistancePath::Slab | BoundaryResistancePath::GroundFoundationWall
            )
            && precomputed_rc.is_empty()
            && !has_valid_material_layers
            && material_r.is_none();
        #[cfg(feature = "observe")]
        let used_default_r = uses_default_r;
        if uses_default_r {
            tracing::warn!(
                boundary_id = %bd.id,
                "No R-value specified for boundary; applying default 2.5 m²·K/W (R-14 IP). Results may significantly understate heat loss."
            );
        }

        // Fenestration boundaries (windows, skylights) must not receive
        // pre-computed RC layers from the envelope LUT; they use the
        // Window struct's U-factor code path. Debug-build check of the
        // assembler logic.
        #[cfg(debug_assertions)]
        if matches!(
            bd.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        ) {
            debug_assert!(
                precomputed_rc.is_empty(),
                "{} boundary '{}' received pre-computed RC layers from envelope LUT; \
                     fenestration must use the Window struct U-factor path (EnergyPlus Simple \
                     Window Model Step 1), not the LUT",
                if bd.boundary_type == BoundaryType::Window {
                    "Window"
                } else {
                    "Skylight"
                },
                bd.id,
            );
        }

        let ground_driver = ground_drivers_by_boundary
            .get(&boundary_index)
            .copied()
            .unwrap_or_else(|| {
                hares_envelope::GroundDriver::legacy_kusuda(bd.foundation_depth_m.unwrap_or(0.0))
            });
        let input = BoundaryInput {
            area_m2: effective_area_m2,
            interior_zone_idx,
            exterior,
            material_layers,
            precomputed_rc,
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: fallback_r,
            r_film_interior_m2_k_w: r_film_int,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: bd.framing_factor,
            interior_emissivity,
            exterior_emissivity,
            ground_driver,
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r,
        };
        inputs.push(input);
        lut_provenance.push(precomputed_lut);
        warnings.extend(precomputed_warnings);
    }
    Ok(BoundaryConversion {
        inputs,
        lut_provenance,
        warnings,
        exterior_conditions,
        ground_domains,
    })
}

/// Single-source classification of which resistance path owns a boundary
/// during envelope conversion, shared across standard-film validation,
/// `material_r` / `fallback_r` stripping, and precomputed RC dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundaryResistancePath {
    Slab,
    GroundFoundationWall,
    TypedFoundationWall,
    Fenestration,
    UsableExplicitMaterialLayers,
    UnusableExplicitMaterialLayersFallback,
    LutOrFallback,
}

impl BoundaryResistancePath {
    /// Classify a boundary once before validation and dispatch.
    ///
    /// Fenestration is checked ahead of `material_layers` so a window or
    /// skylight always owns its U-factor decomposition even if it carries
    /// unusable layer entries. Non-empty but all-unusable material layers are
    /// separated from usable layers so they still skip the LUT while using the
    /// standard-film `FallbackR` stripping and validation contract.
    fn classify(
        bd: &hares_input::hpxml::Boundary,
        has_valid_material_layers: bool,
        exterior_zone_type: &hares_input::hpxml::ZoneType,
    ) -> Self {
        use hares_input::hpxml::BoundaryType;

        if bd.boundary_type == BoundaryType::Slab {
            Self::Slab
        } else if bd.boundary_type == BoundaryType::FoundationWall
            && *exterior_zone_type == hares_input::hpxml::ZoneType::Ground
            && bd.area_m2 > 0.0
        {
            Self::GroundFoundationWall
        } else if bd.boundary_type == BoundaryType::FoundationWall
            && bd.foundation_wall_spec.is_some()
        {
            Self::TypedFoundationWall
        } else if matches!(
            bd.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        ) {
            Self::Fenestration
        } else if !bd.material_layers.is_empty() {
            if has_valid_material_layers {
                Self::UsableExplicitMaterialLayers
            } else {
                Self::UnusableExplicitMaterialLayersFallback
            }
        } else {
            Self::LutOrFallback
        }
    }

    /// Whether this path strips and validates a declared assembly R-value in
    /// the OpenStudio-HPXML standard combined air-film convention.
    const fn uses_standard_air_film(self) -> bool {
        match self {
            Self::Slab
            | Self::GroundFoundationWall
            | Self::TypedFoundationWall
            | Self::Fenestration
            | Self::UsableExplicitMaterialLayers => false,
            Self::UnusableExplicitMaterialLayersFallback | Self::LutOrFallback => true,
        }
    }
}

/// The combined OpenStudio-HPXML v1.9 standard air-film resistance
/// [m^2*K/W] for one boundary, keyed by its actual boundary type, tilt,
/// `FloorOrCeiling`, and exterior adjacency.
pub(crate) fn standard_air_film_sum(
    bd: &hares_input::hpxml::Boundary,
    exterior_zone_type: &hares_input::hpxml::ZoneType,
) -> f64 {
    use hares_input::hpxml::building::{BoundaryType, FloorOrCeiling, ZoneType};
    use hares_physics::film_coefficients::{
        AirFilmBoundaryType, AirFilmFloorOrCeiling, StandardAirFilmBoundary,
        standard_combined_air_film_r,
    };

    let boundary_type = match bd.boundary_type {
        BoundaryType::Wall => AirFilmBoundaryType::Wall,
        BoundaryType::Roof => AirFilmBoundaryType::Roof,
        BoundaryType::Floor => AirFilmBoundaryType::Floor,
        BoundaryType::Window => AirFilmBoundaryType::Window,
        BoundaryType::Skylight => AirFilmBoundaryType::Skylight,
        BoundaryType::Door => AirFilmBoundaryType::Door,
        BoundaryType::FoundationWall => AirFilmBoundaryType::FoundationWall,
        BoundaryType::RimJoist => AirFilmBoundaryType::RimJoist,
        BoundaryType::Slab => AirFilmBoundaryType::Slab,
        BoundaryType::Other(_) => AirFilmBoundaryType::Wall,
    };
    let floor_or_ceiling = if bd.boundary_type == BoundaryType::Floor {
        Some(match bd.floor_or_ceiling {
            Some(FloorOrCeiling::Floor) => AirFilmFloorOrCeiling::Floor,
            Some(FloorOrCeiling::Ceiling) => AirFilmFloorOrCeiling::Ceiling,
            None => match bd.tilt_deg {
                Some(tilt) if tilt <= 90.0 => AirFilmFloorOrCeiling::Ceiling,
                Some(_) => AirFilmFloorOrCeiling::Floor,
                None if *exterior_zone_type == ZoneType::Attic => AirFilmFloorOrCeiling::Ceiling,
                None => AirFilmFloorOrCeiling::Floor,
            },
        })
    } else {
        None
    };
    let tilt_deg = bd.tilt_deg.unwrap_or(match bd.boundary_type {
        BoundaryType::Roof | BoundaryType::Skylight => 0.0,
        BoundaryType::Floor | BoundaryType::Slab => 180.0,
        _ => 90.0,
    });
    standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type,
        tilt_deg,
        floor_or_ceiling,
        exterior_adjacent: *exterior_zone_type == ZoneType::Outdoor,
    })
}

/// Reject a declared assembly R-value that leaves no material resistance
/// once the combined standard film sum is stripped, naming the boundary,
/// the declared R, and the film sum.
fn validate_declared_r_above_standard_films(
    boundary_id: &str,
    declared: f64,
    standard_films: f64,
) -> Result<()> {
    if !declared.is_finite() {
        return Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}' has a non-finite assembly R-value {declared}"
        )));
    }
    if declared <= standard_films {
        return Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}': the declared assembly R-value {declared} m²·K/W \
             is at or below the standard film resistance sum {standard_films} m²·K/W, so the \
             films alone leave no material resistance for the construction"
        )));
    }
    Ok(())
}

/// One slab boundary's resolved pure-SI ground inputs plus the horizontal
/// edge-insulation placement the Kiva domain boundary needs.
pub(crate) struct SlabGroundResolution {
    pub(crate) input: SlabGroundInput,
    /// Real slab build-up resistance returned by the ISO kernel (whole-slab
    /// insulation, concrete and carpet), excluding the interior film.
    pub(crate) r_floor_m2_k_w: f64,
    pub(crate) exterior_horizontal_insulation: Option<SlabEdgeInsulation>,
    pub(crate) under_slab_horizontal_insulation: Option<SlabEdgeInsulation>,
}

/// Resolve one slab boundary's pure-SI [`SlabGroundInput`] from the parsed
/// [`SlabThermalSpec`](hares_input::hpxml::SlabThermalSpec), or, for a
/// programmatic/synthetic slab that carries none, from the boundary's flat
/// fields with the OpenStudio-HPXML defaults.
///
/// The combined exterior and partial under-slab horizontal-insulation form
/// is rejected fail-closed with the same field-specific validation the ISO
/// oracle applies, and every declared field is validated through the ISO
/// kernel so malformed geometry keeps its precise error.
pub(crate) fn resolve_slab_ground_input(
    building: &Building,
    bd: &hares_input::hpxml::Boundary,
) -> std::result::Result<SlabGroundResolution, hares_physics::ground::SlabGroundError> {
    let soil_conductivity_w_m_k = building.soil_conductivity_w_m_k;
    let soil_diffusivity_m2_per_day = building.soil_diffusivity_m2_per_day;
    let mut input = match &bd.slab_spec {
        Some(spec) => {
            // Preserve every declared edge field for the kernel's fail-closed
            // validation. Filtering on positive values here would turn a
            // positive resistance with missing geometry, a negative value, or
            // a non-finite value into an uninsulated slab without an error.
            let vertical_edge_insulation = (spec.perimeter_insulation_r_m2_k_w != 0.0
                || spec.perimeter_insulation_depth_m != 0.0)
                .then_some(SlabEdgeInsulation {
                    extent_m: spec.perimeter_insulation_depth_m,
                    r_m2_k_w: spec.perimeter_insulation_r_m2_k_w,
                });
            let whole_slab_insulation_r_m2_k_w = if spec.under_slab_insulation_spans_entire_slab {
                spec.under_slab_insulation_r_m2_k_w
            } else {
                0.0
            };
            SlabGroundInput {
                area_m2: bd.area_m2,
                exposed_perimeter_m: spec.exposed_perimeter_m,
                burial_depth_m: spec.burial_depth_m,
                soil_conductivity_w_m_k,
                soil_diffusivity_m2_per_day,
                wall_thickness_m: spec.wall_thickness_m,
                slab_thickness_m: spec.thickness_m,
                carpet_fraction: spec.carpet_fraction,
                carpet_r_m2_k_w: spec.carpet_r_m2_k_w,
                whole_slab_insulation_r_m2_k_w,
                vertical_edge_insulation,
                horizontal_edge_insulation: None,
            }
        }
        None => SlabGroundInput {
            area_m2: bd.area_m2,
            exposed_perimeter_m: bd.perimeter_m.unwrap_or_else(|| 4.0 * bd.area_m2.sqrt()),
            burial_depth_m: bd.foundation_depth_m.unwrap_or(0.0),
            soil_conductivity_w_m_k,
            soil_diffusivity_m2_per_day,
            wall_thickness_m: ISO13370_DEFAULT_WALL_THICKNESS_M,
            slab_thickness_m: ISO13370_DEFAULT_SLAB_THICKNESS_M,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            // A programmatic slab declares a rated perimeter insulation
            // resistance but no edge depth, so the resistance is applied as a
            // whole-slab layer rather than an edge extent the boundary does
            // not carry.
            whole_slab_insulation_r_m2_k_w: bd.perimeter_insulation_r_m2_k_w.unwrap_or(0.0),
            vertical_edge_insulation: None,
            horizontal_edge_insulation: None,
        },
    };

    let (exterior, under_slab) = bd
        .slab_spec
        .as_ref()
        .map_or((None, None), slab_horizontal_edge_insulation_candidates);
    if let (Some(exterior), Some(under_slab)) = (exterior, under_slab) {
        // Validate both declarations so malformed geometry keeps its precise
        // field error. The reduced model has no composition rule for two
        // horizontal placements, so reject the combination rather than
        // silently discarding one of the declared layers.
        let mut under_slab_input = input;
        under_slab_input.horizontal_edge_insulation = Some(under_slab);
        iso13370_slab_ground(&under_slab_input)?;
        input.horizontal_edge_insulation = Some(exterior);
        iso13370_slab_ground(&input)?;
        return Err(
            hares_physics::ground::SlabGroundError::UnsupportedHorizontalEdgeInsulationCombination,
        );
    }
    input.horizontal_edge_insulation = exterior.or(under_slab);
    let thermal = iso13370_slab_ground(&input)?;
    Ok(SlabGroundResolution {
        input,
        r_floor_m2_k_w: thermal.r_floor_m2_k_w,
        exterior_horizontal_insulation: exterior,
        under_slab_horizontal_insulation: under_slab,
    })
}

/// The exterior and partial under-slab Annex D horizontal edge layers.
/// Every nonzero declaration is preserved for validation, including an
/// incomplete or negative one.
fn slab_horizontal_edge_insulation_candidates(
    spec: &hares_input::hpxml::SlabThermalSpec,
) -> (Option<SlabEdgeInsulation>, Option<SlabEdgeInsulation>) {
    let exterior = (spec.exterior_horizontal_insulation_r_m2_k_w != 0.0
        || spec.exterior_horizontal_insulation_width_m != 0.0)
        .then_some(SlabEdgeInsulation {
            extent_m: spec.exterior_horizontal_insulation_width_m,
            r_m2_k_w: spec.exterior_horizontal_insulation_r_m2_k_w,
        });
    let under_slab = (!spec.under_slab_insulation_spans_entire_slab
        && (spec.under_slab_insulation_r_m2_k_w != 0.0
            || spec.under_slab_insulation_width_m != 0.0))
        .then_some(SlabEdgeInsulation {
            extent_m: spec.under_slab_insulation_width_m,
            r_m2_k_w: spec.under_slab_insulation_r_m2_k_w,
        });
    (exterior, under_slab)
}

/// The exterior-to-interior precomputed RC layers for a Kiva-coupled slab.
///
/// The soil resistance lives in the coupled 2D domain, so no ISO fictitious
/// soil layer is introduced. Whole-slab insulation, when present, rides the
/// massless exterior layer on the cold side of the concrete, matching the
/// HPXML `[under-slab insulation, concrete, carpet]` stack; the concrete
/// mass stays thermally coupled to the room. A dirt crawlspace floor
/// (`slab_thickness_m == 0`) yields no capacitor, and carpet rides a massless
/// interior layer.
pub(crate) fn kiva_slab_layers(input: &SlabGroundInput) -> Vec<hares_envelope::PrecomputedRCLayer> {
    let mut layers = Vec::with_capacity(3);
    if input.whole_slab_insulation_r_m2_k_w > 0.0 {
        layers.push(hares_envelope::PrecomputedRCLayer {
            resistance_m2_k_w: input.whole_slab_insulation_r_m2_k_w,
            capacitance_kj_m2_k: 0.0,
        });
    }
    let r_concrete = if input.slab_thickness_m > 0.0 {
        input.slab_thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K
    } else {
        0.0
    };
    if r_concrete > 0.0 {
        let capacitance_kj_m2_k = hares_physics::constants::CONCRETE_DENSITY_KG_M3
            * hares_physics::constants::CONCRETE_CP_J_KG_K
            * input.slab_thickness_m
            / 1000.0;
        layers.push(hares_envelope::PrecomputedRCLayer {
            resistance_m2_k_w: r_concrete,
            capacitance_kj_m2_k,
        });
    }
    let r_carpet = input.carpet_fraction * input.carpet_r_m2_k_w;
    if r_carpet > 0.0 {
        layers.push(hares_envelope::PrecomputedRCLayer {
            resistance_m2_k_w: r_carpet,
            capacitance_kj_m2_k: 0.0,
        });
    }
    layers
}

/// One connected foundation group, or an independent wall with no slab. A
/// raw connected-space label is scoped by its modelled zone so identical
/// labels on distinct zones cannot merge their ground domains.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FoundationGroundGroup {
    Space(hares_types::ZoneRef, String),
    Zone(hares_types::ZoneRef),
    Wall(usize),
}

fn slab_ground_group(bd: &hares_input::hpxml::Boundary) -> Option<FoundationGroundGroup> {
    if let Some(space) = bd
        .slab_spec
        .as_ref()
        .and_then(|spec| spec.connected_space.as_ref())
    {
        return Some(FoundationGroundGroup::Space(
            bd.interior.clone(),
            space.clone(),
        ));
    }
    Some(FoundationGroundGroup::Zone(bd.interior.clone()))
}

fn wall_ground_group(bd: &hares_input::hpxml::Boundary) -> FoundationGroundGroup {
    if let Some(space) = bd
        .foundation_wall_spec
        .as_ref()
        .and_then(|spec| spec.connected_space.as_ref())
    {
        return FoundationGroundGroup::Space(bd.interior.clone(), space.clone());
    }
    FoundationGroundGroup::Zone(bd.interior.clone())
}

/// The solid-concrete conductivity OpenStudio-HPXML assigns to an untyped
/// foundation wall [W/(m*K)].
fn foundation_wall_concrete_conductivity_w_m_k() -> f64 {
    hares_physics::units::conductivity_btu_in_h_ft2_f_to_w_m_k(12.5)
}

/// The 8 in. solid-concrete thickness [m] used when a programmatic ground wall
/// declares no material layers.
const DEFAULT_FOUNDATION_WALL_THICKNESS_M: f64 = 0.2032;

/// The boundary members of one connected foundation group.
#[derive(Default)]
struct FoundationGroundGroupMembers {
    slabs: Vec<usize>,
    walls: Vec<usize>,
}

/// Parallel-path effective resistance across the real members of one face:
/// `A_total / sum(A_i / R_i)`. A single member returns its own `R_i`; an
/// absent face takes the ISO interior-film convention fallback.
fn effective_face_resistance(
    members: impl Iterator<Item = (f64, f64)>,
    fallback_m2_k_w: f64,
) -> f64 {
    let mut total_area = 0.0;
    let mut conductance = 0.0;
    for (area_m2, resistance_m2_k_w) in members {
        if area_m2.is_finite()
            && area_m2 > 0.0
            && resistance_m2_k_w.is_finite()
            && resistance_m2_k_w > 0.0
        {
            total_area += area_m2;
            conductance += area_m2 / resistance_m2_k_w;
        }
    }
    if total_area > 0.0 && conductance > 0.0 {
        total_area / conductance
    } else {
        fallback_m2_k_w
    }
}

/// Machine round-off envelope for comparing burial depths computed through
/// different floating-point operation orders. The parser's length-weighted
/// wall mean and this planner's below-grade area/perimeter identity each
/// perform a small multiple of `terms` rounded operations on lengths and
/// depths, so the bound scales with `f64::EPSILON`, the summed-term count,
/// and the depth scale rather than any physical metre tolerance.
fn foundation_depth_roundoff_bound_m(reference_m: f64, terms: usize) -> f64 {
    ((8 * (terms.max(1) + 1)) as f64) * f64::EPSILON * reference_m.abs()
}

/// Whether two burial depths agree within floating-point round-off, failing
/// closed on non-finite values. Exact equality is accepted first.
fn burial_depths_agree_roundoff(a_m: f64, b_m: f64, terms: usize) -> bool {
    if !a_m.is_finite() || !b_m.is_finite() {
        return false;
    }
    if a_m == b_m {
        return true;
    }
    let scale = a_m.abs().max(b_m.abs());
    (a_m - b_m).abs() <= foundation_depth_roundoff_bound_m(scale, terms)
}

/// Plan one deterministic 2D Kiva ground domain per connected foundation
/// group in boundary construction order, and map every ground-coupled slab
/// and below-grade foundation wall to its domain face driver.
fn plan_kiva_ground_domains(
    building: &Building,
    slab_resolutions: &std::collections::HashMap<usize, SlabGroundResolution>,
    soil_volumetric_heat_capacity_j_m3_k: Option<f64>,
    avg_ground_c: f64,
    local_wind_factor: f64,
) -> Result<(
    Vec<FoundationGroundDomain>,
    std::collections::HashMap<usize, hares_envelope::GroundDriver>,
)> {
    use hares_input::hpxml::BoundaryType;

    let mut group_order: Vec<FoundationGroundGroup> = Vec::new();
    let mut groups: std::collections::HashMap<FoundationGroundGroup, FoundationGroundGroupMembers> =
        std::collections::HashMap::new();
    for (index, bd) in building.boundaries.iter().enumerate() {
        if bd.boundary_type == BoundaryType::Slab && bd.area_m2 > 0.0 {
            let key = slab_ground_group(bd).unwrap_or(FoundationGroundGroup::Wall(index));
            if !groups.contains_key(&key) {
                group_order.push(key.clone());
            }
            groups.entry(key).or_default().slabs.push(index);
        } else if bd.boundary_type == BoundaryType::FoundationWall
            && bd.exterior == hares_types::ZoneRef::Ground
            && bd.area_m2 > 0.0
        {
            let key = wall_ground_group(bd);
            if !groups.contains_key(&key) {
                group_order.push(key.clone());
            }
            groups.entry(key).or_default().walls.push(index);
        }
    }

    let mut domains = Vec::with_capacity(group_order.len());
    let mut drivers = std::collections::HashMap::new();
    for (domain_index, key) in group_order.into_iter().enumerate() {
        let members = groups
            .remove(&key)
            .expect("a planned foundation group has members");
        let floor_surface_resistance_m2_k_w = effective_face_resistance(
            members.slabs.iter().map(|&index| {
                let resolution = &slab_resolutions[&index];
                (
                    resolution.input.area_m2,
                    ISO13370_R_SI_M2_K_W + resolution.r_floor_m2_k_w,
                )
            }),
            ISO13370_R_SI_M2_K_W,
        );
        let mut wall_members = Vec::with_capacity(members.walls.len());
        for &index in &members.walls {
            let bd = &building.boundaries[index];
            let (r_wall_m2_k_w, depth_m) = foundation_wall_ground_inputs(bd)?;
            wall_members.push((
                bd.area_m2,
                ISO13370_R_SI_WALL_M2_K_W + r_wall_m2_k_w,
                depth_m,
            ));
        }
        let wall_surface_resistance_m2_k_w = effective_face_resistance(
            wall_members
                .iter()
                .map(|&(area_m2, resistance_m2_k_w, _)| (area_m2, resistance_m2_k_w)),
            ISO13370_R_SI_WALL_M2_K_W,
        );
        let wall_count = members.walls.len();
        if let Some(&(_, _, first_wall_depth_m)) = wall_members.first() {
            let first_wall_index = members.walls[0];
            for (&index, &(_, _, depth_m)) in members.walls.iter().zip(&wall_members).skip(1) {
                if !burial_depths_agree_roundoff(depth_m, first_wall_depth_m, wall_count) {
                    return Err(HaresError::Dwelling(format!(
                        "connected foundation walls in one ground group disagree on burial depth: \
                         boundary '{}' has {depth_m}, while '{}' has {first_wall_depth_m}",
                        building.boundaries[index].id, building.boundaries[first_wall_index].id,
                    )));
                }
            }
        }
        let common_wall_depth_m = wall_members.first().map(|&(_, _, depth_m)| depth_m);
        let total_below_grade_wall_area_m2: f64 =
            wall_members.iter().map(|&(area_m2, _, _)| area_m2).sum();
        let (area_m2, exposed_perimeter_m, below_grade_depth_m, insulation) = if let Some(
            &first_index,
        ) =
            members.slabs.first()
        {
            let first_resolution = &slab_resolutions[&first_index];
            let first = &first_resolution.input;
            let burial_depth_m = first.burial_depth_m;
            let slab_count = members.slabs.len();
            let first_edge_insulation = (
                first.vertical_edge_insulation,
                first_resolution.exterior_horizontal_insulation,
                first_resolution.under_slab_horizontal_insulation,
            );
            let mut area_m2 = 0.0;
            let mut exposed_perimeter_m = 0.0;
            for &index in &members.slabs {
                let resolution = &slab_resolutions[&index];
                let slab = &resolution.input;
                if common_wall_depth_m.is_none()
                    && !burial_depths_agree_roundoff(
                        slab.burial_depth_m,
                        burial_depth_m,
                        slab_count,
                    )
                {
                    return Err(HaresError::Dwelling(format!(
                        "connected slabs in one foundation group disagree on burial depth: \
                         boundary '{}' has {}, while '{}' has {burial_depth_m}",
                        building.boundaries[index].id,
                        slab.burial_depth_m,
                        building.boundaries[first_index].id,
                    )));
                }
                let edge_insulation = (
                    slab.vertical_edge_insulation,
                    resolution.exterior_horizontal_insulation,
                    resolution.under_slab_horizontal_insulation,
                );
                if edge_insulation != first_edge_insulation {
                    return Err(HaresError::Dwelling(format!(
                        "connected slabs in one foundation group disagree on edge insulation: \
                             boundary '{}' differs from '{}'",
                        building.boundaries[index].id, building.boundaries[first_index].id,
                    )));
                }
                area_m2 += slab.area_m2;
                exposed_perimeter_m += slab.exposed_perimeter_m;
            }
            if let Some(wall_depth_m) = common_wall_depth_m {
                let wall_index = members.walls[0];
                for &index in &members.slabs {
                    let resolution = &slab_resolutions[&index];
                    let slab = &resolution.input;
                    let expected_depth_m =
                        wall_depth_m.min(total_below_grade_wall_area_m2 / slab.exposed_perimeter_m);
                    if !burial_depths_agree_roundoff(
                        slab.burial_depth_m,
                        expected_depth_m,
                        wall_count,
                    ) {
                        return Err(HaresError::Dwelling(format!(
                            "connected foundation wall and slab in one ground group disagree on \
                                 burial depth: boundary '{}' has {wall_depth_m}, while slab '{}' has \
                                 {} (expected {expected_depth_m} for the uniform wall depth and \
                                 exposed perimeter)",
                            building.boundaries[wall_index].id,
                            building.boundaries[index].id,
                            slab.burial_depth_m,
                        )));
                    }
                }
            }
            let wall_deepest_m = wall_members
                .iter()
                .map(|&(_, _, depth_m)| depth_m)
                .reduce(f64::max);
            let below_grade_depth_m = if wall_members.is_empty() {
                burial_depth_m
            } else {
                let slab_deepest_m = members
                    .slabs
                    .iter()
                    .map(|&index| slab_resolutions[&index].input.burial_depth_m)
                    .reduce(f64::max)
                    .unwrap_or(burial_depth_m);
                wall_deepest_m.map_or(slab_deepest_m, |depth| depth.max(slab_deepest_m))
            };
            let insulation = FoundationInsulation {
                // Whole-slab insulation stays in the slab RC stack so the
                // concrete mass remains thermally coupled to the room; edge
                // insulation is a 2D soil-domain boundary condition.
                whole_slab_r_m2_k_w: 0.0,
                vertical_edge_insulation: first.vertical_edge_insulation,
                horizontal_edge_insulation: first_resolution.exterior_horizontal_insulation,
                under_slab_horizontal_insulation: first_resolution.under_slab_horizontal_insulation,
                basement_wall_r_m2_k_w: 0.0,
            };
            (
                area_m2,
                exposed_perimeter_m,
                below_grade_depth_m,
                insulation,
            )
        } else {
            // A standalone below-grade wall group has no slab boundary to
            // supply the floor area; its horizontal wall length is the
            // exposed perimeter (area / depth), and the square-plan
            // approximation supplies the floor area.
            let mut exposed_perimeter_m = 0.0;
            let mut below_grade_depth_m: Option<f64> = None;
            for (&index, &(_, _, depth_m)) in members.walls.iter().zip(&wall_members) {
                let bd = &building.boundaries[index];
                exposed_perimeter_m += bd.area_m2 / depth_m;
                below_grade_depth_m = Some(below_grade_depth_m.map_or(depth_m, |d| d.max(depth_m)));
            }
            let below_grade_depth_m = below_grade_depth_m.ok_or_else(|| {
                HaresError::Dwelling("a ground-coupled foundation wall group is empty".to_string())
            })?;
            let half_perimeter_m = exposed_perimeter_m / 4.0;
            let area_m2 = half_perimeter_m * half_perimeter_m;
            (
                area_m2,
                exposed_perimeter_m,
                below_grade_depth_m,
                FoundationInsulation::default(),
            )
        };
        let domain = GroundDomain2DConfig {
            area_m2,
            exposed_perimeter_m,
            below_grade_depth_m,
            soil_conductivity_w_m_k: building.soil_conductivity_w_m_k,
            soil_diffusivity_m2_per_day: building.soil_diffusivity_m2_per_day,
            soil_volumetric_heat_capacity_j_m3_k,
            insulation,
            grade: GradeProperties::default(),
            mesh: MeshConfig::default(),
            initial_temperature_c: avg_ground_c,
        };
        tracing::trace!(
            domain_index,
            group = ?key,
            slab_count = members.slabs.len(),
            wall_count = members.walls.len(),
            area_m2,
            exposed_perimeter_m,
            below_grade_depth_m,
            "Kiva 2D foundation ground group"
        );
        domains.push(FoundationGroundDomain {
            domain,
            floor_surface_resistance_m2_k_w,
            wall_surface_resistance_m2_k_w,
            local_wind_factor,
        });
        for index in members.slabs {
            drivers.insert(
                index,
                hares_envelope::GroundDriver::kiva_interface(domain_index, FoundationFace::Floor),
            );
        }
        for index in members.walls {
            drivers.insert(
                index,
                hares_envelope::GroundDriver::kiva_interface(domain_index, FoundationFace::Wall),
            );
        }
    }
    Ok((domains, drivers))
}

/// The wall build-up resistance and burial depth of one ground-coupled
/// foundation wall: its typed spec, its explicit material layers, or the 8 in.
/// solid-concrete default at the legacy centroid depth `2 * foundation_depth_m`.
fn foundation_wall_ground_inputs(bd: &hares_input::hpxml::Boundary) -> super::Result<(f64, f64)> {
    let (r_wall_m2_k_w, depth_m) = if let Some(spec) = &bd.foundation_wall_spec {
        (spec.r_wall_m2_k_w(), Some(spec.depth_below_grade_m))
    } else {
        let r_wall_m2_k_w = if !bd.material_layers.is_empty() {
            bd.material_layers
                .iter()
                .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
                .sum()
        } else {
            DEFAULT_FOUNDATION_WALL_THICKNESS_M / foundation_wall_concrete_conductivity_w_m_k()
        };
        // Programmatic boundaries retain the legacy centroid convention.
        (
            r_wall_m2_k_w,
            bd.foundation_depth_m.map(|depth| 2.0 * depth),
        )
    };
    let depth_m = depth_m
        .filter(|depth| depth.is_finite() && *depth > 0.0)
        .ok_or_else(|| {
            HaresError::Dwelling(format!(
                "ground-coupled foundation wall '{}' has no positive burial depth",
                bd.id
            ))
        })?;
    Ok((r_wall_m2_k_w, depth_m))
}

/// The real material layers of a foundation wall strip, exterior to interior,
/// as precomputed RC layers.
fn foundation_wall_material_layers(
    bd: &hares_input::hpxml::Boundary,
) -> Vec<hares_envelope::PrecomputedRCLayer> {
    if let Some(spec) = &bd.foundation_wall_spec {
        return spec
            .layers
            .iter()
            .map(|layer| hares_envelope::PrecomputedRCLayer {
                resistance_m2_k_w: layer.resistance_m2_k_w,
                capacitance_kj_m2_k: layer.capacitance_kj_m2_k,
            })
            .collect();
    }
    if !bd.material_layers.is_empty() {
        return bd
            .material_layers
            .iter()
            .map(|layer| hares_envelope::PrecomputedRCLayer {
                resistance_m2_k_w: layer.thickness_m / layer.conductivity_w_m_k,
                capacitance_kj_m2_k: layer.density_kg_m3
                    * layer.specific_heat_j_kg_k
                    * layer.thickness_m
                    / 1000.0,
            })
            .collect();
    }
    let conductivity = foundation_wall_concrete_conductivity_w_m_k();
    vec![hares_envelope::PrecomputedRCLayer {
        resistance_m2_k_w: DEFAULT_FOUNDATION_WALL_THICKNESS_M / conductivity,
        capacitance_kj_m2_k: hares_physics::constants::CONCRETE_DENSITY_KG_M3
            * hares_physics::constants::CONCRETE_CP_J_KG_K
            * DEFAULT_FOUNDATION_WALL_THICKNESS_M
            / 1000.0,
    }]
}

/// Resolve one opaque boundary's precomputed RC layers from the envelope
/// LUT under `policy`, returning the layers, the selected row's provenance,
/// and the structured warnings a relaxed lookup raised.
///
/// `boundary_name` is the construction name the boundary carries or
/// resolves; `None` is an unresolved name (the caller's `resolve_name`
/// found no construction). A missing material stack and a non-finite
/// R-value (declared assembly R validated before dispatch, or a non-finite
/// `NominalRValue` layer sum here) fail closed in both policies; every other
/// lookup failure fails closed only under [`LutFilterPolicy::FailClosed`],
/// and under [`LutFilterPolicy::RelaxAndWarn`] keeps the legacy fallback and
/// reports a structured warning. A same-zone surface never falls back to an
/// empty layer stack.
fn resolve_boundary_lut_layers(
    boundary_id: &str,
    boundary_name: Option<&str>,
    bd: &hares_input::hpxml::Boundary,
    lut: &EnvelopeLookup,
    standard_films: f64,
    policy: LutFilterPolicy,
    is_same_zone: bool,
) -> Result<(
    Vec<hares_envelope::PrecomputedRCLayer>,
    Option<EnvelopeLutProvenance>,
    Vec<Warning>,
)> {
    use hares_envelope::PrecomputedRCLayer;

    let r_value = bd.assembly_r_value_m2_k_w.or_else(|| {
        let sum: f64 = bd.r_value_layers_m2_k_w.iter().sum();
        if sum > 0.0 { Some(sum) } else { None }
    });
    // Declared assembly R-values are validated before reaching this function;
    // this guards non-finite NominalRValue layer sums before an unknown or
    // unresolved construction name can turn them into a relaxed fallback.
    if let Some(value) = r_value.filter(|value| !value.is_finite()) {
        return Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}' ('{}') has a non-finite NominalRValue layer sum {value}",
            boundary_name.unwrap_or("<unresolved>")
        )));
    }

    let Some(boundary_name) = boundary_name else {
        if policy == LutFilterPolicy::FailClosed {
            return Err(HaresError::Dwelling(format!(
                "boundary '{boundary_id}': no envelope construction name resolves for this \
                 boundary; strict_envelope_lut requires a construction the table names"
            )));
        }
        if is_same_zone {
            return Err(HaresError::Dwelling(format!(
                "boundary '{boundary_id}': a same-zone (adiabatic) opaque surface resolves no \
                 envelope construction name, so it would silently drop to an empty layer stack"
            )));
        }
        return Ok((
            Vec::new(),
            None,
            vec![unresolved_name_warning(boundary_id, bd)],
        ));
    };

    // Only a declared assembly R is film-inclusive. A NominalRValue layer
    // sum is already material-only and selects against the row's material R.
    let row_selection_films = if bd.assembly_r_value_m2_k_w.is_some() {
        standard_films
    } else {
        0.0
    };
    match lut.lookup_with_standard_films(
        boundary_name,
        EnvelopeLookupFilters {
            construction_type: bd.construction_type.as_deref(),
            finish_type: bd.finish_type.as_deref(),
            insulation_details: bd.insulation_details.as_deref(),
        },
        r_value,
        row_selection_films,
        policy,
    ) {
        Ok(result) => {
            tracing::debug!(
                boundary = boundary_name,
                layers = result.layers.len(),
                matched_type = %result.provenance.row.boundary_type,
                "envelope LUT match"
            );
            let warnings = lookup_warnings(boundary_id, boundary_name, &result.provenance);
            // LUT layers are exterior→interior (OCHRE CSV convention),
            // matching boundary_rc's expected ordering. A non-default
            // partition finish derives its faces from the same loaded rows,
            // so an override of `Interior Wall,Standard` drives the default,
            // non-default, and bare-stud shapes alike.
            let mut layers = match bd.partition_finish {
                Some(finish) => {
                    derive_partition_finish_layers(boundary_id, finish, &result.layers)?
                }
                None => result
                    .layers
                    .into_iter()
                    .map(|l| PrecomputedRCLayer {
                        resistance_m2_k_w: l.resistance_m2_k_w,
                        capacitance_kj_m2_k: l.capacitance_kj_m2_k,
                    })
                    .collect(),
            };
            if let Some(declared) = bd.assembly_r_value_m2_k_w {
                let row_sum: f64 = layers.iter().map(|l| l.resistance_m2_k_w).sum();
                if row_sum > 0.0 {
                    let k = (declared - standard_films) / row_sum;
                    for layer in &mut layers {
                        layer.resistance_m2_k_w *= k;
                    }
                    tracing::debug!(
                        boundary = boundary_name,
                        row = %result.provenance.row.boundary_type,
                        declared_r_m2_k_w = declared,
                        k,
                        "opaque-R precedence: the declared assembly R scales the matched \
                         LUT row's layer resistances"
                    );
                }
            }
            Ok((layers, Some(result.provenance), warnings))
        }
        Err(err) => {
            tracing::debug!(
                boundary = boundary_name,
                construction = ?bd.construction_type,
                finish = ?bd.finish_type,
                insulation = ?bd.insulation_details,
                r_value = ?r_value,
                error = %err,
                "envelope LUT lookup miss"
            );
            // A missing material stack and a non-finite declared R-value
            // fail closed in both policies: there is no legacy fallback for
            // a row whose materials the table does not carry.
            if matches!(
                err,
                EnvelopeLookupError::MissingMaterials { .. }
                    | EnvelopeLookupError::InvalidRValue { .. }
            ) || policy == LutFilterPolicy::FailClosed
            {
                return Err(HaresError::Dwelling(format!(
                    "boundary '{boundary_id}': {err}"
                )));
            }
            if is_same_zone {
                return Err(HaresError::Dwelling(format!(
                    "boundary '{boundary_id}': no envelope LUT construction matches \
                     '{boundary_name}' for a same-zone (adiabatic) surface; the surface would \
                     silently drop to an empty layer stack ({err})"
                )));
            }
            Ok((
                Vec::new(),
                None,
                vec![unknown_boundary_warning(boundary_id, boundary_name)],
            ))
        }
    }
}

/// The structured warnings a relaxed LUT lookup raises: one per unmatched
/// filter and one per ambiguous selection, each naming the HPXML boundary,
/// the construction name, the filter or tie context, and the selected CSV
/// line and boundary type.
fn lookup_warnings(
    boundary_id: &str,
    boundary_name: &str,
    provenance: &EnvelopeLutProvenance,
) -> Vec<Warning> {
    let row = &provenance.row;
    let selected = format!("selected CSV line {} ({})", row.csv_line, row.boundary_type);
    let mut warnings = Vec::new();
    for outcome in &provenance.filter_outcomes {
        if let FilterOutcome::NoMatch {
            column,
            requested,
            available_in_scope,
        } = outcome
        {
            warnings.push(Warning::new(
                "envelope",
                format!(
                    "envelope_lut.unmatched_filter: boundary '{boundary_id}' \
                     ('{boundary_name}'): the {column:?} filter '{requested}' matched no row; \
                     available values are {available_in_scope:?}; {selected}"
                ),
            ));
        }
    }
    match &provenance.selection {
        RowSelection::AmbiguousLastRow { candidate_rows } => warnings.push(Warning::new(
            "envelope",
            format!(
                "envelope_lut.ambiguous_rows: boundary '{boundary_id}' ('{boundary_name}'): \
                 {} candidate rows matched with no R hint; {selected}; candidate CSV lines {:?}",
                candidate_rows.len(),
                candidate_rows
                    .iter()
                    .map(|row| row.csv_line)
                    .collect::<Vec<_>>()
            ),
        )),
        RowSelection::AmbiguousRTie {
            target_r_m2_k_w,
            delta_r_m2_k_w,
            tied_rows,
        } => warnings.push(Warning::new(
            "envelope",
            format!(
                "envelope_lut.ambiguous_r_tie: boundary '{boundary_id}' ('{boundary_name}'): \
                 nearest-R tie at target {target_r_m2_k_w} m²·K/W (delta {delta_r_m2_k_w}); \
                 {selected}; tied CSV lines {:?}",
                tied_rows.iter().map(|row| row.csv_line).collect::<Vec<_>>()
            ),
        )),
        RowSelection::HighRMinimalFallback {
            requested_r_m2_k_w,
            clamped_target_r_m2_k_w,
            bypassed_filters,
        } => warnings.push(Warning::new(
            "envelope",
            format!(
                "envelope_lut.high_r_minimal_fallback: boundary '{boundary_id}' \
                 ('{boundary_name}'): the declared R {requested_r_m2_k_w} m²·K/W is at or \
                 above the minimal threshold and was clamped to {clamped_target_r_m2_k_w} \
                 m²·K/W, bypassing filters {bypassed_filters:?}; {selected}"
            ),
        )),
        _ => {}
    }
    warnings
}

/// The structured warning for a relaxed lookup whose construction name is not
/// in the table. Under [`LutFilterPolicy::RelaxAndWarn`] the lookup relaxes
/// every other failure internally, and a missing material stack or non-finite
/// R-value fails closed before this point, so an unknown construction name is
/// the only error the relaxed fallback reports.
fn unknown_boundary_warning(boundary_id: &str, boundary_name: &str) -> Warning {
    Warning::new(
        "envelope",
        format!(
            "envelope_lut.unknown_boundary: boundary '{boundary_id}': no envelope LUT \
             construction is named '{boundary_name}'"
        ),
    )
}

/// The structured warning for a boundary whose construction name does not
/// resolve under the relaxed policy.
fn unresolved_name_warning(boundary_id: &str, bd: &hares_input::hpxml::Boundary) -> Warning {
    Warning::new(
        "envelope",
        format!(
            "envelope_lut.unresolved_boundary_name: boundary '{boundary_id}': no envelope LUT \
             construction name resolves for boundary type {:?} with interior zone {} and \
             exterior zone {}",
            bd.boundary_type, bd.interior, bd.exterior
        ),
    )
}

#[cfg(test)]
mod tests {
    use hares_input::RowSelection;
    use hares_input::hpxml::{Boundary, BoundaryType, Zone, ZoneType};
    use hares_types::HaresError;

    use super::super::conversions::tests::{load_defaults_store, minimal_building};
    use hares_physics::constants::{CELSIUS_TO_KELVIN, linearised_h_rad};
    use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};

    use super::{
        BoundaryConversion, BoundaryConversionSite, DEFAULT_R_M2_K_W, EMISSIVITY_DEFAULT,
        EMISSIVITY_RADIANT_BARRIER, EMISSIVITY_WINDOW, Result, convert_building_boundaries,
        convert_building_boundaries_with_site,
    };

    const LUT_BOUNDARY_TYPES_HEADER: &str = "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n";
    const LUT_MATERIALS_HEADER: &str =
        "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n";

    /// A defaults store whose two envelope construction CSVs are the given
    /// synthetic tables and whose remaining files are the shipped defaults
    /// (symlinked, so the tree is not copied).
    #[cfg(unix)]
    fn lut_store(
        boundary_types: &str,
        materials: &str,
    ) -> (tempfile::TempDir, hares_input::DefaultsStore) {
        use std::os::unix::fs::symlink;

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python/hares/defaults");
        let dir = tempfile::tempdir().expect("temp dir");
        for entry in std::fs::read_dir(&base).expect("the defaults tree reads") {
            let entry = entry.expect("entry");
            if entry.file_name().to_str() == Some("envelope") {
                continue;
            }
            symlink(entry.path(), dir.path().join(entry.file_name()))
                .expect("symlink the defaults entry");
        }
        let envelope = dir.path().join("envelope");
        std::fs::create_dir(&envelope).expect("create the envelope dir");
        for entry in std::fs::read_dir(base.join("envelope")).expect("the envelope dir reads") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            let src = entry.path();
            match name.to_str() {
                Some("Envelope Boundary Types.csv") => {
                    std::fs::write(
                        envelope.join(&name),
                        format!("{LUT_BOUNDARY_TYPES_HEADER}{boundary_types}"),
                    )
                    .expect("the boundary types CSV writes");
                }
                Some("Envelope Materials.csv") => {
                    std::fs::write(
                        envelope.join(&name),
                        format!("{LUT_MATERIALS_HEADER}{materials}"),
                    )
                    .expect("the materials CSV writes");
                }
                _ => {
                    symlink(&src, envelope.join(&name)).expect("symlink the envelope entry");
                }
            }
        }
        let store =
            hares_input::DefaultsStore::load(dir.path()).expect("the synthetic defaults load");
        (dir, store)
    }

    fn conditioned_zone() -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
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

    /// An exterior opaque wall whose construction name is `lut_name` (or, when
    /// `None`, resolved through the table's name map).
    fn lut_wall(id: &str, lut_name: Option<&str>) -> Boundary {
        Boundary {
            exterior_override: None,
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            lut_boundary_name: lut_name.map(str::to_string),
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    fn convert_single(
        boundary: Boundary,
        store: &hares_input::DefaultsStore,
        policy: hares_input::LutFilterPolicy,
    ) -> Result<BoundaryConversion> {
        let building = minimal_building(vec![conditioned_zone()], vec![boundary]);
        convert_building_boundaries(&building, 1, store, 2.0, 10.0, 10.0, policy)
    }

    fn assert_envelope_warning(warning: &hares_types::Warning, prefix: &str) {
        assert_eq!(warning.source.as_ref(), "envelope");
        assert!(
            warning.message.starts_with(prefix),
            "the warning must carry the stable {prefix} event code, got {}",
            warning.message
        );
    }

    fn wall_exterior_standard_films() -> f64 {
        hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Wall,
                tilt_deg: 90.0,
                floor_or_ceiling: None,
                exterior_adjacent: true,
            },
        )
    }

    /// The production boundary assembly maps each boundary's actual type,
    /// tilt, FloorOrCeiling, and exterior adjacency to the OpenStudio-HPXML
    /// v1.9 standard film sum, and the RCPath::FallbackR material resistance
    /// strips that sum from the declared assembly R.
    #[test]
    fn standard_air_film_mapping_reaches_fallback_material_r() {
        use hares_input::hpxml::building::FloorOrCeiling;

        let store = load_defaults_store();
        let mut attic = conditioned_zone();
        attic.key = hares_types::ZoneKey::from("attic");
        attic.kind = hares_types::SpaceKind::Attic;
        attic.conditioning = hares_types::Conditioning::Unconditioned;
        let mut garage = conditioned_zone();
        garage.key = hares_types::ZoneKey::from("garage");
        garage.kind = hares_types::SpaceKind::Garage;
        garage.conditioning = hares_types::Conditioning::Unconditioned;

        let mut interzone_wall = lut_wall("interzone-wall", Some("No Such Wall"));
        interzone_wall.exterior = hares_types::ZoneRef::modelled("garage");
        interzone_wall.assembly_r_value_m2_k_w = Some(10.0);

        let mut attic_ceiling = lut_wall("attic-ceiling", Some("No Such Floor"));
        attic_ceiling.boundary_type = BoundaryType::Floor;
        attic_ceiling.exterior = hares_types::ZoneRef::modelled("attic");
        attic_ceiling.floor_or_ceiling = Some(FloorOrCeiling::Ceiling);
        attic_ceiling.tilt_deg = Some(0.0);
        attic_ceiling.assembly_r_value_m2_k_w = Some(10.0);

        let mut floor_over_garage = lut_wall("floor-over-garage", Some("No Such Floor"));
        floor_over_garage.boundary_type = BoundaryType::Floor;
        floor_over_garage.exterior = hares_types::ZoneRef::modelled("garage");
        floor_over_garage.floor_or_ceiling = Some(FloorOrCeiling::Floor);
        floor_over_garage.tilt_deg = Some(180.0);
        floor_over_garage.assembly_r_value_m2_k_w = Some(10.0);

        let mut flat_roof = lut_wall("flat-roof", Some("No Such Roof"));
        flat_roof.boundary_type = BoundaryType::Roof;
        flat_roof.exterior = hares_types::ZoneRef::Outdoor;
        flat_roof.tilt_deg = Some(0.0);
        flat_roof.assembly_r_value_m2_k_w = Some(10.0);

        let mut sloped_roof = lut_wall("sloped-roof", Some("No Such Roof"));
        sloped_roof.boundary_type = BoundaryType::Roof;
        sloped_roof.exterior = hares_types::ZoneRef::Outdoor;
        sloped_roof.tilt_deg = Some(libm::atan(6.0 / 12.0).to_degrees());
        sloped_roof.assembly_r_value_m2_k_w = Some(10.0);

        let mut exterior_wall = lut_wall("exterior-wall", Some("No Such Wall"));
        exterior_wall.assembly_r_value_m2_k_w = Some(10.0);

        let mut parking_garage = conditioned_zone();
        parking_garage.key = hares_types::ZoneKey::from("garage");
        parking_garage.kind = hares_types::SpaceKind::Garage;
        parking_garage.conditioning = hares_types::Conditioning::Unconditioned;

        let cases = [
            (
                "exterior wall",
                exterior_wall,
                vec![conditioned_zone()],
                0.15445,
                5e-6,
            ),
            (
                "inter-zone wall",
                interzone_wall,
                vec![conditioned_zone(), garage.clone()],
                0.23951,
                5e-6,
            ),
            (
                "attic ceiling",
                attic_ceiling,
                vec![conditioned_zone(), attic],
                0.26945,
                5e-6,
            ),
            (
                "floor over garage",
                floor_over_garage,
                vec![conditioned_zone(), parking_garage],
                0.32404,
                5e-6,
            ),
            (
                "flat roof",
                flat_roof,
                vec![conditioned_zone()],
                0.16942,
                5e-6,
            ),
            (
                "6:12 sloped roof",
                sloped_roof,
                vec![conditioned_zone()],
                0.160288,
                5e-7,
            ),
        ];
        for (label, boundary, zones, expected_films, tolerance) in cases {
            let declared = boundary
                .assembly_r_value_m2_k_w
                .expect("the case declares an assembly R");
            let id = boundary.id.clone();
            let n_zones = zones.len();
            let building = minimal_building(zones, vec![boundary]);
            let conversion = convert_building_boundaries(
                &building,
                n_zones,
                &store,
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .unwrap_or_else(|err| panic!("{label}: conversion failed: {err}"));
            let input = &conversion.inputs[0];
            assert!(
                input.precomputed_rc.is_empty(),
                "{label}: an unknown construction name leaves the FallbackR path"
            );
            let expected_fallback = declared - expected_films;
            assert!(
                (input.fallback_r_m2_k_w - expected_fallback).abs() <= tolerance,
                "{label} ('{id}'): fallback_r must be {declared} - {expected_films} = \
                 {expected_fallback}, got {}",
                input.fallback_r_m2_k_w
            );
        }
    }

    /// A declared assembly R-value passes the boundary's computed standard
    /// air-film sum into production LUT row selection and layer scaling. With
    /// candidate rows at 1.0 and 1.6 and declared R = 1.5, an inter-zone wall
    /// film sum of 0.23951 places the material target at 1.26049 (closer to
    /// TypeA at 1.0 than TypeB at 1.6), whereas zero films or the legacy
    /// 0.1585 wall constant would select TypeB.
    #[cfg(unix)]
    #[test]
    fn declared_r_interzone_wall_selects_lut_row_using_standard_films() {
        let (_guard, store) = lut_store(
            "Test Wall,TypeA,,,,1.0\nTest Wall,TypeB,,,,1.6\n",
            "Test Wall,TypeA,1.0,10.0\nTest Wall,TypeB,1.6,20.0\n",
        );
        let mut garage = conditioned_zone();
        garage.key = hares_types::ZoneKey::from("garage");
        garage.kind = hares_types::SpaceKind::Garage;
        garage.conditioning = hares_types::Conditioning::Unconditioned;

        let mut boundary = lut_wall("declared-r-interzone-wall", Some("Test Wall"));
        boundary.exterior = hares_types::ZoneRef::modelled("garage");
        boundary.assembly_r_value_m2_k_w = Some(1.5);

        let building = minimal_building(vec![conditioned_zone(), garage], vec![boundary]);
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::FailClosed,
        )
        .expect("declared assembly R selects the nearest row under standard films");

        let standard_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Wall,
                tilt_deg: 90.0,
                floor_or_ceiling: None,
                exterior_adjacent: false,
            },
        );
        assert!(
            (standard_films - 0.23951).abs() < 5e-6,
            "inter-zone vertical wall standard films should match 0.23951, got {standard_films}"
        );

        let provenance = conversion.lut_provenance[0]
            .as_ref()
            .expect("the declared-R lookup selects a row");
        assert_eq!(provenance.row.boundary_type, "TypeA");
        assert!(matches!(
            provenance.selection,
            RowSelection::NearestR { .. }
        ));
        assert_eq!(conversion.inputs[0].precomputed_rc.len(), 1);
        assert_eq!(
            conversion.inputs[0].precomputed_rc[0]
                .resistance_m2_k_w
                .to_bits(),
            (1.5 - standard_films).to_bits()
        );
        assert_eq!(
            conversion.inputs[0].precomputed_rc[0].capacitance_kj_m2_k,
            10.0
        );
    }

    /// Declared assembly R strips the ceiling standard film sum for a Floor
    /// boundary without an explicit `floor_or_ceiling` when either its tilt is
    /// horizontal ceiling (`tilt_deg = 0`) or it is tiltless and attic-adjacent,
    /// while a tiltless non-attic Floor defaults to the floor film sum.
    #[cfg(unix)]
    #[test]
    fn declared_r_floor_orientation_defaults_without_explicit_floor_or_ceiling() {
        let (_guard, store) = lut_store("Test Floor,TypeA,,,,2.0\n", "Test Floor,TypeA,2.0,15.0\n");

        let ceiling_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Floor,
                tilt_deg: 0.0,
                floor_or_ceiling: Some(
                    hares_physics::film_coefficients::AirFilmFloorOrCeiling::Ceiling,
                ),
                exterior_adjacent: false,
            },
        );
        let floor_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Floor,
                tilt_deg: 180.0,
                floor_or_ceiling: Some(
                    hares_physics::film_coefficients::AirFilmFloorOrCeiling::Floor,
                ),
                exterior_adjacent: false,
            },
        );
        assert!((ceiling_films - 0.26945).abs() < 5e-6);
        assert!((floor_films - 0.32404).abs() < 5e-6);

        let cases = [
            (
                "implicit horizontal ceiling by tilt",
                ZoneType::Garage,
                Some(0.0),
                ceiling_films,
            ),
            (
                "tiltless attic-adjacent floor defaults to ceiling",
                ZoneType::Attic,
                None,
                ceiling_films,
            ),
            (
                "tiltless non-attic floor defaults to floor",
                ZoneType::Garage,
                None,
                floor_films,
            ),
        ];

        for (label, exterior_zone, tilt_deg, expected_films) in cases {
            let mut other_zone = conditioned_zone();
            match &exterior_zone {
                ZoneType::Attic => {
                    other_zone.key = hares_types::ZoneKey::from("attic");
                    other_zone.kind = hares_types::SpaceKind::Attic;
                    other_zone.conditioning = hares_types::Conditioning::Unconditioned;
                }
                ZoneType::Garage => {
                    other_zone.key = hares_types::ZoneKey::from("garage");
                    other_zone.kind = hares_types::SpaceKind::Garage;
                    other_zone.conditioning = hares_types::Conditioning::Unconditioned;
                }
                other => panic!("{other:?} is not a modelled zone type"),
            }

            let mut boundary = lut_wall("floor-orientation-case", Some("Test Floor"));
            boundary.boundary_type = BoundaryType::Floor;
            boundary.exterior = match exterior_zone {
                ZoneType::Attic => hares_types::ZoneRef::modelled("attic"),
                ZoneType::Garage => hares_types::ZoneRef::modelled("garage"),
                other => panic!("{other:?} is not a modelled zone type"),
            };
            boundary.floor_or_ceiling = None;
            boundary.tilt_deg = tilt_deg;
            boundary.assembly_r_value_m2_k_w = Some(10.0);

            let building = minimal_building(vec![conditioned_zone(), other_zone], vec![boundary]);
            let conversion = convert_building_boundaries(
                &building,
                2,
                &store,
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::FailClosed,
            )
            .unwrap_or_else(|err| panic!("{label}: conversion failed: {err}"));

            let expected_material_r = 10.0 - expected_films;
            let input = &conversion.inputs[0];
            assert_eq!(input.precomputed_rc.len(), 1, "{label}");
            assert!(
                (input.precomputed_rc[0].resistance_m2_k_w - expected_material_r).abs() < 1e-12,
                "{label}: scaled LUT layer must match {expected_material_r}, got {}",
                input.precomputed_rc[0].resistance_m2_k_w
            );
            assert_eq!(
                input.fallback_r_m2_k_w.to_bits(),
                expected_material_r.to_bits(),
                "{label}: fallback_r must strip the same standard film sum"
            );
        }
    }

    /// Nominal layer R-values are material-only, so they select the LUT row
    /// by its material assembly R without adding the standard film sum.
    #[cfg(unix)]
    #[test]
    fn nominal_r_layers_select_lut_rows_without_adding_standard_films() {
        let (_guard, store) = lut_store(
            "Test Wall,TypeA,,,,1.0\nTest Wall,TypeB,,,,1.6\n",
            "Test Wall,TypeA,1.0,10.0\nTest Wall,TypeB,1.6,20.0\n",
        );
        let mut boundary = lut_wall("nominal-r-wall", Some("Test Wall"));
        boundary.r_value_layers_m2_k_w = vec![1.4];

        let conversion = convert_single(boundary, &store, hares_input::LutFilterPolicy::FailClosed)
            .expect("nominal layer R-values select a construction");

        let provenance = conversion.lut_provenance[0]
            .as_ref()
            .expect("the nominal-R lookup selects a row");
        assert_eq!(provenance.row.boundary_type, "TypeB");
        assert_eq!(conversion.inputs[0].precomputed_rc.len(), 1);
        assert_eq!(
            conversion.inputs[0].precomputed_rc[0].resistance_m2_k_w,
            1.6
        );
        assert_eq!(
            conversion.inputs[0].precomputed_rc[0].capacitance_kj_m2_k,
            20.0
        );
    }

    /// Nominal layer R-values remain material-only on the single-resistance
    /// fallback, with no standard-film subtraction or default resistance.
    #[test]
    fn nominal_r_layers_fallback_stays_material_only() {
        let store = load_defaults_store();
        let mut boundary = lut_wall("nominal-r-fallback", Some("No Such Wall"));
        boundary.r_value_layers_m2_k_w = vec![0.6, 0.8];

        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("nominal layer R-values supply the fallback resistance");

        assert!(conversion.inputs[0].precomputed_rc.is_empty());
        assert_eq!(
            conversion.inputs[0].fallback_r_m2_k_w.to_bits(),
            (0.6_f64 + 0.8).to_bits()
        );
        assert_ne!(conversion.inputs[0].fallback_r_m2_k_w, DEFAULT_R_M2_K_W);
    }

    /// A declared assembly R at or below the standard film sum leaves no
    /// material resistance and fails closed naming the boundary, the declared
    /// R, and the film sum on both the LUT and FallbackR paths.
    #[cfg(unix)]
    #[test]
    fn declared_r_at_or_below_standard_films_fails_closed_on_both_paths() {
        let films = wall_exterior_standard_films();
        let declared = films;
        let (guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        for policy in [
            hares_input::LutFilterPolicy::RelaxAndWarn,
            hares_input::LutFilterPolicy::FailClosed,
        ] {
            let mut lut_boundary = lut_wall("lut-wall", Some("Test Wall"));
            lut_boundary.assembly_r_value_m2_k_w = Some(declared);
            let err = convert_single(lut_boundary, &store, policy)
                .expect_err("a declared R at the standard film sum must fail on the LUT path");
            let message = err.to_string();
            for needle in [
                "lut-wall".to_string(),
                format!("{declared}"),
                format!("{films}"),
            ] {
                assert!(
                    message.contains(&needle),
                    "LUT error must name {needle}, got: {message}"
                );
            }
        }

        let mut fallback_boundary = lut_wall("fallback-wall", Some("No Such Wall"));
        fallback_boundary.assembly_r_value_m2_k_w = Some(declared);
        let err = convert_single(
            fallback_boundary,
            &store,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a declared R at the standard film sum must fail on the FallbackR path");
        drop(guard);
        let message = err.to_string();
        for needle in [
            "fallback-wall".to_string(),
            format!("{declared}"),
            format!("{films}"),
        ] {
            assert!(
                message.contains(&needle),
                "FallbackR error must name {needle}, got: {message}"
            );
        }
    }

    /// Unusable material layers do not own the RC material-layer path. The
    /// resulting FallbackR path strips the standard films and rejects every
    /// declared R that cannot produce a positive finite material resistance.
    #[test]
    fn fallback_r_with_unusable_material_layers_uses_standard_film_contract() {
        let store = load_defaults_store();
        let films = wall_exterior_standard_films();
        let boundary = |id: &str, declared: f64| {
            let mut boundary = lut_wall(id, Some("No Such Wall"));
            boundary.assembly_r_value_m2_k_w = Some(declared);
            boundary
                .material_layers
                .push(hares_input::hpxml::MaterialLayer {
                    thickness_m: 0.02,
                    conductivity_w_m_k: 0.0,
                    density_kg_m3: 545.0,
                    specific_heat_j_kg_k: 1215.0,
                });
            boundary
        };

        let declared = 3.5;
        let conversion = convert_single(
            boundary("unusable-layer-wall", declared),
            &store,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("a positive declared material R converts through FallbackR");
        assert!(conversion.inputs[0].precomputed_rc.is_empty());
        assert_eq!(
            conversion.inputs[0].fallback_r_m2_k_w.to_bits(),
            (declared - films).to_bits(),
            "an unusable layer leaves the standard-film FallbackR path"
        );

        for (index, declared) in [films, f64::NAN, f64::INFINITY, f64::NEG_INFINITY]
            .into_iter()
            .enumerate()
        {
            let id = format!("invalid-fallback-r-{index}");
            let err = convert_single(
                boundary(&id, declared),
                &store,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("FallbackR requires a positive finite declared material R");
            let message = err.to_string();
            assert!(message.contains(&id), "the error names {id}: {message}");
            assert!(
                message.contains(&format!("{declared}")),
                "the error names the declared R {declared}: {message}"
            );
        }
    }

    /// A slab without a resolved tilt takes the horizontal film its
    /// buoyancy threshold needs. Non-slab boundaries keep their established
    /// film conversion, including a programmatic attic floor without a
    /// resolved tilt and with `FloorOrCeiling = ceiling`.
    #[test]
    fn implicit_tilt_films_are_slab_scoped() {
        use hares_input::hpxml::building::FloorOrCeiling;

        let store = load_defaults_store();

        let mut slab = lut_wall("tiltless-slab", None);
        slab.boundary_type = BoundaryType::Slab;
        slab.exterior = hares_types::ZoneRef::Ground;
        slab.tilt_deg = None;
        let conversion = convert_single(slab, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
            .expect("the tiltless slab converts");
        assert!(
            (conversion.inputs[0].r_film_interior_m2_k_w - 1.0 / 0.948).abs() < 1e-12,
            "a slab without a declared tilt takes the horizontal reduced film, got {}",
            conversion.inputs[0].r_film_interior_m2_k_w
        );

        let mut attic_floor = lut_wall("tiltless-attic-floor", None);
        attic_floor.boundary_type = BoundaryType::Floor;
        attic_floor.exterior = hares_types::ZoneRef::modelled("attic");
        attic_floor.floor_or_ceiling = Some(FloorOrCeiling::Ceiling);
        attic_floor.tilt_deg = None;
        let mut attic = conditioned_zone();
        attic.key = hares_types::ZoneKey::from("attic");
        attic.kind = hares_types::SpaceKind::Attic;
        attic.conditioning = hares_types::Conditioning::Unconditioned;
        let building = minimal_building(vec![conditioned_zone(), attic], vec![attic_floor]);
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the tiltless attic floor converts");
        assert!(
            (conversion.inputs[0].r_film_interior_m2_k_w - 1.0 / 3.076).abs() < 1e-12,
            "the non-slab attic floor keeps its established film, got {}",
            conversion.inputs[0].r_film_interior_m2_k_w
        );

        let mut wall = lut_wall("tiltless-wall", None);
        wall.tilt_deg = None;
        let conversion = convert_single(wall, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
            .expect("the tiltless wall converts");
        assert!(
            (conversion.inputs[0].r_film_interior_m2_k_w - 1.0 / 3.076).abs() < 1e-12,
            "a wall without a declared tilt keeps the vertical film, got {}",
            conversion.inputs[0].r_film_interior_m2_k_w
        );
    }

    /// Programmatic tiltless outdoor roofs and floors must use the same
    /// horizontal orientation (`0` / `180` deg, matching `interior_face_tilt`)
    /// for their static exterior film baseline as the live DOE-2 solver does,
    /// while preserving the established interior film default.
    #[test]
    fn programmatic_tiltless_outdoor_roof_and_floor_use_live_orientation_for_exterior_film() {
        use hares_physics::film_coefficients::{ZoneLabel, film_resistances};

        let store = load_defaults_store();
        let avg_wind = 3.0;
        let avg_ambient = 10.0;
        let avg_ground = 10.0;

        for (id, boundary_type, expected_ext_tilt) in [
            ("tiltless-outdoor-roof", BoundaryType::Roof, 0.0),
            ("tiltless-outdoor-floor", BoundaryType::Floor, 180.0),
        ] {
            let mut bd = lut_wall(id, None);
            bd.assembly_r_value_m2_k_w = Some(4.0);
            bd.boundary_type = boundary_type;
            bd.exterior = hares_types::ZoneRef::Outdoor;
            bd.tilt_deg = None;
            let building = minimal_building(vec![conditioned_zone()], vec![bd]);
            let conversion = convert_building_boundaries(
                &building,
                1,
                &store,
                avg_wind,
                avg_ambient,
                avg_ground,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("tiltless outdoor boundary converts");
            let cond = &conversion.exterior_conditions[0];
            let (_, expected_r_ext) = film_resistances(
                expected_ext_tilt,
                ZoneLabel::Conditioned,
                ZoneLabel::Outdoor,
                avg_wind * cond.local_wind_factor,
                avg_ground,
                avg_ambient,
                cond.roughness,
            );
            let (_, vertical_r_ext) = film_resistances(
                90.0,
                ZoneLabel::Conditioned,
                ZoneLabel::Outdoor,
                avg_wind * cond.local_wind_factor,
                avg_ground,
                avg_ambient,
                cond.roughness,
            );
            assert_ne!(
                expected_r_ext.to_bits(),
                vertical_r_ext.to_bits(),
                "{id}: test setup must distinguish horizontal from vertical exterior film"
            );
            assert_eq!(
                conversion.inputs[0].r_film_exterior_m2_k_w.to_bits(),
                expected_r_ext.to_bits(),
                "{id}: static exterior film must match live orientation ({expected_ext_tilt} deg)"
            );
            assert!(
                (conversion.inputs[0].r_film_interior_m2_k_w - 1.0 / 3.076).abs() < 1e-12,
                "{id}: established non-slab interior film default must remain preserved, got {}",
                conversion.inputs[0].r_film_interior_m2_k_w
            );
        }
    }

    /// Invalid exterior optics and wind factors are rejected during boundary
    /// conversion with the owning boundary and field named.
    #[test]
    fn invalid_boundary_exterior_override_optics_and_wind_factor_are_rejected() {
        use hares_input::hpxml::BoundaryExteriorOverride;

        let store = load_defaults_store();
        for (field, value) in [
            ("solar_absorptance", -0.1),
            ("solar_absorptance", 1.1),
            ("solar_absorptance", f64::NAN),
            ("solar_absorptance", f64::INFINITY),
            ("emittance", -0.1),
            ("emittance", 1.1),
            ("emittance", f64::NAN),
            ("emittance", f64::INFINITY),
            ("wind_factor", -1.0),
            ("wind_factor", f64::NAN),
            ("wind_factor", f64::INFINITY),
        ] {
            let mut bd = lut_wall("invalid-override", None);
            bd.exterior = hares_types::ZoneRef::Outdoor;
            let overrides = match field {
                "solar_absorptance" => BoundaryExteriorOverride {
                    solar_absorptance: Some(value),
                    emittance: None,
                    roughness: None,
                    wind_factor: None,
                },
                "emittance" => BoundaryExteriorOverride {
                    solar_absorptance: None,
                    emittance: Some(value),
                    roughness: None,
                    wind_factor: None,
                },
                "wind_factor" => BoundaryExteriorOverride {
                    solar_absorptance: None,
                    emittance: None,
                    roughness: None,
                    wind_factor: Some(value),
                },
                _ => unreachable!("field table is exhaustive"),
            };
            bd.exterior_override = Some(overrides);
            let err = convert_single(bd, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect_err("invalid boundary exterior override must be rejected")
                .to_string();
            assert!(
                err.contains("invalid-override"),
                "names the boundary: {err}"
            );
            assert!(err.contains(field), "names the field {field}: {err}");
            assert!(
                err.contains("must be finite"),
                "names the finite boundary for {field}: {err}"
            );
        }
    }

    /// separate exterior optics into the converted boundary input.
    #[test]
    fn raised_floor_exterior_override_zeroes_static_wind_and_sets_roughness() {
        use hares_input::hpxml::BoundaryExteriorOverride;
        use hares_physics::film_coefficients::{ZoneLabel, film_resistances};

        let store = load_defaults_store();
        let avg_wind = 4.0;
        let avg_ambient = 10.0;
        let avg_ground = 10.0;
        let mut bd = lut_wall("raised-floor", None);
        bd.boundary_type = BoundaryType::Floor;
        bd.tilt_deg = Some(180.0);
        bd.assembly_r_value_m2_k_w = Some(4.0);
        bd.exterior = hares_types::ZoneRef::Outdoor;
        bd.emittance = Some(0.9);
        bd.exterior_override = Some(BoundaryExteriorOverride {
            solar_absorptance: Some(0.0),
            emittance: Some(0.5),
            roughness: Some(SurfaceRoughness::Rough),
            wind_factor: Some(0.0),
        });
        let building = minimal_building(vec![conditioned_zone()], vec![bd]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &store,
            avg_wind,
            avg_ambient,
            avg_ground,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("raised-floor boundary converts");
        let cond = &conversion.exterior_conditions[0];
        assert_eq!(
            cond.local_wind_factor, 0.0,
            "the exterior override zeroes the resolved local wind factor"
        );
        assert_eq!(cond.roughness, SurfaceRoughness::Rough);
        assert_eq!(conversion.inputs[0].exterior_emissivity, 0.5);
        assert_eq!(
            conversion.inputs[0].interior_emissivity, 0.9,
            "the exterior override must not leak into the interior floor optics"
        );
        let (_, expected_r_ext) = film_resistances(
            180.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            0.0,
            avg_ground,
            avg_ambient,
            SurfaceRoughness::Rough,
        );
        assert_eq!(
            conversion.inputs[0].r_film_exterior_m2_k_w.to_bits(),
            expected_r_ext.to_bits(),
            "the static exterior baseline film must evaluate at zero wind"
        );
    }

    /// `BoundaryExteriorOverride` scopes convective roughness and wind to
    /// `Outdoor` exterior films: an inter-zone boundary carrying those fields
    /// keeps its material roughness, terrain wind factor, and exterior film,
    /// while the optics override still reaches its inter-zone exterior face.
    #[test]
    fn inter_zone_exterior_override_leaves_convection_film_unchanged() {
        use hares_input::hpxml::BoundaryExteriorOverride;
        use hares_input::hpxml::building::FloorOrCeiling;

        let store = load_defaults_store();
        let avg_wind = 4.0;
        let avg_ambient = 10.0;
        let avg_ground = 10.0;

        let mut attic = conditioned_zone();
        attic.key = hares_types::ZoneKey::from("attic");
        attic.kind = hares_types::SpaceKind::Attic;
        attic.conditioning = hares_types::Conditioning::Unconditioned;
        let mut base = lut_wall("inter-zone-attic-floor", None);
        base.boundary_type = BoundaryType::Floor;
        base.exterior = hares_types::ZoneRef::modelled("attic");
        base.floor_or_ceiling = Some(FloorOrCeiling::Ceiling);
        base.tilt_deg = Some(0.0);
        base.emittance = Some(0.9);

        let baseline_building =
            minimal_building(vec![conditioned_zone(), attic.clone()], vec![base.clone()]);
        let baseline = convert_building_boundaries(
            &baseline_building,
            2,
            &store,
            avg_wind,
            avg_ambient,
            avg_ground,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("baseline inter-zone attic floor converts");

        let mut overridden = base;
        overridden.exterior_override = Some(BoundaryExteriorOverride {
            solar_absorptance: Some(0.0),
            emittance: Some(0.5),
            roughness: Some(SurfaceRoughness::VerySmooth),
            wind_factor: Some(0.0),
        });
        let overridden_building =
            minimal_building(vec![conditioned_zone(), attic], vec![overridden]);
        let conversion = convert_building_boundaries(
            &overridden_building,
            2,
            &store,
            avg_wind,
            avg_ambient,
            avg_ground,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("overridden inter-zone attic floor converts");

        let baseline_cond = &baseline.exterior_conditions[0];
        assert_eq!(baseline_cond.roughness, SurfaceRoughness::Rough);
        assert!(
            baseline_cond.local_wind_factor > 0.0,
            "baseline must carry a non-zero terrain wind factor"
        );
        let cond = &conversion.exterior_conditions[0];
        assert_eq!(
            cond.roughness, baseline_cond.roughness,
            "inter-zone roughness override must not change the exterior film"
        );
        assert_eq!(
            cond.local_wind_factor.to_bits(),
            baseline_cond.local_wind_factor.to_bits(),
            "inter-zone wind override must not change the exterior film"
        );
        assert_eq!(
            conversion.inputs[0].r_film_exterior_m2_k_w.to_bits(),
            baseline.inputs[0].r_film_exterior_m2_k_w.to_bits(),
            "inter-zone exterior film resistance must be unchanged"
        );
        assert_eq!(
            conversion.inputs[0].exterior_emissivity, 0.5,
            "the optics override must still reach the inter-zone exterior face"
        );
        assert_eq!(
            conversion.inputs[0].interior_emissivity, 0.9,
            "the exterior override must not leak into the interior face optics"
        );
    }

    /// `BuildingHeights::resolve` falls back to programmatic fields only when
    /// `details_xml` declares no construction geometry; malformed or partial
    /// walls-top construction geometry must fail closed with context.
    #[test]
    fn building_heights_propagates_walls_top_parse_errors_and_falls_back_only_when_absent() {
        let store = hares_input::DefaultsStore::empty();

        // Malformed AverageCeilingHeight in retained XML must propagate an error.
        let bad_xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml");
        let mut building = hares_input::hpxml::parse_hpxml_str(bad_xml).expect("base parses");
        let bad_details = hares_input::hpxml::building::parse_xml_document(
            "<BuildingDetails><BuildingSummary><BuildingConstruction>\
             <NumberofConditionedFloorsAboveGrade>not-a-number</NumberofConditionedFloorsAboveGrade>\
             <ConditionedFloorArea>2000</ConditionedFloorArea>\
             </BuildingConstruction></BuildingSummary></BuildingDetails>",
        )
        .expect("fragment parses");
        building.details_xml = bad_details;
        let err = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("malformed walls-top geometry must not silently fall back");
        assert!(
            err.to_string().contains("exterior surface walls top"),
            "error must carry walls-top context: {err}"
        );

        // Partial construction geometry (ConditionedFloorArea present without
        // NumberofConditionedFloorsAboveGrade) must also fail closed.
        building.details_xml = hares_input::hpxml::building::parse_xml_document(
            "<BuildingDetails><BuildingSummary><BuildingConstruction>\
             <ConditionedFloorArea>2000</ConditionedFloorArea>\
             </BuildingConstruction></BuildingSummary></BuildingDetails>",
        )
        .expect("partial fragment parses");
        let err = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("partial walls-top construction geometry must fail closed");
        assert!(
            err.to_string().contains("exterior surface walls top"),
            "partial error must carry walls-top context: {err}"
        );

        // Synthetic-style BuildingConstruction with NumberofBedrooms only (no
        // construction geometry) still falls back cleanly to programmatic fields.
        let mut roof = lut_wall("prog-roof", None);
        roof.assembly_r_value_m2_k_w = Some(4.0);
        roof.boundary_type = BoundaryType::Roof;
        roof.tilt_deg = Some(0.0);
        let mut prog = minimal_building(vec![conditioned_zone()], vec![roof]);
        prog.ceiling_height_m = 2.5;
        prog.floors_above_grade = 2.0;
        prog.details_xml = hares_input::hpxml::building::parse_xml_document(
            "<BuildingDetails><BuildingSummary><BuildingConstruction>\
             <NumberofBedrooms>3</NumberofBedrooms>\
             </BuildingConstruction></BuildingSummary></BuildingDetails>",
        )
        .expect("bedroom-only fragment parses");
        let conv = convert_building_boundaries(
            &prog,
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("document without construction geometry falls back cleanly");
        assert!(
            (conv.exterior_conditions[0].centroid_height_m - 5.0).abs() < 1e-12,
            "programmatic fallback must use ceiling_height_m * floors_above_grade, got {}",
            conv.exterior_conditions[0].centroid_height_m
        );
    }

    /// The exterior star-mesh emissivity keys on the facing zone: an attic
    /// floor with a radiant barrier takes 0.05 on its attic-facing exterior
    /// face while its conditioned-side interior emissivity stays the 0.90
    /// default. OCHRE applies the radiant-barrier override to whichever face
    /// is the attic (Envelope.py:220-228).
    #[test]
    fn radiant_barrier_attic_floor_sets_exterior_emissivity_only() {
        use hares_input::hpxml::building::FloorOrCeiling;

        let store = load_defaults_store();

        let mut attic_floor = lut_wall("attic-floor-radiant-barrier", None);
        attic_floor.boundary_type = BoundaryType::Floor;
        attic_floor.exterior = hares_types::ZoneRef::modelled("attic");
        attic_floor.floor_or_ceiling = Some(FloorOrCeiling::Ceiling);
        attic_floor.has_radiant_barrier = true;
        let mut attic = conditioned_zone();
        attic.key = hares_types::ZoneKey::from("attic");
        attic.kind = hares_types::SpaceKind::Attic;
        attic.conditioning = hares_types::Conditioning::Unconditioned;
        let building = minimal_building(vec![conditioned_zone(), attic], vec![attic_floor]);
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the radiant-barrier attic floor converts");
        let input = &conversion.inputs[0];
        assert_eq!(
            input.exterior_emissivity, EMISSIVITY_RADIANT_BARRIER,
            "the attic-facing exterior face takes the radiant-barrier emissivity"
        );
        assert_eq!(
            input.interior_emissivity, EMISSIVITY_DEFAULT,
            "the conditioned-side interior face keeps the default emissivity"
        );
    }

    /// An unmatched construction filter relaxes to the wider candidate set
    /// under the default policy, naming the boundary, the filter, its
    /// available values, and the selected row.
    #[cfg(unix)]
    #[test]
    fn unmatched_filter_relaxes_to_the_candidate_set_with_a_warning() {
        let (_guard, store) = lut_store(
            "Test Wall,Standard-A,FinishA,WoodStud,R-13,1.0\n",
            "Test Wall,Standard-A,1.0,10.0\n",
        );
        let mut boundary = lut_wall("unmatched-1", Some("Test Wall"));
        boundary.construction_type = Some("NoSuch".to_string());
        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("the relaxed policy keeps the candidate set");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        let warning = &conversion.warnings[0];
        assert_envelope_warning(warning, "envelope_lut.unmatched_filter");
        for needle in [
            "'unmatched-1'",
            "'Test Wall'",
            "NoSuch",
            "WoodStud",
            "selected CSV line 2 (Standard-A)",
        ] {
            assert!(
                warning.message.contains(needle),
                "the warning must name {needle}, got {}",
                warning.message
            );
        }
        let layers = &conversion.inputs[0].precomputed_rc;
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].resistance_m2_k_w, 1.0);
        assert_eq!(layers[0].capacitance_kj_m2_k, 10.0);
    }

    /// Distinct rows with no R hint relax to the last CSV row under the
    /// default policy, with a warning naming the candidates.
    #[cfg(unix)]
    #[test]
    fn distinct_rows_without_an_r_hint_warn_and_select_the_last_row() {
        let (_guard, store) = lut_store(
            "Test Wall,TypeA,,,,1.0\nTest Wall,TypeB,,,,2.0\n",
            "Test Wall,TypeA,1.0,10.0\nTest Wall,TypeB,2.0,20.0\n",
        );
        let conversion = convert_single(
            lut_wall("ambiguous-1", Some("Test Wall")),
            &store,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy selects the last row");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        let warning = &conversion.warnings[0];
        assert_envelope_warning(warning, "envelope_lut.ambiguous_rows");
        assert!(warning.message.contains("'ambiguous-1'"));
        assert!(warning.message.contains("'Test Wall'"));
        assert!(warning.message.contains("selected CSV line 3 (TypeB)"));
        assert!(warning.message.contains("candidate CSV lines [2, 3]"));
        let layers = &conversion.inputs[0].precomputed_rc;
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].resistance_m2_k_w, 2.0);
        assert_eq!(layers[0].capacitance_kj_m2_k, 20.0);
        let provenance = conversion.lut_provenance[0]
            .as_ref()
            .expect("the selected row carries provenance");
        assert!(matches!(
            provenance.selection,
            RowSelection::AmbiguousLastRow { .. }
        ));
    }

    /// A nearest-R tie between physically different rows warns under the
    /// default policy and preserves the first tied CSV row.
    #[cfg(unix)]
    #[test]
    fn physically_different_nearest_r_tie_warns_and_keeps_the_first_row() {
        let (_guard, store) = lut_store(
            "Test Wall,TypeA,,,,1.6796502604\nTest Wall,TypeB,,,,1.6796502604\n",
            "Test Wall,TypeA,0.8,10.0\nTest Wall,TypeB,1.2,40.0\n",
        );
        let mut boundary = lut_wall("tie-1", Some("Test Wall"));
        boundary.assembly_r_value_m2_k_w = Some(2.0);
        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("the relaxed policy keeps the first tied row");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        let warning = &conversion.warnings[0];
        assert_envelope_warning(warning, "envelope_lut.ambiguous_r_tie");
        for needle in [
            "'tie-1'",
            "'Test Wall'",
            "target 2",
            "selected CSV line 2 (TypeA)",
            "tied CSV lines [2, 3]",
        ] {
            assert!(warning.message.contains(needle), "{}", warning.message);
        }
        let layers = &conversion.inputs[0].precomputed_rc;
        assert_eq!(layers.len(), 1);
        // The declared film-inclusive R scales the selected row's layers by the
        // OpenStudio-HPXML standard exterior-wall film sum.
        let standard_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Wall,
                tilt_deg: 90.0,
                floor_or_ceiling: None,
                exterior_adjacent: true,
            },
        );
        assert_eq!(layers[0].resistance_m2_k_w, 2.0 - standard_films);
        assert_eq!(layers[0].capacitance_kj_m2_k, 10.0);
        let provenance = conversion.lut_provenance[0]
            .as_ref()
            .expect("the selected row carries provenance");
        assert!(matches!(
            provenance.selection,
            RowSelection::AmbiguousRTie { .. }
        ));
    }

    /// A minimal-R request warns under the default policy and names the
    /// clamped construction and the bypassed filters.
    #[cfg(unix)]
    #[test]
    fn high_r_minimal_fallback_warns_with_the_bypassed_filters() {
        let (_guard, store) = lut_store(
            "Test Wall,TypeA,,WoodStud,,1.0\n",
            "Test Wall,TypeA,1.0,10.0\n",
        );
        let mut boundary = lut_wall("high-r-1", Some("Test Wall"));
        boundary.assembly_r_value_m2_k_w = Some(20.0);
        boundary.construction_type = Some("WoodStud".to_string());
        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("the relaxed policy clamps to the minimal construction");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        let warning = &conversion.warnings[0];
        assert_envelope_warning(warning, "envelope_lut.high_r_minimal_fallback");
        for needle in [
            "'high-r-1'",
            "'Test Wall'",
            "declared R 20",
            "clamped to 88",
            "WoodStud",
            "selected CSV line 2 (TypeA)",
        ] {
            assert!(warning.message.contains(needle), "{}", warning.message);
        }
        let layers = &conversion.inputs[0].precomputed_rc;
        assert_eq!(layers.len(), 1);
        let standard_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Wall,
                tilt_deg: 90.0,
                floor_or_ceiling: None,
                exterior_adjacent: true,
            },
        );
        assert_eq!(layers[0].resistance_m2_k_w, 20.0 - standard_films);
        assert_eq!(layers[0].capacitance_kj_m2_k, 10.0);
        let provenance = conversion.lut_provenance[0]
            .as_ref()
            .expect("the selected row carries provenance");
        assert!(matches!(
            provenance.selection,
            RowSelection::HighRMinimalFallback { .. }
        ));
    }

    /// A boundary whose construction name is not in the table warns under
    /// the default policy and keeps the legacy fallback.
    #[cfg(unix)]
    #[test]
    fn unknown_boundary_name_warns_and_falls_back() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        let conversion = convert_single(
            lut_wall("unknown-1", Some("No Such Wall")),
            &store,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the relaxed policy falls back");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        assert_envelope_warning(&conversion.warnings[0], "envelope_lut.unknown_boundary");
        assert!(conversion.warnings[0].message.contains("'unknown-1'"));
        assert!(conversion.warnings[0].message.contains("'No Such Wall'"));
        assert!(
            conversion.inputs[0].precomputed_rc.is_empty(),
            "an unknown construction name keeps the legacy empty-layer fallback"
        );
        assert!(conversion.lut_provenance[0].is_none());
        assert_eq!(conversion.inputs[0].fallback_r_m2_k_w, DEFAULT_R_M2_K_W);
    }

    /// A boundary whose construction name does not resolve warns under the
    /// default policy and keeps the legacy fallback.
    #[cfg(unix)]
    #[test]
    fn unresolved_boundary_name_warns_and_falls_back() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        let mut boundary = lut_wall("unresolved-1", None);
        boundary.boundary_type = BoundaryType::Other("custom".to_string());
        // Ground contact keeps the unrecognised type out of the outdoor
        // outside-roughness guard, so the name-resolution miss is the path
        // under test.
        boundary.exterior = hares_types::ZoneRef::Ground;
        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("the relaxed policy falls back");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        assert_envelope_warning(
            &conversion.warnings[0],
            "envelope_lut.unresolved_boundary_name",
        );
        for needle in ["'unresolved-1'", "custom", "zone 'conditioned'", "ground"] {
            assert!(
                conversion.warnings[0].message.contains(needle),
                "{}",
                conversion.warnings[0].message
            );
        }
        assert!(conversion.inputs[0].precomputed_rc.is_empty());
        assert!(conversion.lut_provenance[0].is_none());
        assert_eq!(conversion.inputs[0].fallback_r_m2_k_w, DEFAULT_R_M2_K_W);
    }

    /// A same-zone surface never falls back to an empty layer stack: an
    /// unknown or unresolved construction name is an error under both
    /// policies.
    #[cfg(unix)]
    #[test]
    fn same_zone_surfaces_fail_closed_on_an_unknown_construction() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        let mut boundary = lut_wall("same-zone-1", Some("No Such Wall"));
        boundary.exterior = hares_types::ZoneRef::modelled("conditioned");
        for policy in [
            hares_input::LutFilterPolicy::RelaxAndWarn,
            hares_input::LutFilterPolicy::FailClosed,
        ] {
            let err = convert_single(boundary.clone(), &store, policy)
                .expect_err("a same-zone unknown construction must fail closed");
            assert!(
                matches!(&err, HaresError::Dwelling(message) if message.contains("same-zone-1")),
                "the error must name the boundary: {err}"
            );
        }
    }

    /// A SteelFrame boundary whose construction did not resolve is the
    /// existing ASHRAE zone-method error, not a silent fallback.
    #[cfg(unix)]
    #[test]
    fn steel_frame_boundary_without_a_construction_fails_closed() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        let mut boundary = lut_wall("steel-frame-1", Some("No Such Wall"));
        boundary.construction_type = Some("SteelFrame".to_string());
        let err = convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
            .expect_err("a SteelFrame boundary with no construction must fail closed");
        assert!(
            matches!(&err, HaresError::Io(message) if message.contains("steel-frame-1")),
            "the error must name the boundary: {err}"
        );
    }

    /// A row whose material block is absent fails closed in both policies.
    #[cfg(unix)]
    #[test]
    fn missing_materials_fail_closed_in_both_policies() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "");
        for policy in [
            hares_input::LutFilterPolicy::RelaxAndWarn,
            hares_input::LutFilterPolicy::FailClosed,
        ] {
            let err = convert_single(
                lut_wall("missing-materials-1", Some("Test Wall")),
                &store,
                policy,
            )
            .expect_err("a missing material stack must fail closed");
            assert!(
                matches!(&err, HaresError::Dwelling(message) if message.contains("missing-materials-1")),
                "the error must name the boundary: {err}"
            );
        }
    }

    /// A non-finite declared R-value fails closed in both policies.
    #[cfg(unix)]
    #[test]
    fn non_finite_r_value_fails_closed_in_both_policies() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        for policy in [
            hares_input::LutFilterPolicy::RelaxAndWarn,
            hares_input::LutFilterPolicy::FailClosed,
        ] {
            let mut boundary = lut_wall("invalid-r-1", Some("Test Wall"));
            boundary.assembly_r_value_m2_k_w = Some(f64::NAN);
            let err = convert_single(boundary, &store, policy)
                .expect_err("a non-finite R-value must fail closed");
            assert!(
                matches!(&err, HaresError::Dwelling(message) if message.contains("invalid-r-1")),
                "the error must name the boundary: {err}"
            );
        }
    }

    /// A non-finite R-value remains fatal when the construction name cannot
    /// supply the lookup that would otherwise validate it.
    #[cfg(unix)]
    #[test]
    fn non_finite_r_value_fails_closed_before_name_fallbacks() {
        let (_guard, store) = lut_store("Test Wall,TypeA,,,,1.0\n", "Test Wall,TypeA,1.0,10.0\n");
        let mut unknown = lut_wall("invalid-unknown-r", Some("No Such Wall"));
        unknown.assembly_r_value_m2_k_w = Some(f64::NAN);
        let mut unresolved = lut_wall("invalid-unresolved-r", None);
        unresolved.boundary_type = BoundaryType::Other("custom".to_string());
        unresolved.exterior = hares_types::ZoneRef::Ground;
        unresolved.assembly_r_value_m2_k_w = Some(f64::NAN);

        for boundary in [unknown, unresolved] {
            for policy in [
                hares_input::LutFilterPolicy::RelaxAndWarn,
                hares_input::LutFilterPolicy::FailClosed,
            ] {
                let boundary_id = boundary.id.clone();
                let err = convert_single(boundary.clone(), &store, policy)
                    .expect_err("a non-finite R-value must fail before any name fallback");
                assert!(
                    matches!(&err, HaresError::Dwelling(message)
                        if message.contains(&boundary_id) && message.contains("non-finite assembly R-value")),
                    "the error must name the boundary and invalid R-value: {err}"
                );
            }
        }
    }

    /// Every strict-rejected lookup path fails closed naming the HPXML
    /// boundary id, while the relaxed policy keeps each fallback.
    #[cfg(unix)]
    #[test]
    fn strict_policy_rejects_every_relaxed_lookup_path_naming_the_boundary() {
        let (_unmatched_guard, unmatched) = lut_store(
            "Test Wall,TypeA,FinishA,WoodStud,R-13,1.0\n",
            "Test Wall,TypeA,1.0,10.0\n",
        );
        let mut unmatched_boundary = lut_wall("strict-unmatched", Some("Test Wall"));
        unmatched_boundary.construction_type = Some("NoSuch".to_string());
        let (_ambiguous_guard, ambiguous) = lut_store(
            "Test Wall,TypeA,,,,1.0\nTest Wall,TypeB,,,,2.0\n",
            "Test Wall,TypeA,1.0,10.0\nTest Wall,TypeB,2.0,20.0\n",
        );
        let (_tie_guard, tie) = lut_store(
            "Test Wall,TypeA,,,,1.6796502604\nTest Wall,TypeB,,,,1.6796502604\n",
            "Test Wall,TypeA,0.8,10.0\nTest Wall,TypeB,1.2,40.0\n",
        );
        let mut tie_boundary = lut_wall("strict-tie", Some("Test Wall"));
        tie_boundary.assembly_r_value_m2_k_w = Some(2.0);
        let mut high_r_boundary = lut_wall("strict-high-r", Some("Test Wall"));
        high_r_boundary.assembly_r_value_m2_k_w = Some(20.0);
        high_r_boundary.construction_type = Some("WoodStud".to_string());
        let (_single_guard, single) = lut_store(
            "Test Wall,TypeA,FinishA,WoodStud,R-13,1.0\n",
            "Test Wall,TypeA,1.0,10.0\n",
        );
        let mut unresolved_boundary = lut_wall("strict-unresolved", None);
        unresolved_boundary.boundary_type = BoundaryType::Other("custom".to_string());
        unresolved_boundary.exterior = hares_types::ZoneRef::Ground;

        let cases = [
            ("strict-unmatched", &unmatched, unmatched_boundary),
            (
                "strict-ambiguous",
                &ambiguous,
                lut_wall("strict-ambiguous", Some("Test Wall")),
            ),
            ("strict-tie", &tie, tie_boundary),
            ("strict-high-r", &single, high_r_boundary),
            (
                "strict-unknown",
                &single,
                lut_wall("strict-unknown", Some("No Such Wall")),
            ),
            ("strict-unresolved", &single, unresolved_boundary),
        ];
        for (boundary_id, store, boundary) in cases {
            let err = convert_single(boundary, store, hares_input::LutFilterPolicy::FailClosed)
                .expect_err("the strict policy must reject the relaxed path");
            assert!(
                matches!(&err, HaresError::Dwelling(message) if message.contains(boundary_id)),
                "the strict error must name {boundary_id}: {err}"
            );
        }
    }

    /// The strict policy rejects the real corpus fixtures that relax under
    /// the default policy, naming the HPXML boundary and its filter values.
    #[test]
    fn strict_policy_rejects_the_relaxed_corpus_fixtures() {
        let store = load_defaults_store();
        let cases = [(
            "tests/fixtures/resstock/2025.1/bldg0176227/home.xml",
            "Roof1",
            "Flat",
        )];
        for (relative, boundary_id, filter_value) in cases {
            let xml = std::fs::read_to_string(
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join(relative),
            )
            .expect("the fixture reads");
            let building =
                hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
            let err = convert_building_boundaries(
                &building,
                building.zones.len().max(1),
                &store,
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::FailClosed,
            )
            .expect_err("the strict policy must reject the relaxed fixture");
            let message = err.to_string();
            assert!(
                message.contains(boundary_id),
                "the strict error must name {boundary_id}: {message}"
            );
            assert!(
                message.contains(filter_value),
                "the strict error must name the filter value {filter_value}: {message}"
            );
            assert!(
                message.contains("available values"),
                "the strict error must list the available filter values for {boundary_id}: {message}"
            );
        }
    }

    /// A fixture with physically equivalent nearest-R ties passes the strict
    /// policy.
    #[test]
    fn strict_policy_accepts_the_equivalent_tie_fixture() {
        let store = load_defaults_store();
        let xml = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/resstock/2025.1/bldg0000022/home.xml"),
        )
        .expect("the fixture reads");
        let building =
            hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
        convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::FailClosed,
        )
        .expect("physically equivalent nearest-R ties pass the strict policy");
    }

    /// An overlay that replaces an existing `(Boundary Name, Boundary Type)`
    /// row wins via `OverlayLastRow` in both policies and changes the
    /// selected row's RC layers.
    #[cfg(unix)]
    #[test]
    fn same_key_overlay_wins_in_both_policies_and_changes_the_layers() {
        let boundary_types = "Test Wall,TypeA,FinishA,WoodStud,R-13,1.0\n\
                              Test Wall,TypeA,FinishA,WoodStud,R-13,3.0\n";
        let materials = "Test Wall,TypeA,3.0,30.0\n";
        let (_guard, store) = lut_store(boundary_types, materials);
        for policy in [
            hares_input::LutFilterPolicy::RelaxAndWarn,
            hares_input::LutFilterPolicy::FailClosed,
        ] {
            let conversion =
                convert_single(lut_wall("overlay-1", Some("Test Wall")), &store, policy)
                    .expect("the appended same-key row wins");
            let provenance = conversion.lut_provenance[0]
                .as_ref()
                .expect("the overlay row carries provenance");
            assert_eq!(provenance.row.assembly_r_value_m2_k_w, 3.0);
            assert!(matches!(
                provenance.selection,
                RowSelection::OverlayLastRow { ref shadowed_rows } if shadowed_rows.len() == 1
            ));
            assert_eq!(conversion.inputs[0].precomputed_rc.len(), 1);
            assert_eq!(
                conversion.inputs[0].precomputed_rc[0].resistance_m2_k_w,
                3.0
            );
        }
    }

    fn concrete_slab_spec() -> hares_input::hpxml::SlabThermalSpec {
        hares_input::hpxml::SlabThermalSpec {
            connected_space: None,
            burial_depth_m: 2.13,
            exposed_perimeter_m: 36.0,
            thickness_m: 0.1016,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            perimeter_insulation_r_m2_k_w: 0.0,
            perimeter_insulation_depth_m: 0.0,
            under_slab_insulation_r_m2_k_w: 0.0,
            under_slab_insulation_width_m: 0.0,
            under_slab_insulation_spans_entire_slab: false,
            exterior_horizontal_insulation_r_m2_k_w: 0.0,
            exterior_horizontal_insulation_width_m: 0.0,
            wall_thickness_m: 0.2032,
        }
    }

    fn slab_building(spec: hares_input::hpxml::SlabThermalSpec) -> hares_input::Building {
        minimal_building(
            vec![conditioned_zone()],
            vec![slab_boundary("slab-1", spec)],
        )
    }

    /// A ground-coupled slab boundary with an explicit id, carrying a typed SI
    /// spec.
    fn slab_boundary(id: &str, spec: hares_input::hpxml::SlabThermalSpec) -> Boundary {
        let mut slab = lut_wall(id, None);
        slab.boundary_type = BoundaryType::Slab;
        slab.exterior = hares_types::ZoneRef::Ground;
        slab.area_m2 = 79.0;
        slab.perimeter_m = Some(36.0);
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(spec);
        slab
    }

    fn slab_with_geometry(
        id: &str,
        area_m2: f64,
        exposed_perimeter_m: f64,
        burial_depth_m: f64,
    ) -> Boundary {
        let mut spec = concrete_slab_spec();
        spec.burial_depth_m = burial_depth_m;
        spec.exposed_perimeter_m = exposed_perimeter_m;
        let mut slab = slab_boundary(id, spec);
        slab.area_m2 = area_m2;
        slab.perimeter_m = Some(exposed_perimeter_m);
        slab
    }

    fn typed_ground_wall(
        id: &str,
        depth_below_grade_m: f64,
        height_m: f64,
        area_m2: f64,
    ) -> Boundary {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let mut wall = ground_wall_boundary(Some(FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m,
            height_m,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        }));
        wall.id = id.to_string();
        wall.area_m2 = area_m2;
        wall
    }

    fn convert_slab(spec: hares_input::hpxml::SlabThermalSpec) -> Result<BoundaryConversion> {
        convert_building_boundaries(
            &slab_building(spec),
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
    }

    fn convert_slab_with_site(
        store: &hares_input::DefaultsStore,
        envelope_scales: hares_input::EnvelopeScales,
        building: &hares_input::Building,
    ) -> Result<BoundaryConversion> {
        convert_building_boundaries_with_site(
            building,
            1,
            store,
            BoundaryConversionSite {
                avg_wind_m_s: 2.0,
                avg_ambient_c: 10.0,
                avg_ground_c: 10.0,
                terrain: super::site_type_to_terrain(building.site.site_type.as_ref()),
                envelope_scales,
            },
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
    }

    /// The parity soil capacity mode resolves the pinned OpenStudio-HPXML
    /// `BaseMaterial.Soil` capacity written into ResStock/EnergyPlus
    /// `Foundation:Kiva:Settings` inputs into the Kiva domain, rejects a
    /// programmatic building capacity, and
    /// the physical default keeps the building capacity's existing precedence.
    #[test]
    fn parity_soil_mode_resolves_the_pinned_capacity_and_rejects_a_building_capacity() {
        use hares_input::{EnvelopeScales, SoilCapacityMode};
        use hares_physics::kiva_2d::ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K;

        let store = load_defaults_store();
        let parity = EnvelopeScales {
            soil_capacity_mode: SoilCapacityMode::EnergyPlusParity,
            ..EnvelopeScales::default()
        };
        let slab = slab_building(concrete_slab_spec());
        let conversion =
            convert_slab_with_site(&store, parity, &slab).expect("the parity slab converts");
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(
            domain
                .soil_volumetric_heat_capacity_j_m3_k
                .map(f64::to_bits),
            Some(ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K.to_bits())
        );
        assert_eq!(
            domain
                .soil_volumetric_heat_capacity_j_m3_k
                .map(f64::to_bits),
            Some(771_371.01_f64.to_bits())
        );

        let mut programmatic = slab_building(concrete_slab_spec());
        programmatic.soil_volumetric_heat_capacity_j_m3_k = Some(8.0e6);
        let err = convert_slab_with_site(&store, parity, &programmatic)
            .expect_err("parity plus a programmatic building capacity fails closed");
        let message = err.to_string();
        assert!(
            message.contains("soil_capacity_mode")
                && message.contains("soil_volumetric_heat_capacity_j_m3_k")
                && message.contains("energyplus_parity"),
            "the conflict error names both fields and the mode: {message}"
        );

        let physical = convert_slab_with_site(&store, EnvelopeScales::default(), &programmatic)
            .expect("the building capacity converts under the physical default");
        assert_eq!(
            physical.ground_domains[0]
                .domain
                .soil_volumetric_heat_capacity_j_m3_k,
            Some(8.0e6),
            "the physical default keeps the programmatic building capacity"
        );
    }

    /// A ground-coupled foundation wall boundary carrying an optional typed SI
    /// spec.
    fn ground_wall_boundary(
        spec: Option<hares_input::hpxml::FoundationWallThermalSpec>,
    ) -> Boundary {
        let mut wall = lut_wall("ground-wall", None);
        wall.boundary_type = BoundaryType::FoundationWall;
        wall.exterior = hares_types::ZoneRef::Ground;
        wall.area_m2 = 100.0;
        wall.tilt_deg = Some(90.0);
        wall.foundation_wall_spec = spec;
        wall
    }

    /// Convert one 300 m^2 ground-coupled wall that shares a space with
    /// `slabs`, the group the connected-slab resolution tests exercise.
    fn convert_wall_with_slabs(slabs: Vec<Boundary>) -> Result<BoundaryConversion> {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let wall_spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.13,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut wall = ground_wall_boundary(Some(wall_spec));
        wall.area_m2 = 300.0;
        let mut boundaries = vec![wall];
        boundaries.extend(slabs);
        let building = minimal_building(vec![conditioned_zone()], boundaries);
        convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
    }

    /// A Kiva-coupled concrete slab assemblies its real concrete capacitor
    /// (no fictitious soil layer), and a dirt crawlspace floor keeps massless
    /// layers with zero fallback resistance; both map to the group's Floor
    /// face and build one Kiva domain with the slab geometry and soil.
    #[test]
    fn slab_kiva_assembles_concrete_capacitance_and_massless_dirt() {
        use hares_envelope::GroundDriver;
        use hares_input::hpxml::SlabThermalSpec;
        use hares_physics::kiva_2d::FoundationFace;

        let concrete_spec = concrete_slab_spec();

        let conversion = convert_slab(concrete_spec.clone()).expect("the concrete slab converts");
        let concrete = &conversion.inputs[0];
        assert_eq!(concrete.precomputed_rc.len(), 1, "concrete capacitor alone");
        assert!(concrete.precomputed_rc[0].capacitance_kj_m2_k > 0.0);
        assert_eq!(concrete.r_film_exterior_m2_k_w, 0.0);
        assert!(concrete.reported_r_total_m2_k_w.is_none());
        assert!(matches!(
            concrete.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Floor
            }
        ));
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(domain.area_m2, 79.0);
        assert_eq!(domain.exposed_perimeter_m, 36.0);
        assert_eq!(domain.below_grade_depth_m, 2.13);
        assert_eq!(
            domain.soil_conductivity_w_m_k,
            hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K
        );
        assert_eq!(
            domain.soil_diffusivity_m2_per_day,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY
        );
        assert_eq!(domain.soil_volumetric_heat_capacity_j_m3_k, None);
        assert_eq!(domain.insulation.whole_slab_r_m2_k_w, 0.0);
        assert_eq!(domain.insulation.basement_wall_r_m2_k_w, 0.0);

        // Dirt: no capacitor and no fake resistance layer.
        let dirt = SlabThermalSpec {
            thickness_m: 0.0,
            ..concrete_spec
        };
        let conversion = convert_slab(dirt).expect("the dirt slab converts");
        let dirt = &conversion.inputs[0];
        assert!(dirt.precomputed_rc.is_empty(), "no fabricated soil layer");
        assert_eq!(
            dirt.fallback_r_m2_k_w, 0.0,
            "zero invented contact resistance"
        );
        assert!(dirt.reported_r_total_m2_k_w.is_none());
        assert!(matches!(
            dirt.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Floor
            }
        ));
        assert_eq!(conversion.ground_domains.len(), 1);
    }

    /// Whole-slab insulation rides the massless exterior RC layer, on the cold
    /// side of the concrete, so the concrete mass stays thermally coupled to
    /// the room. The stack is `[whole-slab insulation, concrete, carpet]` with
    /// no fictitious soil layer, and the Kiva domain owns only the soil.
    #[test]
    fn whole_slab_insulation_sits_outside_the_concrete_capacitor() {
        use hares_input::hpxml::SlabThermalSpec;
        use hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;

        let whole_slab_r = 1.76;
        let carpet_fraction = 0.65;
        let carpet_r = 0.4;
        let spec = SlabThermalSpec {
            under_slab_insulation_r_m2_k_w: whole_slab_r,
            under_slab_insulation_spans_entire_slab: true,
            carpet_fraction,
            carpet_r_m2_k_w: carpet_r,
            ..concrete_slab_spec()
        };
        let conversion = convert_slab(spec).expect("the insulated slab converts");
        let slab = &conversion.inputs[0];

        assert_eq!(
            slab.precomputed_rc.len(),
            3,
            "whole-slab insulation, the concrete capacitor, and the carpet"
        );
        assert_eq!(slab.precomputed_rc[0].capacitance_kj_m2_k, 0.0);
        assert!(
            (slab.precomputed_rc[0].resistance_m2_k_w - whole_slab_r).abs() < 1e-12,
            "the exterior massless layer is the whole-slab insulation alone"
        );
        assert!(slab.precomputed_rc[1].capacitance_kj_m2_k > 0.0);
        let expected_concrete_r = 0.1016 / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
        assert!(
            (slab.precomputed_rc[1].resistance_m2_k_w - expected_concrete_r).abs() < 1e-12,
            "the concrete layer carries its own concrete resistance"
        );
        assert_eq!(slab.precomputed_rc[2].capacitance_kj_m2_k, 0.0);
        assert!(
            (slab.precomputed_rc[2].resistance_m2_k_w - carpet_fraction * carpet_r).abs() < 1e-12,
            "the interior layer is the carpet alone"
        );
        assert!(slab.reported_r_total_m2_k_w.is_none());
        assert_eq!(
            conversion.ground_domains[0]
                .domain
                .insulation
                .whole_slab_r_m2_k_w,
            0.0,
            "whole-slab insulation stays in the RC stack, not the soil boundary"
        );

        // A dirt crawlspace floor (zero concrete thickness) stays
        // zero-capacitance, with the whole-slab insulation still exterior.
        let dirt = SlabThermalSpec {
            thickness_m: 0.0,
            under_slab_insulation_r_m2_k_w: whole_slab_r,
            under_slab_insulation_spans_entire_slab: true,
            carpet_fraction,
            carpet_r_m2_k_w: carpet_r,
            ..concrete_slab_spec()
        };
        let conversion = convert_slab(dirt).expect("the dirt slab converts");
        let dirt = &conversion.inputs[0];
        assert_eq!(dirt.precomputed_rc.len(), 2);
        assert!(
            dirt.precomputed_rc
                .iter()
                .all(|layer| layer.capacitance_kj_m2_k == 0.0),
            "a dirt floor keeps no capacitor"
        );
        assert!((dirt.precomputed_rc[0].resistance_m2_k_w - whole_slab_r).abs() < 1e-12);
        assert!(
            (dirt.precomputed_rc[1].resistance_m2_k_w - carpet_fraction * carpet_r).abs() < 1e-12
        );
    }

    /// Valid thermal declarations reach the Kiva domain with their intended
    /// placement: edge insulation is a soil-boundary condition, whole-slab
    /// insulation rides the slab RC stack, and carpet rides the interior RC
    /// layer, rather than surviving parsing as unused fields.
    #[test]
    fn slab_thermal_spec_reaches_the_ground_kernel() {
        use hares_input::hpxml::SlabThermalSpec;
        use hares_physics::ground::SlabEdgeInsulation;
        use hares_physics::kiva_2d::FoundationInsulation;

        struct Expected {
            insulation: FoundationInsulation,
            first_layer_resistance: Option<f64>,
            carpet_resistance: Option<f64>,
        }
        type Mutation = fn(&mut SlabThermalSpec);
        type Expectation = fn() -> Expected;
        let cases: [(&str, Mutation, Expectation); 6] = [
            (
                "vertical edge",
                |spec| {
                    spec.perimeter_insulation_r_m2_k_w = 0.88;
                    spec.perimeter_insulation_depth_m = 0.6096;
                },
                || Expected {
                    insulation: FoundationInsulation {
                        vertical_edge_insulation: Some(SlabEdgeInsulation {
                            extent_m: 0.6096,
                            r_m2_k_w: 0.88,
                        }),
                        ..FoundationInsulation::default()
                    },
                    first_layer_resistance: None,
                    carpet_resistance: None,
                },
            ),
            (
                "partial under-slab",
                |spec| {
                    spec.under_slab_insulation_r_m2_k_w = 0.88;
                    spec.under_slab_insulation_width_m = 0.6096;
                },
                || Expected {
                    insulation: FoundationInsulation {
                        under_slab_horizontal_insulation: Some(SlabEdgeInsulation {
                            extent_m: 0.6096,
                            r_m2_k_w: 0.88,
                        }),
                        ..FoundationInsulation::default()
                    },
                    first_layer_resistance: None,
                    carpet_resistance: None,
                },
            ),
            (
                "exterior horizontal",
                |spec| {
                    spec.exterior_horizontal_insulation_r_m2_k_w = 1.32;
                    spec.exterior_horizontal_insulation_width_m = 0.6096;
                },
                || Expected {
                    insulation: FoundationInsulation {
                        horizontal_edge_insulation: Some(SlabEdgeInsulation {
                            extent_m: 0.6096,
                            r_m2_k_w: 1.32,
                        }),
                        ..FoundationInsulation::default()
                    },
                    first_layer_resistance: None,
                    carpet_resistance: None,
                },
            ),
            (
                "whole slab",
                |spec| {
                    spec.under_slab_insulation_r_m2_k_w = 1.76;
                    spec.under_slab_insulation_spans_entire_slab = true;
                },
                || Expected {
                    insulation: FoundationInsulation::default(),
                    first_layer_resistance: Some(1.76),
                    carpet_resistance: None,
                },
            ),
            (
                "whole slab plus exterior horizontal",
                |spec| {
                    spec.under_slab_insulation_r_m2_k_w = 1.76;
                    spec.under_slab_insulation_spans_entire_slab = true;
                    spec.exterior_horizontal_insulation_r_m2_k_w = 1.32;
                    spec.exterior_horizontal_insulation_width_m = 0.6096;
                },
                || Expected {
                    insulation: FoundationInsulation {
                        horizontal_edge_insulation: Some(SlabEdgeInsulation {
                            extent_m: 0.6096,
                            r_m2_k_w: 1.32,
                        }),
                        ..FoundationInsulation::default()
                    },
                    first_layer_resistance: Some(1.76),
                    carpet_resistance: None,
                },
            ),
            (
                "carpet",
                |spec| {
                    spec.carpet_fraction = 0.65;
                    spec.carpet_r_m2_k_w = 0.4;
                },
                || Expected {
                    insulation: FoundationInsulation::default(),
                    first_layer_resistance: None,
                    carpet_resistance: Some(0.65 * 0.4),
                },
            ),
        ];

        for (name, mutate, expected) in cases {
            let expected = expected();
            let mut spec = concrete_slab_spec();
            mutate(&mut spec);
            let conversion = convert_slab(spec).unwrap_or_else(|err| panic!("{name}: {err}"));
            let actual = &conversion.inputs[0];
            let domain = &conversion.ground_domains[0].domain;
            assert_eq!(
                domain.insulation, expected.insulation,
                "{name}: domain insulation placement"
            );
            assert_eq!(domain.area_m2, 79.0, "{name}: domain area");
            assert_eq!(domain.exposed_perimeter_m, 36.0, "{name}: domain perimeter");
            assert_eq!(
                domain.below_grade_depth_m, 2.13,
                "{name}: domain burial depth"
            );
            match expected.first_layer_resistance {
                Some(r) => {
                    assert_eq!(actual.precomputed_rc[0].capacitance_kj_m2_k, 0.0);
                    assert!((actual.precomputed_rc[0].resistance_m2_k_w - r).abs() < 1e-12);
                }
                None => assert!(
                    actual.precomputed_rc[0].capacitance_kj_m2_k > 0.0,
                    "{name}: the concrete capacitor leads the stack"
                ),
            }
            if let Some(r) = expected.carpet_resistance {
                let last = actual.precomputed_rc.last().expect("carpet layer");
                assert_eq!(last.capacitance_kj_m2_k, 0.0);
                assert!((last.resistance_m2_k_w - r).abs() < 1e-12);
            }
            assert!(actual.reported_r_total_m2_k_w.is_none());
        }
    }

    /// A ground-coupled foundation wall assembles its real material layers
    /// without a fictitious soil layer, takes no LUT row, zeroes its exterior
    /// film, and maps to the group's Kiva Wall face.
    #[test]
    fn ground_foundation_wall_assembles_real_material_layers() {
        use hares_envelope::GroundDriver;
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};
        use hares_physics::kiva_2d::FoundationFace;

        let spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let building = minimal_building(
            vec![conditioned_zone()],
            vec![ground_wall_boundary(Some(spec))],
        );
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the ground wall converts");
        let input = &conversion.inputs[0];
        assert_eq!(
            input.precomputed_rc.len(),
            1,
            "the wall material layer alone"
        );
        assert_eq!(input.precomputed_rc[0].resistance_m2_k_w, 1.5);
        assert_eq!(input.precomputed_rc[0].capacitance_kj_m2_k, 100.0);
        assert_eq!(input.r_film_exterior_m2_k_w, 0.0);
        assert!(input.reported_r_total_m2_k_w.is_none());
        assert!(conversion.lut_provenance[0].is_none());
        assert!(matches!(
            input.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Wall
            }
        ));
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(domain.below_grade_depth_m, 2.1336);
        let wall_length_m = 100.0 / 2.1336;
        assert!((domain.exposed_perimeter_m - wall_length_m).abs() < 1e-9);
        assert!(
            (domain.area_m2 - (wall_length_m / 4.0).powi(2)).abs() < 1e-9,
            "a standalone wall group takes the square-plan floor area"
        );
        assert!(conversion.ground_domains[0].local_wind_factor > 0.0);
    }

    /// A declared assembly R below the standard film sum leaves the Kiva
    /// ground foundation wall path untouched: the wall keeps its real
    /// material layers and zero exterior film.
    #[test]
    fn declared_r_below_standard_films_leaves_ground_foundation_wall_untouched() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut wall = ground_wall_boundary(Some(spec));
        wall.assembly_r_value_m2_k_w = Some(0.01);
        let building = minimal_building(vec![conditioned_zone()], vec![wall]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the ground foundation wall owns the resistance and is not rejected");
        let input = &conversion.inputs[0];
        assert_eq!(input.precomputed_rc.len(), 1);
        assert_eq!(input.precomputed_rc[0].resistance_m2_k_w, 1.5);
        assert_eq!(input.r_film_exterior_m2_k_w, 0.0);
        assert!(conversion.lut_provenance[0].is_none());
        assert!(input.reported_r_total_m2_k_w.is_none());
    }

    /// A typed ground wall with no opaque area is inert, but still bypasses
    /// the legacy construction table rather than acquiring LUT provenance.
    #[test]
    fn zero_area_typed_ground_wall_does_not_fall_back_to_the_lut() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut wall = ground_wall_boundary(Some(spec));
        wall.area_m2 = 0.0;
        let building = minimal_building(vec![conditioned_zone()], vec![wall]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the inert typed wall converts without the ISO kernel");

        assert!(conversion.lut_provenance[0].is_none());
        assert!(conversion.warnings.is_empty());
        assert_eq!(conversion.inputs[0].precomputed_rc.len(), 1);
    }

    /// A programmatic ground wall with no positive burial depth fails closed
    /// naming the wall rather than defaulting a plausible depth.
    #[test]
    fn programmatic_ground_foundation_wall_without_depth_fails_closed() {
        let building = minimal_building(vec![conditioned_zone()], vec![ground_wall_boundary(None)]);
        let err = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a depth-less ground wall must fail closed");
        assert!(err.to_string().contains("ground-wall"), "{err}");
    }

    /// A programmatic ground wall without a typed spec or material layers
    /// derives the 8 in. solid-concrete default at the legacy centroid depth.
    #[test]
    fn programmatic_ground_foundation_wall_uses_the_solid_concrete_default() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;

        let mut wall = ground_wall_boundary(None);
        wall.foundation_depth_m = Some(1.0668);
        let building = minimal_building(vec![conditioned_zone()], vec![wall]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the programmatic ground wall converts");
        let input = &conversion.inputs[0];
        assert_eq!(
            input.precomputed_rc.len(),
            1,
            "the concrete wall layer alone"
        );
        assert!(input.precomputed_rc[0].capacitance_kj_m2_k > 0.0);
        assert!(input.reported_r_total_m2_k_w.is_none());
        assert!(matches!(
            input.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Wall
            }
        ));
        assert_eq!(
            conversion.ground_domains[0].domain.below_grade_depth_m,
            2.1336
        );
    }

    /// A typed wall's own burial depth remains mandatory when a connected
    /// slab supplies the group's periodic depth.
    #[test]
    fn typed_ground_wall_depth_is_validated_with_a_connected_slab() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 0.0,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut building = slab_building(concrete_slab_spec());
        building
            .boundaries
            .insert(0, ground_wall_boundary(Some(spec)));

        let err = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a connected slab must not mask the wall's non-positive depth");
        assert!(err.to_string().contains("ground-wall"), "{err}");
    }

    /// Connected ground-coupled walls and their slab share one Kiva domain:
    /// the walls map to the domain Wall face, the slab to Floor, and each
    /// wall keeps its own real material layers.
    #[test]
    fn ground_foundation_wall_group_shares_one_domain() {
        use hares_envelope::GroundDriver;
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};
        use hares_physics::kiva_2d::FoundationFace;

        let spec = || FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut first = ground_wall_boundary(Some(spec()));
        first.id = "wall-a".to_string();
        first.area_m2 = 100.0;
        let mut second = ground_wall_boundary(Some(FoundationWallThermalSpec {
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 2.5,
                capacitance_kj_m2_k: 100.0,
            }],
            ..spec()
        }));
        second.id = "wall-b".to_string();
        second.area_m2 = 50.0;
        let mut slab = lut_wall("slab-1", None);
        slab.boundary_type = BoundaryType::Slab;
        slab.exterior = hares_types::ZoneRef::Ground;
        slab.area_m2 = 79.0;
        slab.perimeter_m = Some(36.0);
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(hares_input::hpxml::SlabThermalSpec {
            burial_depth_m: 2.1336,
            ..concrete_slab_spec()
        });
        let building = minimal_building(vec![conditioned_zone()], vec![first, second, slab]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the two-wall group converts");
        let first = &conversion.inputs[0];
        let second = &conversion.inputs[1];
        let slab_input = &conversion.inputs[2];
        assert!(matches!(
            first.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Wall
            }
        ));
        assert!(matches!(
            second.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Wall
            }
        ));
        assert!(matches!(
            slab_input.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Floor
            }
        ));
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(domain.area_m2, 79.0);
        assert_eq!(domain.exposed_perimeter_m, 36.0);
        assert_eq!(domain.below_grade_depth_m, 2.1336);
        assert_eq!(first.precomputed_rc[0].resistance_m2_k_w, 1.5);
        assert_eq!(second.precomputed_rc[0].resistance_m2_k_w, 2.5);
    }

    /// Connected walls keep their own real material layers while sharing one
    /// domain at the common burial depth.
    #[test]
    fn connected_walls_keep_their_own_material_layers() {
        use hares_envelope::GroundDriver;
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};
        use hares_physics::kiva_2d::FoundationFace;

        let spec = |depth_below_grade_m, r_wall_m2_k_w| FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: r_wall_m2_k_w,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut first = ground_wall_boundary(Some(spec(2.1336, 1.5)));
        first.id = "wall-a".to_string();
        first.area_m2 = 100.0;
        let mut second = ground_wall_boundary(Some(spec(2.1336, 2.5)));
        second.id = "wall-b".to_string();
        second.area_m2 = 50.0;
        let slab = slab_boundary(
            "slab-1",
            hares_input::hpxml::SlabThermalSpec {
                burial_depth_m: 2.1336,
                ..concrete_slab_spec()
            },
        );
        let building = minimal_building(vec![conditioned_zone()], vec![first, second, slab]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the uniform-depth group converts");

        for (input, expected_r) in conversion.inputs.iter().zip([1.5, 2.5, 0.0]).take(2) {
            assert!(matches!(
                input.ground_driver,
                GroundDriver::KivaInterface {
                    domain: 0,
                    face: FoundationFace::Wall
                }
            ));
            assert_eq!(input.precomputed_rc[0].resistance_m2_k_w, expected_r);
            assert!(input.reported_r_total_m2_k_w.is_none());
        }
        assert_eq!(conversion.ground_domains.len(), 1);
        assert_eq!(
            conversion.ground_domains[0].domain.below_grade_depth_m, 2.1336,
            "one domain uses the shared connected wall burial depth"
        );
    }

    /// Boundary IDs are not unique storage keys: HPXML walls without a
    /// SystemIdentifier all receive the parser's `unknown` fallback. Each
    /// boundary still retains its own real material layers in the shared group
    /// domain.
    #[test]
    fn same_named_ground_walls_keep_their_own_layers() {
        use hares_envelope::GroundDriver;
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};
        use hares_physics::kiva_2d::FoundationFace;

        let spec = |r_wall_m2_k_w| FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: r_wall_m2_k_w,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut first = ground_wall_boundary(Some(spec(1.5)));
        first.id = "unknown".to_string();
        let mut second = ground_wall_boundary(Some(spec(0.25)));
        second.id = "unknown".to_string();
        second.area_m2 = 50.0;
        let building = minimal_building(vec![conditioned_zone()], vec![first, second]);

        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("same-named boundaries retain separate thermal inputs");

        for (input, expected_r) in conversion.inputs.iter().zip([1.5, 0.25]) {
            let _ = &building.boundaries;
            assert!(matches!(
                input.ground_driver,
                GroundDriver::KivaInterface {
                    domain: 0,
                    face: FoundationFace::Wall
                }
            ));
            assert_eq!(input.precomputed_rc[0].resistance_m2_k_w, expected_r);
            assert!(input.reported_r_total_m2_k_w.is_none());
        }
        assert_eq!(conversion.ground_domains.len(), 1);
    }

    /// A connected foundation group's Kiva domain carries a single burial
    /// depth. With walls present, each slab is validated against the uniform
    /// wall depth and its exposed perimeter, so an unexplained slab fails
    /// closed naming the wall, the slab, both depths, and the expected depth.
    #[test]
    fn connected_slabs_with_conflicting_ground_inputs_fail_closed() {
        let mut other = concrete_slab_spec();
        other.burial_depth_m = 1.5;
        let base = slab_boundary("slab-a", concrete_slab_spec());
        let differing = slab_boundary("slab-b", other);
        for boundaries in [
            vec![base.clone(), differing.clone()],
            vec![differing.clone(), base.clone()],
        ] {
            let err = convert_wall_with_slabs(boundaries)
                .expect_err("an inconsistent connected slab must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("ground-wall")
                    && message.contains("slab-b")
                    && message.contains("2.13")
                    && message.contains("1.5"),
                "the wall-slab conflict must name both boundaries and depths: {message}"
            );
        }
    }

    /// A slab-only group has no wall perimeter to explain a depth difference,
    /// so two slabs in one space that disagree still fail closed naming both
    /// boundaries and depths rather than taking the first slab.
    #[test]
    fn connected_slabs_without_walls_with_conflicting_depths_fail_closed() {
        let mut other = concrete_slab_spec();
        other.burial_depth_m = 1.5;
        let base = slab_boundary("slab-a", concrete_slab_spec());
        let differing = slab_boundary("slab-b", other);
        for (boundaries, expected_depth) in [
            (vec![base.clone(), differing.clone()], "1.5"),
            (vec![differing, base], "2.13"),
        ] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("conflicting connected slabs must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("slab-a")
                    && message.contains("slab-b")
                    && message.contains("2.13")
                    && message.contains(expected_depth),
                "the slab-slab conflict must name both boundaries and depths: {message}"
            );
        }
    }

    #[test]
    fn connected_walls_with_conflicting_burial_depths_fail_closed() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let spec = |depth_below_grade_m, r_wall_m2_k_w| FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: r_wall_m2_k_w,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut deep = ground_wall_boundary(Some(spec(2.1336, 1.5)));
        deep.id = "wall-deep".to_string();
        let mut shallow = ground_wall_boundary(Some(spec(0.9144, 2.5)));
        shallow.id = "wall-shallow".to_string();
        shallow.area_m2 = 50.0;

        for boundaries in [vec![deep.clone(), shallow.clone()], vec![shallow, deep]] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("connected walls with different burial depths must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("wall-deep")
                    && message.contains("wall-shallow")
                    && message.contains("2.1336")
                    && message.contains("0.9144"),
                "the wall-wall conflict must name both boundaries and both depths: {message}"
            );
        }
    }

    #[test]
    fn connected_wall_and_slab_burial_depth_disagreement_fails_closed() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let wall_spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 2.1336,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let mut wall = ground_wall_boundary(Some(wall_spec));
        wall.id = "wall-full".to_string();

        // The wall's below-grade area and the slab's exposed perimeter predict
        // the full wall depth, with no walkout excess perimeter to dilute it,
        // so this slab depth is an unexplained mismatch rather than a
        // parser-derived dilution.
        let mut slab_spec = concrete_slab_spec();
        slab_spec.burial_depth_m = 1.6002;
        let slab = slab_boundary("slab-walkout", slab_spec);

        for boundaries in [vec![wall.clone(), slab.clone()], vec![slab, wall]] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("wall-slab burial depth disagreement must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("wall-full")
                    && message.contains("slab-walkout")
                    && message.contains("2.1336")
                    && message.contains("1.6002")
                    && message.contains("expected 2.1336"),
                "the wall-slab conflict must name both boundaries, both depths, and the expected depth: {message}"
            );
        }
    }

    #[test]
    fn burial_depth_roundoff_helper_pins_boundary_non_finite_and_zero_values() {
        let terms = 3usize;
        let reference = 2.1336_f64;
        let expected_bound = 8.0 * (terms + 1) as f64 * f64::EPSILON * reference;
        let bound = super::foundation_depth_roundoff_bound_m(reference, terms);
        assert_eq!(bound, expected_bound);
        assert_eq!(
            super::foundation_depth_roundoff_bound_m(-reference, terms),
            expected_bound
        );
        assert_eq!(
            super::foundation_depth_roundoff_bound_m(reference, 0),
            super::foundation_depth_roundoff_bound_m(reference, 1),
            "the summed-term count is floored at one"
        );

        assert!(super::burial_depths_agree_roundoff(
            reference, reference, terms
        ));
        assert!(super::burial_depths_agree_roundoff(0.0, 0.0, terms));
        assert!(super::burial_depths_agree_roundoff(-0.0, 0.0, terms));
        assert!(super::burial_depths_agree_roundoff(
            -reference, -reference, terms
        ));

        assert!(
            super::burial_depths_agree_roundoff(reference, reference + 0.5 * bound, terms),
            "half the derived bound is round-off agreement"
        );
        let few_ulp = reference + 3.0 * f64::EPSILON * reference;
        assert!(
            super::burial_depths_agree_roundoff(reference, few_ulp, terms),
            "a few ULPs of drift are within the derived envelope"
        );
        assert!(
            !super::burial_depths_agree_roundoff(reference, reference + 4.0 * bound, terms),
            "four times the derived bound is a physical disagreement"
        );
        assert!(
            !super::burial_depths_agree_roundoff(reference, reference + 1.0e-9, terms),
            "a nanometre-scale difference is far outside the derived envelope"
        );

        assert!(!super::burial_depths_agree_roundoff(0.0, 1.0e-300, terms));
        assert!(!super::burial_depths_agree_roundoff(1.0e-300, 0.0, terms));
        assert!(!super::burial_depths_agree_roundoff(-0.0, 1.0e-9, terms));
        assert!(!super::burial_depths_agree_roundoff(0.0, -1.0e-9, terms));

        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!super::burial_depths_agree_roundoff(value, 0.0, terms));
            assert!(!super::burial_depths_agree_roundoff(0.0, value, terms));
            assert!(!super::burial_depths_agree_roundoff(value, value, terms));
            assert!(!super::burial_depths_agree_roundoff(
                reference, value, terms
            ));
        }
    }

    /// Sub-nanometre floating-point disagreement between connected member
    /// burial depths (as produced by length-weighted slab resolution) is one
    /// shared depth, not a conflict.
    #[test]
    fn connected_foundation_members_tolerate_ulp_burial_depth_rounding() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let wall_spec = |depth_below_grade_m| FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let epsilon = 4.440892098500626e-16;
        let mut wall_a = ground_wall_boundary(Some(wall_spec(2.1336)));
        wall_a.id = "wall-a".to_string();
        let mut wall_b = ground_wall_boundary(Some(wall_spec(2.1336 + epsilon)));
        wall_b.id = "wall-b".to_string();
        wall_b.area_m2 = 50.0;
        let slab = slab_boundary(
            "slab-1",
            hares_input::hpxml::SlabThermalSpec {
                burial_depth_m: 2.1336,
                ..concrete_slab_spec()
            },
        );

        let wall_only = minimal_building(
            vec![conditioned_zone()],
            vec![wall_a.clone(), wall_b.clone()],
        );
        convert_building_boundaries(
            &wall_only,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("sub-nanometre wall-wall depth rounding is one shared depth");

        let with_slab = minimal_building(vec![conditioned_zone()], vec![wall_a, wall_b, slab]);
        let conversion = convert_building_boundaries(
            &with_slab,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("sub-nanometre wall-slab depth rounding is one shared depth");
        assert_eq!(
            conversion.ground_domains.len(),
            1,
            "the connected group builds one Kiva domain"
        );
    }

    /// Canonical NIST NZERTF geometry: one 150 ft wall at 7 ft depth and a
    /// 152 ft slab perimeter resolve the parser's 7 * 150 / 152 ft walkout
    /// depth, which matches `min(wall_depth, below_grade_area / perimeter)`
    /// and keeps the single domain at the wall depth.
    #[test]
    fn accepted_walkout_dilution_matches_nzertf_geometry() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;
        use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};

        let wall_depth_m = length_ft_to_m(7.0);
        let wall_area_m2 = area_ft2_to_m2(1200.0 * 7.0 / 8.0);
        let slab_area_m2 = area_ft2_to_m2(1453.0);
        let slab_perimeter_m = length_ft_to_m(152.0);
        let slab_depth_m = 2.105526315789474;
        let wall = typed_ground_wall(
            "FoundationWall1",
            wall_depth_m,
            length_ft_to_m(8.0),
            wall_area_m2,
        );
        let slab = slab_with_geometry("Slab1", slab_area_m2, slab_perimeter_m, slab_depth_m);

        for boundaries in [
            vec![wall.clone(), slab.clone()],
            vec![slab.clone(), wall.clone()],
        ] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let conversion = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("canonical NZERTF walkout dilution is parser-consistent geometry");
            assert_eq!(conversion.ground_domains.len(), 1);
            let domain = &conversion.ground_domains[0].domain;
            assert_eq!(domain.area_m2, slab_area_m2);
            assert_eq!(domain.exposed_perimeter_m, slab_perimeter_m);
            assert_eq!(
                domain.below_grade_depth_m.to_bits(),
                wall_depth_m.to_bits(),
                "the single domain keeps the uniform wall depth"
            );
            for (boundary, input) in building.boundaries.iter().zip(&conversion.inputs) {
                let expected_face = if boundary.id == "FoundationWall1" {
                    FoundationFace::Wall
                } else {
                    FoundationFace::Floor
                };
                assert!(matches!(
                    input.ground_driver,
                    GroundDriver::KivaInterface { domain: 0, face } if face == expected_face
                ));
            }
            let slab_boundary = building
                .boundaries
                .iter()
                .find(|boundary| boundary.id == "Slab1")
                .expect("Slab1 exists");
            assert_eq!(
                slab_boundary
                    .slab_spec
                    .as_ref()
                    .expect("Slab1 has a thermal spec")
                    .burial_depth_m,
                slab_depth_m,
                "the slab spec keeps its parser-derived diluted depth"
            );
        }
    }

    /// Canonical ResStock `bldg0005659` geometry: four 7 ft walls total
    /// 146.275 ft and the slab's 146.3 ft perimeter gives the parser's
    /// 2.1332354066985646 m depth, which is accepted and keeps the wall depth.
    #[test]
    fn accepted_walkout_dilution_matches_resstock_bldg0005659_geometry() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;
        use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};

        let wall_depth_m = length_ft_to_m(7.0);
        let wall_height_m = length_ft_to_m(8.0);
        let slab_area_m2 = area_ft2_to_m2(1228.0);
        let slab_perimeter_m = length_ft_to_m(146.3);
        let slab_depth_m = 2.1332354066985646;
        let walls: Vec<Boundary> = [376.1, 209.0, 376.1, 209.0]
            .iter()
            .enumerate()
            .map(|(index, gross_area_ft2)| {
                typed_ground_wall(
                    &format!("FoundationWall{}", index + 1),
                    wall_depth_m,
                    wall_height_m,
                    area_ft2_to_m2(gross_area_ft2 * 7.0 / 8.0),
                )
            })
            .collect();
        let slab = slab_with_geometry("Slab1", slab_area_m2, slab_perimeter_m, slab_depth_m);

        let mut forward = walls.clone();
        forward.push(slab.clone());
        let mut reversed = vec![slab];
        reversed.extend(walls.into_iter().rev());
        for boundaries in [forward, reversed] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let conversion = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("ResStock bldg0005659 walkout dilution is parser-consistent geometry");
            assert_eq!(conversion.ground_domains.len(), 1);
            let domain = &conversion.ground_domains[0].domain;
            assert_eq!(domain.area_m2, slab_area_m2);
            assert_eq!(domain.exposed_perimeter_m, slab_perimeter_m);
            assert_eq!(domain.below_grade_depth_m.to_bits(), wall_depth_m.to_bits());
            let mut wall_faces = 0usize;
            let mut floor_faces = 0usize;
            for input in &conversion.inputs {
                match input.ground_driver {
                    GroundDriver::KivaInterface {
                        domain: 0,
                        face: FoundationFace::Wall,
                    } => wall_faces += 1,
                    GroundDriver::KivaInterface {
                        domain: 0,
                        face: FoundationFace::Floor,
                    } => floor_faces += 1,
                    other => panic!("unexpected ground driver for bldg0005659: {other:?}"),
                }
            }
            assert_eq!(wall_faces, 4);
            assert_eq!(floor_faces, 1);
        }
    }

    /// Cached ResStock `bldg0000503` vented-crawlspace geometry: a shallow
    /// walkout dilution of a 3 ft wall (0.9144 m) over the 122.09 ft
    /// perimeter resolves the parser's 0.9133513761467889 m slab depth.
    #[test]
    fn accepted_crawlspace_dilution_matches_bldg0000503_geometry() {
        use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};

        let wall_depth_m = length_ft_to_m(3.0);
        let wall_height_m = length_ft_to_m(4.0);
        let wall_areas = [87.1, 156.8, 87.1, 156.8]
            .map(|gross_area_ft2| area_ft2_to_m2(gross_area_ft2 * 3.0 / 4.0));
        let slab_depth_m = 0.9133513761467889;
        let slab_perimeter_m: f64 = wall_areas.iter().sum::<f64>() / slab_depth_m;
        let mut boundaries: Vec<Boundary> = wall_areas
            .iter()
            .enumerate()
            .map(|(index, &area_m2)| {
                typed_ground_wall(
                    &format!("FoundationWall{}", index + 1),
                    wall_depth_m,
                    wall_height_m,
                    area_m2,
                )
            })
            .collect();
        boundaries.push(slab_with_geometry(
            "Slab1",
            area_ft2_to_m2(854.0),
            slab_perimeter_m,
            slab_depth_m,
        ));
        let building = minimal_building(vec![conditioned_zone()], boundaries);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("cached crawlspace walkout dilution is parser-consistent geometry");
        assert_eq!(conversion.ground_domains.len(), 1);
        assert_eq!(
            conversion.ground_domains[0]
                .domain
                .below_grade_depth_m
                .to_bits(),
            wall_depth_m.to_bits()
        );
    }

    /// Multiple slabs in one wall-connected group can legitimately have
    /// different exposed perimeters and therefore different parser-derived
    /// depths. Each slab is validated independently, and the domain depth is
    /// the maximum of the uniform wall depth and all slab depths independent
    /// of boundary order.
    #[test]
    fn connected_multiple_slabs_with_walls_accept_legitimate_different_perimeters() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;

        let wall_depth_m = 2.1336;
        let wall_area_m2 = 100.0;
        let wall = typed_ground_wall("wall-1", wall_depth_m, 2.4384, wall_area_m2);
        let slab_a = slab_with_geometry("slab-a", 79.0, 36.0, wall_depth_m);
        let diluted_depth_m = wall_area_m2 / 60.0;
        assert!(diluted_depth_m < wall_depth_m);
        let slab_b = slab_with_geometry("slab-b", 60.0, 60.0, diluted_depth_m);

        for boundaries in [
            vec![wall.clone(), slab_a.clone(), slab_b.clone()],
            vec![slab_b.clone(), wall.clone(), slab_a.clone()],
            vec![slab_a.clone(), slab_b.clone(), wall.clone()],
        ] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let conversion = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("each slab matches the walkout-dilution identity independently");
            assert_eq!(conversion.ground_domains.len(), 1);
            let domain = &conversion.ground_domains[0].domain;
            assert_eq!(domain.area_m2, 79.0 + 60.0);
            assert_eq!(domain.exposed_perimeter_m, 36.0 + 60.0);
            assert_eq!(domain.below_grade_depth_m.to_bits(), wall_depth_m.to_bits());
            for (boundary, input) in building.boundaries.iter().zip(&conversion.inputs) {
                let expected_face = if boundary.id == "wall-1" {
                    FoundationFace::Wall
                } else {
                    FoundationFace::Floor
                };
                assert!(matches!(
                    input.ground_driver,
                    GroundDriver::KivaInterface { domain: 0, face } if face == expected_face
                ));
            }
        }
    }

    /// One slab in a wall-connected multi-slab group whose depth does not
    /// match its own exposed-perimeter dilution fails closed naming the wall,
    /// that slab, both depths, and the expected depth.
    #[test]
    fn connected_multiple_slabs_with_walls_reject_one_inconsistent_slab() {
        let wall_depth_m = 2.1336;
        let wall_area_m2 = 100.0;
        let wall = typed_ground_wall("wall-1", wall_depth_m, 2.4384, wall_area_m2);
        let slab_a = slab_with_geometry("slab-a", 79.0, 36.0, wall_depth_m);
        let slab_b = slab_with_geometry("slab-b", 60.0, 60.0, wall_area_m2 / 60.0);
        let slab_c = slab_with_geometry("slab-c", 60.0, 60.0, wall_depth_m);
        let expected_depth_m = wall_area_m2 / 60.0;

        for boundaries in [
            vec![wall.clone(), slab_a.clone(), slab_b.clone(), slab_c.clone()],
            vec![slab_c, slab_b, slab_a, wall],
        ] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("an inconsistent slab in a wall-connected group must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("wall-1")
                    && message.contains("slab-c")
                    && message.contains(&format!("{wall_depth_m}"))
                    && message.contains(&format!("expected {expected_depth_m}")),
                "the wall-slab conflict must name the wall, inconsistent slab, depths, and expected depth: {message}"
            );
            assert!(
                !message.contains("slab-a") && !message.contains("slab-b"),
                "the legitimate slabs must not be blamed: {message}"
            );
        }
    }

    /// A slab at the full uniform wall depth on a walkout perimeter is not
    /// diluted as the parser requires, so it fails closed naming the expected
    /// depth.
    #[test]
    fn connected_wall_and_slab_full_depth_on_walkout_perimeter_fails_closed() {
        use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};

        let wall_depth_m = length_ft_to_m(7.0);
        let wall_area_m2 = area_ft2_to_m2(1200.0 * 7.0 / 8.0);
        let slab_perimeter_m = length_ft_to_m(152.0);
        let expected_depth_m = wall_depth_m.min(wall_area_m2 / slab_perimeter_m);
        assert!(expected_depth_m < wall_depth_m);
        let wall = typed_ground_wall(
            "FoundationWall1",
            wall_depth_m,
            length_ft_to_m(8.0),
            wall_area_m2,
        );
        let slab = slab_with_geometry(
            "Slab1",
            area_ft2_to_m2(1453.0),
            slab_perimeter_m,
            wall_depth_m,
        );

        for boundaries in [vec![wall.clone(), slab.clone()], vec![slab, wall]] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("a full-depth slab on a walkout perimeter must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("burial depth")
                    && message.contains("FoundationWall1")
                    && message.contains("Slab1")
                    && message.contains(&format!("{wall_depth_m}"))
                    && message.contains(&format!("expected {expected_depth_m}")),
                "the walkout conflict must name both boundaries, both depths, and expected depth: {message}"
            );
        }
    }

    /// A slab whose depth is not the parser's dilution ratio for the wall
    /// area and slab perimeter, including a small change outside round-off,
    /// fails closed.
    #[test]
    fn connected_wall_and_slab_wrong_dilution_ratio_fails_closed() {
        use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};

        let wall_depth_m = length_ft_to_m(7.0);
        let wall_area_m2 = area_ft2_to_m2(1200.0 * 7.0 / 8.0);
        let slab_perimeter_m = length_ft_to_m(152.0);
        let expected_depth_m = wall_depth_m.min(wall_area_m2 / slab_perimeter_m);
        let wall = typed_ground_wall(
            "FoundationWall1",
            wall_depth_m,
            length_ft_to_m(8.0),
            wall_area_m2,
        );

        for slab_depth_m in [
            expected_depth_m * 0.99,
            expected_depth_m + 64.0 * f64::EPSILON * expected_depth_m,
        ] {
            let slab = slab_with_geometry(
                "Slab1",
                area_ft2_to_m2(1453.0),
                slab_perimeter_m,
                slab_depth_m,
            );
            let building =
                minimal_building(vec![conditioned_zone()], vec![wall.clone(), slab.clone()]);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("an unexplained dilution ratio must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("FoundationWall1")
                    && message.contains("Slab1")
                    && message.contains(&format!("expected {expected_depth_m}")),
                "the dilution conflict must name both boundaries and expected depth: {message}"
            );
        }
    }

    /// Wall-wall depth disagreement is rejected before any slab check, even
    /// when a slab depth could be described by some mixed-wall average.
    #[test]
    fn connected_walls_mixed_depth_rejected_even_with_diluted_slab() {
        let deep = typed_ground_wall("wall-deep", 2.1336, 2.4384, 100.0);
        let shallow = typed_ground_wall("wall-shallow", 0.9144, 2.4384, 50.0);
        let slab = slab_with_geometry("slab-walkout", 79.0, 36.0, 1.5);

        for boundaries in [
            vec![deep.clone(), shallow.clone(), slab.clone()],
            vec![slab, shallow, deep.clone()],
        ] {
            let building = minimal_building(vec![conditioned_zone()], boundaries);
            let err = convert_building_boundaries(
                &building,
                1,
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect_err("mixed wall depths must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("walls in one ground group disagree on burial depth")
                    && message.contains("wall-deep")
                    && message.contains("wall-shallow")
                    && message.contains("2.1336")
                    && message.contains("0.9144"),
                "the wall-wall conflict must name both walls and depths: {message}"
            );
        }
    }

    /// A wall-slab depth difference just outside the derived round-off bound
    /// fails closed, while one within the bound is accepted.
    #[test]
    fn connected_wall_and_slab_depth_outside_roundoff_bound_fails_closed() {
        let wall_depth_m = 2.1336;
        let wall_area_m2 = 100.0;
        let wall = typed_ground_wall("wall-1", wall_depth_m, 2.4384, wall_area_m2);
        let bound = super::foundation_depth_roundoff_bound_m(wall_depth_m, 1);

        let accepted = slab_with_geometry("slab-accepted", 79.0, 36.0, wall_depth_m + 0.5 * bound);
        let building = minimal_building(
            vec![conditioned_zone()],
            vec![wall.clone(), accepted.clone()],
        );
        convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("round-off drift within the derived bound is accepted");

        let rejected = slab_with_geometry("slab-rejected", 79.0, 36.0, wall_depth_m + 4.0 * bound);
        let building = minimal_building(vec![conditioned_zone()], vec![wall, rejected]);
        let err = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("depth drift outside the derived bound must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("slab-rejected") && message.contains("expected"),
            "the conflict must name the slab and expected depth: {message}"
        );
    }

    /// Committed real ULP fixtures parse and convert without burial-depth
    /// rejection, and the worst 3-ULP crawlspace keeps its existing domain
    /// depth bits.
    #[test]
    fn committed_ulp_fixtures_accept_and_keep_their_ground_domain_depths() {
        let store = load_defaults_store();
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cases = [
            (
                "tests/fixtures/resstock/2025.1/bldg0352714/home.xml",
                Some(0.9144000000000001_f64),
            ),
            ("tests/fixtures/resstock/2025.1/bldg0000013/home.xml", None),
            ("tests/fixtures/resstock/2025.1/bldg0176775/home.xml", None),
            ("tests/fixtures/resstock/2024.2/bldg0000010/home.xml", None),
        ];
        for (relative, expected_depth) in cases {
            let building = hares_input::parse_hpxml(&root.join(relative))
                .unwrap_or_else(|error| panic!("{relative}: fixture parses: {error}"));
            let conversion = convert_building_boundaries(
                &building,
                building.zones.len().max(1),
                &store,
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .unwrap_or_else(|error| panic!("{relative}: fixture converts: {error}"));
            assert!(
                !conversion.ground_domains.is_empty(),
                "{relative}: the fixture has a ground domain"
            );
            if let Some(expected_depth) = expected_depth {
                assert!(
                    conversion.ground_domains.iter().any(|ground| {
                        ground.domain.below_grade_depth_m.to_bits() == expected_depth.to_bits()
                    }),
                    "{relative}: expected domain depth bits for {expected_depth}, got {:?}",
                    conversion
                        .ground_domains
                        .iter()
                        .map(|ground| ground.domain.below_grade_depth_m)
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    /// A connected group has one soil-domain edge-insulation boundary. Slabs
    /// that declare different edge insulation cannot silently inherit whichever
    /// declaration happens to appear first in the HPXML boundary list.
    #[test]
    fn connected_slabs_with_conflicting_edge_insulation_fail_closed() {
        let base = slab_boundary("slab-a", concrete_slab_spec());
        let mut insulated_spec = concrete_slab_spec();
        insulated_spec.perimeter_insulation_r_m2_k_w = 0.88;
        insulated_spec.perimeter_insulation_depth_m = 0.6096;
        let insulated = slab_boundary("slab-b", insulated_spec);

        for (order, second_id) in [
            (vec![base.clone(), insulated.clone()], "slab-b"),
            (vec![insulated, base], "slab-a"),
        ] {
            let err = convert_wall_with_slabs(order)
                .expect_err("conflicting connected edge insulation must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("edge insulation") && message.contains(second_id),
                "the conflict must name the second boundary {second_id}: {message}"
            );
        }
    }

    /// Zero-area placeholders are inert members of a connected foundation:
    /// they neither change the real slab's soil geometry nor create a domain
    /// when no positive-area foundation boundary remains.
    #[test]
    fn zero_area_slabs_do_not_contribute_to_ground_domains() {
        let real = slab_boundary("slab-real", concrete_slab_spec());
        let baseline = convert_slab(concrete_slab_spec()).expect("the real slab converts");
        let mut placeholder = slab_boundary("slab-placeholder", concrete_slab_spec());
        placeholder.area_m2 = 0.0;
        let building = minimal_building(
            vec![conditioned_zone()],
            vec![real.clone(), placeholder.clone()],
        );
        let mixed = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("a zero-area placeholder leaves the real foundation valid");

        assert_eq!(mixed.ground_domains.len(), 1);
        assert_eq!(
            mixed.ground_domains[0].domain, baseline.ground_domains[0].domain,
            "a zero-area slab must not change the connected foundation's area, perimeter, depth, or soil properties"
        );
        assert_eq!(
            mixed.ground_domains[0].floor_surface_resistance_m2_k_w,
            baseline.ground_domains[0].floor_surface_resistance_m2_k_w,
            "the placeholder must not change the real slab's warm-up resistance"
        );

        let placeholder_only = minimal_building(vec![conditioned_zone()], vec![placeholder]);
        let conversion = convert_building_boundaries(
            &placeholder_only,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("an entirely zero-area foundation is inert");
        assert!(
            conversion.ground_domains.is_empty(),
            "a zero-area slab alone must not create an invalid zero-area soil domain"
        );
    }

    /// Two slabs in one space with different concrete thicknesses are still
    /// one connected foundation group: they map to the same Kiva domain and
    /// each slab keeps its own concrete capacitor thickness.
    #[test]
    fn conflicting_connected_slabs_without_a_ground_wall_share_one_domain() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;

        let base = slab_boundary("slab-a", concrete_slab_spec());
        let differing = slab_boundary(
            "slab-b",
            hares_input::hpxml::SlabThermalSpec {
                thickness_m: 0.2032,
                ..concrete_slab_spec()
            },
        );
        let building = minimal_building(vec![conditioned_zone()], vec![base, differing]);
        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("a slab-only group shares one domain");
        assert_eq!(conversion.inputs.len(), 2);
        assert!(conversion.inputs.iter().all(|input| matches!(
            input.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Floor
            }
        )));
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(domain.area_m2, 158.0);
        assert_eq!(domain.exposed_perimeter_m, 72.0);
        assert!(
            conversion.inputs[1].precomputed_rc[0].resistance_m2_k_w
                > conversion.inputs[0].precomputed_rc[0].resistance_m2_k_w,
            "each slab keeps its own concrete thickness"
        );
    }

    /// Identical slabs in one connected space resolve to the same group
    /// domain regardless of the order they appear in the boundary list.
    #[test]
    fn identical_connected_slabs_resolve_independently_of_boundary_order() {
        let first = slab_boundary("slab-a", concrete_slab_spec());
        let second = slab_boundary("slab-b", concrete_slab_spec());
        let a_first = convert_wall_with_slabs(vec![first.clone(), second.clone()])
            .expect("identical connected slabs share one group model");
        let b_first = convert_wall_with_slabs(vec![second, first])
            .expect("identical connected slabs share one group model");
        assert_eq!(a_first.ground_domains.len(), 1);
        assert_eq!(b_first.ground_domains.len(), 1);
        let a = &a_first.ground_domains[0].domain;
        let b = &b_first.ground_domains[0].domain;
        assert_eq!(a.area_m2.to_bits(), b.area_m2.to_bits());
        assert_eq!(
            a.exposed_perimeter_m.to_bits(),
            b.exposed_perimeter_m.to_bits()
        );
        assert_eq!(
            a.below_grade_depth_m.to_bits(),
            b.below_grade_depth_m.to_bits()
        );
    }

    /// Ground-coupled walls without a slab in one thermal zone are one
    /// connected foundation group: they share one Kiva domain whose floor
    /// area uses the square-plan approximation from the walls' exposed
    /// perimeter, and each wall retains its own real layer resistance.
    #[test]
    fn slab_less_ground_walls_share_one_connected_domain() {
        use hares_envelope::GroundDriver;
        use hares_physics::kiva_2d::FoundationFace;

        let mut first = ground_wall_boundary(None);
        first.id = "wall-a".to_string();
        first.foundation_depth_m = Some(1.0668);
        let mut second = ground_wall_boundary(None);
        second.id = "wall-b".to_string();
        second.area_m2 = 50.0;
        second.foundation_depth_m = Some(1.0668);
        let building = minimal_building(vec![conditioned_zone()], vec![first, second]);

        let conversion = convert_building_boundaries(
            &building,
            1,
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("slab-less walls share one connected domain");
        assert_eq!(conversion.inputs.len(), 2);
        assert!(conversion.inputs.iter().all(|input| matches!(
            input.ground_driver,
            GroundDriver::KivaInterface {
                domain: 0,
                face: FoundationFace::Wall
            }
        )));
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        let expected_perimeter = 100.0 / 2.1336 + 50.0 / 2.1336;
        assert!((domain.exposed_perimeter_m - expected_perimeter).abs() < 1e-9);
        assert!((domain.area_m2 - (expected_perimeter / 4.0).powi(2)).abs() < 1e-9);
        assert_eq!(domain.below_grade_depth_m, 2.1336);
        assert!(
            conversion
                .inputs
                .iter()
                .all(|input| input.reported_r_total_m2_k_w.is_none())
        );
    }

    /// The reduced model has no composition rule for exterior horizontal and
    /// partial under-slab edge insulation, so the combination fails explicitly
    /// rather than silently dropping either declared layer.
    #[test]
    fn dual_horizontal_edge_insulation_is_rejected() {
        let spec = hares_input::hpxml::SlabThermalSpec {
            exterior_horizontal_insulation_r_m2_k_w: 1.32,
            exterior_horizontal_insulation_width_m: 0.6096,
            under_slab_insulation_r_m2_k_w: 2.64,
            under_slab_insulation_width_m: 0.6096,
            ..concrete_slab_spec()
        };

        let err = convert_slab(spec).expect_err("unsupported dual horizontal insulation must fail");
        let message = err.to_string();
        assert!(
            message.contains("slab-1") && message.contains("cannot be combined"),
            "the error must name the slab and unsupported combination: {message}"
        );
    }

    /// Declared edge insulation must reach the ISO validator even when its
    /// geometry is incomplete or its resistance is negative. Dropping such a
    /// declaration during conversion would silently produce an uninsulated slab.
    #[test]
    fn slab_edge_insulation_with_invalid_geometry_or_resistance_is_rejected() {
        type Mutation = fn(&mut hares_input::hpxml::SlabThermalSpec);
        let cases: [(&str, Mutation); 5] = [
            ("vertical_edge_insulation.extent_m", |spec| {
                spec.perimeter_insulation_r_m2_k_w = 0.88;
                spec.perimeter_insulation_depth_m = 0.0;
            }),
            ("horizontal_edge_insulation.extent_m", |spec| {
                spec.under_slab_insulation_r_m2_k_w = 0.88;
                spec.under_slab_insulation_width_m = 0.0;
            }),
            ("horizontal_edge_insulation.extent_m", |spec| {
                spec.exterior_horizontal_insulation_r_m2_k_w = 0.88;
                spec.exterior_horizontal_insulation_width_m = 0.0;
            }),
            ("vertical_edge_insulation.r_m2_k_w", |spec| {
                spec.perimeter_insulation_r_m2_k_w = -0.1;
                spec.perimeter_insulation_depth_m = 0.6096;
            }),
            ("horizontal_edge_insulation.extent_m", |spec| {
                spec.exterior_horizontal_insulation_r_m2_k_w = 0.88;
                spec.exterior_horizontal_insulation_width_m = 0.6096;
                spec.under_slab_insulation_r_m2_k_w = 0.88;
                spec.under_slab_insulation_width_m = 0.0;
            }),
        ];

        for (field, mutate) in cases {
            let mut spec = concrete_slab_spec();
            mutate(&mut spec);
            let err = convert_slab(spec)
                .expect_err("invalid declared edge insulation must not become an uninsulated slab");
            let message = err.to_string();
            assert!(
                message.contains("slab-1") && message.contains(field),
                "the error must name the slab and {field}: {message}"
            );
        }
    }

    fn base_xml_building() -> hares_input::Building {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
        hares_input::parse_hpxml(&path).expect("base.xml parses")
    }

    fn assert_close(actual: f64, expected: f64, tolerance: f64, label: &str) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{label}: expected {expected}, got {actual} (tolerance {tolerance})"
        );
    }

    fn window_record(id: &str, attached_to_wall_id: Option<&str>) -> hares_input::hpxml::Window {
        hares_input::hpxml::Window {
            id: id.to_string(),
            area_m2: 4.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(1.8),
            shgc: Some(0.4),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: attached_to_wall_id.map(str::to_string),
            height: None,
            overhang: None,
        }
    }

    fn envelope_conditions_building(
        storeys_above_grade: f64,
        ceiling_height_m: f64,
    ) -> hares_input::Building {
        let mut building = minimal_building(vec![conditioned_zone()], Vec::new());
        building.site.site_type = Some(hares_input::hpxml::SiteType::Suburban);
        building.floors_above_grade = storeys_above_grade;
        building.ceiling_height_m = ceiling_height_m;

        let mut wall = lut_wall("wall", None);
        wall.finish_type = Some("wood siding".to_string());
        wall.assembly_r_value_m2_k_w = Some(5.0);

        let mut roof = lut_wall("roof", None);
        roof.boundary_type = BoundaryType::Roof;
        roof.tilt_deg = Some(0.0);
        roof.area_m2 = 100.0;
        roof.finish_type = Some("asphalt or fiberglass shingles".to_string());
        roof.assembly_r_value_m2_k_w = Some(5.0);

        let mut window = lut_wall("win", None);
        window.boundary_type = BoundaryType::Window;
        window.area_m2 = 4.0;
        window.assembly_r_value_m2_k_w = None;

        building.windows.push(window_record("win", Some("wall")));
        building.boundaries = vec![
            wall,
            roof,
            window,
            slab_boundary("slab", concrete_slab_spec()),
        ];
        building
    }

    #[test]
    fn attic_floor_centroid_follows_space_kind_with_a_custom_zone_key() {
        let mut building = base_xml_building();
        let attic = building
            .zones
            .iter_mut()
            .find(|zone| zone.kind == hares_types::SpaceKind::Attic)
            .expect("base.xml has an attic");
        let legacy_key = attic.key.clone();
        attic.key = hares_types::ZoneKey::from("upper_attic");
        for boundary in &mut building.boundaries {
            for endpoint in [&mut boundary.interior, &mut boundary.exterior] {
                if let hares_types::ZoneRef::Modelled(key) = endpoint
                    && *key == legacy_key
                {
                    *key = attic.key.clone();
                }
            }
        }
        let floor_index = building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "Floor1")
            .expect("base.xml has its attic floor");
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the renamed attic converts");
        assert_close(
            conversion.exterior_conditions[floor_index].centroid_height_m,
            hares_physics::units::length_ft_to_m(9.0),
            1e-9,
            "an attic floor keeps its wall-top centroid under a canonical custom key",
        );
    }

    /// Centroid heights follow OpenStudio-HPXML `geometry.rb` surface placement
    /// on a real parsed HPXML: wall height is 8 ft times conditioned storeys
    /// above grade from the foundation top, roofs sit at the walls top plus
    /// half their pitched rise, attic ceilings sit at the walls top, rim
    /// joists and doors sit at their OpenStudio-HPXML heights, above-grade
    /// foundation walls sit at half their exposed height, fenestration uses
    /// its aperture height, and ground-contact surfaces take the 0.03 m grade
    /// wind height.
    #[test]
    fn centroid_heights_follow_openstudio_hpxml_surface_geometry() {
        use hares_physics::units::length_ft_to_m;

        let building = base_xml_building();
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("base.xml converts");
        assert_eq!(
            conversion.exterior_conditions.len(),
            building.boundaries.len(),
            "conditions are index-aligned with the boundaries"
        );
        let condition = |id: &str| {
            let index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == id)
                .unwrap_or_else(|| panic!("base.xml has boundary '{id}'"));
            &conversion.exterior_conditions[index]
        };

        let foundation_top = length_ft_to_m(1.0);
        let walls_top = length_ft_to_m(9.0);
        let wall_centroid = foundation_top + 0.5 * length_ft_to_m(8.0);
        assert_close(
            condition("Wall1").centroid_height_m,
            wall_centroid,
            1e-9,
            "conditioned wall centroid",
        );
        assert_close(
            condition("Wall2").centroid_height_m,
            wall_centroid,
            1e-9,
            "attic gable wall centroid",
        );
        assert_close(
            condition("RimJoist1").centroid_height_m,
            foundation_top + 0.5 * length_ft_to_m(1.0),
            1e-9,
            "rim joist centroid",
        );
        assert_close(
            condition("Floor1").centroid_height_m,
            walls_top,
            1e-9,
            "attic ceiling centroid",
        );
        assert_close(
            condition("Door1").centroid_height_m,
            foundation_top + 0.5 * length_ft_to_m(6.67),
            1e-9,
            "door centroid",
        );
        assert_close(
            condition("Window1").centroid_height_m,
            foundation_top + 0.5 * length_ft_to_m(4.0),
            1e-9,
            "default-height window centroid",
        );
        assert_close(
            condition("FoundationWall1").centroid_height_m,
            0.03,
            1e-12,
            "ground-coupled foundation wall uses grade height",
        );
        assert_close(
            condition("FoundationWall1__above_grade").centroid_height_m,
            0.5 * (length_ft_to_m(8.0) - length_ft_to_m(7.0)),
            1e-9,
            "above-grade foundation strip centroid",
        );
        assert_close(
            condition("Slab1").centroid_height_m,
            0.03,
            1e-12,
            "slab uses grade height",
        );

        let roof = building
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "Roof1")
            .expect("Roof1 exists");
        let roof_tilt_rad = roof.tilt_deg.expect("roof pitch parsed").to_radians();
        let expected_roof =
            walls_top + 0.5 * libm::sin(roof_tilt_rad) * roof.area_m2.max(0.0).sqrt();
        assert_close(
            condition("Roof1").centroid_height_m,
            expected_roof,
            1e-9,
            "pitched roof centroid at z_origin",
        );
        assert!(
            condition("Roof1").centroid_height_m > walls_top,
            "a pitched roof centroid sits above the walls top"
        );

        // An exterior floor (as opposed to the attic ceiling) sits at the
        // foundation top.
        let mut exterior_floor_building = building.clone();
        let floor = exterior_floor_building
            .boundaries
            .iter_mut()
            .find(|boundary| boundary.id == "Floor1")
            .expect("Floor1 exists");
        floor.exterior = hares_types::ZoneRef::Outdoor;
        floor.floor_or_ceiling = Some(hares_input::hpxml::building::FloorOrCeiling::Floor);
        floor.tilt_deg = Some(180.0);
        let floor_conversion = convert_building_boundaries(
            &exterior_floor_building,
            exterior_floor_building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the exterior floor converts");
        let floor_index = exterior_floor_building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "Floor1")
            .expect("Floor1 exists");
        assert_close(
            floor_conversion.exterior_conditions[floor_index].centroid_height_m,
            foundation_top,
            1e-9,
            "exterior floor centroid",
        );
    }

    /// A malformed declared foundation-top input fails conversion instead of
    /// silently becoming a zero-height foundation.
    #[test]
    fn malformed_unit_height_above_grade_fails_boundary_conversion() {
        let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml").replace(
            "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>",
            "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>\
                 <UnitHeightAboveGrade>not-a-height</UnitHeightAboveGrade>",
        );
        let building = hares_input::hpxml::parse_hpxml_str(&xml)
            .expect("the document reaches boundary conversion");
        let error = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a malformed UnitHeightAboveGrade must fail closed");
        assert!(
            error.to_string().contains("UnitHeightAboveGrade"),
            "the error names the malformed element: {error}"
        );
    }

    /// Defaulted foundation-wall dimensions do not erase an explicitly raised
    /// unit. OpenStudio-HPXML defaults the wall height and burial depth to one
    /// foot while retaining UnitHeightAboveGrade as the foundation top.
    #[test]
    fn defaulted_foundation_dimensions_keep_unit_height_above_grade() {
        use hares_physics::units::length_ft_to_m;

        let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace(
                "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>",
                "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>\
                 <UnitHeightAboveGrade>2.0</UnitHeightAboveGrade>",
            )
            .replace(
                "<Height>8.0</Height>\n            <Area>1200.0</Area>",
                "<Area>1200.0</Area>",
            )
            .replace("<DepthBelowGrade>7.0</DepthBelowGrade>\n", "")
            .replace(
                "<DistanceToBottomOfInsulation>8.0</DistanceToBottomOfInsulation>",
                "",
            );
        let building = hares_input::hpxml::parse_hpxml_str(&xml)
            .expect("defaulted foundation dimensions parse");
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("defaulted foundation dimensions convert");
        let condition = |id: &str| {
            let index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == id)
                .unwrap_or_else(|| panic!("boundary '{id}' exists"));
            &conversion.exterior_conditions[index]
        };

        assert_close(
            condition("Wall1").centroid_height_m,
            length_ft_to_m(6.0),
            1e-9,
            "wall centroid above the raised unit",
        );
        let roof = building
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "Roof1")
            .expect("Roof1 exists");
        let expected_roof = length_ft_to_m(10.0)
            + 0.5
                * libm::sin(roof.tilt_deg.expect("roof pitch").to_radians())
                * roof.area_m2.sqrt();
        assert_close(
            condition("Roof1").centroid_height_m,
            expected_roof,
            1e-9,
            "roof centroid above the raised unit",
        );
    }

    /// An above-grade foundation wall with an attached aperture uses the
    /// notched polygon's EnergyPlus centroid, not the unnotched rectangle's
    /// midpoint. EnergyPlus averages the vertices of a polygon with at least
    /// five sides; OpenStudio-HPXML's notch adds two vertices at the aperture's
    /// bottom edge.
    #[test]
    fn foundation_wall_centroid_includes_subsurface_notch_vertices() {
        use hares_physics::units::length_ft_to_m;

        let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>10.0</Area>\
                      <Azimuth>0</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                      <FractionOperable>0.5</FractionOperable>\
                      <AttachedToWall idref='FoundationWall1'/></Window>";
        let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace("</Windows>", &format!("{window}</Windows>"));
        let building =
            hares_input::hpxml::parse_hpxml_str(&xml).expect("the foundation window parses");
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the foundation window building converts");
        let index = building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "FoundationWall1__above_grade")
            .expect("the above-grade foundation strip exists");
        let boundary = &building.boundaries[index];
        assert!(boundary.subsurface_area_m2 > 0.0);

        // The source wall is 150 ft long above grade. OpenStudio-HPXML makes
        // the notch 15 ft wide and 2/3 ft high. Its six vertices have relative
        // heights [0, 1, 1, 1/3, 1/3, 0] ft, whose mean is 4/9 ft.
        assert_close(
            conversion.exterior_conditions[index].centroid_height_m,
            length_ft_to_m(4.0 / 9.0),
            1e-9,
            "notched above-grade foundation wall centroid",
        );

        // Oversized notch (subsurface area >= 10% of the exposed strip's gross
        // face): OpenStudio-HPXML `geometry.rb::create_wall_vertices` clamps
        // `sub_height = height - 0.1` in metres, leaving 0.1 m below the notch
        // so the six-vertex mean is `(exposed_height_m + 0.1) / 3.0`.
        let large_window = "<Window><SystemIdentifier id='LargeBasementWindow'/><Area>20.0</Area>\
                            <Azimuth>0</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                            <FractionOperable>0.5</FractionOperable>\
                            <AttachedToWall idref='FoundationWall1'/></Window>";
        let clamped_xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
            .replace("</Windows>", &format!("{large_window}</Windows>"));
        let clamped_building = hares_input::hpxml::parse_hpxml_str(&clamped_xml)
            .expect("the large foundation window parses");
        let clamped_conversion = convert_building_boundaries(
            &clamped_building,
            clamped_building.zones.len().max(1),
            &load_defaults_store(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the clamped foundation window building converts");
        let clamped_index = clamped_building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "FoundationWall1__above_grade")
            .expect("the clamped above-grade foundation strip exists");
        let exposed_height_m = length_ft_to_m(1.0);
        let expected_clamped_centroid_m = (exposed_height_m + 0.1) / 3.0;
        assert_close(
            clamped_conversion.exterior_conditions[clamped_index].centroid_height_m,
            expected_clamped_centroid_m,
            1e-9,
            "clamped notched above-grade foundation wall leaves 0.1 m remainder",
        );
    }

    /// Skylights take the parent roof's pitch and their own area-derived width
    /// for the OpenStudio-HPXML pitched-plane centroid; a window with an
    /// overhang-derived aperture height takes half that height above the
    /// foundation top.
    #[test]
    fn skylight_and_overhang_window_centroids_follow_declared_aperture() {
        use hares_input::hpxml::WindowHeight;

        let mut building = minimal_building(vec![conditioned_zone()], Vec::new());
        building.site.site_type = Some(hares_input::hpxml::SiteType::Suburban);
        building.ceiling_height_m = 2.4384;
        building.floors_above_grade = 1.0;

        let mut roof = lut_wall("roof", None);
        roof.boundary_type = BoundaryType::Roof;
        roof.tilt_deg = Some(libm::atan(6.0 / 12.0).to_degrees());
        roof.area_m2 = 100.0;
        roof.assembly_r_value_m2_k_w = Some(5.0);

        let mut skylight = lut_wall("sky", None);
        skylight.boundary_type = BoundaryType::Skylight;
        skylight.area_m2 = 4.0;
        skylight.tilt_deg = Some(0.0);
        skylight.assembly_r_value_m2_k_w = None;
        building.skylights.push(window_record("sky", Some("roof")));

        let mut window = lut_wall("win", None);
        window.boundary_type = BoundaryType::Window;
        window.area_m2 = 3.0;
        window.assembly_r_value_m2_k_w = None;
        let mut window_meta = window_record("win", Some("roof"));
        window_meta.height = Some(WindowHeight::Configured(1.5));
        building.windows.push(window_meta);

        building.boundaries = vec![roof, skylight, window];
        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &hares_input::DefaultsStore::empty(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("roof, skylight and window convert");
        let condition = |id: &str| {
            let index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == id)
                .unwrap_or_else(|| panic!("boundary '{id}' exists"));
            &conversion.exterior_conditions[index]
        };

        let expected_skylight = 2.4384 + 0.5 * libm::sin(libm::atan(6.0 / 12.0)) * 4.0_f64.sqrt();
        assert_close(
            condition("sky").centroid_height_m,
            expected_skylight,
            1e-9,
            "skylight centroid uses parent roof pitch and skylight width",
        );
        assert_close(
            condition("win").centroid_height_m,
            0.5 * 1.5,
            1e-12,
            "window centroid uses its declared aperture height",
        );
    }

    /// OpenStudio-HPXML uses overhang distances for EnergyPlus window geometry
    /// only when the overhang depth is positive. A zero-depth declaration keeps
    /// its aperture for natural ventilation but the window keeps the 4 ft
    /// default; a positive depth still supplies the height even when another
    /// field prevents construction of the shading geometry.
    #[test]
    fn window_centroid_uses_overhang_height_only_for_positive_depth() {
        use hares_physics::units::length_ft_to_m;

        for (depth, top, bottom, expected_height_ft) in
            [(0.0, 1.0, 4.0, 4.0), (2.0, -1.0, 4.0, 5.0)]
        {
            let overhang = format!(
                "<Overhangs><Depth>{depth}</Depth>\
                 <DistanceToTopOfWindow>{top}</DistanceToTopOfWindow>\
                 <DistanceToBottomOfWindow>{bottom}</DistanceToBottomOfWindow></Overhangs>"
            );
            let xml = include_str!("../../../../tests/fixtures/hpxml/ochre_samples/base.xml")
                .replacen(
                    "<AttachedToWall idref='Wall1'/>\n          </Window>",
                    &format!("<AttachedToWall idref='Wall1'/>{overhang}\n          </Window>"),
                    1,
                );
            let building =
                hares_input::hpxml::parse_hpxml_str(&xml).expect("the overhung window parses");
            assert!(building.windows[0].overhang.is_none());
            let conversion = convert_building_boundaries(
                &building,
                building.zones.len().max(1),
                &load_defaults_store(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("the overhung window building converts");
            let index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == "Window1")
                .expect("Window1 exists");
            assert_close(
                conversion.exterior_conditions[index].centroid_height_m,
                length_ft_to_m(1.0 + 0.5 * expected_height_ft),
                1e-9,
                "window centroid with the declared overhang depth",
            );
        }
    }

    /// The pinned 1-storey 8 ft flat-roof, wall and grade centroids under
    /// suburban terrain produce the 2.4384 m / 1.2192 m / 0.03 m heights and
    /// 0.52547 / 0.45115 / 0.19969 local wind factors, and the local wind
    /// speed is what the static exterior film baseline evaluates.
    #[test]
    fn suburban_terrain_wind_factors_match_surface_centroid_oracles() {
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};

        let mut building = minimal_building(vec![conditioned_zone()], Vec::new());
        building.site.site_type = Some(hares_input::hpxml::SiteType::Suburban);
        building.ceiling_height_m = 2.4384;
        building.floors_above_grade = 1.0;

        let mut wall = lut_wall("wall", None);
        wall.finish_type = Some("wood siding".to_string());
        wall.assembly_r_value_m2_k_w = Some(5.0);
        let mut roof = lut_wall("roof", None);
        roof.boundary_type = BoundaryType::Roof;
        roof.tilt_deg = Some(0.0);
        roof.area_m2 = 100.0;
        roof.finish_type = Some("asphalt or fiberglass shingles".to_string());
        roof.assembly_r_value_m2_k_w = Some(5.0);
        building.boundaries = vec![wall, roof, slab_boundary("slab", concrete_slab_spec())];

        let conversion = convert_building_boundaries(
            &building,
            building.zones.len().max(1),
            &hares_input::DefaultsStore::empty(),
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the building converts");
        let condition = |id: &str| {
            let index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == id)
                .unwrap_or_else(|| panic!("boundary '{id}' exists"));
            &conversion.exterior_conditions[index]
        };

        let wall_conditions = condition("wall");
        assert_close(
            wall_conditions.centroid_height_m,
            1.2192,
            1e-9,
            "1-storey 8 ft wall centroid",
        );
        assert_close(
            wall_conditions.local_wind_factor,
            0.45115,
            5e-6,
            "1-storey wall suburban wind factor",
        );

        let roof_conditions = condition("roof");
        assert_close(
            roof_conditions.centroid_height_m,
            2.4384,
            1e-9,
            "1-storey 8 ft flat roof centroid",
        );
        assert_close(
            roof_conditions.local_wind_factor,
            0.52547,
            5e-6,
            "flat roof suburban wind factor",
        );

        let grade_conditions = condition("slab");
        assert_close(
            grade_conditions.centroid_height_m,
            0.03,
            1e-12,
            "grade wind height",
        );
        assert_close(
            grade_conditions.local_wind_factor,
            0.19969,
            5e-6,
            "grade suburban wind factor",
        );

        // The wall's static exterior film baseline evaluates the local wind
        // speed (mean wind times the local factor) with the stored roughness.
        let wall_index = building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "wall")
            .expect("wall exists");
        let local_wind = 2.0 * wall_conditions.local_wind_factor;
        let (_, expected_r_ext) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            local_wind,
            10.0,
            10.0,
            SurfaceRoughness::Rough,
        );
        assert_eq!(
            conversion.inputs[wall_index]
                .r_film_exterior_m2_k_w
                .to_bits(),
            expected_r_ext.to_bits(),
            "the conversion's static baseline film uses the local wind speed and roughness"
        );
    }

    /// Changing the site terrain or the building's storey height moves the
    /// static exterior film baseline for outdoor opaque surfaces and outdoor
    /// fenestration (higher local wind lowers the site convective R_ext), while
    /// the window Step-1 r_glass/r_film_int decomposition and ground-contact
    /// zero exterior film stay untouched.
    #[test]
    fn site_type_and_storey_height_move_outdoor_film_baselines() {
        use hares_physics::solar::window_u_factor_decomposition;

        let (expected_r_glass, expected_r_int, _expected_window_r_ext) =
            window_u_factor_decomposition(1.8).expect("1.8 W/(m2 K) is a valid U-factor");

        let convert = |building: &hares_input::Building| {
            convert_building_boundaries(
                building,
                building.zones.len().max(1),
                &hares_input::DefaultsStore::empty(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("the envelope converts")
        };
        let index = |building: &hares_input::Building, id: &str| {
            building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == id)
                .unwrap_or_else(|| panic!("boundary '{id}' exists"))
        };

        let terrains = [
            hares_input::hpxml::SiteType::Rural,
            hares_input::hpxml::SiteType::Suburban,
            hares_input::hpxml::SiteType::Urban,
        ];
        let mut wall_r_ext = Vec::new();
        let mut roof_r_ext = Vec::new();
        let mut window_r_ext = Vec::new();
        for site_type in terrains {
            let mut building = envelope_conditions_building(1.0, 2.4384);
            building.site.site_type = Some(site_type);
            let conversion = convert(&building);
            let wall_index = index(&building, "wall");
            let roof_index = index(&building, "roof");
            let window_index = index(&building, "win");
            let slab_index = index(&building, "slab");

            wall_r_ext.push(conversion.inputs[wall_index].r_film_exterior_m2_k_w);
            roof_r_ext.push(conversion.inputs[roof_index].r_film_exterior_m2_k_w);
            window_r_ext.push(conversion.inputs[window_index].r_film_exterior_m2_k_w);
            assert_eq!(
                conversion.inputs[window_index].fallback_r_m2_k_w.to_bits(),
                expected_r_glass.to_bits(),
                "{site_type:?}: window r_glass is the Step-1 decomposition"
            );
            assert_eq!(
                conversion.inputs[window_index]
                    .r_film_interior_m2_k_w
                    .to_bits(),
                expected_r_int.to_bits(),
                "{site_type:?}: window interior film is the Step-1 value"
            );
            let local_wind = 2.0 * conversion.exterior_conditions[window_index].local_wind_factor;
            let (_, expected_r_ext_conv) = film_resistances(
                90.0,
                ZoneLabel::Conditioned,
                ZoneLabel::Outdoor,
                local_wind,
                10.0,
                10.0,
                SurfaceRoughness::VerySmooth,
            );
            let h_rad = linearised_h_rad(EMISSIVITY_WINDOW, 10.0 + CELSIUS_TO_KELVIN);
            let expected_combined = 1.0 / (1.0 / expected_r_ext_conv + h_rad);
            assert_eq!(
                conversion.inputs[window_index]
                    .r_film_exterior_m2_k_w
                    .to_bits(),
                expected_combined.to_bits(),
                "{site_type:?}: outdoor window exterior film is the site combined film"
            );
            assert_eq!(
                conversion.inputs[slab_index].r_film_exterior_m2_k_w, 0.0,
                "{site_type:?}: ground-side exterior film stays zero"
            );
        }
        for pair in wall_r_ext.windows(2) {
            assert!(
                pair[0] < pair[1],
                "Rural to Suburban to Urban wind lowers local wind and raises R_ext: {wall_r_ext:?}"
            );
        }
        for pair in window_r_ext.windows(2) {
            assert!(
                pair[0] < pair[1],
                "Rural to Suburban to Urban wind raises the combined window R_ext: {window_r_ext:?}"
            );
        }
        for pair in roof_r_ext.windows(2) {
            assert!(
                pair[0] < pair[1],
                "Rural to Suburban to Urban wind raises roof R_ext: {roof_r_ext:?}"
            );
        }

        let one_storey = convert(&envelope_conditions_building(1.0, 2.4384));
        let two_storey = convert(&envelope_conditions_building(2.0, 2.4384));
        for id in ["wall", "roof"] {
            let building_one = envelope_conditions_building(1.0, 2.4384);
            let building_two = envelope_conditions_building(2.0, 2.4384);
            let one = &one_storey.inputs[index(&building_one, id)];
            let two = &two_storey.inputs[index(&building_two, id)];
            assert!(
                two.r_film_exterior_m2_k_w < one.r_film_exterior_m2_k_w,
                "{id}: a taller storey raises the local wind and lowers R_ext: two={} one={}",
                two.r_film_exterior_m2_k_w,
                one.r_film_exterior_m2_k_w
            );
        }
        let building_one = envelope_conditions_building(1.0, 2.4384);
        let building_two = envelope_conditions_building(2.0, 2.4384);
        let window_one = &one_storey.inputs[index(&building_one, "win")];
        let window_two = &two_storey.inputs[index(&building_two, "win")];
        assert_eq!(
            window_two.fallback_r_m2_k_w.to_bits(),
            window_one.fallback_r_m2_k_w.to_bits(),
            "storey height leaves window r_glass untouched"
        );
        assert_eq!(
            window_two.r_film_interior_m2_k_w.to_bits(),
            window_one.r_film_interior_m2_k_w.to_bits(),
            "storey height leaves window Step-1 interior film untouched"
        );
        assert_eq!(
            one_storey.inputs[index(&building_one, "slab")].r_film_exterior_m2_k_w,
            0.0,
            "storey height leaves ground-side film zero"
        );
    }

    /// Outdoor fenestration's site baseline exterior film combines the site
    /// DOE-2 convection with linearised radiation at the programmatically
    /// supplied Boundary emittance, defaulting to the 0.84 NFRC glass value when
    /// absent. HPXML and synthetic windows currently always leave it unset, so
    /// only the programmatic Boundary contract selects another value.
    #[test]
    fn outdoor_window_site_baseline_film_uses_programmatic_boundary_emittance() {
        let convert = |building: &hares_input::Building| {
            convert_building_boundaries(
                building,
                building.zones.len().max(1),
                &hares_input::DefaultsStore::empty(),
                2.0,
                10.0,
                10.0,
                hares_input::LutFilterPolicy::RelaxAndWarn,
            )
            .expect("the envelope converts")
        };
        let window_film = |building: &hares_input::Building, emittance: f64| {
            let conversion = convert(building);
            let window_index = building
                .boundaries
                .iter()
                .position(|boundary| boundary.id == "win")
                .expect("window boundary exists");
            let local_wind = 2.0 * conversion.exterior_conditions[window_index].local_wind_factor;
            let (_, expected_r_ext_conv) = film_resistances(
                90.0,
                ZoneLabel::Conditioned,
                ZoneLabel::Outdoor,
                local_wind,
                10.0,
                10.0,
                SurfaceRoughness::VerySmooth,
            );
            let expected = 1.0
                / (1.0 / expected_r_ext_conv
                    + linearised_h_rad(emittance, 10.0 + CELSIUS_TO_KELVIN));
            (
                conversion.inputs[window_index].r_film_exterior_m2_k_w,
                expected,
            )
        };

        let default_building = envelope_conditions_building(1.0, 2.4384);
        let (default_actual, default_expected) = window_film(&default_building, EMISSIVITY_WINDOW);
        assert_eq!(
            default_actual.to_bits(),
            default_expected.to_bits(),
            "an unset Boundary emittance keeps the NFRC glass site film"
        );

        for (emittance, label) in [(0.6, "low-e"), (0.9, "high-e")] {
            let mut building = envelope_conditions_building(1.0, 2.4384);
            building
                .boundaries
                .iter_mut()
                .find(|boundary| boundary.id == "win")
                .expect("window boundary exists")
                .emittance = Some(emittance);
            let (actual, expected) = window_film(&building, emittance);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{label}: site baseline radiation uses the programmatically supplied Boundary emittance"
            );
            let moved_toward_declared = if emittance < EMISSIVITY_WINDOW {
                actual > default_actual
            } else {
                actual < default_actual
            };
            assert!(
                moved_toward_declared,
                "{label}: a programmatically supplied Boundary emittance must move the site baseline film"
            );
        }
    }

    fn second_conditioned_zone() -> Zone {
        let mut zone = conditioned_zone();
        zone.key = hares_types::ZoneKey::from("zone_b");
        zone
    }

    /// Ground-coupled slabs on distinct modelled indoor zones assemble one
    /// Kiva 2D domain per zone key, in deterministic boundary construction
    /// order, without collapsing the two zones onto one domain.
    #[test]
    fn distinct_modelled_zones_keep_separate_kiva_ground_domains() {
        let mut spec = concrete_slab_spec();
        spec.connected_space = Some("shared raw space".to_string());
        let mut slab_a = slab_boundary("slab-a", spec.clone());
        slab_a.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut slab_b = slab_boundary("slab-b", spec.clone());
        slab_b.interior = hares_types::ZoneRef::modelled("zone_b");
        let building = minimal_building(
            vec![conditioned_zone(), second_conditioned_zone()],
            vec![slab_a, slab_b],
        );
        let store = load_defaults_store();
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("two-zone slab building converts");
        assert_eq!(
            conversion.ground_domains.len(),
            2,
            "distinct zone keys must keep distinct Kiva ground domains"
        );
        let domain_of = |input: &hares_envelope::BoundaryInput| match input.ground_driver {
            hares_envelope::GroundDriver::KivaInterface { domain, .. } => domain,
            other => panic!("slab must be Kiva-coupled, got {other:?}"),
        };
        assert_eq!(
            domain_of(&conversion.inputs[0]),
            0,
            "first boundary's zone owns the first domain"
        );
        assert_eq!(
            domain_of(&conversion.inputs[1]),
            1,
            "second boundary's zone owns the second domain"
        );

        // The same two slabs in one modelled zone share one domain.
        let mut same_zone_b = slab_boundary("slab-c", spec.clone());
        same_zone_b.interior = hares_types::ZoneRef::modelled("conditioned");
        let mut same_zone_a = slab_boundary("slab-d", spec);
        same_zone_a.interior = hares_types::ZoneRef::modelled("conditioned");
        let single = minimal_building(vec![conditioned_zone()], vec![same_zone_a, same_zone_b]);
        let conversion = convert_building_boundaries(
            &single,
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("single-zone slab building converts");
        assert_eq!(
            conversion.ground_domains.len(),
            1,
            "slabs of one modelled zone keep one ground domain"
        );
        assert_eq!(domain_of(&conversion.inputs[0]), 0);
        assert_eq!(domain_of(&conversion.inputs[1]), 0);
    }

    /// Ground-coupled foundation walls on distinct modelled indoor zones also
    /// keep one Kiva domain per zone key.
    #[test]
    fn distinct_modelled_zones_keep_separate_kiva_wall_domains() {
        let mut wall_a = typed_ground_wall("wall-a", 2.0, 2.4384, 30.0);
        wall_a.interior = hares_types::ZoneRef::modelled("conditioned");
        wall_a
            .foundation_wall_spec
            .as_mut()
            .expect("typed wall")
            .connected_space = Some("shared raw space".to_string());
        let mut wall_b = typed_ground_wall("wall-b", 2.0, 2.4384, 30.0);
        wall_b.interior = hares_types::ZoneRef::modelled("zone_b");
        wall_b
            .foundation_wall_spec
            .as_mut()
            .expect("typed wall")
            .connected_space = Some("shared raw space".to_string());
        let building = minimal_building(
            vec![conditioned_zone(), second_conditioned_zone()],
            vec![wall_a, wall_b],
        );
        let store = load_defaults_store();
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("two-zone wall building converts");
        assert_eq!(
            conversion.ground_domains.len(),
            2,
            "distinct zone keys must keep distinct Kiva wall domains"
        );
    }

    fn indoor_partition_boundary(interior: &str, exterior: &str, tilt_deg: f64) -> Boundary {
        Boundary {
            id: "partition".to_string(),
            boundary_type: BoundaryType::Floor,
            area_m2: 20.0,
            azimuth_deg: Some(0.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled(interior),
            exterior: hares_types::ZoneRef::modelled(exterior),
            material_layers: vec![hares_input::hpxml::MaterialLayer {
                thickness_m: 0.1,
                conductivity_w_m_k: 0.5,
                density_kg_m3: 1000.0,
                specific_heat_j_kg_k: 800.0,
            }],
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
            floor_or_ceiling: Some(hares_input::hpxml::building::FloorOrCeiling::Floor),
            tilt_deg: Some(tilt_deg),
            framing_factor: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    /// Each face of an indoor-to-indoor partition resolves the interior
    /// still-air film for its own orientation: the zone A face at the declared
    /// tilt and the zone B face at the flipped tilt, so swapping the zones
    /// swaps the two films without changing the physics.
    #[test]
    fn indoor_interzone_partition_resolves_each_face_film_from_its_own_orientation() {
        let store = load_defaults_store();
        let building = minimal_building(
            vec![conditioned_zone(), second_conditioned_zone()],
            vec![indoor_partition_boundary("conditioned", "zone_b", 180.0)],
        );
        let conversion = convert_building_boundaries(
            &building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the partition converts");
        let input = &conversion.inputs[0];
        let face_a = 1.0 / hares_physics::film_coefficients::ashrae_simple_interior_h_conv(180.0);
        let face_b = 1.0 / hares_physics::film_coefficients::ashrae_simple_interior_h_conv(0.0);
        assert!((input.r_film_interior_m2_k_w - face_a).abs() < 1e-12);
        assert!((input.r_film_exterior_m2_k_w - face_b).abs() < 1e-12);

        let swapped_building = minimal_building(
            vec![conditioned_zone(), second_conditioned_zone()],
            vec![indoor_partition_boundary("zone_b", "conditioned", 0.0)],
        );
        let swapped = convert_building_boundaries(
            &swapped_building,
            2,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the swapped partition converts");
        let swapped_input = &swapped.inputs[0];
        assert_eq!(
            swapped_input.r_film_interior_m2_k_w,
            input.r_film_exterior_m2_k_w
        );
        assert_eq!(
            swapped_input.r_film_exterior_m2_k_w,
            input.r_film_interior_m2_k_w
        );
    }

    #[test]
    fn linked_conductive_door_scales_its_conductive_area_by_open_fraction() {
        let store = load_defaults_store();
        let mut door = lut_wall("door", Some("Door"));
        door.boundary_type = BoundaryType::Door;
        door.area_m2 = 2.0;
        door.conductive_door_link = Some(hares_input::hpxml::ConductiveDoorLink::Constant {
            open_fraction: 0.25,
        });
        let conversion = convert_single(door, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
            .expect("the linked door converts");
        assert!((conversion.inputs[0].area_m2 - 1.5).abs() < 1e-12);

        let mut open_door = lut_wall("open-door", Some("Door"));
        open_door.boundary_type = BoundaryType::Door;
        open_door.area_m2 = 2.0;
        open_door.conductive_door_link =
            Some(hares_input::hpxml::ConductiveDoorLink::Constant { open_fraction: 1.0 });
        let conversion = convert_single(
            open_door,
            &store,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("fully open door converts with zero conductive area");
        assert_eq!(conversion.inputs[0].area_m2, 0.0);
    }

    #[test]
    fn scheduled_linked_conductive_door_fails_closed_at_construction() {
        let store = load_defaults_store();
        let mut door = lut_wall("door", Some("Door"));
        door.boundary_type = BoundaryType::Door;
        door.conductive_door_link = Some(hares_input::hpxml::ConductiveDoorLink::Scheduled);
        let err = convert_building_boundaries(
            &minimal_building(vec![conditioned_zone()], vec![door]),
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect_err("a scheduled linked conductive door must fail closed");
        let message = err.to_string();
        assert!(message.contains("door"), "{message}");
        assert!(message.contains("scheduled"), "{message}");
    }

    #[test]
    fn conductive_door_link_on_a_non_door_boundary_fails_closed() {
        let store = load_defaults_store();
        let mut wall = lut_wall("wall", Some("Exterior Wall"));
        wall.conductive_door_link =
            Some(hares_input::hpxml::ConductiveDoorLink::Constant { open_fraction: 0.5 });
        let err = convert_single(wall, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
            .expect_err("a conductive door link on a wall must fail closed");
        assert!(err.to_string().contains("Door boundary"), "{err}");
    }
}
