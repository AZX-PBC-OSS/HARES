//! Post-LUT envelope retrofit helpers.
//!
//! The live envelope conversion resolves each boundary through the material,
//! construction-table, Kiva slab, and fenestration paths and then applies the
//! run's envelope scales. These helpers apply a validated [`EnvelopePatch`] on
//! top of that already resolved representation: boundary targeting, massless
//! exterior R additions, wall and door resistance scaling, conditioned-slab
//! Kiva inputs, window thermal and optical targets, and the blower-door
//! infiltration switch. They are pure functions over the building and the
//! index-aligned [`BoundaryInput`] slice so the live pipeline can compose them
//! without mutating its solver assembly yet.
//!
//! Every helper is neutral-bypassed: a zero R addition, a unit wall
//! multiplier, or an all-neutral patch leaves the inputs bit-for-bit
//! untouched.

use hares_envelope::{
    BoundaryInput, ExteriorTarget, LayerInput, NaturalVentilationConfig, PrecomputedRCLayer,
    parallel_path_conductivity,
};
use hares_input::hpxml::{Boundary, BoundaryType, Building, Window, WindowHeight, ZoneType};
use hares_physics::ground::{
    ISO13370_R_SI_M2_K_W, SlabEdgeInsulation, SlabGroundError, SlabGroundInput,
    iso13370_slab_ground,
};
use hares_physics::solar::{OverhangGeometry, window_u_factor_decomposition};
use hares_types::{
    Conditioning, EnvelopePatch, HaresError, SpaceKind, WindowOverhangPatch, ZoneRef,
};

use crate::dwelling::envelope_lut::{
    kiva_slab_layers, resolve_slab_ground_input, standard_air_film_sum,
};
use crate::environment::VERTICAL_WINDOW_TILT_TOLERANCE_DEG;

/// The tilt of a vertical window [degrees].
const VERTICAL_WINDOW_TILT_DEG: f64 = 90.0;

// -- Boundary targeting ------------------------------------------------------
//
// The endpoint predicates below are the single place that translates zone
// adjacency into retrofit targets.

/// Whether a boundary's interior side is a conditioned modelled indoor zone.
fn interior_is_conditioned(building: &Building, boundary: &Boundary) -> bool {
    match &boundary.interior {
        ZoneRef::Modelled(key) => building.zone_by_key(key).is_some_and(|zone| {
            zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
        }),
        ZoneRef::Outdoor | ZoneRef::Ground | ZoneRef::Adiabatic | ZoneRef::Other(_) => false,
    }
}

/// Whether a boundary's exterior side is outdoor air.
fn exterior_is_outdoor(boundary: &Boundary) -> bool {
    matches!(boundary.exterior, ZoneRef::Outdoor)
}

/// Whether a boundary's exterior side is ground.
fn exterior_is_ground(boundary: &Boundary) -> bool {
    matches!(boundary.exterior, ZoneRef::Ground)
}

/// Whether a boundary's exterior side is an unconditioned or outdoor space
/// above grade: any exterior endpoint other than a conditioned modelled zone,
/// the adiabatic party pseudo-zone, or the ground.
fn exterior_is_above_grade_unconditioned(building: &Building, boundary: &Boundary) -> bool {
    match &boundary.exterior {
        ZoneRef::Outdoor | ZoneRef::Other(_) => true,
        ZoneRef::Modelled(key) => building
            .zone_by_key(key)
            .is_some_and(|zone| zone.conditioning != Conditioning::Conditioned),
        ZoneRef::Ground | ZoneRef::Adiabatic => false,
    }
}

/// Whether a boundary's exterior side is a modelled foundation or garage zone.
fn exterior_is_foundation_or_garage(building: &Building, boundary: &Boundary) -> bool {
    match &boundary.exterior {
        ZoneRef::Modelled(key) => building
            .zone_by_key(key)
            .is_some_and(|zone| matches!(zone.kind, SpaceKind::Foundation | SpaceKind::Garage)),
        ZoneRef::Outdoor | ZoneRef::Ground | ZoneRef::Adiabatic | ZoneRef::Other(_) => false,
    }
}

/// Whether the boundary is a vertical window aperture (within the same
/// tolerance the live overhang gate uses).
fn is_vertical(boundary: &Boundary) -> bool {
    let tilt = boundary.tilt_deg.unwrap_or(VERTICAL_WINDOW_TILT_DEG);
    (tilt - VERTICAL_WINDOW_TILT_DEG).abs() <= VERTICAL_WINDOW_TILT_TOLERANCE_DEG
}

/// Whether `boundary` receives `EnvelopePatch::attic_r_add_m2_k_w`: a
/// conditioned floor under an attic, or a conditioned roof facing outdoors.
/// Unconditioned attic and garage roof decks are excluded.
#[must_use]
pub fn targets_attic_r_add(building: &Building, boundary: &Boundary) -> bool {
    match boundary.boundary_type {
        BoundaryType::Floor => {
            interior_is_conditioned(building, boundary)
                && matches!(
                    &boundary.exterior,
                    ZoneRef::Modelled(key) if building
                        .zone_by_key(key)
                        .is_some_and(|zone| zone.kind == SpaceKind::Attic)
                )
        }
        BoundaryType::Roof => {
            interior_is_conditioned(building, boundary) && exterior_is_outdoor(boundary)
        }
        _ => false,
    }
}

/// Whether `boundary` receives `EnvelopePatch::floor_r_add_m2_k_w`: a
/// conditioned non-attic floor (over a foundation, garage, or outdoors,
/// including a manufactured-home belly floor) or a conditioned slab on grade.
/// Unconditioned crawlspace, basement, and garage slabs and their floors are
/// excluded.
#[must_use]
pub fn targets_floor_r_add(building: &Building, boundary: &Boundary) -> bool {
    match boundary.boundary_type {
        BoundaryType::Floor => {
            interior_is_conditioned(building, boundary)
                && (exterior_is_outdoor(boundary)
                    || exterior_is_foundation_or_garage(building, boundary))
        }
        BoundaryType::Slab => {
            interior_is_conditioned(building, boundary) && exterior_is_ground(boundary)
        }
        _ => false,
    }
}

/// Whether `boundary` receives `EnvelopePatch::wall_r_mult`: an above-grade
/// exterior wall or rim joist enclosing conditioned space. Foundation walls,
/// interior partitions, furniture, doors, windows, and skylights are
/// excluded.
#[must_use]
pub fn targets_wall_r_mult(building: &Building, boundary: &Boundary) -> bool {
    matches!(
        boundary.boundary_type,
        BoundaryType::Wall | BoundaryType::RimJoist
    ) && interior_is_conditioned(building, boundary)
        && exterior_is_above_grade_unconditioned(building, boundary)
}

/// Whether `boundary` receives the window thermal target: a vertical
/// `Window` on the conditioned envelope. `Skylight`s and non-vertical or
/// interior windows are excluded. Solar-only optical targets use the
/// `Outdoor`-only predicate below, matching the live solar projection path.
#[must_use]
pub fn targets_vertical_window(building: &Building, boundary: &Boundary) -> bool {
    boundary.boundary_type == BoundaryType::Window
        && interior_is_conditioned(building, boundary)
        && exterior_is_above_grade_unconditioned(building, boundary)
        && is_vertical(boundary)
}

/// Whether `boundary` receives solar-only window optical targets. The live
/// solver builds solar data and evaluates overhangs only for outdoor windows;
/// inter-zone fenestration still receives the thermal U-factor target.
fn targets_outdoor_vertical_window(building: &Building, boundary: &Boundary) -> bool {
    targets_vertical_window(building, boundary) && exterior_is_outdoor(boundary)
}

/// Whether `boundary` receives the door resistance target: an exterior `Door`
/// on the conditioned envelope.
#[must_use]
pub fn targets_door_retrofit(building: &Building, boundary: &Boundary) -> bool {
    boundary.boundary_type == BoundaryType::Door
        && interior_is_conditioned(building, boundary)
        && exterior_is_above_grade_unconditioned(building, boundary)
}

// -- Opaque resistance helpers -----------------------------------------------

/// The resistance path the RC assembler selects for one boundary input.
enum ResistancePath {
    Precomputed,
    Material,
    Fallback,
}

fn resistance_path(input: &BoundaryInput) -> ResistancePath {
    if !input.precomputed_rc.is_empty() {
        ResistancePath::Precomputed
    } else if input.material_layers.iter().any(LayerInput::is_usable) {
        ResistancePath::Material
    } else {
        ResistancePath::Fallback
    }
}

/// Add a massless exterior resistance of `r_add_m2_k_w` to `input`.
///
/// On the precomputed-RC path the addition is a leading
/// `PrecomputedRCLayer { resistance_m2_k_w: r_add, capacitance_kj_m2_k: 0.0 }`
/// that the precomputed assembler merges into the exterior-most resistor. On
/// the material-layer path the addition accumulates in the boundary's
/// `exterior_extra_r_m2_k_w` scalar, which the RC assembler folds outside the
/// resolved material chain including its fitted band-limited ladder, leaving
/// the physical material layers and framing correction untouched. A zero
/// addition is a bit-for-bit no-op.
///
/// # Errors
///
/// [`HaresError::Envelope`] when `r_add_m2_k_w` is negative or non-finite,
/// when the resulting resistance overflows, or when a material boundary is
/// same-zone or has a non-positive area.
pub fn prepend_opaque_r_add(
    input: &mut BoundaryInput,
    r_add_m2_k_w: f64,
) -> Result<(), HaresError> {
    if !r_add_m2_k_w.is_finite() || r_add_m2_k_w < 0.0 {
        return Err(HaresError::Envelope(format!(
            "opaque r_add_m2_k_w must be finite and >= 0.0, got {r_add_m2_k_w}"
        )));
    }
    if r_add_m2_k_w == 0.0 {
        return Ok(());
    }
    match resistance_path(input) {
        ResistancePath::Precomputed => {
            let current: f64 = input
                .precomputed_rc
                .iter()
                .map(|layer| layer.resistance_m2_k_w)
                .sum();
            let total = current + r_add_m2_k_w;
            if !total.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "opaque r_add_m2_k_w {r_add_m2_k_w} overflows the precomputed resistance \
                     {current}"
                )));
            }
            input.precomputed_rc.insert(
                0,
                PrecomputedRCLayer {
                    resistance_m2_k_w: r_add_m2_k_w,
                    capacitance_kj_m2_k: 0.0,
                },
            );
        }
        ResistancePath::Material => {
            if matches!(
                input.exterior,
                ExteriorTarget::Zone(zone_idx) if zone_idx == input.interior_zone_idx
            ) {
                return Err(HaresError::Envelope(format!(
                    "opaque r_add_m2_k_w {r_add_m2_k_w}: a same-zone material chain has no \
                     exterior-facing resistance to extend"
                )));
            }
            if !input.area_m2.is_finite() || input.area_m2 <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "opaque r_add_m2_k_w {r_add_m2_k_w}: material boundary area {} is not finite \
                     and positive",
                    input.area_m2
                )));
            }
            let existing = input.exterior_extra_r_m2_k_w;
            if !existing.is_finite() || existing < 0.0 {
                return Err(HaresError::Envelope(format!(
                    "exterior_extra_r_m2_k_w must be finite and >= 0.0, got {existing}"
                )));
            }
            let material_r: f64 = input
                .material_layers
                .iter()
                .filter(|layer| layer.is_usable())
                .map(|layer| {
                    layer.thickness_m
                        / parallel_path_conductivity(layer.conductivity_w_m_k, input.framing_factor)
                })
                .sum();
            let updated_extra = existing + r_add_m2_k_w;
            let total_r = material_r + updated_extra;
            if !updated_extra.is_finite() || !total_r.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "opaque r_add_m2_k_w {r_add_m2_k_w} overflows the material resistance \
                     {material_r}"
                )));
            }
            input.exterior_extra_r_m2_k_w = updated_extra;
        }
        ResistancePath::Fallback => {
            let total = input.fallback_r_m2_k_w + r_add_m2_k_w;
            if !total.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "opaque r_add_m2_k_w {r_add_m2_k_w} overflows the fallback resistance \
                     {}",
                    input.fallback_r_m2_k_w
                )));
            }
            input.fallback_r_m2_k_w = total;
        }
    }
    Ok(())
}

/// Scale `input`'s opaque material resistance by `wall_r_mult`, preserving
/// air films and thermal capacitances bit-for-bit. A unit multiplier is a
/// bit-for-bit no-op.
///
/// The precomputed-RC path scales each supplied layer resistance. The
/// material-layer path first folds any framing correction into each usable
/// layer's conductivity so the post-framing effective resistance scales
/// exactly for any multiplier, then clears `framing_factor` because it is
/// already applied. The fallback path scales the single lumped resistance.
///
/// # Errors
///
/// [`HaresError::Envelope`] when `wall_r_mult` is non-positive or non-finite,
/// or when scaling overflows or collapses a resistance to a non-positive
/// value.
pub fn apply_wall_r_mult(input: &mut BoundaryInput, wall_r_mult: f64) -> Result<(), HaresError> {
    if !wall_r_mult.is_finite() || wall_r_mult <= 0.0 {
        return Err(HaresError::Envelope(format!(
            "wall_r_mult must be finite and > 0.0, got {wall_r_mult}"
        )));
    }
    scale_boundary_material_resistance(input, wall_r_mult, "wall_r_mult")
}

fn scale_boundary_material_resistance(
    input: &mut BoundaryInput,
    factor: f64,
    context: &str,
) -> Result<(), HaresError> {
    if factor == 1.0 {
        return Ok(());
    }
    if !factor.is_finite() || factor <= 0.0 {
        return Err(HaresError::Envelope(format!(
            "{context} multiplier must be finite and > 0.0, got {factor}"
        )));
    }
    match resistance_path(input) {
        ResistancePath::Precomputed => {
            let mut scaled_total = 0.0;
            for layer in &input.precomputed_rc {
                let scaled = layer.resistance_m2_k_w * factor;
                if !scaled.is_finite() || scaled <= 0.0 {
                    return Err(HaresError::Envelope(format!(
                        "{context}: resistance {} scaled by {factor} became {scaled}",
                        layer.resistance_m2_k_w
                    )));
                }
                scaled_total += scaled;
                if !scaled_total.is_finite() {
                    return Err(HaresError::Envelope(format!(
                        "{context}: scaled resistance total became {scaled_total}"
                    )));
                }
            }
            for layer in &mut input.precomputed_rc {
                layer.resistance_m2_k_w *= factor;
            }
        }
        ResistancePath::Material => {
            let framing_factor = input.framing_factor;
            let existing_extra = input.exterior_extra_r_m2_k_w;
            if !existing_extra.is_finite() || existing_extra < 0.0 {
                return Err(HaresError::Envelope(format!(
                    "{context}: exterior_extra_r_m2_k_w must be finite and >= 0.0, got \
                     {existing_extra}"
                )));
            }
            let scaled_extra = existing_extra * factor;
            if !scaled_extra.is_finite() || (existing_extra > 0.0 && scaled_extra <= 0.0) {
                return Err(HaresError::Envelope(format!(
                    "{context}: exterior extra resistance {existing_extra} scaled by {factor} \
                     became {scaled_extra}"
                )));
            }
            let mut scaled_conductivities = Vec::with_capacity(input.material_layers.len());
            let mut scaled_total = scaled_extra;
            if !scaled_total.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "{context}: scaled resistance total became {scaled_total}"
                )));
            }
            for layer in &input.material_layers {
                if !layer.is_usable() {
                    scaled_conductivities.push(None);
                    continue;
                }
                let effective =
                    parallel_path_conductivity(layer.conductivity_w_m_k, framing_factor);
                let scaled = effective / factor;
                if !scaled.is_finite() || scaled <= 0.0 {
                    return Err(HaresError::Envelope(format!(
                        "{context}: layer conductivity {} scaled by {factor} became {scaled}",
                        layer.conductivity_w_m_k
                    )));
                }
                let scaled_resistance = layer.thickness_m / scaled;
                if !scaled_resistance.is_finite() || scaled_resistance <= 0.0 {
                    return Err(HaresError::Envelope(format!(
                        "{context}: layer resistance {} scaled by {factor} became \
                         {scaled_resistance}",
                        layer.thickness_m / effective
                    )));
                }
                scaled_total += scaled_resistance;
                if !scaled_total.is_finite() {
                    return Err(HaresError::Envelope(format!(
                        "{context}: scaled resistance total became {scaled_total}"
                    )));
                }
                scaled_conductivities.push(Some(scaled));
            }
            for (layer, scaled) in input.material_layers.iter_mut().zip(scaled_conductivities) {
                if let Some(conductivity) = scaled {
                    layer.conductivity_w_m_k = conductivity;
                }
            }
            input.exterior_extra_r_m2_k_w = scaled_extra;
            input.framing_factor = None;
        }
        ResistancePath::Fallback => {
            let scaled = input.fallback_r_m2_k_w * factor;
            if !scaled.is_finite() || scaled <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "{context}: fallback resistance {} scaled by {factor} became {scaled}",
                    input.fallback_r_m2_k_w
                )));
            }
            input.fallback_r_m2_k_w = scaled;
        }
    }
    Ok(())
}

/// The current post-framing material resistance of `input`, matching the RC
/// assembler's selected path.
fn current_material_resistance(input: &BoundaryInput) -> Result<f64, HaresError> {
    match resistance_path(input) {
        ResistancePath::Precomputed => {
            let total: f64 = input
                .precomputed_rc
                .iter()
                .map(|layer| layer.resistance_m2_k_w)
                .sum();
            if !total.is_finite() || total <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "precomputed resistance layers sum to {total} m2*K/W; a positive \
                     material resistance is required"
                )));
            }
            Ok(total)
        }
        ResistancePath::Material => {
            let extra = input.exterior_extra_r_m2_k_w;
            if !extra.is_finite() || extra < 0.0 {
                return Err(HaresError::Envelope(format!(
                    "exterior_extra_r_m2_k_w must be finite and >= 0.0, got {extra}"
                )));
            }
            let total: f64 = input
                .material_layers
                .iter()
                .filter(|layer| layer.is_usable())
                .map(|layer| {
                    layer.thickness_m
                        / parallel_path_conductivity(layer.conductivity_w_m_k, input.framing_factor)
                })
                .sum::<f64>()
                + extra;
            if !total.is_finite() || total <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "material layer resistances sum to {total} m2*K/W; a positive material \
                     resistance is required"
                )));
            }
            Ok(total)
        }
        ResistancePath::Fallback => {
            let total = input.fallback_r_m2_k_w;
            if !total.is_finite() || total <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "fallback material resistance is {total} m2*K/W; a positive material \
                     resistance is required"
                )));
            }
            Ok(total)
        }
    }
}

// -- Door target -------------------------------------------------------------

/// Resolve the door retrofit target to the material resistance above the door
/// air films, or `None` when `patch` sets no door target.
///
/// The film resistance is the boundary's OpenStudio-HPXML standard combined
/// rating film sum, the same owner live conversion strips from a declared
/// assembly R-value. Runtime boundary films are convection-only (roughly
/// `1 / 3.076` per face on an inter-zone surface), so subtracting them would
/// exceed the whole-assembly resistance of valid rated doors. The target
/// U-factor or R-value is the whole assembly resistance including films, so a
/// target at or below the film resistance fails closed rather than producing
/// a non-physical material resistance. This keeps low-R uninsulated metal
/// doors whose assembly resistance sits just above the films representable.
///
/// # Errors
///
/// [`HaresError::Envelope`] when both door representations are set, when a
/// target is non-positive or non-finite, or when the assembly target is at or
/// below the film resistance.
pub fn door_target_material_resistance(
    boundary: &Boundary,
    patch: &EnvelopePatch,
) -> Result<Option<f64>, HaresError> {
    let (assembly_r, field) = match (patch.door_u_w_m2_k, patch.door_r_m2_k_w) {
        (Some(_), Some(_)) => {
            return Err(HaresError::Envelope(format!(
                "door boundary '{}': door_u_w_m2_k and door_r_m2_k_w are mutually exclusive",
                boundary.id
            )));
        }
        (Some(u_factor), None) => {
            if !u_factor.is_finite() || u_factor <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "door boundary '{}': door_u_w_m2_k must be finite and > 0.0, got {u_factor}",
                    boundary.id
                )));
            }
            (1.0 / u_factor, "door_u_w_m2_k")
        }
        (None, Some(r_value)) => {
            if !r_value.is_finite() || r_value <= 0.0 {
                return Err(HaresError::Envelope(format!(
                    "door boundary '{}': door_r_m2_k_w must be finite and > 0.0, got {r_value}",
                    boundary.id
                )));
            }
            (r_value, "door_r_m2_k_w")
        }
        (None, None) => return Ok(None),
    };
    // A door boundary only reads the exterior adjacency from the standard
    // film key, so an outdoor exterior endpoint selects the outdoor adjacency
    // and every other endpoint (including a modelled garage or an adiabatic
    // party surface) uses the inter-zone convention.
    let exterior_zone_type = if exterior_is_outdoor(boundary) {
        ZoneType::Outdoor
    } else {
        ZoneType::Conditioned
    };
    let films = standard_air_film_sum(boundary, &exterior_zone_type);
    if !assembly_r.is_finite() || assembly_r <= films {
        return Err(HaresError::Envelope(format!(
            "door boundary '{}': {field} target assembly resistance {assembly_r} m2*K/W is \
             at or below the door film resistance {films} m2*K/W",
            boundary.id
        )));
    }
    let material_r = assembly_r - films;
    if !material_r.is_finite() || material_r <= 0.0 {
        return Err(HaresError::Envelope(format!(
            "door boundary '{}': {field} target leaves material resistance {material_r} \
             m2*K/W above the {films} m2*K/W door films",
            boundary.id
        )));
    }
    Ok(Some(material_r))
}

/// Apply the patch's door U-factor or R-value target to one door boundary
/// input, scaling its material resistance and preserving films and
/// capacitances. Returns whether a door target was applied.
///
/// # Errors
///
/// [`HaresError::Envelope`] from [`door_target_material_resistance`] or from
/// scaling the input's material resistance.
pub fn apply_door_retrofit(
    boundary: &Boundary,
    input: &mut BoundaryInput,
    patch: &EnvelopePatch,
) -> Result<bool, HaresError> {
    let Some(target_material_r) = door_target_material_resistance(boundary, patch)? else {
        return Ok(false);
    };
    let current = current_material_resistance(input)?;
    let factor = target_material_r / current;
    scale_boundary_material_resistance(
        input,
        factor,
        &format!("door target on boundary '{}'", boundary.id),
    )?;
    Ok(true)
}

// -- Conditioned slab Kiva retrofit ------------------------------------------

/// The updated Kiva slab inputs for one conditioned slab after a floor R
/// addition: the resolved ground input, its ISO 13370 floor resistance, the
/// Kiva exterior-to-interior RC layer stack, and the preserved edge-insulation
/// placements.
#[derive(Debug, Clone)]
pub struct ConditionedSlabRetrofit {
    /// The updated pure-SI slab ground input, with the floor R addition folded
    /// into its whole-slab insulation and every partial edge placement
    /// preserved.
    pub input: SlabGroundInput,
    /// The floor build-up resistance (concrete, carpet, and whole-slab
    /// insulation, excluding the interior film) the ISO kernel derives for
    /// `input` [m2*K/W].
    pub r_floor_m2_k_w: f64,
    /// The Kiva-compatible exterior-to-interior RC layers: a massless
    /// whole-slab insulation layer ahead of the concrete mass layer, then a
    /// massless carpet layer.
    pub layers: Vec<PrecomputedRCLayer>,
    /// The exterior horizontal edge-insulation placement carried from the
    /// slab spec, if any.
    pub exterior_horizontal_insulation: Option<SlabEdgeInsulation>,
    /// The partial under-slab horizontal edge-insulation placement carried
    /// from the slab spec, if any.
    pub under_slab_horizontal_insulation: Option<SlabEdgeInsulation>,
}

impl ConditionedSlabRetrofit {
    /// The indoor-air-to-floor-face resistance the Kiva ground-domain planner
    /// consumes: the ISO interior film plus [`Self::r_floor_m2_k_w`] [m2*K/W].
    #[must_use]
    pub fn floor_surface_resistance_m2_k_w(&self) -> f64 {
        ISO13370_R_SI_M2_K_W + self.r_floor_m2_k_w
    }
}

fn slab_ground_error(boundary: &Boundary, err: &SlabGroundError) -> HaresError {
    HaresError::Envelope(format!("slab boundary '{}': {err}", boundary.id))
}

/// Compute the Kiva-aligned retrofit for one conditioned slab, adding
/// `floor_r_add_m2_k_w` to the slab's whole-slab insulation while preserving
/// partial edge insulation and the spec's whole-slab span flag.
///
/// `current_precomputed_rc` is the slab boundary input's canonical Kiva layer
/// stack: the current accumulated whole-slab insulation is derived from its
/// leading massless insulation layers ahead of the exact concrete/carpet tail,
/// so sequential retrofits accumulate without duplicating state or mutating
/// the slab spec. Returns `Ok(None)` when the addition is zero, the boundary
/// is not a conditioned slab target, or the slab has zero area.
///
/// # Errors
///
/// [`HaresError::Envelope`] when the addition is negative or non-finite, when
/// a non-empty current layer stack does not match the base Kiva stack, or when
/// the updated slab input fails ISO 13370 validation.
pub fn retrofit_conditioned_slab(
    building: &Building,
    boundary: &Boundary,
    current_precomputed_rc: &[PrecomputedRCLayer],
    floor_r_add_m2_k_w: f64,
) -> Result<Option<ConditionedSlabRetrofit>, HaresError> {
    if !floor_r_add_m2_k_w.is_finite() || floor_r_add_m2_k_w < 0.0 {
        return Err(HaresError::Envelope(format!(
            "floor_r_add_m2_k_w must be finite and >= 0.0, got {floor_r_add_m2_k_w}"
        )));
    }
    if floor_r_add_m2_k_w == 0.0
        || boundary.boundary_type != BoundaryType::Slab
        || !targets_floor_r_add(building, boundary)
        || boundary.area_m2 <= 0.0
    {
        return Ok(None);
    }
    let base = resolve_slab_ground_input(building, boundary)
        .map_err(|err| slab_ground_error(boundary, &err))?;
    let base_whole = base.input.whole_slab_insulation_r_m2_k_w;
    let base_layers = kiva_slab_layers(&base.input);
    let expected_tail = kiva_slab_layers(&SlabGroundInput {
        whole_slab_insulation_r_m2_k_w: 0.0,
        ..base.input
    });
    let current_whole = if current_precomputed_rc.is_empty() {
        base_whole
    } else {
        let mismatch = || {
            HaresError::Envelope(format!(
                "slab boundary '{}': precomputed RC layers do not match the base Kiva slab \
                 stack for accumulating floor_r_add_m2_k_w",
                boundary.id
            ))
        };
        if current_precomputed_rc.len() < base_layers.len()
            || current_precomputed_rc.len() < expected_tail.len()
        {
            return Err(mismatch());
        }
        let tail_start = current_precomputed_rc.len() - expected_tail.len();
        for (actual, expected) in current_precomputed_rc[tail_start..]
            .iter()
            .zip(&expected_tail)
        {
            if actual.resistance_m2_k_w.to_bits() != expected.resistance_m2_k_w.to_bits()
                || actual.capacitance_kj_m2_k.to_bits() != expected.capacitance_kj_m2_k.to_bits()
            {
                return Err(mismatch());
            }
        }
        let mut whole = 0.0_f64;
        for layer in &current_precomputed_rc[..tail_start] {
            if !layer.resistance_m2_k_w.is_finite()
                || layer.resistance_m2_k_w <= 0.0
                || layer.capacitance_kj_m2_k.to_bits() != 0.0f64.to_bits()
            {
                return Err(mismatch());
            }
            whole += layer.resistance_m2_k_w;
            if !whole.is_finite() {
                return Err(mismatch());
            }
        }
        if whole < base_whole {
            return Err(mismatch());
        }
        whole
    };
    let updated_whole = current_whole + floor_r_add_m2_k_w;
    if !updated_whole.is_finite() || updated_whole < 0.0 {
        return Err(HaresError::Envelope(format!(
            "slab boundary '{}': floor_r_add_m2_k_w {floor_r_add_m2_k_w} overflows the current \
             whole-slab insulation {current_whole}",
            boundary.id
        )));
    }
    let mut input = base.input;
    input.whole_slab_insulation_r_m2_k_w = updated_whole;
    let thermal = iso13370_slab_ground(&input).map_err(|err| slab_ground_error(boundary, &err))?;
    let layers = kiva_slab_layers(&input);
    Ok(Some(ConditionedSlabRetrofit {
        input,
        r_floor_m2_k_w: thermal.r_floor_m2_k_w,
        layers,
        exterior_horizontal_insulation: base.exterior_horizontal_insulation,
        under_slab_horizontal_insulation: base.under_slab_horizontal_insulation,
    }))
}

// -- Window thermal and optical targets --------------------------------------

/// Apply a window U-factor target to one fenestration boundary input and its
/// window record.
///
/// Delegates to [`window_u_factor_decomposition`] and carries the decomposition
/// into the post-LUT fenestration thermal representation: `fallback_r_m2_k_w`
/// becomes the glass resistance, `r_film_interior_m2_k_w` the Step-1 interior
/// film, and the exterior film stays the site's combined outdoor film for an
/// outdoor window or takes the Step-1 exterior film for a non-outdoor window.
/// The window record's `u_factor_w_m2_k` becomes the target U-factor.
///
/// # Preconditions
///
/// `input` must be on the single-resistor fallback path: `fallback_r_m2_k_w`
/// is used only when `precomputed_rc` and `material_layers` are both absent.
/// Solver assembly gives precomputed or material layers precedence, so on an
/// input that carries them this helper updates the fallback value and window
/// record without changing the assembled resistance.
///
/// # Errors
///
/// [`HaresError::Envelope`] when the boundary is not a `Window` (skylights
/// and opaque boundaries are rejected), or [`HaresError::Physics`] from the
/// U-factor decomposition (including a U-factor above the Step-1 ceiling).
pub fn apply_window_u_factor(
    boundary: &Boundary,
    input: &mut BoundaryInput,
    window: &mut Window,
    u_factor_w_m2_k: f64,
) -> Result<(), HaresError> {
    if boundary.boundary_type != BoundaryType::Window {
        return Err(HaresError::Envelope(format!(
            "window U-factor retrofit targets Window boundaries only; boundary '{}' is {:?}",
            boundary.id, boundary.boundary_type
        )));
    }
    let (r_glass, r_int, r_ext) = window_u_factor_decomposition(u_factor_w_m2_k)?;
    input.fallback_r_m2_k_w = r_glass;
    input.r_film_interior_m2_k_w = r_int;
    if !exterior_is_outdoor(boundary) {
        input.r_film_exterior_m2_k_w = r_ext;
    }
    window.u_factor_w_m2_k = Some(u_factor_w_m2_k);
    Ok(())
}

/// The prospective overhang mutation for one window.
enum PreparedOverhang {
    Unchanged,
    Clear {
        height_override: Option<f64>,
    },
    Install {
        geometry: OverhangGeometry,
        height_override: Option<f64>,
    },
}

fn prepare_overhang(
    window: &Window,
    overhang: Option<WindowOverhangPatch>,
) -> Result<PreparedOverhang, HaresError> {
    let Some(overhang) = overhang else {
        return Ok(PreparedOverhang::Unchanged);
    };
    overhang.validate()?;
    if overhang.depth_m == 0.0 {
        // A zero-depth target clears the geometric overhang while preserving
        // any aperture-height override carried through composition.
        return Ok(PreparedOverhang::Clear {
            height_override: overhang.height_m,
        });
    }
    let height = match overhang.height_m {
        Some(height) => height,
        None => window.height.map_or(
            NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M,
            WindowHeight::metres,
        ),
    };
    let geometry = OverhangGeometry::new(overhang.depth_m, overhang.top_offset_m, height)
        .ok_or_else(|| {
            HaresError::Envelope(format!(
                "window '{}': overhang depth {} m, top offset {} m, and height {} m do not \
                 form a valid overhang geometry",
                window.id, overhang.depth_m, overhang.top_offset_m, height
            ))
        })?;
    Ok(PreparedOverhang::Install {
        geometry,
        height_override: overhang.height_m,
    })
}

/// Apply the patch's window SHGC, seasonal exterior shading, and overhang
/// targets to one window record.
///
/// An overhang target with positive depth installs or replaces the geometric
/// overhang, deriving its height from the window's existing aperture height
/// (or the OpenStudio-HPXML default when none is declared) unless the target
/// supplies `height_m`, in which case the window's height is overridden to
/// that value. A zero-depth target clears the overhang, preserves the
/// aperture height, and re-establishes any composed `height_m` override as a
/// configured aperture height. All targets are validated and the overhang
/// geometry is built before the window is mutated.
///
/// # Errors
///
/// [`HaresError::Envelope`] when a supplied SHGC, shading transmittance, or
/// overhang field is out of domain, or when the overhang dimensions do not
/// form a representable geometry.
pub fn apply_window_optical_patch(
    window: &mut Window,
    patch: &EnvelopePatch,
) -> Result<(), HaresError> {
    if let Some(shgc) = patch.window_shgc
        && (!shgc.is_finite() || shgc <= 0.0 || shgc > 1.0)
    {
        return Err(HaresError::Envelope(format!(
            "window '{}': window_shgc must be finite and in (0.0, 1.0], got {shgc}",
            window.id
        )));
    }
    for (name, value) in [
        (
            "window_exterior_shading_summer",
            patch.window_exterior_shading_summer,
        ),
        (
            "window_exterior_shading_winter",
            patch.window_exterior_shading_winter,
        ),
    ] {
        if let Some(value) = value
            && (!value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(HaresError::Envelope(format!(
                "window '{}': {name} must be finite and in [0.0, 1.0], got {value}",
                window.id
            )));
        }
    }
    let overhang = prepare_overhang(window, patch.window_overhang)?;
    if let Some(shgc) = patch.window_shgc {
        window.shgc = Some(shgc);
    }
    if let Some(value) = patch.window_exterior_shading_summer {
        window.exterior_shading_summer = value;
    }
    if let Some(value) = patch.window_exterior_shading_winter {
        window.exterior_shading_winter = value;
    }
    match overhang {
        PreparedOverhang::Unchanged => {}
        PreparedOverhang::Clear { height_override } => {
            window.overhang = None;
            // HPXML's zero-depth form retains the aperture for natural
            // ventilation while surface geometry returns to the default
            // height; a composed height override stays configured.
            if let Some(height) = height_override {
                window.height = Some(WindowHeight::Configured(height));
            } else if let Some(WindowHeight::Overhang(height)) = window.height {
                window.height = Some(WindowHeight::NonPositiveOverhang(height));
            }
        }
        PreparedOverhang::Install {
            geometry,
            height_override,
        } => {
            window.overhang = Some(geometry);
            if let Some(height) = height_override {
                window.height = Some(WindowHeight::Configured(height));
            } else if let Some(WindowHeight::NonPositiveOverhang(height)) = window.height {
                // A positive-depth overhang makes the retained aperture the
                // surface-geometry height instead of the no-overhang default.
                window.height = Some(WindowHeight::Overhang(height));
            }
        }
    }
    Ok(())
}

// -- Infiltration target -----------------------------------------------------

/// Set the building's blower-door airtightness to `ach50_new` and clear every
/// competing infiltration representation so the AIM-2 and attached-garage
/// models re-derive from the new ACH50.
///
/// # Errors
///
/// [`HaresError::Envelope`] when `ach50_new` is non-positive or non-finite.
pub fn apply_ach50_retrofit(building: &mut Building, ach50_new: f64) -> Result<(), HaresError> {
    if !ach50_new.is_finite() || ach50_new <= 0.0 {
        return Err(HaresError::Envelope(format!(
            "ach50_new must be finite and > 0.0, got {ach50_new}"
        )));
    }
    building.infiltration_ach50 = Some(ach50_new);
    building.infiltration_cfm50 = None;
    building.infiltration_ela_cm2 = None;
    building.infiltration_constant_ach = None;
    building.infiltration_ach_natural = None;
    building.infiltration_cfm_natural = None;
    Ok(())
}

// -- Patch application -------------------------------------------------------

/// Apply `patch` to the post-LUT `building` and its index-aligned
/// `BoundaryInput`s, returning the computed conditioned-slab retrofits in
/// building boundary order.
///
/// The patch is validated up front and a neutral patch short-circuits without
/// touching the building or any input. Opaque `r_add` and `wall_r_mult`
/// targets update their boundary inputs; door targets scale the door's
/// material resistance; conditioned slabs are resolved into updated Kiva
/// inputs whose layer stacks replace the slab boundary input's precomputed RC
/// layers; vertical exterior windows receive the thermal decomposition,
/// outdoor vertical windows receive optical/shading/overhang updates, and
/// skylights stay untouched; `ach50_new` updates the building's infiltration
/// fields.
///
/// # Errors
///
/// [`HaresError::Envelope`] when the patch is invalid, when the input slice
/// is not aligned with the building's boundaries, when a targeted window has
/// no window record, or when a target fails its physics or domain validation;
/// [`HaresError::Physics`] from a window U-factor decomposition failure.
pub fn apply_post_lut_envelope_patch(
    patch: &EnvelopePatch,
    building: &mut Building,
    inputs: &mut [BoundaryInput],
) -> Result<Vec<(usize, ConditionedSlabRetrofit)>, HaresError> {
    patch.validate()?;
    if patch.is_no_op() {
        return Ok(Vec::new());
    }
    if inputs.len() != building.boundaries.len() {
        return Err(HaresError::Envelope(format!(
            "envelope patch received {} boundary inputs for {} building boundaries",
            inputs.len(),
            building.boundaries.len()
        )));
    }
    // Validate the window U-factor's physics once, independent of whether the
    // building has a targeted window, so an impossible target never reports
    // success on a building with no windows.
    if let Some(u_factor) = patch.window_u_w_m2_k {
        window_u_factor_decomposition(u_factor)?;
    }

    let touches_window_thermal = patch.window_u_w_m2_k.is_some();
    let touches_window_optical = patch.window_shgc.is_some()
        || patch.window_exterior_shading_summer.is_some()
        || patch.window_exterior_shading_winter.is_some()
        || patch.window_overhang.is_some();
    let touches_window = touches_window_thermal || touches_window_optical;
    if touches_window {
        for boundary in &building.boundaries {
            let needs_record = (touches_window_thermal
                && targets_vertical_window(building, boundary))
                || (touches_window_optical && targets_outdoor_vertical_window(building, boundary));
            if needs_record
                && building
                    .fenestration(&BoundaryType::Window, &boundary.id)
                    .is_none()
            {
                return Err(HaresError::Envelope(format!(
                    "envelope patch targets window boundary '{}' but the building has no \
                     Window record with that id",
                    boundary.id
                )));
            }
        }
    }

    // Resolve every conditioned slab before mutating any input so a rejected
    // slab input leaves the whole patch unapplied.
    let mut slab_retrofits = Vec::new();
    if let Some(floor_r_add) = patch.floor_r_add_m2_k_w
        && floor_r_add > 0.0
    {
        for (index, boundary) in building.boundaries.iter().enumerate() {
            if boundary.boundary_type == BoundaryType::Slab
                && targets_floor_r_add(building, boundary)
                && let Some(retrofit) = retrofit_conditioned_slab(
                    building,
                    boundary,
                    &inputs[index].precomputed_rc,
                    floor_r_add,
                )?
            {
                slab_retrofits.push((index, retrofit));
            }
        }
    }

    // Stage every input and window mutation so a failure on any later target
    // leaves the building and input slice untouched.
    let mut staged_inputs = inputs.to_vec();
    let mut staged_windows = if touches_window {
        building.windows.clone()
    } else {
        Vec::new()
    };
    for (index, retrofit) in &slab_retrofits {
        staged_inputs[*index].precomputed_rc = retrofit.layers.clone();
    }
    for (boundary, input) in building.boundaries.iter().zip(staged_inputs.iter_mut()) {
        let opaque_r_add = if targets_attic_r_add(building, boundary) {
            patch.attic_r_add_m2_k_w
        } else if targets_floor_r_add(building, boundary)
            && boundary.boundary_type != BoundaryType::Slab
        {
            patch.floor_r_add_m2_k_w
        } else {
            None
        };
        if let Some(r_add) = opaque_r_add {
            prepend_opaque_r_add(input, r_add)?;
        }
        if targets_wall_r_mult(building, boundary)
            && let Some(wall_r_mult) = patch.wall_r_mult
        {
            apply_wall_r_mult(input, wall_r_mult)?;
        }
        if targets_door_retrofit(building, boundary) {
            apply_door_retrofit(boundary, input, patch)?;
        }
        let targets_optical =
            touches_window_optical && targets_outdoor_vertical_window(building, boundary);
        if (touches_window_thermal && targets_vertical_window(building, boundary))
            || targets_optical
        {
            let window = staged_windows
                .iter_mut()
                .find(|window| window.id == boundary.id)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "envelope patch targets window boundary '{}' but the building has \
                         no Window record with that id",
                        boundary.id
                    ))
                })?;
            if let Some(u_factor) = patch.window_u_w_m2_k {
                apply_window_u_factor(boundary, input, window, u_factor)?;
            }
            if targets_optical {
                apply_window_optical_patch(window, patch)?;
            }
        }
    }

    if let Some(ach50_new) = patch.ach50_new {
        apply_ach50_retrofit(building, ach50_new)?;
    }
    inputs.clone_from_slice(&staged_inputs);
    if touches_window {
        building.windows = staged_windows;
    }
    Ok(slab_retrofits)
}

#[cfg(test)]
mod tests {
    use hares_envelope::{
        ExteriorTarget, GroundDriver, InteriorLwrMethod, assemble_building_rc, plan_material_layers,
    };
    use hares_input::hpxml::{Site, SlabThermalSpec, Window, Zone, ZoneType};
    use hares_physics::ground::ISO13370_DEFAULT_WALL_THICKNESS_M;
    use hares_types::ZoneKey;

    use super::*;

    fn test_zone(zone_type: ZoneType) -> Zone {
        let (key, kind, conditioning) = match zone_type {
            ZoneType::Conditioned => ("conditioned", SpaceKind::Indoor, Conditioning::Conditioned),
            ZoneType::Attic => ("attic", SpaceKind::Attic, Conditioning::Unconditioned),
            ZoneType::Garage => ("garage", SpaceKind::Garage, Conditioning::Unconditioned),
            ZoneType::Foundation => (
                "foundation",
                SpaceKind::Foundation,
                Conditioning::Unconditioned,
            ),
            other => panic!("{other:?} is not a modelled zone type"),
        };
        Zone {
            key: ZoneKey::from(key),
            kind,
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

    fn legacy_zone_ref(zone_type: &ZoneType) -> ZoneRef {
        match zone_type {
            ZoneType::Conditioned => ZoneRef::modelled("conditioned"),
            ZoneType::Attic => ZoneRef::modelled("attic"),
            ZoneType::Garage => ZoneRef::modelled("garage"),
            ZoneType::Foundation => ZoneRef::modelled("foundation"),
            ZoneType::Outdoor => ZoneRef::Outdoor,
            ZoneType::Ground => ZoneRef::Ground,
            ZoneType::Adjacent => ZoneRef::Adiabatic,
            ZoneType::Other(raw) => ZoneRef::Other(raw.clone()),
        }
    }

    fn standard_films(boundary: &Boundary) -> f64 {
        let exterior_zone_type = if exterior_is_outdoor(boundary) {
            ZoneType::Outdoor
        } else {
            ZoneType::Conditioned
        };
        standard_air_film_sum(boundary, &exterior_zone_type)
    }

    fn test_building(boundaries: Vec<Boundary>, windows: Vec<Window>) -> Building {
        Building {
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
                test_zone(ZoneType::Conditioned),
                test_zone(ZoneType::Attic),
                test_zone(ZoneType::Garage),
                test_zone(ZoneType::Foundation),
            ],
            boundaries,
            windows,
            skylights: Vec::new(),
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
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
            details_xml: hares_input::hpxml::building::XmlNode {
                name: "root".into(),
                attrs: Default::default(),
                text: String::new(),
                children: Vec::new(),
            },
            unavailable_periods: Vec::new(),
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
        }
    }

    fn boundary(
        id: &str,
        boundary_type: BoundaryType,
        interior: ZoneType,
        exterior: ZoneType,
    ) -> Boundary {
        Boundary {
            id: id.to_string(),
            boundary_type,
            area_m2: 10.0,
            azimuth_deg: None,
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
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: None,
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
        }
    }

    fn window_record(id: &str) -> Window {
        Window {
            id: id.to_string(),
            area_m2: 4.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(1.5),
            shgc: Some(0.4),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.0,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: None,
            height: None,
            overhang: None,
        }
    }

    fn input(area_m2: f64) -> BoundaryInput {
        BoundaryInput {
            area_m2,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: Vec::new(),
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.04,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }
    }

    fn material_layer(
        thickness_m: f64,
        conductivity_w_m_k: f64,
        density_kg_m3: f64,
        specific_heat_j_kg_k: f64,
    ) -> LayerInput {
        LayerInput {
            thickness_m,
            conductivity_w_m_k,
            density_kg_m3,
            specific_heat_j_kg_k,
            area_m2: 10.0,
        }
    }

    fn precomputed_layer(resistance_m2_k_w: f64, capacitance_kj_m2_k: f64) -> PrecomputedRCLayer {
        PrecomputedRCLayer {
            resistance_m2_k_w,
            capacitance_kj_m2_k,
        }
    }

    fn assert_input_bitwise_eq(actual: &BoundaryInput, expected: &BoundaryInput) {
        assert_eq!(actual.area_m2.to_bits(), expected.area_m2.to_bits());
        assert_eq!(actual.interior_zone_idx, expected.interior_zone_idx);
        assert_eq!(actual.exterior, expected.exterior);
        assert_eq!(
            actual.fallback_r_m2_k_w.to_bits(),
            expected.fallback_r_m2_k_w.to_bits()
        );
        assert_eq!(
            actual.r_film_interior_m2_k_w.to_bits(),
            expected.r_film_interior_m2_k_w.to_bits()
        );
        assert_eq!(
            actual.r_film_exterior_m2_k_w.to_bits(),
            expected.r_film_exterior_m2_k_w.to_bits()
        );
        assert_eq!(
            actual.exterior_extra_r_m2_k_w.to_bits(),
            expected.exterior_extra_r_m2_k_w.to_bits()
        );
        assert_eq!(
            actual.framing_factor.map(f64::to_bits),
            expected.framing_factor.map(f64::to_bits)
        );
        assert_eq!(actual.precomputed_rc.len(), expected.precomputed_rc.len());
        for (actual, expected) in actual.precomputed_rc.iter().zip(&expected.precomputed_rc) {
            assert_eq!(
                actual.resistance_m2_k_w.to_bits(),
                expected.resistance_m2_k_w.to_bits()
            );
            assert_eq!(
                actual.capacitance_kj_m2_k.to_bits(),
                expected.capacitance_kj_m2_k.to_bits()
            );
        }
        assert_eq!(actual.material_layers.len(), expected.material_layers.len());
        for (actual, expected) in actual.material_layers.iter().zip(&expected.material_layers) {
            assert_eq!(actual.thickness_m.to_bits(), expected.thickness_m.to_bits());
            assert_eq!(
                actual.conductivity_w_m_k.to_bits(),
                expected.conductivity_w_m_k.to_bits()
            );
            assert_eq!(
                actual.density_kg_m3.to_bits(),
                expected.density_kg_m3.to_bits()
            );
            assert_eq!(
                actual.specific_heat_j_kg_k.to_bits(),
                expected.specific_heat_j_kg_k.to_bits()
            );
            assert_eq!(actual.area_m2.to_bits(), expected.area_m2.to_bits());
        }
        assert_eq!(
            actual.interior_emissivity.to_bits(),
            expected.interior_emissivity.to_bits()
        );
        assert_eq!(
            actual.exterior_emissivity.to_bits(),
            expected.exterior_emissivity.to_bits()
        );
        assert_eq!(actual.ground_driver, expected.ground_driver);
        assert_eq!(
            actual.reported_r_total_m2_k_w.map(f64::to_bits),
            expected.reported_r_total_m2_k_w.map(f64::to_bits)
        );
        #[cfg(feature = "observe")]
        assert_eq!(actual.used_default_r, expected.used_default_r);
    }

    fn planned_resistance(input: &BoundaryInput) -> f64 {
        plan_material_layers(
            &input.material_layers,
            input.area_m2,
            input.framing_factor,
            false,
        )
        .expect("material layers plan")
        .expect("usable material layers")
        .layers
        .iter()
        .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
        .sum()
    }

    fn planned_capacitances(input: &BoundaryInput) -> Vec<u64> {
        plan_material_layers(
            &input.material_layers,
            input.area_m2,
            input.framing_factor,
            false,
        )
        .expect("material layers plan")
        .expect("usable material layers")
        .layers
        .iter()
        .map(|layer| {
            (layer.density_kg_m3 * layer.specific_heat_j_kg_k * layer.thickness_m).to_bits()
        })
        .collect()
    }

    fn assert_close(actual: f64, expected: f64, label: &str) {
        let tolerance = 64.0 * f64::EPSILON * actual.abs().max(expected.abs()).max(1.0);
        assert!(
            (actual - expected).abs() <= tolerance,
            "{label}: expected {expected}, got {actual} (tolerance {tolerance})"
        );
    }

    // -- Targeting -----------------------------------------------------------

    #[test]
    fn boundary_targeting_applies_conditioned_envelope_rules() {
        let building = test_building(Vec::new(), Vec::new());
        let conditioned = || ZoneType::Conditioned;
        let attic_ceiling = boundary(
            "attic-floor",
            BoundaryType::Floor,
            conditioned(),
            ZoneType::Attic,
        );
        assert!(targets_attic_r_add(&building, &attic_ceiling));
        assert!(!targets_floor_r_add(&building, &attic_ceiling));

        let conditioned_roof =
            boundary("roof", BoundaryType::Roof, conditioned(), ZoneType::Outdoor);
        assert!(targets_attic_r_add(&building, &conditioned_roof));

        for exterior in [ZoneType::Attic, ZoneType::Garage] {
            let unconditioned_roof = boundary(
                "unconditioned-roof",
                BoundaryType::Roof,
                exterior,
                ZoneType::Outdoor,
            );
            assert!(
                !targets_attic_r_add(&building, &unconditioned_roof),
                "an unconditioned roof deck must not double-insulate"
            );
            assert!(!targets_wall_r_mult(&building, &unconditioned_roof));
        }

        for exterior in [ZoneType::Foundation, ZoneType::Garage, ZoneType::Outdoor] {
            let floor = boundary(
                "floor",
                BoundaryType::Floor,
                conditioned(),
                exterior.clone(),
            );
            assert!(
                targets_floor_r_add(&building, &floor),
                "a conditioned floor over {exterior:?} targets floor_r_add"
            );
            assert!(!targets_attic_r_add(&building, &floor));
        }
        let conditioned_slab =
            boundary("slab", BoundaryType::Slab, conditioned(), ZoneType::Ground);
        assert!(targets_floor_r_add(&building, &conditioned_slab));
        for interior in [ZoneType::Foundation, ZoneType::Garage] {
            let unconditioned_slab = boundary(
                "unconditioned-slab",
                BoundaryType::Slab,
                interior,
                ZoneType::Ground,
            );
            assert!(!targets_floor_r_add(&building, &unconditioned_slab));
        }

        for boundary_type in [BoundaryType::Wall, BoundaryType::RimJoist] {
            let exterior = boundary(
                "exterior",
                boundary_type.clone(),
                conditioned(),
                ZoneType::Outdoor,
            );
            assert!(
                targets_wall_r_mult(&building, &exterior),
                "{boundary_type:?} targets"
            );
            let garage_wall = boundary(
                "garage-wall",
                boundary_type.clone(),
                conditioned(),
                ZoneType::Garage,
            );
            assert!(
                targets_wall_r_mult(&building, &garage_wall),
                "{boundary_type:?} facing an unconditioned garage targets"
            );
            let attic_wall = boundary(
                "attic-wall",
                boundary_type.clone(),
                ZoneType::Attic,
                ZoneType::Outdoor,
            );
            assert!(!targets_wall_r_mult(&building, &attic_wall));
        }
        let ground_wall = boundary(
            "ground-wall",
            BoundaryType::Wall,
            conditioned(),
            ZoneType::Ground,
        );
        assert!(!targets_wall_r_mult(&building, &ground_wall));
        let custom_unconditioned_wall = boundary(
            "custom-unconditioned-wall",
            BoundaryType::Wall,
            conditioned(),
            ZoneType::Other("unconditioned space".into()),
        );
        assert!(targets_wall_r_mult(&building, &custom_unconditioned_wall));
        let partition = boundary(
            "partition",
            BoundaryType::Wall,
            conditioned(),
            conditioned(),
        );
        assert!(!targets_wall_r_mult(&building, &partition));
        let furniture = boundary(
            "furniture",
            BoundaryType::Wall,
            conditioned(),
            conditioned(),
        );
        assert!(!targets_wall_r_mult(&building, &furniture));
        let foundation_wall = boundary(
            "foundation-wall",
            BoundaryType::FoundationWall,
            conditioned(),
            ZoneType::Ground,
        );
        assert!(!targets_wall_r_mult(&building, &foundation_wall));
        let door = boundary("door", BoundaryType::Door, conditioned(), ZoneType::Outdoor);
        assert!(!targets_wall_r_mult(&building, &door));
        assert!(targets_door_retrofit(&building, &door));
        let garage_service_door = boundary(
            "garage-door",
            BoundaryType::Door,
            conditioned(),
            ZoneType::Garage,
        );
        assert!(targets_door_retrofit(&building, &garage_service_door));
        let garage_overhead_door = boundary(
            "overhead-door",
            BoundaryType::Door,
            ZoneType::Garage,
            ZoneType::Outdoor,
        );
        assert!(!targets_door_retrofit(&building, &garage_overhead_door));
        let same_zone_door = boundary(
            "partition-door",
            BoundaryType::Door,
            conditioned(),
            conditioned(),
        );
        assert!(!targets_door_retrofit(&building, &same_zone_door));

        let window = boundary(
            "window",
            BoundaryType::Window,
            conditioned(),
            ZoneType::Outdoor,
        );
        assert!(targets_vertical_window(&building, &window));
        assert!(!targets_wall_r_mult(&building, &window));
        let garage_window = boundary(
            "garage-window",
            BoundaryType::Window,
            conditioned(),
            ZoneType::Garage,
        );
        assert!(targets_vertical_window(&building, &garage_window));
        let horizontal_window = {
            let mut window = boundary(
                "horizontal-window",
                BoundaryType::Window,
                conditioned(),
                ZoneType::Outdoor,
            );
            window.tilt_deg = Some(0.0);
            window
        };
        assert!(!targets_vertical_window(&building, &horizontal_window));
        let interior_window = boundary(
            "interior-window",
            BoundaryType::Window,
            conditioned(),
            conditioned(),
        );
        assert!(!targets_vertical_window(&building, &interior_window));
        let skylight = boundary(
            "skylight",
            BoundaryType::Skylight,
            conditioned(),
            ZoneType::Outdoor,
        );
        assert!(!targets_vertical_window(&building, &skylight));
        assert!(!targets_wall_r_mult(&building, &skylight));
        let unconditioned_window = boundary(
            "attic-window",
            BoundaryType::Window,
            ZoneType::Attic,
            ZoneType::Outdoor,
        );
        assert!(!targets_vertical_window(&building, &unconditioned_window));

        let other = boundary(
            "other",
            BoundaryType::Other("Canopy".into()),
            conditioned(),
            ZoneType::Outdoor,
        );
        assert!(!targets_attic_r_add(&building, &other));
        assert!(!targets_floor_r_add(&building, &other));
        assert!(!targets_wall_r_mult(&building, &other));
        assert!(!targets_vertical_window(&building, &other));
        assert!(!targets_door_retrofit(&building, &other));

        let adjacent_wall = boundary(
            "party-wall",
            BoundaryType::Wall,
            conditioned(),
            ZoneType::Adjacent,
        );
        assert!(!targets_wall_r_mult(&building, &adjacent_wall));
        let adjacent_window = boundary(
            "party-window",
            BoundaryType::Window,
            conditioned(),
            ZoneType::Adjacent,
        );
        assert!(!targets_vertical_window(&building, &adjacent_window));
        let mut missing_endpoints = window.clone();
        missing_endpoints.interior = ZoneRef::modelled("missing_zone");
        missing_endpoints.exterior = ZoneRef::modelled("missing_zone");
        assert!(!targets_vertical_window(&building, &missing_endpoints));
    }

    // -- Opaque r_add --------------------------------------------------------

    #[test]
    fn precomputed_r_add_prepends_a_massless_layer_with_exact_closure() {
        let mut input = input(10.0);
        input.precomputed_rc = vec![precomputed_layer(0.25, 12.0), precomputed_layer(1.75, 48.0)];
        let original = input.clone();
        let old_resistance: f64 = original
            .precomputed_rc
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum();
        let old_capacitance: f64 = original
            .precomputed_rc
            .iter()
            .map(|layer| layer.capacitance_kj_m2_k)
            .sum();

        let mut neutral = input.clone();
        prepend_opaque_r_add(&mut neutral, 0.0).expect("zero r_add is a no-op");
        assert_input_bitwise_eq(&neutral, &original);

        prepend_opaque_r_add(&mut input, 1.5).expect("valid r_add prepends");

        assert_eq!(input.precomputed_rc.len(), 3);
        assert_eq!(
            input.precomputed_rc[0].resistance_m2_k_w.to_bits(),
            1.5f64.to_bits()
        );
        assert_eq!(
            input.precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
            0.0f64.to_bits()
        );
        for (actual, expected) in input.precomputed_rc[1..]
            .iter()
            .zip(&original.precomputed_rc)
        {
            assert_eq!(
                actual.resistance_m2_k_w.to_bits(),
                expected.resistance_m2_k_w.to_bits()
            );
            assert_eq!(
                actual.capacitance_kj_m2_k.to_bits(),
                expected.capacitance_kj_m2_k.to_bits()
            );
        }
        let new_resistance: f64 = input
            .precomputed_rc
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum();
        let new_capacitance: f64 = input
            .precomputed_rc
            .iter()
            .map(|layer| layer.capacitance_kj_m2_k)
            .sum();
        assert_close(
            new_resistance,
            old_resistance + 1.5,
            "precomputed resistance closure",
        );
        assert_eq!(
            new_capacitance.to_bits(),
            old_capacitance.to_bits(),
            "massless r_add must not change capacitance"
        );
    }

    #[test]
    fn material_r_add_keeps_physical_layers_and_accumulates_exterior_resistance() {
        let mut input = input(10.0);
        input.framing_factor = Some(0.25);
        input.material_layers = vec![
            material_layer(0.02, 0.16, 900.0, 1000.0),
            material_layer(0.14, 0.045, 20.0, 1000.0),
        ];
        let original = input.clone();
        let old_resistance: f64 = plan_material_layers(
            &input.material_layers,
            input.area_m2,
            input.framing_factor,
            false,
        )
        .expect("old plan")
        .expect("usable")
        .layers
        .iter()
        .map(|layer| layer.thickness_m / layer.conductivity_w_m_k)
        .sum();

        let mut neutral = input.clone();
        prepend_opaque_r_add(&mut neutral, 0.0).expect("zero r_add is a no-op");
        assert_input_bitwise_eq(&neutral, &original);

        prepend_opaque_r_add(&mut input, 1.25).expect("valid r_add accumulates exterior R");
        assert_eq!(input.exterior_extra_r_m2_k_w.to_bits(), 1.25f64.to_bits());
        assert_eq!(input.framing_factor, Some(0.25));
        assert!(input.precomputed_rc.is_empty());
        assert_eq!(input.material_layers.len(), original.material_layers.len());
        for (actual, expected) in input.material_layers.iter().zip(&original.material_layers) {
            assert_eq!(actual.thickness_m.to_bits(), expected.thickness_m.to_bits());
            assert_eq!(
                actual.conductivity_w_m_k.to_bits(),
                expected.conductivity_w_m_k.to_bits()
            );
            assert_eq!(
                actual.density_kg_m3.to_bits(),
                expected.density_kg_m3.to_bits()
            );
            assert_eq!(
                actual.specific_heat_j_kg_k.to_bits(),
                expected.specific_heat_j_kg_k.to_bits()
            );
        }

        // A second addition accumulates on the scalar, and the assembled
        // material path closes on the full material plus exterior resistance.
        prepend_opaque_r_add(&mut input, 0.75).expect("second addition accumulates");
        assert_eq!(input.exterior_extra_r_m2_k_w.to_bits(), 2.0f64.to_bits());
        let (_, diagnostics) = assemble_building_rc(
            std::slice::from_ref(&input),
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        )
        .expect("material boundary with exterior addition assembles");
        assert_close(
            diagnostics.boundaries[0].r_total_m2_k_w,
            old_resistance + 2.0 + input.r_film_interior_m2_k_w + input.r_film_exterior_m2_k_w,
            "material resistance closure including the exterior addition",
        );
    }

    #[test]
    fn material_r_add_preserves_band_limited_material_dynamics() {
        let conditioned_roof = boundary(
            "conditioned-roof",
            BoundaryType::Roof,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut building = test_building(vec![conditioned_roof], Vec::new());
        let mut baseline_input = input(10.0);
        baseline_input.material_layers = vec![
            material_layer(0.50, 0.048, 16.02, 1046.75),
            material_layer(0.0127, 0.16, 801.0, 837.4),
        ];
        let (baseline_rc, baseline_diagnostics) = assemble_building_rc(
            &[baseline_input.clone()],
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        )
        .expect("baseline band-limited material boundary assembles");

        let mut retrofitted_inputs = vec![baseline_input];
        apply_post_lut_envelope_patch(
            &EnvelopePatch {
                attic_r_add_m2_k_w: Some(1.25),
                ..EnvelopePatch::default()
            },
            &mut building,
            &mut retrofitted_inputs,
        )
        .expect("a valid band-limited material retrofit applies");
        let (retrofitted_rc, retrofitted_diagnostics) = assemble_building_rc(
            &retrofitted_inputs,
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        )
        .expect("retrofitted band-limited material boundary assembles");

        let baseline = &baseline_diagnostics.boundaries[0];
        let retrofitted = &retrofitted_diagnostics.boundaries[0];
        assert_close(
            retrofitted.r_outer_half_m2_k_w.expect("exterior edge"),
            baseline.r_outer_half_m2_k_w.expect("exterior edge") + 1.25,
            "the massless addition belongs outside the reduced material chain",
        );
        assert_eq!(
            retrofitted.r_inner_half_m2_k_w, baseline.r_inner_half_m2_k_w,
            "the reduced chain's interior edge stays unchanged"
        );
        assert_close(
            retrofitted.capacitance_j_k,
            baseline.capacitance_j_k,
            "the reduced chain's reported capacitance stays unchanged",
        );
        let baseline_node_capacitance: f64 = baseline_rc.node_capacitances.values().sum();
        let retrofitted_node_capacitance: f64 = retrofitted_rc.node_capacitances.values().sum();
        assert_close(
            retrofitted_node_capacitance,
            baseline_node_capacitance,
            "the reduced chain's assembled capacitance stays unchanged",
        );
    }

    #[test]
    fn material_r_add_preserves_capacitance_through_rc_assembly() {
        let conditioned_roof = boundary(
            "conditioned-roof",
            BoundaryType::Roof,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut building = test_building(vec![conditioned_roof], Vec::new());
        let mut baseline_input = input(10.0);
        baseline_input.material_layers = vec![
            material_layer(0.02, 0.16, 900.0, 1000.0),
            material_layer(0.14, 0.045, 20.0, 1000.0),
        ];
        let (baseline_rc, baseline_diagnostics) = assemble_building_rc(
            &[baseline_input.clone()],
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        )
        .expect("baseline material boundary assembles");

        let mut retrofitted_inputs = vec![baseline_input];
        apply_post_lut_envelope_patch(
            &EnvelopePatch {
                attic_r_add_m2_k_w: Some(1.25),
                ..EnvelopePatch::default()
            },
            &mut building,
            &mut retrofitted_inputs,
        )
        .expect("valid attic R addition applies");
        let (retrofitted_rc, retrofitted_diagnostics) = assemble_building_rc(
            &retrofitted_inputs,
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        )
        .expect("retrofitted material boundary assembles");

        let baseline = &baseline_diagnostics.boundaries[0];
        let retrofitted = &retrofitted_diagnostics.boundaries[0];
        assert_close(
            retrofitted.r_total_m2_k_w,
            baseline.r_total_m2_k_w + 1.25,
            "assembled resistance closure",
        );
        assert_eq!(
            retrofitted.capacitance_j_k.to_bits(),
            baseline.capacitance_j_k.to_bits(),
            "the reported full-stack capacitance stays unchanged"
        );
        let baseline_node_capacitance: f64 = baseline_rc.node_capacitances.values().sum();
        let retrofitted_node_capacitance: f64 = retrofitted_rc.node_capacitances.values().sum();
        assert_eq!(
            retrofitted_node_capacitance.to_bits(),
            baseline_node_capacitance.to_bits(),
            "a massless R addition must not create an RC capacitor"
        );
        for (node, baseline_capacitance) in &baseline_rc.node_capacitances {
            let retrofitted_capacitance = retrofitted_rc
                .node_capacitances
                .get(node)
                .expect("the existing material node remains");
            assert_eq!(
                retrofitted_capacitance.to_bits(),
                baseline_capacitance.to_bits(),
                "material node {node:?} must keep its exact capacitance"
            );
        }
    }

    #[test]
    fn material_r_add_keeps_existing_material_resistance_distribution() {
        let attic_floor = boundary(
            "attic-floor",
            BoundaryType::Floor,
            ZoneType::Conditioned,
            ZoneType::Attic,
        );
        let mut building = test_building(vec![attic_floor], Vec::new());
        let mut baseline_input = input(10.0);
        baseline_input.exterior = ExteriorTarget::Zone(1);
        baseline_input.framing_factor = Some(0.25);
        baseline_input.material_layers = vec![
            material_layer(0.02, 0.16, 900.0, 1000.0),
            material_layer(0.14, 0.045, 20.0, 1000.0),
        ];
        let (_, baseline_diagnostics) = assemble_building_rc(
            &[baseline_input.clone()],
            2,
            &[100_000.0, 100_000.0],
            InteriorLwrMethod::StarMesh,
        )
        .expect("baseline material boundary assembles");

        let mut retrofitted_inputs = vec![baseline_input];
        apply_post_lut_envelope_patch(
            &EnvelopePatch {
                attic_r_add_m2_k_w: Some(1.25),
                ..EnvelopePatch::default()
            },
            &mut building,
            &mut retrofitted_inputs,
        )
        .expect("valid attic R addition applies");
        let (_, retrofitted_diagnostics) = assemble_building_rc(
            &retrofitted_inputs,
            2,
            &[100_000.0, 100_000.0],
            InteriorLwrMethod::StarMesh,
        )
        .expect("retrofitted material boundary assembles");

        let baseline = &baseline_diagnostics.boundaries[0];
        let retrofitted = &retrofitted_diagnostics.boundaries[0];
        assert_close(
            retrofitted.r_outer_half_m2_k_w.expect("exterior edge"),
            baseline.r_outer_half_m2_k_w.expect("exterior edge") + 1.25,
            "the massless addition belongs outside the existing material nodes",
        );
        assert_eq!(
            retrofitted.r_inner_half_m2_k_w, baseline.r_inner_half_m2_k_w,
            "the existing interior material edge stays unchanged"
        );
    }

    #[test]
    fn fallback_r_add_adds_to_the_lumped_resistance_and_neutral_bypass_leaves_bits() {
        let mut input = input(10.0);
        let neutral = input.clone();
        prepend_opaque_r_add(&mut input, 0.0).expect("zero r_add is a no-op");
        assert_input_bitwise_eq(&input, &neutral);

        prepend_opaque_r_add(&mut input, 1.5).expect("fallback r_add applies");
        assert_eq!(input.fallback_r_m2_k_w.to_bits(), 4.0f64.to_bits());
        assert!(input.precomputed_rc.is_empty());
        assert!(input.material_layers.is_empty());

        let err = prepend_opaque_r_add(&mut input, -1.0).expect_err("negative r_add fails");
        assert!(err.to_string().contains("r_add_m2_k_w"));
    }

    #[test]
    fn r_add_rejects_total_resistance_overflow_without_mutating_either_stack_path() {
        let mut precomputed = input(10.0);
        precomputed.precomputed_rc = vec![precomputed_layer(f64::MAX, 12.0)];
        let original_precomputed = precomputed.clone();
        let precomputed_result = prepend_opaque_r_add(&mut precomputed, f64::MAX);

        let mut material = input(10.0);
        material.material_layers = vec![material_layer(1.0, 1.0 / f64::MAX, 900.0, 1000.0)];
        let original_material = material.clone();
        let material_result = prepend_opaque_r_add(&mut material, f64::MAX);

        assert!(
            precomputed_result.is_err() && material_result.is_err(),
            "finite inputs whose total R overflows must fail closed: \
             precomputed={precomputed_result:?}, material={material_result:?}"
        );
        assert_input_bitwise_eq(&precomputed, &original_precomputed);
        assert_input_bitwise_eq(&material, &original_material);
    }

    // -- wall_r_mult ---------------------------------------------------------

    #[test]
    fn wall_r_mult_scales_precomputed_layers_and_preserves_capacitance_and_films() {
        let mut input = input(10.0);
        input.precomputed_rc = vec![precomputed_layer(0.4, 10.0), precomputed_layer(1.2, 30.0)];
        input.r_film_interior_m2_k_w = 0.11;
        input.r_film_exterior_m2_k_w = 0.05;
        let original = input.clone();

        apply_wall_r_mult(&mut input, 1.0).expect("unit multiplier is a no-op");
        assert_input_bitwise_eq(&input, &original);

        apply_wall_r_mult(&mut input, 2.5).expect("in-domain multiplier scales");
        for (actual, expected) in input.precomputed_rc.iter().zip(&original.precomputed_rc) {
            assert_eq!(
                actual.resistance_m2_k_w.to_bits(),
                (expected.resistance_m2_k_w * 2.5).to_bits()
            );
            assert_eq!(
                actual.capacitance_kj_m2_k.to_bits(),
                expected.capacitance_kj_m2_k.to_bits()
            );
        }
        assert_eq!(
            input.r_film_interior_m2_k_w.to_bits(),
            original.r_film_interior_m2_k_w.to_bits()
        );
        assert_eq!(
            input.r_film_exterior_m2_k_w.to_bits(),
            original.r_film_exterior_m2_k_w.to_bits()
        );
    }

    #[test]
    fn wall_r_mult_scales_material_layers_including_framed_post_framing_resistance() {
        let mut input = input(10.0);
        input.framing_factor = Some(0.25);
        input.material_layers = vec![
            material_layer(0.02, 0.16, 900.0, 1000.0),
            material_layer(0.14, 0.045, 20.0, 1000.0),
        ];
        input.r_film_interior_m2_k_w = 0.11;
        input.r_film_exterior_m2_k_w = 0.05;
        let old_resistance = planned_resistance(&input);
        let old_capacitances = planned_capacitances(&input);
        let old_physical = input.material_layers.clone();
        let original = input.clone();

        apply_wall_r_mult(&mut input, 1.0).expect("unit multiplier is a no-op");
        assert_input_bitwise_eq(&input, &original);
        assert_eq!(input.framing_factor, Some(0.25));

        apply_wall_r_mult(&mut input, 1.5).expect("in-domain framed multiplier scales");
        let new_resistance = planned_resistance(&input);
        assert_close(
            new_resistance,
            old_resistance * 1.5,
            "post-framing effective resistance scales",
        );
        assert_eq!(planned_capacitances(&input), old_capacitances);
        for (actual, expected) in input.material_layers.iter().zip(&old_physical) {
            assert_eq!(actual.thickness_m.to_bits(), expected.thickness_m.to_bits());
            assert_eq!(
                actual.density_kg_m3.to_bits(),
                expected.density_kg_m3.to_bits()
            );
            assert_eq!(
                actual.specific_heat_j_kg_k.to_bits(),
                expected.specific_heat_j_kg_k.to_bits()
            );
        }
        assert_eq!(input.framing_factor, None);
        assert_eq!(input.r_film_interior_m2_k_w.to_bits(), 0.11f64.to_bits());
        assert_eq!(input.r_film_exterior_m2_k_w.to_bits(), 0.05f64.to_bits());
    }

    #[test]
    fn wall_r_mult_scales_fallback_resistance_without_touching_films() {
        let mut input = input(10.0);
        apply_wall_r_mult(&mut input, 1.25).expect("fallback scale applies");
        assert_eq!(input.fallback_r_m2_k_w.to_bits(), (2.5f64 * 1.25).to_bits());
        assert_eq!(input.r_film_interior_m2_k_w.to_bits(), 0.12f64.to_bits());
        assert_eq!(input.r_film_exterior_m2_k_w.to_bits(), 0.04f64.to_bits());

        let err = apply_wall_r_mult(&mut input, 0.0).expect_err("zero multiplier fails");
        assert!(err.to_string().contains("wall_r_mult"));
    }

    #[test]
    fn resistance_scaling_rejects_overflow_and_underflow_without_mutation() {
        let mut precomputed_total = input(10.0);
        precomputed_total.precomputed_rc = vec![
            precomputed_layer(8.0e307, 10.0),
            precomputed_layer(8.0e307, 20.0),
        ];
        let original_precomputed_total = precomputed_total.clone();
        let precomputed_total_result = apply_wall_r_mult(&mut precomputed_total, 2.0);

        let mut material_total = input(10.0);
        material_total.material_layers = vec![
            material_layer(1.0, 1.25e-308, 900.0, 1000.0),
            material_layer(1.0, 1.25e-308, 900.0, 1000.0),
        ];
        let original_material_total = material_total.clone();
        let material_total_result = apply_wall_r_mult(&mut material_total, 2.0);

        let mut material_underflow = input(10.0);
        material_underflow.material_layers = vec![material_layer(1.0e-20, 1.0, 900.0, 1000.0)];
        let original_material_underflow = material_underflow.clone();
        let material_underflow_result = apply_wall_r_mult(&mut material_underflow, 1.0e-308);

        assert!(
            precomputed_total_result.is_err()
                && material_total_result.is_err()
                && material_underflow_result.is_err(),
            "scaling must reject non-finite totals and zero layer resistance: \
             precomputed_total={precomputed_total_result:?}, \
             material_total={material_total_result:?}, \
             material_underflow={material_underflow_result:?}"
        );
        assert_input_bitwise_eq(&precomputed_total, &original_precomputed_total);
        assert_input_bitwise_eq(&material_total, &original_material_total);
        assert_input_bitwise_eq(&material_underflow, &original_material_underflow);
    }

    // -- Door target ---------------------------------------------------------

    #[test]
    fn door_target_uses_standard_rating_films() {
        use hares_physics::film_coefficients::{
            AirFilmBoundaryType, StandardAirFilmBoundary, standard_combined_air_film_r,
        };

        let door = boundary(
            "door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let patch = EnvelopePatch {
            door_u_w_m2_k: Some(2.5),
            ..EnvelopePatch::default()
        };
        let target = door_target_material_resistance(&door, &patch)
            .expect("a valid door U-factor resolves")
            .expect("a door target is present");
        let films = standard_films(&door);
        let expected = 1.0 / 2.5 - films;
        assert_eq!(
            target.to_bits(),
            expected.to_bits(),
            "door films must come from the boundary's standard combined rating film sum"
        );
        let convention_films = standard_combined_air_film_r(StandardAirFilmBoundary {
            boundary_type: AirFilmBoundaryType::Door,
            tilt_deg: 90.0,
            floor_or_ceiling: None,
            exterior_adjacent: true,
        });
        assert_eq!(
            films.to_bits(),
            convention_films.to_bits(),
            "the outdoor door film sum must follow the OpenStudio-HPXML standard combined \
             rating convention"
        );
    }

    #[test]
    fn door_target_ignores_runtime_convection_films() {
        let door = boundary(
            "door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut input = input(2.0);
        input.r_film_interior_m2_k_w = 0.325;
        input.r_film_exterior_m2_k_w = 0.650;
        let patch = EnvelopePatch {
            door_r_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        let target = door_target_material_resistance(&door, &patch)
            .expect("a valid door R-value resolves")
            .expect("a door target is present");
        assert_eq!(
            target.to_bits(),
            (1.0_f64 - standard_films(&door)).to_bits(),
            "runtime convection films must not be subtracted from the target"
        );
        assert!(apply_door_retrofit(&door, &mut input, &patch).expect("door retrofit applies"));
        assert_close(
            input.fallback_r_m2_k_w,
            target,
            "door material resistance reaches the standard-film target",
        );
        assert_eq!(input.r_film_interior_m2_k_w.to_bits(), 0.325f64.to_bits());
        assert_eq!(input.r_film_exterior_m2_k_w.to_bits(), 0.650f64.to_bits());
    }

    #[test]
    fn door_retrofit_scales_material_resistance_and_accepts_low_r_metal_doors() {
        let door = boundary(
            "steel-door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut input = input(2.0);
        input.precomputed_rc = vec![precomputed_layer(0.1, 4.0)];
        let old_capacitance = input.precomputed_rc[0].capacitance_kj_m2_k;
        let old_films = (input.r_film_interior_m2_k_w, input.r_film_exterior_m2_k_w);
        // U = 6.0 gives an assembly R of 1/6 = 0.1667, just above the
        // outdoor standard rating film sum: a low-R uninsulated metal door.
        let patch = EnvelopePatch {
            door_u_w_m2_k: Some(6.0),
            ..EnvelopePatch::default()
        };
        let applied = apply_door_retrofit(&door, &mut input, &patch)
            .expect("a low-R metal door above the films must apply");
        assert!(applied);
        let target_material = 1.0 / 6.0 - standard_films(&door);
        assert!(target_material > 0.0);
        assert_close(
            input.precomputed_rc[0].resistance_m2_k_w,
            target_material,
            "door material resistance reaches target",
        );
        assert_eq!(
            input.precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
            old_capacitance.to_bits()
        );
        assert_eq!(
            input.r_film_interior_m2_k_w.to_bits(),
            old_films.0.to_bits()
        );
        assert_eq!(
            input.r_film_exterior_m2_k_w.to_bits(),
            old_films.1.to_bits()
        );

        let no_target_patch = EnvelopePatch {
            attic_r_add_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        assert!(
            !apply_door_retrofit(&door, &mut input, &no_target_patch)
                .expect("no door target is a no-op")
        );
    }

    #[test]
    fn door_retrofit_scales_explicit_material_layers_and_exterior_addition() {
        let door = boundary(
            "material-door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut input = input(2.0);
        input.material_layers = vec![material_layer(0.04, 0.2, 900.0, 1000.0)];
        input.exterior_extra_r_m2_k_w = 0.1;
        let patch = EnvelopePatch {
            door_u_w_m2_k: Some(2.0),
            ..EnvelopePatch::default()
        };
        let target_material = 1.0 / 2.0 - standard_films(&door);
        assert!(apply_door_retrofit(&door, &mut input, &patch).expect("material door scales"));
        assert_close(
            current_material_resistance(&input).expect("material resistance includes extra"),
            target_material,
            "explicit material layers plus exterior addition reach the door target",
        );
        assert!(
            input.material_layers[0].conductivity_w_m_k < 0.2,
            "the explicit material layer resistance scales with the target"
        );
        assert!(
            input.exterior_extra_r_m2_k_w > 0.1 && input.exterior_extra_r_m2_k_w.is_finite(),
            "the exterior addition scales with the material resistance"
        );
        assert!(input.precomputed_rc.is_empty());
    }

    #[test]
    fn door_target_fails_closed_when_assembly_resistance_is_at_or_below_films() {
        let door = boundary(
            "door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let films = standard_films(&door);

        let at_films = EnvelopePatch {
            door_r_m2_k_w: Some(films),
            ..EnvelopePatch::default()
        };
        let err = door_target_material_resistance(&door, &at_films)
            .expect_err("an assembly R at the films fails closed");
        let message = err.to_string();
        assert!(
            message.contains("door") && message.contains("at or below"),
            "error must name the door and the film bound: {message}"
        );

        let below_films = EnvelopePatch {
            door_u_w_m2_k: Some(8.0),
            ..EnvelopePatch::default()
        };
        let err = door_target_material_resistance(&door, &below_films)
            .expect_err("an assembly R below the films fails closed");
        assert!(err.to_string().contains("at or below"));

        let conflicting = EnvelopePatch {
            door_u_w_m2_k: Some(2.0),
            door_r_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        let err = door_target_material_resistance(&door, &conflicting)
            .expect_err("mutually exclusive door fields fail closed");
        assert!(err.to_string().contains("mutually exclusive"));
    }

    // -- Conditioned slab ----------------------------------------------------

    fn slab_spec(partial_under_slab: bool) -> SlabThermalSpec {
        SlabThermalSpec {
            connected_space: None,
            burial_depth_m: 0.0,
            exposed_perimeter_m: 40.0,
            thickness_m: 0.1016,
            carpet_fraction: 0.0,
            carpet_r_m2_k_w: 0.0,
            perimeter_insulation_r_m2_k_w: 2.0,
            perimeter_insulation_depth_m: 0.6,
            under_slab_insulation_r_m2_k_w: 1.5,
            under_slab_insulation_width_m: 1.2,
            under_slab_insulation_spans_entire_slab: !partial_under_slab,
            exterior_horizontal_insulation_r_m2_k_w: 0.0,
            exterior_horizontal_insulation_width_m: 0.0,
            wall_thickness_m: ISO13370_DEFAULT_WALL_THICKNESS_M,
        }
    }

    #[test]
    fn conditioned_slab_retrofit_folds_floor_r_add_into_kiva_layers_and_keeps_partial_edges() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        let spec = slab_spec(true);
        slab.slab_spec = Some(spec.clone());
        let building = test_building(vec![slab.clone()], Vec::new());

        let retrofit = retrofit_conditioned_slab(&building, &slab, &[], 1.0)
            .expect("valid slab retrofit resolves")
            .expect("conditioned slab is targeted");

        assert_eq!(
            retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
            1.0f64.to_bits(),
            "the floor addition becomes the whole-slab insulation layer"
        );
        assert_eq!(
            retrofit.input.horizontal_edge_insulation,
            Some(SlabEdgeInsulation {
                extent_m: 1.2,
                r_m2_k_w: 1.5,
            }),
            "partial under-slab edge insulation is preserved"
        );
        assert_eq!(
            retrofit.under_slab_horizontal_insulation,
            Some(SlabEdgeInsulation {
                extent_m: 1.2,
                r_m2_k_w: 1.5,
            })
        );
        assert_eq!(retrofit.exterior_horizontal_insulation, None);
        assert_eq!(
            retrofit.input.vertical_edge_insulation,
            Some(SlabEdgeInsulation {
                extent_m: 0.6,
                r_m2_k_w: 2.0,
            })
        );
        assert!(
            !slab
                .slab_spec
                .as_ref()
                .expect("spec")
                .under_slab_insulation_spans_entire_slab
        );
        assert_eq!(slab.slab_spec, Some(spec));

        let thermal = iso13370_slab_ground(&retrofit.input).expect("updated slab input validates");
        assert_eq!(
            retrofit.r_floor_m2_k_w.to_bits(),
            thermal.r_floor_m2_k_w.to_bits()
        );
        assert_eq!(
            retrofit.floor_surface_resistance_m2_k_w().to_bits(),
            (ISO13370_R_SI_M2_K_W + thermal.r_floor_m2_k_w).to_bits()
        );
        let expected_floor =
            0.1016 / hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K + 1.0;
        assert_close(
            retrofit.r_floor_m2_k_w,
            expected_floor,
            "r_floor includes whole-slab insulation and concrete",
        );

        assert_eq!(retrofit.layers.len(), 2, "insulation ahead of concrete");
        assert_eq!(
            retrofit.layers[0].resistance_m2_k_w.to_bits(),
            1.0f64.to_bits()
        );
        assert_eq!(
            retrofit.layers[0].capacitance_kj_m2_k.to_bits(),
            0.0f64.to_bits(),
            "whole-slab insulation rides a massless exterior layer"
        );
        let concrete = &retrofit.layers[1];
        assert_eq!(
            concrete.resistance_m2_k_w.to_bits(),
            (0.1016 / hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K).to_bits()
        );
        assert!(
            concrete.capacitance_kj_m2_k > 0.0,
            "the concrete mass stays a capacitor"
        );
    }

    #[test]
    fn conditioned_slab_retrofit_preserves_whole_slab_insulation_spanning_the_slab() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(slab_spec(false));
        let building = test_building(vec![slab.clone()], Vec::new());

        let retrofit = retrofit_conditioned_slab(&building, &slab, &[], 1.0)
            .expect("valid slab retrofit resolves")
            .expect("conditioned slab is targeted");
        assert_eq!(
            retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
            (1.5f64 + 1.0).to_bits()
        );
        assert_eq!(retrofit.input.horizontal_edge_insulation, None);
        assert_eq!(
            retrofit.layers[0].resistance_m2_k_w.to_bits(),
            2.5f64.to_bits()
        );

        assert!(
            retrofit_conditioned_slab(&building, &slab, &[], 0.0)
                .expect("zero addition is neutral")
                .is_none()
        );
        let unconditioned = boundary(
            "unconditioned-slab",
            BoundaryType::Slab,
            ZoneType::Foundation,
            ZoneType::Ground,
        );
        assert!(
            retrofit_conditioned_slab(&building, &unconditioned, &[], 1.0)
                .expect("unconditioned slab is not targeted")
                .is_none()
        );
    }

    #[test]
    fn conditioned_slab_retrofit_shares_live_lut_resolution_and_rejects_malformed_stack() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(slab_spec(true));
        let building = test_building(vec![slab.clone()], Vec::new());

        let shared = resolve_slab_ground_input(&building, &slab)
            .expect("the shared live slab resolver resolves the fixture");
        let retrofit = retrofit_conditioned_slab(&building, &slab, &[], 1.0)
            .expect("valid slab retrofit resolves")
            .expect("conditioned slab is targeted");
        assert_eq!(
            retrofit.input.horizontal_edge_insulation, shared.input.horizontal_edge_insulation,
            "the retrofit reuses the live resolver's edge placement"
        );
        assert_eq!(
            retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
            (shared.input.whole_slab_insulation_r_m2_k_w + 1.0).to_bits()
        );
        let expected_layers = kiva_slab_layers(&retrofit.input);
        assert_eq!(retrofit.layers.len(), expected_layers.len());
        for (actual, expected) in retrofit.layers.iter().zip(&expected_layers) {
            assert_eq!(
                actual.resistance_m2_k_w.to_bits(),
                expected.resistance_m2_k_w.to_bits()
            );
            assert_eq!(
                actual.capacitance_kj_m2_k.to_bits(),
                expected.capacitance_kj_m2_k.to_bits()
            );
        }
        let updated_thermal =
            iso13370_slab_ground(&retrofit.input).expect("updated slab input validates");
        assert_eq!(
            retrofit.r_floor_m2_k_w.to_bits(),
            updated_thermal.r_floor_m2_k_w.to_bits()
        );

        let mut spanning_slab = boundary(
            "spanning-slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        spanning_slab.area_m2 = 100.0;
        spanning_slab.tilt_deg = Some(180.0);
        spanning_slab.slab_spec = Some(slab_spec(false));
        let spanning_building = test_building(vec![spanning_slab.clone()], Vec::new());
        let spanning_shared = resolve_slab_ground_input(&spanning_building, &spanning_slab)
            .expect("the shared live resolver resolves the spanning fixture");
        let spanning_retrofit =
            retrofit_conditioned_slab(&spanning_building, &spanning_slab, &[], 1.0)
                .expect("spanning slab retrofit resolves")
                .expect("spanning slab is targeted");
        assert_eq!(
            spanning_retrofit
                .input
                .whole_slab_insulation_r_m2_k_w
                .to_bits(),
            (spanning_shared.input.whole_slab_insulation_r_m2_k_w + 1.0).to_bits(),
            "the spanning fixture builds on the shared resolver's whole-slab insulation"
        );
        assert_eq!(spanning_retrofit.input.horizontal_edge_insulation, None);

        let base_layers = kiva_slab_layers(&shared.input);
        let mut wrong_tail = base_layers.clone();
        if let Some(last) = wrong_tail.last_mut() {
            last.resistance_m2_k_w += 0.5;
        }
        let err = retrofit_conditioned_slab(&building, &slab, &wrong_tail, 1.0)
            .expect_err("a non-Kiva layer tail fails closed");
        assert!(
            err.to_string().contains("slab boundary 'slab'")
                && err.to_string().contains("Kiva slab stack"),
            "{err}"
        );

        let mut massive_leading = vec![precomputed_layer(0.25, 5.0)];
        massive_leading.extend_from_slice(&base_layers);
        let err = retrofit_conditioned_slab(&building, &slab, &massive_leading, 1.0)
            .expect_err("a capacitance-bearing leading layer fails closed");
        assert!(err.to_string().contains("Kiva slab stack"), "{err}");
    }

    #[test]
    fn conditioned_slab_retrofit_accumulates_spanning_whole_slab_insulation() {
        let mut slab = boundary(
            "spanning-slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(slab_spec(false));
        let mut building = test_building(vec![slab.clone()], Vec::new());
        let mut inputs = vec![input(100.0)];
        let first = EnvelopePatch {
            floor_r_add_m2_k_w: Some(0.5),
            ..EnvelopePatch::default()
        };
        let second = EnvelopePatch {
            floor_r_add_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        let first_retrofits = apply_post_lut_envelope_patch(&first, &mut building, &mut inputs)
            .expect("first spanning-slab patch applies");
        assert_eq!(
            first_retrofits[0]
                .1
                .input
                .whole_slab_insulation_r_m2_k_w
                .to_bits(),
            (1.5f64 + 0.5).to_bits(),
            "the base spanning whole-slab insulation is the starting point"
        );
        let second_retrofits = apply_post_lut_envelope_patch(&second, &mut building, &mut inputs)
            .expect("second spanning-slab patch applies");
        assert_eq!(
            second_retrofits[0]
                .1
                .input
                .whole_slab_insulation_r_m2_k_w
                .to_bits(),
            (1.5f64 + 0.5 + 1.0).to_bits(),
            "sequential spanning-slab additions accumulate"
        );

        let building = test_building(vec![slab.clone()], Vec::new());
        let base = resolve_slab_ground_input(&building, &slab).expect("shared resolution");
        let tail = kiva_slab_layers(&SlabGroundInput {
            whole_slab_insulation_r_m2_k_w: 0.0,
            ..base.input
        });
        let mut below_base = vec![precomputed_layer(1.0, 0.0)];
        below_base.extend_from_slice(&tail);
        let err = retrofit_conditioned_slab(&building, &slab, &below_base, 1.0)
            .expect_err("a current whole-slab resistance below the base stack fails closed");
        assert!(err.to_string().contains("Kiva slab stack"), "{err}");

        let mut bad_building = test_building(vec![slab.clone()], Vec::new());
        let original_boundaries = bad_building.boundaries.clone();
        let mut bad_inputs = vec![input(100.0)];
        bad_inputs[0].precomputed_rc = vec![precomputed_layer(0.5, 0.0)];
        let original_bad_input = bad_inputs[0].clone();
        let err = apply_post_lut_envelope_patch(
            &EnvelopePatch {
                floor_r_add_m2_k_w: Some(1.0),
                ..EnvelopePatch::default()
            },
            &mut bad_building,
            &mut bad_inputs,
        )
        .expect_err("a malformed slab stack fails the whole patch before mutation");
        assert!(err.to_string().contains("Kiva slab stack"), "{err}");
        assert_input_bitwise_eq(&bad_inputs[0], &original_bad_input);
        assert_eq!(bad_building.boundaries, original_boundaries);
    }

    #[test]
    fn post_lut_patch_targets_non_slab_floors_and_conditioned_roofs() {
        let cases: [(&str, Boundary, f64); 5] = [
            (
                "floor-foundation",
                boundary(
                    "floor-foundation",
                    BoundaryType::Floor,
                    ZoneType::Conditioned,
                    ZoneType::Foundation,
                ),
                1.0_f64,
            ),
            (
                "floor-garage",
                boundary(
                    "floor-garage",
                    BoundaryType::Floor,
                    ZoneType::Conditioned,
                    ZoneType::Garage,
                ),
                1.0_f64,
            ),
            (
                "floor-outdoor",
                boundary(
                    "floor-outdoor",
                    BoundaryType::Floor,
                    ZoneType::Conditioned,
                    ZoneType::Outdoor,
                ),
                1.0_f64,
            ),
            (
                "attic-ceiling",
                boundary(
                    "attic-ceiling",
                    BoundaryType::Floor,
                    ZoneType::Conditioned,
                    ZoneType::Attic,
                ),
                0.5_f64,
            ),
            (
                "conditioned-roof",
                boundary(
                    "conditioned-roof",
                    BoundaryType::Roof,
                    ZoneType::Conditioned,
                    ZoneType::Outdoor,
                ),
                0.5_f64,
            ),
        ];
        let mut boundaries: Vec<Boundary> = cases.iter().map(|(_, b, _)| b.clone()).collect();
        let garage_roof = boundary(
            "garage-roof",
            BoundaryType::Roof,
            ZoneType::Garage,
            ZoneType::Outdoor,
        );
        boundaries.push(garage_roof);
        let mut building = test_building(boundaries, Vec::new());
        let mut inputs: Vec<BoundaryInput> =
            building.boundaries.iter().map(|_| input(10.0)).collect();
        for input in &mut inputs {
            input.precomputed_rc = vec![precomputed_layer(0.5, 20.0)];
        }
        let original_inputs = inputs.clone();
        let patch = EnvelopePatch {
            attic_r_add_m2_k_w: Some(0.5),
            floor_r_add_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect("non-slab floor and conditioned-roof patch applies");
        for (index, (id, _, expected_add)) in cases.iter().enumerate() {
            assert_eq!(
                inputs[index].precomputed_rc.len(),
                2,
                "{id} gains one exterior layer"
            );
            assert_eq!(
                inputs[index].precomputed_rc[0].resistance_m2_k_w.to_bits(),
                (*expected_add).to_bits(),
                "{id} receives the expected R addition"
            );
            assert_eq!(
                inputs[index].precomputed_rc[0]
                    .capacitance_kj_m2_k
                    .to_bits(),
                0.0f64.to_bits()
            );
        }
        assert_input_bitwise_eq(&inputs[cases.len()], &original_inputs[cases.len()]);
    }

    #[test]
    fn conditioned_slab_retrofit_preserves_exterior_horizontal_edge_insulation() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        let mut spec = slab_spec(false);
        spec.exterior_horizontal_insulation_r_m2_k_w = 0.8;
        spec.exterior_horizontal_insulation_width_m = 0.9;
        slab.slab_spec = Some(spec);
        let building = test_building(vec![slab.clone()], Vec::new());

        let retrofit = retrofit_conditioned_slab(&building, &slab, &[], 1.0)
            .expect("valid slab retrofit resolves")
            .expect("conditioned slab is targeted");

        let expected_edge = Some(SlabEdgeInsulation {
            extent_m: 0.9,
            r_m2_k_w: 0.8,
        });
        assert_eq!(retrofit.input.horizontal_edge_insulation, expected_edge);
        assert_eq!(retrofit.exterior_horizontal_insulation, expected_edge);
        assert_eq!(retrofit.under_slab_horizontal_insulation, None);
        assert_eq!(
            retrofit.input.whole_slab_insulation_r_m2_k_w, 2.5,
            "whole-slab insulation remains independent of the exterior edge"
        );
        assert!(retrofit.input.vertical_edge_insulation.is_some());
        iso13370_slab_ground(&retrofit.input).expect("updated exterior-edge input validates");
    }

    // -- Window targets ------------------------------------------------------

    #[test]
    fn window_u_factor_updates_thermal_inputs_and_preserves_outdoor_film() {
        let window = boundary(
            "win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut window_input = input(4.0);
        window_input.fallback_r_m2_k_w = 0.3;
        window_input.r_film_interior_m2_k_w = 0.12;
        window_input.r_film_exterior_m2_k_w = 0.037_123_456;
        let preserved_ext = window_input.r_film_exterior_m2_k_w;
        let mut record = window_record("win");

        apply_window_u_factor(&window, &mut window_input, &mut record, 1.8)
            .expect("valid U-factor applies");
        let (r_glass, r_int, _) =
            window_u_factor_decomposition(1.8).expect("decomposition succeeds");
        assert_eq!(window_input.fallback_r_m2_k_w.to_bits(), r_glass.to_bits());
        assert_eq!(
            window_input.r_film_interior_m2_k_w.to_bits(),
            r_int.to_bits()
        );
        assert_eq!(
            window_input.r_film_exterior_m2_k_w.to_bits(),
            preserved_ext.to_bits(),
            "outdoor fenestration keeps the site's combined exterior film"
        );
        assert_eq!(record.u_factor_w_m2_k, Some(1.8));

        let garage_window = boundary(
            "garage-win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Garage,
        );
        let mut garage_input = input(4.0);
        garage_input.r_film_exterior_m2_k_w = 0.099;
        let mut garage_record = window_record("garage-win");
        apply_window_u_factor(&garage_window, &mut garage_input, &mut garage_record, 1.8)
            .expect("non-outdoor window applies");
        let (_, _, r_ext) = window_u_factor_decomposition(1.8).expect("decomposition succeeds");
        assert_eq!(
            garage_input.r_film_exterior_m2_k_w.to_bits(),
            r_ext.to_bits(),
            "non-outdoor fenestration takes the Step-1 exterior film"
        );
    }

    #[test]
    fn window_u_factor_rejects_above_ceiling_and_skylight_boundaries_fail_closed() {
        let window = boundary(
            "win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut input = input(4.0);
        let mut record = window_record("win");
        let original_input = input.clone();
        let original_record = record.clone();
        let err = apply_window_u_factor(
            &window,
            &mut input,
            &mut record,
            hares_physics::solar::MAX_WINDOW_U_W_M2_K.next_up(),
        )
        .expect_err("a U-factor above the Step-1 ceiling is rejected");
        assert!(err.to_string().contains("MAX_WINDOW_U_W_M2_K"));
        let mut no_windows_building = test_building(Vec::new(), Vec::new());
        let err = apply_post_lut_envelope_patch(
            &EnvelopePatch {
                window_u_w_m2_k: Some(hares_physics::solar::MAX_WINDOW_U_W_M2_K.next_up()),
                ..EnvelopePatch::default()
            },
            &mut no_windows_building,
            &mut [],
        )
        .expect_err("an impossible window U target fails even with no windows");
        assert!(err.to_string().contains("MAX_WINDOW_U_W_M2_K"));
        assert_input_bitwise_eq(&input, &original_input);
        assert_eq!(record, original_record);

        let skylight = boundary(
            "skylight",
            BoundaryType::Skylight,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let err = apply_window_u_factor(&skylight, &mut input, &mut record, 1.8)
            .expect_err("skylight boundaries are rejected");
        assert!(err.to_string().contains("Window boundaries only"));
    }

    #[test]
    fn non_outdoor_window_retrofits_update_thermal_but_not_solar_fields() {
        let window = boundary(
            "garage-win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Garage,
        );
        let mut record = window_record("garage-win");
        record.height = Some(WindowHeight::Overhang(1.3));
        record.overhang = OverhangGeometry::new(0.4, 0.1, 1.3);
        let original_record = record.clone();
        let mut building = test_building(vec![window], vec![record]);
        let mut inputs = vec![input(4.0)];
        let patch = EnvelopePatch {
            window_u_w_m2_k: Some(1.8),
            window_shgc: Some(0.2),
            window_exterior_shading_summer: Some(0.3),
            window_exterior_shading_winter: Some(0.4),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.9,
                top_offset_m: 0.2,
                height_m: Some(1.8),
            }),
            ..EnvelopePatch::default()
        };

        apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect("non-outdoor thermal retrofit applies");

        let (_, _, r_ext) = window_u_factor_decomposition(1.8).expect("decomposition succeeds");
        assert_eq!(inputs[0].r_film_exterior_m2_k_w.to_bits(), r_ext.to_bits());
        assert_eq!(building.windows[0].u_factor_w_m2_k, Some(1.8));
        assert_eq!(building.windows[0].shgc, original_record.shgc);
        assert_eq!(
            building.windows[0].exterior_shading_summer,
            original_record.exterior_shading_summer
        );
        assert_eq!(
            building.windows[0].exterior_shading_winter,
            original_record.exterior_shading_winter
        );
        assert_eq!(building.windows[0].overhang, original_record.overhang);
        assert_eq!(building.windows[0].height, original_record.height);
    }

    #[test]
    fn window_optical_patch_updates_shgc_shading_and_overhang_geometry() {
        let mut record = window_record("win");
        record.height = Some(WindowHeight::Overhang(1.3));
        let patch = EnvelopePatch {
            window_shgc: Some(0.32),
            window_exterior_shading_summer: Some(0.6),
            window_exterior_shading_winter: Some(0.85),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.8,
                top_offset_m: 0.2,
                height_m: None,
            }),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &patch).expect("optical patch applies");
        assert_eq!(record.shgc, Some(0.32));
        assert_eq!(record.exterior_shading_summer, 0.6);
        assert_eq!(record.exterior_shading_winter, 0.85);
        let geometry = record.overhang.expect("overhang installed");
        let expected = OverhangGeometry::new(0.8, 0.2, 1.3).expect("valid geometry");
        assert_eq!(geometry.depth_m().to_bits(), expected.depth_m().to_bits());
        assert_eq!(
            geometry.top_offset_m().to_bits(),
            expected.top_offset_m().to_bits()
        );
        assert_eq!(geometry.height_m().to_bits(), expected.height_m().to_bits());
        assert_eq!(
            geometry.sky_dome_factor().to_bits(),
            expected.sky_dome_factor().to_bits()
        );
        assert_eq!(
            record.height,
            Some(WindowHeight::Overhang(1.3)),
            "absent height_m preserves the existing aperture height"
        );

        let override_patch = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 1.1,
                top_offset_m: 0.1,
                height_m: Some(1.6),
            }),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &override_patch)
            .expect("overhang replacement applies");
        let replaced = record.overhang.expect("overhang replaced");
        assert_eq!(replaced.depth_m().to_bits(), 1.1f64.to_bits());
        assert_eq!(replaced.height_m().to_bits(), 1.6f64.to_bits());
        assert_eq!(record.height.map(WindowHeight::metres), Some(1.6));

        let clear_patch = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch::default()),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &clear_patch).expect("clear overhang applies");
        assert_eq!(record.overhang, None);
        assert_eq!(
            record.height.map(WindowHeight::metres),
            Some(1.6),
            "clearing the overhang preserves the aperture height"
        );
    }

    #[test]
    fn window_overhang_install_without_existing_height_uses_the_default_height() {
        let mut record = window_record("win");
        let patch = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.5,
                top_offset_m: 0.0,
                height_m: None,
            }),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &patch).expect("overhang installs");
        let geometry = record.overhang.expect("overhang installed");
        assert_eq!(
            geometry.height_m().to_bits(),
            NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M.to_bits()
        );
        assert_eq!(record.height, None);
    }

    #[test]
    fn overhang_changes_update_height_provenance_without_losing_aperture_height() {
        let aperture_height_m = 2.25;
        let mut record = window_record("win");
        record.height = Some(WindowHeight::NonPositiveOverhang(aperture_height_m));
        let install = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.8,
                top_offset_m: 0.1,
                height_m: None,
            }),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &install).expect("overhang installs");
        assert_eq!(
            record.overhang.expect("overhang installed").height_m(),
            aperture_height_m
        );
        assert_eq!(
            record.height,
            Some(WindowHeight::Overhang(aperture_height_m)),
            "a positive-depth retrofit must make the existing aperture visible to surface geometry"
        );

        let clear = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch::default()),
            ..EnvelopePatch::default()
        };
        apply_window_optical_patch(&mut record, &clear).expect("overhang clears");
        assert!(record.overhang.is_none());
        assert_eq!(
            record.height,
            Some(WindowHeight::NonPositiveOverhang(aperture_height_m)),
            "clearing must retain the aperture while restoring its no-overhang provenance"
        );
        assert_eq!(
            record.height.map(WindowHeight::metres),
            Some(aperture_height_m)
        );
    }

    // -- Infiltration and patch wiring ---------------------------------------

    #[test]
    fn ach50_retrofit_clears_every_competing_infiltration_field() {
        let mut building = test_building(Vec::new(), Vec::new());
        building.infiltration_ach50 = Some(5.0);
        building.infiltration_cfm50 = Some(1500.0);
        building.infiltration_ela_cm2 = Some(800.0);
        building.infiltration_constant_ach = Some(0.5);
        building.infiltration_ach_natural = Some(0.3);
        building.infiltration_cfm_natural = Some(90.0);
        let original = building.clone();

        let patch = EnvelopePatch {
            ach50_new: Some(1.5),
            ..EnvelopePatch::default()
        };
        apply_post_lut_envelope_patch(&patch, &mut building, &mut [])
            .expect("ach50 target applies");
        assert_eq!(building.infiltration_ach50, Some(1.5));
        assert_eq!(building.infiltration_cfm50, None);
        assert_eq!(building.infiltration_ela_cm2, None);
        assert_eq!(building.infiltration_constant_ach, None);
        assert_eq!(building.infiltration_ach_natural, None);
        assert_eq!(building.infiltration_cfm_natural, None);
        assert_eq!(original.infiltration_cfm50, Some(1500.0));

        let err = apply_ach50_retrofit(&mut building, 0.0).expect_err("zero ach50 fails");
        assert!(err.to_string().contains("ach50_new"));
    }

    #[test]
    fn post_lut_patch_targets_only_the_matching_boundaries_and_leaves_skylights_untouched() {
        let mut attic_floor = boundary(
            "attic-floor",
            BoundaryType::Floor,
            ZoneType::Conditioned,
            ZoneType::Attic,
        );
        attic_floor.tilt_deg = Some(0.0);
        let wall = boundary(
            "wall",
            BoundaryType::Wall,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let garage_roof = boundary(
            "garage-roof",
            BoundaryType::Roof,
            ZoneType::Garage,
            ZoneType::Outdoor,
        );
        let partition = boundary(
            "partition",
            BoundaryType::Wall,
            ZoneType::Conditioned,
            ZoneType::Conditioned,
        );
        let window = boundary(
            "win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let skylight = boundary(
            "sky",
            BoundaryType::Skylight,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let door = boundary(
            "steel-door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let building = test_building(
            vec![
                attic_floor,
                wall,
                garage_roof,
                partition,
                window,
                skylight,
                door,
            ],
            vec![window_record("win")],
        );
        let mut building = building;
        building.skylights = vec![window_record("sky")];
        let mut inputs: Vec<BoundaryInput> =
            building.boundaries.iter().map(|_| input(10.0)).collect();
        inputs[0].precomputed_rc = vec![precomputed_layer(0.5, 20.0)];
        inputs[1].precomputed_rc = vec![precomputed_layer(0.5, 20.0)];
        inputs[3].precomputed_rc = vec![precomputed_layer(0.5, 20.0)];
        inputs[4].r_film_exterior_m2_k_w = 0.041;
        inputs[5].r_film_exterior_m2_k_w = 0.041;
        inputs[6].precomputed_rc = vec![precomputed_layer(0.2, 8.0)];
        let original_inputs = inputs.clone();
        let original_building = building.clone();
        let original_skylight = building.skylights[0].clone();

        let patch = EnvelopePatch {
            attic_r_add_m2_k_w: Some(1.2),
            wall_r_mult: Some(2.0),
            window_u_w_m2_k: Some(1.8),
            window_shgc: Some(0.3),
            window_exterior_shading_summer: Some(0.55),
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.7,
                top_offset_m: 0.15,
                height_m: Some(1.4),
            }),
            door_u_w_m2_k: Some(4.0),
            ach50_new: Some(2.0),
            ..EnvelopePatch::default()
        };
        apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect("compound patch applies");

        assert_eq!(inputs[0].precomputed_rc.len(), 2);
        assert_eq!(
            inputs[0].precomputed_rc[0].resistance_m2_k_w.to_bits(),
            1.2f64.to_bits()
        );
        assert_eq!(
            inputs[1].precomputed_rc[0].resistance_m2_k_w.to_bits(),
            1.0f64.to_bits()
        );
        assert_input_bitwise_eq(&inputs[2], &original_inputs[2]);
        assert_input_bitwise_eq(&inputs[3], &original_inputs[3]);

        let (r_glass, r_int, _) =
            window_u_factor_decomposition(1.8).expect("decomposition succeeds");
        assert_eq!(inputs[4].fallback_r_m2_k_w.to_bits(), r_glass.to_bits());
        assert_eq!(inputs[4].r_film_interior_m2_k_w.to_bits(), r_int.to_bits());
        assert_eq!(
            inputs[4].r_film_exterior_m2_k_w.to_bits(),
            0.041f64.to_bits()
        );
        assert_eq!(building.windows[0].u_factor_w_m2_k, Some(1.8));
        assert_eq!(building.windows[0].shgc, Some(0.3));
        assert_eq!(building.windows[0].exterior_shading_summer, 0.55);
        assert_eq!(
            building.windows[0]
                .overhang
                .expect("overhang installed")
                .depth_m()
                .to_bits(),
            0.7f64.to_bits()
        );

        // The skylight boundary input and its window record stay bit-for-bit
        // untouched by every window field.
        assert_input_bitwise_eq(&inputs[5], &original_inputs[5]);
        assert_eq!(building.skylights[0], original_skylight);

        let door_target = 1.0 / 4.0 - standard_films(&building.boundaries[6]);
        assert_close(
            inputs[6].precomputed_rc[0].resistance_m2_k_w,
            door_target,
            "door input reaches the target material resistance",
        );
        assert_eq!(
            inputs[6].precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
            original_inputs[6].precomputed_rc[0]
                .capacitance_kj_m2_k
                .to_bits()
        );
        assert_eq!(building.infiltration_ach50, Some(2.0));
        assert_eq!(building.infiltration_constant_ach, None);
        assert_eq!(original_building.infiltration_constant_ach, Some(0.0));
    }

    #[test]
    fn neutral_patch_short_circuits_without_touching_building_or_inputs() {
        let mut wall = boundary(
            "wall",
            BoundaryType::Wall,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        wall.assembly_r_value_m2_k_w = Some(3.0);
        let mut building = test_building(vec![wall], Vec::new());
        let mut inputs = vec![input(10.0)];
        inputs[0].precomputed_rc = vec![precomputed_layer(1.0, 12.0)];
        let original_building = building.clone();
        let original_input = inputs[0].clone();

        let patch = EnvelopePatch {
            attic_r_add_m2_k_w: Some(0.0),
            wall_r_mult: Some(1.0),
            floor_r_add_m2_k_w: Some(0.0),
            ..EnvelopePatch::default()
        };
        assert!(patch.is_no_op());
        let retrofits = apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect("neutral patch short-circuits");
        assert!(retrofits.is_empty());
        assert_eq!(building, original_building);
        assert_input_bitwise_eq(&inputs[0], &original_input);
    }

    #[test]
    fn post_lut_patch_rejects_misaligned_inputs_and_missing_window_records() {
        let wall = boundary(
            "wall",
            BoundaryType::Wall,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let window = boundary(
            "win",
            BoundaryType::Window,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut building = test_building(vec![wall.clone()], Vec::new());
        let patch = EnvelopePatch {
            wall_r_mult: Some(1.5),
            ..EnvelopePatch::default()
        };
        let err = apply_post_lut_envelope_patch(&patch, &mut building, &mut [])
            .expect_err("misaligned inputs fail closed");
        assert!(err.to_string().contains("boundary inputs"));

        let mut window_building = test_building(vec![window], Vec::new());
        let mut window_inputs = vec![input(4.0)];
        let window_patch = EnvelopePatch {
            window_shgc: Some(0.3),
            ..EnvelopePatch::default()
        };
        let err =
            apply_post_lut_envelope_patch(&window_patch, &mut window_building, &mut window_inputs)
                .expect_err("a targeted window without a window record fails closed");
        assert!(err.to_string().contains("no Window record"));
        assert_input_bitwise_eq(&window_inputs[0], &input(4.0));

        let mut wall_inputs = vec![input(10.0)];
        let original_wall_input = wall_inputs[0].clone();
        let invalid_wall_patch = EnvelopePatch {
            wall_r_mult: Some(0.0),
            ..EnvelopePatch::default()
        };
        let err =
            apply_post_lut_envelope_patch(&invalid_wall_patch, &mut building, &mut wall_inputs)
                .expect_err("an invalid wall multiplier fails closed on the wall fixture");
        assert!(err.to_string().contains("wall_r_mult"));
        assert_input_bitwise_eq(&wall_inputs[0], &original_wall_input);
    }

    #[test]
    fn failed_post_lut_patch_leaves_the_building_and_inputs_unchanged() {
        let wall = boundary(
            "wall",
            BoundaryType::Wall,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let door = boundary(
            "door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut building = test_building(vec![wall, door], Vec::new());
        let mut inputs = vec![input(10.0), input(2.0)];
        inputs[0].precomputed_rc = vec![precomputed_layer(1.0, 20.0)];
        inputs[1].precomputed_rc = vec![precomputed_layer(0.1, 4.0)];
        let original_building = building.clone();
        let original_inputs = inputs.clone();
        let patch = EnvelopePatch {
            wall_r_mult: Some(2.0),
            door_r_m2_k_w: Some(standard_films(&building.boundaries[1])),
            ..EnvelopePatch::default()
        };
        let err = apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect_err("a door target at the films fails the whole patch");
        assert!(err.to_string().contains("at or below"));
        assert_eq!(building, original_building);
        for (actual, expected) in inputs.iter().zip(&original_inputs) {
            assert_input_bitwise_eq(actual, expected);
        }
    }

    #[test]
    fn slab_retrofit_is_returned_by_the_post_lut_patch_and_replaces_slab_layers() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(slab_spec(true));
        let mut building = test_building(vec![slab], Vec::new());
        let mut inputs = vec![input(100.0)];
        let patch = EnvelopePatch {
            floor_r_add_m2_k_w: Some(1.5),
            ..EnvelopePatch::default()
        };
        let retrofits = apply_post_lut_envelope_patch(&patch, &mut building, &mut inputs)
            .expect("slab patch applies");
        assert_eq!(retrofits.len(), 1);
        let (index, retrofit) = &retrofits[0];
        assert_eq!(*index, 0);
        assert_eq!(
            retrofit.input.whole_slab_insulation_r_m2_k_w.to_bits(),
            1.5f64.to_bits()
        );
        assert_eq!(inputs[0].precomputed_rc.len(), retrofit.layers.len());
        assert_eq!(
            inputs[0].precomputed_rc[0].resistance_m2_k_w.to_bits(),
            1.5f64.to_bits()
        );
        assert_eq!(
            inputs[0].precomputed_rc[0].capacitance_kj_m2_k.to_bits(),
            0.0f64.to_bits()
        );
    }

    #[test]
    fn overhang_height_override_survives_composition_and_clear_like_sequential_application() {
        let patch_override = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.8,
                top_offset_m: 0.1,
                height_m: Some(1.6),
            }),
            ..EnvelopePatch::default()
        };
        let patch_replace_without_height = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 1.0,
                top_offset_m: 0.1,
                height_m: None,
            }),
            ..EnvelopePatch::default()
        };

        let mut sequential = window_record("win");
        apply_window_optical_patch(&mut sequential, &patch_override).expect("override installs");
        apply_window_optical_patch(&mut sequential, &patch_replace_without_height)
            .expect("replacement installs");

        let mut composed_window = window_record("win");
        let composed = patch_override
            .compose(&patch_replace_without_height)
            .expect("patches compose");
        apply_window_optical_patch(&mut composed_window, &composed).expect("composed installs");

        assert_eq!(
            composed_window.height, sequential.height,
            "a second overhang target without height_m must keep the earlier aperture height"
        );
        assert_eq!(
            composed_window
                .overhang
                .expect("overhang")
                .height_m()
                .to_bits(),
            sequential.overhang.expect("overhang").height_m().to_bits(),
            "composed overhang geometry height must match sequential application"
        );

        let clear = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch::default()),
            ..EnvelopePatch::default()
        };
        let mut sequential_clear = window_record("win");
        apply_window_optical_patch(&mut sequential_clear, &patch_override)
            .expect("override installs");
        apply_window_optical_patch(&mut sequential_clear, &clear).expect("clear applies");

        let mut composed_clear_window = window_record("win");
        let composed_clear = patch_override.compose(&clear).expect("clear composes");
        apply_window_optical_patch(&mut composed_clear_window, &composed_clear)
            .expect("composed clear applies");
        assert_eq!(composed_clear_window.overhang, None);
        assert_eq!(
            composed_clear_window.height, sequential_clear.height,
            "clearing through a composed overlay must preserve the same aperture as sequential clearing"
        );

        let patch_without_overhang = EnvelopePatch {
            window_shgc: Some(0.3),
            ..EnvelopePatch::default()
        };
        let patch_install = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.7,
                top_offset_m: 0.15,
                height_m: Some(1.8),
            }),
            ..EnvelopePatch::default()
        };
        let mut sequential_install = window_record("win");
        apply_window_optical_patch(&mut sequential_install, &patch_without_overhang)
            .expect("a non-overhang patch applies");
        apply_window_optical_patch(&mut sequential_install, &patch_install)
            .expect("an overhang installs onto an empty window");

        let mut composed_install_window = window_record("win");
        let composed_install = patch_without_overhang
            .compose(&patch_install)
            .expect("an install patch composes onto a base without an overhang");
        apply_window_optical_patch(&mut composed_install_window, &composed_install)
            .expect("the composed install applies");
        assert_eq!(
            composed_install_window.overhang, sequential_install.overhang,
            "installing an overhang onto an empty window must match sequential application"
        );
        assert_eq!(composed_install_window.height, sequential_install.height);
        assert_eq!(
            composed_install_window.height,
            Some(WindowHeight::Configured(1.8)),
            "installing an overhang with height_m must configure the aperture height"
        );

        let patch_height_override_2 = EnvelopePatch {
            window_overhang: Some(WindowOverhangPatch {
                depth_m: 0.9,
                top_offset_m: 0.15,
                height_m: Some(2.4),
            }),
            ..EnvelopePatch::default()
        };
        let mut sequential_height = window_record("win");
        apply_window_optical_patch(&mut sequential_height, &patch_override)
            .expect("the first height override installs");
        apply_window_optical_patch(&mut sequential_height, &patch_height_override_2)
            .expect("the later height override installs");

        let mut composed_height_window = window_record("win");
        let composed_height = patch_override
            .compose(&patch_height_override_2)
            .expect("a later height override composes over an earlier one");
        apply_window_optical_patch(&mut composed_height_window, &composed_height)
            .expect("the composed height replacement applies");
        assert_eq!(composed_height_window.height, sequential_height.height);
        assert_eq!(
            composed_height_window
                .overhang
                .expect("overhang")
                .height_m()
                .to_bits(),
            sequential_height
                .overhang
                .expect("overhang")
                .height_m()
                .to_bits(),
            "composed overhang height must match sequential application"
        );
        assert_eq!(
            composed_height_window
                .overhang
                .expect("overhang")
                .height_m()
                .to_bits(),
            2.4f64.to_bits(),
            "the later overhang height must win over the earlier override"
        );
    }

    #[test]
    fn door_target_uses_standard_rating_films_for_real_converted_door_inputs() {
        use hares_physics::film_coefficients::{
            AirFilmBoundaryType, StandardAirFilmBoundary, SurfaceRoughness, ZoneLabel,
            film_resistances, standard_combined_air_film_r,
        };

        let (r_int_garage, _) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Garage,
            3.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        let garage_door = boundary(
            "garage-door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Garage,
        );
        let mut garage_input = input(2.0);
        garage_input.r_film_interior_m2_k_w = r_int_garage;
        garage_input.r_film_exterior_m2_k_w = r_int_garage;
        let garage_patch = EnvelopePatch {
            door_u_w_m2_k: Some(2.0),
            ..EnvelopePatch::default()
        };
        let garage_target = door_target_material_resistance(&garage_door, &garage_patch)
            .expect("a U-2.0 garage service door target is physically representable")
            .expect("a door target is present");
        let garage_standard_films = standard_combined_air_film_r(StandardAirFilmBoundary {
            boundary_type: AirFilmBoundaryType::Door,
            tilt_deg: 90.0,
            floor_or_ceiling: None,
            exterior_adjacent: false,
        });
        assert_close(
            garage_target,
            1.0 / 2.0 - garage_standard_films,
            "garage door target subtracts the inter-zone standard rating film sum",
        );
        let mut garage_applied = garage_input.clone();
        assert!(
            apply_door_retrofit(&garage_door, &mut garage_applied, &garage_patch)
                .expect("real converted garage door input scales")
        );
        assert_close(
            garage_applied.fallback_r_m2_k_w,
            garage_target,
            "real converted garage door input reaches the target material resistance",
        );

        let (r_int_out, r_ext_out) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            3.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        let outdoor_door = boundary(
            "outdoor-door",
            BoundaryType::Door,
            ZoneType::Conditioned,
            ZoneType::Outdoor,
        );
        let mut outdoor_input = input(2.0);
        outdoor_input.r_film_interior_m2_k_w = r_int_out;
        outdoor_input.r_film_exterior_m2_k_w = r_ext_out;
        let metal_patch = EnvelopePatch {
            door_u_w_m2_k: Some(6.0),
            ..EnvelopePatch::default()
        };
        let outdoor_target = door_target_material_resistance(&outdoor_door, &metal_patch)
            .expect("a U-6.0 outdoor metal door target is physically representable")
            .expect("a door target is present");
        let outdoor_standard_films = standard_combined_air_film_r(StandardAirFilmBoundary {
            boundary_type: AirFilmBoundaryType::Door,
            tilt_deg: 90.0,
            floor_or_ceiling: None,
            exterior_adjacent: true,
        });
        assert_close(
            outdoor_target,
            1.0 / 6.0 - outdoor_standard_films,
            "outdoor door target subtracts the outdoor standard rating film sum",
        );
        let mut outdoor_applied = outdoor_input.clone();
        assert!(
            apply_door_retrofit(&outdoor_door, &mut outdoor_applied, &metal_patch)
                .expect("real converted outdoor door input scales")
        );
        assert_close(
            outdoor_applied.fallback_r_m2_k_w,
            outdoor_target,
            "real converted outdoor metal door input reaches the target material resistance",
        );
    }

    #[test]
    fn sequential_slab_retrofits_accumulate_floor_r_additions_like_composed_patch() {
        let mut slab = boundary(
            "slab",
            BoundaryType::Slab,
            ZoneType::Conditioned,
            ZoneType::Ground,
        );
        slab.area_m2 = 100.0;
        slab.tilt_deg = Some(180.0);
        slab.slab_spec = Some(slab_spec(true));

        let first = EnvelopePatch {
            floor_r_add_m2_k_w: Some(1.5),
            ..EnvelopePatch::default()
        };
        let second = EnvelopePatch {
            floor_r_add_m2_k_w: Some(1.0),
            ..EnvelopePatch::default()
        };
        let composed = first.compose(&second).expect("slab patches compose");

        let mut seq_building = test_building(vec![slab.clone()], Vec::new());
        let mut seq_inputs = vec![input(100.0)];
        apply_post_lut_envelope_patch(&first, &mut seq_building, &mut seq_inputs)
            .expect("first slab patch applies");
        let seq_retrofits =
            apply_post_lut_envelope_patch(&second, &mut seq_building, &mut seq_inputs)
                .expect("second slab patch applies");

        let mut comp_building = test_building(vec![slab], Vec::new());
        let mut comp_inputs = vec![input(100.0)];
        let comp_retrofits =
            apply_post_lut_envelope_patch(&composed, &mut comp_building, &mut comp_inputs)
                .expect("composed slab patch applies");

        assert_eq!(seq_retrofits.len(), 1);
        assert_eq!(comp_retrofits.len(), 1);
        assert_close(
            seq_retrofits[0].1.input.whole_slab_insulation_r_m2_k_w,
            2.5,
            "sequential slab additions must accumulate whole-slab insulation",
        );
        assert_eq!(
            seq_retrofits[0]
                .1
                .input
                .whole_slab_insulation_r_m2_k_w
                .to_bits(),
            comp_retrofits[0]
                .1
                .input
                .whole_slab_insulation_r_m2_k_w
                .to_bits()
        );
        assert_input_bitwise_eq(&seq_inputs[0], &comp_inputs[0]);
    }

    #[test]
    fn material_r_add_preserves_fit_exceedance_and_massless_layer_assembly() {
        let zone_caps = vec![1.0e6];

        let mut band_limited = input(12.0);
        band_limited.material_layers = vec![LayerInput {
            thickness_m: 0.15,
            conductivity_w_m_k: 0.075,
            density_kg_m3: 2400.0,
            specific_heat_j_kg_k: 880.0,
            area_m2: 12.0,
        }];
        let (_, baseline_diag) = assemble_building_rc(
            std::slice::from_ref(&band_limited),
            1,
            &zone_caps,
            InteriorLwrMethod::ScriptF,
        )
        .expect("baseline band-limited assembly succeeds");
        assert_eq!(baseline_diag.reduction_fit_exceedance_count, 1);

        prepend_opaque_r_add(&mut band_limited, 1.25)
            .expect("adding exterior R to a band-limited material boundary succeeds");
        let (_, patched_diag) = assemble_building_rc(
            std::slice::from_ref(&band_limited),
            1,
            &zone_caps,
            InteriorLwrMethod::ScriptF,
        )
        .expect("patched band-limited assembly succeeds");
        assert_eq!(
            patched_diag.reduction_fit_exceedance_count, 1,
            "adding exterior R must keep the material boundary's fit exceedance diagnostic"
        );
        assert!(
            !band_limited.material_layers.is_empty() && band_limited.precomputed_rc.is_empty(),
            "adding exterior R must keep physical material layers on the material path"
        );

        let mut massless = input(12.0);
        massless.material_layers = vec![LayerInput {
            thickness_m: 0.10,
            conductivity_w_m_k: 0.04,
            density_kg_m3: 0.0,
            specific_heat_j_kg_k: 0.0,
            area_m2: 12.0,
        }];
        let (baseline_rc, baseline_massless_diag) = assemble_building_rc(
            std::slice::from_ref(&massless),
            1,
            &zone_caps,
            InteriorLwrMethod::ScriptF,
        )
        .expect("baseline massless material layer assembles");
        assert_eq!(baseline_massless_diag.boundaries[0].n_rc_nodes, 1);

        prepend_opaque_r_add(&mut massless, 1.25).expect(
            "adding exterior R must preserve a massless material layer that live assembly accepts",
        );
        let (patched_rc, patched_massless_diag) = assemble_building_rc(
            std::slice::from_ref(&massless),
            1,
            &zone_caps,
            InteriorLwrMethod::ScriptF,
        )
        .expect("patched massless material layer assembles");
        assert_eq!(
            patched_massless_diag.boundaries[0].n_rc_nodes,
            baseline_massless_diag.boundaries[0].n_rc_nodes
        );
        assert_eq!(
            patched_rc.node_capacitances.len(),
            baseline_rc.node_capacitances.len()
        );
    }
}
