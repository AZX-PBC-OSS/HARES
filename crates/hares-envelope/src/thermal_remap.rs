//! Conservative finite-volume thermal node preservation across envelope changes.
//!
//! When a live envelope retrofit changes the RC sub-node discretization or
//! renumbers global [`NodeId`]s, copying temperatures by index either corrupts
//! physical nodes or violates energy conservation. This module provides the
//! non-serialized provenance descriptors and remap kernels that preserve:
//!
//! - zone air temperatures bit-for-bit by [`ZoneId`];
//! - every boundary chain whose node count and capacitance sequence are
//!   bitwise unchanged, regardless of global node renumbering;
//! - exact First-Law energy closure and the strict Discrete Maximum Principle
//!   on every changed chain, via a cumulative-capacitance coordinate in
//!   `[0, 1]` with minmod-limited, mean-zero piecewise-linear reconstruction
//!   and exact analytical finite-volume overlap integration (Dukowicz and
//!   Kodis 1987; Van Leer 1979);
//! - forcing input columns (`last_u` / `floor_buoyancy_pre_u`) bit-for-bit by
//!   semantic channel key across reordered input layouts.
//!
//! All arithmetic uses elementary `+`, `-`, `*`, `/`, `min`, `max`, and `abs`
//! operations with no platform math library calls, and every invalid input
//! fails closed with a typed [`ThermalRemapError`].

use std::collections::{BTreeMap, HashSet};

use hares_physics::kiva_2d::FoundationFace;
use hares_types::ZoneId;
use thiserror::Error;

use crate::NodeId;
use crate::boundary_rc::depth_mm_key;

/// Absolute floor of the energy-closure tolerance (J).
pub const MIN_ENERGY_CLOSURE_TOLERANCE_J: f64 = 1.0e-6;
/// Relative energy-closure tolerance multiplier on `f64::EPSILON`.
pub const ENERGY_CLOSURE_RELATIVE_EPSILONS: f64 = 8.0;
/// Relative capacitance mismatch tolerance allowed for a split or merged
/// chain (dimensionless). Real mass is conserved; this only admits summation
/// rounding from dividing one physical capacitance into sub-node cells.
const CAPACITANCE_MATCH_RELATIVE_TOLERANCE: f64 = 4.0 * f64::EPSILON;

/// The energy closure tolerance for a given absolute energy scale (J).
///
/// Returns `max(1e-6 J, 8 * f64::EPSILON * absolute_energy_scale_j)`.
#[must_use]
pub fn energy_closure_tolerance_j(absolute_energy_scale_j: f64) -> f64 {
    MIN_ENERGY_CLOSURE_TOLERANCE_J
        .max(ENERGY_CLOSURE_RELATIVE_EPSILONS * f64::EPSILON * absolute_energy_scale_j)
}

/// Which exposed face of a boundary node chain an anchor belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChainEndpoint {
    /// The chain's start face (the first node's exterior or start side).
    Start,
    /// The chain's end face (the last node's interior or end side).
    End,
}

/// One capacitated node of a boundary RC chain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainNode {
    /// Global node identity used for duplicate validation. Remapping does not
    /// require old and new IDs to match.
    pub node_id: NodeId,
    /// Row index of this node in the owning solver's state vector.
    pub state_index: usize,
    /// Thermal capacitance (J/K); strictly positive and finite.
    pub capacitance_j_k: f64,
}

/// Semantic provenance for one boundary layer's RC node chain.
///
/// The chain is ordered from its start face (`eta = 0`) to its end face
/// (`eta = 1`), with cell widths measured in cumulative capacitance. Anchors
/// are old solved surface or ground temperatures at the exposed faces when
/// available. A missing anchor is an adiabatic or unavailable boundary and
/// contributes zero slope; zone air is never substituted for an anchor.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundaryNodeChain {
    /// Index of the owning boundary in the assembled envelope.
    pub boundary_idx: usize,
    /// Index of this layer chain within the boundary.
    pub layer_idx: usize,
    /// Chain nodes in spatial order from start face to end face.
    pub nodes: Vec<ChainNode>,
    /// Old start-face surface/ground temperature (C), when available.
    pub start_anchor_temp_c: Option<f64>,
    /// Old end-face surface/ground temperature (C), when available.
    pub end_anchor_temp_c: Option<f64>,
}

/// Zone air node provenance for one solver layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ZoneAirSlot {
    /// Stable zone identity the air node belongs to.
    pub zone_id: ZoneId,
    /// Row index of the zone air temperature in the solver state vector.
    pub state_index: usize,
}

/// Provenance of a solver state vector across a topology change.
///
/// Every state row must be claimed exactly once by a zone-air slot or chain
/// node so no thermal node can be omitted from preservation and closure checks.
#[derive(Clone, Debug, PartialEq)]
pub struct ThermalStateProvenance {
    /// Length of the state vector described by this provenance.
    pub state_len: usize,
    /// Zone air nodes keyed by stable [`ZoneId`].
    pub zone_air: Vec<ZoneAirSlot>,
    /// Boundary layer node chains keyed by `(boundary_idx, layer_idx)`.
    pub chains: Vec<BoundaryNodeChain>,
}

/// Exact energy-closure measurement for a remapped chain or the whole layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnergyClosure {
    /// Compensated-sum stored thermal energy before the remap (J).
    pub old_energy_j: f64,
    /// Compensated-sum stored thermal energy after the remap (J).
    pub new_energy_j: f64,
    /// Source-side `sum |C_i * T_i|` (J).
    pub absolute_energy_scale_j: f64,
    /// Closure tolerance `max(1e-6 J, 8 * f64::EPSILON * scale)` (J).
    pub tolerance_j: f64,
}

impl EnergyClosure {
    /// Magnitude of the stored-energy change (J).
    #[must_use]
    pub fn residual_j(&self) -> f64 {
        (self.old_energy_j - self.new_energy_j).abs()
    }

    /// Whether the residual lies within [`EnergyClosure::tolerance_j`].
    #[must_use]
    pub fn is_within_tolerance(&self) -> bool {
        self.residual_j() <= self.tolerance_j
    }
}

/// How one boundary chain was transferred to the new layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChainRemapMode {
    /// Same node count and bitwise-identical capacitances: temperatures copied
    /// bit-for-bit without reconstruction.
    BitwiseCopy,
    /// Changed discretization: conservative MUSCL remap in cumulative
    /// capacitance coordinates.
    MusclRemap,
}

/// Per-chain outcome of a thermal state remap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainRemapReport {
    /// Boundary index of the remapped chain.
    pub boundary_idx: usize,
    /// Layer index of the remapped chain.
    pub layer_idx: usize,
    /// Whether the chain was copied bit-for-bit or MUSCL remapped.
    pub mode: ChainRemapMode,
    /// The chain's compensated energy-closure measurement.
    pub energy_closure: EnergyClosure,
}

/// Observable outcome of a thermal state remap.
#[derive(Clone, Debug, PartialEq)]
pub struct ThermalRemapReport {
    /// Per-chain closure records in ascending `(boundary_idx, layer_idx)`
    /// order.
    pub chains: Vec<ChainRemapReport>,
    /// Compensated energy closure summed across every boundary chain.
    pub global_energy_closure: EnergyClosure,
}

/// A fully remapped thermal state vector and its closure report.
#[derive(Clone, Debug, PartialEq)]
pub struct RemappedThermalState {
    /// New solver state vector.
    pub state: Vec<f64>,
    /// Closure and copy-mode report for every boundary chain.
    pub report: ThermalRemapReport,
}

/// Typed failure conditions of the thermal remap kernels.
#[derive(Clone, Debug, Error, PartialEq)]
#[non_exhaustive]
pub enum ThermalRemapError {
    /// State vector length did not match its provenance `state_len`.
    #[error("thermal remap state length mismatch for {context}: expected {expected}, got {actual}")]
    StateLengthMismatch {
        /// Which state vector was checked.
        context: &'static str,
        /// Declared provenance length.
        expected: usize,
        /// Supplied vector length.
        actual: usize,
    },
    /// Two paired arrays had different lengths.
    #[error("thermal remap array length mismatch for {context}: expected {expected}, got {actual}")]
    ArrayLengthMismatch {
        /// Which array pair was checked.
        context: &'static str,
        /// Expected length.
        expected: usize,
        /// Supplied length.
        actual: usize,
    },
    /// A chain node carried a non-finite capacitance (J/K).
    #[error(
        "boundary {boundary_idx} layer {layer_idx} node {node_id:?} has non-finite capacitance \
         {value} J/K"
    )]
    NonFiniteCapacitance {
        /// Boundary index of the node.
        boundary_idx: usize,
        /// Layer index of the node.
        layer_idx: usize,
        /// Node identity.
        node_id: NodeId,
        /// Offending value.
        value: f64,
    },
    /// A chain node carried a zero or negative capacitance (J/K).
    #[error(
        "boundary {boundary_idx} layer {layer_idx} node {node_id:?} has non-positive \
         capacitance {value} J/K"
    )]
    NonPositiveCapacitance {
        /// Boundary index of the node.
        boundary_idx: usize,
        /// Layer index of the node.
        layer_idx: usize,
        /// Node identity.
        node_id: NodeId,
        /// Offending value.
        value: f64,
    },
    /// A boundary chain anchor was non-finite (C).
    #[error(
        "boundary {boundary_idx} layer {layer_idx} {endpoint:?} anchor temperature {value} C \
         is not finite"
    )]
    NonFiniteAnchor {
        /// Boundary index of the chain.
        boundary_idx: usize,
        /// Layer index of the chain.
        layer_idx: usize,
        /// Which face anchor was offending.
        endpoint: ChainEndpoint,
        /// Offending value.
        value: f64,
    },
    /// A chain node input temperature was non-finite (C).
    #[error(
        "boundary {boundary_idx} layer {layer_idx} node position {position} has non-finite \
         temperature {value} C"
    )]
    NonFiniteChainTemperature {
        /// Boundary index of the chain.
        boundary_idx: usize,
        /// Layer index of the chain.
        layer_idx: usize,
        /// Position of the offending node within the chain.
        position: usize,
        /// Offending value.
        value: f64,
    },
    /// A state-vector temperature was non-finite (C).
    #[error("state vector temperature at index {state_index} is not finite: {value} C")]
    NonFiniteStateTemperature {
        /// State row index of the offending value.
        state_index: usize,
        /// Offending value.
        value: f64,
    },
    /// A forcing input vector value was non-finite.
    #[error("{context} value at column {column} is not finite: {value}")]
    NonFiniteInputValue {
        /// Which forcing vector was checked.
        context: &'static str,
        /// Input column index.
        column: usize,
        /// Offending value.
        value: f64,
    },
    /// A standalone energy-closure capacitance was non-finite (J/K).
    #[error("{context} capacitance at position {position} is not finite: {value} J/K")]
    NonFiniteClosureCapacitance {
        /// Which closure array was checked.
        context: &'static str,
        /// Position in the array.
        position: usize,
        /// Offending value.
        value: f64,
    },
    /// A standalone energy-closure capacitance was zero or negative (J/K).
    #[error("{context} capacitance at position {position} is not positive: {value} J/K")]
    NonPositiveClosureCapacitance {
        /// Which closure array was checked.
        context: &'static str,
        /// Position in the array.
        position: usize,
        /// Offending value.
        value: f64,
    },
    /// A standalone energy-closure temperature was non-finite (C).
    #[error("{context} temperature at position {position} is not finite: {value} C")]
    NonFiniteClosureTemperature {
        /// Which closure array was checked.
        context: &'static str,
        /// Position in the array.
        position: usize,
        /// Offending value.
        value: f64,
    },
    /// Arithmetic overflowed or degenerated during a remap stage.
    #[error(
        "thermal remap produced a non-finite or degenerate result at {stage} \
         (boundary {boundary_idx:?}, layer {layer_idx:?})"
    )]
    NonFiniteResult {
        /// Boundary index when the stage belongs to one chain.
        boundary_idx: Option<usize>,
        /// Layer index when the stage belongs to one chain.
        layer_idx: Option<usize>,
        /// Remap stage that produced the result.
        stage: &'static str,
    },
    /// A boundary chain had zero nodes on either side of a remap.
    #[error(
        "boundary {boundary_idx} layer {layer_idx} chain node count cannot be remapped \
         from {old_count} to {new_count}"
    )]
    EmptyChain {
        /// Boundary index of the chain.
        boundary_idx: usize,
        /// Layer index of the chain.
        layer_idx: usize,
        /// Old chain node count.
        old_count: usize,
        /// New chain node count.
        new_count: usize,
    },
    /// Old and new chain descriptors named different boundaries or layers.
    #[error(
        "chain key mismatch: old boundary {old_boundary_idx} layer {old_layer_idx} vs new \
         boundary {new_boundary_idx} layer {new_layer_idx}"
    )]
    ChainKeyMismatch {
        /// Old boundary index.
        old_boundary_idx: usize,
        /// Old layer index.
        old_layer_idx: usize,
        /// New boundary index.
        new_boundary_idx: usize,
        /// New layer index.
        new_layer_idx: usize,
    },
    /// The same node identity appeared more than once in one layout.
    #[error("duplicate thermal node id {node_id:?}")]
    DuplicateNodeId {
        /// Duplicated node identity.
        node_id: NodeId,
    },
    /// The same zone identity appeared more than once in one layout.
    #[error("duplicate thermal zone id {zone_id:?}")]
    DuplicateZoneId {
        /// Duplicated zone identity.
        zone_id: ZoneId,
    },
    /// A zone from the old layout had no matching slot in the new layout.
    #[error("thermal zone {zone_id:?} is missing from the new provenance")]
    MissingZoneId {
        /// Missing zone identity.
        zone_id: ZoneId,
    },
    /// A zone in the new layout had no matching slot in the old layout.
    #[error("thermal zone {zone_id:?} is unexpected in the new provenance")]
    UnexpectedZoneId {
        /// Unexpected zone identity.
        zone_id: ZoneId,
    },
    /// The same chain key appeared more than once in one layout.
    #[error("duplicate thermal chain key ({boundary_idx}, {layer_idx})")]
    DuplicateChainKey {
        /// Duplicated boundary index.
        boundary_idx: usize,
        /// Duplicated layer index.
        layer_idx: usize,
    },
    /// An old boundary chain had no matching chain in the new layout.
    #[error("thermal chain ({boundary_idx}, {layer_idx}) is missing from the new provenance")]
    MissingChain {
        /// Missing boundary index.
        boundary_idx: usize,
        /// Missing layer index.
        layer_idx: usize,
    },
    /// A new boundary chain had no matching chain in the old layout.
    #[error("thermal chain ({boundary_idx}, {layer_idx}) is unexpected in the new provenance")]
    UnexpectedChain {
        /// Unexpected boundary index.
        boundary_idx: usize,
        /// Unexpected layer index.
        layer_idx: usize,
    },
    /// A state row index fell outside the declared state vector.
    #[error("{context} state index {state_index} is out of bounds for state length {state_len}")]
    StateIndexOutOfBounds {
        /// Which provenance entry was checked.
        context: &'static str,
        /// Offending state row index.
        state_index: usize,
        /// Declared state vector length.
        state_len: usize,
    },
    /// Two provenance entries claimed the same state row.
    #[error("state row index {state_index} is claimed by more than one provenance entry")]
    DuplicateStateIndex {
        /// Duplicated state row index.
        state_index: usize,
    },
    /// A state row had no zone-air or chain-node provenance.
    #[error("thermal state row {state_index} has no provenance in {context}")]
    UnmappedStateIndex {
        /// Which provenance layout omitted the row.
        context: &'static str,
        /// Unmapped state row index.
        state_index: usize,
    },
    /// Old and new chain total capacitances disagreed beyond summation
    /// rounding.
    #[error(
        "boundary {boundary_idx} layer {layer_idx} total capacitance changed from \
         {old_total_j_k} to {new_total_j_k} J/K"
    )]
    CapacitanceMismatch {
        /// Boundary index of the chain.
        boundary_idx: usize,
        /// Layer index of the chain.
        layer_idx: usize,
        /// Old compensated total capacitance (J/K).
        old_total_j_k: f64,
        /// New compensated total capacitance (J/K).
        new_total_j_k: f64,
    },
    /// Per-chain energy closure exceeded its tolerance.
    #[error(
        "boundary {boundary_idx} layer {layer_idx} energy closure breach: old {old_energy_j} J, \
         new {new_energy_j} J, tolerance {tolerance_j} J"
    )]
    ChainEnergyClosureBreach {
        /// Boundary index of the chain.
        boundary_idx: usize,
        /// Layer index of the chain.
        layer_idx: usize,
        /// Old compensated stored energy (J).
        old_energy_j: f64,
        /// New compensated stored energy (J).
        new_energy_j: f64,
        /// Applied closure tolerance (J).
        tolerance_j: f64,
    },
    /// Global energy closure exceeded its tolerance.
    #[error(
        "thermal energy closure breach: old {old_energy_j} J, new {new_energy_j} J, \
         tolerance {tolerance_j} J"
    )]
    EnergyClosureBreach {
        /// Old compensated stored energy (J).
        old_energy_j: f64,
        /// New compensated stored energy (J).
        new_energy_j: f64,
        /// Applied closure tolerance (J).
        tolerance_j: f64,
    },
    /// The same input channel key appeared more than once in one layout.
    #[error("duplicate thermal input provenance key {key:?}")]
    DuplicateInputKey {
        /// Duplicated channel key.
        key: ThermalInputKey,
    },
    /// An old input channel key had no matching channel in the new layout.
    #[error("thermal input channel {key:?} is missing from the new provenance")]
    MissingInputChannel {
        /// Missing channel key.
        key: ThermalInputKey,
    },
    /// A new input channel key had no matching channel in the old layout.
    #[error("thermal input channel {key:?} is unexpected in the new provenance")]
    UnexpectedInputChannel {
        /// Unexpected channel key.
        key: ThermalInputKey,
    },
    /// An input channel named a column outside its declared input vector.
    #[error("thermal input column {column} is out of bounds for input length {input_len}")]
    InputColumnOutOfBounds {
        /// Offending column index.
        column: usize,
        /// Declared input vector length.
        input_len: usize,
    },
    /// An input column had no provenance key in one layout.
    #[error("thermal input column {column} has no provenance key")]
    UnmappedInputColumn {
        /// Unmapped column index.
        column: usize,
    },
    /// One old column was mapped to more than one new column.
    #[error(
        "old input column {old_column} splits across new columns {first_new_column} and \
         {second_new_column}"
    )]
    InputColumnSplit {
        /// Old column shared by the conflicting keys.
        old_column: usize,
        /// First mapped new column.
        first_new_column: usize,
        /// Conflicting mapped new column.
        second_new_column: usize,
    },
    /// Two old columns were merged into one new column.
    #[error(
        "new input column {new_column} merges old columns {first_old_column} and \
         {second_old_column}"
    )]
    InputColumnMerge {
        /// New column shared by the conflicting old columns.
        new_column: usize,
        /// First mapped old column.
        first_old_column: usize,
        /// Conflicting mapped old column.
        second_old_column: usize,
    },
}

// -- Deterministic compensated summation ------------------------------------

/// Neumaier compensated summation accumulator.
#[derive(Clone, Copy, Debug, Default)]
struct NeumaierSum {
    sum: f64,
    compensation: f64,
}

impl NeumaierSum {
    #[inline]
    fn add(&mut self, value: f64) {
        let next = self.sum + value;
        if self.sum.abs() >= value.abs() {
            self.compensation += (self.sum - next) + value;
        } else {
            self.compensation += (value - next) + self.sum;
        }
        self.sum = next;
    }

    #[inline]
    fn total(self) -> f64 {
        self.sum + self.compensation
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct EnergyAccumulator {
    energy: NeumaierSum,
    absolute: NeumaierSum,
}

impl EnergyAccumulator {
    fn add_node(&mut self, capacitance_j_k: f64, temperature_c: f64) {
        let product = capacitance_j_k * temperature_c;
        self.energy.add(product);
        self.absolute.add(product.abs());
    }
}

fn closure_from_accumulators(
    old_energy: NeumaierSum,
    old_absolute: NeumaierSum,
    new_energy: NeumaierSum,
    new_absolute: NeumaierSum,
) -> Result<EnergyClosure, ThermalRemapError> {
    let old_energy_j = old_energy.total();
    let new_energy_j = new_energy.total();
    let absolute_energy_scale_j = old_absolute.total();
    if !old_energy_j.is_finite()
        || !new_energy_j.is_finite()
        || !absolute_energy_scale_j.is_finite()
        || !new_absolute.total().is_finite()
    {
        return Err(ThermalRemapError::NonFiniteResult {
            boundary_idx: None,
            layer_idx: None,
            stage: "energy accumulation",
        });
    }
    let tolerance_j = energy_closure_tolerance_j(absolute_energy_scale_j);
    let closure = EnergyClosure {
        old_energy_j,
        new_energy_j,
        absolute_energy_scale_j,
        tolerance_j,
    };
    if !closure.is_within_tolerance() {
        return Err(ThermalRemapError::EnergyClosureBreach {
            old_energy_j,
            new_energy_j,
            tolerance_j,
        });
    }
    Ok(closure)
}

/// Verify First-Law energy closure between two node temperature sets.
///
/// Both sides use deterministic Neumaier compensated summation and must close
/// within `max(1e-6 J, 8 * f64::EPSILON * sum |C_i * T_i|)`.
///
/// # Errors
///
/// [`ThermalRemapError`] for length mismatches, non-positive or non-finite
/// capacitances, non-finite temperatures, non-finite accumulation, or an
/// [`ThermalRemapError::EnergyClosureBreach`].
pub fn verify_energy_closure(
    old_capacitances_j_k: &[f64],
    old_temperatures_c: &[f64],
    new_capacitances_j_k: &[f64],
    new_temperatures_c: &[f64],
) -> Result<EnergyClosure, ThermalRemapError> {
    if old_capacitances_j_k.len() != old_temperatures_c.len() {
        return Err(ThermalRemapError::ArrayLengthMismatch {
            context: "old energy closure arrays",
            expected: old_capacitances_j_k.len(),
            actual: old_temperatures_c.len(),
        });
    }
    if new_capacitances_j_k.len() != new_temperatures_c.len() {
        return Err(ThermalRemapError::ArrayLengthMismatch {
            context: "new energy closure arrays",
            expected: new_capacitances_j_k.len(),
            actual: new_temperatures_c.len(),
        });
    }
    validate_plain_capacitances(old_capacitances_j_k, "old energy closure")?;
    validate_plain_capacitances(new_capacitances_j_k, "new energy closure")?;
    validate_plain_temperatures(old_temperatures_c, "old energy closure")?;
    validate_plain_temperatures(new_temperatures_c, "new energy closure")?;
    let old_energy = accumulate_plain(old_capacitances_j_k, old_temperatures_c);
    let new_energy = accumulate_plain(new_capacitances_j_k, new_temperatures_c);
    closure_from_accumulators(
        old_energy.energy,
        old_energy.absolute,
        new_energy.energy,
        new_energy.absolute,
    )
}

fn validate_plain_capacitances(
    capacitances_j_k: &[f64],
    context: &'static str,
) -> Result<(), ThermalRemapError> {
    for (position, &capacitance_j_k) in capacitances_j_k.iter().enumerate() {
        if !capacitance_j_k.is_finite() {
            return Err(ThermalRemapError::NonFiniteClosureCapacitance {
                context,
                position,
                value: capacitance_j_k,
            });
        }
        if capacitance_j_k <= 0.0 {
            return Err(ThermalRemapError::NonPositiveClosureCapacitance {
                context,
                position,
                value: capacitance_j_k,
            });
        }
    }
    Ok(())
}

fn validate_plain_temperatures(
    temperatures_c: &[f64],
    context: &'static str,
) -> Result<(), ThermalRemapError> {
    for (position, &temperature_c) in temperatures_c.iter().enumerate() {
        if !temperature_c.is_finite() {
            return Err(ThermalRemapError::NonFiniteClosureTemperature {
                context,
                position,
                value: temperature_c,
            });
        }
    }
    Ok(())
}

fn accumulate_plain(capacitances_j_k: &[f64], temperatures_c: &[f64]) -> EnergyAccumulator {
    let mut accumulator = EnergyAccumulator::default();
    for (&capacitance_j_k, &temperature_c) in capacitances_j_k.iter().zip(temperatures_c.iter()) {
        accumulator.add_node(capacitance_j_k, temperature_c);
    }
    accumulator
}

// -- Chain remap ------------------------------------------------------------

fn validate_chain_geometry(chain: &BoundaryNodeChain) -> Result<(), ThermalRemapError> {
    for (endpoint, anchor) in [
        (ChainEndpoint::Start, chain.start_anchor_temp_c),
        (ChainEndpoint::End, chain.end_anchor_temp_c),
    ] {
        if let Some(value) = anchor
            && !value.is_finite()
        {
            return Err(ThermalRemapError::NonFiniteAnchor {
                boundary_idx: chain.boundary_idx,
                layer_idx: chain.layer_idx,
                endpoint,
                value,
            });
        }
    }
    let mut node_ids = HashSet::with_capacity(chain.nodes.len());
    for node in &chain.nodes {
        if !node.capacitance_j_k.is_finite() {
            return Err(ThermalRemapError::NonFiniteCapacitance {
                boundary_idx: chain.boundary_idx,
                layer_idx: chain.layer_idx,
                node_id: node.node_id,
                value: node.capacitance_j_k,
            });
        }
        if node.capacitance_j_k <= 0.0 {
            return Err(ThermalRemapError::NonPositiveCapacitance {
                boundary_idx: chain.boundary_idx,
                layer_idx: chain.layer_idx,
                node_id: node.node_id,
                value: node.capacitance_j_k,
            });
        }
        if !node_ids.insert(node.node_id) {
            return Err(ThermalRemapError::DuplicateNodeId {
                node_id: node.node_id,
            });
        }
    }
    Ok(())
}

fn compensated_capacitance_total(chain: &BoundaryNodeChain) -> f64 {
    let mut sum = NeumaierSum::default();
    for node in &chain.nodes {
        sum.add(node.capacitance_j_k);
    }
    sum.total()
}

fn cumulative_eta_bounds(chain: &BoundaryNodeChain, total_j_k: f64) -> Vec<f64> {
    let mut bounds = Vec::with_capacity(chain.nodes.len() + 1);
    bounds.push(0.0);
    let mut running = NeumaierSum::default();
    for node in &chain.nodes {
        running.add(node.capacitance_j_k);
        bounds.push(running.total() / total_j_k);
    }
    bounds
}

#[inline]
fn minmod(left: f64, right: f64) -> f64 {
    if left > 0.0 && right > 0.0 {
        left.min(right)
    } else if left < 0.0 && right < 0.0 {
        left.max(right)
    } else {
        0.0
    }
}

fn identical_capacitance_sequence(old: &BoundaryNodeChain, new: &BoundaryNodeChain) -> bool {
    old.nodes.len() == new.nodes.len()
        && old
            .nodes
            .iter()
            .zip(new.nodes.iter())
            .all(|(old_node, new_node)| {
                old_node.capacitance_j_k.to_bits() == new_node.capacitance_j_k.to_bits()
            })
}

fn remap_chain_inner(
    old_chain: &BoundaryNodeChain,
    old_temperatures_c: &[f64],
    new_chain: &BoundaryNodeChain,
) -> Result<(Vec<f64>, ChainRemapMode, EnergyClosure), ThermalRemapError> {
    validate_chain_geometry(old_chain)?;
    validate_chain_geometry(new_chain)?;
    if old_chain.boundary_idx != new_chain.boundary_idx
        || old_chain.layer_idx != new_chain.layer_idx
    {
        return Err(ThermalRemapError::ChainKeyMismatch {
            old_boundary_idx: old_chain.boundary_idx,
            old_layer_idx: old_chain.layer_idx,
            new_boundary_idx: new_chain.boundary_idx,
            new_layer_idx: new_chain.layer_idx,
        });
    }
    if old_temperatures_c.len() != old_chain.nodes.len() {
        return Err(ThermalRemapError::ArrayLengthMismatch {
            context: "old chain temperatures",
            expected: old_chain.nodes.len(),
            actual: old_temperatures_c.len(),
        });
    }
    for (position, &temperature_c) in old_temperatures_c.iter().enumerate() {
        if !temperature_c.is_finite() {
            return Err(ThermalRemapError::NonFiniteChainTemperature {
                boundary_idx: old_chain.boundary_idx,
                layer_idx: old_chain.layer_idx,
                position,
                value: temperature_c,
            });
        }
    }
    if old_chain.nodes.is_empty() || new_chain.nodes.is_empty() {
        return Err(ThermalRemapError::EmptyChain {
            boundary_idx: old_chain.boundary_idx,
            layer_idx: old_chain.layer_idx,
            old_count: old_chain.nodes.len(),
            new_count: new_chain.nodes.len(),
        });
    }

    let old_total = compensated_capacitance_total(old_chain);
    let new_total = compensated_capacitance_total(new_chain);
    if !old_total.is_finite() || !new_total.is_finite() {
        return Err(ThermalRemapError::NonFiniteResult {
            boundary_idx: Some(old_chain.boundary_idx),
            layer_idx: Some(old_chain.layer_idx),
            stage: "chain capacitance sum",
        });
    }
    let capacitance_scale = old_total.abs().max(new_total.abs());
    if (old_total - new_total).abs() > CAPACITANCE_MATCH_RELATIVE_TOLERANCE * capacitance_scale {
        return Err(ThermalRemapError::CapacitanceMismatch {
            boundary_idx: old_chain.boundary_idx,
            layer_idx: old_chain.layer_idx,
            old_total_j_k: old_total,
            new_total_j_k: new_total,
        });
    }

    if identical_capacitance_sequence(old_chain, new_chain) {
        let new_temperatures_c = old_temperatures_c.to_vec();
        let closure = verify_chain_closure(
            old_chain,
            old_temperatures_c,
            new_chain,
            &new_temperatures_c,
        )?;
        return Ok((new_temperatures_c, ChainRemapMode::BitwiseCopy, closure));
    }

    let old_bounds = cumulative_eta_bounds(old_chain, old_total);
    let new_bounds = cumulative_eta_bounds(new_chain, new_total);
    let old_eta_widths: Vec<f64> = old_bounds
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect();
    let old_centers: Vec<f64> = old_bounds
        .windows(2)
        .map(|pair| 0.5 * (pair[0] + pair[1]))
        .collect();
    for &width in &old_eta_widths {
        if !width.is_finite() || width <= 0.0 {
            return Err(ThermalRemapError::NonFiniteResult {
                boundary_idx: Some(old_chain.boundary_idx),
                layer_idx: Some(old_chain.layer_idx),
                stage: "old cumulative-capacitance coordinate",
            });
        }
    }

    let mut slopes = Vec::with_capacity(old_chain.nodes.len());
    for index in 0..old_chain.nodes.len() {
        let temperature = old_temperatures_c[index];
        let width = old_eta_widths[index];
        let left_slope = if index == 0 {
            match old_chain.start_anchor_temp_c {
                Some(anchor) => (temperature - anchor) / (0.5 * width),
                None => 0.0,
            }
        } else {
            let distance = old_centers[index] - old_centers[index - 1];
            if !distance.is_finite() || distance <= 0.0 {
                return Err(ThermalRemapError::NonFiniteResult {
                    boundary_idx: Some(old_chain.boundary_idx),
                    layer_idx: Some(old_chain.layer_idx),
                    stage: "old cell center spacing",
                });
            }
            (temperature - old_temperatures_c[index - 1]) / distance
        };
        let right_slope = if index + 1 == old_chain.nodes.len() {
            match old_chain.end_anchor_temp_c {
                Some(anchor) => (anchor - temperature) / (0.5 * width),
                None => 0.0,
            }
        } else {
            let distance = old_centers[index + 1] - old_centers[index];
            if !distance.is_finite() || distance <= 0.0 {
                return Err(ThermalRemapError::NonFiniteResult {
                    boundary_idx: Some(old_chain.boundary_idx),
                    layer_idx: Some(old_chain.layer_idx),
                    stage: "old cell center spacing",
                });
            }
            (old_temperatures_c[index + 1] - temperature) / distance
        };
        let slope = minmod(left_slope, right_slope);
        if !slope.is_finite() {
            return Err(ThermalRemapError::NonFiniteResult {
                boundary_idx: Some(old_chain.boundary_idx),
                layer_idx: Some(old_chain.layer_idx),
                stage: "limited reconstruction slope",
            });
        }
        slopes.push(slope);
    }

    let mut source_min = old_temperatures_c[0];
    let mut source_max = old_temperatures_c[0];
    for &temperature in old_temperatures_c {
        source_min = source_min.min(temperature);
        source_max = source_max.max(temperature);
    }
    for anchor in [old_chain.start_anchor_temp_c, old_chain.end_anchor_temp_c]
        .into_iter()
        .flatten()
    {
        source_min = source_min.min(anchor);
        source_max = source_max.max(anchor);
    }

    let new_count = new_chain.nodes.len();
    let old_count = old_chain.nodes.len();
    let mut new_temperatures_c = Vec::with_capacity(new_count);
    let mut old_index = 0usize;
    for new_index in 0..new_count {
        // A linear reconstruction is integrated exactly by width times the
        // midpoint value over each overlap segment; accumulating those segment
        // integrals is exact for the piecewise-linear reconstruction.
        let new_low = new_bounds[new_index];
        let new_high = new_bounds[new_index + 1];
        let new_width = new_high - new_low;
        if !new_low.is_finite()
            || !new_high.is_finite()
            || !new_width.is_finite()
            || new_width <= 0.0
        {
            return Err(ThermalRemapError::NonFiniteResult {
                boundary_idx: Some(new_chain.boundary_idx),
                layer_idx: Some(new_chain.layer_idx),
                stage: "new cumulative-capacitance coordinate",
            });
        }
        while old_index < old_count && old_bounds[old_index + 1] <= new_low {
            old_index += 1;
        }
        let mut overlap_integral = NeumaierSum::default();
        let mut cursor = old_index;
        while cursor < old_count && old_bounds[cursor] < new_high {
            let low = new_low.max(old_bounds[cursor]);
            let high = new_high.min(old_bounds[cursor + 1]);
            if high > low {
                let width = high - low;
                let midpoint = 0.5 * (low + high);
                let value =
                    old_temperatures_c[cursor] + slopes[cursor] * (midpoint - old_centers[cursor]);
                if !value.is_finite() {
                    return Err(ThermalRemapError::NonFiniteResult {
                        boundary_idx: Some(new_chain.boundary_idx),
                        layer_idx: Some(new_chain.layer_idx),
                        stage: "reconstruction value",
                    });
                }
                overlap_integral.add(width * value);
            }
            if old_bounds[cursor + 1] <= new_high {
                cursor += 1;
            } else {
                break;
            }
        }
        old_index = cursor;
        let average = overlap_integral.total() / new_width;
        if !average.is_finite() {
            return Err(ThermalRemapError::NonFiniteResult {
                boundary_idx: Some(new_chain.boundary_idx),
                layer_idx: Some(new_chain.layer_idx),
                stage: "finite-volume overlap average",
            });
        }
        // Guard the last rounding bit of a convex average against the source
        // stencil bound; this never shifts a physically bounded result and is
        // not an energy-closure adjustment.
        let bounded = average.min(source_max).max(source_min);
        new_temperatures_c.push(bounded);
    }

    let closure = verify_chain_closure(
        old_chain,
        old_temperatures_c,
        new_chain,
        &new_temperatures_c,
    )?;
    Ok((new_temperatures_c, ChainRemapMode::MusclRemap, closure))
}

fn verify_chain_closure(
    old_chain: &BoundaryNodeChain,
    old_temperatures_c: &[f64],
    new_chain: &BoundaryNodeChain,
    new_temperatures_c: &[f64],
) -> Result<EnergyClosure, ThermalRemapError> {
    let mut old_energy = EnergyAccumulator::default();
    for (node, &temperature_c) in old_chain.nodes.iter().zip(old_temperatures_c.iter()) {
        old_energy.add_node(node.capacitance_j_k, temperature_c);
    }
    let mut new_energy = EnergyAccumulator::default();
    for (node, &temperature_c) in new_chain.nodes.iter().zip(new_temperatures_c.iter()) {
        new_energy.add_node(node.capacitance_j_k, temperature_c);
    }
    closure_from_accumulators(
        old_energy.energy,
        old_energy.absolute,
        new_energy.energy,
        new_energy.absolute,
    )
    .map_err(|error| match error {
        ThermalRemapError::EnergyClosureBreach {
            old_energy_j,
            new_energy_j,
            tolerance_j,
        } => ThermalRemapError::ChainEnergyClosureBreach {
            boundary_idx: old_chain.boundary_idx,
            layer_idx: old_chain.layer_idx,
            old_energy_j,
            new_energy_j,
            tolerance_j,
        },
        ThermalRemapError::NonFiniteResult { stage, .. } => ThermalRemapError::NonFiniteResult {
            boundary_idx: Some(old_chain.boundary_idx),
            layer_idx: Some(old_chain.layer_idx),
            stage,
        },
        other => other,
    })
}

/// Remap one boundary chain's node temperatures onto a new discretization.
///
/// Returns temperatures in `new_chain.nodes` order. A chain with identical
/// node count and bitwise-identical capacitances copies `old_temperatures_c`
/// bit-for-bit, regardless of node-ID renumbering. Any changed chain uses the
/// cumulative-capacitance MUSCL reconstruction and fails closed on a
/// capacitance-total mismatch or an energy closure breach.
///
/// # Errors
///
/// [`ThermalRemapError`] for non-finite values, non-positive capacitances,
/// empty chains, key mismatches, duplicate node IDs, unexplained total
/// capacitance mismatch, or an energy closure breach.
pub fn remap_boundary_chain(
    old_chain: &BoundaryNodeChain,
    old_temperatures_c: &[f64],
    new_chain: &BoundaryNodeChain,
) -> Result<Vec<f64>, ThermalRemapError> {
    remap_chain_inner(old_chain, old_temperatures_c, new_chain)
        .map(|(temperatures, _, _)| temperatures)
}

// -- State layout remap -----------------------------------------------------

fn validate_state_layout(
    provenance: &ThermalStateProvenance,
    context: &'static str,
) -> Result<(), ThermalRemapError> {
    let mut state_indices = HashSet::new();
    let mut zone_ids = HashSet::with_capacity(provenance.zone_air.len());
    for slot in &provenance.zone_air {
        if !zone_ids.insert(slot.zone_id) {
            return Err(ThermalRemapError::DuplicateZoneId {
                zone_id: slot.zone_id,
            });
        }
        if slot.state_index >= provenance.state_len {
            return Err(ThermalRemapError::StateIndexOutOfBounds {
                context: "zone air",
                state_index: slot.state_index,
                state_len: provenance.state_len,
            });
        }
        if !state_indices.insert(slot.state_index) {
            return Err(ThermalRemapError::DuplicateStateIndex {
                state_index: slot.state_index,
            });
        }
    }
    let mut chain_keys = HashSet::with_capacity(provenance.chains.len());
    let mut node_ids = HashSet::new();
    for chain in &provenance.chains {
        if !chain_keys.insert((chain.boundary_idx, chain.layer_idx)) {
            return Err(ThermalRemapError::DuplicateChainKey {
                boundary_idx: chain.boundary_idx,
                layer_idx: chain.layer_idx,
            });
        }
        validate_chain_geometry(chain)?;
        for node in &chain.nodes {
            if node.state_index >= provenance.state_len {
                return Err(ThermalRemapError::StateIndexOutOfBounds {
                    context: "chain node",
                    state_index: node.state_index,
                    state_len: provenance.state_len,
                });
            }
            if !state_indices.insert(node.state_index) {
                return Err(ThermalRemapError::DuplicateStateIndex {
                    state_index: node.state_index,
                });
            }
            if !node_ids.insert(node.node_id) {
                return Err(ThermalRemapError::DuplicateNodeId {
                    node_id: node.node_id,
                });
            }
        }
    }
    if state_indices.len() != provenance.state_len {
        for state_index in 0..provenance.state_len {
            if !state_indices.contains(&state_index) {
                return Err(ThermalRemapError::UnmappedStateIndex {
                    context,
                    state_index,
                });
            }
        }
    }
    Ok(())
}

fn validate_state_values(state: &[f64]) -> Result<(), ThermalRemapError> {
    for (state_index, &value) in state.iter().enumerate() {
        if !value.is_finite() {
            return Err(ThermalRemapError::NonFiniteStateTemperature { state_index, value });
        }
    }
    Ok(())
}

/// Remap a complete thermal state vector onto a new solver layout.
///
/// Zone air temperatures copy bit-for-bit by [`ZoneId`]; unchanged boundary
/// chains copy bit-for-bit regardless of node renumbering; changed chains are
/// conservatively remapped and verified per chain and globally. Every state row
/// must have zone-air or chain-node provenance in both layouts. The returned
/// state is complete only after every validation and closure check succeeds.
///
/// # Errors
///
/// [`ThermalRemapError`] for provenance mismatches, duplicate or missing
/// zone/chain/node identities, out-of-bounds state rows, non-finite values,
/// invalid chain transitions, capacitance mismatches, or energy closure
/// breaches.
pub fn remap_thermal_state(
    old_state: &[f64],
    old_provenance: &ThermalStateProvenance,
    new_provenance: &ThermalStateProvenance,
) -> Result<RemappedThermalState, ThermalRemapError> {
    if old_state.len() != old_provenance.state_len {
        return Err(ThermalRemapError::StateLengthMismatch {
            context: "old state",
            expected: old_provenance.state_len,
            actual: old_state.len(),
        });
    }
    validate_state_values(old_state)?;
    validate_state_layout(old_provenance, "old provenance")?;
    validate_state_layout(new_provenance, "new provenance")?;

    let mut old_zones: BTreeMap<ZoneId, usize> = BTreeMap::new();
    for slot in &old_provenance.zone_air {
        old_zones.insert(slot.zone_id, slot.state_index);
    }
    let mut new_zones: BTreeMap<ZoneId, usize> = BTreeMap::new();
    for slot in &new_provenance.zone_air {
        new_zones.insert(slot.zone_id, slot.state_index);
    }
    for zone_id in old_zones.keys() {
        if !new_zones.contains_key(zone_id) {
            return Err(ThermalRemapError::MissingZoneId { zone_id: *zone_id });
        }
    }
    for zone_id in new_zones.keys() {
        if !old_zones.contains_key(zone_id) {
            return Err(ThermalRemapError::UnexpectedZoneId { zone_id: *zone_id });
        }
    }

    let mut old_chains: BTreeMap<(usize, usize), &BoundaryNodeChain> = BTreeMap::new();
    for chain in &old_provenance.chains {
        old_chains.insert((chain.boundary_idx, chain.layer_idx), chain);
    }
    let mut new_chains: BTreeMap<(usize, usize), &BoundaryNodeChain> = BTreeMap::new();
    for chain in &new_provenance.chains {
        new_chains.insert((chain.boundary_idx, chain.layer_idx), chain);
    }
    for &(boundary_idx, layer_idx) in old_chains.keys() {
        if !new_chains.contains_key(&(boundary_idx, layer_idx)) {
            return Err(ThermalRemapError::MissingChain {
                boundary_idx,
                layer_idx,
            });
        }
    }
    for &(boundary_idx, layer_idx) in new_chains.keys() {
        if !old_chains.contains_key(&(boundary_idx, layer_idx)) {
            return Err(ThermalRemapError::UnexpectedChain {
                boundary_idx,
                layer_idx,
            });
        }
    }

    let mut state = vec![0.0; new_provenance.state_len];
    for (&zone_id, &old_index) in &old_zones {
        let new_index = new_zones[&zone_id];
        state[new_index] = old_state[old_index];
    }

    let mut chain_reports = Vec::with_capacity(old_chains.len());
    let mut global_old_energy = EnergyAccumulator::default();
    let mut global_new_energy = EnergyAccumulator::default();
    for (&(boundary_idx, layer_idx), &old_chain) in &old_chains {
        let new_chain = new_chains[&(boundary_idx, layer_idx)];
        let mut old_temperatures_c = Vec::with_capacity(old_chain.nodes.len());
        for node in &old_chain.nodes {
            let temperature_c = old_state[node.state_index];
            old_temperatures_c.push(temperature_c);
            global_old_energy.add_node(node.capacitance_j_k, temperature_c);
        }
        let (new_temperatures_c, mode, energy_closure) =
            remap_chain_inner(old_chain, &old_temperatures_c, new_chain)?;
        for (node, &temperature_c) in new_chain.nodes.iter().zip(new_temperatures_c.iter()) {
            state[node.state_index] = temperature_c;
            global_new_energy.add_node(node.capacitance_j_k, temperature_c);
        }
        chain_reports.push(ChainRemapReport {
            boundary_idx,
            layer_idx,
            mode,
            energy_closure,
        });
    }
    let global_energy_closure = closure_from_accumulators(
        global_old_energy.energy,
        global_old_energy.absolute,
        global_new_energy.energy,
        global_new_energy.absolute,
    )?;

    Ok(RemappedThermalState {
        state,
        report: ThermalRemapReport {
            chains: chain_reports,
            global_energy_closure,
        },
    })
}

// -- Thermal input provenance ----------------------------------------------

/// Semantic identity of a ground temperature forcing column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GroundTemperatureKey {
    /// Legacy Kusuda-Achenbach ground driver at a depth rounded to integer
    /// millimetres.
    LegacyKusudaDepthMm(u64),
    /// Solver-owned 2D Kiva ground domain interface face.
    KivaInterface {
        /// Domain index in deterministic construction order.
        domain: usize,
        /// Foundation face of the domain.
        face: FoundationFace,
    },
}

impl GroundTemperatureKey {
    /// Build the semantic key for a live [`GroundDriver`](crate::GroundDriver).
    #[must_use]
    pub fn from_driver(driver: crate::GroundDriver) -> Self {
        match driver {
            crate::GroundDriver::LegacyKusuda { depth_m } => {
                Self::LegacyKusudaDepthMm(depth_mm_key(depth_m))
            }
            crate::GroundDriver::KivaInterface { domain, face } => {
                Self::KivaInterface { domain, face }
            }
        }
    }
}

/// Semantic identity of one thermal forcing input channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ThermalInputKey {
    /// The single outdoor temperature boundary column.
    OutdoorTemperature,
    /// A ground temperature boundary column keyed by its ground driver.
    GroundTemperature(GroundTemperatureKey),
    /// Zone sensible injection column for one zone.
    ZoneSensible(ZoneId),
    /// Exterior surface forcing column (solar, longwave, live convection)
    /// keyed by surface ID.
    ExteriorSurface(u32),
    /// Interior surface forcing column keyed by zone and surface ID.
    InteriorSurface {
        /// Zone the interior surface faces.
        zone_id: ZoneId,
        /// Stable surface identifier.
        surface_id: u32,
    },
}

/// One forcing input column and its semantic channel key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThermalInputChannel {
    /// Stable semantic identity of the forcing channel.
    pub key: ThermalInputKey,
    /// Column index in the solver input vector.
    pub column: usize,
}

/// Provenance mapping forcing input columns to semantic channel keys.
///
/// Multiple keys may share one column when distinct forcing contributions feed
/// that column (for example a massless exterior surface and its zone sensible
/// column); remapping requires every shared key to stay coherently mapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThermalInputProvenance {
    /// Length of the solver input vector described by this provenance.
    pub input_len: usize,
    /// Channel records; keys must be unique and every column must be mapped.
    pub channels: Vec<ThermalInputChannel>,
}

fn validate_input_provenance(provenance: &ThermalInputProvenance) -> Result<(), ThermalRemapError> {
    let mut keys = HashSet::with_capacity(provenance.channels.len());
    let mut mapped_columns = vec![false; provenance.input_len];
    for channel in &provenance.channels {
        if !keys.insert(channel.key) {
            return Err(ThermalRemapError::DuplicateInputKey { key: channel.key });
        }
        if channel.column >= provenance.input_len {
            return Err(ThermalRemapError::InputColumnOutOfBounds {
                column: channel.column,
                input_len: provenance.input_len,
            });
        }
        mapped_columns[channel.column] = true;
    }
    for (column, &mapped) in mapped_columns.iter().enumerate() {
        if !mapped {
            return Err(ThermalRemapError::UnmappedInputColumn { column });
        }
    }
    Ok(())
}

/// Remap one forcing input vector (`last_u` or `floor_buoyancy_pre_u`) onto a
/// new input layout by semantic channel provenance.
///
/// Matched channels copy bit-for-bit from their old column to their new
/// column without re-evaluating any forcing input. The channel mapping must
/// be a one-to-one bijection between old and new columns: duplicate keys,
/// missing or unexpected keys, out-of-bounds or unmapped columns, and any
/// column split or merge fail closed rather than interpolating or sharing a
/// source value across columns.
///
/// # Errors
///
/// [`ThermalRemapError`] for length mismatches, non-finite input values,
/// duplicate/missing/unexpected keys, out-of-bounds or unmapped columns, and
/// column splits or merges.
pub fn remap_thermal_input_vector(
    old_input: &[f64],
    old_provenance: &ThermalInputProvenance,
    new_provenance: &ThermalInputProvenance,
) -> Result<Vec<f64>, ThermalRemapError> {
    if old_input.len() != old_provenance.input_len {
        return Err(ThermalRemapError::ArrayLengthMismatch {
            context: "old input vector",
            expected: old_provenance.input_len,
            actual: old_input.len(),
        });
    }
    for (column, &value) in old_input.iter().enumerate() {
        if !value.is_finite() {
            return Err(ThermalRemapError::NonFiniteInputValue {
                context: "old input vector",
                column,
                value,
            });
        }
    }
    validate_input_provenance(old_provenance)?;
    validate_input_provenance(new_provenance)?;

    let mut old_columns: BTreeMap<ThermalInputKey, usize> = BTreeMap::new();
    for channel in &old_provenance.channels {
        old_columns.insert(channel.key, channel.column);
    }
    let mut new_columns: BTreeMap<ThermalInputKey, usize> = BTreeMap::new();
    for channel in &new_provenance.channels {
        new_columns.insert(channel.key, channel.column);
    }
    for key in old_columns.keys() {
        if !new_columns.contains_key(key) {
            return Err(ThermalRemapError::MissingInputChannel { key: *key });
        }
    }
    for key in new_columns.keys() {
        if !old_columns.contains_key(key) {
            return Err(ThermalRemapError::UnexpectedInputChannel { key: *key });
        }
    }

    let mut old_to_new: Vec<Option<usize>> = vec![None; old_provenance.input_len];
    let mut new_to_old: Vec<Option<usize>> = vec![None; new_provenance.input_len];
    for (key, &old_column) in &old_columns {
        let new_column = new_columns[key];
        match old_to_new[old_column] {
            Some(existing) if existing != new_column => {
                return Err(ThermalRemapError::InputColumnSplit {
                    old_column,
                    first_new_column: existing,
                    second_new_column: new_column,
                });
            }
            _ => old_to_new[old_column] = Some(new_column),
        }
        match new_to_old[new_column] {
            Some(existing) if existing != old_column => {
                return Err(ThermalRemapError::InputColumnMerge {
                    new_column,
                    first_old_column: existing,
                    second_old_column: old_column,
                });
            }
            _ => new_to_old[new_column] = Some(old_column),
        }
    }

    let mut remapped = Vec::with_capacity(new_provenance.input_len);
    for source in new_to_old {
        let old_column = source.ok_or(ThermalRemapError::UnmappedInputColumn {
            column: remapped.len(),
        })?;
        remapped.push(old_input[old_column]);
    }
    Ok(remapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_physics::kiva_2d::FoundationFace;

    fn node(node_id: u32, state_index: usize, capacitance_j_k: f64) -> ChainNode {
        ChainNode {
            node_id: NodeId(node_id),
            state_index,
            capacitance_j_k,
        }
    }

    fn chain(
        boundary_idx: usize,
        layer_idx: usize,
        capacitances: &[f64],
        node_base: u32,
        state_base: usize,
        start_anchor_temp_c: Option<f64>,
        end_anchor_temp_c: Option<f64>,
    ) -> BoundaryNodeChain {
        BoundaryNodeChain {
            boundary_idx,
            layer_idx,
            nodes: capacitances
                .iter()
                .enumerate()
                .map(|(offset, &capacitance_j_k)| {
                    node(
                        node_base + offset as u32,
                        state_base + offset,
                        capacitance_j_k,
                    )
                })
                .collect(),
            start_anchor_temp_c,
            end_anchor_temp_c,
        }
    }

    fn state_layout(
        state_len: usize,
        zones: &[(u16, usize)],
        chains: Vec<BoundaryNodeChain>,
    ) -> ThermalStateProvenance {
        ThermalStateProvenance {
            state_len,
            zone_air: zones
                .iter()
                .map(|&(zone, state_index)| ZoneAirSlot {
                    zone_id: ZoneId(zone),
                    state_index,
                })
                .collect(),
            chains,
        }
    }

    fn eta_centers(capacitances: &[f64]) -> Vec<f64> {
        let total: f64 = capacitances.iter().sum();
        let mut bounds = vec![0.0];
        let mut running = 0.0;
        for &capacitance in capacitances {
            running += capacitance;
            bounds.push(running / total);
        }
        bounds
            .windows(2)
            .map(|pair| 0.5 * (pair[0] + pair[1]))
            .collect()
    }

    fn assert_bits_eq(actual: f64, expected: f64, label: &str) {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "{label}: expected {expected:?}, got {actual:?}"
        );
    }

    fn input_provenance(
        input_len: usize,
        channels: &[(ThermalInputKey, usize)],
    ) -> ThermalInputProvenance {
        ThermalInputProvenance {
            input_len,
            channels: channels
                .iter()
                .map(|&(key, column)| ThermalInputChannel { key, column })
                .collect(),
        }
    }

    #[test]
    fn zone_air_copies_bit_for_bit_by_zone_id_across_reordered_state_slots() {
        let old = state_layout(
            4,
            &[(1, 3), (2, 0)],
            vec![chain(0, 0, &[1200.0, 800.0], 10, 1, Some(18.0), Some(21.0))],
        );
        let new = state_layout(
            4,
            &[(2, 3), (1, 2)],
            vec![chain(0, 0, &[1200.0, 800.0], 91, 0, Some(18.0), Some(21.0))],
        );
        let mut old_state = vec![19.123456789012345, 19.5, 22.25, 21.987654321098765];
        old_state[0] = 18.77777777777778;

        let remapped = remap_thermal_state(&old_state, &old, &new).expect("remap");

        assert_bits_eq(remapped.state[3], old_state[0], "zone 2 air");
        assert_bits_eq(remapped.state[2], old_state[3], "zone 1 air");
    }

    #[test]
    fn unchanged_chain_copies_bit_for_bit_despite_node_id_renumbering() {
        let old_chain = chain(
            4,
            2,
            &[1000.0, 2500.5, 500.25, 1.0e6],
            10,
            0,
            Some(5.0),
            Some(25.0),
        );
        let new_chain = chain(
            4,
            2,
            &[1000.0, 2500.5, 500.25, 1.0e6],
            900,
            0,
            None,
            Some(30.0),
        );
        let old_state = vec![
            21.123456789012345,
            19.987654321098765,
            -4.5,
            31.000000000000004,
        ];
        let old = state_layout(4, &[], vec![old_chain.clone()]);
        let new = state_layout(4, &[], vec![new_chain.clone()]);
        let remapped = remap_thermal_state(&old_state, &old, &new).expect("remap");
        assert_eq!(remapped.report.chains.len(), 1);
        assert_eq!(remapped.report.chains[0].mode, ChainRemapMode::BitwiseCopy);
        for (new_index, &old_temperature) in old_state.iter().enumerate() {
            assert_bits_eq(
                remapped.state[new_index],
                old_temperature,
                "unchanged chain node",
            );
        }

        let direct = remap_boundary_chain(&old_chain, &old_state, &new_chain).expect("direct");
        for (actual, &expected) in direct.iter().zip(old_state.iter()) {
            assert_bits_eq(*actual, expected, "direct unchanged chain");
        }
    }

    #[test]
    fn changed_chains_conserve_energy_and_respect_discrete_maximum_principle() {
        struct Case {
            name: &'static str,
            old_caps: &'static [f64],
            old_temps: &'static [f64],
            new_caps: &'static [f64],
            start_anchor: Option<f64>,
            end_anchor: Option<f64>,
        }
        let cases = [
            Case {
                name: "1_to_2",
                old_caps: &[1000.0],
                old_temps: &[20.0],
                new_caps: &[400.0, 600.0],
                start_anchor: None,
                end_anchor: None,
            },
            Case {
                name: "1_to_4",
                old_caps: &[1000.0],
                old_temps: &[20.0],
                new_caps: &[250.0, 250.0, 250.0, 250.0],
                start_anchor: None,
                end_anchor: None,
            },
            Case {
                name: "2_to_3_anchored",
                old_caps: &[300.0, 700.0],
                old_temps: &[10.0, 30.0],
                new_caps: &[200.0, 400.0, 400.0],
                start_anchor: Some(0.0),
                end_anchor: Some(40.0),
            },
            Case {
                name: "3_to_2_steep_step",
                old_caps: &[200.0, 500.0, 300.0],
                old_temps: &[10.0, 100.0, 20.0],
                new_caps: &[500.0, 500.0],
                start_anchor: Some(5.0),
                end_anchor: Some(25.0),
            },
            Case {
                name: "4_to_1_oscillatory",
                old_caps: &[100.0, 200.0, 300.0, 400.0],
                old_temps: &[20.0, 35.0, 15.0, 25.0],
                new_caps: &[1000.0],
                start_anchor: None,
                end_anchor: None,
            },
            Case {
                name: "nonuniform_anchored",
                old_caps: &[50.0, 950.0, 100.0, 900.0],
                old_temps: &[18.0, 22.0, 24.0, 26.0],
                new_caps: &[333.3, 666.7, 1000.0],
                start_anchor: Some(17.5),
                end_anchor: Some(26.5),
            },
            Case {
                name: "strongly_nonuniform_anchored",
                old_caps: &[1_000.0, 999_000_000.0, 1_000.0, 999_000_000.0],
                old_temps: &[0.0, 100.0, 20.0, 80.0],
                new_caps: &[
                    500_000_000.0,
                    1_000.0,
                    499_000_000.0,
                    1_000.0,
                    999_000_000.0,
                ],
                start_anchor: Some(-10.0),
                end_anchor: Some(90.0),
            },
            Case {
                name: "missing_anchor_adiabatic",
                old_caps: &[200.0, 300.0, 500.0],
                old_temps: &[5.0, 25.0, 15.0],
                new_caps: &[250.0, 350.0, 400.0],
                start_anchor: None,
                end_anchor: None,
            },
            Case {
                name: "one_sided_anchor",
                old_caps: &[400.0, 600.0],
                old_temps: &[18.0, 22.0],
                new_caps: &[200.0, 200.0, 600.0],
                start_anchor: Some(10.0),
                end_anchor: None,
            },
            Case {
                name: "steep_step_uniform_split",
                old_caps: &[500.0, 500.0],
                old_temps: &[0.0, 100.0],
                new_caps: &[250.0, 250.0, 250.0, 250.0],
                start_anchor: None,
                end_anchor: None,
            },
        ];
        for case in cases {
            let old_chain = chain(
                1,
                0,
                case.old_caps,
                100,
                0,
                case.start_anchor,
                case.end_anchor,
            );
            let new_chain = chain(
                1,
                0,
                case.new_caps,
                500,
                0,
                case.start_anchor,
                case.end_anchor,
            );
            let remapped =
                remap_boundary_chain(&old_chain, case.old_temps, &new_chain).expect(case.name);
            assert_eq!(remapped.len(), case.new_caps.len(), "{}", case.name);

            let closure =
                verify_energy_closure(case.old_caps, case.old_temps, case.new_caps, &remapped)
                    .expect(case.name);
            assert!(
                closure.is_within_tolerance(),
                "{}: residual {} exceeds {}",
                case.name,
                closure.residual_j(),
                closure.tolerance_j
            );

            let mut lower = f64::INFINITY;
            let mut upper = f64::NEG_INFINITY;
            for &temperature in case.old_temps {
                lower = lower.min(temperature);
                upper = upper.max(temperature);
            }
            for anchor in [case.start_anchor, case.end_anchor].into_iter().flatten() {
                lower = lower.min(anchor);
                upper = upper.max(anchor);
            }
            for &temperature in &remapped {
                assert!(
                    temperature >= lower && temperature <= upper,
                    "{}: {temperature} outside [{lower}, {upper}]",
                    case.name
                );
            }
        }
    }

    #[test]
    fn many_cell_remap_closes_energy_across_accumulated_overlap_rounding() {
        let old_caps = vec![1_000.0; 64];
        let new_caps = vec![2_000.0; 32];
        let old_temps: Vec<f64> = (0..old_caps.len())
            .map(|index| {
                let ramp = -20.0 + 80.0 * index as f64 / (old_caps.len() - 1) as f64;
                let oscillation = match index % 3 {
                    0 => -5.0,
                    1 => 7.0,
                    _ => 0.0,
                };
                ramp + oscillation
            })
            .collect();
        let old_chain = chain(1, 0, &old_caps, 100, 0, Some(-25.0), Some(67.0));
        let new_chain = chain(1, 0, &new_caps, 500, 0, Some(-25.0), Some(67.0));

        let remapped = remap_boundary_chain(&old_chain, &old_temps, &new_chain).expect("remap");

        let closure = verify_energy_closure(&old_caps, &old_temps, &new_caps, &remapped)
            .expect("energy closure");
        assert!(closure.is_within_tolerance());
        let lower = old_temps
            .iter()
            .copied()
            .chain([-25.0, 67.0])
            .fold(f64::INFINITY, f64::min);
        let upper = old_temps
            .iter()
            .copied()
            .chain([-25.0, 67.0])
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            remapped
                .iter()
                .all(|&temperature| temperature >= lower && temperature <= upper)
        );
    }

    #[test]
    fn state_remap_uses_zero_slopes_instead_of_zone_air_for_missing_anchors() {
        let old_caps = [500.0, 500.0];
        let new_caps = [250.0, 750.0];
        let old = state_layout(
            3,
            &[(1, 0)],
            vec![chain(2, 1, &old_caps, 10, 1, None, None)],
        );
        let new = state_layout(
            3,
            &[(1, 2)],
            vec![chain(2, 1, &new_caps, 50, 0, None, None)],
        );
        let old_state = [1_000.0, 0.0, 100.0];

        let remapped = remap_thermal_state(&old_state, &old, &new).expect("remap");

        assert_bits_eq(remapped.state[2], old_state[0], "zone air");
        assert_eq!(remapped.state[0], 0.0);
        assert!((remapped.state[1] - 200.0 / 3.0).abs() <= 1.0e-12);
        verify_energy_closure(&old_caps, &old_state[1..], &new_caps, &remapped.state[..2])
            .expect("closure");
    }

    #[test]
    fn constant_temperature_fields_are_preserved_exactly() {
        let value = 21.37;
        for (old_caps, new_caps, start_anchor, end_anchor) in [
            (&[1000.0][..], &[250.0, 750.0][..], None, None),
            (
                &[100.0, 300.0, 600.0][..],
                &[400.0, 600.0][..],
                Some(value),
                Some(value),
            ),
            (
                &[200.0, 800.0][..],
                &[100.0, 100.0, 300.0, 500.0][..],
                Some(value),
                None,
            ),
        ] {
            let old_chain = chain(2, 1, old_caps, 1, 0, start_anchor, end_anchor);
            let new_chain = chain(2, 1, new_caps, 50, 0, start_anchor, end_anchor);
            let old_temps = vec![value; old_caps.len()];
            let remapped =
                remap_boundary_chain(&old_chain, &old_temps, &new_chain).expect("constant");
            for &temperature in &remapped {
                assert_bits_eq(temperature, value, "constant field");
            }
        }
    }

    #[test]
    fn linear_temperature_profiles_reproduce_exactly_when_anchors_agree() {
        for (name, old_caps, new_caps, offset, slope) in [
            (
                "uniform source",
                &[250.0, 250.0, 250.0, 250.0][..],
                &[100.0, 150.0, 300.0, 450.0][..],
                15.0,
                20.0,
            ),
            (
                "nonuniform source",
                &[1_000.0, 7_000.0, 2_000.0][..],
                &[500.0, 1_500.0, 6_000.0, 2_000.0][..],
                -4.25,
                37.5,
            ),
        ] {
            let old_centers = eta_centers(old_caps);
            let old_temps: Vec<f64> = old_centers.iter().map(|c| offset + slope * c).collect();
            let new_centers = eta_centers(new_caps);
            let expected: Vec<f64> = new_centers.iter().map(|c| offset + slope * c).collect();
            let old_chain = chain(3, 0, old_caps, 10, 0, Some(offset), Some(offset + slope));
            let new_chain = chain(3, 0, new_caps, 90, 0, Some(offset), Some(offset + slope));

            let remapped = remap_boundary_chain(&old_chain, &old_temps, &new_chain).expect(name);
            for (actual, expected) in remapped.iter().zip(expected.iter()) {
                assert!(
                    (actual - expected).abs() <= 1.0e-12,
                    "{name}: expected linear value {expected}, got {actual}"
                );
            }
            verify_energy_closure(old_caps, &old_temps, new_caps, &remapped).expect(name);
        }
    }

    #[test]
    fn state_remap_checks_global_and_per_chain_energy_closure() {
        let old = state_layout(
            7,
            &[(1, 0)],
            vec![
                chain(0, 0, &[1000.0, 500.0], 10, 1, Some(18.0), Some(21.0)),
                chain(0, 1, &[400.0, 600.0], 20, 3, None, None),
                chain(1, 0, &[250.0, 250.0], 30, 5, Some(20.0), None),
            ],
        );
        let new = state_layout(
            10,
            &[(1, 0)],
            vec![
                chain(0, 0, &[500.0, 500.0, 500.0], 90, 1, Some(18.0), Some(21.0)),
                chain(0, 1, &[250.0, 250.0, 250.0, 250.0], 100, 4, None, None),
                chain(1, 0, &[250.0, 250.0], 200, 8, Some(20.0), None),
            ],
        );
        let old_state = vec![21.5, 19.0, 23.0, 17.0, 19.0, 21.0, 21.25];
        let remapped = remap_thermal_state(&old_state, &old, &new).expect("remap");
        assert_bits_eq(remapped.state[0], old_state[0], "zone air");
        assert_eq!(remapped.report.chains.len(), 3, "all chains reported");
        assert_eq!(remapped.report.chains[2].mode, ChainRemapMode::BitwiseCopy);
        assert_eq!(remapped.report.chains[0].mode, ChainRemapMode::MusclRemap);
        assert_eq!(remapped.report.chains[1].mode, ChainRemapMode::MusclRemap);
        for report in &remapped.report.chains {
            assert!(report.energy_closure.is_within_tolerance());
        }
        assert!(remapped.report.global_energy_closure.is_within_tolerance());
    }

    #[test]
    fn chain_remap_fails_closed_on_invalid_inputs() {
        let valid_old = chain(0, 0, &[1000.0], 1, 0, None, None);
        let valid_new = chain(0, 0, &[400.0, 600.0], 2, 0, None, None);

        let empty_old = chain(0, 0, &[], 1, 0, None, None);
        assert!(matches!(
            remap_boundary_chain(&empty_old, &[], &valid_new),
            Err(ThermalRemapError::EmptyChain {
                old_count: 0,
                new_count: 2,
                ..
            })
        ));
        let empty_new = chain(0, 0, &[], 2, 0, None, None);
        assert!(matches!(
            remap_boundary_chain(&valid_old, &[20.0], &empty_new),
            Err(ThermalRemapError::EmptyChain {
                old_count: 1,
                new_count: 0,
                ..
            })
        ));

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                remap_boundary_chain(&valid_old, &[bad], &valid_new),
                Err(ThermalRemapError::NonFiniteChainTemperature { .. })
            ));
            let bad_old_cap = chain(0, 0, &[bad], 1, 0, None, None);
            assert!(matches!(
                remap_boundary_chain(&bad_old_cap, &[20.0], &valid_new),
                Err(ThermalRemapError::NonFiniteCapacitance { .. })
            ));
            let bad_new_cap = chain(0, 0, &[1000.0], 2, 0, None, None);
            let bad_new_cap = BoundaryNodeChain {
                nodes: vec![node(2, 0, bad)],
                ..bad_new_cap
            };
            assert!(matches!(
                remap_boundary_chain(&valid_old, &[20.0], &bad_new_cap),
                Err(ThermalRemapError::NonFiniteCapacitance { .. })
            ));
            let bad_anchor = chain(0, 0, &[1000.0], 1, 0, Some(bad), None);
            assert!(matches!(
                remap_boundary_chain(&bad_anchor, &[20.0], &valid_new),
                Err(ThermalRemapError::NonFiniteAnchor {
                    endpoint: ChainEndpoint::Start,
                    ..
                })
            ));
            let bad_end_anchor = chain(0, 0, &[1000.0], 2, 0, None, Some(bad));
            assert!(matches!(
                remap_boundary_chain(&valid_old, &[20.0], &bad_end_anchor),
                Err(ThermalRemapError::NonFiniteAnchor {
                    endpoint: ChainEndpoint::End,
                    ..
                })
            ));
        }

        for bad in [0.0, -1.0] {
            let old_chain = chain(0, 0, &[bad], 1, 0, None, None);
            assert!(matches!(
                remap_boundary_chain(&old_chain, &[20.0], &valid_new),
                Err(ThermalRemapError::NonPositiveCapacitance { .. })
            ));
            let new_chain = chain(0, 0, &[bad], 2, 0, None, None);
            assert!(matches!(
                remap_boundary_chain(&valid_old, &[20.0], &new_chain),
                Err(ThermalRemapError::NonPositiveCapacitance { .. })
            ));
        }

        let mismatched = chain(0, 0, &[1100.0], 2, 0, None, None);
        assert!(matches!(
            remap_boundary_chain(&valid_old, &[20.0], &mismatched),
            Err(ThermalRemapError::CapacitanceMismatch { .. })
        ));

        let duplicate_nodes = BoundaryNodeChain {
            nodes: vec![node(7, 0, 500.0), node(7, 1, 500.0)],
            ..chain(0, 0, &[1000.0], 7, 0, None, None)
        };
        assert!(matches!(
            remap_boundary_chain(&duplicate_nodes, &[20.0], &valid_new),
            Err(ThermalRemapError::DuplicateNodeId { .. })
        ));

        let other_key = chain(1, 0, &[1000.0], 2, 0, None, None);
        assert!(matches!(
            remap_boundary_chain(&valid_old, &[20.0], &other_key),
            Err(ThermalRemapError::ChainKeyMismatch { .. })
        ));
        assert!(matches!(
            remap_boundary_chain(&valid_old, &[20.0, 21.0], &valid_new),
            Err(ThermalRemapError::ArrayLengthMismatch { .. })
        ));
    }

    #[test]
    fn energy_closure_verifier_fails_closed_outside_tolerance() {
        let closure =
            verify_energy_closure(&[1000.0], &[20.0], &[400.0, 600.0], &[20.0 + 1.0e-10, 20.0])
                .expect("tiny residual within absolute floor");
        assert!(closure.is_within_tolerance());
        assert_eq!(
            energy_closure_tolerance_j(0.0),
            MIN_ENERGY_CLOSURE_TOLERANCE_J
        );

        assert!(matches!(
            verify_energy_closure(&[1000.0], &[20.0], &[400.0, 600.0], &[20.001, 20.0]),
            Err(ThermalRemapError::EnergyClosureBreach { .. })
        ));
        assert!(matches!(
            verify_energy_closure(&[1000.0], &[20.0], &[1000.0], &[20.0, 20.0]),
            Err(ThermalRemapError::ArrayLengthMismatch { .. })
        ));
        assert!(matches!(
            verify_energy_closure(&[0.0], &[20.0], &[1000.0], &[20.0]),
            Err(ThermalRemapError::NonPositiveClosureCapacitance {
                context: "old energy closure",
                position: 0,
                ..
            })
        ));
        assert!(matches!(
            verify_energy_closure(&[f64::NAN], &[20.0], &[1000.0], &[20.0]),
            Err(ThermalRemapError::NonFiniteClosureCapacitance { .. })
        ));
        assert!(matches!(
            verify_energy_closure(&[1000.0], &[f64::INFINITY], &[1000.0], &[20.0]),
            Err(ThermalRemapError::NonFiniteClosureTemperature { .. })
        ));
    }

    #[test]
    fn chain_closure_and_overflow_failures_are_typed() {
        let old_chain = chain(0, 0, &[1000.0], 1, 0, None, None);
        let new_chain = chain(0, 0, &[1000.0], 2, 0, None, None);
        assert!(matches!(
            verify_chain_closure(&old_chain, &[20.0], &new_chain, &[25.0]),
            Err(ThermalRemapError::ChainEnergyClosureBreach {
                boundary_idx: 0,
                layer_idx: 0,
                ..
            })
        ));

        let overflowing_old = chain(4, 2, &[f64::MAX, f64::MAX], 1, 0, None, None);
        let overflowing_new = chain(4, 2, &[f64::MAX, f64::MAX], 2, 0, None, None);
        assert!(matches!(
            remap_boundary_chain(&overflowing_old, &[20.0, 21.0], &overflowing_new),
            Err(ThermalRemapError::NonFiniteResult { .. })
        ));
        let err = verify_chain_closure(
            &overflowing_old,
            &[20.0, 21.0],
            &overflowing_new,
            &[20.0, 21.0],
        )
        .expect_err("chain energy overflow fails closed");
        assert!(
            matches!(
                err,
                ThermalRemapError::NonFiniteResult {
                    boundary_idx: Some(4),
                    layer_idx: Some(2),
                    ..
                }
            ),
            "chain overflow error carries chain context: {err:?}"
        );
    }

    #[test]
    fn state_remap_fails_closed_on_malformed_provenance() {
        let valid_old = state_layout(
            3,
            &[(1, 0)],
            vec![chain(0, 0, &[400.0, 600.0], 10, 1, None, None)],
        );
        let valid_new = state_layout(
            3,
            &[(1, 0)],
            vec![chain(0, 0, &[500.0, 500.0], 20, 1, None, None)],
        );
        let old_state = vec![21.0, 19.0, 20.0];

        assert!(matches!(
            remap_thermal_state(&old_state[..2], &valid_old, &valid_new),
            Err(ThermalRemapError::StateLengthMismatch { .. })
        ));
        let mut bad_old_state = old_state.clone();
        bad_old_state[2] = f64::NAN;
        assert!(matches!(
            remap_thermal_state(&bad_old_state, &valid_old, &valid_new),
            Err(ThermalRemapError::NonFiniteStateTemperature { .. })
        ));

        let mut duplicate_zone = valid_old.clone();
        duplicate_zone.zone_air.push(ZoneAirSlot {
            zone_id: ZoneId(1),
            state_index: 3,
        });
        assert!(matches!(
            remap_thermal_state(&old_state, &duplicate_zone, &valid_new),
            Err(ThermalRemapError::DuplicateZoneId { .. })
        ));

        let mut duplicate_state_index = valid_old.clone();
        duplicate_state_index.zone_air[0].state_index = 1;
        assert!(matches!(
            remap_thermal_state(&old_state, &duplicate_state_index, &valid_new),
            Err(ThermalRemapError::DuplicateStateIndex { .. })
        ));

        let missing_zone = state_layout(
            3,
            &[],
            vec![chain(0, 0, &[300.0, 300.0, 400.0], 20, 0, None, None)],
        );
        assert!(matches!(
            remap_thermal_state(&old_state, &valid_old, &missing_zone),
            Err(ThermalRemapError::MissingZoneId { .. })
        ));
        let old_without_zone = state_layout(
            3,
            &[],
            vec![chain(0, 0, &[300.0, 300.0, 400.0], 10, 0, None, None)],
        );
        assert!(matches!(
            remap_thermal_state(&old_state, &old_without_zone, &valid_new),
            Err(ThermalRemapError::UnexpectedZoneId { .. })
        ));

        let mut duplicate_chain = valid_old.clone();
        duplicate_chain
            .chains
            .push(chain(0, 0, &[500.0, 500.0], 30, 0, None, None));
        assert!(matches!(
            remap_thermal_state(&old_state, &duplicate_chain, &valid_new),
            Err(ThermalRemapError::DuplicateChainKey { .. })
        ));

        let missing_chain = state_layout(
            3,
            &[(1, 0)],
            vec![chain(9, 0, &[500.0, 500.0], 20, 1, None, None)],
        );
        assert!(matches!(
            remap_thermal_state(&old_state, &valid_old, &missing_chain),
            Err(ThermalRemapError::MissingChain { .. })
        ));
        let old_without_chain = state_layout(1, &[(1, 0)], vec![]);
        assert!(matches!(
            remap_thermal_state(&old_state[..1], &old_without_chain, &valid_new),
            Err(ThermalRemapError::UnexpectedChain { .. })
        ));

        let duplicate_node_old = state_layout(
            2,
            &[],
            vec![
                chain(0, 0, &[1000.0], 10, 0, None, None),
                chain(1, 0, &[1000.0], 10, 1, None, None),
            ],
        );
        let duplicate_node_new = state_layout(
            2,
            &[],
            vec![
                chain(0, 0, &[1000.0], 20, 0, None, None),
                chain(1, 0, &[1000.0], 21, 1, None, None),
            ],
        );
        assert!(matches!(
            remap_thermal_state(&[20.0, 22.0], &duplicate_node_old, &duplicate_node_new),
            Err(ThermalRemapError::DuplicateNodeId { .. })
        ));

        let out_of_bounds = state_layout(
            2,
            &[(1, 0)],
            vec![chain(0, 0, &[1000.0], 10, 2, None, None)],
        );
        let out_of_bounds_new = state_layout(
            2,
            &[(1, 0)],
            vec![chain(0, 0, &[1000.0], 20, 1, None, None)],
        );
        assert!(matches!(
            remap_thermal_state(&[20.0, 21.0], &out_of_bounds, &out_of_bounds_new),
            Err(ThermalRemapError::StateIndexOutOfBounds { .. })
        ));
    }

    #[test]
    fn state_remap_rejects_unmapped_state_rows() {
        let old = state_layout(2, &[], vec![chain(0, 0, &[1000.0], 10, 0, None, None)]);
        let new = state_layout(2, &[], vec![chain(0, 0, &[1000.0], 20, 0, None, None)]);
        assert!(matches!(
            remap_thermal_state(&[20.0, 100.0], &old, &new),
            Err(ThermalRemapError::UnmappedStateIndex {
                context: "old provenance",
                state_index: 1,
            })
        ));

        let old_complete = state_layout(1, &[], vec![chain(0, 0, &[1000.0], 10, 0, None, None)]);
        assert!(matches!(
            remap_thermal_state(&[20.0], &old_complete, &new),
            Err(ThermalRemapError::UnmappedStateIndex {
                context: "new provenance",
                state_index: 1,
            })
        ));
    }

    #[test]
    fn input_provenance_remaps_forcing_channels_bit_for_bit_across_reordered_layouts() {
        let keys = [
            ThermalInputKey::OutdoorTemperature,
            ThermalInputKey::GroundTemperature(GroundTemperatureKey::LegacyKusudaDepthMm(1500)),
            ThermalInputKey::ZoneSensible(ZoneId(1)),
            ThermalInputKey::ExteriorSurface(7),
            ThermalInputKey::InteriorSurface {
                zone_id: ZoneId(1),
                surface_id: 7,
            },
        ];
        let old_provenance = input_provenance(
            5,
            &[
                (keys[0], 0),
                (keys[1], 1),
                (keys[2], 2),
                (keys[3], 3),
                (keys[4], 4),
            ],
        );
        let new_provenance = input_provenance(
            5,
            &[
                (keys[4], 0),
                (keys[2], 1),
                (keys[0], 2),
                (keys[3], 3),
                (keys[1], 4),
            ],
        );
        let last_u = [2.25_f64, -18.5, 0.0, 140.125, 17.75];
        let floor_buoyancy_pre_u = [-3.5_f64, 19.0, 0.5, 141.0, 18.25];
        let new_order = [4usize, 2, 0, 3, 1];

        for old_input in [last_u, floor_buoyancy_pre_u] {
            let remapped = remap_thermal_input_vector(&old_input, &old_provenance, &new_provenance)
                .expect("remap input");
            for (new_column, &old_column) in new_order.iter().enumerate() {
                assert_bits_eq(
                    remapped[new_column],
                    old_input[old_column],
                    "forcing channel",
                );
            }
        }

        let shared_keys = [
            ThermalInputKey::ExteriorSurface(3),
            ThermalInputKey::ZoneSensible(ZoneId(2)),
        ];
        let old_shared = input_provenance(1, &[(shared_keys[0], 0), (shared_keys[1], 0)]);
        let new_shared = input_provenance(1, &[(shared_keys[1], 0), (shared_keys[0], 0)]);
        let remapped = remap_thermal_input_vector(&[55.5], &old_shared, &new_shared)
            .expect("coherent shared column");
        assert_eq!(remapped, vec![55.5]);
    }

    #[test]
    fn input_provenance_fails_closed_on_malformed_mappings() {
        let key_a = ThermalInputKey::OutdoorTemperature;
        let key_b = ThermalInputKey::ZoneSensible(ZoneId(1));
        let key_c = ThermalInputKey::ExteriorSurface(9);
        let valid = input_provenance(2, &[(key_a, 0), (key_b, 1)]);

        let duplicate_old = input_provenance(2, &[(key_a, 0), (key_a, 1)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &duplicate_old, &valid),
            Err(ThermalRemapError::DuplicateInputKey { .. })
        ));
        let duplicate_new = input_provenance(2, &[(key_a, 0), (key_a, 1)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &valid, &duplicate_new),
            Err(ThermalRemapError::DuplicateInputKey { .. })
        ));

        let missing = input_provenance(2, &[(key_a, 0), (key_c, 1)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &valid, &missing),
            Err(ThermalRemapError::MissingInputChannel { .. })
        ));
        let new_extra = input_provenance(3, &[(key_a, 0), (key_b, 1), (key_c, 2)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &valid, &new_extra),
            Err(ThermalRemapError::UnexpectedInputChannel { .. })
        ));

        let out_of_bounds = input_provenance(2, &[(key_a, 0), (key_b, 2)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &valid, &out_of_bounds),
            Err(ThermalRemapError::InputColumnOutOfBounds { .. })
        ));
        let unmapped = input_provenance(3, &[(key_a, 0), (key_b, 1)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &valid, &unmapped),
            Err(ThermalRemapError::UnmappedInputColumn { column: 2 })
        ));

        let split_old = input_provenance(1, &[(key_a, 0), (key_b, 0)]);
        let split_new = input_provenance(2, &[(key_a, 0), (key_b, 1)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0], &split_old, &split_new),
            Err(ThermalRemapError::InputColumnSplit { .. })
        ));
        let merge_old = input_provenance(2, &[(key_a, 0), (key_b, 1)]);
        let merge_new = input_provenance(1, &[(key_a, 0), (key_b, 0)]);
        assert!(matches!(
            remap_thermal_input_vector(&[1.0, 2.0], &merge_old, &merge_new),
            Err(ThermalRemapError::InputColumnMerge { .. })
        ));

        assert!(matches!(
            remap_thermal_input_vector(&[1.0], &valid, &valid),
            Err(ThermalRemapError::ArrayLengthMismatch { .. })
        ));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                remap_thermal_input_vector(&[bad, 2.0], &valid, &valid),
                Err(ThermalRemapError::NonFiniteInputValue { .. })
            ));
        }
    }

    #[test]
    fn ground_temperature_key_matches_live_ground_drivers() {
        let legacy = GroundTemperatureKey::from_driver(crate::GroundDriver::LegacyKusuda {
            depth_m: 1.5004,
        });
        assert_eq!(legacy, GroundTemperatureKey::LegacyKusudaDepthMm(1500));
        let kiva = GroundTemperatureKey::from_driver(crate::GroundDriver::KivaInterface {
            domain: 2,
            face: FoundationFace::Wall,
        });
        assert_eq!(
            kiva,
            GroundTemperatureKey::KivaInterface {
                domain: 2,
                face: FoundationFace::Wall,
            }
        );
    }
}
