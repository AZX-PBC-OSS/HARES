//! Boundary-to-envelope conversion and envelope construction-table (LUT)
//! resolution with typed provenance and structured warnings.

use hares_envelope::longwave_radiation::{
    EMISSIVITY_DEFAULT, EMISSIVITY_RADIANT_BARRIER, EMISSIVITY_WINDOW,
};
use hares_envelope::{BoundaryInput, ExteriorTarget, LayerInput};
use hares_input::{
    Building, DefaultsStore, EnvelopeLookup, EnvelopeLookupError, EnvelopeLutProvenance,
    FilterOutcome, LutFilterPolicy, RowSelection,
};
use hares_physics::ground::{
    ISO13370_CONCRETE_CONDUCTIVITY_W_M_K, ISO13370_DEFAULT_WALL_THICKNESS_M, SlabEdgeInsulation,
    SlabGroundInput, SlabGroundThermal, iso13370_slab_ground,
};
use hares_types::{HaresError, Warning};

use super::Result;
use super::conversions::{
    boundary_outside_roughness, derive_partition_finish_layers, find_zone_idx, resolve_exterior,
    zone_type_to_label,
};

const DEFAULT_R_M2_K_W: f64 = hares_envelope::boundary_rc::DEFAULT_R_M2_K_W;

/// The result of converting a building's boundaries: the envelope-crate
/// inputs, the LUT row provenance index-aligned with them, and the
/// structured envelope warnings the conversion raised.
#[derive(Debug)]
pub struct BoundaryConversion {
    /// The envelope-crate boundary inputs, one per `building.boundaries` entry.
    pub inputs: Vec<BoundaryInput>,
    /// The selected envelope LUT row's provenance per boundary, `None` when
    /// the boundary selected no LUT row (fenestration, slab, explicit
    /// material layers, an absent LUT, or a relaxed unknown/unresolved
    /// boundary-name fallback). Relaxed filter misses, ambiguity, and
    /// high-R minimal fallbacks still select a row and carry populated
    /// provenance.
    pub lut_provenance: Vec<Option<EnvelopeLutProvenance>>,
    /// The structured `envelope` warnings the conversion raised.
    pub warnings: Vec<Warning>,
}

/// Convert building boundaries to envelope-crate `BoundaryInput`, resolving
/// each through the envelope LUT under the legacy relaxed policy.
///
/// This is the compatibility wrapper for callers that do not need the LUT
/// provenance or the structured warnings; production assembly calls
/// [`convert_building_boundaries`] with the policy the run's
/// `strict_envelope_lut` selects.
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
    use hares_input::hpxml::{BoundaryType, ZoneType};
    use hares_physics::film_coefficients::film_resistances;
    use hares_physics::solar::window_u_factor_decomposition;

    let envelope_lut = defaults.envelope_lut();

    let mut inputs = Vec::with_capacity(building.boundaries.len());
    let mut lut_provenance = Vec::with_capacity(building.boundaries.len());
    let mut warnings = Vec::new();

    for bd in &building.boundaries {
        let interior_zone_idx =
            find_zone_idx(building, Some(&bd.id), bd.interior_zone.as_ref(), n_zones)?;
        let exterior = resolve_exterior(building, bd, n_zones)?;

        // Film resistances first -- needed to strip from assembly R-value.
        let tilt_deg = bd.tilt_deg.unwrap_or(90.0);
        let interior_label = zone_type_to_label(&bd.id, bd.interior_zone.as_ref())?;
        let exterior_label = zone_type_to_label(&bd.id, bd.exterior_zone.as_ref())?;
        let (r_film_int, r_film_ext) = film_resistances(
            tilt_deg,
            interior_label,
            exterior_label,
            avg_wind_m_s,
            avg_ground_c,
            avg_ambient_c,
            boundary_outside_roughness(bd, exterior_label)?.0,
        );

        // fallback_r is material-only R (no film). HPXML AssemblyEffectiveRValue
        // includes film per spec, so subtract computed film R to get material-only.
        // NominalRValue layers are already material-only. Film R is added back in
        // boundary_rc.rs for all three construction paths.
        //
        // The declared assembly R is the opaque-R precedence's winner
        // (the numeric-fixes ledger's opaque-R precedence entry): on the
        // LUT path it sets the
        // matched row's layer resistances below, and here it feeds the
        // single-resistor fallback. Its old `.max(1e-6)` clamp is gone:
        // a declared R that leaves no material resistance is the
        // film-sum error checked on the LUT path, not a silent near-zero.
        let material_r = match bd.assembly_r_value_m2_k_w {
            Some(r) => Some(r - r_film_int - r_film_ext),
            None => {
                let sum: f64 = bd.r_value_layers_m2_k_w.iter().sum();
                if sum > 0.0 { Some(sum) } else { None }
            }
        };

        // The envelope's own view of the material layers, mapped once so
        // the RC planner and this module's fallback decision read the same
        // usable-layer predicate: the fallback log and observe-mode count
        // must fire exactly when the assembly takes the default.
        let material_layers: Vec<LayerInput> = bd
            .material_layers
            .iter()
            .map(|l| LayerInput {
                thickness_m: l.thickness_m,
                conductivity_w_m_k: l.conductivity_w_m_k,
                density_kg_m3: l.density_kg_m3,
                specific_heat_j_kg_k: l.specific_heat_j_kg_k,
                area_m2: l.area_m2,
            })
            .collect();

        // A boundary whose material layers carry a usable resistance
        // derives its resistance from them, so the 2.5 m²·K/W default is
        // never selected and neither the fallback log nor the observe-mode
        // count applies. A boundary with no usable R data at all (no
        // declared assembly R, no nominal layers, no usable layer) takes
        // the default. The decision itself waits until the slab, LUT, and
        // fenestration resolutions below have had their chance to supply
        // the boundary's resistance.
        let has_valid_material_layers = material_layers.iter().any(LayerInput::is_usable);

        let fallback_r = material_r.unwrap_or(DEFAULT_R_M2_K_W).max(1e-6);

        // ISO 13370:2017 reduced annual-harmonic ground model for slab
        // boundaries. Replaces the unconditional slab-on-grade F-factor
        // perimeter method, which over-coupled buried basement and crawlspace
        // slabs to a shallow ground temperature and stole the StarMesh
        // combined film from every slab. The slab's zone-to-ground resistance
        // and equivalent Kusuda depth are computed once here; the equivalent
        // depth drives the existing per-depth ground node through
        // `foundation_depth_m`.
        let mut slab_ground_depth_m: Option<f64> = None;
        let mut reported_r_total_m2_k_w: Option<f64> = None;
        let (precomputed_rc, precomputed_lut, precomputed_warnings) = if bd.boundary_type
            == BoundaryType::Slab
        {
            let (ground_input, thermal) = resolve_slab_ground(building, bd)
                .map_err(|err| HaresError::Dwelling(format!("slab boundary '{}': {err}", bd.id)))?;
            slab_ground_depth_m = Some(thermal.effective_ground_depth_m);
            reported_r_total_m2_k_w = Some(thermal.r_total_m2_k_w);
            let layers = slab_ground_layers(&ground_input, &thermal);

            tracing::trace!(
                slab_id = %bd.id,
                area_m2 = bd.area_m2,
                exposed_perimeter_m = ground_input.exposed_perimeter_m,
                burial_depth_m = ground_input.burial_depth_m,
                u_eff_w_m2_k = thermal.u_eff_w_m2_k,
                h_ss_w_per_k = thermal.h_ss_w_per_k,
                h_pe_w_per_k = thermal.h_pe_w_per_k,
                r_fictitious_m2_k_w = thermal.r_fictitious_m2_k_w,
                r_floor_m2_k_w = thermal.r_floor_m2_k_w,
                r_total_m2_k_w = thermal.r_total_m2_k_w,
                effective_ground_depth_m = thermal.effective_ground_depth_m,
                "slab ISO 13370 reduced annual-harmonic ground model"
            );

            (layers, None, Vec::new())
        } else if !bd.material_layers.is_empty() {
            // Skip LUT when the boundary has explicit material layers (BESTEST
            // synthetic configs define their own layer stack).
            (Vec::new(), None, Vec::new())
        } else if matches!(
            bd.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        ) {
            // Fenestration bypasses the construction table above name
            // resolution: its resistance comes from the Window struct's
            // U-factor decomposition below, so no LUT lookup (nor name
            // resolution) runs for a window or skylight.
            (Vec::new(), None, Vec::new())
        } else {
            // The opaque-R precedence (the numeric-fixes ledger's
            // opaque-R precedence entry): the row selection is unchanged - by the
            // construction and finish filters, then the row whose
            // assembly R plus the convention films is nearest the
            // declared R - and a declared `AssemblyEffectiveRValue`
            // then sets the matched row's resistance: every layer
            // resistance of the row is multiplied by
            // `k = (declared R - convention films) / sum(row layer
            // resistances)`, so the layers plus the convention films
            // equal the declared R in the convention the declaration
            // and the row selection speak. The row's layer
            // capacitances are kept (they are mass, not resistance).
            // The convention films are the LUT's row-selection films,
            // not the weather's convection-only films: the declared
            // assembly R includes the standard films per HPXML, and
            // HARES's convection-only film sums (the radiative part
            // rides the LWR network) exceed legitimate declared
            // assembly R values - the corpus's low-R roofs and
            // floors among them - so the network's films cannot be
            // the scaling's or the error's measure.
            //
            // A same-zone (adiabatic) opaque surface must resolve a
            // construction; a silent empty layer stack would drop its
            // thermal mass without a trace. Fenestration has already
            // taken its own U-factor path above.
            let is_same_zone = bd.interior_zone.is_some() && bd.interior_zone == bd.exterior_zone;
            match envelope_lut {
                Some(lut) => {
                    let boundary_name = bd.lut_boundary_name.clone().or_else(|| {
                        lut.resolve_name(
                            &bd.boundary_type,
                            bd.interior_zone.as_ref(),
                            bd.exterior_zone.as_ref(),
                            bd.floor_or_ceiling,
                        )
                        .map(str::to_string)
                    });
                    resolve_boundary_lut_layers(
                        &bd.id,
                        boundary_name.as_deref(),
                        bd,
                        lut,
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
        };

        // Window / Skylight U-factor decomposition: EnergyPlus Simple Window
        // Model Step 1. Overrides fallback_r and film resistances for
        // fenestration boundaries.
        let is_fenestration = matches!(
            bd.boundary_type,
            BoundaryType::Window | BoundaryType::Skylight
        );
        let (fallback_r, r_film_int, r_film_ext) = if is_fenestration {
            let u_factor = building
                .windows
                .iter()
                .chain(building.skylights.iter())
                .find(|w| w.id == bd.id)
                .and_then(|w| w.u_factor_w_m2_k);
            if let Some(u) = u_factor.filter(|&u| u > 0.0) {
                let (r_glass, r_int, r_ext) = window_u_factor_decomposition(u)?;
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
        // Ground is a fixed-temperature node: no convective exterior film
        // applies. The ISO 13370 slab model's fictitious soil resistance
        // captures the entire slab-to-ground pathway; adding an exterior film
        // would over-resist it.
        let r_film_ext = if bd.boundary_type == BoundaryType::Slab {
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
        } else if bd.has_radiant_barrier && bd.interior_zone.as_ref() == Some(&ZoneType::Attic) {
            EMISSIVITY_RADIANT_BARRIER
        } else {
            bd.emittance.unwrap_or(EMISSIVITY_DEFAULT)
        };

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
        // decomposition, a slab its ISO 13370 ground layers, and a LUT match
        // its row's layers. Only a positive-area, non-same-zone boundary has a
        // lumped fallback branch; assembly skips zero-area boundaries and
        // rejects an unusable same-zone stack. Deciding after all three,
        // and after the fail-closed guards above, keeps the warning and the
        // observe-mode count off boundaries that never use the default.
        let same_zone = matches!(
            exterior,
            ExteriorTarget::Zone(zone_idx) if zone_idx == interior_zone_idx
        );
        let uses_default_r = bd.area_m2 > 0.0
            && !same_zone
            && !is_fenestration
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

        let input = BoundaryInput {
            area_m2: bd.area_m2,
            interior_zone_idx,
            exterior,
            material_layers,
            precomputed_rc,
            fallback_r_m2_k_w: fallback_r,
            r_film_interior_m2_k_w: r_film_int,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: bd.framing_factor,
            interior_emissivity,
            foundation_depth_m: slab_ground_depth_m.or(bd.foundation_depth_m).unwrap_or(0.0),
            reported_r_total_m2_k_w,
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
    })
}

/// Default concrete slab thickness `[m]` for a programmatic slab boundary
/// that declares no `SlabThermalSpec`: 4 in., the OpenStudio-HPXML default.
const DEFAULT_SLAB_THICKNESS_M: f64 = 0.1016;

/// Resolve one slab boundary's pure-SI [`SlabGroundInput`] and its ISO
/// thermal result from the parsed [`SlabThermalSpec`](hares_input::hpxml::SlabThermalSpec),
/// or, for a programmatic/synthetic slab that carries none, from the
/// boundary's flat fields with the OpenStudio-HPXML defaults.
fn resolve_slab_ground(
    building: &Building,
    bd: &hares_input::hpxml::Boundary,
) -> std::result::Result<(SlabGroundInput, SlabGroundThermal), hares_physics::ground::SlabGroundError>
{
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
            slab_thickness_m: DEFAULT_SLAB_THICKNESS_M,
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
    Ok((input, thermal))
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

/// The exterior-to-interior precomputed RC layers for a slab's ISO 13370
/// ground model.
///
/// The fictitious soil resistance is massless outside the concrete, so the
/// annual soil harmonic the equivalent Kusuda depth already carries is never
/// double-counted as an active capacitor. A concrete slab yields one
/// capacitor (`R_concrete`, `C = rho * cp * thickness`); a dirt crawlspace
/// floor (`slab_thickness_m == 0`) yields none. The carpet and whole-slab
/// insulation resistance rides a massless interior layer.
fn slab_ground_layers(
    input: &SlabGroundInput,
    thermal: &SlabGroundThermal,
) -> Vec<hares_envelope::PrecomputedRCLayer> {
    let r_concrete = if input.slab_thickness_m > 0.0 {
        input.slab_thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K
    } else {
        0.0
    };
    let mut layers = Vec::with_capacity(3);
    layers.push(hares_envelope::PrecomputedRCLayer {
        resistance_m2_k_w: thermal.r_fictitious_m2_k_w,
        capacitance_kj_m2_k: 0.0,
    });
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
    let r_interior = thermal.r_floor_m2_k_w - r_concrete;
    if r_interior > 0.0 {
        layers.push(hares_envelope::PrecomputedRCLayer {
            resistance_m2_k_w: r_interior,
            capacitance_kj_m2_k: 0.0,
        });
    }
    layers
}

/// Resolve one opaque boundary's precomputed RC layers from the envelope
/// LUT under `policy`, returning the layers, the selected row's provenance,
/// and the structured warnings a relaxed lookup raised.
///
/// `boundary_name` is the construction name the boundary carries or
/// resolves; `None` is an unresolved name (the caller's `resolve_name`
/// found no construction). A missing material stack and a non-finite
/// declared R-value fail closed in both policies; every other lookup
/// failure fails closed only under [`LutFilterPolicy::FailClosed`], and
/// under [`LutFilterPolicy::RelaxAndWarn`] keeps the legacy fallback and
/// reports a structured warning. A same-zone surface never falls back to an
/// empty layer stack.
fn resolve_boundary_lut_layers(
    boundary_id: &str,
    boundary_name: Option<&str>,
    bd: &hares_input::hpxml::Boundary,
    lut: &EnvelopeLookup,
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
    // Validate before name-miss fallbacks: an unknown or unresolved name must
    // not turn a non-finite declaration into a relaxed fallback resistance.
    if let Some(value) = r_value.filter(|value| !value.is_finite()) {
        let err = EnvelopeLookupError::InvalidRValue {
            boundary_name: boundary_name.unwrap_or("<unresolved>").to_string(),
            value,
        };
        return Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}': {err}"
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

    // A declared R at or below the convention film sum leaves no material
    // resistance: a construction error naming the boundary, the declared R
    // and the film sum, where the old clamp scaled the LUT layers to almost
    // no resistance without a word.
    if let Some(declared) = bd.assembly_r_value_m2_k_w {
        let films = lut.convention_films(boundary_name);
        if declared <= films {
            return Err(HaresError::Dwelling(format!(
                "boundary '{boundary_id}': the declared assembly R-value {declared} m²·K/W \
                 is at or below the film resistance sum {films} m²·K/W, so the films alone \
                 leave no material resistance for the construction"
            )));
        }
    }
    match lut.lookup_with_policy(
        boundary_name,
        bd.construction_type.as_deref(),
        bd.finish_type.as_deref(),
        bd.insulation_details.as_deref(),
        r_value,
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
                let films = lut.convention_films(boundary_name);
                let row_sum: f64 = layers.iter().map(|l| l.resistance_m2_k_w).sum();
                if row_sum > 0.0 {
                    let k = (declared - films) / row_sum;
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
             construction name resolves for boundary type {:?} with interior zone {:?} and \
             exterior zone {:?}",
            bd.boundary_type, bd.interior_zone, bd.exterior_zone
        ),
    )
}

#[cfg(test)]
mod tests {
    use hares_input::RowSelection;
    use hares_input::hpxml::{Boundary, BoundaryType, Zone, ZoneType};
    use hares_types::HaresError;

    use super::super::conversions::tests::{load_defaults_store, minimal_building};
    use super::{BoundaryConversion, DEFAULT_R_M2_K_W, Result, convert_building_boundaries};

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
            zone_type: ZoneType::Conditioned,
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
        }
    }

    /// An exterior opaque wall whose construction name is `lut_name` (or, when
    /// `None`, resolved through the table's name map).
    fn lut_wall(id: &str, lut_name: Option<&str>) -> Boundary {
        Boundary {
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior_zone: Some(ZoneType::Conditioned),
            exterior_zone: Some(ZoneType::Outdoor),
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
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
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
        // The declared film-inclusive R scales the selected row's layers.
        assert_eq!(layers[0].resistance_m2_k_w, 1.8415);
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
        assert_eq!(layers[0].resistance_m2_k_w, 19.8415);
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
        boundary.exterior_zone = Some(ZoneType::Ground);
        let conversion =
            convert_single(boundary, &store, hares_input::LutFilterPolicy::RelaxAndWarn)
                .expect("the relaxed policy falls back");
        assert_eq!(conversion.warnings.len(), 1, "{:?}", conversion.warnings);
        assert_envelope_warning(
            &conversion.warnings[0],
            "envelope_lut.unresolved_boundary_name",
        );
        for needle in ["'unresolved-1'", "custom", "Conditioned", "Ground"] {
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
        boundary.exterior_zone = Some(ZoneType::Conditioned);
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
        unresolved.exterior_zone = Some(ZoneType::Ground);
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
        unresolved_boundary.exterior_zone = Some(ZoneType::Ground);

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
        let cases = [
            (
                "tests/fixtures/hpxml/ochre_samples/base.xml",
                "FoundationWall1",
                "R9",
            ),
            (
                "tests/fixtures/resstock/2025.1/bldg0176227/home.xml",
                "Roof1",
                "Flat",
            ),
        ];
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
        let mut slab = lut_wall("slab-1", None);
        slab.boundary_type = BoundaryType::Slab;
        slab.exterior_zone = Some(ZoneType::Ground);
        slab.area_m2 = 79.0;
        slab.perimeter_m = Some(36.0);
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(spec);
        minimal_building(vec![conditioned_zone()], vec![slab])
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

    /// A concrete slab assembles the ISO 13370 massless fictitious soil
    /// outside a single concrete capacitor, and a dirt crawlspace floor
    /// assembles no capacitor at all, with the equivalent Kusuda depth on the
    /// ground node and the ISO zone-to-ground resistance as the reported
    /// total.
    #[test]
    fn slab_iso13370_assembles_concrete_capacitance_and_massless_dirt() {
        use hares_input::hpxml::SlabThermalSpec;
        use hares_physics::ground::{SlabGroundInput, iso13370_slab_ground};

        let concrete_spec = concrete_slab_spec();

        // Concrete: the massless soil outside the concrete capacitor.
        let conversion = convert_slab(concrete_spec.clone()).expect("the concrete slab converts");
        let concrete = &conversion.inputs[0];
        assert_eq!(concrete.precomputed_rc.len(), 2, "massless soil + concrete");
        assert_eq!(concrete.precomputed_rc[0].capacitance_kj_m2_k, 0.0);
        assert!(concrete.precomputed_rc[1].capacitance_kj_m2_k > 0.0);
        assert_eq!(concrete.r_film_exterior_m2_k_w, 0.0);
        let expected = iso13370_slab_ground(&SlabGroundInput {
            area_m2: 79.0,
            exposed_perimeter_m: 36.0,
            burial_depth_m: 2.13,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            wall_thickness_m: 0.2032,
            slab_thickness_m: 0.1016,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            whole_slab_insulation_r_m2_k_w: 0.0,
            vertical_edge_insulation: None,
            horizontal_edge_insulation: None,
        })
        .expect("the concrete slab input is valid");
        assert_eq!(
            concrete.reported_r_total_m2_k_w,
            Some(expected.r_total_m2_k_w)
        );
        assert_eq!(
            concrete.foundation_depth_m,
            expected.effective_ground_depth_m
        );

        // Dirt: no capacitor at all.
        let dirt = SlabThermalSpec {
            thickness_m: 0.0,
            ..concrete_spec
        };
        let conversion = convert_slab(dirt).expect("the dirt slab converts");
        let dirt = &conversion.inputs[0];
        assert_eq!(dirt.precomputed_rc.len(), 1, "the massless soil alone");
        assert_eq!(dirt.precomputed_rc[0].capacitance_kj_m2_k, 0.0);
        assert!(dirt.reported_r_total_m2_k_w.is_some());
    }

    /// Valid thermal declarations reach the ISO kernel with their intended
    /// placement, rather than merely surviving parsing as unused fields.
    #[test]
    fn slab_thermal_spec_reaches_the_ground_kernel() {
        use hares_input::hpxml::SlabThermalSpec;
        use hares_physics::ground::{SlabEdgeInsulation, SlabGroundInput, iso13370_slab_ground};

        type Mutation = fn(&mut SlabThermalSpec, &mut SlabGroundInput);
        let cases: [(&str, Mutation); 6] = [
            ("vertical edge", |spec, input| {
                spec.perimeter_insulation_r_m2_k_w = 0.88;
                spec.perimeter_insulation_depth_m = 0.6096;
                input.vertical_edge_insulation = Some(SlabEdgeInsulation {
                    extent_m: 0.6096,
                    r_m2_k_w: 0.88,
                });
            }),
            ("partial under-slab", |spec, input| {
                spec.under_slab_insulation_r_m2_k_w = 0.88;
                spec.under_slab_insulation_width_m = 0.6096;
                input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                    extent_m: 0.6096,
                    r_m2_k_w: 0.88,
                });
            }),
            ("exterior horizontal", |spec, input| {
                spec.exterior_horizontal_insulation_r_m2_k_w = 1.32;
                spec.exterior_horizontal_insulation_width_m = 0.6096;
                input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                    extent_m: 0.6096,
                    r_m2_k_w: 1.32,
                });
            }),
            ("whole slab", |spec, input| {
                spec.under_slab_insulation_r_m2_k_w = 1.76;
                spec.under_slab_insulation_spans_entire_slab = true;
                input.whole_slab_insulation_r_m2_k_w = 1.76;
            }),
            ("whole slab plus exterior horizontal", |spec, input| {
                spec.under_slab_insulation_r_m2_k_w = 1.76;
                spec.under_slab_insulation_spans_entire_slab = true;
                spec.exterior_horizontal_insulation_r_m2_k_w = 1.32;
                spec.exterior_horizontal_insulation_width_m = 0.6096;
                input.whole_slab_insulation_r_m2_k_w = 1.76;
                input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                    extent_m: 0.6096,
                    r_m2_k_w: 1.32,
                });
            }),
            ("carpet", |spec, input| {
                spec.carpet_fraction = 0.65;
                spec.carpet_r_m2_k_w = 0.4;
                input.carpet_fraction = 0.65;
                input.carpet_r_m2_k_w = 0.4;
            }),
        ];

        for (name, mutate) in cases {
            let mut spec = concrete_slab_spec();
            let mut input = SlabGroundInput {
                area_m2: 79.0,
                exposed_perimeter_m: 36.0,
                burial_depth_m: 2.13,
                soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
                soil_diffusivity_m2_per_day:
                    hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
                wall_thickness_m: 0.2032,
                slab_thickness_m: 0.1016,
                carpet_fraction: 0.0,
                carpet_r_m2_k_w: 0.0,
                whole_slab_insulation_r_m2_k_w: 0.0,
                vertical_edge_insulation: None,
                horizontal_edge_insulation: None,
            };
            mutate(&mut spec, &mut input);
            let expected = iso13370_slab_ground(&input).expect("the case input is valid");
            let conversion = convert_slab(spec).unwrap_or_else(|err| panic!("{name}: {err}"));
            let actual = &conversion.inputs[0];

            assert_eq!(
                actual.reported_r_total_m2_k_w,
                Some(expected.r_total_m2_k_w),
                "{name}: reported ISO resistance"
            );
            assert_eq!(
                actual.foundation_depth_m, expected.effective_ground_depth_m,
                "{name}: equivalent ground depth"
            );
            let layer_sum: f64 = actual
                .precomputed_rc
                .iter()
                .map(|layer| layer.resistance_m2_k_w)
                .sum();
            assert!(
                (layer_sum - (expected.r_fictitious_m2_k_w + expected.r_floor_m2_k_w)).abs()
                    < 1e-12,
                "{name}: assembled layer resistance {layer_sum} does not match the ISO build-up"
            );
        }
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
}
