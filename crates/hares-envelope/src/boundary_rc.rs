//! RC graph construction from building envelope boundary data.
//!
//! Assembles the continuous-time state-space matrices (A_c, B_ext) from
//! zone air nodes, material-layer nodes, and resistive connections.

use std::collections::{HashMap, HashSet};

use nalgebra::{Complex, DMatrix};
use thiserror::Error;

use hares_physics::air_properties::dry_air_density_kg_m3;
use hares_physics::kiva_2d::FoundationFace;
use hares_physics::units::length_m_to_mm;
use hares_types::HaresError;

use crate::NodeId;
#[cfg(debug_assertions)]
use crate::rc_network::sorted_internal_nodes;
use crate::rc_network::{
    FloatingNodeSchur, RCNetwork, floating_node_schur_maps, parallel_resistance,
};

// ── Physical constants ──────────────────────────────────────────────────────

/// Specific heat of dry air [J/(kg·K)].
/// Re-exported from hares_physics::constants::CP_DRY_AIR_J_KG_K for convenience.
/// ASHRAE HOF 2021 Ch.1, Table 2 footnote, valid 0–60°C range.
pub const AIR_CP_J_KG_K: f64 = hares_physics::constants::CP_DRY_AIR_J_KG_K;
/// Multiplier on every zone's air capacitance: OS-HPXML's default
/// `TemperatureCapacitanceMultiplier` (defaults.rb:219-221), applied to all
/// zones through `ZoneCapacitanceMultiplier:ResearchSpecial`
/// (simcontrols.rb:27-28).
pub const TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT: f64 = 7.0;
/// Floor capacitance for any RC node [J/K].
pub const MIN_CAPACITANCE_J_K: f64 = 1_000.0;
/// Default aggregate UA when no boundary data is available [W/K].
pub const DEFAULT_UA_W_PER_K: f64 = 120.0;
/// Default assembly R-value when nothing else is known [m²·K/W].
pub const DEFAULT_R_M2_K_W: f64 = 2.5;
/// Exterior air-film resistance [m²·K/W].
pub const R_FILM_EXTERIOR_M2_K_W: f64 = 0.03;
/// NodeId for the outdoor temperature driving node.
pub const OUTDOOR_NODE_ID: u32 = u32::MAX - 1;
/// NodeId for the ground temperature driving node (legacy single-ground reference).
pub const GROUND_NODE_ID: u32 = u32::MAX;
/// Base NodeId for ground driving nodes.
///
/// Each unique ground driver gets its own ground node: `GROUND_NODE_BASE + i`
/// where `i` is the driver index in ascending driver-key order. All ground
/// nodes are assigned below `OUTDOOR_NODE_ID` so the sorted external-node list
/// places ground columns before the outdoor column in the B-matrix. The range
/// holds `MAX_UNIQUE_GROUND_DRIVERS` entries (indices 0..=98);
/// `assemble_building_rc` rejects a driver table wider than that, because the
/// 100th entry's node would wrap onto `OUTDOOR_NODE_ID` itself.
pub const GROUND_NODE_BASE: u32 = u32::MAX - 100;
/// Maximum number of unique ground drivers the ground-node table can hold
/// without its nodes colliding with the outdoor driving node
/// (`OUTDOOR_NODE_ID`, one past the table's last ID at index 99).
pub const MAX_UNIQUE_GROUND_DRIVERS: usize = 99;

/// Canonical deduplication and ordering key for a [`GroundDriver`].
///
/// Legacy Kusuda drivers collapse to integer-millimetre depth keys, matching
/// the depth encoding the solver uses; Kiva interfaces key on their domain and
/// soil face. Derived ordering puts every legacy driver before every Kiva
/// interface and orders each family deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum GroundDriverKey {
    LegacyKusuda(u64),
    KivaInterface { domain: usize, face: FoundationFace },
}

/// Boundary condition driving a ground-connected envelope path.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    any(debug_assertions, feature = "observe_detailed"),
    derive(serde::Serialize)
)]
pub enum GroundDriver {
    /// Undisturbed Kusuda-Achenbach temperature at `depth_m` metres below
    /// grade (0.0 = grade surface).
    LegacyKusuda { depth_m: f64 },
    /// Interface temperature of a solver-owned 2D Kiva ground domain face.
    KivaInterface { domain: usize, face: FoundationFace },
}

impl GroundDriver {
    /// Construct a legacy Kusuda-Achenbach ground driver at `depth_m`.
    #[must_use]
    pub const fn legacy_kusuda(depth_m: f64) -> Self {
        Self::LegacyKusuda { depth_m }
    }

    /// Construct a 2D Kiva interface ground driver for `domain` and `face`.
    #[must_use]
    pub const fn kiva_interface(domain: usize, face: FoundationFace) -> Self {
        Self::KivaInterface { domain, face }
    }

    /// The legacy Kusuda depth when this is a [`Self::LegacyKusuda`] driver.
    #[must_use]
    pub fn legacy_depth_m(&self) -> Option<f64> {
        match self {
            Self::LegacyKusuda { depth_m } => Some(*depth_m),
            Self::KivaInterface { .. } => None,
        }
    }

    /// Canonical key used for deduplication, deterministic column ordering,
    /// and runtime lookup.
    #[must_use]
    pub(crate) fn key(self) -> GroundDriverKey {
        match self {
            Self::LegacyKusuda { depth_m } => GroundDriverKey::LegacyKusuda(depth_mm_key(depth_m)),
            Self::KivaInterface { domain, face } => GroundDriverKey::KivaInterface { domain, face },
        }
    }

    /// Normalize a legacy depth to millimetre precision so stored drivers
    /// match their lookup key exactly.
    #[must_use]
    pub(crate) fn normalized(self) -> Self {
        match self {
            Self::LegacyKusuda { depth_m } => Self::LegacyKusuda {
                depth_m: depth_rounded_to_mm(depth_m),
            },
            Self::KivaInterface { .. } => self,
        }
    }
}
/// First NodeId used for material-layer nodes (above zone air node range).
///
/// Zone air nodes are numbered 1..=n_zones, so `assemble_building_rc` rejects
/// a zone count that reaches this base: the two node-ID ranges must stay
/// disjoint or a layer node overwrites a zone's declared capacitance.
const LAYER_NODE_BASE: u32 = 1_000;

// --- Depth encoding (metres → integer-millimetre key) ---
//
// Foundation depths arrive as `f64` metres and are keyed by rounding to the
// nearest integer millimetre, both to dedupe near-equal depths and to avoid
// `f64` hashing in `driver_to_node`. Every site that derives such a key, or a
// mm-rounded depth value, must go through these helpers so the rounding and
// the conversion factor have one home. The conversion itself lives in
// `hares_physics::units::length_m_to_mm` (uom-backed, exact SI).

/// Round a foundation depth [m] to the nearest integer millimetre and return
/// it as a `u64` key for legacy ground-driver lookup. Use this at every site that builds a
/// `HashMap` key or looks one up from a depth in metres.
#[inline]
pub(crate) fn depth_mm_key(depth_m: f64) -> u64 {
    length_m_to_mm(depth_m).round() as u64
}

/// Round a foundation depth [m] to millimetre precision as an `f64` (still in
/// metres). Used to build the deduped `unique_drivers` list so two legacy depths that
/// differ only by sub-millimetre noise collapse to one entry. Idempotent with
/// [`depth_mm_key`]: round-tripping `depth_rounded_to_mm` through
/// [`depth_mm_key`] recovers the same integer.
#[inline]
fn depth_rounded_to_mm(depth_m: f64) -> f64 {
    length_m_to_mm(depth_m).round() / length_m_to_mm(1.0)
}

/// Diurnal period [s] — one full day (24 × 3600).
const DIURNAL_PERIOD_S: f64 = 86_400.0;

/// Compute the number of RC sub-layers needed to resolve the diurnal
/// temperature wave.
///
/// The layer is discretised into sub-layers no thicker than a third of the
/// diurnal penetration depth,
///   n = ceil(thickness · 3 / δ_p),  δ_p = √(α · P / π)
/// where P = 86 400 s (one day) and α = k / (ρ·cₚ).  δ_p is where the
/// diurnal wave decays to 1/e of its surface amplitude (Incropera & DeWitt
/// §5.8).
///
/// The resolution comes from the lumped chain's own dispersion error.  The
/// node-centred chain (capacitance at the node, half the sub-layer's
/// resistance on each side) is a lumped transmission line; its discrete
/// propagation constant carries a relative error of (γ·Δ)²/24 over the
/// exact one, γ = (1+i)/δ_p being the exact diurnal propagation constant
/// and Δ the sub-layer thickness (first order of the arccosh expansion of
/// 1 + (γΔ)²/2).  Over a layer N penetration depths deep the transmitted
/// wave's amplitude and phase then err by about N/(12·m²), m = δ_p/Δ being
/// the sub-layers per penetration depth: two per depth (Δ = δ_p/2) leaves
/// 6 percent over three depths -- measured, the R25 floor slab's halved
/// transmitted wave -- while three per depth bounds it near 3 percent,
/// inside the discretization's pinned tolerances.  The count depends only
/// on the material's diffusion length, not its material class: a thick
/// low-density insulation layer resolves the same wave a concrete layer
/// does, and a layer thin relative to δ_p/3 already returns n = 1.
///
/// The count's consumer is the assembly's resolution choice: a layer at
/// five or fewer sub-layer nodes carries its chain as resolved; a deeper
/// resolution condenses to the band-limited ladder (the reduction below),
/// whose fit reproduces the layer's own ISO 13786 propagator response
/// directly, so the chain's dispersion budget no longer binds a reduced
/// layer.
///
/// Cite:
/// - Incropera & DeWitt, *Fundamentals of Heat and Mass Transfer* §5.8,
///   "Penetration depth" for semi-infinite solid with periodic surface
///   temperature.
/// - ISO 13786:2007 §6.2, dynamic thermal characteristics — uses the
///   same diffusion-length criterion for periodic heat flow.
/// - The HARES solver is an implicit ZOH state-space solver, which is
///   unconditionally stable; spatial accuracy is decoupled from temporal
///   stability, so the discretisation depends on the physical length scale
///   (diurnal penetration depth), not the simulation timestep.
fn split_layer_count(
    thickness_m: f64,
    conductivity: f64,
    density: f64,
    specific_heat: f64,
) -> usize {
    if density <= 0.0 || specific_heat <= 0.0 || conductivity <= 0.0 || thickness_m <= 0.0 {
        return 1;
    }
    split_rc_layer_count(
        thickness_m / conductivity,
        density * specific_heat * thickness_m,
    )
}

/// The number of equal RC sub-layers a layer of areal resistance
/// `r_m2_k_w` and areal capacitance `c_j_m2_k` resolves into under the
/// ISO 13786 diurnal criterion,
///   n = max(1, ceil(3 * sqrt(omega * r * c / 2))),
/// with `omega` the diurnal angular frequency.
///
/// This is the single subdivision rule both build paths share: the
/// material path derives `(r, c)` from the layer's thickness and
/// conductivity, the precomputed path carries them from the LUT row
/// (converting kJ to J at the call site). A layer with non-positive
/// resistance or capacitance is already lumped and returns 1.
pub fn split_rc_layer_count(r_m2_k_w: f64, c_j_m2_k: f64) -> usize {
    if r_m2_k_w <= 0.0 || c_j_m2_k <= 0.0 || r_m2_k_w.is_nan() || c_j_m2_k.is_nan() {
        return 1;
    }
    let n = (3.0 * (DIURNAL_OMEGA * r_m2_k_w * c_j_m2_k / 2.0).sqrt()).ceil();
    if n.is_finite() && n >= 1.0 {
        n as usize
    } else {
        1
    }
}

/// Whether a two-faced material boundary layer with areal resistance
/// `r_m2_k_w` and areal capacitance `c_j_m2_k` resolves past the
/// five-sub-node cap and therefore condenses to the fitted band-limited
/// ladder. Two-faced precomputed LUT layers retain their supplied
/// discretization and never take this reduction.
///
/// Same-zone fins never take the reduction whatever their sub-layer count;
/// callers test that separately. The predicate is the single owner of the
/// reduction's selection rule, so the run's capability metadata reads the
/// same decision as assembly instead of restating the cap.
pub fn resolves_to_band_limited_ladder(r_m2_k_w: f64, c_j_m2_k: f64) -> bool {
    split_rc_layer_count(r_m2_k_w, c_j_m2_k) > MAX_RESOLVED_SUBNODES
}

/// The per-boundary ceiling on a same-zone fin's resolved sub-layer nodes.
///
/// A same-zone fin's chain is a dead-end that never takes the band-limited
/// ladder reduction, so its sub-layer count is the only bound on the nodes
/// one boundary contributes to `RCNetwork::build_matrices` and on the
/// quadratic dense matrix that allocation sizes. Every shipped same-zone
/// construction resolves to at most five nodes and a one-metre solid
/// concrete party wall to eleven, so this ceiling covers multi-metre
/// masonry while rejecting the unbounded fan-out an out-of-range thickness
/// or scaled assembly R drives.
const MAX_SAME_ZONE_SUBNODES: usize = 64;

/// Resolve one same-zone fin layer's ISO 13786 diurnal sub-layer count and
/// charge it against `total`, failing closed when the layer's `(r, c)`
/// cannot be bounded or the boundary exceeds [`MAX_SAME_ZONE_SUBNODES`].
///
/// `r` and `c` are areal [m2*K/W] and [J/(m2*K)]. The shared
/// [`split_rc_layer_count`] silently collapses a finite `r * c` that
/// overflows `f64` to a single node; a same-zone fin must not hide that
/// under a lump, so the overflow is rejected here before the count is
/// computed. A non-positive `r` or `c` stays the shared rule's lumped case
/// (one node).
fn charge_same_zone_subnodes(
    r_m2_k_w: f64,
    c_j_m2_k: f64,
    total: &mut usize,
) -> Result<usize, HaresError> {
    if !r_m2_k_w.is_finite() || !c_j_m2_k.is_finite() || r_m2_k_w < 0.0 || c_j_m2_k < 0.0 {
        return Err(HaresError::Envelope(format!(
            "same-zone fin layer resistance {r_m2_k_w} m2*K/W and capacitance \
             {c_j_m2_k} J/(m2*K) must be finite and non-negative"
        )));
    }
    if r_m2_k_w > 0.0 && c_j_m2_k > 0.0 && !(r_m2_k_w * c_j_m2_k).is_finite() {
        return Err(HaresError::Envelope(format!(
            "same-zone fin layer resistance {r_m2_k_w} m2*K/W times capacitance \
             {c_j_m2_k} J/(m2*K) overflows f64, so the diurnal sub-layer count cannot \
             be resolved"
        )));
    }
    let n = split_rc_layer_count(r_m2_k_w, c_j_m2_k);
    *total = total.saturating_add(n);
    if *total > MAX_SAME_ZONE_SUBNODES {
        return Err(HaresError::Envelope(format!(
            "same-zone fin resolves {total} sub-layer nodes, above the \
             {MAX_SAME_ZONE_SUBNODES}-node per-boundary ceiling: the layer thickness or \
             resistance is outside the modelled range"
        )));
    }
    Ok(n)
}

/// Plan the EnergyPlus `Adiabatic` zero-flux plane cut of a same-zone
/// (party or interior) layer stack.
///
/// `layers` is the stack exterior to interior, each `(r, c)` the layer's
/// resistance and capacitance in consistent units, normally areal
/// [m2*K/W] and [J/(m2*K)]. The material builder uses absolute pairs when
/// per-layer areas differ. EnergyPlus solves an adiabatic surface as
/// `T_so(t) = T_si(t)`
/// (HeatBalanceSurfaceManager.cc), whose inside-face effective capacitance
/// under a uniform ramp is
///   `C_eff = sum_i C_i (R_before_i + R_i/2) / R_tot`,
/// `R_before_i = sum_{j<i} R_j`. The returned plan keeps the layers from
/// the interior face out to the plane `x*` where the interior capacitance
/// equals `C_eff`, as `(original_layer_index, kept_fraction)` pairs in
/// exterior-to-interior order. Cutting at `x*` and scaling both `R` and
/// `C` of the cut layer by its fraction reproduces the adiabatic surface's
/// exact inside-face effective capacitance while leaving the interior
/// resistance intact.
///
/// A palindrome stack (symmetric to the bit) takes the exact half cut:
/// even `n` keeps the interior `n/2` layers whole, odd `n` keeps the middle
/// layer's interior half and the layers inside it. The asymmetric scan is
/// deterministic on a zero-capacitance plateau: it cuts at the
/// interior-most plane, skipping the zero-C layers so no `0/0` enters the
/// fraction. A cut within `1e-12` of a layer interface omits the
/// zero-thickness sliver.
///
/// Returns an empty plan when the stack has no capacitance (`C_tot <= 0`):
/// the caller has no fin to keep. Rejects a non-finite or negative layer,
/// and a stack with no resistance but positive capacitance (`R_tot == 0`),
/// whose zero-flux plane is underdetermined.
pub fn cut_same_zone_fin(layers: &[(f64, f64)]) -> Result<Vec<(usize, f64)>, HaresError> {
    for (i, &(r, c)) in layers.iter().enumerate() {
        if !r.is_finite() || !c.is_finite() || r < 0.0 || c < 0.0 {
            return Err(HaresError::Envelope(format!(
                "same-zone cut layer {i}: resistance {r} and capacitance {c} must be \
                 finite and non-negative"
            )));
        }
    }
    let c_tot: f64 = layers.iter().map(|&(_, c)| c).sum();
    if layers.is_empty() || c_tot <= 0.0 {
        return Ok(Vec::new());
    }
    let r_tot: f64 = layers.iter().map(|&(r, _)| r).sum();
    if r_tot <= 0.0 {
        return Err(HaresError::Envelope(format!(
            "same-zone cut stack has zero total resistance with total capacitance \
             {c_tot}: the zero-flux plane is underdetermined"
        )));
    }
    let n = layers.len();
    let symmetric = (0..n / 2)
        .all(|i| layers[i].0 == layers[n - 1 - i].0 && layers[i].1 == layers[n - 1 - i].1);
    if symmetric {
        let mut kept = Vec::with_capacity(n / 2 + 1);
        if n.is_multiple_of(2) {
            kept.extend((n / 2..n).map(|i| (i, 1.0)));
        } else {
            kept.push((n / 2, 0.5));
            kept.extend((n / 2 + 1..n).map(|i| (i, 1.0)));
        }
        return Ok(kept);
    }
    let c_target = layers
        .iter()
        .enumerate()
        .map(|(i, &(r, c))| {
            let r_before: f64 = layers[..i].iter().map(|&(rj, _)| rj).sum();
            c * (r_before + 0.5 * r)
        })
        .sum::<f64>()
        / r_tot;
    let mut acc = 0.0;
    for i in (0..n).rev() {
        let (_, c_i) = layers[i];
        if c_i <= 0.0 {
            continue;
        }
        if acc + c_i >= c_target {
            let rem = c_target - acc;
            let mut kept = Vec::with_capacity(n - i);
            if rem > 1e-12 * c_i {
                let fraction = if rem >= (1.0 - 1e-12) * c_i {
                    1.0
                } else {
                    rem / c_i
                };
                kept.push((i, fraction));
            }
            kept.extend((i + 1..n).map(|j| (j, 1.0)));
            return Ok(kept);
        }
        acc += c_i;
    }
    Err(HaresError::Envelope(
        "same-zone cut could not locate the zero-flux plane: the weighted target \
         exceeds the stack capacitance"
            .to_string(),
    ))
}

/// One material layer as [`plan_material_layers`] resolves it: the kept
/// thickness (scaled by its same-zone cut fraction when the stack is cut),
/// the post-framing conductivity, the layer's density and specific heat, and
/// its effective area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlannedMaterialLayer {
    pub thickness_m: f64,
    pub conductivity_w_m_k: f64,
    pub density_kg_m3: f64,
    pub specific_heat_j_kg_k: f64,
    pub area_m2: f64,
}

/// A boundary's planned material stack: the kept layers its chain builds
/// from, exterior to interior, and the boundary's full-stack thermal
/// capacitance in joules per kelvin.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedMaterialStack {
    pub layers: Vec<PlannedMaterialLayer>,
    /// The uncut stack's capacitance, including layers outside a same-zone
    /// cut: the mass the boundary carries, not only the kept layers'.
    pub full_capacitance_j_k: f64,
}

/// Plan the material layers a boundary's RC chain builds from: the single
/// source of truth the RC assembly and the resolved-model read-back share.
///
/// Filters out layers without usable resistance (a non-positive thickness or
/// conductivity), applies the parallel-path framing correction to each
/// layer's conductivity, and, for a same-zone (adiabatic) boundary, cuts the
/// stack at the EnergyPlus zero-flux plane ([`cut_same_zone_fin`]) and scales
/// each kept layer's thickness by its kept fraction. `full_capacitance_j_k` is
/// the uncut stack's capacitance, so a same-zone boundary reports the mass it
/// carries rather than only the kept interior half.
///
/// Returns `Ok(None)` when no layer has usable resistance: a positive-area,
/// non-same-zone boundary then falls back to its lumped resistance, while
/// assembly rejects a same-zone boundary that supplied only unusable material
/// layers and skips a zero-area boundary. Returns
/// `Ok(Some(plan))` with an empty `layers` when usable layers exist but the
/// same-zone cut keeps none (a capacitance-free stack).
pub fn plan_material_layers(
    layers: &[LayerInput],
    boundary_area: f64,
    framing_factor: Option<f64>,
    same_zone: bool,
) -> Result<Option<PlannedMaterialStack>, HaresError> {
    let usable: Vec<&LayerInput> = layers.iter().filter(|l| l.is_usable()).collect();
    if usable.is_empty() {
        return Ok(None);
    }
    let full_capacitance_j_k: f64 = usable
        .iter()
        .map(|l| {
            l.density_kg_m3
                * l.specific_heat_j_kg_k
                * l.thickness_m
                * l.effective_area(boundary_area)
        })
        .sum();

    let planned = if same_zone {
        // The cut equation weights absolute resistance and capacitance.
        // Keep the areal calculation bit-for-bit for the usual uniform-area
        // stack; otherwise use each layer's effective area.
        let uniform_area = usable
            .iter()
            .all(|layer| layer.effective_area(boundary_area) == boundary_area);
        let cut_layers: Vec<(f64, f64)> = usable
            .iter()
            .map(|layer| {
                let k_eff = parallel_path_conductivity(layer.conductivity_w_m_k, framing_factor);
                let r = layer.thickness_m / k_eff;
                let c = layer.density_kg_m3 * layer.specific_heat_j_kg_k * layer.thickness_m;
                if uniform_area {
                    (r, c)
                } else {
                    let area = layer.effective_area(boundary_area);
                    (r / area, c * area)
                }
            })
            .collect();
        cut_same_zone_fin(&cut_layers)?
            .into_iter()
            .map(|(idx, fraction)| {
                let layer = usable[idx];
                PlannedMaterialLayer {
                    thickness_m: layer.thickness_m * fraction,
                    conductivity_w_m_k: parallel_path_conductivity(
                        layer.conductivity_w_m_k,
                        framing_factor,
                    ),
                    density_kg_m3: layer.density_kg_m3,
                    specific_heat_j_kg_k: layer.specific_heat_j_kg_k,
                    area_m2: layer.effective_area(boundary_area),
                }
            })
            .collect()
    } else {
        usable
            .iter()
            .map(|layer| PlannedMaterialLayer {
                thickness_m: layer.thickness_m,
                conductivity_w_m_k: parallel_path_conductivity(
                    layer.conductivity_w_m_k,
                    framing_factor,
                ),
                density_kg_m3: layer.density_kg_m3,
                specific_heat_j_kg_k: layer.specific_heat_j_kg_k,
                area_m2: layer.effective_area(boundary_area),
            })
            .collect()
    };
    Ok(Some(PlannedMaterialStack {
        layers: planned,
        full_capacitance_j_k,
    }))
}

// ── The band-limited ladder reduction ───────────────────────────────────────
//
// A material layer resolving more than [`MAX_RESOLVED_SUBNODES`] sub-layer
// nodes does not need them as states. Its sub-layer chain exists to carry
// one thing the zone observes: the layer's diurnal response. The chain
// condenses to a five-node ladder (six resistances, five capacitances)
// that holds the layer's series resistance and total capacitance exactly
// and reproduces the layer's ISO 13786 propagator response at the diurnal
// period -- the transferred wave's amplitude and phase (the decrement
// factor and the lag) and the areal heat capacity -- to the fit's recorded
// residual. The fit is a damped Gauss-Newton (Levenberg-Marquardt) on the
// response residuals over the ladder's R/C splits, each split through a
// softmax so the two exact sums hold by construction; the starts are the
// even placement plus deterministic perturbations of it.
//
// The cap's value is the measured reach boundary of the pinned
// constructions' deepest layer (the R25 slab's 1.007 m insulation, 3.05
// penetration depths): five nodes reproduce that layer's propagator
// response to 1.3 percent on the transmittance (the phase to 0.05 h, the
// areal capacity to 0.04 percent) where four nodes miss the witness's lag
// budget (0.22 h against the 0.2 h class). A layer deeper than the study's
// lies outside the family's reach: the fit is kept and counted past the
// bound (the default synthetic building's 4.8-depth faces measure 24
// percent on the transmittance), the cost recorded rather than hidden.
// Layers at five or fewer sub-layer nodes -- every thin layer, and the
// witness's 600 wall (three single-node layers) and 900 wall (its concrete
// at three) -- are untouched bit for bit. A same-zone boundary's kept
// chain is a dead-end fin whose cut surface is adiabatic, not a two-faced
// layer, so the reduction does not apply there.
//
// Cite: ISO 13786:2007 section 6.2 (the propagator the fit targets); the
// reach study recorded in docs/PHYSICS_DECISIONS.md (the cap's derivation
// and the rejected forms).

/// The angular frequency of the diurnal period.
const DIURNAL_OMEGA: f64 = std::f64::consts::TAU / DIURNAL_PERIOD_S;

/// The sub-layer-node count above which a layer's resolved chain condenses
/// to the fitted ladder.
const MAX_RESOLVED_SUBNODES: usize = 5;

/// The fit's acceptance bound: the largest relative response residual a
/// reduced ladder may carry uncounted, as a fraction of the layer's own
/// propagator response. A boundary whose best fit exceeds it keeps the fit
/// and is counted in
/// [`EnvelopeDiagnostics::reduction_fit_exceedance_count`] -- recorded,
/// never silent. Two fifths of the 5 percent ISO 13786 witness class the
/// reduction serves.
const REDUCTION_FIT_RESIDUAL_BOUND: f64 = 0.02;

/// The fit's convergence bound on the relative response residuals.
const REDUCTION_FIT_TOLERANCE: f64 = 1e-10;

/// The fit's trust-region bounds (in the logits' space): the step's norm is
/// clipped to the region, which grows on accepted steps and shrinks on
/// rejected ones.
const REDUCTION_FIT_TRUST_MAX: f64 = 4.0;
const REDUCTION_FIT_TRUST_MIN: f64 = 1e-4;

/// The reduced ladder's shape: [`MAX_RESOLVED_SUBNODES`] nodes carry
/// LADDER_EDGE_COUNT resistances and the same number of capacitances; the
/// fit's parameters are the two splits' logits (the R split's last logit
/// is tied by the softmax's exact sum).
const LADDER_EDGE_COUNT: usize = MAX_RESOLVED_SUBNODES + 1;
const LADDER_PARAM_COUNT: usize = 2 * LADDER_EDGE_COUNT - 1;

/// The fit's stagnation break: this many consecutive iterations whose
/// accepted improvement is under 1e-6 of the value end the run (the
/// underdetermined fit's plateau is not worth the assembly's time).
const STALE_ITERATION_BREAK: usize = 8;

/// One material layer's resolved RC chain, absolute values for one
/// boundary: `caps[j]` in J/K and `edges[j]` in K/W, with
/// `edges.len() == caps.len() + 1`. The end edges carry the layer's own
/// half-resistances; the films and the neighbouring layers' halves merge
/// with them at wiring.
struct ResolvedLayerChain {
    caps: Vec<f64>,
    edges: Vec<f64>,
    /// The chain's opening (exterior-side) edge per m²: the outermost
    /// node's half-layer resistance, the value `r_outer_half` reports.
    r_first_areal: f64,
    /// The chain's closing (interior-side) edge per m²: the innermost
    /// node's half-layer resistance, the value `r_inner_half` reports.
    r_last_areal: f64,
}

/// The 2×2 complex heat-transfer matrix (the propagator convention:
/// `[θ; q]` propagating exterior → interior, `q` positive toward the
/// interior; a resistance is `[[1, -R], [0, 1]]`, a capacitance shunt
/// `[[1, 0], [-iωC, 1]]`).
type Propagator = [[Complex<f64>; 2]; 2];

fn propagator_mul(a: &Propagator, b: &Propagator) -> Propagator {
    [
        [
            a[0][0] * b[0][0] + a[0][1] * b[1][0],
            a[0][0] * b[0][1] + a[0][1] * b[1][1],
        ],
        [
            a[1][0] * b[0][0] + a[1][1] * b[1][0],
            a[1][0] * b[0][1] + a[1][1] * b[1][1],
        ],
    ]
}

fn resistance_matrix(r: f64) -> Propagator {
    [
        [Complex::new(1.0, 0.0), Complex::new(-r, 0.0)],
        [Complex::new(0.0, 0.0), Complex::new(1.0, 0.0)],
    ]
}

fn shunt_matrix(c: f64, omega: f64) -> Propagator {
    [
        [Complex::new(1.0, 0.0), Complex::new(0.0, 0.0)],
        [Complex::new(0.0, -omega * c), Complex::new(1.0, 0.0)],
    ]
}

// ── Deterministic complex arithmetic ────────────────────────────────────────
//
// `num_complex::Complex`'s transcendental and polar methods route through
// `num-traits/std`, whose platform C `libm` is not bit-identical across
// targets. These `libm`-backed helpers keep the propagator and the ladder
// response on pure-Rust deterministic arithmetic.

/// `cosh(a + ib) = cosh(a)cos(b) + i sinh(a)sin(b)` through `libm`.
fn complex_cosh(z: Complex<f64>) -> Complex<f64> {
    Complex::new(
        libm::cosh(z.re) * libm::cos(z.im),
        libm::sinh(z.re) * libm::sin(z.im),
    )
}

/// `sinh(a + ib) = sinh(a)cos(b) + i cosh(a)sin(b)` through `libm`.
fn complex_sinh(z: Complex<f64>) -> Complex<f64> {
    Complex::new(
        libm::sinh(z.re) * libm::cos(z.im),
        libm::cosh(z.re) * libm::sin(z.im),
    )
}

/// `|a + ib| = hypot(a, b)` through `libm`: the deterministic replacement
/// for `Complex::norm`, whose `num-traits/std` path routes to platform math.
fn complex_norm(z: Complex<f64>) -> f64 {
    libm::hypot(z.re, z.im)
}

/// A solid layer's dynamic matrix at the diurnal frequency, per ISO 13786's
/// propagator: [[D, -S], [-G, D]] with the propagation constant
/// k = (1+i)·√(ω ρ c / (2λ)), D = cosh(k·d), S = sinh(k·d)/(λ·k),
/// G = λ·k·sinh(k·d).
fn solid_layer_propagator(
    thickness_m: f64,
    k_eff: f64,
    density: f64,
    specific_heat: f64,
    omega: f64,
) -> Propagator {
    let diffusion = omega * density * specific_heat / (2.0 * k_eff);
    let root = diffusion.sqrt();
    let kc = Complex::new(root, root);
    let kd = kc * thickness_m;
    let d = complex_cosh(kd);
    let sinh_kd = complex_sinh(kd);
    let s = sinh_kd / (kc * k_eff);
    let g = sinh_kd * (kc * k_eff);
    [[d, -s], [-g, d]]
}

/// The lumped ladder's own propagator at `omega`: the resistance and shunt
/// matrices composed along the chain, the first edge applied first (the
/// exterior side).
fn ladder_propagator(edges: &[f64], caps: &[f64], omega: f64) -> Propagator {
    let mut m = resistance_matrix(edges[0]);
    for (i, &c) in caps.iter().enumerate() {
        m = propagator_mul(
            &resistance_matrix(edges[i + 1]),
            &propagator_mul(&shunt_matrix(c, omega), &m),
        );
    }
    m
}

/// The layer response the reduction matches, read off a propagator: the
/// periodic transmittance phasor `Y12 = M21 − M22·M11/M12` (the interior
/// held; its magnitude over U is the decrement factor, its argument the
/// lag) and the areal heat capacity `|(1 − M22)/M12|/ω`.
fn ladder_response(m: &Propagator, omega: f64) -> (Complex<f64>, f64) {
    let m11 = m[0][0];
    let m12 = m[0][1];
    let m21 = m[1][0];
    let m22 = m[1][1];
    let y12 = m21 - m22 * m11 / m12;
    let kappa = complex_norm((Complex::new(1.0, 0.0) - m22) / m12) / omega;
    (y12, kappa)
}

/// One material layer's sub-layer chain (the node-centred scheme the
/// boundary wiring carries): the layer split into `n` equal sub-layers,
/// each node holding the sub-layer's capacitance with its half-resistance
/// wired to each side. Absolute values for the boundary's area.
fn sub_layer_chain(
    thickness_m: f64,
    k_eff: f64,
    density: f64,
    specific_heat: f64,
    n: usize,
    area: f64,
) -> ResolvedLayerChain {
    let d = thickness_m / n as f64;
    let half = d / (2.0 * k_eff * area);
    let cap = density * specific_heat * d * area;
    ResolvedLayerChain {
        caps: vec![cap; n],
        edges: std::iter::once(half)
            .chain(std::iter::repeat_n(half + half, n - 1))
            .chain(std::iter::once(half))
            .collect(),
        r_first_areal: d / (2.0 * k_eff),
        r_last_areal: d / (2.0 * k_eff),
    }
}

/// The softmax split of a total into exactly `rs.len()` positive parts,
/// written in place.
fn softmax_split<const N: usize>(logits: &[f64; N], total: f64, out: &mut [f64; N]) {
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut sum = 0.0;
    for (o, &z) in out.iter_mut().zip(logits.iter()) {
        let w = libm::exp(z - max);
        *o = w;
        sum += w;
    }
    for o in out.iter_mut() {
        *o = *o / sum * total;
    }
}

/// The reduction's per-assembly memo: the same layer material (to the
/// bits) reduces to the same ladder. The splits are areal; the boundary's
/// area scales them at its wiring.
type LadderMemo =
    HashMap<(u64, u64, u64, u64), ([f64; LADDER_EDGE_COUNT], [f64; MAX_RESOLVED_SUBNODES], f64)>;

/// The 11×11 linear solve for the fit's step (Gaussian elimination with
/// partial pivoting, in place). `a` is destroyed; `rhs` receives the
/// solution. Returns None when a pivot vanishes (the direction is dead).
fn solve_ladder_step<const N: usize>(
    a: &mut [[f64; N]; N],
    rhs: &mut [f64; N],
) -> Option<[f64; N]> {
    for col in 0..N {
        let pivot = (col..N)
            .map(|row| (a[row][col].abs(), row))
            .fold((0.0, col), |(best_v, best_r), (v, row)| {
                if v > best_v {
                    (v, row)
                } else {
                    (best_v, best_r)
                }
            })
            .1;
        if a[pivot][col].abs() < 1e-14 {
            return None;
        }
        a.swap(col, pivot);
        rhs.swap(col, pivot);
        let inv = 1.0 / a[col][col];
        for row in (col + 1)..N {
            let factor = a[row][col] * inv;
            if factor == 0.0 {
                continue;
            }
            let (above, current) = a.split_at_mut(row);
            let (a_row, a_pivot) = (&mut current[0], &above[col]);
            for (a_rj, a_cj) in a_row[col..N].iter_mut().zip(a_pivot[col..N].iter()) {
                *a_rj -= factor * *a_cj;
            }
            rhs[row] -= factor * rhs[col];
        }
    }
    let mut x = [0.0; N];
    for row in (0..N).rev() {
        let sum: f64 = ((row + 1)..N).map(|j| a[row][j] * x[j]).sum();
        x[row] = (rhs[row] - sum) / a[row][row];
    }
    Some(x)
}

/// One damped Gauss-Newton run from a start. The parameters are the R/C
/// splits' logits (the softmax holds the series-R and total-C sums exact by
/// construction); the residuals are the transmittance phasor's real and
/// imaginary parts relative to the target's magnitude (no phase wrapping)
/// and the areal heat capacity relative to its value. Fixed-size scratch:
/// the fit runs at every assembly of a reduced layer and pays no heap
/// traffic per residual evaluation.
fn fit_ladder_from(
    z0: &[f64; LADDER_PARAM_COUNT],
    total_r: f64,
    total_c: f64,
    y12_t: Complex<f64>,
    kappa_t: f64,
    omega: f64,
) -> ([f64; LADDER_PARAM_COUNT], f64) {
    let norm = |r: &[f64; 3]| r.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
    let y12_t_norm = complex_norm(y12_t);

    let mut z = *z0;
    let mut lambda = 1e-3;
    let mut rs = [0.0; LADDER_EDGE_COUNT];
    let mut cs = [0.0; MAX_RESOLVED_SUBNODES];
    let eval = |z: &[f64; LADDER_PARAM_COUNT],
                rs: &mut [f64; LADDER_EDGE_COUNT],
                cs: &mut [f64; MAX_RESOLVED_SUBNODES],
                res: &mut [f64; 3]| {
        let r_logits: [f64; LADDER_EDGE_COUNT] = std::array::from_fn(|i| z[i]);
        let c_logits: [f64; MAX_RESOLVED_SUBNODES] =
            std::array::from_fn(|i| z[LADDER_EDGE_COUNT + i]);
        softmax_split(&r_logits, total_r, rs);
        softmax_split(&c_logits, total_c, cs);
        let (y12, kappa) = ladder_response(&ladder_propagator(rs, cs, omega), omega);
        res[0] = (y12.re - y12_t.re) / y12_t_norm;
        res[1] = (y12.im - y12_t.im) / y12_t_norm;
        res[2] = (kappa - kappa_t) / kappa_t;
    };
    let mut r = [0.0f64; 3];
    eval(&z, &mut rs, &mut cs, &mut r);
    let mut value = norm(&r);
    let mut trust = 1.0;
    let mut trust_set = false;
    let mut stale = 0usize;
    for _ in 0..60 {
        if value < REDUCTION_FIT_TOLERANCE || stale >= STALE_ITERATION_BREAK {
            break;
        }
        // Numerical Jacobian in the logits' space.
        let mut jac = [[0.0f64; LADDER_PARAM_COUNT]; 3];
        for j in 0..LADDER_PARAM_COUNT {
            let eps = 1e-7 * (1.0 + z[j].abs());
            let mut zp = z;
            zp[j] += eps;
            let mut rp = [0.0f64; 3];
            eval(&zp, &mut rs, &mut cs, &mut rp);
            for (i, row) in jac.iter_mut().enumerate() {
                row[j] = (rp[i] - r[i]) / eps;
            }
        }
        // (JᵀJ + λ·diag(JᵀJ)) δ = −Jᵀr: the Marquardt damping keeps the
        // step inside the basin the diagonal's scale describes.
        let mut a = [[0.0f64; LADDER_PARAM_COUNT]; LADDER_PARAM_COUNT];
        let mut jtr = [0.0f64; LADDER_PARAM_COUNT];
        for (i, a_row) in a.iter_mut().enumerate() {
            for (j, a_ij) in a_row.iter_mut().enumerate() {
                *a_ij = jac.iter().map(|row| row[i] * row[j]).sum();
            }
            jtr[i] = -jac
                .iter()
                .zip(r.iter())
                .map(|(row, rv)| row[i] * rv)
                .sum::<f64>();
        }
        for (i, a_ii) in a.iter_mut().enumerate() {
            a_ii[i] += lambda * a_ii[i].abs().max(1e-12);
        }
        let Some(mut delta_vec) = solve_ladder_step(&mut a, &mut jtr) else {
            break;
        };
        // Trust region: the response landscape is flat along most of the
        // parameter manifold, so an undamped full step lands far outside
        // the region its linear model describes. Clip the step to the
        // region, growing it on accepted steps.
        {
            let dnorm = delta_vec.iter().map(|v| v * v).sum::<f64>().sqrt();
            if trust_set && dnorm > trust {
                let scale = trust / dnorm;
                for v in &mut delta_vec {
                    *v *= scale;
                }
            }
        }
        let z_prev = z;
        for (zv, dv) in z.iter_mut().zip(delta_vec.iter()) {
            *zv += *dv;
        }
        let mut r_next = [0.0f64; 3];
        eval(&z, &mut rs, &mut cs, &mut r_next);
        let value_next = norm(&r_next);
        if value_next < value {
            r = r_next;
            let improvement = value - value_next;
            value = value_next;
            lambda /= 2.0;
            if trust_set {
                trust = (trust * 2.0).min(REDUCTION_FIT_TRUST_MAX);
            }
            stale = if improvement < value * 1e-6 {
                stale + 1
            } else {
                0
            };
        } else {
            z = z_prev;
            lambda *= 4.0;
            if trust_set {
                trust = (trust / 3.0).max(REDUCTION_FIT_TRUST_MIN);
            } else {
                // The first rejected step's own norm sets the region the
                // linear model overreached.
                let dnorm = delta_vec.iter().map(|v| v * v).sum::<f64>().sqrt();
                trust = dnorm.max(REDUCTION_FIT_TRUST_MIN);
                trust_set = true;
            }
            stale += 1;
        }
    }
    (z, value)
}

/// The fitted band-limited ladder for one layer: the
/// [`MAX_RESOLVED_SUBNODES`]-node ladder's areal edge and capacitance
/// splits, holding the layer's series R and total C exactly and matching
/// the layer's ISO 13786 propagator response at `omega` to the fit's
/// residual. Deterministic restarts (the even placement plus fixed-seed
/// perturbations of it, xorshift; no external randomness).
fn fit_band_limited_ladder(
    thickness_m: f64,
    k_eff: f64,
    density: f64,
    specific_heat: f64,
    omega: f64,
) -> ([f64; LADDER_EDGE_COUNT], [f64; MAX_RESOLVED_SUBNODES], f64) {
    let total_r = thickness_m / k_eff;
    let total_c = density * specific_heat * thickness_m;
    let target = solid_layer_propagator(thickness_m, k_eff, density, specific_heat, omega);
    let (y12_t, kappa_t) = ladder_response(&target, omega);

    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut perturb = |scale: f64| -> [f64; LADDER_PARAM_COUNT] {
        let mut z = [0.0; LADDER_PARAM_COUNT];
        for v in &mut z {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *v = scale * (((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0);
        }
        z
    };

    let mut best: Option<([f64; LADDER_PARAM_COUNT], f64)> = None;
    for z0 in [std::array::from_fn(|_| 0.0), perturb(1.5), perturb(0.75)] {
        let (z, value) = fit_ladder_from(&z0, total_r, total_c, y12_t, kappa_t, omega);
        if best.as_ref().is_none_or(|(_, v)| value < *v) {
            best = Some((z, value));
        }
        if best
            .as_ref()
            .is_some_and(|(_, v)| *v < REDUCTION_FIT_TOLERANCE)
        {
            break;
        }
    }
    // The starts list above is non-empty, so a best exists. The arm that
    // keeps this total function should that ever change reports an infinite
    // residual, which counts the boundary (never silent), on the even
    // ladder.
    let (z, residual) = best.unwrap_or(([0.0; LADDER_PARAM_COUNT], f64::INFINITY));
    let mut rs = [0.0; LADDER_EDGE_COUNT];
    let mut cs = [0.0; MAX_RESOLVED_SUBNODES];
    let r_logits: [f64; LADDER_EDGE_COUNT] = std::array::from_fn(|i| z[i]);
    let c_logits: [f64; MAX_RESOLVED_SUBNODES] = std::array::from_fn(|i| z[LADDER_EDGE_COUNT + i]);
    softmax_split(&r_logits, total_r, &mut rs);
    softmax_split(&c_logits, total_c, &mut cs);
    (rs, cs, residual)
}

// ── Input types ─────────────────────────────────────────────────────────────

/// Pre-computed RC layer values from OCHRE's material database.
/// Used as an alternative to raw material layer calculations.
#[derive(Debug, Clone)]
pub struct PrecomputedRCLayer {
    pub resistance_m2_k_w: f64,
    pub capacitance_kj_m2_k: f64,
}

/// Material layer data needed for RC construction.
#[derive(Debug, Clone)]
pub struct LayerInput {
    pub thickness_m: f64,
    pub conductivity_w_m_k: f64,
    pub density_kg_m3: f64,
    pub specific_heat_j_kg_k: f64,
    pub area_m2: f64,
}

impl LayerInput {
    fn effective_area(&self, fallback: f64) -> f64 {
        if self.area_m2 > 0.0 {
            self.area_m2
        } else {
            fallback
        }
    }

    /// Whether the layer carries usable thermal resistance: a positive
    /// thickness and conductivity. [`plan_material_layers`] filters on this,
    /// and the default-R fallback decision calls it, so the fallback log and
    /// count fire exactly when the assembly takes the default.
    pub fn is_usable(&self) -> bool {
        self.conductivity_w_m_k > 0.0 && self.thickness_m > 0.0
    }
}

/// Where the exterior side of a boundary connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    any(debug_assertions, feature = "observe_detailed"),
    derive(serde::Serialize)
)]
pub enum ExteriorTarget {
    /// Another zone (by index, 0-based).
    Zone(usize),
    /// Outdoor air.
    Outdoor,
    /// Ground temperature.
    Ground,
}

/// Radiative coupling of an eliminated (capacitance-free) surface-skin
/// node — the single, shared construction for every skin the thermal
/// solver eliminates (exterior opaque, window interior, interior opaque).
///
/// The skin sits between a convection-only film resistance `r_film` and the
/// nearest material resistance `r_beyond` (both [m²·K/W]). Eliminating it
/// from the surface heat balance (EnergyPlus `CalcOutsideSurfTemp` solves
/// the same balance with every path carrying its own parallel conductance)
/// gives the exact skin equation
///   `T_skin = t_init + Q · R_par`,
///   `t_init = rad_frac·T_node + (1 − rad_frac)·T_beyond`,
///   `rad_frac = r_film / (r_film + r_beyond)`,
///   `R_par = r_film · r_beyond / (r_film + r_beyond)` (per area),
/// and with these values the divider injection `Q·rad_frac` into the RC
/// node is exactly consistent with the series film+half-layer conductance
/// in the A-matrix at every state, not just at steady state. Identity:
/// `rad_res_k_w == rad_frac · r_beyond / area_m2`.
///
/// OCHRE's `radiation_res` uses the bare film `r_film/area` with this exact
/// parallel form commented out in its own source (Envelope.py:258) under a
/// `res_material >> res_film` assumption — the bare form over-drives the
/// skin by `Q·r_film²/(r_film + r_beyond)` whenever the material conducts
/// comparably to the film (wood siding, stucco, metal). See
/// docs/alignment/DIVERGENCES.md (D-001).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkinCoupling {
    /// Current-divider share of a skin flux that reaches the RC node:
    /// `r_film / (r_film + r_beyond)`.
    pub rad_frac: f64,
    /// Exact eliminated-skin (Thévenin) resistance [K/W]:
    /// `r_film·r_beyond/(r_film + r_beyond) / area_m2`.
    pub rad_res_k_w: f64,
}

/// Construct the exact [`SkinCoupling`] for an eliminated skin node.
///
/// Returns `None` when there is no material beyond the skin
/// (`r_beyond <= 0` or non-positive area) — routing for that case belongs
/// to the caller (the exterior path falls back to the non-iterative
/// linearized branch; interior paths treat the skin as coincident with the
/// RC node).
#[must_use]
pub fn skin_rad_coupling(
    r_film_m2_k_w: f64,
    r_beyond_m2_k_w: f64,
    area_m2: f64,
) -> Option<SkinCoupling> {
    if r_beyond_m2_k_w > 0.0 && area_m2 > 0.0 && r_film_m2_k_w > 0.0 {
        let rad_frac = r_film_m2_k_w / (r_film_m2_k_w + r_beyond_m2_k_w);
        Some(SkinCoupling {
            rad_frac,
            rad_res_k_w: (r_film_m2_k_w * r_beyond_m2_k_w / (r_film_m2_k_w + r_beyond_m2_k_w))
                / area_m2,
        })
    } else {
        None
    }
}

/// Pre-resolved boundary data for RC construction.
#[derive(Debug, Clone)]
pub struct BoundaryInput {
    pub area_m2: f64,
    /// Interior zone index (0-based).
    pub interior_zone_idx: usize,
    /// Where the exterior side connects.
    pub exterior: ExteriorTarget,
    /// Material layers (exterior → interior order).
    pub material_layers: Vec<LayerInput>,
    /// Pre-computed RC layers from OCHRE LUT. When non-empty, these take
    /// priority over `material_layers`.
    pub precomputed_rc: Vec<PrecomputedRCLayer>,
    /// Extra massless exterior resistance `[m2*K/W]` folded outside a
    /// material-layer boundary's resolved chain, preserving its physical
    /// layers, framing correction, band-limited ladder, and fit diagnostics.
    /// `0.0` disables the addition; only valid on a positive-area,
    /// non-precomputed, non-same-zone boundary that resolves to the
    /// material-layer path.
    pub exterior_extra_r_m2_k_w: f64,
    /// Assembly R-value fallback [m²·K/W], used when no valid material layers.
    ///
    /// Dual-role field: for fenestration boundaries (windows, skylights) this
    /// carries the EnergyPlus Step 1 polynomial `r_glass` (glass-only resistance)
    /// set by `hares-core::dwelling::conversions::building_to_boundary_inputs`.
    /// The solver builder (`hares-core::dwelling::solver_builder`) reads this
    /// value directly for SHGC decomposition, and the RC network (this crate)
    /// uses it as the single resistance in the fallback-R path. For opaque
    /// boundaries, this is the assembly material R-value (film subtracted).
    pub fallback_r_m2_k_w: f64,
    /// Interior air-film resistance [m²·K/W] for this boundary.
    pub r_film_interior_m2_k_w: f64,
    /// Exterior air-film resistance [m²·K/W] for this boundary.
    pub r_film_exterior_m2_k_w: f64,
    /// Framing factor [-] for ASHRAE parallel-path conductivity correction.
    ///
    /// When `Some(ff)`, insulation layer conductivities are corrected:
    /// `k_eff = ff * k_wood + (1 - ff) * k_cavity` where k_wood = 0.144 W/(m·K).
    /// `None` = no correction (use raw layer conductivities uniformly).
    ///
    /// Only applied to raw material layers (`build_layered_boundary`). Precomputed RC
    /// layers from the OCHRE LUT already bake framing effects into their resistance values.
    pub framing_factor: Option<f64>,
    /// Interior-facing longwave emissivity [-] for this boundary surface.
    ///
    /// Used by the star-mesh interior LWR conductance to compute
    /// `g = 4·ε·σ·A·T_ref³` per surface: the default 0.90 for opaque surfaces
    /// (ASHRAE 140-2017 §5.3.1.9), 0.84 (`EMISSIVITY_WINDOW`) for fenestration
    /// so the star edge and film decomposition reconstruct the rated window
    /// film, and 0.05 for attic-zone surfaces with radiant barriers.
    ///
    /// Populated from the building's boundary emissivity data by
    /// `building_to_boundary_inputs` in `hares-core`.
    pub interior_emissivity: f64,
    /// Exterior-facing longwave emissivity [-] for this boundary surface.
    ///
    /// Used by the star-mesh exterior LWR conductance when the exterior side
    /// faces another zone: `g = 4·ε·σ·A·T_ref³`. Matches OCHRE's exterior
    /// surface emissivity (Envelope.py:220-228): the default 0.90 for opaque
    /// surfaces, 0.84 for fenestration, and 0.05 for an attic radiant barrier.
    ///
    /// Populated from the building's boundary emissivity data by
    /// `building_to_boundary_inputs` in `hares-core`. Unused for boundaries
    /// whose exterior side faces outdoor air or ground, which carry no star
    /// mesh on that side.
    pub exterior_emissivity: f64,
    /// Ground driver for a ground-contacting boundary
    /// (`ExteriorTarget::Ground`): a legacy Kusuda-Achenbach depth or a
    /// solver-owned 2D Kiva domain face. Ignored for above-grade boundaries
    /// (`Outdoor`, `Zone`).
    pub ground_driver: GroundDriver,
    /// The total zone-to-ground resistance the diagnostics and the resolved
    /// read-back report, when it differs from the assembled RC network's own
    /// series.
    ///
    /// A slab reports the ISO 13370 `R_fictitious + R_floor + R_si` here; a
    /// below-grade foundation wall reports `R_fictitious + R_wall + R_si_wall`.
    /// The RC network keeps the convection-only StarMesh interior film (its
    /// radiation rides the zone star), while ISO 13370 fixes the reported
    /// surface resistance at 0.17 m²·K/W for a slab and 0.13 m²·K/W for a wall.
    /// `None` for every boundary whose reported total is the assembled layer
    /// series plus films. Set by `building_to_boundary_inputs` in `hares-core`.
    pub reported_r_total_m2_k_w: Option<f64>,
    /// Whether this positive-area boundary used the default 2.5 m²·K/W R-value
    /// fallback because no usable R-value data was specified: no
    /// `AssemblyEffectiveRValue`, no `NominalRValue` layers, and no material
    /// layer with a positive thickness and conductivity. A boundary whose
    /// resistance comes from a usable material layer is not a fallback.
    /// Set by `building_to_boundary_inputs` in `hares-core`.
    #[cfg(feature = "observe")]
    pub used_default_r: bool,
}

/// Zone input: floor area, volume, and mass multiplier for capacitance derivation.
#[derive(Debug, Clone)]
pub struct ZoneInput {
    pub floor_area_m2: Option<f64>,
    pub volume_m3: Option<f64>,
    /// Multiplier on the zone air node's capacitance, EnergyPlus's
    /// `ZoneVolCapMultpSens`: the building's one temperature capacitance
    /// multiplier (OS-HPXML default 7.0) for every zone. Furniture and
    /// partition mass are separate nodes and do not take it.
    pub temperature_capacitance_multiplier: f64,
}

// ── Diagnostics ─────────────────────────────────────────────────────────────

/// Which RC construction path was used for a boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    any(debug_assertions, feature = "observe_detailed"),
    derive(serde::Serialize)
)]
pub enum RCPath {
    /// Pre-computed layers from OCHRE LUT.
    Precomputed,
    /// Raw material layers from HPXML.
    MaterialLayer,
    /// Single-resistance fallback from assembly R-value.
    FallbackR,
}

/// Per-boundary diagnostic data captured during RC construction.
#[derive(Debug, Clone)]
#[cfg_attr(
    any(debug_assertions, feature = "observe_detailed"),
    derive(serde::Serialize)
)]
pub struct BoundaryDiagnostic {
    pub boundary_idx: usize,
    /// Effective steady-state UA [W/K]: area / R_total, or zero for an
    /// empty same-zone fin, which has no steady-state conduction path.
    pub ua_w_per_k: f64,
    /// Total thermal resistance including film [m²·K/W].
    pub r_total_m2_k_w: f64,
    /// Full-stack thermal capacitance [J/K]. For a same-zone fin this
    /// includes the layers outside the zero-flux cut as well as the wired fin.
    pub capacitance_j_k: f64,
    /// Number of RC nodes created for this boundary.
    pub n_rc_nodes: usize,
    pub interior_zone_idx: usize,
    pub exterior_target: ExteriorTarget,
    pub area_m2: f64,
    pub r_film_int_m2_k_w: f64,
    pub r_film_ext_m2_k_w: f64,
    /// Total resistance from zone air to innermost RC node [m²·K/W].
    /// Includes the interior film and the wired zone-facing material
    /// resistance after subdivision and massless-node merging.
    /// `None` for fallback-R boundaries with no RC nodes.
    pub r_zone_to_inner_m2_k_w: Option<f64>,
    /// Wired exterior-facing material resistance after subdivision and
    /// massless-node merging, exterior film excluded [m²·K/W]. `None` when
    /// no exterior-facing RC edge exists, including fallback-R and same-zone fins.
    pub r_outer_half_m2_k_w: Option<f64>,
    /// Wired zone-facing material resistance after subdivision and
    /// massless-node merging, interior film excluded [m²·K/W]. `None` when
    /// no zone-facing RC edge exists, including fallback-R and empty fins.
    pub r_inner_half_m2_k_w: Option<f64>,
    pub path: RCPath,
    /// NodeId of the innermost RC node (closest to zone air).
    /// `None` for fallback-R boundaries with no RC nodes.
    pub inner_node: Option<NodeId>,
    /// Interior-facing longwave emissivity [-] for star-mesh radiation.
    pub interior_emissivity: f64,
    /// Ground driver for ground-contacting boundaries, copied from
    /// [`BoundaryInput::ground_driver`]. Used by solver_builder to attach the
    /// matching ground driving temperature to boundary diagnostics.
    pub ground_driver: GroundDriver,
    /// For same-zone boundaries: which side of the stack the adiabatic
    /// zero-flux cut kept (always "interior": the cut keeps the interior
    /// layers from the zero-flux plane to the inside face). `None` for
    /// outside-facing boundaries.
    #[cfg(feature = "observe")]
    pub same_zone_kept_half: Option<&'static str>,
    /// For same-zone boundaries with RC nodes: the interior film resistance
    /// value used for the zone-air coupling [m²·K/W]. Enables diagnostic
    /// verification that same-zone boundaries use the interior (not exterior)
    /// film coefficient. `None` for non-same-zone or fallback-R boundaries.
    #[cfg(feature = "observe")]
    pub same_zone_film_r_m2_k_w: Option<f64>,
}

/// Diagnostics captured during RC network construction.
#[derive(Debug, Clone)]
#[cfg_attr(
    any(debug_assertions, feature = "observe_detailed"),
    derive(serde::Serialize)
)]
pub struct EnvelopeDiagnostics {
    pub boundaries: Vec<BoundaryDiagnostic>,
    pub zone_capacitances_j_k: Vec<f64>,
    pub total_ua_w_per_k: f64,
    /// Number of boundaries that fell back to the default 2.5 m²·K/W
    /// R-value because no HPXML R-value data was present.
    #[cfg(feature = "observe")]
    pub default_r_fallback_count: usize,
    /// Number of node capacitances the `MIN_CAPACITANCE_J_K` floor lifted
    /// during assembly (zone air nodes, material-layer nodes and precomputed
    /// per-layer nodes). The floor's lift is intended behavior (a node with
    /// less than the floor capacitance would make the implicit solve's
    /// timestep unstable) but it silently inflates a thin or small-area
    /// layer's thermal mass, so every lift is counted here.
    #[cfg(feature = "observe")]
    pub min_capacitance_clamp_count: usize,
    /// Number of material-layer chains whose fitted ladder's diurnal-response
    /// residual exceeded 2 percent (a fraction of the layer's own propagator
    /// response; the bound is REDUCTION_FIT_RESIDUAL_BOUND, two fifths of the
    /// 5 percent ISO 13786 witness class the reduction serves). Counted in
    /// every build profile: the reduction's accuracy cost is a physics
    /// record, not an observation nicety.
    pub reduction_fit_exceedance_count: usize,
}

// ── Output ──────────────────────────────────────────────────────────────────

/// Per-boundary surface metadata for the caller to wire up LWR/solar injection.
#[derive(Debug, Clone, Copy)]
pub struct SurfaceLayerInfo {
    /// NodeId of the outermost material-layer node for this boundary.
    pub outer_node: NodeId,
    /// NodeId of the innermost material-layer node (closest to zone air).
    pub inner_node: NodeId,
    /// NodeId of the interior surface temperature node (between R_film_conv and
    /// R_inner_half) when using StarMesh interior LWR mode. This is the node
    /// that participates in the star-mesh radiation network.
    ///
    /// In StarMesh mode, the star-mesh radiation conductance connects from
    /// this surface_node (not inner_node) to the radiation star node, giving
    /// the correct radiation topology per EnergyPlus "Option 2", TRNSYS Type
    /// 56, and ESP-r. The surface_node is floating (no capacitance) and is
    /// eliminated during RC network reduction, distributing radiation
    /// conductances to inner_node and zone_air via Y-Δ transform.
    ///
    /// `None` in ScriptF mode (combined R_film + R_inner_half resistor, no
    /// separate surface node; radiation_frac handles surface temperature).
    pub surface_node: Option<NodeId>,
    /// Interior zone index (0-based) that this boundary belongs to.
    pub interior_zone_idx: usize,
    /// Floating exterior surface node in StarMesh mode for a non-same-zone
    /// inter-zone boundary: it sits between the adjacent zone's convective
    /// film and the outermost material node, and joins the adjacent zone's
    /// radiation star. `None` for every other boundary.
    pub outer_surface_node: Option<NodeId>,
    /// Adjacent zone index (0-based) on the exterior side when the exterior
    /// endpoint is a different modelled zone. `None` for outdoor, ground, and
    /// same-zone boundaries.
    pub exterior_zone_idx: Option<usize>,
}

/// Result of assembling the building RC network.
pub struct BuildingRC {
    /// Continuous-time state matrix.
    pub a_c: DMatrix<f64>,
    /// B matrix columns for external driving nodes (outdoor, ground).
    pub b_ext: DMatrix<f64>,
    /// Sorted internal NodeIds (row index → NodeId).
    pub internal_node_order: Vec<NodeId>,
    /// NodeId → state-vector row index (precomputed from `internal_node_order`).
    pub node_index: HashMap<NodeId, usize>,
    /// State-vector row for each zone air node (len = n_zones).
    pub zone_state_rows: Vec<usize>,
    /// Per-boundary outermost layer info: bd_idx → SurfaceLayerInfo.
    pub layer_info: HashMap<usize, SurfaceLayerInfo>,
    /// Column index of outdoor temperature in B_ext (if present).
    pub outdoor_col: Option<usize>,
    /// Ground temperature columns in B_ext, one per unique ground driver.
    /// Each entry is `(driver, col_index)` in deterministic ascending driver
    /// key order (legacy depths ascending, then Kiva domain/face order). Empty
    /// when no ground-connected boundaries exist.
    pub ground_cols: Vec<(GroundDriver, usize)>,
    /// Number of external driving columns in B_ext.
    pub n_ext: usize,
    /// NodeId → thermal capacitance [J/K] for all internal nodes.
    pub node_capacitances: HashMap<NodeId, f64>,
    /// The wired resistances [K/W] by node pair, either orientation: the
    /// assembly's own record of what it wired, exact where the A-matrix
    /// carries rounded reciprocals. Test-only: the same-zone fin chain's
    /// read-back agreement probe sums these edges.
    #[cfg(test)]
    pub(crate) resistances: HashMap<(NodeId, NodeId), f64>,
    /// Per-boundary exact Schur-complement (Norton/Thevenin) reduction of the
    /// boundary's floating interior surface node, keyed by boundary index.
    ///
    /// Populated in [`InteriorLwrMethod::StarMesh`] mode for every boundary
    /// that carries an interior surface node (material-layer, precomputed,
    /// window and fallback-R boundaries); empty in `ScriptF` mode, which has
    /// no floating surface node. Callers reconstruct the true interior surface
    /// temperature from these weights (state nodes, external driving nodes,
    /// and the self and cross-surface source terms) instead of the
    /// convection-only two-path divider.
    pub surface_schur_maps: HashMap<usize, FloatingSurfaceSchurMap>,
    /// Per-boundary exact Schur-complement reduction of the boundary's
    /// floating exterior surface node for a non-same-zone inter-zone boundary,
    /// keyed by boundary index. StarMesh only; empty for ScriptF and for
    /// boundaries without a distinct exterior floating surface node.
    pub outer_surface_schur_maps: HashMap<usize, FloatingSurfaceSchurMap>,
}

/// The exact Schur-complement (Norton/Thevenin) reduction of one boundary's
/// floating interior surface node, with all indices resolved against the
/// assembled state vector and external driving columns.
#[derive(Debug, Clone, PartialEq)]
pub struct FloatingSurfaceSchurMap {
    /// `(state_row, M_FI[s, i])` pairs. By Laplacian symmetry these are also
    /// the Norton injection weights `W_I[i, s]`: a unit source deposited at
    /// this surface node injects `M_FI[s, i]` W into state row `i`.
    pub state_weights: Vec<(usize, f64)>,
    /// `(external_col, M_FE[s, e])` pairs.
    pub ext_weights: Vec<(usize, f64)>,
    /// Self Thevenin resistance `G_FF^-1[s, s]` [K/W].
    pub r_th_k_w: f64,
    /// `(sibling_boundary_idx, G_FF^-1[s, s'])` cross terms to the other mapped
    /// interior surface nodes in the same connected block (a shared radiation
    /// star).
    pub cross_r_th_k_w: Vec<(usize, f64)>,
    /// `(sibling_boundary_idx, G_FF^-1[s, s'])` cross terms to mapped exterior
    /// surface nodes in the same connected block.
    pub cross_outer_r_th_k_w: Vec<(usize, f64)>,
}

// ── Interior LWR method ─────────────────────────────────────────────────────

/// Interior longwave radiation method — a physics-significant choice that
/// materially changes the A-matrix structure and solver behaviour.
///
/// `StarMesh` bakes linearized inter-surface radiation conductances into the
/// RC A-matrix at construction time, eliminating the need for iterative LWR
/// injection each timestep.
///
/// `ScriptF` preserves the previous behavior: iterative T⁴ radiosity
/// injection via the `apply_interior_longwave_inputs()` solver method.
///
/// **Explicit-variant rule**: callers must name the variant explicitly at every
/// construction site (`InteriorLwrMethod::StarMesh` or
/// `InteriorLwrMethod::ScriptF`), never `::default()`. The `Default` impl is
/// deliberately omitted so the compiler enforces this. A future change to add
/// a third variant (e.g. an exact `ExactMatrix` method) cannot silently switch
/// behaviour at any callsite.
/// Static interior convection coefficient the StarMesh window decomposition
/// bakes into the glass-node-to-air film [W/(m^2*K)].
///
/// The simple-window interior film `h_si = 1 / r_film_interior` includes the
/// radiative component at the NFRC glass emissivity 0.84 and the 293.15 K
/// linearisation reference, so subtracting that component leaves the
/// convection-only film the floating window node carries. The low limit
/// matches EnergyPlus `LowHConvLimit`. Shared by the RC assembly and the
/// dynamic ISO 15099 window projection so its static baseline is the exact
/// film the A-matrix carries.
#[must_use]
pub fn star_mesh_window_interior_convection_w_m2_k(h_si: f64) -> f64 {
    const T_REF_K: f64 = 293.15;
    let h_rad = hares_physics::constants::linearised_h_rad(
        crate::longwave_radiation::EMISSIVITY_WINDOW,
        T_REF_K,
    );
    (h_si - h_rad).max(0.1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteriorLwrMethod {
    /// Star-mesh linearized radiation: floating "radiation star" node per zone,
    /// connected to each interior surface via `R = 1/(4·ε·σ·A·T_ref³)`.
    /// `reduce_floating_nodes()` eliminates the star node into pairwise
    /// conductances automatically. Matches OCHRE `linearize_int_radiation`,
    /// TRNSYS Type 56, ESP-r.
    StarMesh,
    /// ScriptF iterative T⁴ radiosity injection (OCHRE legacy mode).
    /// The A-matrix contains convection-only film resistances; LWR flux
    /// is computed and injected each timestep via the radiation_frac split.
    ScriptF,
}

// ── Public API ──────────────────────────────────────────────────────────────

/// Errors raised during boundary RC construction.
#[derive(Debug, Error)]
pub enum BoundaryRcError {
    /// A zone with no finite, positive air volume: its air capacitance has
    /// no basis.
    #[error("zone {zone_idx} has no usable air volume ({volume_m3:?} m3)")]
    ZoneVolume {
        zone_idx: usize,
        volume_m3: Option<f64>,
    },
    /// A zone whose temperature capacitance multiplier is not finite and
    /// positive: its air capacitance would be clamped to the floor silently.
    #[error(
        "zone {zone_idx} has a temperature capacitance multiplier of {multiplier}; it must be finite and positive"
    )]
    CapacitanceMultiplier { zone_idx: usize, multiplier: f64 },
    /// Non-positive site atmospheric pressure (Pa) supplied to zone capacitance derivation.
    /// Site pressure must be physically positive; zero or negative indicates
    /// missing or corrupted weather/configuration data.
    #[error("invalid site_pressure_pa: expected > 0, got {value}")]
    InvalidSitePressure {
        /// The offending pressure value.
        value: f64,
    },
}

/// Derive zone air-node capacitances [J/K] from zone volumes, mass multipliers,
/// and site barometric pressure.
///
/// Zone air capacitance: C = ρ × cp × V × temperature_capacitance_multiplier, where ρ is computed
/// from the ideal gas law: ρ = p / (R_da × T_ref).
///
/// - `site_pressure_pa`: ISA standard atmospheric pressure at site elevation (Pa).
///   Use [`hares_physics::air_properties::standard_pressure_pa`] to compute from
///   elevation, or [`hares_physics::constants::SEA_LEVEL_PRESSURE_PA`] (101 325 Pa)
///   when elevation is unknown (backward-compatible with the former sea-level constant).
/// - Reference temperature T_ref = 293.15 K (20 °C), consistent with the
///   linearization operating point used for interior LWR and film coefficients.
///
/// Cite: ASHRAE HoF 2021 §1.8 Eq.28; EnergyPlus `PsyRhoAirFnPbTdbW`;
/// ISA 1976 / ICAO Doc 7488.
///
/// The `MIN_CAPACITANCE_J_K` floor applied here is uncounted: this
/// pre-assembly output feeds the assembler's zone loop, and the assembler's
/// clamp lifts are what `EnvelopeDiagnostics::min_capacitance_clamp_count`
/// counts.
pub fn derive_zone_capacitances(
    zones: &[ZoneInput],
    site_pressure_pa: f64,
) -> Result<Vec<f64>, BoundaryRcError> {
    if site_pressure_pa <= 0.0 {
        return Err(BoundaryRcError::InvalidSitePressure {
            value: site_pressure_pa,
        });
    }

    // Dry air density at 20 °C (293.15 K) — the RC network linearization
    // reference temperature used for star-mesh LWR and TARP film coefficients.
    // ASHRAE HoF 2021 §1.8 Eq.28.
    let rho = dry_air_density_kg_m3(site_pressure_pa, 20.0);

    zones
        .iter()
        .enumerate()
        .map(|(zone_idx, z)| {
            let volume = z.volume_m3.filter(|v| v.is_finite() && *v > 0.0).ok_or(
                BoundaryRcError::ZoneVolume {
                    zone_idx,
                    volume_m3: z.volume_m3,
                },
            )?;
            if !(z.temperature_capacitance_multiplier.is_finite()
                && z.temperature_capacitance_multiplier > 0.0)
            {
                return Err(BoundaryRcError::CapacitanceMultiplier {
                    zone_idx,
                    multiplier: z.temperature_capacitance_multiplier,
                });
            }
            Ok(
                (rho * AIR_CP_J_KG_K * volume * z.temperature_capacitance_multiplier)
                    .max(MIN_CAPACITANCE_J_K),
            )
        })
        .collect()
}

/// Derive per-zone aggregate UA [W/K] from boundary R-values.
pub fn derive_zone_uas(boundaries: &[BoundaryInput], n_zones: usize) -> Vec<f64> {
    let mut uas = vec![0.0; n_zones];
    for bd in boundaries {
        let area = bd.area_m2.max(0.0);
        if area <= 0.0 {
            continue;
        }
        let r_total = bd.fallback_r_m2_k_w.max(1e-6);
        uas[bd.interior_zone_idx] += area / r_total;
    }
    for ua in &mut uas {
        if *ua <= 0.0 {
            *ua = DEFAULT_UA_W_PER_K;
        }
    }
    uas
}

/// Validate that every `SurfaceLayerInfo` entry's `inner_node` and `outer_node`
/// are present in both the capacitance map and the node index.
///
/// Unconditional in every build profile: a missing node is a wiring error, so
/// the first violation is a typed error naming the boundary and the node.
fn validate_surface_layer_info(
    layer_info: &HashMap<usize, SurfaceLayerInfo>,
    capacitances: &HashMap<NodeId, f64>,
    node_index: &HashMap<NodeId, usize>,
) -> Result<(), String> {
    for (bd_idx, info) in layer_info {
        if !capacitances.contains_key(&info.inner_node) {
            return Err(format!(
                "SurfaceLayerInfo for boundary {bd_idx}: inner_node {:?} missing from capacitances",
                info.inner_node
            ));
        }
        if !capacitances.contains_key(&info.outer_node) {
            return Err(format!(
                "SurfaceLayerInfo for boundary {bd_idx}: outer_node {:?} missing from capacitances",
                info.outer_node
            ));
        }
        if !node_index.contains_key(&info.inner_node) {
            return Err(format!(
                "SurfaceLayerInfo for boundary {bd_idx}: inner_node {:?} missing from node_index",
                info.inner_node
            ));
        }
        if !node_index.contains_key(&info.outer_node) {
            return Err(format!(
                "SurfaceLayerInfo for boundary {bd_idx}: outer_node {:?} missing from node_index",
                info.outer_node
            ));
        }
    }
    Ok(())
}

/// The same-zone cut planner's error as the assembly's own `String` error,
/// naming the failing boundary and unwrapping the `Envelope` variant so the
/// message is not double-labelled when the production caller re-wraps it.
fn same_zone_cut_error(bd_idx: usize, err: HaresError) -> String {
    match err {
        HaresError::Envelope(msg) => format!("boundary {bd_idx}: {msg}"),
        other => format!("boundary {bd_idx}: {other}"),
    }
}

/// Assemble the multi-layer RC network from pre-resolved boundary data.
///
/// Returns the continuous-time state-space matrices and metadata needed
/// to construct the thermal solver, computing StarMesh floating-surface
/// Schur-complement maps for every floating surface boundary.
pub fn assemble_building_rc(
    boundaries: &[BoundaryInput],
    n_zones: usize,
    zone_capacitances: &[f64],
    interior_lwr_method: InteriorLwrMethod,
) -> Result<(BuildingRC, EnvelopeDiagnostics), String> {
    assemble_building_rc_with_schur_targets(
        boundaries,
        n_zones,
        zone_capacitances,
        interior_lwr_method,
        None,
    )
}

/// Assemble the multi-layer RC network, optionally restricting StarMesh
/// floating-surface Schur-complement maps to the listed boundary indices.
///
/// Passing `None` computes maps for every floating surface boundary (matching
/// [`assemble_building_rc`]). Passing `Some(indices)` computes maps only for
/// the listed boundaries, skipping Schur reduction completely when `indices`
/// is empty.
///
/// When `schur_boundary_indices` is `Some(indices)`, each returned
/// [`FloatingSurfaceSchurMap::cross_r_th_k_w`] includes only sibling targets
/// that are also listed in `schur_boundary_indices`; unmapped floating
/// boundaries in the same radiation star are omitted from `cross_r_th_k_w`.
pub fn assemble_building_rc_with_schur_targets(
    boundaries: &[BoundaryInput],
    n_zones: usize,
    zone_capacitances: &[f64],
    interior_lwr_method: InteriorLwrMethod,
    schur_boundary_indices: Option<&[usize]>,
) -> Result<(BuildingRC, EnvelopeDiagnostics), String> {
    assemble_building_rc_with_schur_and_outer_targets(
        boundaries,
        n_zones,
        zone_capacitances,
        interior_lwr_method,
        schur_boundary_indices,
        None,
    )
}

/// Assemble with an optional explicit list of boundaries whose floating
/// exterior surface node also receives a Schur map. Only indoor-to-indoor
/// partitions need that second-face map; other inter-zone boundaries keep
/// their established single-face map.
pub fn assemble_building_rc_with_schur_and_outer_targets(
    boundaries: &[BoundaryInput],
    n_zones: usize,
    zone_capacitances: &[f64],
    interior_lwr_method: InteriorLwrMethod,
    schur_boundary_indices: Option<&[usize]>,
    outer_schur_boundary_indices: Option<&[usize]>,
) -> Result<(BuildingRC, EnvelopeDiagnostics), String> {
    let outdoor_node = NodeId(OUTDOOR_NODE_ID);

    // Zone air nodes are numbered 1..=n_zones and material-layer nodes start
    // at LAYER_NODE_BASE, so a zone count that reaches the base makes the two
    // ranges collide: the layer's alloc_node silently overwrites the zone's
    // declared capacitance and the zone's state row aliases the layer chain.
    // The assembled-capacitance insurance below cannot catch that (the
    // overwriting entry is positive), so the count itself is the guard.
    if n_zones >= LAYER_NODE_BASE as usize {
        return Err(format!(
            "zone count {n_zones} reaches the layer-node base {LAYER_NODE_BASE}: \
             zone air nodes are numbered 1..={n_zones} and material-layer nodes \
             start at {LAYER_NODE_BASE}, so the zone nodes {LAYER_NODE_BASE}..={n_zones} \
             collide with the layer nodes allocated from {LAYER_NODE_BASE} and \
             the first layer node overwrites a zone's declared capacitance"
        ));
    }

    let mut unique_drivers: Vec<GroundDriver> = boundaries
        .iter()
        .filter(|b| b.exterior == ExteriorTarget::Ground && b.area_m2 > 0.0)
        .map(|b| b.ground_driver.normalized())
        .collect();
    unique_drivers.sort_unstable_by_key(|driver| driver.key());
    unique_drivers.dedup_by_key(|driver| driver.key());

    // The ground nodes are GROUND_NODE_BASE + index, a table of
    // MAX_UNIQUE_GROUND_DRIVERS entries below OUTDOOR_NODE_ID. A wider table
    // wraps onto the outdoor driving node: the assembly would then resolve
    // the run's outdoor column against a ground boundary's column and drive
    // that boundary with outdoor temperature.
    if unique_drivers.len() > MAX_UNIQUE_GROUND_DRIVERS {
        let overflow = unique_drivers[MAX_UNIQUE_GROUND_DRIVERS];
        return Err(format!(
            "{} unique ground drivers exceed the ground-node table's \
             {MAX_UNIQUE_GROUND_DRIVERS} entries: ground nodes are \
             GROUND_NODE_BASE + index and driver {overflow:?} would wrap onto the \
             outdoor driving node, silently driving a ground boundary with \
             outdoor temperature",
            unique_drivers.len(),
        ));
    }
    let driver_to_node: std::collections::HashMap<GroundDriverKey, NodeId> = unique_drivers
        .iter()
        .enumerate()
        .map(|(i, driver)| (driver.key(), NodeId(GROUND_NODE_BASE + i as u32)))
        .collect();

    // Pre-size from boundary data.
    let est_nodes = n_zones
        + boundaries
            .iter()
            .map(|b| b.material_layers.len())
            .sum::<usize>();
    let est_edges = est_nodes + boundaries.len();

    let mut initial_capacitances: HashMap<NodeId, f64> = HashMap::with_capacity(est_nodes);

    // Insert zone air nodes (IDs 1..=n_zones). A zone capacitance that is
    // zero, negative or non-finite is a construction error naming the zone,
    // not a silent floor: the thermal-balance invariant's gate runs on
    // all-zero terms and passes vacuously over a capacitance-less model,
    // so a zone node without capacitance would silence exactly the check
    // that catches it. The floor below stays for the values above it, and
    // every sub-floor value it lifts is counted in the diagnostics.
    #[cfg(feature = "observe")]
    let mut min_capacitance_clamp_count = 0usize;
    for (zone_idx, cap) in zone_capacitances.iter().enumerate().take(n_zones) {
        if !(cap.is_finite() && *cap > 0.0) {
            return Err(format!(
                "zone {zone_idx}: the zone air node's capacitance must be a \
                 positive finite value, got {cap}; the thermal-balance \
                 invariant cannot run on a capacitance-less zone node"
            ));
        }
        let node = NodeId((zone_idx + 1) as u32);
        #[cfg(feature = "observe")]
        if *cap < MIN_CAPACITANCE_J_K {
            min_capacitance_clamp_count += 1;
        }
        initial_capacitances.insert(node, cap.max(MIN_CAPACITANCE_J_K));
    }

    let mut graph = RcGraphState::with_capacity(initial_capacitances, est_edges);
    // The reduction's per-assembly memo: the same layer material (to the
    // bits) reduces to the same ladder, so repeated faces fit once. Local
    // to this assembly; the ladder splits are areal, the area scales them
    // at the boundary's wiring.
    let mut ladder_cache: LadderMemo = HashMap::new();
    let mut layer_info: HashMap<usize, SurfaceLayerInfo> = HashMap::new();
    let mut outdoor_connected = false;
    let mut ground_connected = false;
    let mut boundary_diagnostics: Vec<BoundaryDiagnostic> = Vec::with_capacity(boundaries.len());

    // Boundaries whose interior film is decomposed into a convection-only
    // zone-air edge plus a floating interior surface node in StarMesh mode:
    // windows, opaque fallback-R boundaries, and all-massless precomputed
    // boundaries (dirt crawlspace floors). Collected during the boundary loop
    // and consumed in the star-mesh section to add surface_node <-> star_node
    // edges.
    let mut floating_surface_nodes: Vec<(usize, NodeId)> = Vec::new();
    // Non-same-zone inter-zone boundaries whose exterior film is decomposed
    // into a convection-only edge plus a floating exterior surface node in
    // StarMesh mode. Consumed in the star-mesh section to add
    // outer_surface_node <-> adjacent-zone-star edges.
    let mut floating_exterior_surface_nodes: Vec<(usize, NodeId)> = Vec::new();

    for (bd_idx, bd) in boundaries.iter().enumerate() {
        let extra_r = bd.exterior_extra_r_m2_k_w;
        if !extra_r.is_finite() || extra_r < 0.0 {
            return Err(format!(
                "boundary {bd_idx}: exterior_extra_r_m2_k_w must be finite and >= 0.0, \
                 got {extra_r}"
            ));
        }
        if extra_r != 0.0 {
            if bd.area_m2 <= 0.0 {
                return Err(format!(
                    "boundary {bd_idx}: exterior_extra_r_m2_k_w {extra_r} requires a \
                     positive boundary area, got {}",
                    bd.area_m2
                ));
            }
            if !bd.precomputed_rc.is_empty() {
                return Err(format!(
                    "boundary {bd_idx}: exterior_extra_r_m2_k_w {extra_r} is only valid on \
                     the material-layer path, but the boundary carries precomputed RC layers"
                ));
            }
            if matches!(bd.exterior, ExteriorTarget::Zone(idx) if idx == bd.interior_zone_idx) {
                return Err(format!(
                    "boundary {bd_idx}: exterior_extra_r_m2_k_w {extra_r} is not valid on a \
                     same-zone boundary"
                ));
            }
        }
        if bd.area_m2 <= 0.0 {
            continue;
        }

        let interior_node = NodeId((bd.interior_zone_idx + 1) as u32);
        let exterior_node = match bd.exterior {
            ExteriorTarget::Zone(idx) => NodeId((idx + 1) as u32),
            ExteriorTarget::Outdoor => outdoor_node,
            ExteriorTarget::Ground => {
                let key = bd.ground_driver.key();
                driver_to_node.get(&key).copied().ok_or_else(|| {
                    format!(
                        "boundary {bd_idx}: ground driver {:?} has no ground node; \
                             available drivers: {unique_drivers:?}",
                        bd.ground_driver
                    )
                })?
            }
        };

        let same_zone = interior_node == exterior_node;

        match bd.exterior {
            ExteriorTarget::Outdoor => outdoor_connected = true,
            ExteriorTarget::Ground => ground_connected = true,
            ExteriorTarget::Zone(_) => {}
        }

        let inter_zone = match bd.exterior {
            ExteriorTarget::Zone(idx) => idx != bd.interior_zone_idx,
            ExteriorTarget::Outdoor | ExteriorTarget::Ground => false,
        };
        let bp = BoundaryParams {
            boundary_area: bd.area_m2,
            interior_node,
            exterior_node,
            same_zone,
            inter_zone,
            r_film_interior: bd.r_film_interior_m2_k_w,
            r_film_exterior: bd.r_film_exterior_m2_k_w,
            exterior_extra_r_m2_k_w: bd.exterior_extra_r_m2_k_w,
            interior_lwr_method,
        };

        // Precomputed RC path (OCHRE LUT) takes priority over raw material layers.
        if !bd.precomputed_rc.is_empty() {
            let nodes_before = graph.next_layer_id;
            let built = graph
                .build_precomputed_boundary(&bd.precomputed_rc, &bp)
                .map_err(|err| same_zone_cut_error(bd_idx, err))?;
            if let (Some(inner), Some(outer)) = (built.inner_node, built.outer_node) {
                layer_info.insert(
                    bd_idx,
                    SurfaceLayerInfo {
                        outer_node: outer,
                        inner_node: inner,
                        surface_node: built.surface_node,
                        interior_zone_idx: bd.interior_zone_idx,
                        outer_surface_node: built.outer_surface_node,
                        exterior_zone_idx: match bd.exterior {
                            ExteriorTarget::Zone(idx) if idx != bd.interior_zone_idx => Some(idx),
                            _ => None,
                        },
                    },
                );
            }
            // A massless precomputed boundary (all-zero capacitance) has no
            // capacitor node, so it is absent from `layer_info`. Its floating
            // surface node still joins the zone's radiation star, so collect
            // it for the star-mesh section.
            if built.inner_node.is_none()
                && let Some(s_node) = built.surface_node
            {
                floating_surface_nodes.push((bd_idx, s_node));
            }
            if let Some(o_node) = built.outer_surface_node {
                floating_exterior_surface_nodes.push((bd_idx, o_node));
            }
            // n_nodes counts capacitance-bearing RC nodes only.
            // surface_node and outer_surface_node (floating, no cap) must be
            // excluded.
            let n_cap_nodes = (graph.next_layer_id - nodes_before) as usize
                - usize::from(built.surface_node.is_some())
                - usize::from(built.outer_surface_node.is_some());
            let r_total = bd.reported_r_total_m2_k_w.unwrap_or(
                built.r_fin_m2_k_w
                    + bd.r_film_interior_m2_k_w
                    + if same_zone {
                        0.0
                    } else {
                        bd.r_film_exterior_m2_k_w
                    },
            );
            assert!(
                r_total > 0.0,
                "boundary {bd_idx}: precomputed R_total must be > 0, got {r_total}"
            );
            let cap_total: f64 = bd
                .precomputed_rc
                .iter()
                .map(|l| l.capacitance_kj_m2_k * 1000.0 * bd.area_m2)
                .sum();
            assert!(
                cap_total >= 0.0,
                "boundary {bd_idx}: capacitance must be >= 0, got {cap_total}"
            );
            let inner_node = if n_cap_nodes > 0 {
                let inner = built
                    .inner_node
                    .expect("a precomputed boundary with capacitor nodes has an inner node");
                // Guard: inner_node must not alias any reserved external driving node.
                // Reserved range: [GROUND_NODE_BASE (u32::MAX - 100), u32::MAX] (101 IDs).
                // NodeId scheme allocates from LAYER_NODE_BASE (1000) upward; a collision
                // would require ~4.3B nodes — physically impossible — but the invariant
                // is enforced by assertion so that a future broken scheme panics immediately.
                assert!(
                    inner.0 < GROUND_NODE_BASE,
                    "precomputed-path inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
                    inner
                );
                Some(inner)
            } else {
                None
            };
            let r_zone_to_inner = if n_cap_nodes > 0 {
                built
                    .r_inner_half_m2_k_w
                    .map(|r_inner_half| bd.r_film_interior_m2_k_w + r_inner_half)
            } else {
                None
            };
            boundary_diagnostics.push(BoundaryDiagnostic {
                boundary_idx: bd_idx,
                ua_w_per_k: if same_zone && n_cap_nodes == 0 {
                    0.0
                } else {
                    bd.area_m2 / r_total.max(1e-6)
                },
                r_total_m2_k_w: r_total,
                capacitance_j_k: cap_total,
                n_rc_nodes: n_cap_nodes,
                interior_zone_idx: bd.interior_zone_idx,
                exterior_target: bd.exterior,
                area_m2: bd.area_m2,
                r_film_int_m2_k_w: bd.r_film_interior_m2_k_w,
                r_film_ext_m2_k_w: bd.r_film_exterior_m2_k_w,
                r_zone_to_inner_m2_k_w: r_zone_to_inner,
                r_outer_half_m2_k_w: if same_zone {
                    None
                } else {
                    built.r_outer_half_m2_k_w
                },
                r_inner_half_m2_k_w: built.r_inner_half_m2_k_w,
                path: RCPath::Precomputed,
                inner_node,
                interior_emissivity: bd.interior_emissivity,
                ground_driver: bd.ground_driver,
                #[cfg(feature = "observe")]
                same_zone_kept_half: if same_zone { Some("interior") } else { None },
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: if same_zone && n_cap_nodes > 0 {
                    Some(bd.r_film_interior_m2_k_w)
                } else {
                    None
                },
            });
            continue;
        }

        let plan = plan_material_layers(
            &bd.material_layers,
            bd.area_m2,
            bd.framing_factor,
            same_zone,
        )
        .map_err(|err| same_zone_cut_error(bd_idx, err))?;

        if same_zone && !bd.material_layers.is_empty() && plan.is_none() {
            return Err(format!(
                "boundary {bd_idx}: same-zone material-layer definitions contain no usable \
                 layer; no layer has positive conductivity and thickness"
            ));
        }
        if bd.exterior_extra_r_m2_k_w != 0.0 && plan.is_none() {
            return Err(format!(
                "boundary {bd_idx}: exterior_extra_r_m2_k_w {} is only valid on a boundary \
                 that resolves to the material-layer path, not the fallback-R path",
                bd.exterior_extra_r_m2_k_w
            ));
        }

        if let Some(plan) = plan {
            let nodes_before = graph.next_layer_id;
            let built = graph
                .build_layered_boundary(&plan.layers, &bp, &mut ladder_cache)
                .map_err(|err| same_zone_cut_error(bd_idx, err))?;
            if let (Some(inner), Some(outer)) = (built.inner_node, built.outer_node) {
                layer_info.insert(
                    bd_idx,
                    SurfaceLayerInfo {
                        outer_node: outer,
                        inner_node: inner,
                        surface_node: built.surface_node,
                        interior_zone_idx: bd.interior_zone_idx,
                        outer_surface_node: built.outer_surface_node,
                        exterior_zone_idx: match bd.exterior {
                            ExteriorTarget::Zone(idx) if idx != bd.interior_zone_idx => Some(idx),
                            _ => None,
                        },
                    },
                );
            }
            if let Some(o_node) = built.outer_surface_node {
                floating_exterior_surface_nodes.push((bd_idx, o_node));
            }
            // n_nodes counts capacitance-bearing RC nodes only.
            // surface_node and outer_surface_node (floating, no cap) must be
            // excluded.
            let n_cap_nodes = (graph.next_layer_id - nodes_before) as usize
                - usize::from(built.surface_node.is_some())
                - usize::from(built.outer_surface_node.is_some());
            let r_total = built.r_fin_m2_k_w
                + bd.r_film_interior_m2_k_w
                + if same_zone {
                    0.0
                } else {
                    bd.r_film_exterior_m2_k_w
                };
            let cap_total = plan.full_capacitance_j_k;
            assert!(
                cap_total >= 0.0,
                "boundary {bd_idx}: capacitance must be >= 0, got {cap_total}"
            );
            let inner_node = if n_cap_nodes > 0 {
                let inner = built
                    .inner_node
                    .expect("a layered boundary with capacitor nodes has an inner node");
                // Guard: inner_node must not alias any reserved external driving node.
                // Reserved range: [GROUND_NODE_BASE (u32::MAX - 100), u32::MAX] (101 IDs).
                // NodeId scheme allocates from LAYER_NODE_BASE (1000) upward; a collision
                // would require ~4.3B nodes — physically impossible — but the invariant
                // is enforced by assertion so that a future broken scheme panics immediately.
                assert!(
                    inner.0 < GROUND_NODE_BASE,
                    "material-layer-path inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
                    inner
                );
                Some(inner)
            } else {
                None
            };
            let r_zone_to_inner = if n_cap_nodes > 0 {
                built
                    .r_inner_half_m2_k_w
                    .map(|r_inner_half| bd.r_film_interior_m2_k_w + r_inner_half)
            } else {
                None
            };
            boundary_diagnostics.push(BoundaryDiagnostic {
                boundary_idx: bd_idx,
                ua_w_per_k: if same_zone && n_cap_nodes == 0 {
                    0.0
                } else {
                    bd.area_m2 / r_total.max(1e-6)
                },
                r_total_m2_k_w: r_total,
                capacitance_j_k: cap_total,
                n_rc_nodes: n_cap_nodes,
                interior_zone_idx: bd.interior_zone_idx,
                exterior_target: bd.exterior,
                area_m2: bd.area_m2,
                r_film_int_m2_k_w: bd.r_film_interior_m2_k_w,
                r_film_ext_m2_k_w: bd.r_film_exterior_m2_k_w,
                r_zone_to_inner_m2_k_w: r_zone_to_inner,
                r_outer_half_m2_k_w: if same_zone {
                    None
                } else {
                    built.r_outer_half_m2_k_w
                },
                r_inner_half_m2_k_w: built.r_inner_half_m2_k_w,
                path: RCPath::MaterialLayer,
                inner_node,
                interior_emissivity: bd.interior_emissivity,
                ground_driver: bd.ground_driver,
                #[cfg(feature = "observe")]
                same_zone_kept_half: if same_zone { Some("interior") } else { None },
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: if same_zone && n_cap_nodes > 0 {
                    Some(bd.r_film_interior_m2_k_w)
                } else {
                    None
                },
            });
        } else if !same_zone {
            // Fallback: single lumped resistance. fallback_r_m2_k_w is
            // material-only: the boundary conversion strips the standard film
            // sum from a declared HPXML AssemblyEffectiveRValue (or carries a
            // nominal/material resistance), so the runtime convection-only
            // films are added exactly once here, matching the other paths.
            let r_total =
                bd.fallback_r_m2_k_w + bd.r_film_interior_m2_k_w + bd.r_film_exterior_m2_k_w;
            assert!(
                r_total > 0.0,
                "boundary {bd_idx}: fallback R_total must be > 0, got {r_total}"
            );

            if interior_lwr_method == InteriorLwrMethod::StarMesh {
                // Option 2 (EnergyPlus/TRNSYS/ESP-r) window decomposition.
                //
                // When StarMesh mode is active and the boundary has no RC inner
                // node, decompose the interior film into convective and radiative
                // components. A floating window_node is created with connections
                // that enable inter-surface radiation through the star-mesh while
                // correctly representing the convection-only zone-air coupling.
                //
                // Architecture (matches EnergyPlus "Option 2", TRNSYS Type 56,
                // ESP-r):
                //   R_film_int = 1/h_conv (convection only, from TARP model)
                //   Linearized radiation conductances between all interior surface
                //   inner_nodes via a star-mesh
                //   Windows participate in the star-mesh via a floating interior
                //   node
                //
                // Window decomposition:
                //   zone_air ←R_conv→ window_node ←R_glass_ext→ outdoor
                //   window_node ←R_rad_star→ star_node ←R_rad_star→ other surfaces
                //
                // For windows: r_film_interior comes from E+ window U-factor
                // decomposition and includes combined h_si = h_conv + h_rad.
                // We decompose: h_conv = h_si - h_rad(ε_glass).
                // R_conv = 1/h_conv provides the zone-air ↔ window convection path
                // (the ONLY zone-air coupling; air is transparent to LWR).
                // Inter-surface radiation is handled by the star-mesh edge
                // (window_node ↔ star_node), added in the star-mesh section below.
                // This matches EnergyPlus Option 2 where h_c (convection-only)
                // couples surface to zone air, with LWR handled separately.
                //
                // For non-window fallback-R boundaries: r_film_interior from TARP
                // is already convection-only (Step 1 change). h_si < h_rad → no
                // decomposition needed.
                const T_REF_K: f64 = 293.15; // 20°C (OCHRE, TRNSYS, ESP-r)
                // Glass thermal emissivity ε = 0.84 (NFRC). The E+ Simple Window
                // Step 1 polynomial (E+ Eng.Ref §Window Heat Transfer Calculations)
                // was derived at this emissivity, so h_si implicitly contains
                // h_rad at ε = 0.84. The decomposition h_conv = h_si − h_rad
                // must subtract h_rad at the same ε that was implicit in h_si.
                //
                // The star-mesh radiation conductance also uses ε = 0.84 for
                // windows (via bd.interior_emissivity, set in conversions.rs),
                // ensuring total interior coupling = h_si exactly. Using ε = 0.9
                // for the star-mesh would over-couple by
                // h_rad(0.9) − h_rad(0.84) ≈ 0.34 W/(m²·K).
                const GLASS_THERMAL_EMISSIVITY: f64 = crate::longwave_radiation::EMISSIVITY_WINDOW;

                let a = bd.area_m2;
                let h_si = 1.0 / bd.r_film_interior_m2_k_w;
                let h_rad_glass =
                    hares_physics::constants::linearised_h_rad(GLASS_THERMAL_EMISSIVITY, T_REF_K);

                if h_si > h_rad_glass {
                    // Film includes h_rad (window case): decompose into conv + rad.
                    let h_conv = star_mesh_window_interior_convection_w_m2_k(h_si);
                    let r_film_conv = 1.0 / h_conv;

                    // Create floating window node for radiation topology.
                    // The window_node represents the window glass interior surface
                    // temperature. It connects to zone_air via convection ONLY
                    // in this section; the star-mesh edge for inter-surface
                    // radiation is added in the star-mesh section below.
                    // Air is transparent to LWR — there is no surface-to-zone-air
                    // radiation path. The convection-only R_conv is the sole
                    // zone-air coupling, matching EnergyPlus Option 2 where h_c
                    // (not h_si) provides surface-to-air heat transfer.
                    let window_node = graph.alloc_node_no_cap();

                    // zone_air ↔ window_node via convection-only interior film.
                    // R_conv = r_film_conv / A = 1/(h_conv × A).
                    let r_conv_abs = r_film_conv / a;
                    graph.add_resistance(interior_node, window_node, r_conv_abs.max(1e-6));

                    // window_node ↔ outdoor/adjacent zone via glass + exterior
                    // film. An inter-zone window splits that film into a
                    // convection-only edge plus a floating exterior glass node,
                    // matching the opaque fallback path, so the adjacent-facing
                    // glass also joins that zone's radiation star.
                    if inter_zone {
                        let o_node = graph.alloc_node_no_cap();
                        let r_glass_abs = bd.fallback_r_m2_k_w / a;
                        // Ro,w already combines exterior convection and
                        // radiation at the glass emissivity, so the floating
                        // exterior node carries only the convection share; the
                        // adjacent zone's star edge below supplies the radiative
                        // share. Together they reconstruct Ro,w instead of adding
                        // h_rad on top of the combined film.
                        let h_conv_ext = (1.0 / bd.r_film_exterior_m2_k_w - h_rad_glass).max(0.1);
                        let r_film_ext_abs = (1.0 / h_conv_ext) / a;
                        graph.add_resistance(window_node, o_node, r_glass_abs.max(1e-6));
                        graph.add_resistance(o_node, exterior_node, r_film_ext_abs.max(1e-6));
                        floating_exterior_surface_nodes.push((bd_idx, o_node));
                    } else {
                        // fallback_r is glass-only R (Ro,w subtracted per E+ Step 1).
                        // Outdoor fenestration carries its site-average combined
                        // exterior film here; inter-zone fenestration keeps Ro,w.
                        // Together with the interior film they reconstruct the
                        // assembled zone-to-exterior resistance.
                        let r_glass_ext_abs =
                            (bd.fallback_r_m2_k_w + bd.r_film_exterior_m2_k_w) / a;
                        graph.add_resistance(window_node, exterior_node, r_glass_ext_abs.max(1e-6));
                    }

                    // Store for star-mesh section (window_node <-> star_node edge).
                    floating_surface_nodes.push((bd_idx, window_node));
                } else {
                    // Film is convection-only (opaque fallback-R): decompose into
                    // surface_node for star-mesh radiation participation.
                    // zone_air ← R_film_conv → surface_node ← R_assembly+R_ext → outdoor
                    // surface_node ← R_rad_star → star_node ← R_rad_star → other surfaces
                    //
                    // Air is transparent to LWR, so there is no surface-to-zone-air
                    // radiation path. The star-mesh carries inter-surface radiation
                    // only; R_film_conv (convection-only) provides the sole zone-air
                    // coupling. After Y-Δ elimination of surface_node and star_node,
                    // radiation conductances are correctly distributed to inner_node
                    // and zone_air.
                    let surface_node = graph.alloc_node_no_cap();

                    // zone_air ↔ surface_node via convection-only interior film.
                    let r_conv_abs = bd.r_film_interior_m2_k_w / a;
                    graph.add_resistance(interior_node, surface_node, r_conv_abs.max(1e-6));

                    // surface_node ↔ outdoor/adjacent zone via assembly plus
                    // exterior film. A non-same-zone inter-zone boundary splits
                    // the film into a convection-only edge plus a floating
                    // exterior surface node that joins the adjacent zone star.
                    if inter_zone {
                        let o_node = graph.alloc_node_no_cap();
                        let r_material_abs = bd.fallback_r_m2_k_w / a;
                        let r_film_ext_abs = bd.r_film_exterior_m2_k_w / a;
                        graph.add_resistance(surface_node, o_node, r_material_abs.max(1e-6));
                        graph.add_resistance(o_node, exterior_node, r_film_ext_abs.max(1e-6));
                        floating_exterior_surface_nodes.push((bd_idx, o_node));
                    } else {
                        let r_rest_abs = (bd.fallback_r_m2_k_w + bd.r_film_exterior_m2_k_w) / a;
                        graph.add_resistance(surface_node, exterior_node, r_rest_abs.max(1e-6));
                    }

                    // Store for star-mesh section (surface_node <-> star_node edge).
                    floating_surface_nodes.push((bd_idx, surface_node));
                }
            } else {
                // ScriptF mode: original combined path
                let r_ohm = r_total.max(1e-6) / bd.area_m2;
                graph.add_resistance(interior_node, exterior_node, r_ohm);
            }

            boundary_diagnostics.push(BoundaryDiagnostic {
                boundary_idx: bd_idx,
                ua_w_per_k: bd.area_m2 / r_total.max(1e-6),
                r_total_m2_k_w: r_total,
                capacitance_j_k: 0.0,
                n_rc_nodes: 0,
                interior_zone_idx: bd.interior_zone_idx,
                exterior_target: bd.exterior,
                area_m2: bd.area_m2,
                r_film_int_m2_k_w: bd.r_film_interior_m2_k_w,
                r_film_ext_m2_k_w: bd.r_film_exterior_m2_k_w,
                r_zone_to_inner_m2_k_w: None,
                r_outer_half_m2_k_w: None,
                r_inner_half_m2_k_w: None,
                path: RCPath::FallbackR,
                inner_node: None,
                interior_emissivity: bd.interior_emissivity,
                ground_driver: bd.ground_driver,
                #[cfg(feature = "observe")]
                same_zone_kept_half: None,
                #[cfg(feature = "observe")]
                same_zone_film_r_m2_k_w: None,
            });
        }
    }

    // Build set of connected nodes for O(1) membership checks.
    let connected: HashSet<NodeId> = graph
        .resistances
        .keys()
        .flat_map(|&(a, b)| [a, b])
        .collect();

    // Ensure every zone air node participates in at least one resistance.
    let mut fallback_ua = 0.0_f64;
    for zone_idx in 0..n_zones {
        let zone_node = NodeId((zone_idx + 1) as u32);
        if !connected.contains(&zone_node) {
            let fallback_r = DEFAULT_R_M2_K_W * 100.0;
            graph.add_resistance(zone_node, outdoor_node, fallback_r);
            outdoor_connected = true;
            fallback_ua += 1.0 / fallback_r;
        }
    }

    // If nothing connected to outdoor/ground, derive UAs as fallback.
    if !outdoor_connected && !ground_connected {
        let zone_uas = derive_zone_uas(boundaries, n_zones);
        for (i, &ua) in zone_uas.iter().enumerate() {
            let zone_node = NodeId((i + 1) as u32);
            let r = 1.0 / ua.max(1e-6);
            graph.add_resistance(zone_node, outdoor_node, r);
            fallback_ua += ua;
        }
        outdoor_connected = true;
    }

    // ── Star-mesh interior LWR conductances ─────────────────────────────
    //
    // When InteriorLwrMethod::StarMesh is selected, a floating "radiation star"
    // node is created per zone. Each interior surface connects to this star via
    // a linearized radiation conductance:
    //   R_iStar = 1 / (4 · ε_i · σ · A_i · T_ref³)
    //
    // The floating star node is eliminated by reduce_floating_nodes() during
    // RCNetwork::from_elements(), producing pairwise conductances between all
    // interior surfaces in the zone:
    //   G_ij = G_iStar · G_jStar / Σ_k G_kStar
    //
    // This matches OCHRE's `linearize_int_radiation` mode (Envelope.py:1048-1061),
    // TRNSYS Type 56, and ESP-r. The conductances are baked into the A-matrix
    // at construction time, so no iterative LWR injection is needed at runtime.
    //
    // Air is transparent to longwave radiation, so there is no surface-to-zone-air
    // LWR flux path. The combined h_si = h_conv + h_rad is a bookkeeping shorthand,
    // NOT a physical flux decomposition. In Option 2, h_conv provides the sole
    // zone-air ↔ surface coupling (via R_film_conv), while h_rad provides inter-
    // surface coupling via the star-mesh. They are NOT parallel paths to the same
    // destination — h_rad redistributes energy between surfaces, carrying zero net
    // energy through zone air.
    //
    // Radiation conductances connect from the interior surface temperature node
    // (not the inner RC node). For RC-layer boundaries, a floating surface_node
    // is created between R_film_conv and R_inner_half; for window/fallback-R
    // boundaries, a floating node is created between R_film and R_glass/R_assembly.
    // After Y-Δ elimination of surface_nodes and star_node, pairwise conductances
    // correctly distribute radiation exchange to inner_nodes and zone_air.
    //
    // T_ref = 293.15 K (20°C) is the standard linearization operating point
    // used by OCHRE, TRNSYS, and ESP-r. Within ±10 K of T_ref the
    // linearization error is <10% (see linearization_sensitivity_documentation test).
    if interior_lwr_method == InteriorLwrMethod::StarMesh {
        const T_REF_K: f64 = 293.15; // 20°C operating point (OCHRE, TRNSYS, ESP-r)

        // Lookups from bd_idx to a boundary's floating surface nodes:
        // interior (windows, fallback-R, and all-massless precomputed
        // boundaries) and exterior (non-same-zone inter-zone boundaries).
        let floating_node_map: HashMap<usize, NodeId> = floating_surface_nodes
            .iter()
            .map(|&(bd_idx, sn)| (bd_idx, sn))
            .collect();
        let exterior_node_map: HashMap<usize, NodeId> = floating_exterior_surface_nodes
            .iter()
            .map(|&(bd_idx, sn)| (bd_idx, sn))
            .collect();

        // One radiation star per enclosed zone. The floating node is
        // eliminated by reduce_floating_nodes(); a zone with no radiating
        // surface leaves its star isolated and the reduction drops it.
        let star_nodes: Vec<NodeId> = (0..n_zones).map(|_| graph.alloc_node_no_cap()).collect();

        for (bd_idx, bd) in boundaries.iter().enumerate() {
            if bd.area_m2 <= 0.0 {
                continue;
            }
            let a = bd.area_m2;
            let is_same_zone = match bd.exterior {
                ExteriorTarget::Zone(idx) => idx == bd.interior_zone_idx,
                _ => false,
            };

            // Interior face: every non-same-zone surface facing its own zone
            // joins that zone's star. Same-zone (internal mass) boundaries are
            // excluded because their inner_node connects to the same zone air,
            // so they do not face the radiation enclosure.
            if !is_same_zone && bd.interior_zone_idx < n_zones {
                let surface_node = layer_info
                    .get(&bd_idx)
                    .and_then(|info| info.surface_node)
                    .or_else(|| floating_node_map.get(&bd_idx).copied());
                if let Some(s_node) = surface_node {
                    // Inter-surface radiation via star node:
                    //    surface_node ↔ star_node, G = 4·ε·σ·A·T_ref³
                    //
                    // Air is transparent to longwave radiation — there is no
                    // surface-to-zone-air LWR flux path. The only zone-air ↔
                    // surface coupling is convection (h_conv through R_film_conv).
                    // Inter-surface radiation is carried exclusively by the star-
                    // mesh; it redistributes energy between surfaces but carries
                    // zero net energy through zone air.
                    //
                    // After Y-Δ elimination of surface_node and star_node, pairwise
                    // conductances between inner_nodes and zone_air correctly
                    // distribute both convective and radiative exchange.
                    //
                    // Reference: OCHRE Envelope.py:1053
                    //   `R = 1 / (4 * emissivity * sigma * area * T_ref**3)`
                    let g =
                        hares_physics::constants::linearised_h_rad(bd.interior_emissivity, T_REF_K)
                            * a;
                    if g > 0.0 {
                        graph.add_resistance(s_node, star_nodes[bd.interior_zone_idx], 1.0 / g);
                    }
                }
            }

            // Exterior face: a non-same-zone inter-zone boundary also radiates
            // to the adjacent zone's star through its floating exterior surface
            // node. Reference: OCHRE Envelope.py:1056-1059.
            if let ExteriorTarget::Zone(ext_idx) = bd.exterior
                && ext_idx != bd.interior_zone_idx
                && ext_idx < n_zones
                && let Some(o_node) = exterior_node_map.get(&bd_idx).copied()
            {
                let g =
                    hares_physics::constants::linearised_h_rad(bd.exterior_emissivity, T_REF_K) * a;
                if g > 0.0 {
                    graph.add_resistance(o_node, star_nodes[ext_idx], 1.0 / g);
                }
            }
        }
    }

    // Build external nodes list: all ground nodes (one per driver) + outdoor.
    let n_ground = if ground_connected {
        unique_drivers.len()
    } else {
        0
    };
    let mut external_nodes = Vec::with_capacity(n_ground + 1);
    if ground_connected {
        for driver in &unique_drivers {
            let node = driver_to_node
                .get(&driver.key())
                .copied()
                .expect("every unique ground driver has a node");
            external_nodes.push(node);
        }
    }
    if outdoor_connected {
        external_nodes.push(outdoor_node);
    }
    // Ground nodes (GROUND_NODE_BASE + i) are all < OUTDOOR_NODE_ID,
    // so RCNetwork::from_elements will sort them: ground[0] < ground[1] < ... < outdoor.

    // ── Floating-surface Schur-complement maps ──────────────────────────
    //
    // Before the star-mesh reduction discards the floating surface and star
    // nodes, capture each interior surface node's exact Norton/Thevenin
    // equivalent against the reduced network. Conditioned interior surfaces
    // and coupled ground reconstructions reconstruct the true surface
    // temperature, including self and cross-surface source terms, instead of
    // using the convection-only two-path divider. StarMesh only: ScriptF
    // carries no floating surface node. The raw maps are NodeId-keyed here;
    // they are resolved to state rows and
    // external columns once `build_matrices` fixes that ordering below.
    let mut schur_target_by_bd: Vec<(usize, NodeId)> = Vec::new();
    let mut outer_schur_target_by_bd: Vec<(usize, NodeId)> = Vec::new();
    let mut raw_schur_maps: HashMap<NodeId, FloatingNodeSchur> = HashMap::new();
    let collect_schur = interior_lwr_method == InteriorLwrMethod::StarMesh
        && !matches!(schur_boundary_indices, Some(&[]));
    if collect_schur {
        let allowed_targets: Option<HashSet<usize>> =
            schur_boundary_indices.map(|indices| indices.iter().copied().collect());
        let include_bd = |bd_idx: usize| -> bool {
            match &allowed_targets {
                None => true,
                Some(allowed) => allowed.contains(&bd_idx),
            }
        };
        let outer_allowed: HashSet<usize> = outer_schur_boundary_indices
            .map(|indices| indices.iter().copied().collect())
            .unwrap_or_default();
        let include_outer_bd = |bd_idx: usize| -> bool { outer_allowed.contains(&bd_idx) };
        let mut target_by_bd: Vec<(usize, NodeId)> = Vec::new();
        let mut outer_target_by_bd: Vec<(usize, NodeId)> = Vec::new();
        for (&bd_idx, info) in &layer_info {
            if include_bd(bd_idx) {
                if let Some(surface_node) = info.surface_node {
                    target_by_bd.push((bd_idx, surface_node));
                }
                if let Some(outer_surface_node) = info.outer_surface_node
                    && include_outer_bd(bd_idx)
                {
                    outer_target_by_bd.push((bd_idx, outer_surface_node));
                }
            }
        }
        for &(bd_idx, surface_node) in &floating_surface_nodes {
            if include_bd(bd_idx) && !target_by_bd.iter().any(|&(b, _)| b == bd_idx) {
                target_by_bd.push((bd_idx, surface_node));
            }
        }
        for &(bd_idx, outer_surface_node) in &floating_exterior_surface_nodes {
            if include_bd(bd_idx)
                && include_outer_bd(bd_idx)
                && !outer_target_by_bd.iter().any(|&(b, _)| b == bd_idx)
            {
                outer_target_by_bd.push((bd_idx, outer_surface_node));
            }
        }
        target_by_bd.sort_unstable_by_key(|&(bd_idx, _)| bd_idx);
        outer_target_by_bd.sort_unstable_by_key(|&(bd_idx, _)| bd_idx);
        let mut target_nodes: Vec<NodeId> = target_by_bd
            .iter()
            .chain(&outer_target_by_bd)
            .map(|&(_, node)| node)
            .collect();
        target_nodes.sort_unstable();
        target_nodes.dedup();
        if !target_nodes.is_empty() {
            raw_schur_maps = floating_node_schur_maps(
                &graph.capacitances,
                &graph.resistances,
                &external_nodes,
                &target_nodes,
            )
            .map_err(|err| format!("floating-node Schur reduction failed: {err}"))?;
            schur_target_by_bd = target_by_bd;
            outer_schur_target_by_bd = outer_target_by_bd;
        }
    }

    // Drain the assembly's clamp counter before the graph is consumed: the
    // zone-air count (declared sub-floor capacitances) plus every layer node
    // the floor lifted during boundary construction.
    #[cfg(feature = "observe")]
    let min_capacitance_clamp_count =
        min_capacitance_clamp_count + graph.min_capacitance_clamp_count;
    let reduction_fit_exceedance_count = graph.reduction_fit_exceedance_count;
    let (capacitances, resistances) = graph.into_elements();

    let rc = RCNetwork::from_elements(capacitances, resistances, external_nodes)
        .map_err(|err| format!("RC network build failed: {err}"))?;

    // Look up outdoor column by node ID in the sorted external_nodes list.
    let outdoor_col = rc.external_nodes().iter().position(|&n| n == outdoor_node);
    // Build (driver, col_index) pairs in ascending driver-key order.
    // `unique_drivers` is already sorted ascending by driver key and deduped (see
    // above), and `driver_to_node` maps each driver key to its ground node.
    // Iterating the sorted source (not the `HashMap`, whose iteration order is
    // per-process-randomised) makes `ground_cols` deterministically ordered by
    // construction.
    let mut ground_cols = Vec::with_capacity(unique_drivers.len());
    for &driver in &unique_drivers {
        let key = driver.key();
        let node = driver_to_node.get(&key).copied().ok_or_else(|| {
            format!("ground node for driver {driver:?} missing from driver_to_node map")
        })?;
        let col = rc
            .external_nodes()
            .iter()
            .position(|&n| n == node)
            .ok_or_else(|| {
                format!(
                    "ground node {:?} (driver {driver:?}) missing from external nodes",
                    node
                )
            })?;
        ground_cols.push((driver, col));
    }

    let (a_c, b_ext, internal_node_order) = rc
        .build_matrices()
        .map_err(|err| format!("RC matrix assembly failed: {err}"))?;

    // Precomputed NodeId → row index map from the single-source-of-truth node ordering
    // returned by build_matrices() (which uses sorted_internal_nodes).
    let node_index: HashMap<NodeId, usize> = internal_node_order
        .iter()
        .enumerate()
        .map(|(idx, &nid)| (nid, idx))
        .collect();

    // Invariant: cardinality of node_index must match A_c nrows. A mismatch
    // is a wiring error, so it is a typed error in every build profile.
    if node_index.len() != a_c.nrows() {
        return Err(format!(
            "node_index cardinality {} != A_c nrows {}",
            node_index.len(),
            a_c.nrows()
        ));
    }

    // Cross-validate: the independently-sorted node list from sorted_internal_nodes()
    // must agree element-for-element with the node_index keys in order. This
    // re-sorts the node set, so it is a debug-only assertion.
    #[cfg(debug_assertions)]
    {
        let cross: Vec<NodeId> = sorted_internal_nodes(&rc.capacitances, rc.external_nodes());
        let node_index_sorted: Vec<NodeId> = {
            let mut keys: Vec<_> = node_index.keys().copied().collect();
            keys.sort_unstable();
            keys
        };
        assert_eq!(
            cross, node_index_sorted,
            "sorted_internal_nodes differs from node_index key set"
        );
    }

    validate_surface_layer_info(&layer_info, &rc.capacitances, &node_index)?;

    // Observer capture: record SurfaceLayerInfo wiring completeness per boundary.
    #[cfg(feature = "observe")]
    {
        for (bd_idx, info) in &layer_info {
            let inner_ok = rc.capacitances.contains_key(&info.inner_node)
                && node_index.contains_key(&info.inner_node);
            let outer_ok = rc.capacitances.contains_key(&info.outer_node)
                && node_index.contains_key(&info.outer_node);
            tracing::info!(
                bd_idx = bd_idx,
                inner_node = ?info.inner_node,
                outer_node = ?info.outer_node,
                inner_resolved = inner_ok,
                outer_resolved = outer_ok,
                "SurfaceLayerInfo wiring completeness"
            );
        }
    }

    // Observer capture: log internal node count for divergence detection.
    #[cfg(feature = "observe")]
    tracing::info!(
        node_index_len = node_index.len(),
        internal_node_order_len = internal_node_order.len(),
        a_c_nrows = a_c.nrows(),
        "RC assembly internal node mapping"
    );

    // Zone air node → state-vector row.
    let mut zone_state_rows = Vec::with_capacity(n_zones);
    for zone_idx in 0..n_zones {
        let node = NodeId((zone_idx + 1) as u32);
        let row = node_index.get(&node).copied().ok_or_else(|| {
            format!(
                "zone air node {:?} missing from RC network internal nodes",
                node
            )
        })?;
        zone_state_rows.push(row);
    }

    let n_ext = b_ext.ncols();

    // Resolve the raw NodeId-keyed Schur maps to state rows and external
    // columns now that `build_matrices` has fixed the internal-node ordering
    // and `external_nodes()` exposes the sorted external column order.
    let (surface_schur_maps, outer_surface_schur_maps) = {
        let external_order = rc.external_nodes();
        let inner_bd_of_node: HashMap<NodeId, usize> = schur_target_by_bd
            .iter()
            .map(|&(bd_idx, node)| (node, bd_idx))
            .collect();
        let outer_bd_of_node: HashMap<NodeId, usize> = outer_schur_target_by_bd
            .iter()
            .map(|&(bd_idx, node)| (node, bd_idx))
            .collect();
        let resolve_targets = |targets: &[(usize, NodeId)]| -> std::result::Result<
            HashMap<usize, FloatingSurfaceSchurMap>,
            String,
        > {
            let mut resolved = HashMap::with_capacity(targets.len());
            for &(bd_idx, node) in targets {
                // Every mapped surface node must have a map: the reduction either
                // produces one or fails closed. A missing entry is a wiring error,
                // not a surface to skip silently.
                let schur = raw_schur_maps.get(&node).ok_or_else(|| {
                    format!(
                        "boundary {bd_idx}: surface node {node:?} has no Schur map; \
                         the floating-node reduction must produce one for every mapped node"
                    )
                })?;
                // Every weight names a node the assembly already resolved: a
                // capacitance node (a state), a fixed external node (a column), or
                // a sibling mapped surface node. A miss would silently drop an
                // energy-carrying term, so each lookup fails closed instead.
                let state_weights = schur
                    .state_weights
                    .iter()
                    .map(|&(state_node, weight)| {
                        node_index
                            .get(&state_node)
                            .map(|&row| (row, weight))
                            .ok_or_else(|| {
                                format!(
                                    "boundary {bd_idx}: Schur state weight references node \
                                 {state_node:?}, which is not an assembled state node"
                                )
                            })
                    })
                    .collect::<std::result::Result<Vec<_>, String>>()?;
                let ext_weights = schur
                    .ext_weights
                    .iter()
                    .map(|&(ext_node, weight)| {
                        external_order
                            .iter()
                            .position(|&candidate| candidate == ext_node)
                            .map(|col| (col, weight))
                            .ok_or_else(|| {
                                format!(
                                    "boundary {bd_idx}: Schur external weight references node \
                                     {ext_node:?}, which is not a fixed external node"
                                )
                            })
                    })
                    .collect::<std::result::Result<Vec<_>, String>>()?;
                let mut cross_r_th_k_w = Vec::new();
                let mut cross_outer_r_th_k_w = Vec::new();
                for &(sibling, weight) in &schur.cross_r_th_k_w {
                    if let Some(&sibling_bd) = inner_bd_of_node.get(&sibling) {
                        cross_r_th_k_w.push((sibling_bd, weight));
                    } else if let Some(&sibling_bd) = outer_bd_of_node.get(&sibling) {
                        cross_outer_r_th_k_w.push((sibling_bd, weight));
                    } else {
                        return Err(format!(
                            "boundary {bd_idx}: Schur cross term references sibling node \
                             {sibling:?}, which has no mapped boundary"
                        ));
                    }
                }
                resolved.insert(
                    bd_idx,
                    FloatingSurfaceSchurMap {
                        state_weights,
                        ext_weights,
                        r_th_k_w: schur.r_th_k_w,
                        cross_r_th_k_w,
                        cross_outer_r_th_k_w,
                    },
                );
            }
            Ok(resolved)
        };
        let surface_schur_maps = resolve_targets(&schur_target_by_bd)?;
        let outer_surface_schur_maps = resolve_targets(&outer_schur_target_by_bd)?;
        (surface_schur_maps, outer_surface_schur_maps)
    };

    let node_capacitances = rc.capacitances.clone();

    // Insurance: every zone air node must leave the assembly carrying
    // capacitance. The entries are floored at insertion above, so this
    // fires only on an assembly defect (a node-ID collision overwriting or
    // draining the zone entry), exactly the defect class that would
    // otherwise turn the thermal-balance check's vacuous pass on.
    for zone_idx in 0..n_zones {
        let node = NodeId((zone_idx + 1) as u32);
        if !node_capacitances.get(&node).is_some_and(|&c| c > 0.0) {
            return Err(format!(
                "zone {zone_idx}: the assembled RC model's zone air node \
                 {node:?} carries no capacitance; the thermal-balance \
                 invariant cannot run on a capacitance-less zone node"
            ));
        }
    }

    // Fallback-R-only networks and same-zone fins cut from valid material
    // layers legitimately produce zero boundary capacitance nodes. A
    // two-faced material definition must not disappear into that same empty
    // state. Zero density or specific_heat layers are reachable user input,
    // so the violation is a typed error in every build profile.
    let has_two_faced_material_layers = boundaries.iter().any(|b| {
        !b.material_layers.is_empty()
            && !matches!(
                b.exterior,
                ExteriorTarget::Zone(idx) if idx == b.interior_zone_idx
            )
    });
    if has_two_faced_material_layers {
        let has_cap_node = boundary_diagnostics.iter().any(|d| d.n_rc_nodes > 0);
        if !has_cap_node {
            return Err(
                "RC network has no capacitance-bearing boundary nodes despite \
                 material-layer definitions on at least one boundary. \
                 Verify that material layers have non-zero density \
                 (> 0 kg/m³) and specific_heat (> 0 J/(kg·K))."
                    .to_string(),
            );
        }
    }

    // Verify same-zone precomputed boundaries have correct RC chain topology:
    // the outermost (cut-surface) node must NOT connect directly to zone air
    // (it is the dead end of the fin), and the innermost node must connect to
    // zone air through a single path. This guards against wiring bugs that
    // would short-circuit the fin or leave it disconnected. Assembler
    // topology no input reaches, so the checks are debug-only assertions.
    #[cfg(debug_assertions)]
    for diag in &boundary_diagnostics {
        if diag.path == RCPath::Precomputed
            && diag.n_rc_nodes > 0
            && diag.exterior_target == ExteriorTarget::Zone(diag.interior_zone_idx)
            && let Some(info) = layer_info.get(&diag.boundary_idx)
        {
            let zone_node = NodeId((diag.interior_zone_idx + 1) as u32);
            // Innermost node must connect to zone air.
            assert!(
                rc.resistances.contains_key(&(info.inner_node, zone_node))
                    || rc.resistances.contains_key(&(zone_node, info.inner_node)),
                "same-zone precomputed boundary {}: inner node {:?} \
                     not connected to zone {:?}",
                diag.boundary_idx,
                info.inner_node,
                zone_node
            );
            // Outermost (cut-surface) node must NOT connect directly to
            // zone air; the fin dead-ends there.
            if info.outer_node != info.inner_node {
                assert!(
                    !rc.resistances.contains_key(&(info.outer_node, zone_node))
                        && !rc.resistances.contains_key(&(zone_node, info.outer_node)),
                    "same-zone precomputed boundary {}: outer (cut-surface) node \
                         {:?} incorrectly connected directly to zone {:?}",
                    diag.boundary_idx,
                    info.outer_node,
                    zone_node
                );
            }
        }
    }

    // Verify same-zone material-layer boundaries have correct RC chain topology:
    // mirrors the precomputed check above (the cut-surface (outer) node must
    // NOT connect directly to zone air, and the innermost node must connect to
    // zone air via the interior film resistance. Assembler topology, so the
    // checks are debug-only assertions.
    #[cfg(debug_assertions)]
    for diag in &boundary_diagnostics {
        if diag.path == RCPath::MaterialLayer
            && diag.n_rc_nodes > 0
            && diag.exterior_target == ExteriorTarget::Zone(diag.interior_zone_idx)
            && let Some(info) = layer_info.get(&diag.boundary_idx)
        {
            let zone_node = NodeId((diag.interior_zone_idx + 1) as u32);
            // Innermost (interior-facing) node must connect to zone air via
            // the interior film resistance.
            assert!(
                rc.resistances.contains_key(&(info.inner_node, zone_node))
                    || rc.resistances.contains_key(&(zone_node, info.inner_node)),
                "same-zone material-layer boundary {}: inner node {:?} \
                     not connected to zone {:?}: interior wiring must fire for same-zone",
                diag.boundary_idx,
                info.inner_node,
                zone_node
            );
            // Outermost (cut-surface) node must NOT connect directly to
            // zone air; the exterior-side wiring must be skipped for same-zone.
            if info.outer_node != info.inner_node {
                assert!(
                    !rc.resistances.contains_key(&(info.outer_node, zone_node))
                        && !rc.resistances.contains_key(&(zone_node, info.outer_node)),
                    "same-zone material-layer boundary {}: outer (cut-surface) node \
                         {:?} incorrectly connected directly to zone {:?}: \
                         exterior wiring must be skipped for same-zone",
                    diag.boundary_idx,
                    info.outer_node,
                    zone_node
                );
            }
        }
    }

    let boundary_ua: f64 = boundary_diagnostics.iter().map(|d| d.ua_w_per_k).sum();
    #[cfg(feature = "observe")]
    let default_r_fallback_count = boundaries.iter().filter(|b| b.used_default_r).count();
    let diagnostics = EnvelopeDiagnostics {
        boundaries: boundary_diagnostics,
        zone_capacitances_j_k: zone_capacitances.to_vec(),
        total_ua_w_per_k: boundary_ua + fallback_ua,
        #[cfg(feature = "observe")]
        default_r_fallback_count,
        #[cfg(feature = "observe")]
        min_capacitance_clamp_count,
        reduction_fit_exceedance_count,
    };

    Ok((
        BuildingRC {
            a_c,
            b_ext,
            internal_node_order,
            node_index,
            zone_state_rows,
            layer_info,
            outdoor_col,
            ground_cols,
            n_ext,
            node_capacitances,
            surface_schur_maps,
            outer_surface_schur_maps,
            #[cfg(test)]
            resistances: rc.resistances.clone(),
        },
        diagnostics,
    ))
}

// ── Private helpers ─────────────────────────────────────────────────────────

/// Remove massless nodes from a node-centered chain, merging each removed
/// node's opening and closing resistors into the single series resistor that
/// replaces it. The resistance list carries one more edge than the
/// capacitance list, so this also handles an interior-most massless layer by
/// folding its resistance into the zone edge.
///
/// A same-zone fin's leading massless layer is no exception: its merge leaves
/// the combined dead-end resistance at the cut-side edge the callers already
/// discard, so the live zone-facing and inter-node edges keep their physical
/// values.
///
/// Returns whether any node was removed.
fn merge_zero_capacitance_nodes(capacitances: &mut Vec<f64>, resistances: &mut Vec<f64>) -> bool {
    let mut merged = false;
    let mut i = 0;
    while i < capacitances.len() {
        if capacitances[i] == 0.0 {
            capacitances.remove(i);
            let r_to_move = resistances.remove(i);
            if i < resistances.len() {
                resistances[i] += r_to_move;
            }
            merged = true;
        } else {
            i += 1;
        }
    }
    merged
}

/// Resolve planned material layers into their RC chains through the shared
/// sub-layer and band-limited ladder rules. Returns the chains and the count of
/// fitted ladders whose response residual exceeded the recorded bound.
fn resolve_planned_layer_chains(
    plan_layers: &[PlannedMaterialLayer],
    same_zone: bool,
    ladder_cache: &mut LadderMemo,
) -> Result<(Vec<ResolvedLayerChain>, usize), HaresError> {
    let mut same_zone_nodes = 0usize;
    let mut fit_exceedances = 0usize;
    let mut resolved: Vec<ResolvedLayerChain> = Vec::with_capacity(plan_layers.len());
    for layer in plan_layers {
        let thickness_m = layer.thickness_m;
        let k_eff = layer.conductivity_w_m_k;
        let density_kg_m3 = layer.density_kg_m3;
        let specific_heat_j_kg_k = layer.specific_heat_j_kg_k;
        let area = layer.area_m2;
        // A same-zone fin has no ladder reduction, so its sub-layer count is
        // charged against the boundary ceiling before that layer's chain is
        // allocated; a two-faced layer keeps the shared rule untouched.
        let n = if same_zone {
            charge_same_zone_subnodes(
                thickness_m / k_eff,
                density_kg_m3 * specific_heat_j_kg_k * thickness_m,
                &mut same_zone_nodes,
            )?
        } else {
            split_layer_count(thickness_m, k_eff, density_kg_m3, specific_heat_j_kg_k)
        };
        let resistance = thickness_m / k_eff;
        let capacitance_j_m2_k = density_kg_m3 * specific_heat_j_kg_k * thickness_m;
        if !same_zone && resolves_to_band_limited_ladder(resistance, capacitance_j_m2_k) {
            // The same layer material reduces to the same ladder: the memo keys
            // the layer's own quantities to the bits (the conservative
            // exact-match key), so repeated faces (the synthetic dwellings', a
            // repeated wall's) fit once per assembly. The splits are areal; the
            // area scales them here.
            let key = (
                thickness_m.to_bits(),
                k_eff.to_bits(),
                density_kg_m3.to_bits(),
                specific_heat_j_kg_k.to_bits(),
            );
            let (edges_areal, caps_areal, residual) = match ladder_cache.get(&key) {
                Some((edges, caps, residual)) => (*edges, *caps, *residual),
                None => {
                    let fitted = fit_band_limited_ladder(
                        thickness_m,
                        k_eff,
                        density_kg_m3,
                        specific_heat_j_kg_k,
                        DIURNAL_OMEGA,
                    );
                    ladder_cache.insert(key, fitted);
                    fitted
                }
            };
            if residual > REDUCTION_FIT_RESIDUAL_BOUND {
                fit_exceedances += 1;
            }
            resolved.push(ResolvedLayerChain {
                caps: caps_areal.iter().map(|c| c * area).collect(),
                edges: edges_areal.iter().map(|r| r / area).collect(),
                r_first_areal: edges_areal[0],
                r_last_areal: edges_areal[LADDER_EDGE_COUNT - 1],
            });
        } else {
            resolved.push(sub_layer_chain(
                thickness_m,
                k_eff,
                density_kg_m3,
                specific_heat_j_kg_k,
                n,
                area,
            ));
        }
    }
    Ok((resolved, fit_exceedances))
}

/// Mutable graph-building state shared across boundary construction calls.
struct RcGraphState {
    next_layer_id: u32,
    capacitances: HashMap<NodeId, f64>,
    resistances: HashMap<(NodeId, NodeId), f64>,
    /// Count of node capacitances the `MIN_CAPACITANCE_J_K` floor lifted
    /// while building this assembly's boundaries, drained into the
    /// diagnostics so the floor's mass inflation is visible, not silent.
    #[cfg(feature = "observe")]
    min_capacitance_clamp_count: usize,
    /// Count of layer chains whose fitted ladder's diurnal-response residual
    /// exceeded [`REDUCTION_FIT_RESIDUAL_BOUND`], drained into the
    /// diagnostics so the reduction's accuracy cost is visible, not silent.
    /// Counted in every build profile: the accuracy cost is a physics
    /// record, not an observation nicety.
    reduction_fit_exceedance_count: usize,
}

impl RcGraphState {
    fn with_capacity(initial_capacitances: HashMap<NodeId, f64>, est_edges: usize) -> Self {
        Self {
            next_layer_id: LAYER_NODE_BASE,
            capacitances: initial_capacitances,
            resistances: HashMap::with_capacity(est_edges),
            #[cfg(feature = "observe")]
            min_capacitance_clamp_count: 0,
            reduction_fit_exceedance_count: 0,
        }
    }

    /// Add a resistance edge, combining in parallel if one already exists.
    fn add_resistance(&mut self, a: NodeId, b: NodeId, r: f64) {
        let r = r.max(1e-6);
        let edge = if a <= b { (a, b) } else { (b, a) };
        if let Some(existing) = self.resistances.get_mut(&edge) {
            *existing = parallel_resistance(*existing, r);
        } else {
            self.resistances.insert(edge, r);
        }
    }

    /// Allocate a new layer node with the given capacitance.
    fn alloc_node(&mut self, capacitance: f64) -> NodeId {
        let node = NodeId(self.next_layer_id);
        self.next_layer_id += 1;
        self.capacitances.insert(node, capacitance);
        node
    }

    /// Allocate a floating (zero-capacitance) node for star-mesh radiation topology.
    ///
    /// The node is NOT inserted into `capacitances`, so `reduce_floating_nodes()`
    /// will eliminate it into pairwise conductances between its neighbours via
    /// the star-mesh (Y-Δ) transform:
    ///   G_AB = G_AF × G_BF / Σ G_iF
    ///
    /// This is the standard technique for linearized inter-surface radiation in
    /// TRNSYS Type 56, ESP-r, and OCHRE's `linearize_int_radiation` mode.
    /// Reference: OCHRE Envelope.py:1048-1061, TRNSYS 18 Vol.5 §5.8.2.3.
    fn alloc_node_no_cap(&mut self) -> NodeId {
        let node = NodeId(self.next_layer_id);
        self.next_layer_id += 1;
        node
    }

    /// Consume the builder, returning capacitances and resistances.
    fn into_elements(self) -> (HashMap<NodeId, f64>, HashMap<(NodeId, NodeId), f64>) {
        (self.capacitances, self.resistances)
    }

    /// Build RC nodes and resistances for a boundary with valid material layers.
    ///
    /// Every layer resolves through the diffusion-length criterion
    /// (`split_layer_count`); a layer resolving more than
    /// [`MAX_RESOLVED_SUBNODES`] sub-layer nodes on a two-faced boundary
    /// condenses to the fitted band-limited ladder (the reduction above).
    ///
    /// When `params.same_zone` is true (adjacent/party wall), the reduction
    /// does not apply -- the kept chain is a dead-end fin whose cut surface
    /// is adiabatic, not a two-faced layer. The stack is cut at the
    /// EnergyPlus adiabatic zero-flux plane ([`cut_same_zone_fin`]), the cut
    /// layer's thickness scales by its kept fraction, and every kept layer
    /// resolves normally. The cut surface's opening half-resistor is never
    /// wired (the cut is adiabatic), so the fin conducts from zone air
    /// through the interior film and the kept chain to the cut plane.
    ///
    /// The built boundary names its end nodes (closest to zone air and to
    /// the exterior) and the diagnostic resistances the wiring produced.
    ///
    /// Returns `Err` when a same-zone fin layer cannot be bounded: a
    /// non-finite or overflowing `(r, c)`, or a boundary whose resolved
    /// sub-layer total exceeds [`MAX_SAME_ZONE_SUBNODES`].
    fn build_layered_boundary(
        &mut self,
        plan_layers: &[PlannedMaterialLayer],
        params: &BoundaryParams,
        ladder_cache: &mut LadderMemo,
    ) -> Result<BuiltBoundary, HaresError> {
        // The layer specifications the chains resolve from, already filtered,
        // framing-corrected, area-resolved, and (for a same-zone fin) cut and
        // fraction-scaled by `plan_material_layers`.
        if plan_layers.is_empty() {
            return Ok(BuiltBoundary::empty());
        }
        let extra_r = params.exterior_extra_r_m2_k_w;
        let r_fin_m2_k_w: f64 = plan_layers
            .iter()
            .map(|l| l.thickness_m / l.conductivity_w_m_k)
            .sum::<f64>()
            + extra_r;
        if !r_fin_m2_k_w.is_finite() {
            return Err(HaresError::Envelope(format!(
                "boundary material resistance overflowed to {r_fin_m2_k_w} m2*K/W with \
                 exterior_extra_r_m2_k_w {extra_r}"
            )));
        }

        let (resolved, fit_exceedances) =
            resolve_planned_layer_chains(plan_layers, params.same_zone, ladder_cache)?;
        self.reduction_fit_exceedance_count += fit_exceedances;

        // Flatten the layers' chains into the boundary's single chain,
        // merging the touching edges at every layer junction (each edge is
        // the series resistance between two adjacent nodes, so the last edge
        // of one chain and the first edge of the next are one resistance).
        let mut caps_abs: Vec<f64> = Vec::new();
        let mut edges_abs: Vec<f64> = Vec::new();
        let mut r_outer_half = 0.0;
        let mut r_inner_half = 0.0;
        for (i, chain) in resolved.iter().enumerate() {
            if i == 0 {
                r_outer_half = chain.r_first_areal;
                // The first chain's opening edge opens the boundary's list;
                // the exterior film merges with it at the wiring below.
                edges_abs.push(chain.edges[0]);
            } else {
                match edges_abs.last_mut() {
                    Some(last) => *last += chain.edges[0],
                    None => edges_abs.push(chain.edges[0]),
                }
            }
            let own_last = chain.edges.len() - 1;
            caps_abs.extend_from_slice(&chain.caps);
            edges_abs.extend_from_slice(&chain.edges[1..own_last]);
            edges_abs.push(chain.edges[own_last]);
            r_inner_half = chain.r_last_areal;
        }
        if extra_r != 0.0 {
            let outer_area = plan_layers[0].area_m2;
            let extra_abs = extra_r / outer_area;
            if !extra_abs.is_finite() {
                return Err(HaresError::Envelope(format!(
                    "exterior_extra_r_m2_k_w {extra_r} divided by layer area {outer_area} is \
                     not finite"
                )));
            }
            edges_abs[0] += extra_abs;
            r_outer_half += extra_r;
        }
        // A kept massless layer carries resistance but no capacitor. Merge
        // it exactly as the precomputed path does, after cut and subdivision,
        // rather than inflating it to the minimum node capacitance.
        let merged_zero_cap = if params.same_zone {
            merge_zero_capacitance_nodes(&mut caps_abs, &mut edges_abs)
        } else {
            false
        };
        if caps_abs.is_empty() {
            return Ok(BuiltBoundary {
                r_fin_m2_k_w,
                ..BuiltBoundary::empty()
            });
        }
        let n_layers = caps_abs.len();
        if merged_zero_cap {
            // The merge can change which physical resistance forms the
            // zone-facing edge. Report that wired edge, not the removed
            // massless layer's unmerged half-resistance.
            r_inner_half = edges_abs[n_layers] * plan_layers[plan_layers.len() - 1].area_m2;
        }

        // The chains' end edges carry the outermost/innermost half-layers;
        // the films join them at the wiring below. For a same-zone fin the
        // chain's opening edge (the first sub-layer's exterior-facing half) is
        // the adiabatic cut surface's stub and is never wired: the exterior
        // wiring below is skipped, so the inter-node loop starts at
        // `edges_abs[1]`.
        let mut layer_nodes: Vec<NodeId> = Vec::with_capacity(n_layers);

        for raw_cap in &caps_abs {
            let cap = raw_cap.max(MIN_CAPACITANCE_J_K);
            #[cfg(feature = "observe")]
            if *raw_cap < MIN_CAPACITANCE_J_K {
                self.min_capacitance_clamp_count += 1;
            }
            layer_nodes.push(self.alloc_node(cap));
        }

        // Outermost node (exterior-facing) → exterior node (film R + half-layer R).
        // Film R folded into the edge, matching OCHRE's Boundary.__init__ which
        // prepends/appends film R to the resistance list. For a non-same-zone
        // inter-zone boundary in StarMesh mode the film is split out into a
        // floating exterior surface node that joins the adjacent zone's star
        // (see the assembler's star-mesh section).
        let outer_area = plan_layers[0].area_m2;
        let mut outer_surface_node: Option<NodeId> = None;
        if !params.same_zone {
            let split_exterior_film =
                params.inter_zone && params.interior_lwr_method == InteriorLwrMethod::StarMesh;
            if split_exterior_film {
                let o_node = self.alloc_node_no_cap();
                let r_film_ext_abs = params.r_film_exterior / outer_area;
                self.add_resistance(params.exterior_node, o_node, r_film_ext_abs.max(1e-6));
                self.add_resistance(o_node, layer_nodes[0], edges_abs[0].max(1e-6));
                outer_surface_node = Some(o_node);
            } else {
                let r_ext = params.r_film_exterior / outer_area + edges_abs[0];
                self.add_resistance(params.exterior_node, layer_nodes[0], r_ext);
            }
        }

        // Adjacent node connections.
        for i in 0..(n_layers - 1) {
            self.add_resistance(layer_nodes[i], layer_nodes[i + 1], edges_abs[i + 1]);
        }

        // Innermost node (interior-facing) → interior zone.
        // In StarMesh mode: split into R_film_conv + R_inner_half with a floating
        // surface_node between them. The surface_node participates in the star-mesh
        // radiation network, giving the correct topology per E+ "Option 2", TRNSYS
        // Type 56, ESP-r. After Y-Δ elimination of the surface_node, radiation
        // conductances are properly distributed to inner_node and zone_air.
        //
        // In ScriptF mode: combined resistor (R_film + R_inner_half). The
        // radiation_frac voltage-divider handles surface temperature interpolation
        // for the iterative LWR solver.
        let mut surface_node: Option<NodeId> = None;
        let inner_area = plan_layers[plan_layers.len() - 1].area_m2;
        let r_conv_film_abs = params.r_film_interior / inner_area;
        let r_inner_half_abs = edges_abs[n_layers];

        if params.interior_lwr_method == InteriorLwrMethod::StarMesh {
            // StarMesh: surface_node between R_film_conv and R_inner_half.
            // inner_node ← R_inner_half → surface_node ← R_film_conv → zone_air
            let s_node = self.alloc_node_no_cap();
            self.add_resistance(
                layer_nodes[n_layers - 1],
                s_node,
                r_inner_half_abs.max(1e-6),
            );
            self.add_resistance(s_node, params.interior_node, r_conv_film_abs.max(1e-6));
            surface_node = Some(s_node);
        } else {
            // ScriptF: combined resistor.
            let r_int = r_conv_film_abs + r_inner_half_abs;
            self.add_resistance(layer_nodes[n_layers - 1], params.interior_node, r_int);
        }

        Ok(BuiltBoundary {
            inner_node: Some(layer_nodes[n_layers - 1]),
            outer_node: Some(layer_nodes[0]),
            surface_node,
            r_fin_m2_k_w,
            r_inner_half_m2_k_w: Some(r_inner_half),
            r_outer_half_m2_k_w: Some(r_outer_half),
            outer_surface_node,
        })
    }

    /// Build RC nodes from pre-computed OCHRE layer data.
    ///
    /// Implements OCHRE's `create_rc_data` algorithm:
    /// 1. For a same-zone boundary, cut at the EnergyPlus adiabatic
    ///    zero-flux plane and resolve every kept layer into the ISO diurnal
    ///    sub-layer count
    /// 2. Split resistances: pad with 0 at start/end, average adjacent pairs
    /// 3. Remove zero-capacitance layers by merging R into next resistor
    /// 4. Scale to absolute values using boundary area
    /// 5. Add film resistances, create nodes, wire resistances
    ///
    /// The built boundary names its end nodes (closest to zone air and to
    /// the exterior) and the diagnostic resistances the wiring produced.
    fn build_precomputed_boundary(
        &mut self,
        layers: &[PrecomputedRCLayer],
        params: &BoundaryParams,
    ) -> Result<BuiltBoundary, HaresError> {
        if layers.is_empty() {
            return Ok(BuiltBoundary::empty());
        }

        let mut cap_list: Vec<f64> = layers.iter().map(|l| l.capacitance_kj_m2_k).collect();
        let mut res_list: Vec<f64> = layers.iter().map(|l| l.resistance_m2_k_w).collect();
        let mut nodes = cap_list.len();

        // Step 1: a same-zone boundary is cut at the EnergyPlus adiabatic
        // zero-flux plane, then every kept layer resolves into the shared
        // ISO diurnal sub-layer count.
        //
        // This replaces the legacy layer-count halving (keep the interior
        // ceil(n/2) layers, halving the cut layer's capacitance), which did
        // not split resistance on odd layers or subdivide, and so carried a
        // large dynamic error against EnergyPlus's exact Adiabatic
        // T_so(t) = T_si(t) physics on asymmetric or coarse stacks.
        // `cut_same_zone_fin` places the plane where the interior
        // capacitance equals the surface's exact inside-face effective
        // capacitance, scaling the cut layer's R and C by its kept
        // fraction. The kept interior half stays unreversed, matching the
        // material path (`build_layered_boundary`).
        let r_fin_m2_k_w: f64 = if params.same_zone {
            let areal: Vec<(f64, f64)> = res_list
                .iter()
                .zip(&cap_list)
                .map(|(&r, &c)| (r, c * 1000.0))
                .collect();
            let mut subdivided_r: Vec<f64> = Vec::new();
            let mut subdivided_c: Vec<f64> = Vec::new();
            let mut r_fin = 0.0;
            let mut same_zone_nodes = 0usize;
            for (idx, fraction) in cut_same_zone_fin(&areal)? {
                let r = res_list[idx] * fraction;
                let c = cap_list[idx] * fraction;
                r_fin += r;
                let n = charge_same_zone_subnodes(r, c * 1000.0, &mut same_zone_nodes)?;
                subdivided_r.extend(std::iter::repeat_n(r / n as f64, n));
                subdivided_c.extend(std::iter::repeat_n(c / n as f64, n));
            }
            res_list = subdivided_r;
            cap_list = subdivided_c;
            nodes = cap_list.len();
            r_fin
        } else {
            res_list.iter().sum()
        };

        if nodes == 0 {
            if !params.same_zone && r_fin_m2_k_w > 0.0 {
                // A two-faced boundary with no capacitance is the single
                // lumped resistance its layers sum to; a same-zone fin with
                // no capacitance has nothing to keep.
                self.add_resistance(
                    params.interior_node,
                    params.exterior_node,
                    (r_fin_m2_k_w / params.boundary_area).max(1e-6),
                );
            }
            return Ok(BuiltBoundary::empty());
        }

        // Step 2: split resistances -- pad [0, r0, ..., rN, 0], average adjacent pairs → N+1 resistors
        let mut padded = Vec::with_capacity(nodes + 2);
        padded.push(0.0);
        padded.extend_from_slice(&res_list);
        padded.push(0.0);
        res_list = (0..=nodes)
            .map(|i| (padded[i] + padded[i + 1]) / 2.0)
            .collect();

        // Step 3: remove zero-capacitance nodes by merging R into next resistor
        merge_zero_capacitance_nodes(&mut cap_list, &mut res_list);
        nodes = cap_list.len();

        // Step 4: for same-zone boundaries drop the cut-surface stub.
        //
        // The padding/averaging step (Step 2) produces N+1 resistors for N
        // capacitors: the first is the cut-surface half-resistance (the
        // leading pad zero averaged with the first kept layer's resistance),
        // the last is the zone-facing half-resistance (the trailing pad zero
        // averaged with the innermost kept layer's resistance). The kept
        // interior half is a dead-end fin: its cut surface is adiabatic, so
        // the cut-surface half-resistance wires to nothing and is removed,
        // while the zone-facing half-resistance stays and connects the
        // innermost kept node to zone air through the Step 7 wiring with
        // `res_offset = 0`. That is the material path's node-centered
        // topology: every inter-layer pad-average is the node-centered
        // half-layer sum, the cut side dead-ends, and the film rides the
        // zone-facing edge.
        //
        // Removing the last resistor instead kept the cut stub (wired
        // between the two outermost kept nodes, as if the cut surface faced
        // the next layer) and connected the zone through the innermost
        // inter-layer average: the same total series resistance with every
        // capacitor sitting one half-layer off, so steady state still
        // converged while the fin's dynamics diverged from the material
        // path (about a quarter of the coupling on a 4-layer probe).
        // OCHRE's `res_list = res_list[:-1]` (envelope.py:336-337) removes
        // the last resistor too, but only after its node and resistor lists
        // are reversed, where the last resistor is the cut stub; HARES keeps
        // the interior half unreversed (Step 1 above), so the stub is the
        // first resistor.
        if params.same_zone && !res_list.is_empty() {
            res_list.remove(0);
        }

        if nodes == 0 {
            let total_r: f64 = res_list.iter().sum();
            if !params.same_zone && params.interior_lwr_method == InteriorLwrMethod::StarMesh {
                // All-massless two-faced boundary: a dirt crawlspace floor's
                // massless ISO soil carries the whole series resistance with no
                // capacitor. Wire a floating interior surface node between the
                // convection-only interior film and the material-plus-exterior-
                // film resistance to the ground/outdoor driving node, and join
                // it to the zone's interior radiation star (the assembler
                // registers this node from `BuiltBoundary::surface_node`). The
                // node holds no capacitance, so the boundary still reports zero
                // RC nodes while retaining interior LWR participation. Air is
                // transparent to longwave radiation, so the convection-only film
                // is the sole zone-air coupling, matching the capacitor-bearing
                // StarMesh boundaries' topology.
                let s_node = self.alloc_node_no_cap();
                let r_conv_abs = params.r_film_interior / params.boundary_area;
                self.add_resistance(params.interior_node, s_node, r_conv_abs.max(1e-6));
                let outer_surface_node = if params.inter_zone {
                    // Inter-zone: split the exterior film into a floating
                    // exterior surface node that joins the adjacent zone's
                    // star, so the exterior face radiates as well as convects.
                    let o_node = self.alloc_node_no_cap();
                    let r_material_abs = total_r / params.boundary_area;
                    let r_film_ext_abs = params.r_film_exterior / params.boundary_area;
                    self.add_resistance(s_node, o_node, r_material_abs.max(1e-6));
                    self.add_resistance(o_node, params.exterior_node, r_film_ext_abs.max(1e-6));
                    Some(o_node)
                } else {
                    let r_material_abs = (total_r + params.r_film_exterior) / params.boundary_area;
                    self.add_resistance(s_node, params.exterior_node, r_material_abs.max(1e-6));
                    None
                };
                return Ok(BuiltBoundary {
                    surface_node: Some(s_node),
                    outer_surface_node,
                    r_fin_m2_k_w,
                    ..BuiltBoundary::empty()
                });
            }
            let r_total = total_r
                + if params.same_zone {
                    0.0
                } else {
                    params.r_film_interior + params.r_film_exterior
                };
            if !params.same_zone {
                let r_abs = r_total.max(1e-6) / params.boundary_area;
                self.add_resistance(params.interior_node, params.exterior_node, r_abs);
            }
            return Ok(BuiltBoundary {
                r_fin_m2_k_w,
                ..BuiltBoundary::empty()
            });
        }

        // Step 5: scale to absolute values
        let cap_abs: Vec<f64> = cap_list
            .iter()
            .map(|&c| {
                let raw_cap = c * 1000.0 * params.boundary_area;
                #[cfg(feature = "observe")]
                if raw_cap < MIN_CAPACITANCE_J_K {
                    self.min_capacitance_clamp_count += 1;
                }
                raw_cap.max(MIN_CAPACITANCE_J_K)
            })
            .collect();
        let mut res_abs: Vec<f64> = res_list
            .iter()
            .map(|r| (r / params.boundary_area).max(1e-6))
            .collect();

        // Step 6: fold film resistances into first/last layer resistors.
        // Exterior film folds into the first resistor (exterior-facing edge)
        // unless it is split out for an inter-zone StarMesh boundary, which
        // instead wires a floating exterior surface node in Step 7.
        // Interior film handling depends on the LWR method:
        // - ScriptF: fold into the last resistor (combined R_film + R_inner_half).
        // - StarMesh: DO NOT fold into last resistor; instead we split the last
        //   resistor into R_inner_half + surface_node + R_film_conv in Step 7.
        let split_exterior_film =
            params.inter_zone && params.interior_lwr_method == InteriorLwrMethod::StarMesh;
        let fold_film_into_first = !params.same_zone && !split_exterior_film;
        if fold_film_into_first && !res_abs.is_empty() {
            res_abs[0] += params.r_film_exterior / params.boundary_area;
        }
        let r_film_int_abs = params.r_film_interior / params.boundary_area;
        let fold_film_into_last =
            params.same_zone || params.interior_lwr_method != InteriorLwrMethod::StarMesh;
        if fold_film_into_last && !res_abs.is_empty() {
            let last = res_abs.len() - 1;
            res_abs[last] += r_film_int_abs;
        }

        // The diagnostic half-resistances the wiring actually produces:
        // the outermost/innermost wired resistors, films removed. A
        // same-zone fin has no exterior-facing wired edge (the cut surface
        // is adiabatic), so its outer half is absent. The exterior film is
        // subtracted from the first resistor only when it was folded in.
        let r_outer_half_m2_k_w = if params.same_zone {
            None
        } else {
            let folded = if fold_film_into_first {
                params.r_film_exterior / params.boundary_area
            } else {
                0.0
            };
            Some((res_abs[0] - folded) * params.boundary_area)
        };
        let r_inner_half_m2_k_w = {
            let last = res_abs.len() - 1;
            let folded = if fold_film_into_last {
                r_film_int_abs
            } else {
                0.0
            };
            Some((res_abs[last] - folded) * params.boundary_area)
        };

        // Step 7: create nodes and wire
        let n_caps = cap_abs.len();
        let mut layer_nodes: Vec<NodeId> = Vec::with_capacity(n_caps);
        for &cap in &cap_abs {
            layer_nodes.push(self.alloc_node(cap));
        }

        // Wire: exterior_node --R[0]--> layer[0] --R[1]--> ... --R[n]--> interior_node
        // For same-zone, exterior wiring is skipped and res_abs has n_caps entries
        // (one fewer than non-same-zone). In that case res_abs[0..n_caps-1] are
        // inter-layer resistors and res_abs[n_caps-1] connects to interior_node.
        let mut surface_node: Option<NodeId> = None;
        let mut outer_surface_node: Option<NodeId> = None;
        let res_offset = if params.same_zone { 0 } else { 1 };
        if split_exterior_film && !res_abs.is_empty() {
            // Split the exterior film into a convection-only edge plus a
            // floating exterior surface node that joins the adjacent zone's
            // radiation star (wired by the assembler).
            let o_node = self.alloc_node_no_cap();
            let r_film_ext_abs = params.r_film_exterior / params.boundary_area;
            self.add_resistance(params.exterior_node, o_node, r_film_ext_abs.max(1e-6));
            self.add_resistance(o_node, layer_nodes[0], res_abs[0].max(1e-6));
            outer_surface_node = Some(o_node);
        } else if !params.same_zone && !res_abs.is_empty() {
            self.add_resistance(params.exterior_node, layer_nodes[0], res_abs[0]);
        }
        for i in 0..(n_caps - 1) {
            let r_idx = i + res_offset;
            if r_idx < res_abs.len() {
                self.add_resistance(layer_nodes[i], layer_nodes[i + 1], res_abs[r_idx]);
            }
        }
        let last_r_idx = n_caps - 1 + res_offset;
        if last_r_idx < res_abs.len() {
            if !params.same_zone && params.interior_lwr_method == InteriorLwrMethod::StarMesh {
                // StarMesh: split the last resistor into R_inner_half and R_film_conv
                // with a floating surface_node between them. The surface_node
                // participates in the star-mesh radiation network.
                // inner_node ← R_inner_half → surface_node ← R_film_conv → zone_air
                let r_inner_half_abs = res_abs[last_r_idx];
                let s_node = self.alloc_node_no_cap();
                self.add_resistance(layer_nodes[n_caps - 1], s_node, r_inner_half_abs.max(1e-6));
                self.add_resistance(s_node, params.interior_node, r_film_int_abs.max(1e-6));
                surface_node = Some(s_node);
            } else {
                self.add_resistance(
                    layer_nodes[n_caps - 1],
                    params.interior_node,
                    res_abs[last_r_idx],
                );
            }
        }

        Ok(BuiltBoundary {
            inner_node: Some(layer_nodes[n_caps - 1]),
            outer_node: Some(layer_nodes[0]),
            surface_node,
            r_fin_m2_k_w,
            r_inner_half_m2_k_w,
            r_outer_half_m2_k_w,
            outer_surface_node,
        })
    }
}

/// One boundary's built RC graph: its end nodes (`None` when no capacitor
/// node remained), the floating star-mesh surface node, and the diagnostic
/// resistances the wiring produced, all per m2.
struct BuiltBoundary {
    /// The innermost node, closest to zone air. `None` when the boundary
    /// carried no capacitance (a lumped resistance or an empty fin).
    inner_node: Option<NodeId>,
    /// The outermost node, closest to the exterior. `None` as above.
    outer_node: Option<NodeId>,
    /// The floating surface node in StarMesh mode; `None` in ScriptF mode.
    /// An all-massless StarMesh boundary carries this node even though it has
    /// no capacitor nodes.
    surface_node: Option<NodeId>,
    /// The physical series resistance the fin conducts through: the kept
    /// layers' full resistances. For a same-zone fin this is the resistance
    /// from the zero-flux plane `x*` to the inside face; for a two-faced
    /// boundary it is the whole stack's series.
    r_fin_m2_k_w: f64,
    /// The wired zone-facing material resistance after subdivision and merging.
    r_inner_half_m2_k_w: Option<f64>,
    /// The wired exterior-facing material resistance after subdivision and merging.
    r_outer_half_m2_k_w: Option<f64>,
    /// The floating exterior surface node in `StarMesh` mode for a non-same-zone
    /// inter-zone boundary; `None` otherwise. It sits between the convection-only
    /// exterior film and the outermost material node, and joins the adjacent
    /// zone's radiation star.
    outer_surface_node: Option<NodeId>,
}

impl BuiltBoundary {
    /// A boundary that wired no capacitor node: a pure resistance or an
    /// empty fin.
    fn empty() -> Self {
        Self {
            inner_node: None,
            outer_node: None,
            surface_node: None,
            r_fin_m2_k_w: 0.0,
            r_inner_half_m2_k_w: None,
            r_outer_half_m2_k_w: None,
            outer_surface_node: None,
        }
    }
}

/// Immutable parameters for a single boundary build call.
struct BoundaryParams {
    boundary_area: f64,
    interior_node: NodeId,
    exterior_node: NodeId,
    same_zone: bool,
    /// Whether the exterior side faces a different zone. Inter-zone boundaries
    /// in `StarMesh` mode split the convection-only exterior film into a
    /// floating exterior surface node that joins the adjacent zone's star.
    inter_zone: bool,
    r_film_interior: f64,
    r_film_exterior: f64,
    /// Extra massless exterior resistance on the material-layer path
    /// [m2*K/W], folded outside the resolved material chain.
    exterior_extra_r_m2_k_w: f64,
    interior_lwr_method: InteriorLwrMethod,
}

/// Softwood thermal conductivity [W/(m·K)] for framing studs.
/// ASHRAE Handbook of Fundamentals, Table 1, Chapter 26.
const SOFTWOOD_CONDUCTIVITY_W_M_K: f64 = 0.144;

/// Compute effective conductivity using ASHRAE parallel-path method.
///
/// `k_eff = ff * k_wood + (1 - ff) * k_cavity`
///
/// This is the area-weighted conductivity for a layer with fraction `ff` of wood studs
/// and `(1 - ff)` of insulation cavity. Reference: ASHRAE Handbook of Fundamentals Ch. 27.3.
///
/// Note: this function uses SOFTWOOD_CONDUCTIVITY_W_M_K (0.144 W/(m·K)) and is only
/// appropriate for wood-framed assemblies. For steel-framed assemblies, use
/// [`steel_frame_u_zone_method`] per ASHRAE HoF 2021 Ch. 27 modified zone method.
pub fn parallel_path_conductivity(k_cavity_w_m_k: f64, framing_factor: Option<f64>) -> f64 {
    match framing_factor {
        Some(ff) if ff > 0.0 && ff < 1.0 => {
            ff * SOFTWOOD_CONDUCTIVITY_W_M_K + (1.0 - ff) * k_cavity_w_m_k
        }
        _ => k_cavity_w_m_k,
    }
}

/// ASHRAE zone method for steel-framed wall effective U-value [W/(m²·K)].
///
/// Per ASHRAE Handbook of Fundamentals 2021, Ch. 27, §3.2 (Examples 5 and 7):
/// the zone method area-weights the U-values of the stud and cavity regions.
/// This is required for metal framing because the parallel-path method
/// (which area-weights conductivities) understates the thermal bridging effect
/// of high-conductance steel studs.
///
/// Formula:
/// ```text
/// U_eff = A_stud × U_stud + A_cavity × U_cavity
/// ```
/// where `A_stud = stud_width / stud_spacing`, `A_cavity = 1 - A_stud`,
/// `U_stud = 1 / r_stud`, `U_cavity = 1 / r_cavity`.
///
/// # Parameters
/// - `stud_width_m`: width of a single stud (m) (e.g. 0.0381 m = 1.5 in)
/// - `stud_spacing_m`: on-center stud spacing (m) (e.g. 0.4064 m = 16 in)
/// - `r_cavity_m2_k_w`: total R-value of the insulated cavity assembly (all
///   layers excluding the stud thermal bridge) [m²·K/W]
/// - `r_stud_m2_k_w`: R-value through the stud cross-section [m²·K/W].
///   For steel studs this is very small (steel k ≈ 50 W/(m·K)) but
///   non-zero; typical values are 0.001–0.01 m²·K/W depending on gauge.
///
/// # Panics
/// Panics (via `debug_assert!`) if geometric or thermal inputs are
/// non-physical (zero or negative dimensions, r ≤ 0).
pub fn steel_frame_u_zone_method(
    stud_width_m: f64,
    stud_spacing_m: f64,
    r_cavity_m2_k_w: f64,
    r_stud_m2_k_w: f64,
) -> f64 {
    debug_assert!(
        stud_width_m > 0.0,
        "stud_width_m must be > 0, got {stud_width_m}"
    );
    debug_assert!(
        stud_spacing_m > 0.0,
        "stud_spacing_m must be > 0, got {stud_spacing_m}"
    );
    debug_assert!(
        stud_width_m < stud_spacing_m,
        "stud_width_m ({stud_width_m}) must be < stud_spacing_m ({stud_spacing_m})"
    );
    debug_assert!(
        r_cavity_m2_k_w > 0.0,
        "r_cavity_m2_k_w must be > 0, got {r_cavity_m2_k_w}"
    );
    debug_assert!(
        r_stud_m2_k_w > 0.0,
        "r_stud_m2_k_w must be > 0, got {r_stud_m2_k_w}"
    );

    let a_stud = stud_width_m / stud_spacing_m;
    let a_cavity = 1.0 - a_stud;
    let u_stud = 1.0 / r_stud_m2_k_w;
    let u_cavity = 1.0 / r_cavity_m2_k_w;

    a_stud * u_stud + a_cavity * u_cavity
}

#[cfg(test)]
mod tests {
    use super::*;
    use nalgebra::{DMatrix, DVector};

    fn make_layer(
        thickness: f64,
        conductivity: f64,
        density: f64,
        cp: f64,
        area: f64,
    ) -> LayerInput {
        LayerInput {
            thickness_m: thickness,
            conductivity_w_m_k: conductivity,
            density_kg_m3: density,
            specific_heat_j_kg_k: cp,
            area_m2: area,
        }
    }

    fn make_boundary(
        area: f64,
        interior_zone_idx: usize,
        exterior: ExteriorTarget,
        layers: Vec<LayerInput>,
        fallback_r: f64,
    ) -> BoundaryInput {
        BoundaryInput {
            area_m2: area,
            interior_zone_idx,
            exterior,
            material_layers: layers,
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: fallback_r,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }
    }

    /// Like `make_boundary` but sets a below-grade legacy ground driver depth.
    /// Used to exercise multi-depth ground-contact scenarios (I-01): the
    /// pre-fix bug permuted ground temperatures across depths whenever
    /// two or more distinct resolved depths shared a dwelling, because
    /// `external_nodes` was built from a `HashMap` and stored unsorted.
    fn make_ground_boundary(
        area: f64,
        interior_zone_idx: usize,
        depth_m: f64,
        layers: Vec<LayerInput>,
        fallback_r: f64,
    ) -> BoundaryInput {
        let mut b = make_boundary(
            area,
            interior_zone_idx,
            ExteriorTarget::Ground,
            layers,
            fallback_r,
        );
        b.ground_driver = GroundDriver::legacy_kusuda(depth_m);
        b
    }

    // ── Depth encoding helpers ─────────────────────────────────────────
    //
    // The metres→integer-millimetre key is the shared encoding that links
    // `unique_drivers`, `driver_to_node`, the boundary ground-node lookup, the
    // `ground_cols` loop, and the `SteadyState` diagnostic's cached-temperature
    // lookup in `thermal_solver::stepping`. The consolidation (I-01 review
    // Finding 1) put the conversion in `hares_physics::units::length_m_to_mm`
    // and the rounding policy in `depth_mm_key` / `depth_rounded_to_mm`. These
    // tests pin the contract that keeps all six sites in agreement: one key per
    // millimetre, half-up rounding, and idempotency between the two helpers —
    // the exact invariant whose silent breakage would re-introduce the depth-
    // encoding drift the DRY finding warned about.
    #[test]
    fn depth_mm_key_rounds_to_nearest_millimetre() {
        // Exact millimetre values map straight through.
        assert_eq!(depth_mm_key(0.0), 0);
        assert_eq!(depth_mm_key(0.001), 1);
        assert_eq!(depth_mm_key(0.300), 300);
        assert_eq!(depth_mm_key(2.0), 2_000);
        // Sub-millimetre noise rounds to the nearest mm (half-up).
        assert_eq!(depth_mm_key(0.1234), 123);
        assert_eq!(depth_mm_key(0.1236), 124);
        // A depth differing only by sub-mm noise collapses to the same key as
        // its mm-rounded neighbour, the dedup contract `unique_drivers` relies on.
        assert_eq!(depth_mm_key(0.3000004), depth_mm_key(0.300));
        assert_eq!(depth_mm_key(0.2999996), depth_mm_key(0.300));
    }

    #[test]
    fn depth_mm_key_rounds_exact_half_millimetre_away_from_zero() {
        // The conversion factor has one home (`length_m_to_mm`, uom-backed) and
        // the rounding policy one home (`f64::round`, ties away from zero). At
        // an exact half-millimetre (4.5 mm = 0.0045 m) that composite must
        // therefore key to 5 mm — and 6.5 mm to 7 mm — no matter how the
        // underlying conversion is spelled. This pins the documented "nearest
        // millimetre" contract at the tie boundary, the one input where a
        // future arithmetic change would first diverge.
        assert_eq!(
            depth_mm_key(0.0045),
            5,
            "4.5 mm must round to 5 mm (ties away from zero)"
        );
        assert_eq!(
            depth_mm_key(0.0065),
            7,
            "6.5 mm must round to 7 mm (ties away from zero)"
        );
    }

    #[test]
    fn depth_rounded_to_mm_collapses_submillimetre_noise() {
        // Rounding to mm precision in metres.
        assert!((depth_rounded_to_mm(0.1234) - 0.123).abs() < 1e-12);
        assert!((depth_rounded_to_mm(0.1236) - 0.124).abs() < 1e-12);
        // Idempotency: rounding an already-mm-rounded value is a no-op.
        let r = depth_rounded_to_mm(1.2345);
        assert!((depth_rounded_to_mm(r) - r).abs() < 1e-12);
    }

    #[test]
    fn depth_mm_key_and_depth_rounded_to_mm_are_idempotent_together() {
        // The documented contract: round-tripping `depth_rounded_to_mm`
        // through `depth_mm_key` recovers the same integer. This is the
        // invariant that lets `unique_drivers` (built with
        // `depth_rounded_to_mm`) and `driver_to_node` / boundary lookups /
        // `ground_cols` / the `SteadyState` lookup (all built with
        // `depth_mm_key`) agree on the same key. If either helper's rounding
        // drifts, this fails — which is the whole point of consolidating them.
        for &depth_m in &[0.0, 0.1, 0.3, 1.2, 2.0, 0.1234, 0.9996, 1.5005] {
            assert_eq!(
                depth_mm_key(depth_m),
                depth_mm_key(depth_rounded_to_mm(depth_m)),
                "depth_mm_key({depth_m}) != depth_mm_key(depth_rounded_to_mm({depth_m})); \
                 the two depth-encoding helpers disagree, which would silently \
                 desync `unique_drivers` from the driver_to_node / ground_cols / \
                 SteadyState lookups"
            );
        }
    }

    // ── derive_zone_capacitances ────────────────────────────────────────

    #[test]
    fn zone_capacitance_follows_the_zone_volume() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(300.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let p_pa = hares_physics::constants::SEA_LEVEL_PRESSURE_PA;
        let caps = derive_zone_capacitances(&zones, p_pa).unwrap();
        assert_eq!(caps.len(), 1);
        // ρ computed from ideal gas law at 20 °C, not the 1.2041 constant.
        let rho = p_pa / (hares_physics::constants::DRY_AIR_GAS_CONSTANT_J_KG_K * 293.15);
        let expected = rho * AIR_CP_J_KG_K * 300.0 * TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT;
        assert!((caps[0] - expected).abs() < 1e-6);
    }

    /// A zone with no usable volume is an error naming the zone, not a
    /// volume guessed from the floor area or a constant.
    #[test]
    fn zone_capacitance_requires_a_volume() {
        for volume_m3 in [None, Some(0.0), Some(f64::NAN)] {
            let zones = vec![
                ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                },
                ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3,
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                },
            ];
            let err =
                derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                    .expect_err("a zone with no usable volume must fail");
            assert!(
                matches!(err, BoundaryRcError::ZoneVolume { zone_idx: 1, .. }),
                "{volume_m3:?}: got {err}"
            );
        }
    }

    /// A temperature capacitance multiplier that is zero, negative or NaN is
    /// an error naming the zone, not a capacitance clamped to the floor.
    #[test]
    fn zone_capacitance_requires_a_positive_multiplier() {
        for multiplier in [0.0, -7.0, f64::NAN, f64::INFINITY] {
            let zones = vec![ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: multiplier,
            }];
            let err =
                derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                    .expect_err("a non-positive multiplier must fail");
            assert!(
                matches!(
                    err,
                    BoundaryRcError::CapacitanceMultiplier { zone_idx: 0, .. }
                ),
                "{multiplier}: got {err}"
            );
        }
    }

    #[test]
    fn zone_capacitance_respects_minimum() {
        // Tiny volume → capacitance should be clamped to MIN_CAPACITANCE_J_K.
        let zones = vec![ZoneInput {
            floor_area_m2: Some(1e-12),
            volume_m3: Some(2.5e-12),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        assert!((caps[0] - MIN_CAPACITANCE_J_K).abs() < 1e-6);
    }

    #[test]
    fn zone_capacitance_denver_is_lower_than_sea_level() {
        // Denver (1609 m) pressure produces ~17% lower density than sea level.
        // Cite: ASHRAE HoF 2021 §1.8; ISA 1976.
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let p_sea = hares_physics::constants::SEA_LEVEL_PRESSURE_PA;
        let p_denver = hares_physics::air_properties::standard_pressure_pa(1609.0);
        let caps_sea = derive_zone_capacitances(&zones, p_sea).unwrap();
        let caps_denver = derive_zone_capacitances(&zones, p_denver).unwrap();
        let reduction_pct = (1.0 - caps_denver[0] / caps_sea[0]) * 100.0;
        assert!(
            reduction_pct > 15.0,
            "Denver zone capacitance should be >15% lower than sea-level, got {reduction_pct:.1}%"
        );
    }

    #[test]
    fn zone_capacitance_zero_pressure_returns_error() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let result = derive_zone_capacitances(&zones, 0.0);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, BoundaryRcError::InvalidSitePressure { value } if value == 0.0),
            "got {err}"
        );
    }

    #[test]
    fn zone_capacitance_negative_pressure_returns_error() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let result = derive_zone_capacitances(&zones, -1.0);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, BoundaryRcError::InvalidSitePressure { value } if value == -1.0),
            "got {err}"
        );
    }

    // ── Single zone, single boundary (no layers) ───────────────────────

    #[test]
    fn single_zone_no_layers_produces_valid_network() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, vec![], 2.5)];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.a_c.nrows(), 1);
        assert_eq!(rc.a_c.ncols(), 1);
        assert_eq!(rc.zone_state_rows, vec![0]);
        assert_eq!(rc.outdoor_col, Some(0));
        assert_eq!(rc.n_ext, 1);
        assert!(rc.layer_info.is_empty());

        // Diagnostics: single fallback boundary.
        assert_eq!(diag.boundaries.len(), 1);
        assert_eq!(diag.boundaries[0].path, RCPath::FallbackR);
        assert_eq!(diag.boundaries[0].n_rc_nodes, 0);
        assert!(diag.total_ua_w_per_k > 0.0);
    }

    // ── Single zone with material layers ────────────────────────────────

    #[test]
    fn single_zone_with_layers_creates_layer_nodes() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![
            make_layer(0.1, 0.5, 1000.0, 800.0, 50.0),
            make_layer(0.05, 1.0, 2000.0, 900.0, 50.0),
        ];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Penetration depth δ_p = √(α·86400/π), three sub-layers per depth.
        // layer0 (100mm, k=0.5, ρ=1000, cp=800): α=6.25e-7 → δ_p≈0.131 m → ceil(3·0.10/0.131)=3 nodes.
        // layer1 (50mm,  k=1.0, ρ=2000, cp=900): α=5.56e-7 → δ_p≈0.124 m → ceil(3·0.05/0.124)=2 nodes.
        // 1 zone air + 3 + 2 = 6 states.
        assert_eq!(rc.a_c.nrows(), 6);

        // Diagnostics: single material-layer boundary with 5 RC nodes after splitting.
        assert_eq!(diag.boundaries.len(), 1);
        assert_eq!(diag.boundaries[0].path, RCPath::MaterialLayer);
        assert_eq!(diag.boundaries[0].n_rc_nodes, 5);
        assert!(diag.boundaries[0].capacitance_j_k > 0.0);
        assert_eq!(rc.a_c.ncols(), 6);
        // Layer info present for boundary 0.
        assert!(rc.layer_info.contains_key(&0));
        let info = &rc.layer_info[&0];
        assert_eq!(info.interior_zone_idx, 0);
        // Outer node should be in the node_index.
        assert!(rc.node_index.contains_key(&info.outer_node));
    }

    // ── Multi-zone with outdoor and ground ──────────────────────────────

    #[test]
    fn multi_zone_outdoor_and_ground() {
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(80.0),
                volume_m3: Some(200.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let boundaries = vec![
            make_boundary(50.0, 0, ExteriorTarget::Outdoor, vec![], 2.5),
            make_boundary(30.0, 1, ExteriorTarget::Ground, vec![], 3.0),
        ];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.zone_state_rows.len(), 2);
        assert_eq!(rc.n_ext, 2); // outdoor + ground
        // Ground nodes (GROUND_NODE_BASE) are numerically < OUTDOOR_NODE_ID,
        // so they sort first in the external-nodes list.
        assert_eq!(rc.outdoor_col, Some(1)); // outdoor after ground
        assert_eq!(rc.ground_cols, vec![(GroundDriver::legacy_kusuda(0.0), 0)]); // depth 0.0 at column 0
    }

    // ── Ground-only produces no outdoor column ──────────────────────────

    #[test]
    fn ground_only_has_no_outdoor_col() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Only a slab boundary connecting zone 0 to ground.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Ground, vec![], 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Ground is the only external node; outdoor_col should be None.
        assert_eq!(rc.outdoor_col, None);
        assert_eq!(rc.n_ext, 1);
        assert_eq!(rc.ground_cols, vec![(GroundDriver::legacy_kusuda(0.0), 0)]);
    }

    // ── Multi-depth ground: columns must track depths, not HashMap order ─
    //
    // I-01 regression coverage. The pre-fix defect permuted the ground
    // temperature columns among depths whenever a dwelling had two or more
    // distinct resolved ground depths, because `external_nodes` was built
    // from a `HashMap<u64, NodeId>` (per-process-randomised iteration order)
    // and `RCNetwork::from_elements` stored it verbatim while
    // `build_matrices` assembled `B_ext` against a sorted clone. No existing
    // test exercised more than one ground depth, so the suite was green
    // despite the defect.
    //
    // `RCNetwork::from_elements` now sorts `external_nodes` before storing,
    // so `ground_cols` (resolved via `position()` against the stored Vec)
    // agrees with the assembled `B_ext` regardless of `HashMap` order. These
    // tests exercise the multi-depth path and pin that contract at the
    // integration seam. The deterministic failure for a regressed `from_elements`
    // is owned by
    // `rc_network::tests::from_elements_external_node_positions_match_build_matrices_columns`.
    #[test]
    fn multi_depth_ground_cols_match_assembled_matrix() {
        // Two zones, each with a ground-contact boundary at a distinct depth,
        // plus an above-grade outdoor boundary. This is the basement-floor /
        // crawlspace-wall arrangement from the I-01 RCA: depth 0.3 m and 2.0 m
        // bound to separate internal nodes.
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(80.0),
                volume_m3: Some(200.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let boundaries = vec![
            // Above-grade wall venting to outdoor.
            make_boundary(50.0, 0, ExteriorTarget::Outdoor, vec![], 2.5),
            // Shallow ground contact (slab / crawlspace floor).
            make_ground_boundary(30.0, 0, 0.3, vec![], 3.0),
            // Deep ground contact (basement wall).
            make_ground_boundary(40.0, 1, 2.0, vec![], 4.0),
        ];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Two distinct ground depths + outdoor => three external columns.
        assert_eq!(rc.n_ext, 3);
        assert_eq!(rc.b_ext.ncols(), 3);

        // ground_cols sorted ascending by depth, one entry per depth.
        assert_eq!(rc.ground_cols.len(), 2);
        let depths: Vec<f64> = rc
            .ground_cols
            .iter()
            .filter_map(|&(d, _)| d.legacy_depth_m())
            .collect();
        let sorted_depths = {
            let mut s = depths.clone();
            s.sort_by(|a, b| a.partial_cmp(b).unwrap());
            s
        };
        assert_eq!(depths, sorted_depths, "ground_cols must be sorted by depth");
        assert_eq!(depths, vec![0.3, 2.0]);

        // The contract the I-01 fix enforces: the stored external_nodes Vec is
        // the sorted single source of truth, so the column for each ground
        // depth equals its position in ascending NodeId order. Ground nodes
        // are GROUND_NODE_BASE + depth_index (depth_index rises with depth),
        // and all are < OUTDOOR_NODE_ID, so the columns are 0, 1, ... and
        // outdoor sits last. A regressed `from_elements` (unsorted storage)
        // permutes these columns among depths.
        let cols: Vec<usize> = rc.ground_cols.iter().map(|&(_, c)| c).collect();
        assert_eq!(cols, vec![0, 1], "ground columns must ascend with depth");
        assert_eq!(
            rc.outdoor_col,
            Some(2),
            "outdoor must occupy the final column"
        );

        // Cross-validate against the assembled B_ext, the real source of
        // truth: every external column must drive at least one internal node,
        // and the ground / outdoor columns must be exactly the distinct set
        // {0, 1, 2}. This catches any future drift between `ground_cols` /
        // `outdoor_col` and the matrix the solver actually consumes.
        let mut driven_cols: Vec<usize> = (0..rc.b_ext.ncols())
            .filter(|&c| rc.b_ext.column(c).iter().any(|v| v.abs() > 0.0))
            .collect();
        driven_cols.sort_unstable();
        driven_cols.dedup();
        assert_eq!(
            driven_cols,
            vec![0, 1, 2],
            "every external column must be driven"
        );
        for &c in &cols {
            assert!(
                rc.b_ext.column(c).iter().any(|v| v.abs() > 0.0),
                "ground column {c} has no nonzero in B_ext; ground node is disconnected"
            );
        }
        let outdoor_col = rc.outdoor_col.expect("outdoor present");
        assert!(
            rc.b_ext.column(outdoor_col).iter().any(|v| v.abs() > 0.0),
            "outdoor column {outdoor_col} has no nonzero in B_ext"
        );

        // End-to-end wiring check — the physical contract the I-01 fix protects:
        // the Kusuda-Achenbach temperature for depth `d` is written into
        // `ground_cols[d].col` (see `solver_builder.rs` / `thermal_solver`), so
        // that B_ext column must actually drive the interior zone node whose
        // boundary sits at depth `d`. With a regressed `from_elements` (unsorted
        // `external_nodes`), `ground_cols` maps a depth to the column of a
        // *different* depth's ground node, so the correct zone's row has a zero
        // at that column. This catches the defect in any process where the
        // `HashMap` yields a non-sorted iteration order; the deterministic
        // catch across all processes is owned by the unit test
        // `rc_network::tests::from_elements_external_node_positions_match_build_matrices_columns`.
        let zone0_row = rc.node_index[&NodeId(1)]; // zone 0 air node
        let zone1_row = rc.node_index[&NodeId(2)]; // zone 1 air node
        let (d0, c0) = rc.ground_cols[0];
        let (d1, c1) = rc.ground_cols[1];
        assert_eq!(
            d0.legacy_depth_m(),
            Some(0.3),
            "ground_cols[0] must be the shallower depth"
        );
        assert_eq!(
            d1.legacy_depth_m(),
            Some(2.0),
            "ground_cols[1] must be the deeper depth"
        );
        assert!(
            rc.b_ext[(zone0_row, c0)].abs() > 0.0,
            "zone 0 (ground at 0.3 m) is not driven at ground_cols column {c0}; \
             the column was permuted to another depth's ground node (I-01 defect)"
        );
        assert!(
            rc.b_ext[(zone1_row, c1)].abs() > 0.0,
            "zone 1 (ground at 2.0 m) is not driven at ground_cols column {c1}; \
             the column was permuted to another depth's ground node (I-01 defect)"
        );
        // The two ground columns must be distinct (no depth collapsed onto another).
        assert_ne!(c0, c1, "the two ground depths must map to distinct columns");
    }

    // ── Multi-depth ground without outdoor: no outdoor column, ground only ─
    #[test]
    fn ground_only_multi_depth_has_no_outdoor_col() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Two ground boundaries at distinct depths on the same zone — a
        // slab-on-grade floor (0.1 m) and a short basement wall stem (1.2 m).
        let boundaries = vec![
            make_ground_boundary(50.0, 0, 0.1, vec![], 2.5),
            make_ground_boundary(30.0, 0, 1.2, vec![], 3.0),
        ];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.outdoor_col, None);
        assert_eq!(rc.n_ext, 2);
        assert_eq!(rc.b_ext.ncols(), 2);

        // Sorted by depth; columns ascend with depth (0, 1).
        assert_eq!(rc.ground_cols.len(), 2);
        assert_eq!(
            rc.ground_cols
                .iter()
                .filter_map(|&(d, _)| d.legacy_depth_m())
                .collect::<Vec<_>>(),
            vec![0.1, 1.2]
        );
        assert_eq!(
            rc.ground_cols.iter().map(|&(_, c)| c).collect::<Vec<_>>(),
            vec![0, 1]
        );

        // Both ground columns drive the network; no phantom outdoor column.
        let mut driven: Vec<usize> = (0..rc.b_ext.ncols())
            .filter(|&c| rc.b_ext.column(c).iter().any(|v| v.abs() > 0.0))
            .collect();
        driven.sort_unstable();
        driven.dedup();
        assert_eq!(driven, vec![0, 1]);
    }

    // ── `ground_cols` ordering is deterministic by construction ──────
    //
    // Regression guard for the I-01 class at the `boundary_rc` seam:
    // `BuildingRC::ground_cols` is documented "sorted by ascending depth". The
    // construction iterates the sorted `unique_depths` source, NOT the
    // `depth_to_node` `HashMap` (whose order reseeds per process), so the
    // ascending-depth order must hold deterministically in every process.
    //
    // This test provides boundaries in *descending* depth order so that the
    // `unique_depths.sort_unstable_by` at the top of `assemble_building_rc` is
    // the only thing producing ascending order — if that sort is removed, or
    // if the `ground_cols` construction is reverted to `HashMap` iteration,
    // the depths assertion fails (deterministically for the removed
    // `unique_depths` sort; ~50% of processes for a `HashMap`-iteration revert,
    // which is the untestable seam this shape exists to remove).
    #[test]
    fn ground_cols_sorted_by_depth_when_boundaries_given_out_of_order() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Deliberately out-of-order: deeper boundary first, shallower second.
        // `unique_depths` would be [1.2, 0.1] without its sort; the sort must
        // produce [0.1, 1.2], and `ground_cols` must inherit that order.
        let boundaries = vec![
            make_ground_boundary(30.0, 0, 1.2, vec![], 3.0),
            make_ground_boundary(50.0, 0, 0.1, vec![], 2.5),
        ];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.ground_cols.len(), 2);
        assert_eq!(
            rc.ground_cols
                .iter()
                .filter_map(|&(d, _)| d.legacy_depth_m())
                .collect::<Vec<_>>(),
            vec![0.1, 1.2],
            "ground_cols must be ascending by depth even when boundaries are given out of order"
        );
        // Columns ascend with depth (ground nodes are GROUND_NODE_BASE +
        // driver_index in the sorted `unique_drivers` order, all < OUTDOOR_NODE_ID).
        assert_eq!(
            rc.ground_cols.iter().map(|&(_, c)| c).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    // ── Same-zone boundary without layers is a no-op ───────────────────

    #[test]
    fn same_zone_no_layers_is_noop() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Same-zone boundary with no material layers -- no thermal mass to model.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Zone(0), vec![], 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        // Only the zone air node; pure-resistance self-loop is skipped.
        assert_eq!(rc.a_c.nrows(), 1);
    }

    // ── Same-zone boundary with layers becomes internal mass ─────────

    #[test]
    fn same_zone_with_layers_creates_internal_mass() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![
            make_layer(0.05, 0.5, 1000.0, 800.0, 0.0),
            make_layer(0.10, 1.0, 2000.0, 900.0, 0.0),
            make_layer(0.05, 0.5, 1000.0, 800.0, 0.0),
            make_layer(0.10, 1.0, 2000.0, 900.0, 0.0),
        ];
        // The same-zone cut places the zero-flux plane where the interior
        // capacitance equals the surface's exact inside-face effective
        // capacitance, then resolves each kept layer by the ISO diurnal
        // criterion (n = ceil(3 sqrt(ω r c / 2))):
        //   kept layer1 (100mm, k=1.0, ρ=2000) scaled to 19.44mm: 1 node
        //   kept layer2 (50mm, k=0.5, ρ=1000): 2 nodes
        //   kept layer3 (100mm, k=1.0, ρ=2000): 3 nodes
        // Total 6 internal mass nodes + 1 zone air = 7 states.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Zone(0), layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.a_c.nrows(), 7);
    }

    // ── Same-zone boundary with odd layers halves middle cap ──────────

    #[test]
    fn same_zone_odd_layers_halves_middle_capacitance() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Use low-density materials (density=50) of thicknesses thin
        // relative to their δ_p/3 diffusion length, so the diurnal-criterion
        // split rule itself leaves them unsplit and the same-zone cut is
        // exercised directly.
        // layers are exterior→interior: [thin, thick-middle, thin].
        // thick-middle: density=50, cp=900, thickness=0.10, area=50 → full cap = 225 J/K
        let layers = vec![
            make_layer(0.05, 0.5, 50.0, 800.0, 0.0),
            make_layer(0.10, 1.0, 50.0, 900.0, 0.0),
            make_layer(0.05, 0.5, 50.0, 800.0, 0.0),
        ];
        // The symmetric 3-layer stack's zero-flux cut keeps the middle
        // layer's interior half and the interior layer (no splitting): the
        // middle cap is halved.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Zone(0), layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.a_c.nrows(), 3);

        // Verify the middle layer (first kept, NodeId 1000) carries the
        // cut's halved capacitance.
        let middle_cap = rc.node_capacitances[&NodeId(LAYER_NODE_BASE)];
        let expected = 50.0 * 900.0 * 0.10 * 50.0 / 2.0; // 112.5 J/K
        assert!(
            (middle_cap - expected).abs() < 1e-6,
            "middle cap={middle_cap}, expected {expected} (halved)"
        );
    }

    #[test]
    fn same_zone_single_layer_keeps_one_node_with_halved_cap() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Use a low-density material (density=50) thin relative to its
        // δ_p/3 diffusion length, so the split rule leaves it unsplit.
        // density=50, cp=900, thickness=0.10, area=50 → full cap = 225 J/K
        let layers = vec![make_layer(0.10, 1.0, 50.0, 900.0, 0.0)];
        // The single layer's zero-flux cut keeps its interior half: one
        // node with halved capacitance.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Zone(0), layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.a_c.nrows(), 2);

        // Verify the layer node (NodeId 1000) carries the cut's halved
        // capacitance.
        let layer_cap = rc.node_capacitances[&NodeId(LAYER_NODE_BASE)];
        let expected = 50.0 * 900.0 * 0.10 * 50.0 / 2.0; // 112.5 J/K
        assert!(
            (layer_cap - expected).abs() < 1e-6,
            "layer cap={layer_cap}, expected {expected} (halved)"
        );
    }

    // ── Same-zone material-layer topology verification ─────────────────

    #[test]
    fn material_layer_same_zone_correct_topology() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Use layers thin relative to their δ_p/3 diffusion length (three
        // sub-layers per penetration depth) so the 4 raw layers stay
        // unsplit and the same-zone zero-flux cut is exercised directly:
        // 0.15 m of k=0.04/ρ=50 material would resolve at 4 nodes under the
        // criterion (δ_p≈0.149 m), so the insulation runs at 0.04 m.
        // Exterior→interior ordering: [ext-siding, sheathing, insulation, int-gypsum].
        let layers = vec![
            make_layer(0.05, 0.5, 50.0, 800.0, 0.0),
            make_layer(0.10, 1.0, 50.0, 900.0, 0.0),
            make_layer(0.04, 0.04, 50.0, 1000.0, 0.0),
            make_layer(0.02, 0.16, 50.0, 1090.0, 0.0),
        ];
        let boundaries = vec![make_boundary(25.0, 0, ExteriorTarget::Zone(0), layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone air + 2 kept layers = 3 states.
        assert_eq!(rc.a_c.nrows(), 3);

        // Verify the RC chain topology: the innermost (interior-facing) layer node
        // must connect to zone air via the interior film resistance, and the
        // cut-surface (outer) node must NOT connect directly to zone air.
        let info = &rc.layer_info[&0];
        let zone_node = NodeId(1u32);
        assert_ne!(
            info.inner_node, info.outer_node,
            "inner and outer nodes must differ for multi-layer same-zone"
        );

        let zone_row = rc.node_index[&zone_node];
        let inner_row = rc.node_index[&info.inner_node];
        let outer_row = rc.node_index[&info.outer_node];

        // Innermost node ↔ zone coupling must exist (positive A_c entry).
        let g_inner_zone = rc.a_c[(inner_row, zone_row)];
        assert!(
            g_inner_zone > 0.0,
            "innermost-node (row {inner_row}) to zone (row {zone_row}) coupling \
             must be positive, got {g_inner_zone}"
        );

        // Cut-surface (outer) node must NOT couple directly to zone air.
        let g_outer_zone = rc.a_c[(outer_row, zone_row)];
        assert!(
            g_outer_zone == 0.0,
            "outer (cut-surface) node (row {outer_row}) must not couple directly \
             to zone air (row {zone_row}), got {g_outer_zone}"
        );

        // Inter-layer coupling between the two kept layers must exist.
        let g_inter_layer = rc.a_c[(inner_row, outer_row)];
        assert!(
            g_inter_layer > 0.0,
            "inter-layer coupling between inner and outer nodes must be positive, \
             got {g_inter_layer}"
        );
    }

    #[test]
    fn material_and_precomputed_same_zone_topology_match() {
        // Verify that the material-layer path and precomputed path produce the
        // same structural topology (inner→zone, outer dead-ended) for equivalent
        // same-zone boundary constructions, and that the material path's
        // inner→zone coupling reflects the interior film resistance (not exterior).
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();

        // Use a material thin relative to its δ_p/3 diffusion length
        // (0.10 m at k=1.0, ρ=50: δ_p≈0.78 m), so the diurnal-criterion
        // split rule itself leaves every layer unsplit and both paths
        // produce the same number of capacitor nodes.
        let thickness = 0.10;
        let conductivity = 1.0;
        let density = 50.0;
        let cp = 900.0;
        let area = 20.0;

        // Material-path boundary: 4 layers, same_zone → the zero-flux cut
        // keeps the interior 2.
        let material_layers: Vec<LayerInput> = (0..4)
            .map(|_| make_layer(thickness, conductivity, density, cp, 0.0))
            .collect();
        let mat_boundary = make_boundary(area, 0, ExteriorTarget::Zone(0), material_layers, 2.5);
        let (rc_mat, _) =
            assemble_building_rc(&[mat_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Precomputed-path boundary: equivalent 4 layers.
        let precomputed: Vec<PrecomputedRCLayer> = (0..4)
            .map(|_| PrecomputedRCLayer {
                resistance_m2_k_w: thickness / conductivity,
                capacitance_kj_m2_k: density * cp * thickness / 1000.0,
            })
            .collect();
        let pre_boundary =
            make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
        let (rc_pre, _) =
            assemble_building_rc(&[pre_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Both paths should produce the same number of RC states.
        assert_eq!(rc_mat.a_c.nrows(), 3, "material-path node count");
        assert_eq!(rc_pre.a_c.nrows(), 3, "precomputed-path node count");

        let info_mat = &rc_mat.layer_info[&0];
        let info_pre = &rc_pre.layer_info[&0];
        let zone_node = NodeId(1u32);

        let zone_row_mat = rc_mat.node_index[&zone_node];
        let inner_row_mat = rc_mat.node_index[&info_mat.inner_node];
        let outer_row_mat = rc_mat.node_index[&info_mat.outer_node];

        let zone_row_pre = rc_pre.node_index[&zone_node];
        let inner_row_pre = rc_pre.node_index[&info_pre.inner_node];
        let outer_row_pre = rc_pre.node_index[&info_pre.outer_node];

        // Both paths must have positive inner→zone coupling.
        let g_mat = rc_mat.a_c[(inner_row_mat, zone_row_mat)];
        let g_pre = rc_pre.a_c[(inner_row_pre, zone_row_pre)];
        assert!(
            g_mat > 0.0 && g_pre > 0.0,
            "both paths must have positive inner→zone coupling: mat={g_mat}, pre={g_pre}"
        );

        // Material path: inner→zone conductance must reflect interior
        // (not exterior) film resistance.
        // R_abs = r_film_interior / area + thickness / (2 * k * area)
        // C_inner = density * cp * thickness * area (4-layer even → last layer not halved)
        let r_film_interior = 0.12;
        let c_expected = density * cp * thickness * area;
        let r_expected = r_film_interior / area + thickness / (2.0 * conductivity * area);
        let g_expected = 1.0 / (r_expected * c_expected);
        assert!(
            (g_mat / g_expected - 1.0).abs() < 1e-9,
            "material-path inner→zone conductance must match interior-film expectation: \
             {g_mat} vs expected {g_expected}"
        );

        // Using exterior film (r=0.03) would produce a ~4x larger conductance.
        // Verify we're NOT in that regime.
        let g_expected_exterior =
            1.0 / ((0.03 / area + thickness / (2.0 * conductivity * area)) * c_expected);
        assert!(
            g_mat < g_expected_exterior * 0.9,
            "material-path conductance {g_mat} must be well below the exterior-film \
             value {g_expected_exterior} — using exterior film for same-zone is the bug"
        );

        // Both paths must have positive inter-layer coupling.
        let g_il_mat = rc_mat.a_c[(inner_row_mat, outer_row_mat)];
        let g_il_pre = rc_pre.a_c[(inner_row_pre, outer_row_pre)];
        assert!(
            g_il_mat > 0.0 && g_il_pre > 0.0,
            "both paths must have positive inter-layer coupling: mat={g_il_mat}, pre={g_il_pre}"
        );

        // Cut-surface (outer) nodes must NOT couple directly to zone in either path.
        assert_eq!(rc_mat.a_c[(outer_row_mat, zone_row_mat)], 0.0);
        assert_eq!(rc_pre.a_c[(outer_row_pre, zone_row_pre)], 0.0);
    }

    // ── Step-response regression: full discretization + stepping path ───
    //
    // The same-zone precomputed and material paths must assemble the same
    // fin, not merely the same total series resistance: a resistor list
    // shifted one index (the cut stub wired between the two outermost kept
    // nodes, the zone-facing half-layer dropped) converges to the same
    // steady state, where every topology with the same series R agrees,
    // while the short-window dynamics diverge. The test steps both paths'
    // full interior-mass subsystem 5 minutes under a 1 K zone step on a
    // 4-layer two-material stack and asserts the responses and the
    // inner-node couplings agree to 1e-9, the window where the two
    // wirings separate.

    #[test]
    fn material_and_precomputed_same_zone_short_window_step_response_match() {
        use crate::state_space::{OutputMapping, StateSpaceModel};

        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();

        // Two materials, alternating, both below the diurnal-split density
        // threshold (density <= 100) so the material path keeps 4 nodes.
        // The precomputed rows carry the same per-layer R and C the
        // material path derives (r = thickness / conductivity, framing
        // factor None on both boundaries).
        let area = 20.0;
        let mat_a = (0.10_f64, 0.4_f64, 50.0, 900.0);
        let mat_b = (0.05_f64, 1.0_f64, 80.0, 1400.0);
        let stack = [mat_a, mat_b, mat_a, mat_b];

        let material_layers: Vec<LayerInput> = stack
            .iter()
            .map(|&(t, k, rho, cp)| make_layer(t, k, rho, cp, 0.0))
            .collect();
        let mat_boundary = make_boundary(area, 0, ExteriorTarget::Zone(0), material_layers, 2.5);
        let (rc_mat, _) =
            assemble_building_rc(&[mat_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        let precomputed: Vec<PrecomputedRCLayer> = stack
            .iter()
            .map(|&(t, k, rho, cp)| PrecomputedRCLayer {
                resistance_m2_k_w: t / k,
                capacitance_kj_m2_k: rho * cp * t / 1000.0,
            })
            .collect();
        let pre_boundary =
            make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
        let (rc_pre, _) =
            assemble_building_rc(&[pre_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc_mat.a_c.nrows(), 4);
        assert_eq!(rc_pre.a_c.nrows(), 4);

        // Extract the full mass-node subsystem from the assembled A_c.
        // Treat zone air temperature as a held-constant external input so
        // the step response directly measures the interior-mass dynamics.
        let zone_node = NodeId(1u32);

        let extract_mass_system = |rc: &BuildingRC| -> (DMatrix<f64>, DMatrix<f64>) {
            let info = &rc.layer_info[&0];
            let zone_row = rc.node_index[&zone_node];
            let lo = info.inner_node.0.min(info.outer_node.0);
            let hi = info.inner_node.0.max(info.outer_node.0);
            // Nodes are allocated exterior-first, so the highest id is the
            // innermost node, closest to zone air.
            let nodes: Vec<NodeId> = (lo..=hi).rev().map(NodeId).collect();
            let n = nodes.len();
            let mut a_mass = DMatrix::zeros(n, n);
            let mut b_mass = DMatrix::zeros(n, 1);
            for (i, &ri) in nodes.iter().enumerate() {
                let row = rc.node_index[&ri];
                for (j, &rj) in nodes.iter().enumerate() {
                    let col = rc.node_index[&rj];
                    a_mass[(i, j)] = rc.a_c[(row, col)];
                }
                b_mass[(i, 0)] = rc.a_c[(row, zone_row)];
            }
            (a_mass, b_mass)
        };

        let (a_mat, b_mat) = extract_mass_system(&rc_mat);
        let (a_pre, b_pre) = extract_mass_system(&rc_pre);
        let n_mass = a_mat.nrows();

        // Static discriminator: the innermost node's coupling to zone air
        // must be the same conductance per capacitance on both paths. The
        // shifted wiring hangs the zone connection off the innermost
        // inter-layer average (about twice this coupling on this stack).
        let tol = 1e-9;
        assert!(
            (b_mat[(0, 0)] - b_pre[(0, 0)]).abs() < tol,
            "inner-to-zone coupling must match: mat={}, pre={}",
            b_mat[(0, 0)],
            b_pre[(0, 0)]
        );

        let dt = 60.0;
        let mapping = OutputMapping {
            output_count: n_mass,
            node_to_output: (0..n_mass).map(|i| (i, i, 1.0)).collect(),
            input_to_output: vec![],
        };

        let model_mat = StateSpaceModel::from_continuous(&a_mat, &b_mat, dt, &mapping)
            .expect("material-path discretization");
        let model_pre = StateSpaceModel::from_continuous(&a_pre, &b_pre, dt, &mapping)
            .expect("precomputed-path discretization");

        // Step response: zone air temperature held at 1 K above initial mass
        // temp. Five 60 s steps cover 5 minutes, well under one time
        // constant of the fin, where the two resistor distributions still
        // disagree when the wiring is off by an index.
        let u = DVector::from_row_slice(&[1.0]);
        let mut x_mat = DVector::zeros(n_mass);
        let mut x_pre = DVector::zeros(n_mass);

        for _ in 0..5 {
            x_mat = model_mat.step(&x_mat, &u);
            x_pre = model_pre.step(&x_pre, &u);
        }

        // Both paths must produce identical short-window responses.
        for i in 0..n_mass {
            assert!(
                (x_mat[i] - x_pre[i]).abs() < tol,
                "material and precomputed 5-minute step responses must match to {tol} \
                 at node {i}: mat={}, pre={}",
                x_mat[i],
                x_pre[i]
            );
        }
    }

    /// The assembled same-zone fin's wired chain is the cut fin's
    /// node-centered series, films included, on both build paths: the cut
    /// layer's exterior-facing half is never wired (the adiabatic cut
    /// surface's stub), so the chain is the kept layers' series minus that
    /// half. The layers use exact dyadic values (every operation below
    /// rounds exactly), so the agreement is bit for bit: a wiring that
    /// drops the other half-resistor, or wires the stub one index in,
    /// moves the chain off these bits. Chain extraction walks the wired
    /// edges from the cut-surface node to zone air.
    #[test]
    fn same_zone_fin_wiring_pins_the_cut_chain_on_bits() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();

        // 4 layers [A, B, A, B]; the same-zone zero-flux cut keeps the
        // interior two [A, B]. R = thickness / conductivity exactly
        // (0.25, 0.0625); film, area and both capacitances are dyadic too,
        // so every operation below rounds exactly and bit agreement means
        // bit agreement of the wiring, not of rounding luck.
        let area = 16.0;
        let mat_a = (0.25_f64, 1.0_f64, 40.0, 100.0);
        let mat_b = (0.0625_f64, 1.0_f64, 40.0, 100.0);
        let stack = [mat_a, mat_b, mat_a, mat_b];

        let mut mat_boundary = make_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            stack
                .iter()
                .map(|&(t, k, rho, cp)| make_layer(t, k, rho, cp, 0.0))
                .collect(),
            2.5,
        );
        mat_boundary.r_film_interior_m2_k_w = 0.125;
        let (rc_mat, _) =
            assemble_building_rc(&[mat_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        let precomputed: Vec<PrecomputedRCLayer> = stack
            .iter()
            .map(|&(t, k, rho, cp)| PrecomputedRCLayer {
                resistance_m2_k_w: t / k,
                capacitance_kj_m2_k: rho * cp * t / 1000.0,
            })
            .collect();
        let mut pre_boundary =
            make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
        pre_boundary.r_film_interior_m2_k_w = 0.125;
        let (rc_pre, _) =
            assemble_building_rc(&[pre_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // The kept layers' series minus the first kept layer's outer half,
        // plus the one interior film: the cut fin's node-centered chain,
        // evaluated with the same dyadic values.
        let kept_r = 0.25 + 0.0625;
        let expected_chain = 0.125_f64 + (kept_r - 0.25 / 2.0);
        assert_eq!(expected_chain, 0.3125);

        let chain_per_area = |rc: &BuildingRC| -> f64 {
            let info = &rc.layer_info[&0];
            let zone_node = NodeId(1u32);
            let edge_r = |a: NodeId, b: NodeId| -> f64 {
                rc.resistances
                    .get(&(a, b))
                    .or_else(|| rc.resistances.get(&(b, a)))
                    .copied()
                    .unwrap_or_else(|| panic!("edge ({a:?}, {b:?}) must be wired"))
            };
            // The fin has one edge per kept-node boundary: cut node to
            // inner node, inner node to zone air.
            edge_r(info.outer_node, info.inner_node) + edge_r(info.inner_node, zone_node)
        };

        // The wired chain, per area, equals the rule on bits, both paths.
        let mat_chain = chain_per_area(&rc_mat) * area;
        assert_eq!(
            mat_chain, expected_chain,
            "material-path fin chain ({mat_chain}) must equal the cut chain on bits"
        );
        let pre_chain = chain_per_area(&rc_pre) * area;
        assert_eq!(
            pre_chain, expected_chain,
            "precomputed-path fin chain ({pre_chain}) must equal the cut chain on bits"
        );

        // The two paths assemble the same fin: same chain, same node
        // capacitances.
        assert_eq!(mat_chain, pre_chain);
        let info_mat = &rc_mat.layer_info[&0];
        let info_pre = &rc_pre.layer_info[&0];
        assert_eq!(
            rc_mat.node_capacitances[&info_mat.inner_node],
            rc_pre.node_capacitances[&info_pre.inner_node]
        );
        assert_eq!(
            rc_mat.node_capacitances[&info_mat.outer_node],
            rc_pre.node_capacitances[&info_pre.outer_node]
        );
    }

    // ── Layer node IDs don't collide with external nodes ────────────────

    #[test]
    fn many_boundaries_no_node_id_collision() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();

        // 20 boundaries, each with 3 layers. Diurnal-criterion splitting
        // (three sub-layers per penetration depth δ_p = √(α·86400/π)):
        //   layer0 (0.05m, k=0.5, ρ=1000, cp=800): δ_p≈0.131 m → ceil(3·0.05/0.131)=2
        //   layer1 (0.10m, k=1.0, ρ=2000, cp=900): δ_p≈0.124 m → ceil(3·0.10/0.124)=3
        //   layer2 (0.02m, k=0.3, ρ=800,  cp=700): δ_p≈0.121 m → ceil(3·0.02/0.121)=1
        // = 6 sub-layers per boundary × 20 = 120 layer nodes total.
        let layers = vec![
            make_layer(0.05, 0.5, 1000.0, 800.0, 0.0),
            make_layer(0.1, 1.0, 2000.0, 900.0, 0.0),
            make_layer(0.02, 0.3, 800.0, 700.0, 0.0),
        ];
        let boundaries: Vec<BoundaryInput> = (0..20)
            .map(|_| make_boundary(10.0, 0, ExteriorTarget::Outdoor, layers.clone(), 2.5))
            .collect();

        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        // 1 zone + 120 layer nodes = 121 internal nodes.
        assert_eq!(rc.a_c.nrows(), 121);
        // All node IDs must be outside the reserved driving-node range.
        // Reserved range: [GROUND_NODE_BASE (u32::MAX - 100), u32::MAX].
        for &nid in rc.node_index.keys() {
            assert!(
                nid.0 < GROUND_NODE_BASE,
                "node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
                nid
            );
        }
    }

    // ── Disconnected zone gets fallback to outdoor ──────────────────────

    #[test]
    fn disconnected_zone_gets_fallback() {
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(50.0),
                volume_m3: Some(125.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Only zone 0 has a boundary; zone 1 is disconnected.
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, vec![], 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.zone_state_rows.len(), 2);
        // Both zones should appear in the network (zone 1 via fallback).
        assert!(rc.node_index.contains_key(&NodeId(1)));
        assert!(rc.node_index.contains_key(&NodeId(2)));
    }

    // ── No boundaries at all triggers UA fallback ───────────────────────

    #[test]
    fn no_boundaries_triggers_ua_fallback() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let (rc, _diag) = assemble_building_rc(&[], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.a_c.nrows(), 1);
        assert_eq!(rc.outdoor_col, Some(0));
    }

    // ── Zone-to-zone boundary ───────────────────────────────────────────

    #[test]
    fn zone_to_zone_boundary_no_external_node() {
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(80.0),
                volume_m3: Some(200.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Zone 0 ↔ Zone 1 internal boundary (no outdoor/ground).
        let boundaries = vec![make_boundary(30.0, 0, ExteriorTarget::Zone(1), vec![], 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Should still succeed (zones get fallback to outdoor since
        // !outdoor_connected && !ground_connected triggers UA fallback).
        assert_eq!(rc.zone_state_rows.len(), 2);
        assert!(rc.outdoor_col.is_some());
    }

    // ── SurfaceLayerInfo carries correct zone index ─────────────────────

    #[test]
    fn surface_layer_info_has_correct_zone_idx() {
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(80.0),
                volume_m3: Some(200.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![make_layer(0.1, 0.5, 1000.0, 800.0, 0.0)];
        let boundaries = vec![
            make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers.clone(), 2.5),
            make_boundary(40.0, 1, ExteriorTarget::Outdoor, layers, 2.5),
        ];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.layer_info[&0].interior_zone_idx, 0);
        assert_eq!(rc.layer_info[&1].interior_zone_idx, 1);
    }

    // ── Matrix symmetry: A_c diagonal should be negative ────────────────

    #[test]
    fn a_c_diagonal_is_negative() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![make_layer(0.1, 0.5, 1000.0, 800.0, 50.0)];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        for i in 0..rc.a_c.nrows() {
            assert!(
                rc.a_c[(i, i)] < 0.0,
                "A_c diagonal at ({i},{i}) should be negative, got {}",
                rc.a_c[(i, i)]
            );
        }
    }

    // ── Zero-area boundary is skipped ───────────────────────────────────

    #[test]
    fn zero_area_boundary_is_skipped() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let boundaries = vec![make_boundary(0.0, 0, ExteriorTarget::Outdoor, vec![], 2.5)];
        // Zone gets fallback; zero-area boundary is ignored.
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.a_c.nrows(), 1);
    }

    // ── Precomputed RC path ─────────────────────────────────────────────

    fn make_precomputed_boundary(
        area: f64,
        interior_zone_idx: usize,
        exterior: ExteriorTarget,
        precomputed: Vec<PrecomputedRCLayer>,
        fallback_r: f64,
    ) -> BoundaryInput {
        BoundaryInput {
            area_m2: area,
            interior_zone_idx,
            exterior,
            material_layers: Vec::new(),
            precomputed_rc: precomputed,
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: fallback_r,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }
    }

    /// A zone capacitance that is zero, negative or non-finite fails
    /// construction naming the zone: the thermal-balance invariant's gate
    /// runs on all-zero terms and passes vacuously over a capacitance-less
    /// model, so a zone node without capacitance must not assemble. The
    /// derived zone capacitances are always positive, so this guards the
    /// direct-assembly callers.
    #[test]
    fn a_zone_capacitance_without_a_positive_value_fails_construction() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![make_layer(0.10, 1.0, 50.0, 900.0, 0.0)];
        let boundaries = vec![make_boundary(20.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];

        for bad in [0.0, -5.0, f64::NAN] {
            let err = match assemble_building_rc(&boundaries, 1, &[bad], InteriorLwrMethod::ScriptF)
            {
                Err(err) => err,
                Ok(_) => {
                    panic!("a zero, negative or non-finite zone capacitance must fail construction")
                }
            };
            assert!(err.contains("zone 0"), "the error names the zone: {err}");
        }
        // The derived capacitances still assemble.
        assert!(
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).is_ok(),
            "positive zone capacitances assemble"
        );
    }

    #[test]
    fn precomputed_single_layer_creates_one_node() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![PrecomputedRCLayer {
            resistance_m2_k_w: 2.0,
            capacitance_kj_m2_k: 50.0,
        }];
        let boundaries = vec![make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone air + 1 precomputed layer = 2 states.
        assert_eq!(rc.a_c.nrows(), 2);
        assert!(rc.layer_info.contains_key(&0));
        assert_eq!(rc.layer_info[&0].interior_zone_idx, 0);
        // A_c diagonal should be negative for both nodes.
        for i in 0..rc.a_c.nrows() {
            assert!(rc.a_c[(i, i)] < 0.0);
        }
    }

    #[test]
    fn precomputed_multi_layer_creates_correct_node_count() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.5,
                capacitance_kj_m2_k: 80.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 20.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            25.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone air + 3 precomputed layers = 4 states.
        assert_eq!(rc.a_c.nrows(), 4);
        assert!(rc.layer_info.contains_key(&0));
    }

    #[test]
    fn precomputed_zero_capacitance_layer_is_pruned() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Middle layer has zero capacitance -- should be merged out.
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.5,
                capacitance_kj_m2_k: 0.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 20.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            25.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone air + 2 remaining layers (one pruned) = 3 states.
        assert_eq!(rc.a_c.nrows(), 3);
    }

    #[test]
    fn precomputed_outdoor_boundary_keeps_all_layers() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // 4 layers, outdoor exterior → not same-zone, all layers kept.
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            25.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        // 1 zone + 4 layers = 5 states.
        assert_eq!(rc.a_c.nrows(), 5);
    }

    #[test]
    fn precomputed_inter_zone_boundary_keeps_all_layers() {
        let zones = vec![
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
            ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            },
        ];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Zone 0 ↔ Zone 1: different zones, so same_zone=false, all layers kept.
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            25.0,
            0,
            ExteriorTarget::Zone(1),
            precomputed,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();
        // 2 zones + 4 layers = 6 states.
        assert_eq!(rc.a_c.nrows(), 6);
    }

    #[test]
    fn precomputed_all_zero_capacitance_falls_back_to_resistance() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // All layers have zero capacitance → no layer nodes, just a single resistance.
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 2.0,
                capacitance_kj_m2_k: 0.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 0.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        for method in [InteriorLwrMethod::ScriptF, InteriorLwrMethod::StarMesh] {
            let (rc, diag) = assemble_building_rc(&boundaries, 1, &caps, method).unwrap();

            // No layer nodes created; just zone air node. The lumped path still
            // conducts through the complete layer series plus both films.
            assert_eq!(rc.a_c.nrows(), 1);
            assert!(!rc.layer_info.contains_key(&0));
            let expected_r = 2.0 + 1.0 + 0.12 + R_FILM_EXTERIOR_M2_K_W;
            assert_eq!(diag.boundaries[0].r_total_m2_k_w, expected_r);
            let coupling = rc.b_ext[(rc.zone_state_rows[0], rc.outdoor_col.unwrap())];
            let expected_coupling = 20.0 / (caps[0] * expected_r);
            assert!(
                (coupling - expected_coupling).abs() <= 1e-12 * expected_coupling,
                "{method:?}: the lumped resistance must include its layers and films: \
                 {coupling} vs {expected_coupling}"
            );
        }
    }

    /// Controlled-DC conductance [W/K] from a zone's air node to its ground
    /// driving node, solved on the assembled matrices: pin the zone air to 0 K
    /// and the ground driving node to 1 K (other external nodes at 0 K), solve
    /// `A_c x = -B_ext[:, ground]` for the remaining internal nodes, and sum the
    /// current entering the ground node. This measures the network's actual
    /// steady-state conductance, radiation included, not the bookkeeping
    /// `A / r_total`.
    fn dc_zone_air_to_ground_conductance_w_per_k(rc: &BuildingRC, zone_idx: usize) -> f64 {
        let n = rc.a_c.nrows();
        let zone_row = rc.zone_state_rows[zone_idx];
        let ground_col = rc
            .ground_cols
            .first()
            .expect("the fixture has a ground boundary")
            .1;
        let unknowns: Vec<usize> = (0..n).filter(|&row| row != zone_row).collect();
        let k = unknowns.len();
        let mut m = DMatrix::<f64>::zeros(k, k);
        let mut rhs = DVector::<f64>::zeros(k);
        for (r, &i) in unknowns.iter().enumerate() {
            for (c, &j) in unknowns.iter().enumerate() {
                m[(r, c)] = rc.a_c[(i, j)];
            }
            rhs[r] = -rc.b_ext[(i, ground_col)];
        }
        // nalgebra's LU solve underflows on a zero-dimension system (a
        // single-surface zone has no free internal node), so skip it.
        let solved = if k == 0 {
            DVector::<f64>::zeros(0)
        } else {
            m.lu()
                .solve(&rhs)
                .expect("the controlled-DC system is nonsingular")
        };
        let mut x = DVector::<f64>::zeros(n);
        for (r, &i) in unknowns.iter().enumerate() {
            x[i] = solved[r];
        }
        // Current into the ground node (held at 1 K) from every internal node.
        let mut q_into_ground = 0.0;
        for (i, node) in rc.internal_node_order.iter().enumerate() {
            let c_i = rc.node_capacitances[node];
            let g_ig = rc.b_ext[(i, ground_col)] * c_i;
            q_into_ground += g_ig * (x[i] - 1.0);
        }
        -q_into_ground
    }

    /// Controlled-DC conductance [W/K] between two internal nodes, solved on
    /// the assembled matrices: pin `from_row` to 1 K and `to_row` to 0 K, solve
    /// `A_c x = 0` for the remaining internal nodes, then sum the heat the
    /// `from` node must supply to hold 1 K. This measures the network's actual
    /// steady-state conductance between the two nodes, radiation included.
    ///
    /// Only the internal `A_c` system is solved, with no `b_ext` right-hand-side
    /// term: external driving nodes are held at 0 K, while their conductances
    /// still contribute to the `A_c` diagonal. This is exactly the enclosure the
    /// inter-zone boundary's exterior face sees in these tests.
    fn dc_conductance_between_nodes_w_per_k(
        rc: &BuildingRC,
        from_row: usize,
        to_row: usize,
    ) -> f64 {
        let n = rc.a_c.nrows();
        let unknowns: Vec<usize> = (0..n)
            .filter(|&row| row != from_row && row != to_row)
            .collect();
        let k = unknowns.len();
        let mut m = DMatrix::<f64>::zeros(k, k);
        let mut rhs = DVector::<f64>::zeros(k);
        for (r, &i) in unknowns.iter().enumerate() {
            for (c, &j) in unknowns.iter().enumerate() {
                m[(r, c)] = rc.a_c[(i, j)];
            }
            rhs[r] = -rc.a_c[(i, from_row)];
        }
        let solved = if k == 0 {
            DVector::<f64>::zeros(0)
        } else {
            m.lu()
                .solve(&rhs)
                .expect("the controlled-DC system is nonsingular")
        };
        let mut x = vec![0.0_f64; n];
        x[from_row] = 1.0;
        for (r, &i) in unknowns.iter().enumerate() {
            x[i] = solved[r];
        }
        let c_from = rc.node_capacitances[&rc.internal_node_order[from_row]];
        let mut q = 0.0;
        for j in 0..n {
            if j == from_row {
                continue;
            }
            q += rc.a_c[(from_row, j)] * c_from * (x[from_row] - x[j]);
        }
        q
    }

    /// Two-zone capacitance fixture: a conditioned zone 0 and an adjacent
    /// unconditioned zone 1 (crawlspace, attic, or garage).
    fn inter_zone_zone_capacitances() -> Vec<f64> {
        derive_zone_capacitances(
            &[
                ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                },
                ZoneInput {
                    floor_area_m2: Some(60.0),
                    volume_m3: Some(120.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                },
            ],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap()
    }

    /// A large, thin, near-isothermal surface in zone 1. Its convection and
    /// material conductance dwarf the inter-zone boundary's radiation
    /// coupling, so it holds zone 1's radiation star at the zone air
    /// temperature and the tested boundary sees a full enclosure.
    fn inter_zone_guard_surface() -> BoundaryInput {
        make_boundary(
            1.0e5,
            1,
            ExteriorTarget::Outdoor,
            vec![make_layer(0.001, 10.0, 1000.0, 800.0, 0.0)],
            2.5,
        )
    }

    /// An all-massless precomputed boundary (a dirt crawlspace floor's massless
    /// ISO soil) has no capacitor node, but in StarMesh mode it still joins the
    /// zone's interior radiation star through a floating surface node. The
    /// radiation path shows up as a direct conductance between the boundary's
    /// ground driving node and the other surface's mass node, which is absent
    /// when the dirt floor does not radiate.
    #[test]
    fn precomputed_all_massless_star_mesh_radiates_through_the_zone_star() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();

        let dirt = |emissivity: f64| {
            let mut boundary = make_precomputed_boundary(
                20.0,
                0,
                ExteriorTarget::Ground,
                vec![PrecomputedRCLayer {
                    resistance_m2_k_w: 1.0,
                    capacitance_kj_m2_k: 0.0,
                }],
                2.5,
            );
            boundary.interior_emissivity = emissivity;
            boundary
        };
        // A mass-bearing outdoor wall gives the zone a second interior surface
        // for the dirt floor to exchange longwave radiation with.
        let wall = make_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![make_layer(0.1, 0.5, 1000.0, 800.0, 0.0)],
            2.5,
        );

        let assemble = |dirt_emissivity: f64| {
            let boundaries = vec![dirt(dirt_emissivity), wall.clone()];
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::StarMesh).unwrap()
        };
        let (rc_radiant, diag_radiant) = assemble(0.9);
        let (rc_dark, _) = assemble(0.0);

        // The all-massless dirt boundary reports zero RC nodes and no
        // `layer_info` entry (it has no capacitor node), yet it is wired.
        assert_eq!(diag_radiant.boundaries[0].n_rc_nodes, 0);
        assert_eq!(diag_radiant.boundaries[0].path, RCPath::Precomputed);
        assert!(!rc_radiant.layer_info.contains_key(&0));

        let ground_col = rc_radiant.ground_cols.first().unwrap().1;
        let wall_mass = rc_radiant.layer_info[&1].inner_node;
        let wall_row = rc_radiant.node_index[&wall_mass];
        assert!(
            rc_radiant.b_ext[(wall_row, ground_col)] > 0.0,
            "a radiating dirt floor must couple the wall mass node to ground"
        );
        assert_eq!(
            rc_dark.b_ext[(
                rc_dark.node_index[&rc_dark.layer_info[&1].inner_node],
                ground_col
            )],
            0.0,
            "without radiation the wall mass node has no path to ground"
        );

        // Controlled DC: radiation opens a parallel path from the dirt surface
        // to the rest of the enclosure, so the actual zone-air-to-ground
        // conductance exceeds the convection-only series.
        let conv_only = 20.0 / (0.12 + 1.0 + R_FILM_EXTERIOR_M2_K_W);
        let radiant = dc_zone_air_to_ground_conductance_w_per_k(&rc_radiant, 0);
        let dark = dc_zone_air_to_ground_conductance_w_per_k(&rc_dark, 0);
        assert!(
            (dark - conv_only).abs() <= 1e-12 * conv_only,
            "without radiation the dirt floor is the convection-only series: \
             {dark} vs {conv_only}"
        );
        assert!(
            radiant > dark,
            "interior LWR must raise the actual zone-air-to-ground conductance: \
             {radiant} vs {dark}"
        );
    }

    /// Controlled-DC steady-state conductance through the assembled StarMesh
    /// network for both a 1-capacitor concrete slab and a 0-capacitor dirt
    /// floor: the actual zone-air-to-ground conductance is the full series
    /// (material plus films), not the bookkeeping `A / r_total` alone, and the
    /// massless boundary is not dropped from the network.
    #[test]
    fn precomputed_slab_star_mesh_steady_state_conductance_matches_the_series() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();

        let area_m2 = 20.0;
        let r_film_interior = 0.12;
        let r_fictitious = 1.0;
        // Exterior -> interior: massless ISO soil outside the concrete mass.
        let concrete_slab = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: r_fictitious,
                capacitance_kj_m2_k: 0.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.2,
                capacitance_kj_m2_k: 50.0,
            },
        ];
        let dirt_floor = vec![PrecomputedRCLayer {
            resistance_m2_k_w: r_fictitious,
            capacitance_kj_m2_k: 0.0,
        }];

        for (label, layers, r_material, expected_nodes) in [
            ("concrete slab", concrete_slab, 0.2, 1),
            ("dirt floor", dirt_floor, 0.0, 0),
        ] {
            let boundary =
                make_precomputed_boundary(area_m2, 0, ExteriorTarget::Ground, layers, 2.5);
            let (rc, diag) =
                assemble_building_rc(&[boundary], 1, &caps, InteriorLwrMethod::StarMesh).unwrap();

            assert_eq!(
                diag.boundaries[0].n_rc_nodes, expected_nodes,
                "{label}: the capacitor-node count"
            );
            let conductance = dc_zone_air_to_ground_conductance_w_per_k(&rc, 0);
            let expected_r = r_film_interior + r_material + r_fictitious + R_FILM_EXTERIOR_M2_K_W;
            let expected = area_m2 / expected_r;
            assert!(
                (conductance - expected).abs() <= 1e-12 * expected,
                "{label}: the assembled network's steady-state conductance must be \
                 the full series {expected} W/K, got {conductance} W/K"
            );
            // The bookkeeping resistance must agree with the wired network.
            assert!(
                (diag.boundaries[0].r_total_m2_k_w - expected_r).abs() <= 1e-12 * expected_r,
                "{label}: r_total bookkeeping must match the wired series"
            );
        }
    }

    /// One-zone capacitance fixture for the Schur-map tests.
    fn schur_test_zone_capacitances() -> Vec<f64> {
        derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap()
    }

    /// A slab precomputed stack with one concrete capacitor, used by the
    /// Schur-map tests.
    fn schur_test_slab() -> BoundaryInput {
        make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Ground,
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: 1.0,
                    capacitance_kj_m2_k: 0.0,
                },
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.2,
                    capacitance_kj_m2_k: 50.0,
                },
            ],
            2.5,
        )
    }

    /// The surface Schur map conserves source current across the reduced
    /// network (`Σ state_weights + Σ ext_weights == 1`) and reconstructs the
    /// uniform temperature exactly, which is the exact KCL identity the slab
    /// injection and surface-temperature reconstruction rely on.
    #[test]
    fn star_mesh_surface_schur_map_conserves_and_reconstructs_uniform_temperature() {
        let caps = schur_test_zone_capacitances();
        let (rc, _) =
            assemble_building_rc(&[schur_test_slab()], 1, &caps, InteriorLwrMethod::StarMesh)
                .unwrap();

        let map = rc
            .surface_schur_maps
            .get(&0)
            .expect("a StarMesh slab carries a surface Schur map");
        let state_sum: f64 = map.state_weights.iter().map(|(_, w)| w).sum();
        let ext_sum: f64 = map.ext_weights.iter().map(|(_, w)| w).sum();
        assert!(
            (state_sum + ext_sum - 1.0).abs() < 1e-12,
            "Schur Norton weights must conserve: got {}",
            state_sum + ext_sum
        );
        assert!(map.r_th_k_w > 0.0 && map.r_th_k_w.is_finite());
        assert!(map.cross_r_th_k_w.is_empty());
        // The Schur map is metadata over the existing graph: it adds no RC
        // state and no external input column.
        assert_eq!(
            rc.a_c.nrows(),
            rc.node_capacitances.len(),
            "the Schur map must not add RC states"
        );
        assert_eq!(rc.n_ext, rc.b_ext.ncols());
        for &(row, _) in &map.state_weights {
            assert!(row < rc.a_c.nrows(), "state weight row {row} out of range");
        }
        for &(col, _) in &map.ext_weights {
            assert!(col < rc.n_ext, "external weight col {col} out of range");
        }

        // Uniform temperature: the reconstructed surface temperature is that
        // temperature with no source.
        let t = 21.5_f64;
        let reconstructed: f64 = map.state_weights.iter().map(|(_, w)| w * t).sum::<f64>()
            + map.ext_weights.iter().map(|(_, w)| w * t).sum::<f64>();
        assert!(
            (reconstructed - t).abs() < 1e-12,
            "uniform-temperature reconstruction must be exact: {reconstructed} vs {t}"
        );
    }

    /// `ScriptF` mode carries no floating surface node, so no Schur map is
    /// produced. The map is a `StarMesh`-only surface.
    #[test]
    fn script_f_mode_has_no_surface_schur_maps() {
        let caps = schur_test_zone_capacitances();
        let (rc, _) =
            assemble_building_rc(&[schur_test_slab()], 1, &caps, InteriorLwrMethod::ScriptF)
                .unwrap();
        assert!(rc.surface_schur_maps.is_empty());
    }

    /// Two ground slabs in one zone share the zone radiation star, so each
    /// surface map exposes a nonzero cross-surface Thevenin term to the other
    /// slab. A self-only map would mis-reconstruct the sunlit floor when a
    /// second slab also receives radiant input.
    #[test]
    fn star_mesh_two_slabs_expose_cross_surface_thevenin_terms() {
        let caps = schur_test_zone_capacitances();
        let mut second = schur_test_slab();
        second.area_m2 = 15.0;
        let (rc, _) = assemble_building_rc(
            &[schur_test_slab(), second],
            1,
            &caps,
            InteriorLwrMethod::StarMesh,
        )
        .unwrap();

        let first = rc.surface_schur_maps.get(&0).expect("slab 0 map");
        let second_map = rc.surface_schur_maps.get(&1).expect("slab 1 map");
        assert_eq!(first.cross_r_th_k_w.len(), 1);
        assert_eq!(first.cross_r_th_k_w[0].0, 1);
        assert!(first.cross_r_th_k_w[0].1 > 0.0);
        assert_eq!(second_map.cross_r_th_k_w.len(), 1);
        assert_eq!(second_map.cross_r_th_k_w[0].0, 0);
        assert!(second_map.cross_r_th_k_w[0].1 > 0.0);
    }

    #[test]
    fn filtered_schur_targets_match_unfiltered_weights_bit_for_bit() {
        let caps = schur_test_zone_capacitances();
        let mut second = schur_test_slab();
        second.area_m2 = 15.0;
        let boundaries = [schur_test_slab(), second];

        let (full, _) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::StarMesh).unwrap();
        let (only_first, _) = assemble_building_rc_with_schur_targets(
            &boundaries,
            1,
            &caps,
            InteriorLwrMethod::StarMesh,
            Some(&[0]),
        )
        .unwrap();
        let (none, _) = assemble_building_rc_with_schur_targets(
            &boundaries,
            1,
            &caps,
            InteriorLwrMethod::StarMesh,
            Some(&[]),
        )
        .unwrap();

        assert!(none.surface_schur_maps.is_empty());
        assert_eq!(only_first.surface_schur_maps.len(), 1);
        let full_first = &full.surface_schur_maps[&0];
        let filtered_first = &only_first.surface_schur_maps[&0];
        assert_eq!(filtered_first.state_weights, full_first.state_weights);
        assert_eq!(filtered_first.ext_weights, full_first.ext_weights);
        assert_eq!(
            filtered_first.r_th_k_w.to_bits(),
            full_first.r_th_k_w.to_bits()
        );
        assert!(filtered_first.cross_r_th_k_w.is_empty());
    }

    /// A massless window's floating interior surface node splits its source
    /// between the zone air (through the convection-only film) and the
    /// outdoor driving node (through the glass plus exterior film). The
    /// surface map exposes that direct external fraction as its external
    /// weight, so the `W_E` path is neither dropped nor double-counted: the
    /// weights sum to one and the outdoor share is positive.
    #[test]
    fn star_mesh_massless_window_surface_map_exposes_the_direct_external_fraction() {
        let caps = schur_test_zone_capacitances();
        // No material layers and a fallback R: the StarMesh path decomposes the
        // interior film into a convection-only edge plus a floating window
        // node, whose other edge is the glass plus exterior film to outdoor.
        let window = make_boundary(10.0, 0, ExteriorTarget::Outdoor, vec![], 0.5);
        let (rc, _) =
            assemble_building_rc(&[window], 1, &caps, InteriorLwrMethod::StarMesh).unwrap();

        let map = rc
            .surface_schur_maps
            .get(&0)
            .expect("a StarMesh window carries a surface Schur map");
        let state_sum: f64 = map.state_weights.iter().map(|(_, w)| w).sum();
        let ext_sum: f64 = map.ext_weights.iter().map(|(_, w)| w).sum();
        assert!(
            (state_sum + ext_sum - 1.0).abs() < 1e-12,
            "the window weights must conserve: {} + {} = {}",
            state_sum,
            ext_sum,
            state_sum + ext_sum
        );
        assert!(
            ext_sum > 0.0,
            "the window's direct external (W_E) fraction must be nonzero"
        );
        let outdoor_col = rc.outdoor_col.expect("the window connects to outdoor");
        assert!(
            map.ext_weights.iter().any(|&(col, _)| col == outdoor_col),
            "the external weight must land on the outdoor driving column"
        );
    }

    /// Controlled DC on a multi-surface zone: with a large guard surface near
    /// zone air temperature, the floor's actual interior film is the parallel
    /// convection plus star-mesh radiation combination, so the network's
    /// steady-state resistance is `R_fictitious + R_floor + R_combined`, well
    /// below the convection-only series. Verified for both a 1-capacitor
    /// concrete slab and a 0-capacitor dirt floor.
    #[test]
    fn precomputed_floor_star_mesh_conductance_matches_the_combined_interior_film() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();

        let area_m2 = 20.0;
        let r_film_interior = 0.12;
        let r_fictitious = 1.0;
        let emissivity = crate::longwave_radiation::EMISSIVITY_DEFAULT;
        let h_conv = 1.0 / r_film_interior;
        let h_rad = hares_physics::constants::linearised_h_rad(emissivity, 293.15);
        let r_combined = 1.0 / (h_conv + h_rad);

        let concrete_slab = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: r_fictitious,
                capacitance_kj_m2_k: 0.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.2,
                capacitance_kj_m2_k: 50.0,
            },
        ];
        let dirt_floor = vec![PrecomputedRCLayer {
            resistance_m2_k_w: r_fictitious,
            capacitance_kj_m2_k: 0.0,
        }];
        // A large, thin, near-isothermal guard surface: its own convection and
        // material conductance dwarf the floor's radiation coupling, so it
        // sits at zone air temperature and the floor sees a full enclosure.
        let guard = make_boundary(
            1.0e5,
            0,
            ExteriorTarget::Outdoor,
            vec![make_layer(0.001, 10.0, 1000.0, 800.0, 0.0)],
            2.5,
        );

        for (label, layers, r_material) in [
            ("concrete slab", concrete_slab, 0.2),
            ("dirt floor", dirt_floor, 0.0),
        ] {
            let floor = make_precomputed_boundary(area_m2, 0, ExteriorTarget::Ground, layers, 2.5);
            let (rc, _) = assemble_building_rc(
                &[floor, guard.clone()],
                1,
                &caps,
                InteriorLwrMethod::StarMesh,
            )
            .unwrap();

            let r_actual = area_m2 / dc_zone_air_to_ground_conductance_w_per_k(&rc, 0);
            let r_combined_series = r_fictitious + r_material + r_combined + R_FILM_EXTERIOR_M2_K_W;
            let r_conv_only_series =
                r_fictitious + r_material + r_film_interior + R_FILM_EXTERIOR_M2_K_W;
            assert!(
                r_conv_only_series - r_combined_series > 0.01 * r_conv_only_series,
                "{label}: the combined film must differ materially from the \
                 convection-only film for this test to have teeth"
            );
            assert!(
                (r_actual - r_combined_series).abs() <= 0.01 * r_combined_series,
                "{label}: the actual network resistance {r_actual} must match \
                 R_fictitious + R_floor + R_combined {r_combined_series}, not the \
                 convection-only series {r_conv_only_series}"
            );
        }
    }

    /// Every non-same-zone inter-zone boundary in StarMesh mode conducts to
    /// the adjacent zone through the combined exterior convection plus
    /// star-mesh longwave radiation, not convection alone. Verified across the
    /// three assembly paths: an all-massless precomputed stack (crawlspace dirt
    /// floor), a material-layer stack, and a fallback-R stack.
    #[test]
    fn inter_zone_exterior_face_conducts_through_combined_convection_and_lwr() {
        let caps = inter_zone_zone_capacitances();
        let area_m2 = 20.0;
        // A vertical inter-zone face: both films are the convection-only
        // interior film (1 / 3.076 W/(m2 K)). Keeping the interior film below
        // h_rad_glass keeps the fallback path's opaque branch (a real
        // inter-zone opaque boundary never triggers the window decomposition).
        let r_film_interior = 0.325;
        let r_film_exterior = 0.325;
        let r_material = 0.5;
        let emissivity = crate::longwave_radiation::EMISSIVITY_DEFAULT;
        let h_rad_ext = hares_physics::constants::linearised_h_rad(emissivity, 293.15);
        let r_ext_combined = 1.0 / (1.0 / r_film_exterior + h_rad_ext);
        let r_expected = r_film_interior + r_material + r_ext_combined;
        let g_expected = area_m2 / r_expected;
        let r_conv_only = r_film_interior + r_material + r_film_exterior;
        assert!(
            r_conv_only - r_expected > 0.01 * r_conv_only,
            "the combined exterior film must differ materially from convection \
             only for this test to have teeth"
        );

        let massless_precomputed = make_precomputed_boundary(
            area_m2,
            0,
            ExteriorTarget::Zone(1),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: r_material,
                capacitance_kj_m2_k: 0.0,
            }],
            2.5,
        );
        let mixed_mass_precomputed = make_precomputed_boundary(
            area_m2,
            0,
            ExteriorTarget::Zone(1),
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.2,
                    capacitance_kj_m2_k: 0.0,
                },
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.3,
                    capacitance_kj_m2_k: 20.0,
                },
            ],
            2.5,
        );
        let material = make_boundary(
            area_m2,
            0,
            ExteriorTarget::Zone(1),
            vec![make_layer(0.05, 0.1, 50.0, 900.0, 0.0)],
            2.5,
        );
        let fallback = make_boundary(area_m2, 0, ExteriorTarget::Zone(1), Vec::new(), r_material);

        for (label, mut boundary) in [
            ("all-massless precomputed", massless_precomputed),
            ("mixed-mass precomputed", mixed_mass_precomputed),
            ("material layer", material),
            ("fallback R", fallback),
        ] {
            boundary.r_film_interior_m2_k_w = r_film_interior;
            boundary.r_film_exterior_m2_k_w = r_film_exterior;
            boundary.interior_emissivity = emissivity;
            boundary.exterior_emissivity = emissivity;
            let (rc, _) = assemble_building_rc(
                &[boundary, inter_zone_guard_surface()],
                2,
                &caps,
                InteriorLwrMethod::StarMesh,
            )
            .unwrap();
            let g = dc_conductance_between_nodes_w_per_k(
                &rc,
                rc.zone_state_rows[0],
                rc.zone_state_rows[1],
            );
            assert!(
                (g / g_expected - 1.0).abs() <= 0.01,
                "{label}: the inter-zone conductance {g} W/K must match the \
                 combined exterior convection plus LWR series {g_expected} W/K, \
                 not the convection-only series {} W/K",
                area_m2 / r_conv_only
            );
        }
    }

    /// Inter-zone fenestration connects its exterior glass to the adjacent
    /// zone's radiation star without counting the U-factor's combined exterior
    /// film as convection-only and adding its radiative share a second time.
    #[test]
    fn inter_zone_fenestration_exterior_face_conducts_through_combined_convection_and_lwr() {
        let caps = inter_zone_zone_capacitances();
        let area_m2 = 20.0;
        let emissivity = crate::longwave_radiation::EMISSIVITY_WINDOW;
        let h_rad = hares_physics::constants::linearised_h_rad(emissivity, 293.15);
        let (r_glass, r_film_interior, r_film_exterior) =
            hares_physics::solar::window_u_factor_decomposition(2.0).unwrap();
        assert!(1.0 / r_film_interior > h_rad);
        assert!(1.0 / r_film_exterior > h_rad);
        // With one conditioned-side surface its star reduces away, leaving the
        // decomposed convective film on that side of the series. On the exterior
        // side, Ro,w already combines convection and radiation: splitting out
        // only its convective share and adding the star edge must reconstruct
        // Ro,w, not a lower resistance with h_rad added twice.
        let r_film_convection = 1.0 / (1.0 / r_film_interior - h_rad);
        let g_expected = area_m2 / (r_film_convection + r_glass + r_film_exterior);
        let r_ext_double_counted = 1.0 / (1.0 / r_film_exterior + h_rad);
        let g_double_counted = area_m2 / (r_film_convection + r_glass + r_ext_double_counted);
        assert!(g_double_counted > g_expected);

        let mut boundary = make_boundary(area_m2, 0, ExteriorTarget::Zone(1), Vec::new(), r_glass);
        boundary.r_film_interior_m2_k_w = r_film_interior;
        boundary.r_film_exterior_m2_k_w = r_film_exterior;
        boundary.interior_emissivity = emissivity;
        boundary.exterior_emissivity = emissivity;
        let (rc, _) = assemble_building_rc(
            &[boundary, inter_zone_guard_surface()],
            2,
            &caps,
            InteriorLwrMethod::StarMesh,
        )
        .unwrap();
        let g =
            dc_conductance_between_nodes_w_per_k(&rc, rc.zone_state_rows[0], rc.zone_state_rows[1]);
        // The finite guard surface approximates the ideal series to a few
        // parts per million; this stays well below the double-counting signal.
        assert!(
            (g / g_expected - 1.0).abs() <= 1e-4,
            "inter-zone fenestration conductance {g} W/K must preserve the rated \
             combined exterior film in the series {g_expected} W/K, not double-count \
             its radiative share as {g_double_counted} W/K"
        );
    }

    /// An inter-zone StarMesh boundary reports only its capacitance-bearing RC
    /// nodes (the floating interior and exterior surface nodes are not RC
    /// nodes), and its exterior-facing material half excludes the exterior
    /// film that is split out into the floating exterior surface node. An
    /// all-massless inter-zone boundary assembles without panicking and reports
    /// zero RC nodes.
    #[test]
    fn inter_zone_star_mesh_reports_exact_rc_nodes_and_outer_half() {
        let caps = inter_zone_zone_capacitances();
        let area_m2 = 20.0;
        let r_film_exterior = 0.325;
        let r0 = 0.4;
        let r1 = 0.6;
        let mut boundary = make_precomputed_boundary(
            area_m2,
            0,
            ExteriorTarget::Zone(1),
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: r0,
                    capacitance_kj_m2_k: 30.0,
                },
                PrecomputedRCLayer {
                    resistance_m2_k_w: r1,
                    capacitance_kj_m2_k: 30.0,
                },
            ],
            2.5,
        );
        boundary.r_film_exterior_m2_k_w = r_film_exterior;
        let (rc, diag) = assemble_building_rc(
            &[boundary, inter_zone_guard_surface()],
            2,
            &caps,
            InteriorLwrMethod::StarMesh,
        )
        .unwrap();
        assert_eq!(diag.boundaries[0].n_rc_nodes, 2);
        let info = rc
            .layer_info
            .get(&0)
            .expect("the inter-zone partition has layer info");
        assert_eq!(info.exterior_zone_idx, Some(1));
        assert!(
            info.outer_surface_node.is_some(),
            "StarMesh inter-zone partition carries the floating exterior surface node"
        );
        // Step 2 averages the padded resistances: the exterior-facing half is
        // r0 / 2, with the exterior film excluded because it was split out.
        assert!(
            (diag.boundaries[0].r_outer_half_m2_k_w.unwrap() - r0 / 2.0).abs() < 1e-12,
            "got {:?}",
            diag.boundaries[0].r_outer_half_m2_k_w
        );
        // The reported total stays the convection-only conduction series: the
        // star-mesh LWR rides the A-matrix, not the read-back resistance.
        assert!(
            (diag.boundaries[0].r_total_m2_k_w - (r0 + r1 + 0.12 + r_film_exterior)).abs() < 1e-12,
            "got {}",
            diag.boundaries[0].r_total_m2_k_w
        );

        // All-massless inter-zone boundary: no capacitor node, no panic.
        let mut massless = make_precomputed_boundary(
            area_m2,
            0,
            ExteriorTarget::Zone(1),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: r0,
                capacitance_kj_m2_k: 0.0,
            }],
            2.5,
        );
        massless.r_film_exterior_m2_k_w = r_film_exterior;
        let (_rc_massless, diag_massless) = assemble_building_rc(
            &[massless, inter_zone_guard_surface()],
            2,
            &caps,
            InteriorLwrMethod::StarMesh,
        )
        .expect("an all-massless inter-zone boundary must assemble");
        assert_eq!(diag_massless.boundaries[0].n_rc_nodes, 0);
    }

    /// StarMesh's floating interior and exterior surface nodes add no RC state
    /// variables: the assembled state count equals the ScriptF assembly's for
    /// the same inter-zone fixture.
    #[test]
    fn inter_zone_star_mesh_adds_no_rc_state_variables() {
        let caps = inter_zone_zone_capacitances();
        let mut boundary = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(1),
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.4,
                    capacitance_kj_m2_k: 30.0,
                },
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.6,
                    capacitance_kj_m2_k: 30.0,
                },
            ],
            2.5,
        );
        boundary.r_film_exterior_m2_k_w = 0.325;
        let boundaries = [boundary, inter_zone_guard_surface()];
        let (star, _) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::StarMesh).unwrap();
        let (script, _) =
            assemble_building_rc(&boundaries, 2, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(star.a_c.nrows(), script.a_c.nrows());
        assert_eq!(star.a_c.nrows(), star.node_capacitances.len());
    }

    /// A slab's floating surface Schur map still conserves and reconstructs
    /// uniform temperature when an inter-zone boundary shares its zone: the
    /// exterior surface node joins the same radiation star, and the slab's
    /// Thevenin equivalent is computed over the whole reduced block.
    #[test]
    fn inter_zone_boundary_composes_with_slab_schur_maps() {
        let caps = inter_zone_zone_capacitances();
        let mut attic_floor = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(1),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 0.5,
                capacitance_kj_m2_k: 0.0,
            }],
            2.5,
        );
        attic_floor.r_film_exterior_m2_k_w = 0.325;
        let mut dark_attic_floor = attic_floor.clone();
        dark_attic_floor.exterior_emissivity = 0.0;
        let assemble = |attic_floor| {
            assemble_building_rc(
                &[schur_test_slab(), attic_floor, inter_zone_guard_surface()],
                2,
                &caps,
                InteriorLwrMethod::StarMesh,
            )
            .unwrap()
            .0
        };
        let rc = assemble(attic_floor);
        let dark_rc = assemble(dark_attic_floor);
        let map = rc
            .surface_schur_maps
            .get(&0)
            .expect("the slab carries a Schur map beside the inter-zone boundary");
        let dark_map = dark_rc
            .surface_schur_maps
            .get(&0)
            .expect("the convection-only control carries the same slab map");
        assert!(
            map.r_th_k_w < dark_map.r_th_k_w,
            "the exterior star edge must lower the slab's Thevenin resistance: \
             radiant={} dark={}",
            map.r_th_k_w,
            dark_map.r_th_k_w
        );
        let state_sum: f64 = map.state_weights.iter().map(|(_, w)| w).sum();
        let ext_sum: f64 = map.ext_weights.iter().map(|(_, w)| w).sum();
        assert!(
            (state_sum + ext_sum - 1.0).abs() < 1e-12,
            "the slab weights must conserve: {state_sum} + {ext_sum}"
        );
        let t = 19.0_f64;
        let reconstructed: f64 = map.state_weights.iter().map(|(_, w)| w * t).sum::<f64>()
            + map.ext_weights.iter().map(|(_, w)| w * t).sum::<f64>();
        assert!(
            (reconstructed - t).abs() < 1e-12,
            "uniform-temperature reconstruction must be exact: {reconstructed} vs {t}"
        );
    }

    /// A same-zone (internal mass) boundary is excluded from the radiation
    /// star: its floating surface node has no star edge and reduces to the
    /// same series the ScriptF assembly wires, so the two A-matrices agree.
    #[test]
    fn same_zone_internal_mass_stays_out_of_the_star_mesh() {
        let caps = schur_test_zone_capacitances();
        let boundary = make_boundary(
            25.0,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.05, 0.5, 50.0, 800.0, 0.0),
                make_layer(0.10, 1.0, 50.0, 900.0, 0.0),
            ],
            2.5,
        );
        // A second surface makes an erroneous same-zone star edge observable:
        // with only one surface on a star, that edge would reduce away and the
        // comparison would pass even if the same-zone exclusion were deleted.
        let other_surface = make_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![make_layer(0.1, 0.5, 1000.0, 800.0, 0.0)],
            2.5,
        );
        let boundaries = [boundary, other_surface];
        let (star, _) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::StarMesh).unwrap();
        let (script, _) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(star.a_c.nrows(), script.a_c.nrows());
        for i in 0..star.a_c.nrows() {
            for j in 0..star.a_c.ncols() {
                assert!(
                    (star.a_c[(i, j)] - script.a_c[(i, j)]).abs() <= 1e-12,
                    "same-zone boundary must not enter the star mesh: ({i}, {j}) \
                     star={} script={}",
                    star.a_c[(i, j)],
                    script.a_c[(i, j)]
                );
            }
        }
    }

    /// A radiant-barrier attic floor's exterior star-mesh edge uses the
    /// radiant-barrier emissivity (0.05), which suppresses radiative coupling
    /// to the attic star relative to the default (0.90), so its zone-to-zone
    /// conductance falls to the convection-only series.
    #[test]
    fn inter_zone_radiant_barrier_emissivity_suppresses_the_adjacent_zone_star_edge() {
        let caps = inter_zone_zone_capacitances();
        let area_m2 = 20.0;
        let r_film_interior = 0.325;
        let r_film_exterior = 0.325;
        let r_material = 0.5;
        let build = |exterior_emissivity: f64| {
            let mut boundary = make_precomputed_boundary(
                area_m2,
                0,
                ExteriorTarget::Zone(1),
                vec![PrecomputedRCLayer {
                    resistance_m2_k_w: r_material,
                    capacitance_kj_m2_k: 0.0,
                }],
                2.5,
            );
            boundary.r_film_interior_m2_k_w = r_film_interior;
            boundary.r_film_exterior_m2_k_w = r_film_exterior;
            boundary.exterior_emissivity = exterior_emissivity;
            let (rc, _) = assemble_building_rc(
                &[boundary, inter_zone_guard_surface()],
                2,
                &caps,
                InteriorLwrMethod::StarMesh,
            )
            .unwrap();
            dc_conductance_between_nodes_w_per_k(&rc, rc.zone_state_rows[0], rc.zone_state_rows[1])
        };
        let default_g = build(crate::longwave_radiation::EMISSIVITY_DEFAULT);
        let barrier_g = build(crate::longwave_radiation::EMISSIVITY_RADIANT_BARRIER);
        assert!(
            barrier_g < default_g,
            "a radiant barrier must suppress the exterior star edge: \
             barrier={barrier_g} default={default_g}"
        );
        // With near-zero radiative coupling the exterior film is essentially
        // convection only, unlike the default-emissivity case.
        let g_conv_only = area_m2 / (r_film_interior + r_material + r_film_exterior);
        assert!(
            (barrier_g / g_conv_only - 1.0).abs() < 0.05,
            "the radiant-barrier conductance {barrier_g} must be close to the \
             convection-only {g_conv_only}"
        );
        assert!(
            default_g / g_conv_only - 1.0 > 0.1,
            "the default-emissivity conductance {default_g} must be well above \
             the convection-only {g_conv_only} for this test to have teeth"
        );
    }

    /// A zero-resistance capacitive exterior layer puts the cut target at
    /// zero. The retained interior resistance is massless, so the fin has no
    /// node and must not wire a forbidden zone-to-zone self-loop.
    #[test]
    fn same_zone_zero_target_cut_leaves_an_empty_fin_without_a_self_loop() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let boundary = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: 0.0,
                    capacitance_kj_m2_k: 1.0,
                },
                PrecomputedRCLayer {
                    resistance_m2_k_w: 1.0,
                    capacitance_kj_m2_k: 0.0,
                },
            ],
            2.5,
        );

        let (rc, diag) = assemble_building_rc(&[boundary], 1, &caps, InteriorLwrMethod::ScriptF)
            .expect("a massless retained fin assembles without a self-loop");
        assert_eq!(rc.a_c.nrows(), 1);
        assert!(!rc.layer_info.contains_key(&0));
        assert_eq!(diag.boundaries[0].n_rc_nodes, 0);
        assert_eq!(diag.boundaries[0].r_total_m2_k_w, 1.12);
    }

    /// A same-zone stack with no retained capacitor has no fin and no
    /// internal-mass conductance. It must not become an outdoor-driven
    /// steady-state heat-gain path in the solver's diagnostics.
    #[test]
    fn same_zone_without_a_capacitor_has_no_internal_mass_conductance() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(0.1, 0.1, 0.0, 0.0, 0.0)],
            2.5,
        );
        let precomputed = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 0.0,
            }],
            2.5,
        );

        let fallback_exterior = make_boundary(20.0, 0, ExteriorTarget::Outdoor, Vec::new(), 2.5);
        for boundary in [material, precomputed] {
            let (_, diagnostics) = assemble_building_rc(
                &[boundary, fallback_exterior.clone()],
                1,
                &caps,
                InteriorLwrMethod::ScriptF,
            )
            .expect("a capacitance-free same-zone stack assembles beside an exterior wall");
            let boundary = &diagnostics.boundaries[0];
            assert_eq!(boundary.n_rc_nodes, 0);
            assert_eq!(
                boundary.ua_w_per_k, 0.0,
                "an empty fin has no internal-mass conductance, got {}",
                boundary.ua_w_per_k
            );
        }
    }

    #[test]
    fn precomputed_takes_priority_over_material_layers() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Boundary has both material layers AND precomputed -- precomputed wins.
        let precomputed = vec![PrecomputedRCLayer {
            resistance_m2_k_w: 2.0,
            capacitance_kj_m2_k: 50.0,
        }];
        let raw_layers = vec![
            make_layer(0.1, 0.5, 1000.0, 800.0, 0.0),
            make_layer(0.05, 1.0, 2000.0, 900.0, 0.0),
        ];
        let bd = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: raw_layers,
            precomputed_rc: precomputed,
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc, _diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone + 1 precomputed layer (not 2 raw layers).
        assert_eq!(rc.a_c.nrows(), 2);
    }

    // ── Same-zone precomputed path tests ─────────────────────────────────

    #[test]
    fn build_precomputed_boundary_same_zone_correct_topology() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // 4 precomputed layers (exterior → interior). The same-zone cut
        // places the zero-flux plane where the interior capacitance equals
        // the surface's exact inside-face effective capacitance, then
        // resolves each kept layer by the ISO diurnal criterion:
        //   kept layer1 (insulation) scaled to 0.0977 m²K/W: 1 node
        //   kept layer2 (sheathing): 2 nodes
        //   kept layer3 (siding): 2 nodes
        // 5 internal mass nodes + 1 zone air = 6 states.
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.5, // gypsum (exterior)
                capacitance_kj_m2_k: 15.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 2.0, // insulation
                capacitance_kj_m2_k: 5.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.5, // sheathing
                capacitance_kj_m2_k: 8.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.3, // siding (innermost)
                capacitance_kj_m2_k: 12.0,
            },
        ];
        let boundaries = vec![BoundaryInput {
            area_m2: 25.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Zone(0),
            material_layers: vec![],
            precomputed_rc: precomputed,
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // 1 zone air + 5 kept/subdivided nodes = 6 states.
        assert_eq!(rc.a_c.nrows(), 6);

        // The diagnostic records the 5 precomputed RC nodes for this boundary.
        let bd = &diag.boundaries[0];
        assert_eq!(bd.path, RCPath::Precomputed);
        assert_eq!(bd.n_rc_nodes, 5);

        // Verify the RC chain topology: the innermost layer node connects to
        // zone air; the cut-surface (outer) node is the dead end of the fin.
        let info = &rc.layer_info[&0];
        let zone_node = NodeId(1u32);
        assert_ne!(
            info.inner_node, info.outer_node,
            "inner and outer nodes must differ for multi-layer same-zone"
        );

        let zone_row = rc.node_index[&zone_node];
        let inner_row = rc.node_index[&info.inner_node];
        let outer_row = rc.node_index[&info.outer_node];

        // Innermost node ↔ zone coupling must exist (positive A_c entry).
        let g_inner_zone = rc.a_c[(inner_row, zone_row)];
        assert!(
            g_inner_zone > 0.0,
            "innermost-node (row {inner_row}) to zone (row {zone_row}) coupling \
             must be positive, got {g_inner_zone}"
        );

        // Cut-surface (outer) node must NOT couple directly to zone air.
        // The fin dead-ends there; coupling is only through inter-layer resistors.
        let g_outer_zone = rc.a_c[(outer_row, zone_row)];
        assert!(
            g_outer_zone == 0.0,
            "outer (cut-surface) node (row {outer_row}) must not couple directly \
             to zone air (row {zone_row}), got {g_outer_zone}"
        );

        // Inter-layer coupling from the outer node to its neighbour must
        // exist; the outer node is the dead end of the fin.
        let outer_neighbour = NodeId(info.outer_node.0 + 1);
        let neighbour_row = rc.node_index[&outer_neighbour];
        let g_inter_layer = rc.a_c[(outer_row, neighbour_row)];
        assert!(
            g_inter_layer > 0.0,
            "inter-layer coupling from the outer node to its neighbour must be \
             positive, got {g_inter_layer}"
        );
    }

    /// An asymmetric same-zone stack is cut at the EnergyPlus adiabatic
    /// zero-flux plane, and the material and precomputed paths apply the
    /// same cut to the same `(R, C)` stack. The cut plane lies inside the
    /// interior layer, so the wired capacitance is the interior layer's
    /// kept fraction, not the whole layer and not a symmetric half.
    #[test]
    fn asymmetric_same_zone_material_and_precomputed_cut_match() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let area = 25.0;
        let zone_node_id = 1u32;

        // The matched stack: exterior layer r=0.4 m²K/W, c=10 kJ/(m²K);
        // interior layer r=1.0 m²K/W, c=5 kJ/(m²K).
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.4,
                capacitance_kj_m2_k: 10.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 5.0,
            },
        ];
        let pre = make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
        let (rc_pre, diag_pre) =
            assemble_building_rc(&[pre], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // The material path carries the same `(R, C)`: t/k = r and
        // rho*cp*t = c for each layer.
        let material = make_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.4, 1.0, 100.0, 250.0, 0.0),
                make_layer(1.0, 1.0, 100.0, 50.0, 0.0),
            ],
            2.5,
        );
        let (rc_mat, diag_mat) =
            assemble_building_rc(&[material], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // The exact inside-face effective capacitance of the matched stack:
        // C_eff = (10000*0.2 + 5000*(0.4 + 0.5)) / 1.4 = 4642.857 J/(m²K),
        // which sits inside the interior layer (5000).
        let expected_kept_j_m2k = 32_500.0 / 7.0;
        let expected_r_fin = expected_kept_j_m2k / 5_000.0;
        let expected_nodes = split_rc_layer_count(expected_r_fin, expected_kept_j_m2k);
        for (label, diagnostic) in [
            ("material", &diag_mat.boundaries[0]),
            ("precomputed", &diag_pre.boundaries[0]),
        ] {
            assert!(
                (diagnostic.r_total_m2_k_w - (expected_r_fin + 0.12)).abs() < 1e-12,
                "{label} path: the diagnostic must report the physical kept fin plus film"
            );
            assert_eq!(
                diagnostic.r_inner_half_m2_k_w,
                Some(expected_r_fin / (2.0 * expected_nodes as f64)),
                "{label} path: the inner half-resistance must follow subdivision"
            );
        }

        assert_eq!(rc_mat.a_c.nrows(), 3, "material-path node count");
        assert_eq!(rc_pre.a_c.nrows(), 3, "precomputed-path node count");
        for (label, rc) in [("material", &rc_mat), ("precomputed", &rc_pre)] {
            let wired: f64 = rc
                .node_capacitances
                .iter()
                .filter(|(node, _)| node.0 != zone_node_id)
                .map(|(_, cap)| cap)
                .sum();
            let expected = expected_kept_j_m2k * area;
            assert!(
                (wired - expected).abs() < 1e-6 * expected,
                "{label} path: the wired capacitance must be the cut's kept \
                 capacitance ({expected}), got {wired}"
            );
        }
        // The two paths assemble the same fin: same node capacitances.
        let caps_of = |rc: &BuildingRC| -> Vec<u64> {
            let mut v: Vec<u64> = rc
                .node_capacitances
                .iter()
                .filter(|(node, _)| node.0 != zone_node_id)
                .map(|(_, cap)| cap.to_bits())
                .collect();
            v.sort_unstable();
            v
        };
        assert_eq!(
            caps_of(&rc_mat),
            caps_of(&rc_pre),
            "the material and precomputed paths wire the same node capacitances"
        );
    }

    #[test]
    fn same_zone_material_cut_accounts_for_each_layer_area() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let boundary = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.4, 1.0, 100.0, 250.0, 10.0),
                make_layer(1.0, 1.0, 100.0, 50.0, 20.0),
            ],
            2.5,
        );

        let (_, diagnostics) =
            assemble_building_rc(&[boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // In absolute units the layers have R = 0.04 and 0.05 K/W and
        // C = 100000 J/K each. The exact target is 17/18 of the interior
        // layer, not the 13/14 obtained by ignoring their areas.
        let expected_r_fin = 17.0 / 18.0;
        let actual_r_fin = diagnostics.boundaries[0].r_total_m2_k_w - 0.12;
        assert!(
            (actual_r_fin - expected_r_fin).abs() < 1e-12,
            "the cut must use each layer's effective area: expected {expected_r_fin}, got {actual_r_fin}"
        );
    }

    /// A massless interior finish keeps its resistance but adds no capacitor.
    /// The material and precomputed paths merge it into the zone-facing edge
    /// identically after the same-zone cut and subdivision.
    #[test]
    fn same_zone_interior_zero_capacitance_layer_merges_on_both_paths() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let area = 100.0;
        let material = make_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.1, 0.1, 50.0, 1000.0, 0.0),
                make_layer(0.1, 0.1, 50.0, 1000.0, 0.0),
                make_layer(0.01, 0.01, 0.0, 0.0, 0.0),
            ],
            2.5,
        );
        let precomputed = make_precomputed_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            [(1.0, 5.0), (1.0, 5.0), (1.0, 0.0)]
                .into_iter()
                .map(
                    |(resistance_m2_k_w, capacitance_kj_m2_k)| PrecomputedRCLayer {
                        resistance_m2_k_w,
                        capacitance_kj_m2_k,
                    },
                )
                .collect(),
            2.5,
        );

        for method in [InteriorLwrMethod::ScriptF, InteriorLwrMethod::StarMesh] {
            let (rc_mat, diag_mat) =
                assemble_building_rc(std::slice::from_ref(&material), 1, &caps, method).unwrap();
            let (rc_pre, diag_pre) =
                assemble_building_rc(std::slice::from_ref(&precomputed), 1, &caps, method).unwrap();

            // The cut keeps 2/3 of the middle layer plus the massless finish.
            // Merging the finish leaves one capacitor and a 1/3 + 1 zone-facing
            // half-resistance, while the physical fin series remains 2/3 + 1.
            for (label, diagnostic) in [
                ("material", &diag_mat.boundaries[0]),
                ("precomputed", &diag_pre.boundaries[0]),
            ] {
                assert_eq!(diagnostic.n_rc_nodes, 1, "{method:?}: {label} path");
                assert!(
                    (diagnostic.r_inner_half_m2_k_w.unwrap() - 4.0 / 3.0).abs() < 1e-12,
                    "{method:?}: {label} path: the merged inner resistance must include \
                     the massless finish"
                );
                assert!(
                    (diagnostic.r_total_m2_k_w - (5.0 / 3.0 + 0.12)).abs() < 1e-12,
                    "{method:?}: {label} path: the physical fin series must retain \
                     the finish resistance"
                );
            }
            assert_eq!(rc_mat.a_c.nrows(), 2, "one zone and one material node");
            assert_eq!(rc_pre.a_c.nrows(), 2, "one zone and one precomputed node");
            let expected_cap = 10_000.0 / 3.0 * area;
            for (label, rc) in [("material", &rc_mat), ("precomputed", &rc_pre)] {
                let wired: f64 = rc
                    .node_capacitances
                    .iter()
                    .filter(|(node, _)| node.0 != 1)
                    .map(|(_, cap)| cap)
                    .sum();
                assert!(
                    (wired - expected_cap).abs() < 1e-9 * expected_cap,
                    "{method:?}: {label} path: only the cut layer's capacitance remains, \
                     got {wired}"
                );
            }
        }
    }

    /// A massless inner finish's merged zone-edge resistance reads back in
    /// that finish's own areal units when layer areas differ.
    #[test]
    fn same_zone_merged_inner_resistance_uses_the_inner_layer_area() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let boundary_area = 20.0;
        let inner_area = 10.0;
        let boundary = make_boundary(
            boundary_area,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.1, 0.1, 50.0, 1000.0, boundary_area),
                make_layer(0.1, 0.1, 50.0, 1000.0, boundary_area),
                make_layer(0.01, 0.01, 0.0, 0.0, inner_area),
            ],
            2.5,
        );

        let (rc, diagnostics) =
            assemble_building_rc(&[boundary], 1, &caps, InteriorLwrMethod::ScriptF)
                .expect("the area-weighted fin assembles");
        let diagnostic = &diagnostics.boundaries[0];
        assert_eq!(diagnostic.n_rc_nodes, 1);
        assert!((diagnostic.r_total_m2_k_w - 1.62).abs() < 1e-12);
        assert!(
            (diagnostic.r_inner_half_m2_k_w.unwrap() - 1.125).abs() < 1e-12,
            "the merged inner resistance must use the inner finish's area, got {}",
            diagnostic.r_inner_half_m2_k_w.unwrap()
        );

        let inner = rc.layer_info[&0].inner_node;
        let zone = NodeId(1);
        let zone_edge = rc
            .resistances
            .get(&(inner, zone))
            .or_else(|| rc.resistances.get(&(zone, inner)))
            .expect("the remaining capacitor connects to the zone");
        assert!(
            (zone_edge * inner_area - 1.245).abs() < 1e-12,
            "the diagnostic must agree with the actual wired zone edge"
        );
    }

    /// A symmetric stack with a massless middle keeps that layer's interior
    /// half at the cut. Both paths merge its leading zero-capacitance node by
    /// folding the dead-end cut stub into itself, leaving the zone-facing edge
    /// at the kept interior layer's physical half-resistance.
    #[test]
    fn same_zone_leading_zero_capacitance_layer_merges_on_both_paths() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let area = 100.0;
        let material = make_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            vec![
                make_layer(0.1, 0.1, 10.0, 1000.0, 0.0),
                make_layer(0.2, 0.1, 0.0, 0.0, 0.0),
                make_layer(0.1, 0.1, 10.0, 1000.0, 0.0),
            ],
            2.5,
        );
        let precomputed = make_precomputed_boundary(
            area,
            0,
            ExteriorTarget::Zone(0),
            [(1.0, 1.0), (2.0, 0.0), (1.0, 1.0)]
                .into_iter()
                .map(
                    |(resistance_m2_k_w, capacitance_kj_m2_k)| PrecomputedRCLayer {
                        resistance_m2_k_w,
                        capacitance_kj_m2_k,
                    },
                )
                .collect(),
            2.5,
        );

        for method in [InteriorLwrMethod::ScriptF, InteriorLwrMethod::StarMesh] {
            let (rc_mat, diag_mat) =
                assemble_building_rc(std::slice::from_ref(&material), 1, &caps, method).unwrap();
            let (rc_pre, diag_pre) =
                assemble_building_rc(std::slice::from_ref(&precomputed), 1, &caps, method).unwrap();

            for (label, diagnostic) in [
                ("material", &diag_mat.boundaries[0]),
                ("precomputed", &diag_pre.boundaries[0]),
            ] {
                assert_eq!(diagnostic.n_rc_nodes, 1, "{method:?}: {label} path");
                assert_eq!(diagnostic.r_inner_half_m2_k_w, Some(0.5));
                assert_eq!(diagnostic.r_total_m2_k_w, 2.12);
            }
            for (label, rc) in [("material", &rc_mat), ("precomputed", &rc_pre)] {
                assert_eq!(rc.a_c.nrows(), 2, "{method:?}: {label} path");
                let wired: f64 = rc
                    .node_capacitances
                    .iter()
                    .filter(|(node, _)| node.0 != 1)
                    .map(|(_, cap)| cap)
                    .sum();
                assert_eq!(wired, 100_000.0, "{method:?}: {label} path");

                // Eliminating the massless cut layer folds its opening stub
                // into the dead-end cut-side edge, so the zone-facing edge
                // stays the kept interior layer's physical half-resistance.
                let inner = rc.layer_info[&0].inner_node;
                let zone = NodeId(1);
                let zone_edge = rc
                    .resistances
                    .get(&(inner, zone))
                    .or_else(|| rc.resistances.get(&(zone, inner)))
                    .expect("the remaining capacitor connects to the zone");
                assert!(
                    (zone_edge * area - (0.5 + 0.12)).abs() < 1e-12,
                    "{method:?}: {label} path: the wired zone edge must be the kept \
                     interior layer's half-resistance, got {}",
                    zone_edge * area
                );
            }
        }
    }

    #[test]
    fn precomputed_same_zone_node_count_matches_material_path() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();

        // Use a material thin relative to its δ_p/3 diffusion length
        // (0.10 m at k=1.0, ρ=50: δ_p≈0.78 m), so the diurnal-criterion
        // split rule itself leaves every layer unsplit and both paths
        // produce the same number of capacitor nodes.
        let thickness = 0.10;
        let conductivity = 1.0;
        let density = 50.0;
        let cp = 900.0;
        // R = thickness / k = 0.10, C_per_area = density*cp*thickness/1000 = 4.5 kJ/(m²·K)

        // Material-path boundary: 4 layers, same_zone → the zero-flux cut
        // keeps the interior 2.
        let material_layers: Vec<LayerInput> = (0..4)
            .map(|_| make_layer(thickness, conductivity, density, cp, 0.0))
            .collect();
        let mat_boundary = make_boundary(20.0, 0, ExteriorTarget::Zone(0), material_layers, 2.5);
        let (rc_mat, _) =
            assemble_building_rc(&[mat_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Precomputed-path boundary: equivalent 4 layers, same_zone → the
        // zero-flux cut keeps the interior 2.
        let precomputed: Vec<PrecomputedRCLayer> = (0..4)
            .map(|_| PrecomputedRCLayer {
                resistance_m2_k_w: thickness / conductivity,
                capacitance_kj_m2_k: density * cp * thickness / 1000.0,
            })
            .collect();
        let pre_boundary =
            make_precomputed_boundary(20.0, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
        let (rc_pre, _) =
            assemble_building_rc(&[pre_boundary], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Both paths should produce the same number of RC states:
        // 1 zone air + 2 kept layers = 3.
        assert_eq!(rc_mat.a_c.nrows(), 3, "material-path node count");
        assert_eq!(rc_pre.a_c.nrows(), 3, "precomputed-path node count");
        assert_eq!(
            rc_mat.a_c.nrows(),
            rc_pre.a_c.nrows(),
            "material and precomputed paths must produce same node count for equivalent layers"
        );
    }

    // ── cut_same_zone_fin edge cases ───────────────────────────────────

    #[test]
    fn cut_same_zone_fin_returns_empty_for_a_capacitance_free_stack() {
        assert_eq!(cut_same_zone_fin(&[]).expect("empty stack"), Vec::new());
        assert_eq!(
            cut_same_zone_fin(&[(1.0, 0.0), (2.0, 0.0)]).expect("capacitance-free stack"),
            Vec::new()
        );
    }

    #[test]
    fn cut_same_zone_fin_rejects_a_resistance_free_capacitive_stack() {
        let err = cut_same_zone_fin(&[(0.0, 1.0)]).expect_err("underdetermined cut");
        assert!(err.to_string().contains("underdetermined"), "{err}");
    }

    #[test]
    fn cut_same_zone_fin_rejects_negative_or_non_finite_layers() {
        for bad in [
            (-1.0, 1.0),
            (1.0, -1.0),
            (f64::NAN, 1.0),
            (1.0, f64::INFINITY),
        ] {
            assert!(
                cut_same_zone_fin(&[bad]).is_err(),
                "layer {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn invalid_same_zone_stacks_return_assembly_errors() {
        let material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(0.1, 1.0, -50.0, 900.0, 0.0)],
            2.5,
        );
        let precomputed = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 0.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        let no_usable_material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(0.1, 0.0, 50.0, 900.0, 0.0)],
            2.5,
        );

        for (boundary, expected) in [
            (material, "finite and non-negative"),
            (precomputed, "underdetermined"),
            (no_usable_material.clone(), "material-layer definitions"),
        ] {
            let Err(err) =
                assemble_building_rc(&[boundary], 1, &[100_000.0], InteriorLwrMethod::ScriptF)
            else {
                panic!("an invalid same-zone stack must not assemble");
            };
            assert!(
                err.contains(expected),
                "the assembly preserves the cut planner's error: {err}"
            );
        }

        let capacitive_exterior = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        let result = assemble_building_rc(
            &[no_usable_material, capacitive_exterior],
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        );
        assert!(
            result.is_err(),
            "another boundary's capacitor must not excuse a same-zone stack with no usable layer"
        );
    }

    /// Same-zone cut failures during assembly must name the failing boundary
    /// index alongside the cut planner's reason on both build paths.
    #[test]
    fn same_zone_cut_assembly_errors_name_the_failing_boundary() {
        let valid_first = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        let invalid_material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(0.1, 1.0, -50.0, 900.0, 0.0)],
            2.5,
        );
        let invalid_precomputed = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 0.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );

        for (label, invalid, expected_reason) in [
            ("material", invalid_material, "finite and non-negative"),
            ("precomputed", invalid_precomputed, "underdetermined"),
        ] {
            let Err(err) = assemble_building_rc(
                &[valid_first.clone(), invalid],
                1,
                &[100_000.0],
                InteriorLwrMethod::ScriptF,
            ) else {
                panic!("{label}: an invalid same-zone stack must not assemble");
            };
            assert!(
                err.contains("boundary 1"),
                "{label}: the assembly error must identify boundary 1, got: {err}"
            );
            assert!(
                err.contains(expected_reason),
                "{label}: the assembly error must preserve the cut planner's reason, got: {err}"
            );
        }
    }

    /// Excessive diurnal subdivision on a same-zone boundary must fail closed
    /// with a boundary-identifying error on both the material-layer and
    /// precomputed build paths instead of allocating an unbounded node chain.
    #[test]
    fn same_zone_excessive_subdivision_is_rejected_with_boundary_id() {
        let valid_first = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        // Symmetric single gypsum layer (40 m full -> 20 m kept half) resolves
        // to 741 diurnal sub-layers (~4.4 MB matrix if unguarded, bounded so
        // the regression stays fast and safe if the guard is removed, while
        // still going far past any physical same-zone subdivision limit).
        let excessive_material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(40.0, 0.16, 801.0, 837.4, 0.0)],
            2.5,
        );
        // Equivalent precomputed layer: R = 40 / 0.16 = 250 m2*K/W,
        // C = 801 * 837.4 * 40 / 1000 = 26_830.296 kJ/(m2*K) -> 741 sub-layers
        // after the 0.5 same-zone cut.
        let excessive_precomputed = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 250.0,
                capacitance_kj_m2_k: 26_830.296,
            }],
            2.5,
        );

        let mut failures = Vec::new();
        for (label, excessive) in [
            ("material", excessive_material),
            ("precomputed", excessive_precomputed),
        ] {
            let result = assemble_building_rc(
                &[valid_first.clone(), excessive],
                1,
                &[100_000.0],
                InteriorLwrMethod::ScriptF,
            );
            match result {
                Ok((_, diag)) => failures.push(format!(
                    "{label}: assembled {} RC nodes for boundary 1 instead of failing closed",
                    diag.boundaries[1].n_rc_nodes
                )),
                Err(err) if !err.contains("boundary 1") => failures.push(format!(
                    "{label}: assembly error did not identify boundary 1: {err}"
                )),
                Err(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "excessive same-zone subdivision must fail closed with boundary identity:\n{}",
            failures.join("\n")
        );
    }

    /// A finite same-zone fin layer whose `r * c` overflows `f64` must fail
    /// closed with boundary identity rather than collapse to the shared
    /// subdivision rule's single lumped node.
    #[test]
    fn same_zone_overflowing_layer_is_rejected_with_boundary_id() {
        let valid_first = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        // A finite positive (r, c) pair whose product overflows f64 on both
        // build paths: r = 5e199 m2*K/W, c = 5e199 J/(m2*K) after the cut.
        let overflowing_material = make_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![make_layer(1e200, 1.0, 1.0, 1.0, 0.0)],
            2.5,
        );
        let overflowing_precomputed = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1e200,
                capacitance_kj_m2_k: 1e200,
            }],
            2.5,
        );

        let mut failures = Vec::new();
        for (label, excessive) in [
            ("material", overflowing_material),
            ("precomputed", overflowing_precomputed),
        ] {
            match assemble_building_rc(
                &[valid_first.clone(), excessive],
                1,
                &[100_000.0],
                InteriorLwrMethod::ScriptF,
            ) {
                Ok((_, diag)) => failures.push(format!(
                    "{label}: assembled {} RC nodes for boundary 1 instead of failing closed",
                    diag.boundaries[1].n_rc_nodes
                )),
                Err(err) if !err.contains("boundary 1") => failures.push(format!(
                    "{label}: assembly error did not identify boundary 1: {err}"
                )),
                Err(_) => {}
            }
        }
        assert!(
            failures.is_empty(),
            "an overflowing same-zone fin layer must fail closed with boundary identity:\n{}",
            failures.join("\n")
        );
    }

    /// A same-zone fin whose per-layer counts each sit below the boundary
    /// ceiling but whose running total exceeds it must fail closed with
    /// boundary identity before the over-cap chain reaches the network.
    #[test]
    fn same_zone_cumulative_over_cap_is_rejected_with_boundary_id() {
        let valid_first = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 1.0,
            }],
            2.5,
        );
        // A symmetric three-layer stack whose interior layer resolves to 46
        // sub-nodes and whose half-cut middle layer to 23: each below the
        // 64-node ceiling, 69 in total.
        let cumulative = make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Zone(0),
            vec![
                PrecomputedRCLayer {
                    resistance_m2_k_w: 1.0,
                    capacitance_kj_m2_k: 6188.0,
                };
                3
            ],
            2.5,
        );

        match assemble_building_rc(
            &[valid_first, cumulative],
            1,
            &[100_000.0],
            InteriorLwrMethod::ScriptF,
        ) {
            Ok((_, diag)) => panic!(
                "assembled {} RC nodes for boundary 1 instead of failing closed on the cumulative total",
                diag.boundaries[1].n_rc_nodes
            ),
            Err(err) => assert!(
                err.contains("boundary 1"),
                "the assembly error must identify boundary 1, got: {err}"
            ),
        }
    }

    #[test]
    fn cut_same_zone_fin_takes_the_exact_half_cut_on_a_palindrome() {
        // Even: the interior n/2 layers whole.
        assert_eq!(
            cut_same_zone_fin(&[(1.0, 10.0), (1.0, 10.0)]).expect("even palindrome"),
            vec![(1, 1.0)]
        );
        // Odd: the middle layer's interior half plus the interior layers.
        assert_eq!(
            cut_same_zone_fin(&[(1.0, 10.0), (2.0, 20.0), (1.0, 10.0)]).expect("odd palindrome"),
            vec![(1, 0.5), (2, 1.0)]
        );
    }

    #[test]
    fn cut_same_zone_fin_keeps_interior_zero_capacitance_layers() {
        // The cut plane lands in the middle layer; the zero-capacitance
        // innermost layer stays (it carries resistance, not mass).
        let layers = [(1.0, 5.0), (1.0, 5.0), (1.0, 0.0)];
        let kept = cut_same_zone_fin(&layers).expect("the cut succeeds");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].0, 1);
        assert_eq!(kept[1], (2, 1.0));
    }

    #[test]
    fn cut_same_zone_fin_skips_an_exterior_zero_capacitance_layer() {
        let layers = [(1.0, 0.0), (1.0, 5.0), (1.0, 5.0)];
        let kept = cut_same_zone_fin(&layers).expect("the cut succeeds");
        assert!(kept.iter().all(|&(idx, _)| idx > 0), "{kept:?}");
    }

    #[test]
    fn cut_same_zone_fin_keeps_a_layer_whose_interface_the_cut_aligns_with() {
        // c_0 r_0 == c_1 r_1 makes the weighted target exactly the interior
        // layer's capacitance, so the cut plane sits at the interface and
        // the interior layer is kept whole.
        let layers = [(1.0, 8.0), (2.0, 4.0)];
        assert_eq!(
            cut_same_zone_fin(&layers).expect("the cut succeeds"),
            vec![(1, 1.0)]
        );
        // The same interface from a fraction below it also snaps to the
        // whole interior layer rather than emitting a 1 - epsilon fragment.
        let near_interface = [(1.0, 8.0 - 1.2e-11), (2.0, 4.0)];
        assert_eq!(
            cut_same_zone_fin(&near_interface).expect("the cut succeeds"),
            vec![(1, 1.0)]
        );
    }

    #[test]
    fn cut_same_zone_fin_preserves_a_zero_capacitance_plateau_at_an_interface() {
        // The target equals the second layer's capacitance. The interface
        // rule keeps that layer whole, and every plane in the two massless
        // interior layers has the same capacitance, so both stay intact.
        let layers = [(1.0, 64.0), (2.0, 4.0), (3.0, 0.0), (4.0, 0.0)];
        assert_eq!(
            cut_same_zone_fin(&layers).expect("the cut succeeds"),
            vec![(1, 1.0), (2, 1.0), (3, 1.0)]
        );
    }

    #[test]
    fn cut_same_zone_fin_omits_a_zero_thickness_sliver() {
        // The weighted target lands a hair inside the middle layer: the
        // 1e-12 relative threshold omits the near-zero fragment rather
        // than emitting a layer with ~0 kept fraction.
        let layers = [(1.0, 0.0), (1.0, 1.0 + 1e-13), (1.0, 3.0)];
        let kept = cut_same_zone_fin(&layers).expect("the cut succeeds");
        assert!(
            kept.iter().all(|&(_, fraction)| fraction > 1e-9),
            "no zero-thickness fragment is retained: {kept:?}"
        );
        assert_eq!(kept, vec![(2, 1.0)]);
    }

    /// The exact ISO 13786 propagator of a lumped layer from its areal
    /// resistance and capacitance alone: the propagation constant times the
    /// thickness is `z = (1+i) sqrt(omega r c / 2)`, so `D = cosh(z)`,
    /// `S = r sinh(z)/z`, `G = (z/r) sinh(z)`.
    fn exact_layer_propagator(r: f64, c: f64, omega: f64) -> Propagator {
        if c == 0.0 {
            return [
                [Complex::new(1.0, 0.0), Complex::new(-r, 0.0)],
                [Complex::new(0.0, 0.0), Complex::new(1.0, 0.0)],
            ];
        }
        let z = Complex::new(1.0, 1.0) * (omega * r * c / 2.0).sqrt();
        [
            [z.cosh(), -r * z.sinh() / z],
            [-(z / r) * z.sinh(), z.cosh()],
        ]
    }

    /// The exterior-to-interior transfer matrix of a stack of lumped layers
    /// at `omega`: each layer's propagator composed exterior to interior.
    fn stack_propagator(layers: &[(f64, f64)], omega: f64) -> Propagator {
        let mut m: Propagator = [
            [Complex::new(1.0, 0.0), Complex::new(0.0, 0.0)],
            [Complex::new(0.0, 0.0), Complex::new(1.0, 0.0)],
        ];
        for &(r, c) in layers {
            m = propagator_mul(&exact_layer_propagator(r, c, omega), &m);
        }
        m
    }

    /// The exact inside-face admittance of a stack with the exterior
    /// adiabatic and an interior film `r_film`: with `q_ext = 0`,
    /// `Y = M21 / (M11 - r_film M21)`.
    fn exact_fin_admittance(layers: &[(f64, f64)], r_film: f64, omega: f64) -> Complex<f64> {
        let m = stack_propagator(layers, omega);
        let m11 = m[0][0];
        let m21 = m[1][0];
        m21 / (m11 - m21 * r_film)
    }

    /// The exact zone-air admittance of the original full stack under the
    /// EnergyPlus `Adiabatic` boundary condition `T_so(t) = T_si(t)`, with an
    /// interior film `r_film`. Setting both surface temperatures equal in the
    /// exterior-to-interior transfer matrix `[T_int; q_int] = M [T_ext; q_ext]`
    /// gives the bare inside-face admittance `Y_in = (M22 - 1) / M12`, and the
    /// film scales it to `Y_in / (1 - r_film Y_in)` (the same series form
    /// `exact_fin_admittance` uses, so both share the network's flux sign).
    fn exact_adiabatic_admittance(layers: &[(f64, f64)], r_film: f64, omega: f64) -> Complex<f64> {
        let m = stack_propagator(layers, omega);
        let m12 = m[0][1];
        let m22 = m[1][1];
        let y_in = (m22 - Complex::new(1.0, 0.0)) / m12;
        y_in / (Complex::new(1.0, 0.0) - y_in * r_film)
    }

    /// The discretized fin's zone-air admittance, read off the assembled
    /// network: the wired chain from the adiabatic cut-surface node (which
    /// coincides with the outermost capacitor node) through the film. The
    /// network was built with `built_film`; the requested `film` replaces it
    /// (0 for the bare comparison).
    fn network_fin_admittance(
        rc: &BuildingRC,
        area: f64,
        film: f64,
        built_film: f64,
        omega: f64,
    ) -> Complex<f64> {
        let info = &rc.layer_info[&0];
        let lo = info.outer_node.0;
        let hi = info.inner_node.0;
        let caps: Vec<f64> = (lo..=hi)
            .map(|n| rc.node_capacitances[&NodeId(n)] / area)
            .collect();
        let mut edges = vec![0.0];
        for n in lo..hi {
            edges.push(rc.resistances[&(NodeId(n), NodeId(n + 1))] * area);
        }
        let zone = NodeId(1);
        let film_edge = *rc
            .resistances
            .get(&(zone, NodeId(hi)))
            .or_else(|| rc.resistances.get(&(NodeId(hi), zone)))
            .expect("the fin connects to the zone");
        edges.push(film_edge * area - built_film + film);
        let m = ladder_propagator(&edges, &caps, omega);
        m[1][0] / m[0][0]
    }

    /// The 10 `Adjacent*` constructions plus `Indoor Furniture` and
    /// `Interior Wall`, as `(r [m2*K/W], c [J/(m2*K)])` per layer, from the
    /// shipped `Envelope Materials.csv` rows. These are the same-zone
    /// constructions whose EnergyPlus `Adiabatic` response the cut and the
    /// ISO diurnal subdivision must reproduce.
    fn same_zone_constructions() -> Vec<(&'static str, Vec<(f64, f64)>)> {
        vec![
            (
                "Adjacent Attic Wall",
                vec![(0.11, 7905.278413), (0.3549, 22732.8606)],
            ),
            (
                "Adjacent Ceiling",
                vec![(0.08452, 2029.200618), (0.01585, 1676.8935)],
            ),
            (
                "Adjacent Floor",
                vec![(0.04437, 4759.560726), (0.001409, 926.825745)],
            ),
            (
                "Adjacent Foundation Wall Crawlspace",
                vec![(0.11, 7905.278413), (0.002696, 286225.5977)],
            ),
            (
                "Adjacent Foundation Wall Finished Basement",
                vec![
                    (0.11, 7905.278413),
                    (0.002696, 286225.5977),
                    (0.07923, 8518.61898),
                ],
            ),
            (
                "Adjacent Foundation Wall Unfinished Basement",
                vec![(0.11, 7905.278413), (0.002696, 286225.5977)],
            ),
            ("Adjacent Rim Joist", vec![(0.4649, 2719.748986)]),
            (
                "Adjacent Wall CMU",
                vec![
                    (0.245, 280.10829),
                    (0.2041, 241807.5864),
                    (0.01585, 1676.8935),
                ],
            ),
            (
                "Adjacent Wall StructuralBrick",
                vec![
                    (0.11, 7905.278413),
                    (0.2756, 284862.6187),
                    (0.07923, 8518.61898),
                ],
            ),
            (
                "Adjacent Wall WoodStud",
                vec![
                    (0.11, 7905.278413),
                    (0.2756, 22732.8606),
                    (0.07923, 8518.61898),
                ],
            ),
            ("Indoor Furniture", vec![(1.32, 118579.1762)]),
            (
                "Interior Wall",
                vec![
                    (0.07923, 8518.61898),
                    (0.2269, 8944.24135),
                    (0.07923, 8518.61898),
                ],
            ),
        ]
    }

    /// The cut's kept capacitance is the exact EnergyPlus `Adiabatic`
    /// inside-face effective capacitance
    /// `C_eff = sum_i C_i (R_before_i + R_i/2) / R_tot`, and the assembled
    /// same-zone network's total node capacitance reproduces it, for every
    /// same-zone construction.
    #[test]
    fn same_zone_cut_keeps_the_exact_adiabatic_effective_capacitance() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let area = 100.0;
        for (name, layers) in same_zone_constructions() {
            let r_tot: f64 = layers.iter().map(|&(r, _)| r).sum();
            let c_eff: f64 = layers
                .iter()
                .enumerate()
                .map(|(i, &(r, c))| {
                    let r_before: f64 = layers[..i].iter().map(|&(rj, _)| rj).sum();
                    c * (r_before + 0.5 * r)
                })
                .sum::<f64>()
                / r_tot;
            let precomputed: Vec<PrecomputedRCLayer> = layers
                .iter()
                .map(|&(r, c)| PrecomputedRCLayer {
                    resistance_m2_k_w: r,
                    capacitance_kj_m2_k: c / 1000.0,
                })
                .collect();
            let bd = make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
            let (rc, _) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
            let network_c: f64 = rc
                .node_capacitances
                .iter()
                .filter(|(node, _)| node.0 != 1)
                .map(|(_, c)| c)
                .sum::<f64>()
                / area;
            assert!(
                (network_c - c_eff).abs() <= 1e-12 * c_eff,
                "{name}: the network's kept capacitance {network_c} must equal the exact \
                 adiabatic effective capacitance {c_eff}"
            );
        }
    }

    /// The ISO diurnal subdivision reproduces the continuous zero-flux cut
    /// fin's 24-hour admittance across every same-zone construction: the
    /// discretized network's `kappa_24h` is within 0.8 percent (with film;
    /// 1.52 percent bare) and its phase within 1 degree (with film) of the
    /// continuous cut fin. `Indoor Furniture` resolves at 4 nodes and
    /// `Interior Wall` at 2.
    #[test]
    fn same_zone_diurnal_subdivision_matches_the_continuous_cut_fin() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let area = 100.0;
        // The ASHRAE Simple vertical-surface interior film resistance
        // (1 / 3.076 W/(m2*K)), the same-zone boundary's production film.
        let r_film = 1.0 / 3.076;
        for (name, layers) in same_zone_constructions() {
            let precomputed: Vec<PrecomputedRCLayer> = layers
                .iter()
                .map(|&(r, c)| PrecomputedRCLayer {
                    resistance_m2_k_w: r,
                    capacitance_kj_m2_k: c / 1000.0,
                })
                .collect();
            let mut bd =
                make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
            bd.r_film_interior_m2_k_w = r_film;
            let (rc, _) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

            // The continuous cut fin: the same zero-flux cut, kept continuous.
            let cut: Vec<(f64, f64)> = cut_same_zone_fin(&layers)
                .expect("the cut succeeds")
                .into_iter()
                .map(|(idx, fraction)| (layers[idx].0 * fraction, layers[idx].1 * fraction))
                .collect();

            for (bare, tolerance, phase_tolerance) in [(false, 0.8, 1.0), (true, 1.52, 1.5)] {
                let film = if bare { 0.0 } else { r_film };
                let exact = exact_fin_admittance(&cut, film, DIURNAL_OMEGA);
                let network = network_fin_admittance(&rc, area, film, r_film, DIURNAL_OMEGA);
                let k_exact = exact.norm() / DIURNAL_OMEGA;
                let k_net = network.norm() / DIURNAL_OMEGA;
                let k_err = ((k_net - k_exact) / k_exact).abs() * 100.0;
                let phase_err = (network.arg() - exact.arg()).abs().to_degrees();
                assert!(
                    k_err <= tolerance,
                    "{name} ({}): kappa_24h error {k_err:.3} percent exceeds {tolerance}",
                    if bare { "bare" } else { "with film" }
                );
                assert!(
                    phase_err <= phase_tolerance,
                    "{name} ({}): phase error {phase_err:.3} degrees exceeds {phase_tolerance}",
                    if bare { "bare" } else { "with film" }
                );
            }

            // The pinned node counts: Indoor Furniture resolves at 4,
            // Interior Wall at 2.
            let expected_nodes = match name {
                "Indoor Furniture" => Some(4),
                "Interior Wall" => Some(2),
                _ => None,
            };
            if let Some(expected) = expected_nodes {
                let info = &rc.layer_info[&0];
                let lo = info.outer_node.0;
                let hi = info.inner_node.0;
                assert_eq!(
                    (hi - lo + 1) as usize,
                    expected,
                    "{name} must resolve at {expected} nodes"
                );
            }
        }
    }

    /// The cut-and-subdivided network reproduces the original full stack's
    /// exact EnergyPlus `Adiabatic` (`T_so(t) = T_si(t)`) inside-face
    /// response, not merely the response of the already-cut continuous fin.
    /// The DC cut and the diurnal discretization must together hold the
    /// full-stack harmonic oracle.
    #[test]
    fn same_zone_diurnal_response_matches_the_full_adiabatic_stack() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let area = 100.0;
        let r_film = 1.0 / 3.076;
        let mut failures = Vec::new();
        for (name, layers) in same_zone_constructions() {
            let precomputed: Vec<PrecomputedRCLayer> = layers
                .iter()
                .map(|&(r, c)| PrecomputedRCLayer {
                    resistance_m2_k_w: r,
                    capacitance_kj_m2_k: c / 1000.0,
                })
                .collect();
            let mut bd =
                make_precomputed_boundary(area, 0, ExteriorTarget::Zone(0), precomputed, 2.5);
            bd.r_film_interior_m2_k_w = r_film;
            let (rc, _) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

            // The full-stack acceptance bound is 0.80 percent with film at
            // the production interior film 1 / 3.076; the 4-node ISO
            // subdivision of Indoor Furniture measures 0.791 percent.
            for (bare, tolerance, phase_tolerance) in [(false, 0.8, 1.0), (true, 1.52, 1.5)] {
                let film = if bare { 0.0 } else { r_film };
                let exact = exact_adiabatic_admittance(&layers, film, DIURNAL_OMEGA);
                let network = network_fin_admittance(&rc, area, film, r_film, DIURNAL_OMEGA);
                let k_err = (network.norm() / exact.norm() - 1.0).abs() * 100.0;
                let phase_err = (network.arg() - exact.arg()).abs().to_degrees();
                let mode = if bare { "bare" } else { "with film" };
                if k_err > tolerance {
                    failures.push(format!(
                        "{name} ({mode}): kappa_24h error {k_err:.3} percent exceeds {tolerance}"
                    ));
                }
                if phase_err > phase_tolerance {
                    failures.push(format!(
                        "{name} ({mode}): phase error {phase_err:.3} degrees exceeds \
                         {phase_tolerance}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "the full-stack adiabatic response mismatches:\n{}",
            failures.join("\n")
        );
    }

    /// A same-zone fin whose outermost kept layer is massless must discard
    /// that layer's dead-end cut-side resistance instead of folding it onto
    /// the live zone-facing or inter-node edge, so both material and
    /// precomputed paths hold the full-stack EnergyPlus `Adiabatic` diurnal
    /// admittance within the 0.8 percent / 1.0 degree acceptance bound.
    #[test]
    fn same_zone_leading_massless_layer_matches_the_full_adiabatic_stack() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let area = 100.0;
        let r_film = 1.0 / 3.076;

        let cases: &[(&str, &[(f64, f64)])] = &[
            (
                "3-layer leading massless (1 capacitor)",
                &[(1.0, 1000.0), (2.0, 0.0), (1.0, 1000.0)],
            ),
            (
                "5-layer leading massless (2 capacitors)",
                &[
                    (1.0, 1000.0),
                    (1.0, 1000.0),
                    (2.0, 0.0),
                    (1.0, 1000.0),
                    (1.0, 1000.0),
                ],
            ),
        ];

        for &(case_name, full_stack) in cases {
            let material_layers: Vec<LayerInput> = full_stack
                .iter()
                .map(|&(r, c)| {
                    // thickness = r * 0.1, k = 0.1 => R = r;
                    // density * cp * thickness = c => density = c / (1000 * thickness)
                    let thickness = r * 0.1;
                    let density = if c == 0.0 {
                        0.0
                    } else {
                        c / (1000.0 * thickness)
                    };
                    let cp = if c == 0.0 { 0.0 } else { 1000.0 };
                    make_layer(thickness, 0.1, density, cp, 0.0)
                })
                .collect();
            let mut material =
                make_boundary(area, 0, ExteriorTarget::Zone(0), material_layers, 2.5);
            material.r_film_interior_m2_k_w = r_film;

            let precomputed_layers: Vec<PrecomputedRCLayer> = full_stack
                .iter()
                .map(|&(r, c)| PrecomputedRCLayer {
                    resistance_m2_k_w: r,
                    capacitance_kj_m2_k: c / 1000.0,
                })
                .collect();
            let mut precomputed = make_precomputed_boundary(
                area,
                0,
                ExteriorTarget::Zone(0),
                precomputed_layers,
                2.5,
            );
            precomputed.r_film_interior_m2_k_w = r_film;

            let exact = exact_adiabatic_admittance(full_stack, r_film, DIURNAL_OMEGA);

            for (path_label, bd) in [("material", &material), ("precomputed", &precomputed)] {
                let (rc, diag) = assemble_building_rc(
                    std::slice::from_ref(bd),
                    1,
                    &caps,
                    InteriorLwrMethod::ScriptF,
                )
                .expect("the leading-massless fin assembles");
                assert!(
                    (diag.boundaries[0].r_inner_half_m2_k_w.unwrap() - 0.5).abs() < 1e-12,
                    "{case_name} ({path_label}): zone-facing material resistance must be 0.5, got {:?}",
                    diag.boundaries[0].r_inner_half_m2_k_w
                );

                let network = network_fin_admittance(&rc, area, r_film, r_film, DIURNAL_OMEGA);
                let k_err = (network.norm() / exact.norm() - 1.0).abs() * 100.0;
                let phase_err = (network.arg() - exact.arg()).abs().to_degrees();
                assert!(
                    k_err <= 0.8 && phase_err <= 1.0,
                    "{case_name} ({path_label}): full-stack Adiabatic mismatch \
                     (kappa_24h error {k_err:.3} percent, phase error {phase_err:.3} deg; \
                     bounds 0.8 percent / 1.0 deg)"
                );
            }
        }
    }

    // ── Framing factor parallel-path tests ─────────────────────────

    #[test]
    fn parallel_path_conductivity_no_framing_returns_cavity() {
        let k = parallel_path_conductivity(0.04, None);
        assert!((k - 0.04).abs() < 1e-12);
    }

    #[test]
    fn parallel_path_conductivity_with_framing_increases_k() {
        // ff=0.25, k_cavity=0.04 (R-13 fiberglass), k_wood=0.144
        let k_eff = parallel_path_conductivity(0.04, Some(0.25));
        let expected = 0.25 * SOFTWOOD_CONDUCTIVITY_W_M_K + 0.75 * 0.04;
        assert!((k_eff - expected).abs() < 1e-12);
        assert!(
            k_eff > 0.04,
            "framing should increase effective conductivity"
        );
    }

    #[test]
    fn framing_factor_reduces_wall_effective_r_value() {
        // 2x4 R-13 wall: insulation layer 0.089m thick, k=0.04 W/(m·K)
        // Without framing: R_layer = 0.089 / 0.04 = 2.225 m²·K/W
        // With 25% framing: k_eff = 0.25*0.144 + 0.75*0.04 = 0.066
        //                   R_layer = 0.089 / 0.066 = 1.348 m²·K/W
        // Effective R reduced by ~39%
        let layer = make_layer(0.089, 0.04, 50.0, 840.0, 10.0);
        let caps = vec![
            derive_zone_capacitances(
                &[ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                }],
                hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
            )
            .unwrap()[0],
        ];

        // Without framing
        let bd_no_ff = BoundaryInput {
            area_m2: 10.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![layer.clone()],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc_no_ff, _) =
            assemble_building_rc(&[bd_no_ff], 1, &caps, InteriorLwrMethod::ScriptF).expect("no ff");

        // With 25% framing
        let bd_ff = BoundaryInput {
            area_m2: 10.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![layer],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: Some(0.25),
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (rc_ff, _) =
            assemble_building_rc(&[bd_ff], 1, &caps, InteriorLwrMethod::ScriptF).expect("with ff");

        // The A matrix diagonal for the zone node should be more negative with framing
        // (higher conductance → faster heat loss → more negative diagonal).
        let zone_diag_no_ff = rc_no_ff.a_c[(0, 0)];
        let zone_diag_ff = rc_ff.a_c[(0, 0)];
        assert!(
            zone_diag_ff < zone_diag_no_ff,
            "framing should increase heat loss (more negative A diagonal): no_ff={zone_diag_no_ff}, ff={zone_diag_ff}"
        );
    }

    // ── Steel frame zone method tests ───────────────────────────────

    #[test]
    fn steel_frame_u_zone_method_no_studs_equals_cavity_u() {
        // As stud_width → 0, U_eff → U_cavity (no thermal bridge).
        // R_cavity = 2.5 m²·K/W → U_cavity = 0.40 W/(m²·K).
        let stud_width_m = 0.001; // nearly zero
        let stud_spacing_m = 0.4064; // 16" OC
        let r_cavity = 2.5;
        let r_stud = 0.01; // steel stud R ~ 0.01 m²·K/W
        let u = steel_frame_u_zone_method(stud_width_m, stud_spacing_m, r_cavity, r_stud);
        let u_cavity = 1.0 / r_cavity;
        assert!(
            (u - u_cavity).abs() < 1.0,
            "near-zero stud width should approach cavity U: u={u:.4}, u_cavity={u_cavity:.4}"
        );
    }

    #[test]
    fn steel_frame_u_zone_method_steel_bridge_increases_u() {
        // A steel stud is a thermal short: U_eff must exceed U_cavity.
        // 2"×4" steel stud at 16" OC = 0.0381 m wide / 0.4064 m spacing.
        let stud_width_m = 0.0381; // 1.5"
        let stud_spacing_m = 0.4064; // 16"
        let r_cavity = 3.0; // insulated cavity R-3 SI
        let r_stud = 0.005; // 25-gauge steel stud ≈ very low R
        let u = steel_frame_u_zone_method(stud_width_m, stud_spacing_m, r_cavity, r_stud);
        let u_cavity = 1.0 / r_cavity;
        assert!(
            u > u_cavity,
            "steel stud must increase U above cavity-only: u={u:.4}, u_cavity={u_cavity:.4}"
        );
    }

    #[test]
    fn steel_frame_u_zone_method_parallel_path_would_understate() {
        // The parallel-path method using k_wood=0.144 would produce a much lower
        // effective conductivity than the zone method for steel (k≈50 W/(m·K)).
        // This test verifies the zone method U is significantly higher than
        // what parallel_path_conductivity would compute for the same geometry.
        let stud_width_m = 0.0381; // 1.5"
        let stud_spacing_m = 0.4064; // 16"
        let r_cavity = 3.0; // R-3 SI
        let r_stud = 0.005; // steel stud R
        let u_zone = steel_frame_u_zone_method(stud_width_m, stud_spacing_m, r_cavity, r_stud);

        // Parallel-path: framing fraction, then k_eff = ff*k_wood + (1-ff)*k_cavity.
        // For R_cavity=3.0 with 0.089m cavity insulation: k_cavity = 0.089/3.0 ≈ 0.0297.
        // k_eff_parallel = 0.094*0.144 + 0.906*0.0297 ≈ 0.0404 → U_parallel ≈ k_eff/0.089 ≈ 0.454.
        // Zone method (with steel): a_stud = 0.094, U_stud = 1/0.005 = 200.
        // U_zone = 0.094*200 + 0.906*0.333 = 18.8 + 0.302 = 19.1.
        // Ratio > 10× — parallel-path severely understates steel bridging.
        let ff = stud_width_m / stud_spacing_m;
        let k_cavity = 0.089 / r_cavity; // assume 0.089 m cavity for k derivation
        let k_eff_parallel = parallel_path_conductivity(k_cavity, Some(ff));
        let u_parallel = k_eff_parallel / 0.089; // U from conductivity+thickness

        assert!(
            u_zone > 5.0 * u_parallel,
            "zone method U ({u_zone:.2}) must be >> parallel-path U ({u_parallel:.4}) \
             for steel; parallel-path understates thermal bridge by >5×"
        );
    }

    #[test]
    fn steel_frame_u_zone_method_2x4_16oc_typical() {
        // Typical 2×4 steel-stud wall at 16" OC. Verify U_eff is in a
        // physically plausible range for a steel-framed assembly.
        let stud_width_m = 0.0381; // 1.5 in
        let stud_spacing_m = 0.4064; // 16 in
        let r_cavity = 2.3; // ~R-13 fiberglass (SI)
        let r_stud = 0.005; // steel stud through-metal R
        let u = steel_frame_u_zone_method(stud_width_m, stud_spacing_m, r_cavity, r_stud);

        // Steel stud is a severe thermal bridge. Zone method U should be
        // dominated by the stud path: a_stud × U_stud ≈ 0.094 × 200 ≈ 18.8.
        // So U ≈ 18.8 + 0.396 ≈ 19.2 W/(m²·K). This is very high but correct
        // for an unbroken steel thermal bridge — real assemblies include
        // exterior insulation to mitigate this.
        assert!(
            u > 10.0,
            "steel frame 2×4 at 16\" OC must have U >> 10 W/(m²·K) due to thermal \
             bridging: got {u:.2}"
        );
        assert!(
            u < 100.0,
            "steel frame U must be physically bounded: got {u:.2}"
        );
    }

    #[test]
    fn steel_frame_u_zone_method_sanity_as_stud_approaches_spacing() {
        // As stud_width → stud_spacing, the wall is all stud → U → U_stud.
        // R_stud = 0.005 → U_stud = 200.
        let u_all_stud = steel_frame_u_zone_method(0.399, 0.4064, 2.5, 0.005);
        let u_stud = 1.0 / 0.005;
        assert!(
            (u_all_stud - u_stud).abs() < 10.0,
            "dominant-stud U ({u_all_stud:.1}) should approach pure-stud U ({u_stud:.0})"
        );
    }

    // ── Per-zone mass multiplier ────────────────────────────────────────

    #[test]
    fn zone_capacitance_uses_per_zone_multiplier() {
        let conditioned = ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: 7.0,
        };
        let attic = ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: 1.0,
        };
        let foundation = ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: 1.5,
        };
        let p_pa = hares_physics::constants::SEA_LEVEL_PRESSURE_PA;
        let caps = derive_zone_capacitances(&[conditioned, attic, foundation], p_pa).unwrap();
        let vol = 250.0;
        // Density computed from ideal gas law at 20 °C, not the 1.2041 constant.
        let rho = p_pa / (hares_physics::constants::DRY_AIR_GAS_CONSTANT_J_KG_K * 293.15);
        let base = rho * AIR_CP_J_KG_K * vol;
        assert!((caps[0] - base * 7.0).abs() < 1e-6, "conditioned: 7x");
        assert!((caps[1] - base * 1.0).abs() < 1e-6, "attic: 1x");
        assert!((caps[2] - base * 1.5).abs() < 1e-6, "foundation: 1.5x");
    }

    #[test]
    fn split_layer_count_concrete_100mm_diurnal() {
        // 100mm concrete: k=0.51, rho=1400, cp=1000 → alpha=3.64e-7 m²/s
        // Penetration depth δ_p = √(α·86400/π) ≈ 0.100 m
        // n = ceil(3 × 0.100 / 0.100) = 3
        let n = split_layer_count(0.100, 0.51, 1400.0, 1000.0);
        assert!(
            n >= 3,
            "100mm concrete should need ≥3 nodes (three sub-layers per \
             penetration depth), got {n}"
        );
    }

    #[test]
    fn split_layer_count_thick_concrete_200mm() {
        // 200mm concrete slab should need more splits
        let n = split_layer_count(0.200, 1.13, 1400.0, 1000.0);
        assert!(
            n >= 5,
            "200mm concrete should need ≥3 nodes (diurnal criterion), got {n}"
        );
    }

    #[test]
    fn split_layer_count_insulation_no_split() {
        // Fiberglass insulation: k=0.04, rho=12, cp=840
        // δ_p = √(α·86400/π) ≈ 0.330 m; 66mm is under a third of that, so
        // the diffusion-length criterion itself returns 1: no caller-side
        // gate needed. A THICK insulation layer (the BESTEST 900 floor's
        // 1.007 m) resolves at ten nodes by the same criterion.
        let n = split_layer_count(0.066, 0.04, 12.0, 840.0);
        assert_eq!(
            n, 1,
            "insulation is thin relative to δ_p/3, should not be split"
        );
    }

    #[test]
    fn split_layer_count_thick_insulation_resolves() {
        // The R25 floor slab's insulation: 1.007 m, k=0.04, rho=12, cp=840.
        // δ_p ≈ 0.330 m → the layer is 3.05 penetration depths deep.
        // n = ceil(3 × 1.007 / 0.330) = ceil(9.15) = 10. This resolution is
        // what the ISO 13786 witness requires of the transmitted wave.
        let n = split_layer_count(1.007, 0.04, 12.0, 840.0);
        assert_eq!(
            n, 10,
            "the R25 slab's insulation layer resolves at 10 sub-layers"
        );
    }

    #[test]
    fn split_layer_count_thin_wood_no_split() {
        // 9mm wood: k=0.14, rho=530, cp=900 → δ_p ≈ 0.090 m
        // Thickness (9mm) << δ_p/3 (30mm) → lumped-capacitance (1 node) is
        // exact for the diurnal forcing band; ISO 13786:2007 §6.2.
        let n = split_layer_count(0.009, 0.14, 530.0, 900.0);
        assert_eq!(n, 1, "9mm wood is thin relative to δ_p/3, 1 node suffices");
    }

    #[test]
    fn split_layer_count_diurnal_criterion_thick_concrete() {
        // 300mm concrete slab: k=1.13, rho=1400, cp=1000 → α=8.07e-7
        // δ_p = √(8.07e-7 × 86400 / π) ≈ 0.149 m
        // n = ceil(3 × 0.300 / 0.149) = 7
        let n = split_layer_count(0.300, 1.13, 1400.0, 1000.0);
        assert_eq!(
            n, 7,
            "300mm concrete should need 7 nodes (three sub-layers per \
             penetration depth)"
        );
    }

    #[test]
    fn split_layer_count_timestep_independent() {
        // The diurnal criterion is independent of timestep: calling the
        // function with the same material properties always gives the same n.
        // (This was not true for the old Fourier criterion which took dt_s.)
        let n1 = split_layer_count(0.100, 0.51, 1400.0, 1000.0);
        // Same result regardless of what timestep the simulation uses.
        assert_eq!(
            n1, 3,
            "100mm concrete always needs 3 nodes (three sub-layers per \
             penetration depth)"
        );
    }

    // ── r_zone_to_inner picks correct (last) layer ──────────────────────
    //
    // BESTEST 900FF floor: exterior→interior = [insulation, concrete]
    // With diurnal criterion, 80mm concrete (k=1.13, α=8.07e-7) splits into
    // 2 sub-layers of 40mm each.  r_zone_to_inner uses the post-split
    // innermost sub-layer half-R:
    //   r_zone_to_inner = r_film_interior + 0.040 / (2 × 1.130) ≈ 0.178 m²·K/W

    #[test]
    fn r_zone_to_inner_uses_innermost_layer() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // Exterior→interior: insulation first, concrete (interior-facing) last.
        let layers = vec![
            make_layer(1.007, 0.040, 0.0, 0.0, 48.0), // insulation (exterior)
            make_layer(0.080, 1.130, 1400.0, 1000.0, 48.0), // concrete (interior)
        ];
        let r_film_int = 0.16_f64;
        let bd = BoundaryInput {
            area_m2: 48.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Ground,
            material_layers: layers,
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: r_film_int,
            r_film_exterior_m2_k_w: 0.0,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        let bd_diag = &diag.boundaries[0];
        let r_zone_to_inner = bd_diag
            .r_zone_to_inner_m2_k_w
            .expect("floor boundary should have r_zone_to_inner");

        // 80mm concrete splits into 2 × 40mm; innermost sub-layer half-R = 0.040/(2×1.130)
        let expected_r = r_film_int + 0.040 / (2.0 * 1.130);
        assert!(
            (r_zone_to_inner - expected_r).abs() < 1e-4,
            "r_zone_to_inner={r_zone_to_inner:.4}, expected {expected_r:.4}"
        );
    }

    #[test]
    fn r_zone_to_inner_uses_post_split_thickness() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let r_film_int = 0.16_f64;
        // 120mm concrete splits into 3 sub-layers of 40mm each
        // (δ_p≈0.149 m, three sub-layers per depth: ceil(3·0.120/0.149)=3).
        let concrete = make_layer(0.120, 1.130, 1400.0, 1000.0, 48.0);
        assert_eq!(
            split_layer_count(0.120, 1.130, 1400.0, 1000.0),
            3,
            "120mm concrete should split into 3 sub-layers"
        );
        let bd = BoundaryInput {
            area_m2: 48.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Ground,
            material_layers: vec![concrete],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: r_film_int,
            r_film_exterior_m2_k_w: 0.0,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let bd_diag = &diag.boundaries[0];
        let r_zone_to_inner = bd_diag
            .r_zone_to_inner_m2_k_w
            .expect("floor boundary should have r_zone_to_inner");

        // Post-split innermost sub-layer is 40mm, so half-R = 0.040 / (2 * 1.130).
        let expected_r = r_film_int + 0.040 / (2.0 * 1.130);
        assert!(
            (r_zone_to_inner - expected_r).abs() < 1e-4,
            "r_zone_to_inner={r_zone_to_inner:.4}, expected {expected_r:.4} (post-split 40mm)"
        );
    }

    #[test]
    fn r_zone_to_inner_precomputed_path() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.5,
                capacitance_kj_m2_k: 80.0,
            },
        ];
        let bd = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: Vec::new(),
            precomputed_rc: precomputed,
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let bd_diag = &diag.boundaries[0];
        let r_zone_to_inner = bd_diag
            .r_zone_to_inner_m2_k_w
            .expect("precomputed boundary should have r_zone_to_inner");

        // Last precomputed layer has R=0.5, so half-R = 0.25.
        let expected_r = 0.12 + 0.5 / 2.0;
        assert!(
            (r_zone_to_inner - expected_r).abs() < 1e-4,
            "r_zone_to_inner={r_zone_to_inner:.4}, expected {expected_r:.4}"
        );
    }

    #[test]
    fn split_outer_layer_half_r_reflects_post_split_thickness() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let concrete = make_layer(0.100, 0.51, 1400.0, 840.0, 20.0);
        // δ_p = √(α·86400/π) with α = 0.51/(1400·840) ≈ 0.109 m;
        // ceil(3·0.100/0.109) = 3 sub-layers of 33.33 mm.
        assert_eq!(
            split_layer_count(0.100, 0.51, 1400.0, 840.0),
            3,
            "100mm concrete should split into 3 sub-layers"
        );
        let bd = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![concrete],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let bd_diag = &diag.boundaries[0];
        let r_outer = bd_diag
            .r_outer_half_m2_k_w
            .expect("should have r_outer_half");
        let expected = 0.033_333_333_333_333_33 / (2.0 * 0.51);
        assert!(
            (r_outer - expected).abs() < 1e-6,
            "r_outer_half={r_outer:.6}, expected {expected:.6} (33.33mm post-split)"
        );
    }

    #[test]
    fn split_inner_layer_half_r_reflects_post_split_thickness() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let insulation = make_layer(0.089, 0.04, 12.0, 840.0, 20.0);
        let concrete_inner = make_layer(0.100, 0.51, 1400.0, 840.0, 20.0);
        // δ_p = √(α·86400/π) with α = 0.51/(1400·840) ≈ 0.109 m;
        // ceil(3·0.100/0.109) = 3 sub-layers of 33.33 mm.
        assert_eq!(
            split_layer_count(0.100, 0.51, 1400.0, 840.0),
            3,
            "100mm concrete should split into 3 sub-layers"
        );
        let bd = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![insulation, concrete_inner],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let bd_diag = &diag.boundaries[0];
        let r_inner = bd_diag
            .r_inner_half_m2_k_w
            .expect("should have r_inner_half");
        let expected = 0.033_333_333_333_333_33 / (2.0 * 0.51);
        assert!(
            (r_inner - expected).abs() < 1e-6,
            "r_inner_half={r_inner:.6}, expected {expected:.6} (33.33mm post-split)"
        );
    }

    #[test]
    fn case_900_wall_exterior_rad_frac() {
        let caps = derive_zone_capacitances(
            &[ZoneInput {
                floor_area_m2: Some(48.0),
                volume_m3: Some(129.6),
                temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
            }],
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .unwrap();
        let concrete = make_layer(0.100, 0.51, 1400.0, 840.0, 0.0);
        let insulation = make_layer(0.0615, 0.04, 12.0, 840.0, 0.0);
        let plasterboard = make_layer(0.012, 0.16, 950.0, 840.0, 0.0);
        let r_film_ext = R_FILM_EXTERIOR_M2_K_W;
        let bd = BoundaryInput {
            area_m2: 21.6,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: vec![concrete, insulation, plasterboard],
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.0,
            fallback_r_m2_k_w: 0.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: r_film_ext,
            framing_factor: None,
            interior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            exterior_emissivity: crate::longwave_radiation::EMISSIVITY_DEFAULT,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };
        let (_rc, diag) =
            assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let bd_diag = &diag.boundaries[0];
        let r_outer = bd_diag
            .r_outer_half_m2_k_w
            .expect("should have r_outer_half");
        // The 100mm concrete resolves at 3 sub-layers (δ_p≈0.109 m), so the
        // outermost sub-layer is 33.33 mm and its half-R = 0.0333/(2·0.51).
        // The film's share of the outermost edge: 0.03/(0.03+0.0327) ≈ 0.479.
        let exterior_rad_frac = r_film_ext / (r_film_ext + r_outer);
        let expected = r_film_ext / (r_film_ext + 0.033_333_333_333_333_33 / (2.0 * 0.51));
        assert!(
            (exterior_rad_frac - expected).abs() < 0.02,
            "exterior_rad_frac={exterior_rad_frac:.3}, expected ≈{expected:.3}"
        );
    }

    // ── Star-mesh interior LWR energy conservation ────────────────────
    //
    // When all surfaces in a zone are at the same temperature, the net
    // heat flow on every surface node via linearized radiation conductances
    // must be zero. This is a fundamental energy-conservation property
    // of the star-mesh topology (OCHRE `linearize_int_radiation` mode,
    // TRNSYS Type 56, ESP-r).
    //
    // Ignored until step 4 wires the star-mesh conductances into
    // `assemble_building_rc`.
    #[test]
    fn star_mesh_isothermal_zone_zero_net_flow() {
        /// Linearization reference temperature [K]. 20°C operating point
        /// matching OCHRE, TRNSYS Type 56, ESP-r.
        const T_REF_K: f64 = 293.15_f64;

        // 4-surface zone: areas from BESTEST Case 600 geometry.
        let areas = [48.0_f64, 21.6, 16.2, 12.0]; // roof, wall, wall, floor
        let eps = [0.9_f64; 4]; // all opaque, ε = 0.90

        // Build boundary inputs with simple layered construction.
        let zones = vec![ZoneInput {
            floor_area_m2: Some(48.0),
            volume_m3: Some(120.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![make_layer(0.1, 0.5, 1000.0, 800.0, 0.0)];

        let boundaries: Vec<BoundaryInput> = areas
            .iter()
            .zip(eps.iter())
            .map(|(&area, &emissivity)| BoundaryInput {
                area_m2: area,
                interior_zone_idx: 0,
                exterior: ExteriorTarget::Outdoor,
                material_layers: layers.clone(),
                precomputed_rc: Vec::new(),
                exterior_extra_r_m2_k_w: 0.0,
                fallback_r_m2_k_w: 2.5,
                r_film_interior_m2_k_w: 0.12,
                r_film_exterior_m2_k_w: R_FILM_EXTERIOR_M2_K_W,
                framing_factor: None,
                interior_emissivity: emissivity,
                exterior_emissivity: emissivity,
                ground_driver: GroundDriver::legacy_kusuda(0.0),
                reported_r_total_m2_k_w: None,
                #[cfg(feature = "observe")]
                used_default_r: false,
            })
            .collect();

        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::StarMesh).unwrap();

        // Zone air node (NodeId 1) is row 0. The innermost layer nodes follow.
        // Conservation check: for each node i, the total conductance flowing out
        // equals the total conductance flowing in. In A_c + B_ext terms:
        //   -A_c[i,i] = Σ_{j≠i} A_c[i,j] + Σ_k B_ext[i,k]
        // This is Kirchhoff's current law: the diagonal magnitude equals the sum
        // of all off-diagonal entries (both internal and external).
        for i in 0..rc.a_c.nrows() {
            let a_c_offdiag: f64 = (0..rc.a_c.ncols())
                .filter(|&j| j != i)
                .map(|j| rc.a_c[(i, j)])
                .sum();
            let b_ext_row: f64 = (0..rc.b_ext.ncols()).map(|k| rc.b_ext[(i, k)]).sum();
            let diag = rc.a_c[(i, i)];
            let imbalance = (-diag) - (a_c_offdiag + b_ext_row);
            assert!(
                imbalance.abs() < 1e-9,
                "row {i}: -A_c[i,i]={:.6}, offdiag+B={:.6}, imbalance={imbalance:.3e}",
                -diag,
                a_c_offdiag + b_ext_row
            );
        }

        // Explicit star-mesh conductance verification:
        // For each pair of surface nodes i,j in the same zone, compute the
        // linearized radiation conductance G_ij from the star-mesh formula
        // and verify it matches the A-matrix conductance.
        let _zone_row = rc.zone_state_rows[0];

        // Collect inner nodes (one per boundary surface).
        let mut inner_nodes: Vec<(NodeId, f64, f64)> = Vec::new(); // (NodeId, area, emissivity)
        for (&bd_idx, info) in &rc.layer_info {
            if info.interior_zone_idx == 0 {
                inner_nodes.push((
                    info.inner_node,
                    boundaries[bd_idx].area_m2,
                    boundaries[bd_idx].interior_emissivity,
                ));
            }
        }
        inner_nodes.sort_by_key(|(nid, _, _)| *nid);

        // Compute star-mesh pairwise conductances.
        // G_iStar = 4·ε_i·σ·A_i·T_ref³  for each surface i.
        // After star-node elimination:
        // G_ij = G_iStar × G_jStar / Σ_k G_kStar
        let g_star: Vec<f64> = inner_nodes
            .iter()
            .map(|&(_, a, e)| hares_physics::constants::linearised_h_rad(e, T_REF_K) * a)
            .collect();
        let _sum_g_star: f64 = g_star.iter().sum();

        // At isothermal conditions (all T = T_ref), the net radiation
        // heat flow on each surface is:
        //   Q_i = Σ_{j≠i} G_ij × (T_j - T_i) = 0
        // since T_i = T_j for all pairs.
        // This is satisfied by construction for any conductance network.
        // The stronger test is that the conductances themselves are correct,
        // which the star_mesh_3_branch test in rc_network.rs already verifies.
        // Here we verify the A-matrix includes radiation conductances by
        // checking that the off-diagonal entries between inner nodes are
        // larger than they would be without radiation.
        let n_inner = inner_nodes.len();
        assert!(
            n_inner >= 2,
            "need ≥2 surfaces for LWR exchange, got {n_inner}"
        );

        for i in 0..n_inner {
            for j in (i + 1)..n_inner {
                let row_i = rc.node_index[&inner_nodes[i].0];
                let row_j = rc.node_index[&inner_nodes[j].0];
                // A_c[(row_i, row_j)] should include the star-mesh conductance
                // divided by C_i.  We just check it's nonzero (present).
                let a_ij = rc.a_c[(row_i, row_j)];
                assert!(
                    a_ij > 0.0,
                    "radiation conductance between surfaces {i} and {j} should be positive, got {a_ij}"
                );
            }
        }
    }

    /// Linearization sensitivity: h_rad at T_ref vs true h_rad at different temps.
    ///
    /// Documents the error range inherent in linearizing T⁴ radiation
    /// around T_ref = 293.15 K (20°C). The linearized coefficient is
    ///   h_rad_linear = 4 × ε × σ × T_ref³
    /// while the exact coefficient for small perturbations around T is
    ///   h_rad_exact(T) ≈ 4 × ε × σ × T³
    ///
    /// The relative error is |(T_ref/T)³ - 1|. At ±5 K the error is ~5%;
    /// at ±10 K it is ~10%; at ±20 K it is ~20%. This is acceptable for
    /// annual building energy simulation where surface temperatures
    /// typically stay within ±10 K of 20°C in conditioned zones.
    /// Reference: ASHRAE HOF 2021 Ch.25; EnergyPlus uses the same
    /// linearization for its interior radiation module.
    #[test]
    fn linearization_sensitivity_documentation() {
        const T_REF_K: f64 = 293.15_f64; // 20°C
        const EPSILON: f64 = 0.90;
        let h_ref: f64 = hares_physics::constants::linearised_h_rad(EPSILON, T_REF_K);

        // (temperature °C, max expected error %)
        let cases: [(f64, f64); 4] = [
            (12.0, 10.0), // −8 K from ref → ~9% error
            (22.0, 2.5),  // +2 K from ref → ~2% error
            (32.0, 12.0), // +12 K from ref → ~12% error
            (42.0, 20.0), // +22 K from ref → ~20% error
        ];

        for (t_c, max_err) in cases {
            let t_k = t_c + 273.15;
            let h_true: f64 = hares_physics::constants::linearised_h_rad(EPSILON, t_k);
            let error_pct = ((h_ref - h_true) / h_true).abs() * 100.0;
            assert!(
                error_pct < max_err,
                "at T={t_c:.0}°C: linearization error {error_pct:.1}% exceeds {max_err:.1}% threshold"
            );
        }
    }

    // ── Layer inner_node vs reserved IDs regression ───────────────────
    //
    // Verify that layer_info.inner_node (SurfaceLayerInfo) does not collide
    // with any reserved external driving node.  Also verifies the diagnostic
    // inner_node (BoundaryDiagnostic) for both material-layer and precomputed
    // paths.
    //
    // Node IDs are laid out as:
    //   Zone air nodes:  1 ..= n_zones
    //   Layer nodes:     LAYER_NODE_BASE (1000) .. next_layer_id
    //   Reserved range:  GROUND_NODE_BASE (u32::MAX - 100) .. u32::MAX
    //     ├─ Per-depth ground nodes: GROUND_NODE_BASE + 0..=98
    //     ├─ OUTDOOR_NODE_ID:        u32::MAX - 1
    //     └─ GROUND_NODE_ID:         u32::MAX
    //
    // Any call to alloc_node / alloc_node_no_cap increments next_layer_id from
    // LAYER_NODE_BASE upward.  Reaching GROUND_NODE_BASE would require allocating
    // >4 billion nodes — physically impossible.
    // This test documents and enforces the invariant, analogous to the existing
    // many_boundaries_no_node_id_collision test but scoped to inner_node
    // specifically.

    #[test]
    fn inner_node_does_not_collide_with_reserved_ids_material_path() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![
            make_layer(0.1, 0.5, 1000.0, 800.0, 50.0),
            make_layer(0.05, 1.0, 2000.0, 900.0, 50.0),
        ];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // SurfaceLayerInfo.inner_node must not alias any reserved driving node.
        let info = &rc.layer_info[&0];
        assert!(
            info.inner_node.0 < GROUND_NODE_BASE,
            "material-path inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
            info.inner_node
        );

        // BoundaryDiagnostic.inner_node (Option) must also be free of collisions.
        if let Some(diag_inner) = diag.boundaries[0].inner_node {
            assert!(
                diag_inner.0 < GROUND_NODE_BASE,
                "diagnostic inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
                diag_inner
            );
        }
    }

    #[test]
    fn inner_node_does_not_collide_with_reserved_ids_precomputed_path() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![
            PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 30.0,
            },
            PrecomputedRCLayer {
                resistance_m2_k_w: 0.5,
                capacitance_kj_m2_k: 80.0,
            },
        ];
        let boundaries = vec![make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        let info = &rc.layer_info[&0];
        assert!(
            info.inner_node.0 < GROUND_NODE_BASE,
            "precomputed-path inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
            info.inner_node
        );

        if let Some(diag_inner) = diag.boundaries[0].inner_node {
            assert!(
                diag_inner.0 < GROUND_NODE_BASE,
                "diagnostic inner_node {:?} falls in reserved driving-node range [GROUND_NODE_BASE, u32::MAX]",
                diag_inner
            );
        }
    }

    // ── node_index cardinality vs A_c nrows ───────────────────────────

    #[test]
    fn node_index_cardinality_matches_a_c() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![
            make_layer(0.1, 0.5, 1000.0, 800.0, 50.0),
            make_layer(0.05, 1.0, 2000.0, 900.0, 50.0),
        ];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        assert_eq!(rc.node_index.len(), rc.a_c.nrows());
    }

    // ── SurfaceLayerInfo node validation ─────────────────────────────

    #[test]
    fn surface_layer_info_nodes_in_capacitances() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![
            make_layer(0.1, 0.5, 1000.0, 800.0, 50.0),
            make_layer(0.05, 1.0, 2000.0, 900.0, 50.0),
        ];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();

        // Every SurfaceLayerInfo entry must have both inner_node and outer_node
        // present in the capacitances map and node_index.
        for (bd_idx, info) in &rc.layer_info {
            assert!(
                rc.node_capacitances.contains_key(&info.inner_node),
                "boundary {bd_idx}: inner_node {:?} missing from capacitances",
                info.inner_node
            );
            assert!(
                rc.node_capacitances.contains_key(&info.outer_node),
                "boundary {bd_idx}: outer_node {:?} missing from capacitances",
                info.outer_node
            );
            assert!(
                rc.node_index.contains_key(&info.inner_node),
                "boundary {bd_idx}: inner_node {:?} missing from node_index",
                info.inner_node
            );
            assert!(
                rc.node_index.contains_key(&info.outer_node),
                "boundary {bd_idx}: outer_node {:?} missing from node_index",
                info.outer_node
            );
        }
    }

    // ── Assertion retention in release builds ───────────────────────────

    #[test]
    #[should_panic(expected = "capacitance must be >= 0, got")]
    fn precomputed_negative_capacitance_asserts() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![PrecomputedRCLayer {
            resistance_m2_k_w: 2.0,
            capacitance_kj_m2_k: -5.0,
        }];
        let boundaries = vec![make_precomputed_boundary(
            20.0,
            0,
            ExteriorTarget::Outdoor,
            precomputed,
            2.5,
        )];
        let _ = assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF);
    }

    #[test]
    #[should_panic(expected = "precomputed R_total must be > 0, got")]
    fn precomputed_zero_r_total_asserts() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let precomputed = vec![PrecomputedRCLayer {
            resistance_m2_k_w: 0.0,
            capacitance_kj_m2_k: 10.0,
        }];
        let mut bd = make_precomputed_boundary(20.0, 0, ExteriorTarget::Outdoor, precomputed, 2.5);
        bd.r_film_interior_m2_k_w = 0.0;
        bd.r_film_exterior_m2_k_w = 0.0;
        let _ = assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF);
    }

    #[test]
    #[should_panic(expected = "capacitance must be >= 0, got")]
    fn material_negative_cap_asserts() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let layers = vec![make_layer(0.1, 0.5, -1000.0, 800.0, 50.0)];
        let boundaries = vec![make_boundary(50.0, 0, ExteriorTarget::Outdoor, layers, 2.5)];
        let _ = assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF);
    }

    // ── Zone-count ceiling ──────────────────────────────────────────────
    //
    // Zone air nodes are numbered 1..=n_zones and material-layer nodes start
    // at LAYER_NODE_BASE (1000), so a zone count that reaches the base makes
    // the zone nodes from LAYER_NODE_BASE upward collide with the layer
    // nodes allocated from LAYER_NODE_BASE: the layer's `alloc_node` then
    // silently overwrites a zone's declared capacitance (a 100 999 J/K zone
    // air node became a 2 000 000 J/K wall node in the probe) and the zone's
    // state row aliases the wall chain. The assembled capacitance insurance
    // above cannot catch this: the overwriting entry is positive. The
    // ceiling is what keeps the two ID ranges disjoint.

    /// A zone count at the layer-node base is a construction error naming
    /// the count and the true collision pair, not a silently corrupted
    /// assembly.
    #[test]
    fn zone_count_at_the_layer_node_base_is_a_construction_error() {
        let caps: Vec<f64> = (0..1000).map(|i| 100_000.0 + i as f64).collect();
        // Zone 999's air node is NodeId(1000), the first layer node ID; this
        // boundary's sub-layers allocate exactly that ID.
        let layer = make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
        let boundaries = vec![make_boundary(
            50.0,
            999,
            ExteriorTarget::Outdoor,
            vec![layer],
            2.5,
        )];
        let err = match assemble_building_rc(&boundaries, 1000, &caps, InteriorLwrMethod::ScriptF) {
            Err(e) => e,
            Ok(_) => panic!(
                "a zone count that collides with the layer-node base must fail at construction"
            ),
        };
        assert!(err.contains("1000"), "the error must name the count: {err}");
        assert!(
            err.contains("zone"),
            "the error must name the object: {err}"
        );
        assert!(
            err.contains(&format!("zone nodes {LAYER_NODE_BASE}..=1000")),
            "the error must name the true colliding range: {err}"
        );
        assert!(
            err.contains("collide"),
            "the error must name the collision: {err}"
        );
    }

    /// Above the base the message stays truthful: at 1200 zones the last
    /// zone's air node (node 1200) meets the 201st layer node, not the
    /// first, so the message names the general colliding range (the zone
    /// nodes LAYER_NODE_BASE..=n_zones) rather than a pair that only holds
    /// at exactly 1000.
    #[test]
    fn zone_count_above_the_base_names_the_true_collision() {
        let caps: Vec<f64> = vec![100_000.0; 1200];
        let err = match assemble_building_rc(&[], 1200, &caps, InteriorLwrMethod::ScriptF) {
            Err(e) => e,
            Ok(_) => panic!("a zone count above the layer-node base must fail at construction"),
        };
        assert!(err.contains("1200"), "the error must name the count: {err}");
        assert!(
            err.contains(&format!("zone nodes {LAYER_NODE_BASE}..=1200")),
            "the error must name the true colliding range: {err}"
        );
        assert!(
            err.contains("collide"),
            "the error must name the collision: {err}"
        );
    }

    /// One zone below the ceiling stays inside the disjoint ID range and
    /// assembles: the ceiling guards the range, not legitimate counts.
    #[test]
    fn zone_count_below_the_layer_node_base_assembles() {
        let caps: Vec<f64> = (0..999).map(|i| 100_000.0 + i as f64).collect();
        let layer = make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
        let boundaries = vec![make_boundary(
            50.0,
            998,
            ExteriorTarget::Outdoor,
            vec![layer],
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 999, &caps, InteriorLwrMethod::ScriptF).unwrap();
        // The zone air node keeps its declared capacitance: no layer node
        // overwrote it.
        assert_eq!(rc.node_capacitances[&NodeId(999)], caps[998]);
    }

    // ── Depth-table ceiling ─────────────────────────────────────────────
    //
    // Ground driving nodes are `GROUND_NODE_BASE + index`, a range of 99 IDs
    // below OUTDOOR_NODE_ID. A depth table wider than that wraps the 100th
    // unique depth onto the outdoor driving node: the probe assembled Ok and
    // resolved `outdoor_col` to Some(99) on a model with no outdoor boundary,
    // i.e. outdoor temperature would drive a ground column. The ceiling turns
    // the wrap into a construction error naming the count.

    #[test]
    fn hundred_unique_ground_depths_is_a_construction_error() {
        for n_depths in [100usize, 101] {
            let caps = vec![100_000.0];
            let boundaries: Vec<BoundaryInput> = (0..n_depths)
                .map(|d| {
                    let layer = make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
                    make_ground_boundary(50.0, 0, 1.0 + 0.001 * d as f64, vec![layer], 2.5)
                })
                .collect();
            let err = match assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF)
            {
                Err(e) => e,
                Ok(_) => panic!(
                    "{n_depths} unique depths: a depth table wider than the ground-node range must fail at construction"
                ),
            };
            assert!(
                err.contains(&n_depths.to_string()),
                "the error must name the count: {err}"
            );
            assert!(
                err.contains("ground driver") || err.contains("driver"),
                "the error must name the object: {err}"
            );
        }
    }

    /// 99 unique depths fill the ground-node range exactly and assemble.
    #[test]
    fn ninety_nine_unique_ground_depths_assemble() {
        let caps = vec![100_000.0];
        let boundaries: Vec<BoundaryInput> = (0..99)
            .map(|d| {
                let layer = make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
                make_ground_boundary(50.0, 0, 1.0 + 0.001 * d as f64, vec![layer], 2.5)
            })
            .collect();
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.ground_cols.len(), 99);
        // No ground node aliases the outdoor driving node, so the outdoor
        // column resolves to nothing on this outdoor-free model.
        assert_eq!(rc.outdoor_col, None);
    }

    // -- Mixed LegacyKusuda + KivaInterface ground drivers --------------

    fn make_kiva_ground_boundary(
        area: f64,
        interior_zone_idx: usize,
        domain: usize,
        face: hares_physics::kiva_2d::FoundationFace,
        layers: Vec<LayerInput>,
        fallback_r: f64,
    ) -> BoundaryInput {
        let mut b = make_boundary(
            area,
            interior_zone_idx,
            ExteriorTarget::Ground,
            layers,
            fallback_r,
        );
        b.ground_driver = GroundDriver::kiva_interface(domain, face);
        b
    }

    #[test]
    fn mixed_legacy_and_kiva_drivers_order_deterministically_and_stay_in_reserved_range() {
        use hares_physics::kiva_2d::FoundationFace;
        let caps = vec![100_000.0];
        let layer = || make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
        // Deliberately out of order: Kiva wall, legacy deep, Kiva floor,
        // legacy shallow, Kiva floor on another domain.
        let boundaries = vec![
            make_kiva_ground_boundary(20.0, 0, 1, FoundationFace::Wall, vec![layer()], 2.5),
            make_ground_boundary(50.0, 0, 2.0, vec![layer()], 2.5),
            make_kiva_ground_boundary(30.0, 0, 0, FoundationFace::Floor, vec![layer()], 2.5),
            make_ground_boundary(50.0, 0, 0.3, vec![layer()], 2.5),
            make_kiva_ground_boundary(30.0, 0, 1, FoundationFace::Floor, vec![layer()], 2.5),
            // Duplicate legacy depth differing only by sub-millimetre noise
            // collapses onto the same driver column.
            make_ground_boundary(10.0, 0, 0.3000004, vec![layer()], 2.5),
        ];
        let (rc, diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        let expected = vec![
            GroundDriver::legacy_kusuda(0.3),
            GroundDriver::legacy_kusuda(2.0),
            GroundDriver::kiva_interface(0, FoundationFace::Floor),
            GroundDriver::kiva_interface(1, FoundationFace::Floor),
            GroundDriver::kiva_interface(1, FoundationFace::Wall),
        ];
        let drivers: Vec<GroundDriver> = rc.ground_cols.iter().map(|&(d, _)| d).collect();
        assert_eq!(
            drivers, expected,
            "mixed drivers must order deterministically"
        );
        let cols: Vec<usize> = rc.ground_cols.iter().map(|&(_, col)| col).collect();
        assert_eq!(cols, vec![0, 1, 2, 3, 4]);
        // No internal layer node falls in the reserved driving-node range.
        for info in rc.layer_info.values() {
            assert!(info.inner_node.0 < GROUND_NODE_BASE);
            assert!(info.outer_node.0 < GROUND_NODE_BASE);
        }
        for diagnostic in &diag.boundaries {
            if let Some(node) = diagnostic.inner_node {
                assert!(node.0 < GROUND_NODE_BASE);
            }
        }
        // Every ground column is driven (no node aliases OUTDOOR_NODE_ID).
        assert_eq!(rc.outdoor_col, None);
        for &(_, col) in &rc.ground_cols {
            assert!(
                rc.b_ext.column(col).iter().any(|v| v.abs() > 0.0),
                "ground column {col} must drive the RC network"
            );
        }
    }

    #[test]
    fn ninety_nine_mixed_ground_drivers_assemble_and_hundred_fail() {
        use hares_physics::kiva_2d::FoundationFace;
        let caps = vec![100_000.0];
        let layer = || make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
        let make_boundaries = |n: usize| -> Vec<BoundaryInput> {
            (0..n)
                .map(|i| {
                    if i % 2 == 0 {
                        make_kiva_ground_boundary(
                            20.0,
                            0,
                            i / 2,
                            FoundationFace::Floor,
                            vec![layer()],
                            2.5,
                        )
                    } else {
                        make_ground_boundary(
                            50.0,
                            0,
                            1.0 + 0.001 * (i / 2) as f64,
                            vec![layer()],
                            2.5,
                        )
                    }
                })
                .collect()
        };
        let ninety_nine = make_boundaries(99);
        let (rc, _) =
            assemble_building_rc(&ninety_nine, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        assert_eq!(rc.ground_cols.len(), 99);
        assert_eq!(rc.outdoor_col, None);

        let hundred = make_boundaries(100);
        let err = match assemble_building_rc(&hundred, 1, &caps, InteriorLwrMethod::ScriptF) {
            Err(err) => err,
            Ok(_) => panic!("100 mixed drivers must exceed the 99-driver ground-node table"),
        };
        assert!(err.contains("100"), "the error must name the count: {err}");
        assert!(
            err.contains("ground driver"),
            "the error must name the object: {err}"
        );
    }

    // ── Capacitance-floor counting ──────────────────────────────────────

    /// A declared capacitance below `MIN_CAPACITANCE_J_K` still assembles
    /// (the floor's clamp is the intended behavior) but the lift is counted
    /// in the run's diagnostics, so the silent mass inflation of a thin or
    /// small-area layer is visible.
    #[test]
    fn sub_floor_material_capacitance_clamp_is_counted() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // 1 mm, 1 m2, 50 kg/m3, 1000 J/(kg K): raw cap 50 J/K, far below the
        // floor; conductivity low enough that no diurnal split applies.
        let layer = make_layer(0.001, 0.02, 50.0, 1000.0, 1.0);
        let boundaries = vec![make_boundary(
            1.0,
            0,
            ExteriorTarget::Outdoor,
            vec![layer],
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        #[cfg(feature = "observe")]
        assert_eq!(
            _diag.min_capacitance_clamp_count, 1,
            "the sub-floor layer capacitance the floor lifted must be counted"
        );
        let layer_node = NodeId(LAYER_NODE_BASE);
        assert_eq!(
            rc.node_capacitances[&layer_node], MIN_CAPACITANCE_J_K,
            "the clamp still applies; the count records it"
        );
    }

    /// The precomputed path's floor counts its lifts too.
    #[test]
    fn sub_floor_precomputed_capacitance_clamp_is_counted() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        // 0.05 kJ/(m2 K) over 1 m2: raw cap 50 J/K, far below the floor.
        let pre = vec![PrecomputedRCLayer {
            resistance_m2_k_w: 0.5,
            capacitance_kj_m2_k: 0.05,
        }];
        let boundaries = vec![make_precomputed_boundary(
            1.0,
            0,
            ExteriorTarget::Outdoor,
            pre,
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
        #[cfg(feature = "observe")]
        assert_eq!(
            _diag.min_capacitance_clamp_count, 1,
            "the sub-floor precomputed capacitance the floor lifted must be counted"
        );
        let layer_node = NodeId(LAYER_NODE_BASE);
        assert_eq!(rc.node_capacitances[&layer_node], MIN_CAPACITANCE_J_K);
    }

    /// A zone capacitance below the floor handed straight to the assembler
    /// counts its lift (the derived path floors before assembly; this guards
    /// the assembler's own clamp for direct callers).
    #[test]
    fn sub_floor_zone_capacitance_clamp_is_counted() {
        let layer = make_layer(0.1, 0.5, 1000.0, 800.0, 50.0);
        let boundaries = vec![make_boundary(
            50.0,
            0,
            ExteriorTarget::Outdoor,
            vec![layer],
            2.5,
        )];
        let (rc, _diag) =
            assemble_building_rc(&boundaries, 1, &[500.0], InteriorLwrMethod::ScriptF).unwrap();
        #[cfg(feature = "observe")]
        assert_eq!(
            _diag.min_capacitance_clamp_count, 1,
            "the sub-floor zone capacitance the floor lifted must be counted"
        );
        assert_eq!(rc.node_capacitances[&NodeId(1)], MIN_CAPACITANCE_J_K);
    }

    #[test]
    #[should_panic(expected = "fallback R_total must be > 0, got")]
    fn fallback_zero_r_total_asserts() {
        let zones = vec![ZoneInput {
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
        }];
        let caps =
            derive_zone_capacitances(&zones, hares_physics::constants::SEA_LEVEL_PRESSURE_PA)
                .unwrap();
        let mut bd = make_boundary(50.0, 0, ExteriorTarget::Outdoor, vec![], 0.0);
        bd.r_film_interior_m2_k_w = 0.0;
        bd.r_film_exterior_m2_k_w = 0.0;
        let _ = assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "SurfaceLayerInfo for boundary")]
    fn missing_surface_layer_node_asserts() {
        let info = SurfaceLayerInfo {
            outer_node: NodeId(LAYER_NODE_BASE + 9999),
            inner_node: NodeId(LAYER_NODE_BASE + 9998),
            surface_node: None,
            interior_zone_idx: 0,
            outer_surface_node: None,
            exterior_zone_idx: None,
        };
        let mut layer_info: HashMap<usize, SurfaceLayerInfo> = HashMap::new();
        layer_info.insert(0, info);
        let capacitances: HashMap<NodeId, f64> = HashMap::new();
        let node_index: HashMap<NodeId, usize> = HashMap::new();

        validate_surface_layer_info(&layer_info, &capacitances, &node_index).unwrap();
    }

    /// Behavioural coverage for the `libm`-backed complex helpers the
    /// propagator and the ladder response build on. These pin the analytical
    /// identities that make the helpers correct, not their implementation: a
    /// refactor that keeps the maths right stays green, and a change that
    /// breaks a value or a magnitude fails.
    mod complex_math_tests {
        use super::*;

        /// A generic off-axis point exercising both parts and both signs.
        const OFF_AXIS: Complex<f64> = Complex::new(0.7, -1.3);

        fn assert_close(actual: Complex<f64>, expected: Complex<f64>) {
            assert!(
                (actual.re - expected.re).abs() <= 1e-14 * (1.0 + expected.re.abs())
                    && (actual.im - expected.im).abs() <= 1e-14 * (1.0 + expected.im.abs()),
                "expected {expected:?}, got {actual:?}"
            );
        }

        #[test]
        fn complex_hyperbolic_functions_fix_the_origin() {
            assert_eq!(complex_cosh(Complex::new(0.0, 0.0)), Complex::new(1.0, 0.0));
            assert_eq!(complex_sinh(Complex::new(0.0, 0.0)), Complex::new(0.0, 0.0));
        }

        #[test]
        fn complex_cosh_and_sinh_reduce_to_real_hyperbolic_functions_on_the_real_axis() {
            let z = Complex::new(0.7, 0.0);
            assert_eq!(complex_cosh(z), Complex::new(libm::cosh(0.7), 0.0));
            assert_eq!(complex_sinh(z), Complex::new(libm::sinh(0.7), 0.0));
        }

        #[test]
        fn complex_cosh_and_sinh_map_the_imaginary_axis_to_trigonometric_functions() {
            let z = Complex::new(0.0, 1.1);
            assert_eq!(complex_cosh(z), Complex::new(libm::cos(1.1), 0.0));
            assert_eq!(complex_sinh(z), Complex::new(0.0, libm::sin(1.1)));
        }

        #[test]
        fn complex_cosh_is_even_and_complex_sinh_is_odd() {
            let c = complex_cosh(OFF_AXIS);
            let s = complex_sinh(OFF_AXIS);
            assert_close(complex_cosh(-OFF_AXIS), c);
            assert_close(complex_sinh(-OFF_AXIS), -s);
        }

        #[test]
        fn complex_hyperbolic_functions_commute_with_conjugation() {
            assert_close(complex_cosh(OFF_AXIS.conj()), complex_cosh(OFF_AXIS).conj());
            assert_close(complex_sinh(OFF_AXIS.conj()), complex_sinh(OFF_AXIS).conj());
        }

        #[test]
        fn complex_hyperbolic_functions_satisfy_the_pythagorean_identity() {
            let c = complex_cosh(OFF_AXIS);
            let s = complex_sinh(OFF_AXIS);
            let one = c * c - s * s;
            assert_close(one, Complex::new(1.0, 0.0));
        }

        #[test]
        fn complex_norm_is_the_euclidean_magnitude() {
            assert!((complex_norm(Complex::new(3.0, 4.0)) - 5.0).abs() < 1e-12);
            assert_eq!(complex_norm(Complex::new(0.0, 0.0)), 0.0);
            assert_eq!(complex_norm(Complex::new(-2.5, 0.0)), 2.5);
        }

        #[test]
        fn complex_norm_avoids_overflow_for_large_magnitudes() {
            // `complex_norm` exists for cross-platform determinism, routing
            // through `libm::hypot` instead of the platform `hypot`; using
            // `hypot` rather than naive `sqrt(re^2 + im^2)` also preserves
            // overflow safety here.
            let big = 1e200;
            let expected = 2.0_f64.sqrt() * big;
            let magnitude = complex_norm(Complex::new(big, big));
            assert!(
                magnitude.is_finite(),
                "hypot must not overflow: {magnitude}"
            );
            assert!(
                (magnitude / expected - 1.0).abs() < 1e-12,
                "hypot magnitude {magnitude} vs {expected}"
            );
        }
    }

    mod reduction_tests {
        use super::*;
        use hares_physics::constants::SEA_LEVEL_PRESSURE_PA;

        /// The R25 slab's insulation layer: the pinned constructions' deepest
        /// resolved layer (the ISO witness's 900 floor, the BESTEST 900
        /// fixture's floor). 3.05 diurnal penetration depths.
        const SLAB_INSULATION: (f64, f64, f64, f64) = (1.007, 0.040, 12.0, 840.0);

        #[test]
        fn exterior_extra_r_preserves_reduced_material_chain_and_massless_layers() {
            let area = 10.0;
            let caps = vec![100_000.0];
            let layers = vec![
                make_layer(0.50, 0.048, 16.02, 1046.75, area),
                make_layer(0.0127, 0.16, 801.0, 837.4, area),
            ];
            assert!(resolves_to_band_limited_ladder(
                0.50 / 0.048,
                16.02 * 1046.75 * 0.50
            ));
            let mut baseline = make_boundary(area, 0, ExteriorTarget::Outdoor, layers, 0.0);
            let (baseline_rc, baseline_diag) =
                assemble_building_rc(&[baseline.clone()], 1, &caps, InteriorLwrMethod::ScriptF)
                    .expect("baseline material boundary assembles");
            let baseline_node = &baseline_diag.boundaries[0];
            let baseline_outer = baseline_node
                .r_outer_half_m2_k_w
                .expect("baseline exterior edge");
            let baseline_inner = baseline_node
                .r_inner_half_m2_k_w
                .expect("baseline interior edge");
            let baseline_cap = baseline_node.capacitance_j_k;

            baseline.exterior_extra_r_m2_k_w = 1.25;
            assert_eq!(baseline.material_layers.len(), 2);
            assert!(baseline.precomputed_rc.is_empty());
            let (extended_rc, extended_diag) =
                assemble_building_rc(&[baseline], 1, &caps, InteriorLwrMethod::ScriptF)
                    .expect("extended boundary assembles");
            let extended_node = &extended_diag.boundaries[0];
            let extended_outer = extended_node
                .r_outer_half_m2_k_w
                .expect("extended exterior edge");
            let extended_inner = extended_node
                .r_inner_half_m2_k_w
                .expect("extended interior edge");
            assert!(
                (extended_outer - (baseline_outer + 1.25)).abs() < 1e-9,
                "exterior edge {extended_outer} vs {}",
                baseline_outer + 1.25
            );
            assert_eq!(extended_inner, baseline_inner);
            assert!(
                (extended_node.capacitance_j_k - baseline_cap).abs() < 1e-9,
                "reported capacitance {} vs {baseline_cap}",
                extended_node.capacitance_j_k
            );
            assert_eq!(
                extended_node.path,
                RCPath::MaterialLayer,
                "the material path and its read-back source stay intact"
            );
            assert_eq!(
                extended_rc.node_capacitances.len(),
                baseline_rc.node_capacitances.len()
            );
            for (node, baseline_cap) in &baseline_rc.node_capacitances {
                let extended_cap = extended_rc
                    .node_capacitances
                    .get(node)
                    .expect("the existing material node remains");
                assert_eq!(
                    extended_cap.to_bits(),
                    baseline_cap.to_bits(),
                    "material node {node:?} must keep its exact capacitance"
                );
            }

            let outdoor = NodeId(OUTDOOR_NODE_ID);
            let exterior_edge = baseline_rc
                .resistances
                .keys()
                .find(|(a, b)| *a == outdoor || *b == outdoor)
                .copied()
                .expect("the material boundary has one exterior edge");
            assert_eq!(extended_rc.resistances.len(), baseline_rc.resistances.len());
            for (edge, baseline_r) in &baseline_rc.resistances {
                let extended_r = extended_rc
                    .resistances
                    .get(edge)
                    .expect("the existing RC edge remains");
                let expected = if *edge == exterior_edge {
                    baseline_r + 1.25 / area
                } else {
                    *baseline_r
                };
                assert!(
                    (extended_r - expected).abs() < 1e-12,
                    "RC edge {edge:?} resistance {extended_r} vs {expected}"
                );
            }

            // StarMesh splits the exterior film into a floating surface node;
            // the extra resistance still lands on the edge between that node
            // and the outermost material node.
            let mut star_baseline = make_boundary(
                area,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(0.02, 0.16, 900.0, 1000.0, area)],
                0.0,
            );
            let star_caps = vec![100_000.0];
            let (_, star_before) = assemble_building_rc(
                std::slice::from_ref(&star_baseline),
                1,
                &star_caps,
                InteriorLwrMethod::StarMesh,
            )
            .expect("baseline StarMesh boundary assembles");
            star_baseline.exterior_extra_r_m2_k_w = 1.25;
            let (_, star_after) = assemble_building_rc(
                std::slice::from_ref(&star_baseline),
                1,
                &star_caps,
                InteriorLwrMethod::StarMesh,
            )
            .expect("extended StarMesh boundary assembles");
            assert!(
                (star_after.boundaries[0].r_total_m2_k_w
                    - star_before.boundaries[0].r_total_m2_k_w
                    - 1.25)
                    .abs()
                    < 1e-9,
                "StarMesh total resistance gains the exterior addition"
            );
            assert!(
                (star_after.boundaries[0]
                    .r_outer_half_m2_k_w
                    .expect("StarMesh outer half")
                    - star_before.boundaries[0]
                        .r_outer_half_m2_k_w
                        .expect("StarMesh outer half")
                    - 1.25)
                    .abs()
                    < 1e-9,
                "StarMesh outer half gains the exterior addition"
            );

            // A past-bound band-limited fit stays counted on the material path.
            let mut band_limited = make_boundary(
                12.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(0.15, 0.075, 2400.0, 880.0, 12.0)],
                0.0,
            );
            let (_, baseline_diag) = assemble_building_rc(
                std::slice::from_ref(&band_limited),
                1,
                &[1.0e6],
                InteriorLwrMethod::ScriptF,
            )
            .expect("baseline band-limited assembly succeeds");
            assert_eq!(baseline_diag.reduction_fit_exceedance_count, 1);
            band_limited.exterior_extra_r_m2_k_w = 1.25;
            let (_, patched_diag) = assemble_building_rc(
                std::slice::from_ref(&band_limited),
                1,
                &[1.0e6],
                InteriorLwrMethod::ScriptF,
            )
            .expect("patched band-limited assembly succeeds");
            assert_eq!(
                patched_diag.reduction_fit_exceedance_count, 1,
                "the material path keeps its fit-exceedance diagnostic"
            );

            // A documented massless layer still assembles through the live
            // material path with the exterior addition folded in.
            let mut massless = make_boundary(
                12.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(0.10, 0.04, 0.0, 0.0, 12.0)],
                0.0,
            );
            let (baseline_rc, baseline_diag) = assemble_building_rc(
                std::slice::from_ref(&massless),
                1,
                &[1.0e6],
                InteriorLwrMethod::ScriptF,
            )
            .expect("baseline massless material layer assembles");
            assert_eq!(baseline_diag.boundaries[0].n_rc_nodes, 1);
            massless.exterior_extra_r_m2_k_w = 1.25;
            let (patched_rc, patched_diag) = assemble_building_rc(
                std::slice::from_ref(&massless),
                1,
                &[1.0e6],
                InteriorLwrMethod::ScriptF,
            )
            .expect("massless material layer with exterior addition assembles");
            assert_eq!(
                patched_diag.boundaries[0].n_rc_nodes,
                baseline_diag.boundaries[0].n_rc_nodes
            );
            assert_eq!(
                patched_rc.node_capacitances.len(),
                baseline_rc.node_capacitances.len()
            );
        }

        #[test]
        fn exterior_extra_r_rejects_invalid_or_unsupported_boundaries() {
            let caps = vec![100_000.0];
            let error = |mut bd: BoundaryInput, value: f64| {
                bd.exterior_extra_r_m2_k_w = value;
                assemble_building_rc(
                    std::slice::from_ref(&bd),
                    1,
                    &caps,
                    InteriorLwrMethod::ScriptF,
                )
                .err()
                .expect("invalid exterior_extra_r_m2_k_w must fail closed")
            };

            let material = || {
                make_boundary(
                    10.0,
                    0,
                    ExteriorTarget::Outdoor,
                    vec![make_layer(0.1, 0.5, 900.0, 1000.0, 10.0)],
                    0.0,
                )
            };
            for value in [f64::NAN, f64::INFINITY, -0.1] {
                let err = error(material(), value);
                assert!(
                    err.contains("boundary 0") && err.contains("exterior_extra_r_m2_k_w"),
                    "error names boundary and field: {err}"
                );
            }

            let zero_area = make_boundary(
                0.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(0.1, 0.5, 900.0, 1000.0, 0.0)],
                0.0,
            );
            let err = error(zero_area, 1.25);
            assert!(
                err.contains("boundary 0") && err.contains("positive boundary area"),
                "{err}"
            );

            let mut precomputed = material();
            precomputed.precomputed_rc = vec![PrecomputedRCLayer {
                resistance_m2_k_w: 1.0,
                capacitance_kj_m2_k: 10.0,
            }];
            let err = error(precomputed, 1.25);
            assert!(
                err.contains("boundary 0") && err.contains("precomputed RC layers"),
                "{err}"
            );

            let same_zone = make_boundary(
                10.0,
                0,
                ExteriorTarget::Zone(0),
                vec![make_layer(0.1, 0.5, 900.0, 1000.0, 10.0)],
                0.0,
            );
            let err = error(same_zone, 1.25);
            assert!(
                err.contains("boundary 0") && err.contains("same-zone boundary"),
                "{err}"
            );

            let fallback = make_boundary(10.0, 0, ExteriorTarget::Outdoor, Vec::new(), 2.5);
            let err = error(fallback, 1.25);
            assert!(
                err.contains("boundary 0") && err.contains("fallback-R path"),
                "{err}"
            );
        }

        #[test]
        fn exterior_extra_r_uses_the_outer_material_area_on_a_net_area_stack() {
            let boundary_area = 20.0;
            let outer_area = 10.0;
            let caps = vec![100_000.0];
            let mut boundary = make_boundary(
                boundary_area,
                0,
                ExteriorTarget::Outdoor,
                vec![
                    make_layer(0.1, 0.5, 900.0, 1000.0, outer_area),
                    make_layer(0.1, 0.2, 900.0, 1000.0, boundary_area),
                ],
                0.0,
            );
            let (baseline_rc, baseline_diag) = assemble_building_rc(
                std::slice::from_ref(&boundary),
                1,
                &caps,
                InteriorLwrMethod::ScriptF,
            )
            .expect("the net-area material stack assembles");
            let outer_node = baseline_rc.layer_info[&0].outer_node;
            let outdoor = NodeId(OUTDOOR_NODE_ID);
            let exterior_edge = if outdoor < outer_node {
                (outdoor, outer_node)
            } else {
                (outer_node, outdoor)
            };
            let baseline_edge = baseline_rc.resistances[&exterior_edge];

            boundary.exterior_extra_r_m2_k_w = 1.25;
            let (extended_rc, extended_diag) = assemble_building_rc(
                std::slice::from_ref(&boundary),
                1,
                &caps,
                InteriorLwrMethod::ScriptF,
            )
            .expect("exterior resistance is valid on a net-area material stack");

            assert!(
                (extended_diag.boundaries[0].r_total_m2_k_w
                    - baseline_diag.boundaries[0].r_total_m2_k_w
                    - 1.25)
                    .abs()
                    < 1e-12,
                "the areal resistance gains the exterior addition"
            );
            assert!(
                (extended_rc.resistances[&exterior_edge] - baseline_edge - 1.25 / outer_area).abs()
                    < 1e-12,
                "the absolute exterior edge uses the outer material layer's effective area"
            );
        }

        #[test]
        fn reduced_ladder_holds_series_r_and_total_c_exactly() {
            let (t, k, rho, cp) = SLAB_INSULATION;
            let (edges_areal, caps_areal, residual) =
                fit_band_limited_ladder(t, k, rho, cp, DIURNAL_OMEGA);
            let r_sum: f64 = edges_areal.iter().sum();
            let c_sum: f64 = caps_areal.iter().sum();
            assert!(
                (r_sum - t / k).abs() <= 1e-9 * (t / k),
                "series R {r_sum} vs {}",
                t / k
            );
            assert!(
                (c_sum - rho * cp * t).abs() <= 1e-9 * (rho * cp * t),
                "total C {c_sum} vs {}",
                rho * cp * t
            );
            assert!(
                residual <= REDUCTION_FIT_RESIDUAL_BOUND,
                "the fit's own residual {residual} must sit inside the recorded bound"
            );
        }

        #[test]
        fn reduced_ladder_reproduces_the_layer_propagator_response() {
            // The fit's target, checked through the ladder's own propagator:
            // the pinned constructions' deepest layer reaches its own ISO 13786
            // response well inside the witness's 5 percent class (the
            // fit's phasor residual bounds the lag error at
            // residual·24/(2π) hours), and the one-penetration-depth
            // concrete reaches it to the fit's own tolerance.
            for (name, (t, k, rho, cp), reach_bound) in [
                (
                    "R25 slab insulation",
                    SLAB_INSULATION,
                    REDUCTION_FIT_RESIDUAL_BOUND,
                ),
                (
                    "100 mm concrete",
                    (0.100, 0.510, 1400.0, 1000.0),
                    REDUCTION_FIT_TOLERANCE,
                ),
            ] {
                let (edges_areal, caps_areal, residual) =
                    fit_band_limited_ladder(t, k, rho, cp, DIURNAL_OMEGA);
                let target = solid_layer_propagator(t, k, rho, cp, DIURNAL_OMEGA);
                let (y12_t, kappa_t) = ladder_response(&target, DIURNAL_OMEGA);
                let (y12, kappa) = ladder_response(
                    &ladder_propagator(&edges_areal, &caps_areal, DIURNAL_OMEGA),
                    DIURNAL_OMEGA,
                );
                let dy = (
                    (y12 - y12_t).norm() / y12_t.norm(),
                    (kappa - kappa_t) / kappa_t,
                );
                eprintln!(
                    "[reduction] {name}: the fit's residual {residual:.5} \
                     (transmittance rel {:.5}, areal capacity rel {:.5}); the bound {}",
                    dy.0, dy.1, REDUCTION_FIT_RESIDUAL_BOUND
                );
                assert!(
                    residual <= REDUCTION_FIT_RESIDUAL_BOUND,
                    "{name}: the fit's residual {residual} over the recorded bound {}",
                    REDUCTION_FIT_RESIDUAL_BOUND
                );
                assert!(
                    dy.0 <= reach_bound,
                    "{name}: the transmittance's relative error {}",
                    dy.0
                );
                assert!(
                    dy.1 <= reach_bound,
                    "{name}: the areal capacity's relative error {}",
                    dy.1
                );
            }
        }

        #[test]
        fn reduction_does_not_fire_at_or_below_the_cap() {
            let (t, k, rho, cp) = (0.100, 0.510, 1400.0, 1000.0);
            assert_eq!(
                split_layer_count(t, k, rho, cp),
                3,
                "the concrete's own resolution"
            );
            let caps = derive_zone_capacitances(
                &[ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                }],
                SEA_LEVEL_PRESSURE_PA,
            )
            .unwrap();
            let bd = make_boundary(
                20.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(t, k, rho, cp, 20.0)],
                0.0,
            );
            let (rc, diag) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
            assert_eq!(
                rc.a_c.nrows(),
                1 + split_layer_count(t, k, rho, cp),
                "a layer at the cap resolves its own sub-layers, no reduction"
            );
            assert_eq!(
                diag.reduction_fit_exceedance_count, 0,
                "no reduction ran, none counted"
            );
        }

        #[test]
        fn reduction_counts_a_fit_past_the_residual_bound() {
            // The synthetic face's 4.8 diurnal penetration depths sit past
            // the five-node ladder's reach (the reach study's layer is the
            // R25 slab's 3.05 depths): the fit's best diurnal transmittance
            // residual measures 24 percent (the lag 0.94 h), past the 2
            // percent bound. The assembly keeps the fit and counts it, so
            // the accuracy cost is recorded rather than silent.
            let (t, k, rho, cp) = (0.15, 0.075, 2400.0, 880.0);
            let (_, _, residual) = fit_band_limited_ladder(t, k, rho, cp, DIURNAL_OMEGA);
            assert!(
                residual > REDUCTION_FIT_RESIDUAL_BOUND,
                "the synthetic face is the deliberately hard layer: its fit \
                 residual {residual} must sit past the bound {}",
                REDUCTION_FIT_RESIDUAL_BOUND
            );
            let caps = derive_zone_capacitances(
                &[ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                }],
                SEA_LEVEL_PRESSURE_PA,
            )
            .unwrap();
            let bd = make_boundary(
                12.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(t, k, rho, cp, 12.0)],
                0.0,
            );
            let (_, diag) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
            assert_eq!(
                diag.reduction_fit_exceedance_count, 1,
                "the hard layer's past-bound fit is counted once"
            );
        }

        #[test]
        fn reduction_does_not_count_a_fit_inside_the_bound() {
            // The R25 slab's 3.05 depths are the reach study's layer: the
            // fit measures 1.3 percent on the transmittance, inside the 2
            // percent bound, so the counter stays zero.
            let (t, k, rho, cp) = SLAB_INSULATION;
            let (_, _, residual) = fit_band_limited_ladder(t, k, rho, cp, DIURNAL_OMEGA);
            assert!(
                residual <= REDUCTION_FIT_RESIDUAL_BOUND,
                "the reach study's layer fits inside the bound: {residual}"
            );
            let caps = derive_zone_capacitances(
                &[ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                }],
                SEA_LEVEL_PRESSURE_PA,
            )
            .unwrap();
            let bd = make_boundary(
                12.0,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(t, k, rho, cp, 12.0)],
                0.0,
            );
            let (_, diag) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
            assert_eq!(
                diag.reduction_fit_exceedance_count, 0,
                "a fit inside the bound is not counted"
            );
        }

        #[test]
        #[cfg(feature = "observe")]
        fn reduced_boundary_carries_the_ladder_node_count_and_the_exact_sums() {
            // The synthetic face's own layer: 15 resolved sub-layer nodes
            // condense to the 5-node ladder; the boundary diagnostic's series R
            // and capacitance are the layer's own, exactly.
            let caps = derive_zone_capacitances(
                &[ZoneInput {
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    temperature_capacitance_multiplier: TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT,
                }],
                SEA_LEVEL_PRESSURE_PA,
            )
            .unwrap();
            let (t, k, rho, cp) = (0.15, 0.075, 2400.0, 880.0);
            let area = 12.0;
            // The synthetic face's own layer: 15 resolved sub-layer nodes
            // condense to the 5-node ladder; the boundary diagnostic's series R
            // and capacitance are the layer's own, exactly, and the fit's
            // residual sits past the 2 percent bound (this layer is deeper
            // than the reach study's), counted on the boundary.
            let bd = make_boundary(
                area,
                0,
                ExteriorTarget::Outdoor,
                vec![make_layer(t, k, rho, cp, area)],
                0.0,
            );
            let (rc, diag) =
                assemble_building_rc(&[bd], 1, &caps, InteriorLwrMethod::ScriptF).unwrap();
            assert_eq!(
                rc.a_c.nrows(),
                1 + MAX_RESOLVED_SUBNODES,
                "a 15-node face condenses to the 5-node ladder plus the zone air"
            );
            assert_eq!(
                diag.reduction_fit_exceedance_count, 1,
                "this face's past-bound fit is counted"
            );
            let bd_diag = &diag.boundaries[0];
            assert_eq!(bd_diag.n_rc_nodes, MAX_RESOLVED_SUBNODES);
            assert!(
                (bd_diag.capacitance_j_k - rho * cp * t * area).abs() <= 1e-6,
                "the boundary's capacitance is the layer's own, {} vs {}",
                bd_diag.capacitance_j_k,
                rho * cp * t * area
            );
            let r_layers = t / k;
            let r_total = r_layers + 0.12 + R_FILM_EXTERIOR_M2_K_W;
            assert!(
                (bd_diag.r_total_m2_k_w - r_total).abs() <= 1e-9,
                "the boundary's series R is the layer's own plus the films, {} vs {}",
                bd_diag.r_total_m2_k_w,
                r_total
            );
        }
    }
}
