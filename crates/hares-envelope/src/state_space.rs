//! State-space representation with ZOH discretization and per-step coupling support.

use std::sync::Arc;

use nalgebra::linalg::LU;
use nalgebra::{Complex, DMatrix, DVector, Dyn};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub(crate) use crate::flat_lu::RCOND_THRESHOLD;
use crate::flat_lu::{self, FlatLuError};
pub const ZERO_GAIN_EPSILON: f64 = 1.0e-12;

/// Discrete eigenvalue magnitude threshold for near-unity stability warning.
/// Eigenvalues with |λ| > this value trigger a tracing::warn for slow convergence.
const NEAR_UNITY_EIGENVALUE_THRESHOLD: f64 = 0.99;

/// Result type for state-space operations.
pub type Result<T> = std::result::Result<T, StateSpaceError>;

/// Recoverable errors for state-space construction and solving.
#[derive(Debug, Error)]
pub enum StateSpaceError {
    #[error("matrix dimensions are incompatible: {0}")]
    DimensionMismatch(String),
    #[error("A_c is singular or ill-conditioned for direct ZOH solve")]
    SingularContinuousMatrix,
    #[error("timestep must be finite and non-negative, got {0}")]
    InvalidTimestep(f64),
    #[error("input index {index} is out of bounds for input dimension {input_dim}")]
    InputIndexOutOfBounds { index: usize, input_dim: usize },
    #[error("solve_for_input requires a single output, found {0}")]
    UnsupportedOutputCount(usize),
    #[error("effective gain is zero for input index {input_index}")]
    ZeroEffectiveGain { input_index: usize },
    #[error(
        "output mapping references out-of-bounds node index {node_index} for {node_dim} states"
    )]
    NodeMappingOutOfBounds { node_index: usize, node_dim: usize },
    #[error(
        "output mapping references out-of-bounds input index {input_index} for {input_dim} inputs"
    )]
    InputMappingOutOfBounds {
        input_index: usize,
        input_dim: usize,
    },
    #[error(
        "output mapping references out-of-bounds output index {output_index} for {output_dim} outputs"
    )]
    OutputMappingOutOfBounds {
        output_index: usize,
        output_dim: usize,
    },
    #[error("output index {output_index} is out of bounds for {output_dim} outputs")]
    OutputIndexOutOfBounds {
        output_index: usize,
        output_dim: usize,
    },
    #[error("Padé denominator matrix is singular in matrix_exp")]
    SingularPadeMatrix,
    #[error("implicit system matrix (I - dt/2 * A_c) is singular")]
    ImplicitMatrixSingular,
    #[error("state-space stability check failed: {0:?}")]
    UnstableSystem(StabilityResult),
    #[error(
        "coupling[{index}] state index {state_idx} is out of bounds for state dimension {state_dim}"
    )]
    CouplingStateIndexOutOfBounds {
        index: usize,
        state_idx: usize,
        state_dim: usize,
    },
    #[error(
        "coupling[{index}] input column {input_col} is out of bounds for input dimension {input_dim}"
    )]
    CouplingInputIndexOutOfBounds {
        index: usize,
        input_col: usize,
        input_dim: usize,
    },
    #[error("coupling[{index}] {field} must be finite, got {value}")]
    NonFiniteCoupling {
        index: usize,
        field: &'static str,
        value: f64,
    },
    #[error("coupling scratch capacity {capacity} exceeded by {required} couplings")]
    CouplingCapacityExceeded { required: usize, capacity: usize },
    #[error("column coupling matrix entry ({row}, {col}) is non-finite: {value}")]
    NonFiniteCouplingMatrix { row: usize, col: usize, value: f64 },
    #[error(
        "column coupling matrix is singular or ill-conditioned (pivot {pivot:e}, scale {scale:e})"
    )]
    SingularCouplingMatrix { pivot: f64, scale: f64 },
    #[error("non-finite {stage} value at index {index}: {value}")]
    NonFiniteCouplingValue {
        stage: &'static str,
        index: usize,
        value: f64,
    },
    #[error("column couplings must be factored before solving")]
    CouplingFactorizationRequired,
    #[error("the shared scalar-solve prefix must be filled before calling a scalar tail")]
    SharedPrefixRequired,
}

/// One per-step conductance coupling applied through a direct input column.
///
/// The coupled step treats `conductance_w_k` between `state_idx` and the
/// fixed driving temperature `driving_temp_c` implicitly through the input
/// column `input_col`. The full-column Woodbury operator applies the solved
/// correction through every row of that column, not only `state_idx`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ColumnCoupling {
    pub state_idx: usize,
    pub input_col: usize,
    pub conductance_w_k: f64,
    pub driving_temp_c: f64,
}

impl ColumnCoupling {
    /// Validates this coupling's bounds and finite values, reporting `index`
    /// as its position in the caller's coupling list.
    #[inline(always)]
    pub(crate) fn validate(&self, index: usize, state_dim: usize, input_dim: usize) -> Result<()> {
        if self.state_idx >= state_dim {
            return Err(StateSpaceError::CouplingStateIndexOutOfBounds {
                index,
                state_idx: self.state_idx,
                state_dim,
            });
        }
        if self.input_col >= input_dim {
            return Err(StateSpaceError::CouplingInputIndexOutOfBounds {
                index,
                input_col: self.input_col,
                input_dim,
            });
        }
        if !self.conductance_w_k.is_finite() {
            return Err(StateSpaceError::NonFiniteCoupling {
                index,
                field: "conductance_w_k",
                value: self.conductance_w_k,
            });
        }
        if !self.driving_temp_c.is_finite() {
            return Err(StateSpaceError::NonFiniteCoupling {
                index,
                field: "driving_temp_c",
                value: self.driving_temp_c,
            });
        }
        Ok(())
    }
}

/// Construction-time mapping from RC nodes and direct inputs to observable outputs.
#[derive(Debug, Clone, Default)]
pub struct OutputMapping {
    pub output_count: usize,
    pub node_to_output: Vec<(usize, usize, f64)>,
    pub input_to_output: Vec<(usize, usize, f64)>,
}

/// One discretized model variant for a distinct scheduled ventilation flow.
///
/// The variant's continuous matrices carry the flow's sensible conductance on
/// the zone air node before ZOH discretization, so the step's within-step
/// dynamics move the surface nodes against the fan-pinned zone air (the exact
/// zero-order hold of the linear airflow coupling). `forced_conductance_w_k`
/// is that conductance at the construction-time operating density, equal to
/// the recovery-independent `unrecovered_conductance_w_k`. The per-step
/// full-column coupling subtracts it from the step's recovery-scaled airflow
/// conductance so the residual (the recovery offset, the density's ratio,
/// and the infiltration and natural-ventilation shares) rides that
/// correction. A live ventilation recovery or balance change updates the
/// coupling in place and leaves this discretization invariant.
///
/// Precedent: OCHRE `Envelope.py add_infiltration_resistances` (the
/// `linearize_infiltration` mode) puts the linearized infiltration and
/// ventilation conductance into its RC network as an EXT-to-zone resistor;
/// without it OCHRE injects the airflow as an explicit per-step gain.
#[derive(Debug, Clone)]
pub struct VentilationFlowModel {
    /// The scheduled flow [m³/s] this variant discretizes. The per-step
    /// schedule read selects a variant by exact bit equality with this value.
    pub flow_m3_s: f64,
    /// The flow's recovery-independent sensible conductance at the
    /// construction-time operating density [W/K]: `rho_nom * flow * cp`.
    /// Construction, live recovery updates, and snapshot restore share this
    /// one discretization; recovery effectiveness rides the full-column
    /// Woodbury coupling instead of being baked into the variant.
    pub forced_conductance_w_k: f64,
    /// The same operating-density conductance before heat recovery [W/K]:
    /// `rho_nom * flow * cp`. Always equal to `forced_conductance_w_k` on a
    /// normalized variant; kept as the explicit recovery-independent basis.
    pub unrecovered_conductance_w_k: f64,
    /// The discretized model: the same state/input/output dimensions as the
    /// base model, with the conductance folded into the zone air row.
    pub model: StateSpaceModel,
}

/// Construction-time classification of the output matrices.
///
/// `DirectOneHotZeroD` records the state index each output row selects when
/// `C` is exactly one-hot (exactly one `1.0` per row, every other entry
/// `+0.0`) and every entry of `D` is `+0.0`, so `output_into` can replace the
/// dense products with a per-row copy. Any other `C`/`D` is `General`.
#[derive(Debug, Clone)]
enum OutputMode {
    /// Each output row selects exactly one state (`1.0`), all other `C`
    /// entries and every `D` entry are `+0.0`; the vector holds each row's
    /// selected state index.
    DirectOneHotZeroD(Vec<usize>),
    /// Any other `C`/`D`: `output_into` runs the dense products.
    General,
}

/// Discrete-time state-space model (ZOH base step) with per-step coupling corrections.
///
/// The uncoupled step is `x[k+1] = N*x[k] + B_eff*u[k]`. For `from_continuous`:
/// N = A_d = expm(A_c·dt), B_eff = B_d = A_c⁻¹·(A_d − I)·B_c. For
/// `from_discrete`: N and B_eff are caller-supplied.
///
/// Two per-step coupling forms are supported. The legacy diagonal methods
/// apply diagonal couplings in closed form: `(I + D)·x = b` gives
/// `x[i] = b[i]` for uncoupled rows and `x[i] = b[i] / (1 + d_i)` for coupled
/// rows. The full-column Woodbury methods factor
/// `M = I_m + H·B_d[I, C]`, solve `M·q = H·(T_drive − x_raw[I])`, and apply
/// `x_next = x_raw + B_d[:, C]·q` so the solved correction reaches every row
/// of each coupling column.
#[derive(Clone)]
pub struct StateSpaceModel {
    a_c: Option<DMatrix<f64>>,
    b_c: Option<DMatrix<f64>>,
    n_mat: DMatrix<f64>,
    b_eff: DMatrix<f64>,
    c: DMatrix<f64>,
    d: DMatrix<f64>,
    /// Classification of `c`/`d`, computed once at construction so the
    /// invariant cannot be invalidated by post-construction mutation.
    output_mode: OutputMode,
    /// Gershgorin spectral radius upper bound for the discrete state matrix `A_d`.
    ///
    /// Always set for all construction paths; `bound < 1.0` does not guarantee
    /// stability (Gershgorin is conservative) but `bound >= 1.0` is a strong
    /// instability signal. `tracing::warn!` is emitted at construction when
    /// `bound >= 1.0 + 1e-10`.
    max_discrete_eigenvalue_magnitude: f64,
    /// Whether this model's construction was accepted by the eigenvalue
    /// fallback after the Gershgorin bound flagged it unstable: the model
    /// records the event on itself, so the diagnostic reads per model
    /// instead of a process-global counter.
    gershgorin_false_positive: bool,
    /// Precomputed `N*0`: the zero-operand state product of the immutable
    /// `n_mat`. The coupled balance decomposition's affine term and its
    /// state-zero variants reuse it in place of a per-call dense product.
    /// The value is the same `mul_to` the dense path computes from the same
    /// immutable matrix, so reuse is bitwise identical.
    n_zero: DVector<f64>,
    /// Precomputed `B*0`: the zero-operand input product of the immutable
    /// `b_eff`. See `n_zero`.
    b_zero: DVector<f64>,
    /// Whether adding `b_zero` reproduces the dense `B*0` accumulation.
    /// Non-finite matrices require the original operation order, and an empty
    /// input matrix's dense product scales the destination by one instead.
    b_zero_reusable: bool,
    /// Construction-time zero input for the allocation-free dense fallback.
    u_zero: DVector<f64>,
    /// Per input column, the single state row whose `B_eff` entry is nonzero,
    /// or `NO_SINGLE_NONZERO_ROW` when the column has zero or multiple nonzero
    /// rows. Shared across clones so cloning a model does not duplicate the row-index slice.
    single_nonzero_b_row: Arc<[usize]>,
}

/// Sentinel for a `B_eff` column without exactly one nonzero state row.
const NO_SINGLE_NONZERO_ROW: usize = usize::MAX;

/// Precomputes the zero-operand state/input products and dense-fallback
/// operand for a model's immutable matrices. A finite, non-empty `B` can add
/// its cached zero product directly; other shapes retain the original dense
/// operation for exact signed-zero and NaN-payload behavior.
fn precompute_zero_operand_products(
    n_mat: &DMatrix<f64>,
    b_eff: &DMatrix<f64>,
) -> (DVector<f64>, DVector<f64>, bool, DVector<f64>) {
    let mut n_zero = DVector::zeros(n_mat.nrows());
    let mut b_zero = DVector::zeros(b_eff.nrows());
    let u_zero = DVector::zeros(b_eff.ncols());
    n_mat.mul_to(&DVector::zeros(n_mat.ncols()), &mut n_zero);
    b_eff.mul_to(&u_zero, &mut b_zero);
    let b_zero_reusable = b_eff.ncols() > 0 && b_eff.iter().all(|v| v.is_finite());
    (n_zero, b_zero, b_zero_reusable, u_zero)
}

fn single_nonzero_b_rows(b_eff: &DMatrix<f64>) -> Arc<[usize]> {
    let mut rows = vec![NO_SINGLE_NONZERO_ROW; b_eff.ncols()];
    for (col, row_slot) in rows.iter_mut().enumerate() {
        let column = b_eff.column(col);
        let slice = column.as_slice();
        let mut single = NO_SINGLE_NONZERO_ROW;
        let mut multiple = false;
        for (row, &value) in slice.iter().enumerate() {
            if value != 0.0 {
                if single != NO_SINGLE_NONZERO_ROW {
                    multiple = true;
                    break;
                }
                single = row;
            }
        }
        if !multiple {
            *row_slot = single;
        }
    }
    rows.into()
}

impl std::fmt::Debug for StateSpaceModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateSpaceModel")
            .field("a_c", &self.a_c)
            .field("b_c", &self.b_c)
            .field("n_mat", &self.n_mat)
            .field("b_eff", &self.b_eff)
            .field("c", &self.c)
            .field("d", &self.d)
            .field("output_mode", &self.output_mode)
            .field(
                "max_discrete_eigenvalue_magnitude",
                &self.max_discrete_eigenvalue_magnitude,
            )
            .finish()
    }
}

/// The goal of a coupled scalar ideal-input solve: drive output row
/// `output_index` to `y_target` by varying input column `input_index`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSolveTarget {
    pub y_target: f64,
    pub output_index: usize,
    pub input_index: usize,
}

/// Target-independent result of a scalar ideal-input tail: the fixed output
/// `y_fixed` with the varying input held at zero and the effective gain
/// `effective_gain` per unit of that input. For any target `y_target` the
/// solved input is `(y_target - y_fixed) / effective_gain` through
/// [`ScalarFreeTail::solve_for`], the same validation and expression the
/// full scalar tails use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScalarFreeTail {
    pub(crate) y_fixed: f64,
    pub(crate) effective_gain: f64,
}

impl ScalarFreeTail {
    /// Solves this free tail for `target`, validating the target and the
    /// cached operands exactly as the full scalar tails do.
    pub(crate) fn solve_for(&self, target: ScalarSolveTarget) -> Result<f64> {
        if !target.y_target.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "target",
                index: target.output_index,
                value: target.y_target,
            });
        }
        StateSpaceModel::finish_scalar_tail(target, self.y_fixed, self.effective_gain)
    }
}

/// Persistent scratch for the scalar ideal-input solves
/// ([`StateSpaceModel::solve_for_output_input`],
/// [`StateSpaceModel::solve_for_input`],
/// [`StateSpaceModel::solve_for_scalar_input_identity_coupled`],
/// [`StateSpaceModel::solve_for_scalar_input_column_coupled`]), split into
/// the step-shared prefix and the per-call target-dependent tail. The prefix
/// producers and tails are crate-internal; external callers use the public
/// full-solve methods above, which fill the prefix and validate dimensions.
///
/// Sized once to the state dimension and reused across calls so a hot loop
/// that solves every step performs no heap allocation. The solver's owned
/// scratch must not be shared across threads; each concurrent caller passes
/// its own.
#[derive(Debug, Clone)]
pub struct SolveScratch {
    /// The input dimension of the model whose prefix currently lives in
    /// `n_x`/`b_u`/`rhs`, or `None` when no complete prefix has been filled.
    /// The tails fail closed on an unprimed scratch instead of solving
    /// against zero-filled buffers.
    prefix_input_dim: Option<usize>,
    /// Receives `N*x`: the shared per-step prefix.
    n_x: DVector<f64>,
    /// Receives `B_eff*u`: the shared per-step prefix.
    b_u: DVector<f64>,
    /// Receives the shared per-step prefix `N*x + B_eff*u`: the fixed-input
    /// RHS before the target-dependent tail. The tails must not write it:
    /// they copy it into `tail_rhs` first, so the prefix survives across the
    /// step's calls.
    rhs: DVector<f64>,
    /// Per-call copy of the shared `rhs`: the target-dependent tail (the
    /// `b_col·u_i` subtraction, the couplings, the divisions) runs here so
    /// the shared `rhs` is left untouched.
    tail_rhs: DVector<f64>,
    /// Receives the effective-gain column of an identity- or column-coupled solve.
    gain: DVector<f64>,
    /// Receives the aggregated diagonal damping per state index.
    d_agg: DVector<f64>,
    /// Target and coupling mode of the cached `gain`/effective-gain pair, or
    /// `None` when no same-step target-independent tail result is cached.
    gain_cache_key: Option<TailGainKey>,
    /// Cached effective gain paired with `gain_cache_key`.
    gain_cache_effective_gain: f64,
    /// Key of the cached target-independent free tail in `free_tail`, or
    /// `None` when no same-step projection is cached.
    free_tail_key: Option<TailFreeKey>,
    /// Cached target-independent projection paired with `free_tail_key`.
    free_tail: ScalarFreeTail,
    /// Monotonic generation of the shared prefix (`n_x`, `b_u`, `rhs`),
    /// bumped by [`StateSpaceModel::fill_shared_prefix_from_nx`] (and thus
    /// [`StateSpaceModel::fill_shared_prefix`]) and
    /// [`SolveScratch::invalidate_prefix`]; [`StateSpaceModel::fill_n_x`]
    /// alone does not bump it. A cached free tail keyed on it cannot outlive
    /// the `x` and background it was computed from.
    prefix_generation: u64,
    /// Test-visible count of same-step scalar-tail gain cache hits.
    #[cfg(test)]
    gain_cache_hits: usize,
}

/// Target key for the same-step scalar-tail gain/effective-gain reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TailGainKey {
    pub(crate) output_index: usize,
    pub(crate) input_index: usize,
    pub(crate) mode: TailGainMode,
    /// Coupling-operator generation this gain was computed against; changes
    /// on every factorization or coupling invalidation.
    pub(crate) coupling_generation: u64,
}

/// Which coupling operator produced a cached scalar-tail gain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TailGainMode {
    Uncoupled,
    IdentityCoupled,
    ColumnCoupled,
}

/// Target key for the same-step scalar-tail free projection reuse. Unlike
/// [`TailGainKey`] it includes the prefix generation and any coupling forcing
/// that enters the fixed output, so a background or driving-temperature change
/// cannot reuse a stale `y_fixed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TailFreeKey {
    output_index: usize,
    input_index: usize,
    mode: TailGainMode,
    coupling_generation: u64,
    prefix_generation: u64,
}

const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fingerprint_words(words: impl IntoIterator<Item = u64>) -> u64 {
    let mut generation = 0xcbf2_9ce4_8422_2325_u64;
    for word in words {
        generation ^= word;
        generation = generation.wrapping_mul(FNV1A_PRIME);
    }
    generation
}

/// Order-sensitive fingerprint of an identity/legacy coupling slice's
/// state indices and damping coefficients; driving temperatures only affect
/// the tail RHS, not the cached gain vector or effective gain.
fn identity_coupling_generation(couplings: &[(usize, f64, f64)]) -> u64 {
    fingerprint_words(
        couplings
            .iter()
            .flat_map(|&(idx, damping, _)| [idx as u64, damping.to_bits()]),
    )
}

/// Order-sensitive fingerprint of an identity/legacy coupling slice including
/// the forcing term, which enters the tail's fixed output `y_fixed`.
fn identity_free_tail_generation(couplings: &[(usize, f64, f64)]) -> u64 {
    fingerprint_words(
        couplings.iter().flat_map(|&(idx, damping, forcing)| {
            [idx as u64, damping.to_bits(), forcing.to_bits()]
        }),
    )
}

/// Fingerprint of the column-coupled tail's factorization generation and its
/// driving-temperature RHS; a forcing-only factorization reuse keeps the
/// coupling generation but changes `y_fixed`.
fn column_free_tail_generation(scratch: &WoodburyScratch) -> u64 {
    fingerprint_words(
        std::iter::once(scratch.coupling_generation())
            .chain(std::iter::once(scratch.m as u64))
            .chain(
                scratch.driving_temps[..scratch.m]
                    .iter()
                    .map(|t| t.to_bits()),
            ),
    )
}

impl SolveScratch {
    /// Scratch sized for a model with `state_dim` state variables.
    #[must_use]
    pub fn new(state_dim: usize) -> Self {
        Self {
            prefix_input_dim: None,
            n_x: DVector::zeros(state_dim),
            b_u: DVector::zeros(state_dim),
            rhs: DVector::zeros(state_dim),
            tail_rhs: DVector::zeros(state_dim),
            gain: DVector::zeros(state_dim),
            d_agg: DVector::zeros(state_dim),
            gain_cache_key: None,
            gain_cache_effective_gain: 0.0,
            free_tail_key: None,
            free_tail: ScalarFreeTail {
                y_fixed: 0.0,
                effective_gain: 0.0,
            },
            prefix_generation: 0,
            #[cfg(test)]
            gain_cache_hits: 0,
        }
    }

    /// The cached `N*x` shared-prefix half, filled by
    /// [`StateSpaceModel::fill_n_x`] or [`StateSpaceModel::fill_shared_prefix`].
    /// The step and balance paths read it here so one state product serves the
    /// whole step.
    #[must_use]
    pub(crate) fn n_x(&self) -> &DVector<f64> {
        &self.n_x
    }

    /// The per-state effective gain column produced by the most recent
    /// identity- or column-coupled tail call.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn d_agg(&self) -> &DVector<f64> {
        &self.d_agg
    }

    /// The shared per-step fixed-input prefix `N*x + B_eff*u`, filled by
    /// [`StateSpaceModel::fill_shared_prefix`] or
    /// [`StateSpaceModel::fill_shared_prefix_from_nx`].
    #[must_use]
    pub(crate) fn rhs(&self) -> &DVector<f64> {
        &self.rhs
    }

    /// The per-call fixed-input next-state reference produced by the most
    /// recent uncoupled, identity-coupled, or column-coupled tail call.
    #[must_use]
    pub(crate) fn tail_rhs(&self) -> &DVector<f64> {
        &self.tail_rhs
    }

    /// The per-state effective gain column produced by the most recent
    /// identity- or column-coupled tail call.
    #[must_use]
    pub(crate) fn gain(&self) -> &DVector<f64> {
        &self.gain
    }

    /// The cached effective gain for `key`, when the gain column already in
    /// `gain` was computed for the same target and coupling mode this step.
    pub(crate) fn cached_effective_gain(&mut self, key: TailGainKey) -> Option<f64> {
        let hit = self.gain_cache_key == Some(key);
        #[cfg(test)]
        if hit {
            self.gain_cache_hits += 1;
        }
        hit.then_some(self.gain_cache_effective_gain)
    }

    /// Test-visible count of same-step scalar-tail gain cache hits.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn gain_cache_hits(&self) -> usize {
        self.gain_cache_hits
    }

    /// Records a freshly computed gain column and effective gain under `key`.
    pub(crate) fn record_effective_gain(&mut self, key: TailGainKey, effective_gain: f64) {
        self.gain_cache_key = Some(key);
        self.gain_cache_effective_gain = effective_gain;
    }

    /// The key of the cached gain column, if any, so downstream coefficients
    /// derived from the same target can key their own same-step reuse.
    #[must_use]
    pub(crate) fn gain_cache_key(&self) -> Option<TailGainKey> {
        self.gain_cache_key
    }

    /// The cached free tail for `key`, when the target-independent projection
    /// already in `tail_rhs`/`gain` was computed for the same site, coupling
    /// operator, forcing, and prefix generation this step.
    fn cached_free_tail(&self, key: TailFreeKey) -> Option<ScalarFreeTail> {
        (self.free_tail_key == Some(key)).then_some(self.free_tail)
    }

    /// Records a freshly computed free tail and its key. The per-call
    /// `tail_rhs`/`gain`/`d_agg` buffers already hold the same projection, so
    /// a later hit for this key leaves them valid for the floor fold.
    fn record_free_tail(&mut self, key: TailFreeKey, tail: ScalarFreeTail) {
        self.free_tail_key = Some(key);
        self.free_tail = tail;
    }

    /// Clears the same-step target-independent free-tail cache because the
    /// background, coupling forcing, or model it was computed against changed.
    pub(crate) fn invalidate_free_tail_cache(&mut self) {
        self.free_tail_key = None;
        self.free_tail = ScalarFreeTail {
            y_fixed: 0.0,
            effective_gain: 0.0,
        };
    }

    /// Clears the same-step scalar-tail gain/effective-gain cache because the
    /// coupling operator or model it was computed against changed.
    pub(crate) fn invalidate_gain_cache(&mut self) {
        self.gain_cache_key = None;
        self.gain_cache_effective_gain = 0.0;
        self.invalidate_free_tail_cache();
    }

    /// Marks the shared prefix and any same-step tail projection cache as
    /// stale so a tail cannot read old buffers.
    pub(crate) fn invalidate_prefix(&mut self) {
        self.prefix_input_dim = None;
        self.prefix_generation = self.prefix_generation.wrapping_add(1);
        self.invalidate_gain_cache();
    }
}

/// Maximum number of column couplings validated on the stack without heap
/// allocation; larger coupling sets fall back to [`WoodburyScratch`].
pub(crate) const MAX_STACK_COUPLINGS: usize = 16;

/// Stack-buffered column-coupling factorization for read-only validation.
///
/// Borrows the model and couplings it factors, so a mismatched model is
/// unrepresentable, and owns no heap allocation.
pub(crate) struct StackColumnCouplingFactorization<'a> {
    model: &'a StateSpaceModel,
    couplings: &'a [ColumnCoupling],
    factorization: CouplingFactorization,
    lu: [f64; MAX_STACK_COUPLINGS * MAX_STACK_COUPLINGS],
    pivots: [usize; MAX_STACK_COUPLINGS],
}

impl StackColumnCouplingFactorization<'_> {
    /// Effective gain of `output_index` per unit of `input_index` under the
    /// factored column couplings, accumulated without heap allocation. Matches
    /// [`StateSpaceModel::column_coupled_effective_gain`] bit-for-bit and
    /// reports the same typed errors.
    pub(crate) fn effective_gain(&self, output_index: usize, input_index: usize) -> Result<f64> {
        let mut rhs = [0.0_f64; MAX_STACK_COUPLINGS];
        let mut dq = [0.0_f64; MAX_STACK_COUPLINGS];
        column_coupled_effective_gain_from_factors(
            self.model,
            self.couplings,
            self.factorization,
            &self.lu,
            &self.pivots,
            &mut rhs,
            &mut dq,
            output_index,
            input_index,
        )
    }
}

/// Effective gain of `output_index` per unit of `input_index` from an
/// already-factored coupling matrix, streaming each state row into the
/// `effective_gain` sum. Shared by stack validation and the persistent
/// validation scratch; requires `rhs`/`dq` buffers of at least
/// `couplings.len()` and allocates nothing.
#[allow(clippy::too_many_arguments)]
fn column_coupled_effective_gain_from_factors(
    model: &StateSpaceModel,
    couplings: &[ColumnCoupling],
    factorization: CouplingFactorization,
    lu: &[f64],
    pivots: &[usize],
    rhs: &mut [f64],
    dq: &mut [f64],
    output_index: usize,
    input_index: usize,
) -> Result<f64> {
    if output_index >= model.output_dim() {
        return Err(StateSpaceError::OutputIndexOutOfBounds {
            output_index,
            output_dim: model.output_dim(),
        });
    }
    if input_index >= model.input_dim() {
        return Err(StateSpaceError::InputIndexOutOfBounds {
            index: input_index,
            input_dim: model.input_dim(),
        });
    }
    let n = model.state_dim();
    let m = couplings.len();
    for (k, coupling) in couplings.iter().enumerate() {
        rhs[k] = -coupling.conductance_w_k * model.b_eff[(coupling.state_idx, input_index)];
    }
    solve_factored_into(factorization, m, lu, pivots, &rhs[..m], &mut dq[..m], "dq")?;
    let mut effective_gain = model.d[(output_index, input_index)];
    for i in 0..n {
        let mut gain_i = model.b_eff[(i, input_index)];
        for (k, coupling) in couplings.iter().enumerate() {
            gain_i += dq[k] * model.b_eff[(i, coupling.input_col)];
        }
        if !gain_i.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "effective_gain_vector",
                index: i,
                value: gain_i,
            });
        }
        effective_gain += model.c[(output_index, i)] * gain_i;
    }
    if !effective_gain.is_finite() {
        return Err(StateSpaceError::NonFiniteCouplingValue {
            stage: "effective_gain",
            index: output_index,
            value: effective_gain,
        });
    }
    Ok(effective_gain)
}

/// Factorization selected for the active `M = I_m + H B_d[I, C]` system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CouplingFactorization {
    /// No coupling set has been factored into this scratch yet.
    Unfactored,
    /// Zero couplings: the coupled step and response are the uncoupled ones.
    Empty,
    /// One coupling: the scalar pivot lives in `lu[0]`.
    Scalar,
    /// Two couplings: the closed-form inverse lives in `lu[0..4]`.
    ClosedTwo,
    /// General partial-pivoting LU stored in `lu[0..m*m]` with row swaps in
    /// `pivots[0..m]`.
    Lu,
}

/// Persistent zero-allocation scratch for full-column Woodbury coupling.
///
/// The scratch owns the preallocated `m x m` factorization storage, coupling
/// metadata, state-sized response buffers, and dedicated committed copies of
/// the last forward step's `B_d u` and `q`. A caller factors the step's
/// coalesced couplings once, runs the forward step and any linear response
/// solves against that factorization, and calls [`Self::commit_step_products`]
/// before a trial solve so scratch reuse cannot overwrite the committed
/// balances. The active factorization is tied to its source model: refactor
/// after every model switch, including switches between scheduled flow variants.
#[derive(Debug, Clone)]
pub struct WoodburyScratch {
    state_dim: usize,
    factored_input_dim: Option<usize>,
    max_couplings: usize,
    factorization: CouplingFactorization,
    m: usize,
    /// Active matrix factors: scalar pivot, 2x2 inverse, or m x m LU.
    lu: Vec<f64>,
    /// Partial-pivoting row swaps for the LU path.
    pivots: Vec<usize>,
    /// Coupling-row right-hand side, length `max_couplings`.
    rhs: Vec<f64>,
    /// Coupling-row correction from the most recent forward step.
    q: Vec<f64>,
    /// Coupling-row sensitivity from the most recent response solve.
    dq: Vec<f64>,
    /// Active coupling operator identity copied at factorization time.
    state_indices: Vec<usize>,
    input_cols: Vec<usize>,
    conductances: Vec<f64>,
    /// RHS driving temperatures of the active couplings, refreshed from the
    /// current couplings whenever the factorization is reused.
    driving_temps: Vec<f64>,
    /// Working `B_d u` from the most recent forward step.
    b_u: DVector<f64>,
    /// Working `x_raw = A_d x + B_d u` from the most recent forward step.
    x_raw: DVector<f64>,
    /// Dedicated committed `B_d u` isolated from trial solves.
    committed_b_u: DVector<f64>,
    /// Dedicated committed `q` isolated from trial solves.
    committed_q: Vec<f64>,
    committed_m: usize,
    /// Monotonic generation incremented whenever the active factorization is
    /// invalidated or replaced, so callers can key coupling-dependent caches.
    coupling_generation: u64,
}

impl WoodburyScratch {
    /// Restores the construction-time coupling-metadata capacities a cloned
    /// scratch loses, so the first post-restore factorization allocates
    /// nothing.
    pub(crate) fn ensure_restore_capacities(&mut self) {
        let capacity = self.max_couplings;
        for buf in [&mut self.state_indices, &mut self.input_cols] {
            if buf.capacity() < capacity {
                buf.reserve_exact(capacity.saturating_sub(buf.len()));
            }
        }
        for buf in [&mut self.conductances, &mut self.driving_temps] {
            if buf.capacity() < capacity {
                buf.reserve_exact(capacity.saturating_sub(buf.len()));
            }
        }
        if self.committed_q.len() < capacity {
            self.committed_q.resize(capacity, 0.0);
        }
    }

    /// Stages the rehydration [`Self::ensure_restore_capacities`] would
    /// perform, or `None` when the live scratch already holds the capacities,
    /// so a restore commit rehydrates a cloned solver's scratch without
    /// allocating.
    pub(crate) fn restore_replacement_if_needed(&self) -> Option<Self> {
        let capacity = self.max_couplings;
        let needs_rehydration = self.state_indices.capacity() < capacity
            || self.input_cols.capacity() < capacity
            || self.conductances.capacity() < capacity
            || self.driving_temps.capacity() < capacity
            || self.committed_q.len() < capacity;
        if !needs_rehydration {
            return None;
        }
        let mut replacement = self.clone();
        replacement.ensure_restore_capacities();
        replacement.invalidate_factorization();
        Some(replacement)
    }

    /// A full-capacity scratch for a staged restore factorization, seeded from
    /// this scratch's generation so cache keys stay distinct from pre-restore
    /// factorizations.
    pub(crate) fn fresh_for_restore(&self) -> Self {
        let mut fresh = Self::new(self.state_dim, self.max_couplings);
        fresh.coupling_generation = self.coupling_generation;
        fresh
    }

    /// Allocates scratch for `state_dim` states and at most `max_couplings`
    /// active column couplings. Every hot-path operation reuses these buffers.
    #[must_use]
    pub fn new(state_dim: usize, max_couplings: usize) -> Self {
        let matrix_len = max_couplings.saturating_mul(max_couplings);
        Self {
            state_dim,
            factored_input_dim: None,
            max_couplings,
            factorization: CouplingFactorization::Unfactored,
            m: 0,
            lu: vec![0.0; matrix_len],
            pivots: vec![0; max_couplings],
            rhs: vec![0.0; max_couplings],
            q: vec![0.0; max_couplings],
            dq: vec![0.0; max_couplings],
            state_indices: Vec::with_capacity(max_couplings),
            input_cols: Vec::with_capacity(max_couplings),
            conductances: Vec::with_capacity(max_couplings),
            driving_temps: Vec::with_capacity(max_couplings),
            b_u: DVector::zeros(state_dim),
            x_raw: DVector::zeros(state_dim),
            committed_b_u: DVector::zeros(state_dim),
            committed_q: vec![0.0; max_couplings],
            committed_m: 0,
            coupling_generation: 0,
        }
    }

    /// Working `B_d u` computed by the most recent forward step.
    #[cfg(test)]
    #[must_use]
    pub fn b_u(&self) -> &DVector<f64> {
        &self.b_u
    }

    /// Working `x_raw = A_d x + B_d u` computed by the most recent forward step.
    #[cfg(test)]
    #[must_use]
    pub fn x_raw(&self) -> &DVector<f64> {
        &self.x_raw
    }

    /// Working coupling correction `q` computed by the most recent forward step.
    #[cfg(test)]
    #[must_use]
    pub fn q(&self) -> &[f64] {
        &self.q[..self.m]
    }

    /// Committed `B_d u` captured by [`Self::commit_step_products`].
    #[must_use]
    pub fn committed_b_u(&self) -> &DVector<f64> {
        &self.committed_b_u
    }

    /// Committed coupling correction `q` captured by
    /// [`Self::commit_step_products`].
    #[must_use]
    pub fn committed_q(&self) -> &[f64] {
        &self.committed_q[..self.committed_m]
    }

    /// Copies the current forward step's `B_d u` and `q` into the dedicated
    /// committed buffers. Call after the step whose products must survive
    /// trial solves and before any trial response or forward step reuses the
    /// scratch.
    #[inline]
    pub fn commit_step_products(&mut self) {
        self.committed_b_u
            .as_mut_slice()
            .copy_from_slice(self.b_u.as_slice());
        self.committed_q[..self.m].copy_from_slice(&self.q[..self.m]);
        self.committed_m = self.m;
    }

    fn invalidate(&mut self) {
        self.factorization = CouplingFactorization::Unfactored;
        self.factored_input_dim = None;
        self.m = 0;
        self.state_indices.clear();
        self.input_cols.clear();
        self.conductances.clear();
        self.driving_temps.clear();
        self.coupling_generation = self.coupling_generation.wrapping_add(1);
    }

    /// Generation of the active coupling factorization, incremented on every
    /// factorization attempt and invalidation.
    #[must_use]
    pub(crate) fn coupling_generation(&self) -> u64 {
        self.coupling_generation
    }

    /// Number of active column couplings in the current factorization.
    #[inline]
    #[must_use]
    pub(crate) fn coupling_count(&self) -> usize {
        self.m
    }

    /// Coupling state rows of the current factorization, in coupling order.
    #[inline]
    #[must_use]
    pub(crate) fn coupling_state_indices(&self) -> &[usize] {
        &self.state_indices[..self.m]
    }

    /// Coupling input columns of the current factorization, in coupling order.
    #[inline]
    #[must_use]
    pub(crate) fn coupling_input_cols(&self) -> &[usize] {
        &self.input_cols[..self.m]
    }

    /// Solves the coupling response `dq = -M^{-1} H v[I]` for a raw vector's
    /// values at the active coupling state rows, writing `dq` into `out`.
    #[inline]
    pub(crate) fn solve_coupling_response_into(
        &mut self,
        raw_at_states: &[f64],
        out: &mut [f64],
    ) -> Result<()> {
        let m = self.m;
        if raw_at_states.len() < m || out.len() < m {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "coupling response buffers {} / {} are shorter than {m} couplings",
                raw_at_states.len(),
                out.len()
            )));
        }
        for (k, (&value, (slot, &conductance))) in raw_at_states
            .iter()
            .zip(self.rhs.iter_mut().zip(self.conductances.iter()))
            .enumerate()
            .take(m)
        {
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupling_rhs",
                    index: k,
                    value,
                });
            }
            *slot = -conductance * value;
        }
        self.solve_rhs_into_dq()?;
        out[..m].copy_from_slice(&self.dq[..m]);
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn solve_scalar_coupling_response(&mut self, raw_at_state: f64) -> Result<f64> {
        if !raw_at_state.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                value: raw_at_state,
            });
        }
        let rhs = -self.conductances[0] * raw_at_state;
        if !rhs.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                value: rhs,
            });
        }
        self.rhs[0] = rhs;
        let value = rhs / self.lu[0];
        if !value.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "dq",
                index: 0,
                value,
            });
        }
        self.dq[0] = value;
        Ok(value)
    }

    #[inline]
    pub(crate) fn coupling_is_closed_two(&self) -> bool {
        matches!(self.factorization, CouplingFactorization::ClosedTwo)
    }

    #[inline(always)]
    pub(crate) fn solve_closed_two_coupling_response(
        &mut self,
        raw0: f64,
        raw1: f64,
    ) -> Result<(f64, f64)> {
        if !raw0.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                value: raw0,
            });
        }
        if !raw1.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 1,
                value: raw1,
            });
        }
        let rhs0 = -self.conductances[0] * raw0;
        let rhs1 = -self.conductances[1] * raw1;
        if !rhs0.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                value: rhs0,
            });
        }
        if !rhs1.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 1,
                value: rhs1,
            });
        }
        self.rhs[0] = rhs0;
        self.rhs[1] = rhs1;
        let q0 = self.lu[0] * rhs0 + self.lu[1] * rhs1;
        let q1 = self.lu[2] * rhs0 + self.lu[3] * rhs1;
        if !q0.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "dq",
                index: 0,
                value: q0,
            });
        }
        if !q1.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "dq",
                index: 1,
                value: q1,
            });
        }
        self.dq[0] = q0;
        self.dq[1] = q1;
        Ok((q0, q1))
    }

    /// Structural fingerprint of the active coupling operator (indices and
    /// conductances; driving temperatures do not alter linear responses).
    /// Returns None until the operator is factorized.
    #[must_use]
    pub(crate) fn coupling_operator_signature(&self) -> Option<u64> {
        if matches!(self.factorization, CouplingFactorization::Unfactored) || self.m == 0 {
            return None;
        }
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        hash ^= self.m as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        for i in 0..self.m {
            for word in [
                self.state_indices[i] as u64,
                self.input_cols[i] as u64,
                self.conductances[i].to_bits(),
            ] {
                hash ^= word;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        Some(hash)
    }

    /// Whether this scratch holds a valid factorization for `couplings`'
    /// operator identity, refreshing its RHS driving temperatures to the
    /// current couplings when it does. The factorized matrix depends only on
    /// the state indices, input columns, and conductance bits; driving
    /// temperatures enter only the RHS `q = H (T_drive - x_raw[I])`, so a
    /// forcing-only change reuses the factorization while solving against the
    /// current driving temperatures. Returns `false` when the scratch is
    /// unfactored, the operator differs, or a driving temperature is
    /// non-finite.
    #[inline]
    pub(crate) fn reuse_factorization_for_couplings(
        &mut self,
        couplings: &[ColumnCoupling],
    ) -> bool {
        if self.factorization == CouplingFactorization::Unfactored || self.m != couplings.len() {
            return false;
        }
        if self.m == 1 {
            let coupling = &couplings[0];
            if self.state_indices[0] != coupling.state_idx
                || self.input_cols[0] != coupling.input_col
                || self.conductances[0].to_bits() != coupling.conductance_w_k.to_bits()
                || !coupling.driving_temp_c.is_finite()
            {
                return false;
            }
            self.driving_temps[0] = coupling.driving_temp_c;
            return true;
        }
        let operator_matches = self.state_indices[..self.m]
            .iter()
            .zip(&self.input_cols[..self.m])
            .zip(&self.conductances[..self.m])
            .zip(couplings)
            .all(|(((&state_idx, &input_col), &conductance), coupling)| {
                state_idx == coupling.state_idx
                    && input_col == coupling.input_col
                    && conductance.to_bits() == coupling.conductance_w_k.to_bits()
                    && coupling.driving_temp_c.is_finite()
            });
        if !operator_matches {
            return false;
        }
        for (slot, coupling) in self.driving_temps[..self.m].iter_mut().zip(couplings) {
            *slot = coupling.driving_temp_c;
        }
        true
    }

    /// Invalidates the active factorization and clears its coupling metadata so
    /// callers cannot leave a half-cleared scratch.
    pub(crate) fn invalidate_factorization(&mut self) {
        if self.factorization != CouplingFactorization::Unfactored || self.m != 0 {
            self.invalidate();
        }
    }

    fn solve_rhs_into_q(&mut self) -> Result<()> {
        let m = self.m;
        let WoodburyScratch {
            factorization,
            lu,
            pivots,
            rhs,
            q,
            ..
        } = self;
        solve_factored_into(*factorization, m, lu, pivots, &rhs[..m], &mut q[..m], "q")
    }

    #[inline]
    fn solve_rhs_into_dq(&mut self) -> Result<()> {
        let m = self.m;
        let WoodburyScratch {
            factorization,
            lu,
            pivots,
            rhs,
            dq,
            ..
        } = self;
        solve_factored_into(*factorization, m, lu, pivots, &rhs[..m], &mut dq[..m], "dq")
    }

    /// Effective gain of `output_index` per unit of `input_index` under this
    /// scratch's active factorization, computed in-place without allocating.
    /// Matches [`StateSpaceModel::column_coupled_effective_gain`] bit-for-bit
    /// and reports the same typed errors.
    pub(crate) fn effective_gain(
        &mut self,
        model: &StateSpaceModel,
        couplings: &[ColumnCoupling],
        output_index: usize,
        input_index: usize,
    ) -> Result<f64> {
        model.validate_coupling_scratch(self)?;
        if self.m != couplings.len() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "coupling scratch holds {} couplings but {} were supplied",
                self.m,
                couplings.len()
            )));
        }
        let m = self.m;
        let WoodburyScratch {
            factorization,
            lu,
            pivots,
            rhs,
            dq,
            ..
        } = self;
        column_coupled_effective_gain_from_factors(
            model,
            couplings,
            *factorization,
            &lu[..m * m],
            &pivots[..m],
            &mut rhs[..m],
            &mut dq[..m],
            output_index,
            input_index,
        )
    }
}

/// Stability diagnostic payload returned by eigenvalue checks.
#[derive(Debug, Clone)]
pub struct StabilityResult {
    pub continuous_stable: bool,
    pub discrete_stable: bool,
    pub near_unity_eigenvalues: Vec<(usize, Complex<f64>)>,
}

/// Verdict from [`StateSpaceModel::verify_stability`].
#[derive(Debug, Clone, PartialEq)]
pub enum StabilityVerdict {
    /// All discrete eigenvalue magnitudes are within the unit circle.
    Stable,
    /// At least one eigenvalue magnitude exceeds 1 + epsilon.
    MarginallyUnstable { max_eigenvalue_magnitude: f64 },
}

impl StateSpaceModel {
    /// Constructs a fully-discrete model from pre-discretized matrices.
    ///
    /// The step is `x[k+1] = A_d*x + B_d*u`.
    pub fn from_discrete(
        a_d: DMatrix<f64>,
        b_d: DMatrix<f64>,
        c: DMatrix<f64>,
        d: DMatrix<f64>,
    ) -> Result<Self> {
        validate_state_space_dimensions(&a_d, &b_d, &c, &d)?;

        let gershgorin_bound = gershgorin_spectral_radius(&a_d);
        if gershgorin_bound >= 1.0 + 1e-10 {
            tracing::warn!(
                gershgorin_bound,
                "Gershgorin discrete spectral bound exceeds unity; system may be unstable"
            );
        }
        let (n_zero, b_zero, b_zero_reusable, u_zero) =
            precompute_zero_operand_products(&a_d, &b_d);
        let single_nonzero_b_row = single_nonzero_b_rows(&b_d);
        Ok(Self {
            a_c: None,
            b_c: None,
            n_mat: a_d,
            b_eff: b_d,
            output_mode: classify_output_mode(&c, &d),
            c,
            d,
            max_discrete_eigenvalue_magnitude: gershgorin_bound,
            gershgorin_false_positive: false,
            n_zero,
            b_zero,
            b_zero_reusable,
            u_zero,
            single_nonzero_b_row,
        })
    }

    /// Number of state variables.
    pub fn state_dim(&self) -> usize {
        self.n_mat.nrows()
    }

    /// Number of inputs.
    pub fn input_dim(&self) -> usize {
        self.b_eff.ncols()
    }

    /// Number of outputs (rows of C).
    pub fn output_dim(&self) -> usize {
        self.c.nrows()
    }

    /// Gershgorin spectral radius upper bound for the discrete state matrix `A_d`.
    ///
    /// Always set for all construction paths; `bound < 1.0` does not guarantee
    /// stability (Gershgorin is conservative) but `bound >= 1.0` is a strong
    /// instability signal. `tracing::warn!` is emitted at construction when
    /// `bound >= 1.0 + 1e-10`.
    pub fn max_discrete_eigenvalue_magnitude(&self) -> f64 {
        self.max_discrete_eigenvalue_magnitude
    }

    /// Explicit-half matrix N = A_d (or caller-supplied for discrete-path).
    pub fn n_mat(&self) -> &DMatrix<f64> {
        &self.n_mat
    }

    /// Discrete input matrix B_d (ZOH-discretized, or caller-supplied for discrete-path).
    pub fn b_eff(&self) -> &DMatrix<f64> {
        &self.b_eff
    }

    /// Continuous-time system matrix, if built from `from_continuous()`.
    pub fn a_c(&self) -> Option<&DMatrix<f64>> {
        self.a_c.as_ref()
    }

    /// Continuous-time input matrix, if built from `from_continuous()`.
    pub fn b_c(&self) -> Option<&DMatrix<f64>> {
        self.b_c.as_ref()
    }

    /// Read-only output matrix `C` of `y = C·x + D·u`.
    pub fn c(&self) -> &DMatrix<f64> {
        &self.c
    }

    /// Read-only feedthrough matrix `D` of `y = C·x + D·u`.
    pub fn d(&self) -> &DMatrix<f64> {
        &self.d
    }

    /// Computes the steady-state solution for constant input u.
    ///
    /// Continuous path: solves `A_c·x = -B_c·u`.
    /// Discrete path: solves `(I - N)*x = B_eff*u`.
    /// Returns None if the system matrix is singular (e.g., integrating
    /// system) or if the LU solve yields a non-finite entry (a subnormal
    /// pivot can overflow the triangular back-substitution without the
    /// factorization reporting singularity).
    pub fn steady_state(&self, u: &DVector<f64>) -> Option<DVector<f64>> {
        self.steady_state_columns(u, &[]).map(|(x, _)| x)
    }

    /// Computes the steady state for `u` together with the state response
    /// columns `∂x_ss/∂u[column]` for each requested input column, factoring
    /// the steady-state matrix once.
    ///
    /// The returned response vector `g_c` satisfies
    /// `steady_state(u + δ·e_c) == x_base + δ·g_c` for every finite `δ`.
    /// Returns `None` if the matrix is singular, any requested column is out
    /// of bounds, or any solve yields a non-finite entry.
    pub(crate) fn steady_state_columns(
        &self,
        u: &DVector<f64>,
        columns: &[usize],
    ) -> Option<(DVector<f64>, Vec<DVector<f64>>)> {
        let input_dim = self.input_dim();
        if columns.iter().any(|&column| column >= input_dim) {
            return None;
        }
        if let (Some(a_c), Some(b_c)) = (&self.a_c, &self.b_c) {
            let lu = a_c.clone().lu();
            let x_base = lu.solve(&-(b_c * u))?;
            if !x_base.iter().all(|v| v.is_finite()) {
                return None;
            }
            let mut responses = Vec::with_capacity(columns.len());
            for &column in columns {
                let response = lu.solve(&(-b_c.column(column).into_owned()))?;
                if !response.iter().all(|v| v.is_finite()) {
                    return None;
                }
                responses.push(response);
            }
            Some((x_base, responses))
        } else {
            // This branch is only correct when n_mat = A_d (from_discrete path).
            // For from_continuous models, a_c/b_c are always Some and the branch above handles it.
            debug_assert!(
                self.a_c.is_none(),
                "discrete steady_state_columns branch reached with a_c present"
            );
            let n = self.state_dim();
            let lhs = DMatrix::<f64>::identity(n, n) - &self.n_mat;
            let lu = lhs.lu();
            let x_base = lu.solve(&(&self.b_eff * u))?;
            if !x_base.iter().all(|v| v.is_finite()) {
                return None;
            }
            let mut responses = Vec::with_capacity(columns.len());
            for &column in columns {
                let response = lu.solve(&self.b_eff.column(column).into_owned())?;
                if !response.iter().all(|v| v.is_finite()) {
                    return None;
                }
                responses.push(response);
            }
            Some((x_base, responses))
        }
    }

    /// Constructs from continuous A_c, B_c using ZOH (matrix exponential) discretization.
    ///
    /// ZOH is unconditionally stable and matches OCHRE's approach. The step becomes:
    /// `x[k+1] = A_d*x[k] + B_d*u[k]`. State-dependent conductance coupling enters
    /// through the per-step coupling APIs.
    pub fn from_continuous(
        a_c: &DMatrix<f64>,
        b_c: &DMatrix<f64>,
        dt: f64,
        output_mapping: &OutputMapping,
    ) -> Result<Self> {
        validate_continuous_dimensions(a_c, b_c)?;
        if !dt.is_finite() || dt < 0.0 {
            return Err(StateSpaceError::InvalidTimestep(dt));
        }

        let n = a_c.nrows();
        let (c, d) = build_output_matrices(n, b_c.ncols(), output_mapping)?;
        Self::from_continuous_matrices(a_c, b_c, dt, c, d)
    }

    /// Re-discretizes the same output mapping against updated continuous-time
    /// matrices. Used by the thermal solver when a live ventilation recovery
    /// change updates a scheduled-flow variant's continuous zone conductance
    /// while preserving the model's states, inputs, and outputs.
    pub(crate) fn rederive_continuous(
        &self,
        a_c: &DMatrix<f64>,
        b_c: &DMatrix<f64>,
        dt: f64,
    ) -> Result<Self> {
        if a_c.nrows() != self.c.ncols()
            || a_c.ncols() != self.c.ncols()
            || b_c.nrows() != a_c.nrows()
            || b_c.ncols() != self.d.ncols()
            || self.d.nrows() != self.c.nrows()
        {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "rederived continuous matrices {}x{}/{}x{} do not match output dimensions {}x{}/{}x{} and state dimension {}",
                a_c.nrows(),
                a_c.ncols(),
                b_c.nrows(),
                b_c.ncols(),
                self.c.nrows(),
                self.c.ncols(),
                self.d.nrows(),
                self.d.ncols(),
                self.n_mat.nrows()
            )));
        }
        Self::from_continuous_matrices(a_c, b_c, dt, self.c.clone(), self.d.clone())
    }

    fn from_continuous_matrices(
        a_c: &DMatrix<f64>,
        b_c: &DMatrix<f64>,
        dt: f64,
        c: DMatrix<f64>,
        d: DMatrix<f64>,
    ) -> Result<Self> {
        validate_continuous_dimensions(a_c, b_c)?;
        if !dt.is_finite() || dt < 0.0 {
            return Err(StateSpaceError::InvalidTimestep(dt));
        }

        let (a_d, b_d) = discretize_auto(a_c, b_c, dt)?;

        // Stability check on discrete A_d.
        //
        // Tiered approach:
        //   1. Fast Gershgorin pass (O(n²)) for the common stable case.
        //   2. Singular A_c exemption: ZOH maps a singular A_c's zero pole
        //      to a discrete eigenvalue at exactly |λ|=1; the explicit step
        //      x[k+1] = N*x[k] + B_eff*u[k] amplifies each mode by its
        //      eigenvalue magnitude in N, so a pole at unity is bounded
        //      (non-amplifying), not divergent.
        //   3. Full eigenvalue fallback: Gershgorin is sufficient but not
        //      necessary — strong off-diagonal coupling (e.g. multi-zone RC
        //      networks) can overestimate the spectral radius above 1.0 even
        //      when all true eigenvalues lie within the unit circle.
        let continuous_stable = gershgorin_continuous_stable(a_c);
        let gershgorin_bound = gershgorin_spectral_radius(&a_d);
        let discrete_stable = gershgorin_bound < 1.0 + 1e-10;
        let mut gershgorin_false_positive = false;

        if !continuous_stable || !discrete_stable {
            let a_c_singular = is_singular(a_c);
            if a_c_singular && gershgorin_bound <= 1.0 + 1e-10 {
                // Existing exemption: singular A_c within Gershgorin tolerance.
                // ZOH maps the zero pole to a discrete eigenvalue at exactly
                // |λ| = 1: the explicit step's amplification for that mode is
                // 1 (bounded, neither growing nor decaying), and the
                // Gershgorin bound upper-bounds every eigenvalue magnitude of
                // N by unity, so the explicit discrete step that remains is
                // bounded by construction and needs no implicit solve.
            } else {
                // Gershgorin flagged potential instability — attempt full
                // eigenvalue decomposition before rejecting.
                let eigen_ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    eigenvalue_check(a_c, &a_d)
                }));
                match eigen_ok {
                    Ok(Ok(stable_result)) => {
                        // False positive: Gershgorin bound exceeded unity but
                        // all true eigenvalues are within the unit circle.
                        tracing::warn!(
                            gershgorin_bound,
                            continuous_stable = stable_result.continuous_stable,
                            discrete_stable = stable_result.discrete_stable,
                            "Gershgorin spectral bound exceeded unity but full eigenvalue check confirms stability; proceeding"
                        );
                        gershgorin_false_positive = true;
                    }
                    Ok(Err(unstable)) => {
                        return Err(StateSpaceError::UnstableSystem(unstable));
                    }
                    Err(_) => {
                        // Schur QR panicked; fall back to conservative
                        // rejection based on Gershgorin bounds.
                        return Err(StateSpaceError::UnstableSystem(StabilityResult {
                            continuous_stable,
                            discrete_stable,
                            near_unity_eigenvalues: Vec::new(),
                        }));
                    }
                }
            }
        }

        if gershgorin_bound > NEAR_UNITY_EIGENVALUE_THRESHOLD {
            tracing::warn!(
                gershgorin_bound,
                "Gershgorin discrete spectral bound near unity; convergence may be slow"
            );
        }

        // Invariant check removed: calling eigenvalue_check unconditionally on every
        // from_continuous call stalls on large RC matrices (nalgebra Schur QR has
        // unlimited iterations). The fallback path above already runs eigenvalue_check
        // when Gershgorin flags instability. The common stable path does not need it.

        let (n_zero, b_zero, b_zero_reusable, u_zero) =
            precompute_zero_operand_products(&a_d, &b_d);
        let single_nonzero_b_row = single_nonzero_b_rows(&b_d);
        Ok(Self {
            a_c: Some(a_c.clone()),
            b_c: Some(b_c.clone()),
            n_mat: a_d,
            b_eff: b_d,
            output_mode: classify_output_mode(&c, &d),
            c,
            d,
            max_discrete_eigenvalue_magnitude: gershgorin_bound,
            gershgorin_false_positive,
            n_zero,
            b_zero,
            b_zero_reusable,
            u_zero,
            single_nonzero_b_row,
        })
    }

    /// Whether this model's construction was accepted by the eigenvalue
    /// fallback after the Gershgorin bound flagged it unstable (the
    /// construction diagnostic the per-model record replaces the
    /// process-global counter with).
    pub fn gershgorin_false_positive(&self) -> bool {
        self.gershgorin_false_positive
    }

    /// Zero-allocation step: x[k+1] = N·`x[k]` + B_eff·`u[k]`.
    pub fn step_into(&self, x: &DVector<f64>, u: &DVector<f64>, buf: &mut DVector<f64>) {
        buf.gemv(1.0, &self.n_mat, x, 0.0); // buf = N*x
        buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff*u
    }

    /// Convenience step that allocates a new vector (use `step_into` for hot paths).
    pub fn step(&self, x: &DVector<f64>, u: &DVector<f64>) -> DVector<f64> {
        let mut buf = DVector::zeros(x.len());
        self.step_into(x, u, &mut buf);
        buf
    }

    /// Computes output from current state/input: `y[k]` = C * `x[k]` + D * `u[k]`.
    pub fn output(&self, x: &DVector<f64>, u: &DVector<f64>) -> DVector<f64> {
        let mut y = DVector::zeros(self.c.nrows());
        let mut du = DVector::zeros(self.c.nrows());
        self.output_into(x, u, &mut y, &mut du);
        y
    }

    /// Zero-allocation output: writes `y = C·x + D·u` into `y`, using
    /// `du_scratch` for the `D·u` half.
    ///
    /// Both buffers must have shape (`output_dim()`); they are persistent
    /// buffers on hot-path callers.
    ///
    /// For a `DirectOneHotZeroD` model (`C` exactly one-hot, `D` exactly
    /// zero) each output row selects one state, so the dense matvecs are
    /// replaced by an O(n_outputs) copy that is bitwise equal to the dense
    /// form, signed zero included. The `D·u` half is the signed zero the
    /// products accumulate, `-0.0` only when every `u` is negative. Non-finite
    /// `x`/`u` fall back to the dense products, whose `0.0 * ±Inf` and
    /// `0.0 * NaN` terms the copy cannot reproduce.
    #[inline]
    pub fn output_into(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y: &mut DVector<f64>,
        du_scratch: &mut DVector<f64>,
    ) {
        let OutputMode::DirectOneHotZeroD(one_hot) = &self.output_mode else {
            self.dense_output_into(x, u, y, du_scratch);
            return;
        };

        let mut all_finite = true;
        let mut all_x_neg = true;
        for &v in x.iter() {
            all_finite &= v.is_finite();
            all_x_neg &= v.is_sign_negative();
        }
        let mut all_u_neg = !u.is_empty();
        for &v in u.iter() {
            all_finite &= v.is_finite();
            all_u_neg &= v.is_sign_negative();
        }
        if !all_finite {
            self.dense_output_into(x, u, y, du_scratch);
            return;
        }

        // `D` is all `+0.0`, so every `D·u` entry is the signed zero the
        // products accumulate: `-0.0` only when every `u` is negative.
        let du = if all_u_neg { -0.0 } else { 0.0 };
        for (i, &state) in one_hot.iter().enumerate() {
            du_scratch[i] = du;
            let selected = x[state];
            // `C·x` row i is `selected` unless `selected` is `-0.0` and some
            // other `x` entry is non-negative, where the accumulated `+0.0`
            // product flips the signed zero. `y` then adds the `D·u` half, so
            // `-0.0` survives only when both halves are `-0.0`.
            y[i] = if selected != 0.0 {
                selected
            } else if selected.is_sign_negative() && all_x_neg && all_u_neg {
                -0.0
            } else {
                0.0
            };
        }
    }

    /// Dense `y = C·x + D·u`, the `General` output path and the non-finite
    /// fallback of the one-hot path. The products are the same `mul_to` calls
    /// the owned form `&c * x + &d * u` makes, and the scratch is added
    /// elementwise into `y` as `y[i] + du[i]`, the same operations in the same
    /// order, so the result is bitwise equal.
    fn dense_output_into(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y: &mut DVector<f64>,
        du_scratch: &mut DVector<f64>,
    ) {
        self.c.mul_to(x, y);
        self.d.mul_to(u, du_scratch);
        for i in 0..y.len() {
            y[i] += du_scratch[i];
        }
    }

    /// Full eigenvalue stability check on the discrete state matrix N.
    ///
    /// Computes the eigenvalue magnitudes of N and checks them all.
    pub fn verify_stability(&self) -> Result<StabilityVerdict> {
        let eigs = self.n_mat.complex_eigenvalues();
        let max_mag = eigs
            .iter()
            .map(|l| libm::hypot(l.re, l.im))
            .fold(0.0_f64, f64::max);
        if max_mag <= 1.0 + 1e-10 {
            Ok(StabilityVerdict::Stable)
        } else {
            Ok(StabilityVerdict::MarginallyUnstable {
                max_eigenvalue_magnitude: max_mag,
            })
        }
    }

    /// Solves for a scalar input that drives a specific output row to `y_target`
    /// after one uncoupled step.
    ///
    /// Validates `x`, `u`, and the scratch dimensions before filling the
    /// step-shared prefix into `scratch`, then runs the target-dependent tail.
    pub fn solve_for_output_input(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y_target: f64,
        output_index: usize,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        self.solve_for_scalar_input(x, u, y_target, output_index, input_index, scratch)
    }

    /// Solves for one scalar input value to hit a scalar output target after one step.
    ///
    /// Writes intermediates into `scratch` (sized to the state dimension)
    /// so a hot loop that solves every step performs no heap allocation.
    pub fn solve_for_input(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y_target: f64,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        if self.c.nrows() != 1 {
            return Err(StateSpaceError::UnsupportedOutputCount(self.c.nrows()));
        }
        self.solve_for_scalar_input(x, u, y_target, 0, input_index, scratch)
    }

    /// Builds the coupled RHS into `buf`: `(N - D)·x + B_eff*u + f`.
    ///
    /// Each coupling entry `(state_idx, d, forcing)` subtracts `d * x[idx]`
    /// from the explicit half and adds `forcing` to the RHS.
    pub fn build_coupled_rhs(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        buf.gemv(1.0, &self.n_mat, x, 0.0); // buf = N*x
        for &(idx, d, _) in couplings {
            debug_assert!(idx < self.state_dim(), "coupling index {idx} out of bounds");
            buf[idx] -= d * x[idx]; // subtract D*x from explicit half
        }
        buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff*u
        for &(idx, _, forcing) in couplings {
            buf[idx] += forcing; // add forcing
        }
    }

    /// Builds the coupled RHS from an already-computed state product `n_x =
    /// N*x` and, when `u` is `Some`, an input product computed into `buf`.
    /// When `u` is `None` the zero-input product comes from the cached-or-
    /// dense mechanism below. When `x` is `None` the coupling subtraction is
    /// `d * 0.0`, reproducing the original zero operand's sign.
    ///
    /// `buf = n_x - D*x + b_u + f`, bitwise identical to
    /// `build_coupled_rhs`, including signed zeros and NaN payloads. The
    /// step and balance paths use it to share one `N*x` across the whole
    /// coupled step.
    #[cfg(test)]
    fn build_coupled_rhs_from_products(
        &self,
        x: Option<&DVector<f64>>,
        n_x: &DVector<f64>,
        u: Option<&DVector<f64>>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        buf.copy_from(n_x);
        for &(idx, d, _) in couplings {
            debug_assert!(idx < self.state_dim(), "coupling index {idx} out of bounds");
            buf[idx] -= match x {
                Some(x) => d * x[idx],
                None => d * 0.0,
            };
        }
        match u {
            Some(u) => {
                buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff*u
            }
            None => self.add_b_zero_into(buf),
        }
        for &(idx, _, forcing) in couplings {
            buf[idx] += forcing; // add forcing
        }
    }

    /// Adds the zero-input product with the dense kernel's exact semantics.
    /// Finite, non-empty matrices can reuse the cached sum. Otherwise the
    /// original `gemv` preserves NaN operand order and the empty-matrix
    /// multiply-by-one behavior without allocating.
    fn add_b_zero_into(&self, buf: &mut DVector<f64>) {
        if self.b_zero_reusable {
            for i in 0..buf.len() {
                buf[i] += self.b_zero[i];
            }
        } else {
            buf.gemv(1.0, &self.b_eff, &self.u_zero, 1.0);
        }
    }

    /// Coupled RHS for a zero state and zero input: `N*0 + B*0 + f` with the
    /// `-D·0` coupling subtraction. Reuses the construction-time `N*0` and
    /// the cached-or-dense zero-input product.
    #[cfg(test)]
    pub(crate) fn build_coupled_rhs_zero(
        &self,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        self.build_coupled_rhs_from_products(None, &self.n_zero, None, buf, couplings);
    }

    /// Coupled RHS for a zero state and the given input: `N*0 + B_eff*u + f`
    /// with the `-D·0` coupling subtraction. Reuses the construction-time
    /// `N*0` and computes only `B_eff*u`.
    #[cfg(test)]
    pub(crate) fn build_coupled_rhs_u_only(
        &self,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        self.build_coupled_rhs_from_products(None, &self.n_zero, Some(u), buf, couplings);
    }

    /// Coupled RHS for the given state and a zero input, reusing an
    /// already-computed `n_x = N*x`: `n_x - D*x + B*0 + f`. A finite,
    /// non-empty `B` reuses its precomputed zero product; other matrices use
    /// the original dense operation with a preallocated zero operand.
    #[cfg(test)]
    pub(crate) fn build_coupled_rhs_from_nx_u_zero(
        &self,
        x: &DVector<f64>,
        n_x: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        self.build_coupled_rhs_from_products(Some(x), n_x, None, buf, couplings);
    }

    /// Coupled RHS for the given state and input, reusing an already-computed
    /// `n_x = N*x`: `n_x - D*x + B_eff*u + f`. This is the coupled step's RHS
    /// build; the balance decomposition then reuses the same `n_x`.
    #[cfg(test)]
    pub(crate) fn build_coupled_rhs_from_nx(
        &self,
        x: &DVector<f64>,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        self.build_coupled_rhs_from_products(Some(x), n_x, Some(u), buf, couplings);
    }

    /// Uncoupled step for a zero state and the given input: `N*0 + B_eff*u`.
    /// Reuses the construction-time `N*0` and computes only `B_eff*u`.
    #[inline]
    pub(crate) fn step_u_only_into(&self, u: &DVector<f64>, buf: &mut DVector<f64>) {
        buf.copy_from(&self.n_zero);
        buf.gemv(1.0, &self.b_eff, u, 1.0);
    }

    /// Uncoupled step for the given state and a zero input, reusing an
    /// already-computed `n_x = N*x`: `n_x + B*0`. The zero-input product uses
    /// the same cached-or-dense mechanism as the coupled RHS helpers.
    #[inline]
    pub(crate) fn step_from_nx_u_zero_into(&self, n_x: &DVector<f64>, buf: &mut DVector<f64>) {
        buf.copy_from(n_x);
        self.add_b_zero_into(buf);
    }

    /// Uncoupled step for the given state and input, reusing an already
    /// computed `n_x = N*x`: `n_x + B_eff*u`. This is the uncoupled step's
    /// state advance; the balance decomposition then reuses the same `n_x`.
    #[inline]
    pub(crate) fn step_from_nx_into(
        &self,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
    ) {
        buf.copy_from(n_x);
        buf.gemv(1.0, &self.b_eff, u, 1.0);
    }

    /// Fills `scratch.n_x` with this model's `N*x`. The step reuses the
    /// ideal-capacity solve's fill when the active model and state are
    /// unchanged; otherwise it refills through here.
    pub(crate) fn fill_n_x(&self, x: &DVector<f64>, scratch: &mut SolveScratch) {
        self.n_mat.mul_to(x, &mut scratch.n_x);
        scratch.prefix_input_dim = None;
    }

    /// Row-projected uncoupled advance from an already-computed `n_x`:
    /// writes only the requested state rows of `n_x + B_eff u` in `rows`
    /// order without materializing the full state vector.
    pub(crate) fn step_rows_from_nx_into(
        &self,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        rows: &[usize],
        out: &mut [f64],
    ) -> Result<()> {
        let n = self.state_dim();
        if n_x.len() != n {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "n_x length {} does not match state dimension {n}",
                n_x.len()
            )));
        }
        if u.len() != self.input_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "input length {} does not match input dimension {}",
                u.len(),
                self.input_dim()
            )));
        }
        if out.len() < rows.len() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "row output length {} is smaller than {} rows",
                out.len(),
                rows.len()
            )));
        }
        let u_slice = u.as_slice();
        let n_x_slice = n_x.as_slice();
        for (slot, &row) in out.iter_mut().zip(rows.iter()) {
            if row >= n {
                return Err(StateSpaceError::DimensionMismatch(format!(
                    "state row {row} is out of range for {n} states"
                )));
            }
            let mut value = n_x_slice[row];
            for (&b, &u_value) in self.b_eff.row(row).iter().zip(u_slice.iter()) {
                value += b * u_value;
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: row,
                    value,
                });
            }
            *slot = value;
        }
        Ok(())
    }

    /// Row-projected coupled advance from an already-computed `n_x` and
    /// active coupling factorization, writing only the requested state rows
    /// of `x_raw + U q` in `rows` order.
    pub(crate) fn step_rows_with_column_coupling_from_nx_into(
        &self,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        rows: &[usize],
        out: &mut [f64],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.validate_coupling_scratch(scratch)?;
        let n = self.state_dim();
        if n_x.len() != n {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "n_x length {} does not match state dimension {n}",
                n_x.len()
            )));
        }
        if u.len() != self.input_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "input length {} does not match input dimension {}",
                u.len(),
                self.input_dim()
            )));
        }
        if out.len() < rows.len() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "row output length {} is smaller than {} rows",
                out.len(),
                rows.len()
            )));
        }
        for &row in rows.iter() {
            if row >= n {
                return Err(StateSpaceError::DimensionMismatch(format!(
                    "state row {row} is out of range for {n} states"
                )));
            }
        }
        let m = scratch.m;
        let u_slice = u.as_slice();
        let n_x_slice = n_x.as_slice();
        let b_slice = self.b_eff.as_slice();
        for k in 0..m {
            let state_idx = scratch.state_indices[k];
            let conductance = scratch.conductances[k];
            let driving_temp = scratch.driving_temps[k];
            let mut raw = n_x_slice[state_idx];
            for (col, &u_value) in u_slice.iter().enumerate() {
                raw += b_slice[col * n + state_idx] * u_value;
            }
            if !raw.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_raw",
                    index: state_idx,
                    value: raw,
                });
            }
            scratch.rhs[k] = conductance * (driving_temp - raw);
        }
        scratch.solve_rhs_into_q()?;
        for (slot, &row) in out.iter_mut().zip(rows.iter()) {
            let mut value = n_x_slice[row];
            for (col, &u_value) in u_slice.iter().enumerate() {
                value += b_slice[col * n + row] * u_value;
            }
            for k in 0..m {
                value += scratch.q[k] * b_slice[scratch.input_cols[k] * n + row];
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: row,
                    value,
                });
            }
            *slot = value;
        }
        Ok(())
    }

    /// Coupled discrete step with per-step diagonal coupling (closed-form O(n) solve).
    ///
    /// `(I + D)·x = b` ⇒ `x[i] = b[i]` for uncoupled rows,
    /// `x[i] = b[i] / (1 + d_i)` for coupled rows. Builds the RHS via
    /// [`Self::build_coupled_rhs`] then applies diagonal scaling.
    ///
    /// Allocates the aggregated-damping vector per call; the hot path uses
    /// [`Self::step_with_identity_coupling_into_scratch`], which receives it as a
    /// persistent buffer.
    ///
    /// Vendor alignment: OCHRE StateSpaceModel.py `update_model()` (line 318)
    /// uses `A·x + B·u` forward multiplication with no per-step factorization.
    /// EnergyPlus infiltration enters as explicit ΣMCp terms, not matrix
    /// modifications.
    pub fn step_with_identity_coupling_into(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        let n = self.state_dim();
        let mut d_agg = vec![0.0f64; n];
        self.step_with_identity_coupling_into_scratch(x, u, buf, couplings, &mut d_agg);
    }

    /// Same as [`Self::step_with_identity_coupling_into`] but uses a caller-provided
    /// scratch buffer to avoid per-timestep heap allocation.  The buffer must
    /// have length ≥ `state_dim()` and will be zeroed before use.
    pub fn step_with_identity_coupling_into_scratch(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
        d_agg: &mut [f64],
    ) {
        self.build_coupled_rhs(x, u, buf, couplings);
        self.apply_identity_coupling_divide(buf, couplings, d_agg);
    }

    /// Applies the closed-form `(I + D)` diagonal solve to a coupled RHS in
    /// place, aggregating the damping per state index first.
    ///
    /// Multiple coupling entries for the same state (e.g. infiltration +
    /// linearised exterior LWR) must be summed before the implicit division to
    /// maintain the correct semi-implicit scheme:
    ///
    ///   x_next[i] = rhs[i] / (1 + Σ d_j)   for all couplings j at state i
    ///
    /// Applying `buf[i] /= 1 + d_j` sequentially for each entry gives
    /// `rhs[i] / Π(1 + d_j)`, which is incorrect when more than one coupling
    /// acts on the same state.
    fn apply_identity_coupling_divide(
        &self,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
        d_agg: &mut [f64],
    ) {
        let n = self.state_dim();
        debug_assert!(
            d_agg.len() >= n,
            "d_agg scratch buffer too small: {} < state_dim {}",
            d_agg.len(),
            n
        );
        d_agg[..n].fill(0.0);
        for &(idx, d_diag, _) in couplings {
            debug_assert!(idx < n, "coupling index {idx} out of bounds");
            d_agg[idx] += d_diag;
        }
        for i in 0..n {
            if d_agg[i] != 0.0 {
                buf[i] /= 1.0 + d_agg[i];
            }
        }
    }

    /// Like `solve_for_scalar_input` but with per-step diagonal coupling.
    ///
    /// Applies the same D perturbation and forcing as the coupled step:
    ///   RHS uses (N - D)·x instead of N*x, plus forcing terms.
    ///   LHS solves (I + D)·x_next = rhs by closed-form diagonal scaling.
    ///
    /// `couplings` entries are `(state_idx, d_diag, forcing)` -- same format as
    /// `step_with_identity_coupling_into`.
    ///
    /// Zero allocation: every intermediate (`N*x`, `B_eff*u`, the RHS, the
    /// gain column and the aggregated damping) lives in `scratch` (sized to
    /// the state dimension and reused across calls). The computation is the
    /// same operations in the same order as the allocating form
    /// (`&n_mat * x + &b_eff * u - b_col * u_i` with an owned gain column), so
    /// the result is bitwise equal.
    pub fn solve_for_scalar_input_identity_coupled(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        target: ScalarSolveTarget,
        couplings: &[(usize, f64, f64)],
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        self.validate_scalar_solve_inputs(x, u, scratch)?;
        scratch.invalidate_gain_cache();
        self.fill_shared_prefix(x, u, scratch);
        self.solve_identity_coupled_tail(x, u, target, couplings, scratch)
    }

    /// Target-dependent tail of the identity-coupled scalar solve, reading
    /// the shared prefix from `scratch.rhs` (see
    /// [`Self::fill_shared_prefix`]).
    ///
    /// The tail runs on `scratch.tail_rhs`, a per-call copy of the shared
    /// `rhs`, so the shared prefix survives across the step's calls: the
    /// coupling subtraction, the `d_agg` aggregation, the gain division and
    /// the 1x1 products are computed on a free-tail cache miss from inputs
    /// that are unchanged within the step. A same-key hit reuses their exact
    /// result and leaves the per-call buffers valid for the floor fold. The
    /// miss applies the same operations in the same order as the full solve,
    /// so either path is bitwise equal.
    pub(crate) fn solve_identity_coupled_tail(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        target: ScalarSolveTarget,
        couplings: &[(usize, f64, f64)],
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        self.validate_scalar_tail_request(
            u,
            target.output_index,
            target.input_index,
            Some(target.y_target),
            scratch,
        )?;
        self.validate_state_vector(x, "x")?;
        let (tail, _) = self.identity_coupled_free_tail_validated(
            x,
            u,
            target.output_index,
            target.input_index,
            couplings,
            scratch,
        )?;
        tail.solve_for(target)
    }

    /// Target-independent identity-coupled free tail: the fixed output and
    /// effective gain before any target value enters. Returns the projection
    /// and whether it came from the same-step cache; on a hit the per-call
    /// `tail_rhs`/`d_agg`/`gain` buffers already hold this key's projection.
    fn identity_coupled_free_tail_validated(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        couplings: &[(usize, f64, f64)],
        scratch: &mut SolveScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        let key = TailFreeKey {
            output_index,
            input_index,
            mode: TailGainMode::IdentityCoupled,
            coupling_generation: identity_free_tail_generation(couplings),
            prefix_generation: scratch.prefix_generation,
        };
        if let Some(tail) = scratch.cached_free_tail(key) {
            return Ok((tail, true));
        }
        scratch.free_tail_key = None;
        let u_i_original = self.stage_scalar_tail_rhs(u, input_index, scratch)?;
        let n = self.state_dim();
        for &(idx, d_diag, forcing) in couplings {
            debug_assert!(idx < n, "coupling index {idx} out of bounds");
            scratch.tail_rhs[idx] -= d_diag * x[idx];
            scratch.tail_rhs[idx] += forcing;
        }

        // Aggregate diagonal damping per state index before dividing.
        // See `step_with_identity_coupling_into_scratch` for derivation.
        scratch.d_agg.fill(0.0);
        for &(idx, d_diag, _) in couplings {
            debug_assert!(idx < n, "coupling index {idx} out of bounds");
            scratch.d_agg[idx] += d_diag;
        }
        ensure_vector_finite(&scratch.d_agg, "d_agg")?;

        // Closed-form solve: (I + D)⁻¹ · rhs_fixed
        for i in 0..n {
            if scratch.d_agg[i] != 0.0 {
                scratch.tail_rhs[i] /= 1.0 + scratch.d_agg[i];
            }
        }
        ensure_vector_finite(&scratch.tail_rhs, "x_next_fixed")?;

        let gain_key = TailGainKey {
            output_index,
            input_index,
            mode: TailGainMode::IdentityCoupled,
            coupling_generation: identity_coupling_generation(couplings),
        };
        let effective_gain = if let Some(cached) = scratch.cached_effective_gain(gain_key) {
            cached
        } else {
            let effective_gain = self.identity_coupled_effective_gain(
                output_index,
                input_index,
                &scratch.d_agg,
                &mut scratch.gain,
            );
            ensure_vector_finite(&scratch.gain, "gain")?;
            scratch.record_effective_gain(gain_key, effective_gain);
            effective_gain
        };

        let c_row = self.c.row(output_index);
        let d_row = self.d.row(output_index);
        let y_fixed =
            (c_row * &scratch.tail_rhs)[0] + (d_row * u)[0] - d_row[input_index] * u_i_original;
        let tail = ScalarFreeTail {
            y_fixed,
            effective_gain,
        };
        scratch.record_free_tail(key, tail);
        Ok((tail, false))
    }

    /// Public crate-visible entry for the target-independent identity-coupled
    /// tail, validating the request before checking the same-step cache.
    #[cfg(test)]
    pub(crate) fn scalar_free_tail_identity_coupled(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        couplings: &[(usize, f64, f64)],
        scratch: &mut SolveScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        self.validate_scalar_tail_request(u, output_index, input_index, None, scratch)?;
        self.validate_state_vector(x, "x")?;
        self.identity_coupled_free_tail_validated(
            x,
            u,
            output_index,
            input_index,
            couplings,
            scratch,
        )
    }

    /// Effective gain of output `output_index` per unit of input
    /// `input_index` under the per-state aggregated coupling damping `d_agg`:
    /// `C·(I + D)⁻¹·b + D_oi`, with `gain` receiving `(I + D)⁻¹·b`. A state
    /// with zero damping is not divided, so an all-zero `d_agg` gives the
    /// uncoupled gain. The caller has bounds-checked both indices.
    pub(crate) fn identity_coupled_effective_gain(
        &self,
        output_index: usize,
        input_index: usize,
        d_agg: &DVector<f64>,
        gain: &mut DVector<f64>,
    ) -> f64 {
        gain.copy_from(&self.b_eff.column(input_index));
        for i in 0..self.state_dim() {
            if d_agg[i] != 0.0 {
                gain[i] /= 1.0 + d_agg[i];
            }
        }
        (self.c.row(output_index) * &*gain)[0] + self.d[(output_index, input_index)]
    }

    /// Factors a column coupling system for read-only validation using stack
    /// storage, with no heap allocation for up to [`MAX_STACK_COUPLINGS`]
    /// couplings.
    pub(crate) fn factor_column_couplings_stack<'a>(
        &'a self,
        couplings: &'a [ColumnCoupling],
    ) -> Result<StackColumnCouplingFactorization<'a>> {
        let m = couplings.len();
        if m > MAX_STACK_COUPLINGS {
            return Err(StateSpaceError::CouplingCapacityExceeded {
                required: m,
                capacity: MAX_STACK_COUPLINGS,
            });
        }
        validate_column_couplings(couplings, self.state_dim(), self.input_dim())?;
        let mut lu = [0.0_f64; MAX_STACK_COUPLINGS * MAX_STACK_COUPLINGS];
        let mut pivots = [0usize; MAX_STACK_COUPLINGS];
        let factorization =
            self.factor_coupling_matrix_into(couplings, &mut lu[..m * m], &mut pivots[..m])?;
        Ok(StackColumnCouplingFactorization {
            model: self,
            couplings,
            factorization,
            lu,
            pivots,
        })
    }

    /// Uncoupled effective gain of `output_index` per unit of `input_index`,
    /// accumulated without heap allocation.
    pub(crate) fn uncoupled_effective_gain(&self, output_index: usize, input_index: usize) -> f64 {
        let mut effective_gain = self.d[(output_index, input_index)];
        for i in 0..self.state_dim() {
            effective_gain += self.c[(output_index, i)] * self.b_eff[(i, input_index)];
        }
        effective_gain
    }

    /// Factors the active column coupling system `M = I_m + H B_d[I, C]`
    /// into `scratch` without heap allocation.
    ///
    /// Couplings are validated for finite conductances and driving
    /// temperatures, in-bounds state/input indices, and scratch capacity. The
    /// `m = 2` closed-form path falls back to deterministic partial-pivoting
    /// LU when its determinant is badly scaled or non-finite; every path
    /// checks finite pivots and a scale-aware
    /// singularity threshold and fails closed with a typed error.
    pub fn factor_column_couplings(
        &self,
        couplings: &[ColumnCoupling],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.factor_column_couplings_impl::<true>(couplings, scratch)
    }

    /// Factors couplings whose bounds and finite fields were already
    /// validated by the caller. Coalescing can only sum conductances, so this
    /// path still rejects a merged non-finite conductance and keeps the matrix
    /// finite/singularity checks.
    #[inline(always)]
    pub(crate) fn factor_column_couplings_validated(
        &self,
        couplings: &[ColumnCoupling],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.factor_column_couplings_impl::<false>(couplings, scratch)
    }

    #[inline(always)]
    fn factor_column_couplings_impl<const VALIDATE: bool>(
        &self,
        couplings: &[ColumnCoupling],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        if couplings.len() == 1
            && scratch.factorization == CouplingFactorization::Scalar
            && scratch.m == 1
            && scratch.state_dim == self.state_dim()
            && scratch.factored_input_dim == Some(self.input_dim())
            && scratch.max_couplings >= 1
            && scratch.state_indices.len() == 1
            && scratch.input_cols.len() == 1
            && scratch.conductances.len() == 1
            && scratch.driving_temps.len() == 1
        {
            return self.update_scalar_column_coupling_in_place::<VALIDATE>(couplings[0], scratch);
        }
        scratch.invalidate();
        if scratch.state_dim != self.state_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "coupling scratch state dimension {} does not match model state dimension {}",
                scratch.state_dim,
                self.state_dim()
            )));
        }
        let result = self.factor_column_couplings_into::<VALIDATE>(couplings, scratch);
        if result.is_err() {
            scratch.invalidate();
        }
        result
    }

    #[inline(always)]
    fn update_scalar_column_coupling_in_place<const VALIDATE: bool>(
        &self,
        coupling: ColumnCoupling,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        if VALIDATE {
            if let Err(err) = coupling.validate(0, self.state_dim(), self.input_dim()) {
                scratch.invalidate();
                return Err(err);
            }
        } else {
            if !coupling.conductance_w_k.is_finite() {
                scratch.invalidate();
                return Err(StateSpaceError::NonFiniteCoupling {
                    index: 0,
                    field: "conductance_w_k",
                    value: coupling.conductance_w_k,
                });
            }
            debug_assert!(
                coupling.state_idx < self.state_dim()
                    && coupling.input_col < self.input_dim()
                    && coupling.driving_temp_c.is_finite(),
                "validated scalar coupling must stay in bounds and finite"
            );
        }
        let value =
            1.0 + coupling.conductance_w_k * self.b_eff[(coupling.state_idx, coupling.input_col)];
        if !value.is_finite() {
            scratch.invalidate();
            return Err(StateSpaceError::NonFiniteCouplingMatrix {
                row: 0,
                col: 0,
                value,
            });
        }
        let scale = value.abs().max(1.0);
        if value.abs() <= RCOND_THRESHOLD * scale {
            scratch.invalidate();
            return Err(StateSpaceError::SingularCouplingMatrix {
                pivot: value,
                scale,
            });
        }
        scratch.state_indices[0] = coupling.state_idx;
        scratch.input_cols[0] = coupling.input_col;
        scratch.conductances[0] = coupling.conductance_w_k;
        scratch.driving_temps[0] = coupling.driving_temp_c;
        scratch.lu[0] = value;
        scratch.factorization = CouplingFactorization::Scalar;
        scratch.factored_input_dim = Some(self.input_dim());
        scratch.m = 1;
        scratch.coupling_generation = scratch.coupling_generation.wrapping_add(1);
        Ok(())
    }

    fn factor_column_couplings_into<const VALIDATE: bool>(
        &self,
        couplings: &[ColumnCoupling],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        if couplings.len() > scratch.max_couplings {
            return Err(StateSpaceError::CouplingCapacityExceeded {
                required: couplings.len(),
                capacity: scratch.max_couplings,
            });
        }
        if VALIDATE {
            validate_column_couplings(couplings, self.state_dim(), self.input_dim())?;
        } else {
            for (index, coupling) in couplings.iter().enumerate() {
                if !coupling.conductance_w_k.is_finite() {
                    return Err(StateSpaceError::NonFiniteCoupling {
                        index,
                        field: "conductance_w_k",
                        value: coupling.conductance_w_k,
                    });
                }
                debug_assert!(
                    coupling.state_idx < self.state_dim()
                        && coupling.input_col < self.input_dim()
                        && coupling.driving_temp_c.is_finite(),
                    "validated coupling must stay in bounds and finite"
                );
            }
        }
        scratch.factored_input_dim = Some(self.input_dim());

        let m = couplings.len();
        scratch.m = m;
        // A cloned scratch carries the same lengths but empty Vec capacities;
        // reserve only when needed so the steady-state hot path never allocates.
        if scratch.state_indices.capacity() < m {
            scratch.state_indices.reserve_exact(m);
        }
        if scratch.input_cols.capacity() < m {
            scratch.input_cols.reserve_exact(m);
        }
        if scratch.conductances.capacity() < m {
            scratch.conductances.reserve_exact(m);
        }
        if scratch.driving_temps.capacity() < m {
            scratch.driving_temps.reserve_exact(m);
        }
        for coupling in couplings {
            scratch.state_indices.push(coupling.state_idx);
            scratch.input_cols.push(coupling.input_col);
            scratch.conductances.push(coupling.conductance_w_k);
            scratch.driving_temps.push(coupling.driving_temp_c);
        }
        scratch.factorization = self.factor_coupling_matrix_into(
            couplings,
            &mut scratch.lu[..m * m],
            &mut scratch.pivots[..m],
        )?;
        Ok(())
    }

    /// Assembles `M = I_m + H B_d[I, C]` into `lu` and factors it into the
    /// scalar, closed-form two-coupling, or partial-pivoting LU form. Shared
    /// by the persistent-scratch and stack-buffered validation paths.
    fn factor_coupling_matrix_into(
        &self,
        couplings: &[ColumnCoupling],
        lu: &mut [f64],
        pivots: &mut [usize],
    ) -> Result<CouplingFactorization> {
        let m = couplings.len();
        if m == 0 {
            return Ok(CouplingFactorization::Empty);
        }

        if m == 1 {
            let value = 1.0
                + couplings[0].conductance_w_k
                    * self.b_eff[(couplings[0].state_idx, couplings[0].input_col)];
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingMatrix {
                    row: 0,
                    col: 0,
                    value,
                });
            }
            let scale = value.abs().max(1.0);
            lu[0] = value;
            if value.abs() <= RCOND_THRESHOLD * scale {
                return Err(StateSpaceError::SingularCouplingMatrix {
                    pivot: value,
                    scale,
                });
            }
            return Ok(CouplingFactorization::Scalar);
        }

        let mut scale = 1.0_f64;
        for k in 0..m {
            let conductance = couplings[k].conductance_w_k;
            let state_idx = couplings[k].state_idx;
            for l in 0..m {
                let input_col = couplings[l].input_col;
                let identity = if k == l { 1.0 } else { 0.0 };
                let value = identity + conductance * self.b_eff[(state_idx, input_col)];
                if !value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingMatrix {
                        row: k,
                        col: l,
                        value,
                    });
                }
                scale = scale.max(value.abs());
                lu[k * m + l] = value;
            }
        }

        if m == 2 {
            let a = lu[0];
            let b = lu[1];
            let c = lu[2];
            let d = lu[3];
            let det = a * d - b * c;
            let det_scale = scale * scale;
            if det.is_finite()
                && det_scale.is_finite()
                && det_scale != 0.0
                && det.abs() > RCOND_THRESHOLD * det_scale
            {
                let inv_det = 1.0 / det;
                let inverse = [d * inv_det, -b * inv_det, -c * inv_det, a * inv_det];
                if inverse.iter().all(|value| value.is_finite()) {
                    lu[..4].copy_from_slice(&inverse);
                    return Ok(CouplingFactorization::ClosedTwo);
                }
            }
            factor_lu_in_place(2, &mut lu[..4], &mut pivots[..2], scale)?;
            return Ok(CouplingFactorization::Lu);
        }

        factor_lu_in_place(m, &mut lu[..m * m], &mut pivots[..m], scale)?;
        Ok(CouplingFactorization::Lu)
    }

    /// Full-column Woodbury step using an already-computed `n_x = A_d x` and
    /// a factorization previously prepared in `scratch`.
    ///
    /// Computes `b_u = B_d u` once, forms `x_raw = n_x + b_u`, solves
    /// `M q = H (T_drive - x_raw[I])`, and writes `x_next = x_raw + U q`.
    /// `scratch.q()` and `scratch.b_u()` retain the step products until a
    /// later step or response solve reuses the scratch; call
    /// [`WoodburyScratch::commit_step_products`] before any trial solve that
    /// must not overwrite committed balances.
    pub fn step_with_column_coupling_from_nx_into(
        &self,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        out: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.validate_coupling_scratch(scratch)?;
        self.validate_state_vector(n_x, "n_x")?;
        self.validate_input_vector(u)?;
        self.validate_output_vector(out)?;
        self.b_eff.mul_to(u, &mut scratch.b_u);
        {
            let WoodburyScratch { b_u, x_raw, .. } = &mut *scratch;
            let b_u_slice = b_u.as_slice();
            let x_raw_slice = x_raw.as_mut_slice();
            let n_x_slice = n_x.as_slice();
            for (i, ((x_raw_value, &b_u), &n_x_value)) in x_raw_slice
                .iter_mut()
                .zip(b_u_slice)
                .zip(n_x_slice)
                .enumerate()
            {
                if !b_u.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "b_u",
                        index: i,
                        value: b_u,
                    });
                }
                let x_raw = n_x_value + b_u;
                if !x_raw.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "x_raw",
                        index: i,
                        value: x_raw,
                    });
                }
                *x_raw_value = x_raw;
            }
        }
        if scratch.m == 1 && scratch.factorization == CouplingFactorization::Scalar {
            return self.finish_scalar_column_coupled_step_into(out, scratch);
        }
        self.finish_column_coupled_step_into(out, scratch)
    }

    /// Full-column Woodbury step from an already-formed uncoupled raw state
    /// `x_raw = A_d x + B_d u` and a factorization previously prepared in
    /// `scratch`.
    ///
    /// Solves `M q = H (T_drive - x_raw[I])` and writes `x_next = x_raw + U q`.
    /// Does not recompute `B_d u` or alter `scratch.b_u()`; callers that need
    /// the committed step products commit them from the step that formed
    /// `x_raw`.
    pub fn step_with_column_coupling_from_raw_into(
        &self,
        x_raw: &DVector<f64>,
        out: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.validate_coupling_scratch(scratch)?;
        self.validate_state_vector(x_raw, "x_raw")?;
        self.validate_output_vector(out)?;
        scratch.x_raw.copy_from(x_raw);
        self.finish_column_coupled_step_into(out, scratch)
    }

    /// Full-column Woodbury step from `x` and `u`: factors `couplings` and
    /// advances one step into `out` without heap allocation.
    pub fn step_with_column_coupling_into(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        couplings: &[ColumnCoupling],
        scratch: &mut WoodburyScratch,
        out: &mut DVector<f64>,
    ) -> Result<()> {
        self.validate_state_vector(x, "x")?;
        self.validate_input_vector(u)?;
        self.validate_output_vector(out)?;
        self.factor_column_couplings(couplings, scratch)?;
        self.compute_b_u_into_scratch(u, scratch)?;
        self.n_mat.mul_to(x, &mut scratch.x_raw);
        ensure_vector_finite(&scratch.x_raw, "n_x")?;
        for i in 0..self.state_dim() {
            scratch.x_raw[i] += scratch.b_u[i];
        }
        ensure_vector_finite(&scratch.x_raw, "x_raw")?;
        self.finish_column_coupled_step_into(out, scratch)
    }

    /// Row-projected variant of [`Self::column_coupling_responses_flat_into`]:
    /// validates the input vectors as the full helper does and writes only the
    /// requested state rows per response, in `rows` order, preserving operation
    /// and summation order.
    /// Row-projected coupled response for input vectors already validated at
    /// construction (model transfer responses).
    pub(crate) fn column_coupling_responses_rows_prevalidated_into(
        &self,
        raws: &[DVector<f64>],
        rows: &[usize],
        out: &mut [f64],
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        let nrows = self.state_dim();
        let row_count = rows.len();
        let b_slice = self.b_eff().as_slice();
        let m = scratch.m;
        if m == 0 {
            for (j, raw) in raws.iter().enumerate() {
                let raw_slice = raw.as_slice();
                let dest = &mut out[j * row_count..(j + 1) * row_count];
                for (slot, &row) in dest.iter_mut().zip(rows.iter()) {
                    *slot = raw_slice[row];
                }
            }
            return Ok(());
        }
        if m == 1 {
            let state_idx = scratch.state_indices[0];
            let conductance = scratch.conductances[0];
            let input_base = scratch.input_cols[0] * nrows;
            for (j, raw) in raws.iter().enumerate() {
                let raw_slice = raw.as_slice();
                scratch.rhs[0] = -conductance * raw_slice[state_idx];
                scratch.solve_rhs_into_dq()?;
                let dq = scratch.dq[0];
                let dest = &mut out[j * row_count..(j + 1) * row_count];
                for (slot, &row) in dest.iter_mut().zip(rows.iter()) {
                    let value = raw_slice[row] + dq * b_slice[input_base + row];
                    if !value.is_finite() {
                        return Err(StateSpaceError::NonFiniteCouplingValue {
                            stage: "coupled_response",
                            index: row,
                            value,
                        });
                    }
                    *slot = value;
                }
            }
            return Ok(());
        }
        for (j, raw) in raws.iter().enumerate() {
            let raw_slice = raw.as_slice();
            for k in 0..m {
                scratch.rhs[k] = -scratch.conductances[k] * raw_slice[scratch.state_indices[k]];
            }
            scratch.solve_rhs_into_dq()?;
            let dest = &mut out[j * row_count..(j + 1) * row_count];
            for (slot, &row) in dest.iter_mut().zip(rows.iter()) {
                let mut value = raw_slice[row];
                for k in 0..m {
                    value += scratch.dq[k] * b_slice[scratch.input_cols[k] * nrows + row];
                }
                if !value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "coupled_response",
                        index: row,
                        value,
                    });
                }
                *slot = value;
            }
        }
        Ok(())
    }

    /// Applies the unified coupled linear response
    /// `v_coupled = v + U dq`, `dq = -M^{-1} H v[I]` through the active
    /// factorization in `scratch`, writing the result into `out`.
    ///
    /// Validation is fail-closed: wrong dimensions and non-finite inputs or
    /// outputs return typed errors rather than propagating NaN.
    pub fn column_coupling_response_into(
        &self,
        v: &DVector<f64>,
        out: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.validate_coupling_scratch(scratch)?;
        self.validate_state_vector(v, "v")?;
        self.validate_output_vector(out)?;
        let m = scratch.m;
        if m == 0 {
            out.copy_from(v);
            return Ok(());
        }
        for k in 0..m {
            let state_idx = scratch.state_indices[k];
            let conductance = scratch.conductances[k];
            scratch.rhs[k] = -conductance * v[state_idx];
        }
        scratch.solve_rhs_into_dq()?;
        for i in 0..self.state_dim() {
            let mut value = v[i];
            for k in 0..m {
                value += scratch.dq[k] * self.b_eff[(i, scratch.input_cols[k])];
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupled_response",
                    index: i,
                    value,
                });
            }
            out[i] = value;
        }
        Ok(())
    }

    /// Whether the scalar column-coupled balance is trivially zero: the
    /// active scalar scratch is valid for this model and every scalar input
    /// is bounded so all three balance solves stay finite.
    #[inline]
    pub(crate) fn scalar_column_balance_is_trivially_zero(
        &self,
        n_x: &DVector<f64>,
        scratch: &WoodburyScratch,
    ) -> bool {
        scratch.state_dim == self.state_dim()
            && scratch.factored_input_dim == Some(self.input_dim())
            && scratch.factorization == CouplingFactorization::Scalar
            && scratch.m == 1
            && n_x.len() == self.state_dim()
            && scratch.max_couplings >= 1
            && {
                let state_idx = scratch.state_indices[0];
                let conductance = scratch.conductances[0];
                let driving_temp = scratch.driving_temps[0];
                let pivot = scratch.lu[0];
                conductance.abs() <= 1.0e100
                    && driving_temp.abs() <= 1.0e100
                    && scratch.committed_b_u[state_idx].abs() <= 1.0e100
                    && n_x[state_idx].abs() <= 1.0e100
                    && pivot.abs() >= 1.0e-12
            }
    }

    /// Capacitance-weighted full-system balance components for the active
    /// Woodbury step: returns `(external_w, internal_w, affine_w)` in the
    /// exact rounding order of the per-row response decomposition. Reads the
    /// committed step input product and the forward-step `n_x`, solves the
    /// affine/external/internal coupling right-hand sides through the active
    /// factorization, and evaluates only the capacity-weighted nodes.
    pub(crate) fn woodbury_balance_terms_w(
        &self,
        n_x: &DVector<f64>,
        x_prev: &DVector<f64>,
        balance_node_terms: &[(usize, f64)],
        dt_s: f64,
        scratch: &mut WoodburyScratch,
    ) -> Result<(f64, f64, f64)> {
        self.validate_coupling_scratch(scratch)?;
        // With no capacity-weighted nodes all three sums are zero; skip the
        // scalar solves only when bounded inputs prove every intermediate
        // stays finite, preserving the fail-closed errors on extreme values.
        if balance_node_terms.is_empty()
            && self.scalar_column_balance_is_trivially_zero(n_x, scratch)
        {
            return Ok((0.0, 0.0, 0.0));
        }
        let m = scratch.m;
        if m == 1 && scratch.factorization == CouplingFactorization::Scalar {
            let state_idx = scratch.state_indices[0];
            let conductance = scratch.conductances[0];
            let driving_temp = scratch.driving_temps[0];
            let pivot = scratch.lu[0];
            let b_col = self.b_eff.column(scratch.input_cols[0]);
            let b_slice = b_col.as_slice();
            let committed_b_u = scratch.committed_b_u.as_slice();
            let n_x_slice = n_x.as_slice();
            let x_prev_slice = x_prev.as_slice();

            let rhs_affine = conductance * (driving_temp - 0.0);
            if !rhs_affine.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupling_rhs",
                    index: 0,
                    value: rhs_affine,
                });
            }
            let q_affine = rhs_affine / pivot;
            if !q_affine.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "q",
                    index: 0,
                    value: q_affine,
                });
            }
            let rhs_external = -conductance * committed_b_u[state_idx];
            if !rhs_external.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupling_rhs",
                    index: 0,
                    value: rhs_external,
                });
            }
            let dq_external = rhs_external / pivot;
            if !dq_external.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "dq",
                    index: 0,
                    value: dq_external,
                });
            }

            let rhs_internal = -conductance * n_x_slice[state_idx];
            if !rhs_internal.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupling_rhs",
                    index: 0,
                    value: rhs_internal,
                });
            }
            let dq_internal = rhs_internal / pivot;
            if !dq_internal.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "dq",
                    index: 0,
                    value: dq_internal,
                });
            }

            let mut affine_w = 0.0;
            let mut external_w = 0.0;
            let mut internal_w = 0.0;
            for &(idx, c_j_k) in balance_node_terms {
                let b_value = b_slice[idx];
                let mut affine_value = 0.0;
                affine_value += q_affine * b_value;
                if !affine_value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "x_next",
                        index: idx,
                        value: affine_value,
                    });
                }
                affine_w += c_j_k * affine_value / dt_s;

                let mut external_value = committed_b_u[idx];
                external_value += dq_external * b_value;
                if !external_value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "coupled_response",
                        index: idx,
                        value: external_value,
                    });
                }
                external_w += c_j_k * external_value / dt_s;

                let mut internal_value = n_x_slice[idx];
                internal_value += dq_internal * b_value;
                internal_value -= x_prev_slice[idx];
                if !internal_value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "coupled_response",
                        index: idx,
                        value: internal_value,
                    });
                }
                internal_w += c_j_k * internal_value / dt_s;
            }
            return Ok((external_w, internal_w, affine_w));
        }

        let n = self.state_dim();
        let b_slice = self.b_eff.as_slice();
        if m == 2 {
            let n = self.state_dim();
            let b_slice = self.b_eff.as_slice();
            let col_base0 = scratch.input_cols[0] * n;
            let col_base1 = scratch.input_cols[1] * n;
            for k in 0..2 {
                let conductance = scratch.conductances[k];
                let driving_temp = scratch.driving_temps[k];
                scratch.rhs[k] = conductance * (driving_temp - 0.0);
            }
            scratch.solve_rhs_into_q()?;
            let q0 = scratch.q[0];
            let q1 = scratch.q[1];
            let mut affine_w = 0.0;
            for &(idx, c_j_k) in balance_node_terms {
                let mut value = 0.0;
                value += q0 * b_slice[col_base0 + idx];
                value += q1 * b_slice[col_base1 + idx];
                if !value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "x_next",
                        index: idx,
                        value,
                    });
                }
                affine_w += c_j_k * value / dt_s;
            }
            let mut external_w = 0.0;
            for k in 0..2 {
                let state_idx = scratch.state_indices[k];
                let conductance = scratch.conductances[k];
                scratch.rhs[k] = -conductance * scratch.committed_b_u[state_idx];
            }
            scratch.solve_rhs_into_dq()?;
            let dq0 = scratch.dq[0];
            let dq1 = scratch.dq[1];
            for &(idx, c_j_k) in balance_node_terms {
                let mut value = scratch.committed_b_u[idx];
                value += dq0 * b_slice[col_base0 + idx];
                value += dq1 * b_slice[col_base1 + idx];
                if !value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "coupled_response",
                        index: idx,
                        value,
                    });
                }
                external_w += c_j_k * value / dt_s;
            }
            for k in 0..2 {
                let state_idx = scratch.state_indices[k];
                let conductance = scratch.conductances[k];
                scratch.rhs[k] = -conductance * n_x[state_idx];
            }
            scratch.solve_rhs_into_dq()?;
            let dq0 = scratch.dq[0];
            let dq1 = scratch.dq[1];
            let n_x_slice = n_x.as_slice();
            let x_prev_slice = x_prev.as_slice();
            let mut internal_w = 0.0;
            for &(idx, c_j_k) in balance_node_terms {
                let mut value = n_x_slice[idx];
                value += dq0 * b_slice[col_base0 + idx];
                value += dq1 * b_slice[col_base1 + idx];
                value -= x_prev_slice[idx];
                if !value.is_finite() {
                    return Err(StateSpaceError::NonFiniteCouplingValue {
                        stage: "coupled_response",
                        index: idx,
                        value,
                    });
                }
                internal_w += c_j_k * value / dt_s;
            }
            return Ok((external_w, internal_w, affine_w));
        }

        // Affine term h = step(0): q_h = M^-1 H T_drive, then
        // h[i] = sum_k q_h[k] * B_d[i, col_k].
        for k in 0..m {
            let conductance = scratch.conductances[k];
            let driving_temp = scratch.driving_temps[k];
            scratch.rhs[k] = conductance * (driving_temp - 0.0);
        }
        scratch.solve_rhs_into_q()?;
        let mut affine_w = 0.0;
        for &(idx, c_j_k) in balance_node_terms {
            let mut value = 0.0;
            for k in 0..m {
                value += scratch.q[k] * b_slice[scratch.input_cols[k] * n + idx];
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: idx,
                    value,
                });
            }
            affine_w += c_j_k * value / dt_s;
        }

        // External term R(B_d u): dq = -M^-1 H (B_d u)[I], then
        // g_u[i] = b_u[i] + sum_k dq[k] * B_d[i, col_k].
        let mut external_w = 0.0;
        for k in 0..m {
            let state_idx = scratch.state_indices[k];
            let conductance = scratch.conductances[k];
            scratch.rhs[k] = -conductance * scratch.committed_b_u[state_idx];
        }
        scratch.solve_rhs_into_dq()?;
        for &(idx, c_j_k) in balance_node_terms {
            let mut value = scratch.committed_b_u[idx];
            for k in 0..m {
                value += scratch.dq[k] * b_slice[scratch.input_cols[k] * n + idx];
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupled_response",
                    index: idx,
                    value,
                });
            }
            external_w += c_j_k * value / dt_s;
        }

        // Internal term R(A_d x) - x: dq = -M^-1 H (A_d x)[I], then
        // f[i] = n_x[i] - x_prev[i] + sum_k dq[k] * B_d[i, col_k].
        for k in 0..m {
            let state_idx = scratch.state_indices[k];
            let conductance = scratch.conductances[k];
            scratch.rhs[k] = -conductance * n_x[state_idx];
        }
        scratch.solve_rhs_into_dq()?;
        let mut internal_w = 0.0;
        for &(idx, c_j_k) in balance_node_terms {
            let mut value = n_x[idx];
            for k in 0..m {
                value += scratch.dq[k] * b_slice[scratch.input_cols[k] * n + idx];
            }
            value -= x_prev[idx];
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupled_response",
                    index: idx,
                    value,
                });
            }
            internal_w += c_j_k * value / dt_s;
        }

        Ok((external_w, internal_w, affine_w))
    }

    /// Effective gain of `output_index` per unit of `input_index` under the
    /// active column coupling factorization, writing the coupled input
    /// response vector into `gain`.
    pub fn column_coupled_effective_gain(
        &self,
        output_index: usize,
        input_index: usize,
        gain: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<f64> {
        self.validate_coupling_scratch(scratch)?;
        if output_index >= self.output_dim() {
            return Err(StateSpaceError::OutputIndexOutOfBounds {
                output_index,
                output_dim: self.output_dim(),
            });
        }
        if input_index >= self.input_dim() {
            return Err(StateSpaceError::InputIndexOutOfBounds {
                index: input_index,
                input_dim: self.input_dim(),
            });
        }
        self.validate_output_vector(gain)?;
        let n = self.state_dim();
        let m = scratch.m;
        if m == 1 && scratch.factorization == CouplingFactorization::Scalar {
            let input_col = self.b_eff.column(input_index);
            let input_slice = input_col.as_slice();
            for i in 0..n {
                gain[i] = input_slice[i];
            }
            let state_idx = scratch.state_indices[0];
            let conductance = scratch.conductances[0];
            let rhs = -conductance * input_slice[state_idx];
            if !rhs.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "coupling_rhs",
                    index: 0,
                    value: rhs,
                });
            }
            let dq = rhs / scratch.lu[0];
            if !dq.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "dq",
                    index: 0,
                    value: dq,
                });
            }
            let coupling_col = self.b_eff.column(scratch.input_cols[0]);
            let coupling_slice = coupling_col.as_slice();
            for i in 0..n {
                gain[i] += dq * coupling_slice[i];
            }
            ensure_vector_finite(gain, "effective_gain_vector")?;
        } else {
            for i in 0..n {
                gain[i] = self.b_eff[(i, input_index)];
            }
            if m > 0 {
                for k in 0..m {
                    let state_idx = scratch.state_indices[k];
                    let conductance = scratch.conductances[k];
                    scratch.rhs[k] = -conductance * self.b_eff[(state_idx, input_index)];
                }
                scratch.solve_rhs_into_dq()?;
                self.add_coupling_columns_into(&scratch.dq[..m], &scratch.input_cols[..m], gain);
            }
            ensure_vector_finite(gain, "effective_gain_vector")?;
        }
        let mut effective_gain = self.d[(output_index, input_index)];
        for i in 0..n {
            effective_gain += self.c[(output_index, i)] * gain[i];
        }
        if !effective_gain.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "effective_gain",
                index: output_index,
                value: effective_gain,
            });
        }
        Ok(effective_gain)
    }

    /// Target-dependent tail of the column-coupled scalar ideal-input solve,
    /// reading the shared per-step prefix already stored in `solve`.
    ///
    /// Solves for the value of `target.input_index` that drives
    /// `target.output_index` to `target.y_target` through the same
    /// full-column Woodbury operator as the forward step. Writes the fixed
    /// next-state reference into `solve.tail_rhs` and the coupled input
    /// response into `solve.gain`.
    pub(crate) fn solve_column_coupled_tail(
        &self,
        u: &DVector<f64>,
        target: ScalarSolveTarget,
        solve: &mut SolveScratch,
        scratch: &mut WoodburyScratch,
    ) -> Result<f64> {
        self.validate_scalar_tail_request(
            u,
            target.output_index,
            target.input_index,
            Some(target.y_target),
            solve,
        )?;
        self.validate_coupling_scratch(scratch)?;
        let (tail, _) = self.column_coupled_free_tail_validated(
            u,
            target.output_index,
            target.input_index,
            solve,
            scratch,
        )?;
        tail.solve_for(target)
    }

    /// Target-independent column-coupled free tail: the fixed output and
    /// effective gain before any target value enters. Returns the projection
    /// and whether it came from the same-step cache; on a hit the per-call
    /// `tail_rhs`/`gain` buffers already hold this key's projection.
    fn column_coupled_free_tail_validated(
        &self,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        solve: &mut SolveScratch,
        scratch: &mut WoodburyScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        let key = TailFreeKey {
            output_index,
            input_index,
            mode: TailGainMode::ColumnCoupled,
            coupling_generation: column_free_tail_generation(scratch),
            prefix_generation: solve.prefix_generation,
        };
        if let Some(tail) = solve.cached_free_tail(key) {
            return Ok((tail, true));
        }
        solve.free_tail_key = None;
        let u_i_original = self.stage_scalar_tail_rhs(u, input_index, solve)?;
        let n = self.state_dim();
        let m = scratch.m;

        if m > 0 {
            for k in 0..m {
                let state_idx = scratch.state_indices[k];
                let conductance = scratch.conductances[k];
                let driving_temp = scratch.driving_temps[k];
                scratch.rhs[k] = conductance * (driving_temp - solve.tail_rhs[state_idx]);
            }
            scratch.solve_rhs_into_dq()?;
            self.add_coupling_columns_into(
                &scratch.dq[..m],
                &scratch.input_cols[..m],
                &mut solve.tail_rhs,
            );
            ensure_vector_finite(&solve.tail_rhs, "x_next_fixed")?;
        }

        let c_slice = self.c.as_slice();
        let c_rows = self.c.nrows();
        let d_slice = self.d.as_slice();
        let d_rows = self.d.nrows();
        let tail_rhs = solve.tail_rhs.as_slice();
        let mut y_fixed = 0.0;
        for (i, &tail_value) in tail_rhs[..n].iter().enumerate() {
            y_fixed += c_slice[output_index + i * c_rows] * tail_value;
        }
        let u_slice = u.as_slice();
        let mut du = 0.0;
        let input_dim = self.input_dim();
        for (j, &u_value) in u_slice[..input_dim].iter().enumerate() {
            du += d_slice[output_index + j * d_rows] * u_value;
        }
        y_fixed += du - d_slice[input_index * d_rows + output_index] * u_i_original;

        let gain_key = TailGainKey {
            output_index,
            input_index,
            mode: TailGainMode::ColumnCoupled,
            coupling_generation: scratch.coupling_generation(),
        };
        let effective_gain = if let Some(cached) = solve.cached_effective_gain(gain_key) {
            cached
        } else {
            {
                let n = self.state_dim();
                let b_slice = self.b_eff.as_slice();
                let column = &b_slice[input_index * n..(input_index + 1) * n];
                solve.gain.as_mut_slice()[..n].copy_from_slice(column);
            }
            if m > 0 {
                for k in 0..m {
                    let state_idx = scratch.state_indices[k];
                    let conductance = scratch.conductances[k];
                    scratch.rhs[k] =
                        -conductance * self.b_eff.as_slice()[input_index * n + state_idx];
                }
                scratch.solve_rhs_into_dq()?;
                self.add_coupling_columns_into(
                    &scratch.dq[..m],
                    &scratch.input_cols[..m],
                    &mut solve.gain,
                );
            }
            ensure_vector_finite(&solve.gain, "gain")?;
            let mut effective_gain = d_slice[input_index * d_rows + output_index];
            let gain_slice = solve.gain.as_slice();
            for (i, &gain_value) in gain_slice[..n].iter().enumerate() {
                effective_gain += c_slice[output_index + i * c_rows] * gain_value;
            }
            solve.record_effective_gain(gain_key, effective_gain);
            effective_gain
        };
        let tail = ScalarFreeTail {
            y_fixed,
            effective_gain,
        };
        solve.record_free_tail(key, tail);
        Ok((tail, false))
    }

    /// Public crate-visible entry for the target-independent column-coupled
    /// tail, validating the request before checking the same-step cache.
    pub(crate) fn scalar_free_tail_column_coupled(
        &self,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        solve: &mut SolveScratch,
        scratch: &mut WoodburyScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        self.validate_scalar_tail_request(u, output_index, input_index, None, solve)?;
        self.validate_coupling_scratch(scratch)?;
        self.column_coupled_free_tail_validated(u, output_index, input_index, solve, scratch)
    }

    /// Convenience full column-coupled scalar ideal-input solve: validates
    /// `x`, `u`, and the scratch dimensions, factors `couplings`, fills the
    /// shared prefix, and runs the target-dependent tail.
    pub fn solve_for_scalar_input_column_coupled(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        target: ScalarSolveTarget,
        couplings: &[ColumnCoupling],
        solve: &mut SolveScratch,
        scratch: &mut WoodburyScratch,
    ) -> Result<f64> {
        self.validate_scalar_solve_inputs(x, u, solve)?;
        solve.invalidate_gain_cache();
        self.factor_column_couplings(couplings, scratch)?;
        self.fill_shared_prefix(x, u, solve);
        self.solve_column_coupled_tail(u, target, solve, scratch)
    }

    /// Scalar `m = 1` coupled-step epilogue shared by the from-`n_x` and
    /// general entry points: solves the scalar coupling correction into
    /// `scratch.q[0]` and writes `x_raw + q * b_col` into `out`.
    #[inline(always)]
    fn finish_scalar_column_coupled_step_into(
        &self,
        out: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        let state_idx = scratch.state_indices[0];
        let conductance = scratch.conductances[0];
        let driving_temp = scratch.driving_temps[0];
        let rhs = conductance * (driving_temp - scratch.x_raw[state_idx]);
        if !rhs.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                value: rhs,
            });
        }
        let q = rhs / scratch.lu[0];
        if !q.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "q",
                index: 0,
                value: q,
            });
        }
        scratch.q[0] = q;
        let input_col = scratch.input_cols[0];
        let b_col = self.b_eff.column(input_col);
        let b_slice = b_col.as_slice();
        let n = self.state_dim();
        let x_raw = scratch.x_raw.as_slice();
        let response_row = self.single_nonzero_b_row[input_col];
        if response_row != NO_SINGLE_NONZERO_ROW {
            let mut response_value = x_raw[response_row];
            response_value += q * b_slice[response_row];
            if !response_value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: response_row,
                    value: response_value,
                });
            }
            let out_slice = out.as_mut_slice();
            out_slice.copy_from_slice(x_raw);
            for i in 0..n {
                if i == response_row {
                    continue;
                }
                if x_raw[i] == 0.0 {
                    let mut value = x_raw[i];
                    value += q * b_slice[i];
                    out_slice[i] = value;
                }
            }
            out_slice[response_row] = response_value;
            return Ok(());
        }
        let out_slice = out.as_mut_slice();
        for (i, ((out_value, &x_raw_value), &b_value)) in
            out_slice.iter_mut().zip(x_raw).zip(b_slice).enumerate()
        {
            let mut value = x_raw_value;
            value += q * b_value;
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: i,
                    value,
                });
            }
            *out_value = value;
        }
        Ok(())
    }

    fn finish_column_coupled_step_into(
        &self,
        out: &mut DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        let m = scratch.m;
        if m == 1 && scratch.factorization == CouplingFactorization::Scalar {
            return self.finish_scalar_column_coupled_step_into(out, scratch);
        }
        if m > 0 {
            for k in 0..m {
                let state_idx = scratch.state_indices[k];
                let conductance = scratch.conductances[k];
                let driving_temp = scratch.driving_temps[k];
                scratch.rhs[k] = conductance * (driving_temp - scratch.x_raw[state_idx]);
            }
            scratch.solve_rhs_into_q()?;
        }
        if m == 0 {
            out.copy_from(&scratch.x_raw);
            return ensure_vector_finite(out, "x_next");
        }
        let n = self.state_dim();
        let b_slice = self.b_eff.as_slice();
        let x_raw = scratch.x_raw.as_slice();
        let out_slice = out.as_mut_slice();
        for i in 0..n {
            let mut value = x_raw[i];
            for k in 0..m {
                value += scratch.q[k] * b_slice[scratch.input_cols[k] * n + i];
            }
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage: "x_next",
                    index: i,
                    value,
                });
            }
            out_slice[i] = value;
        }
        Ok(())
    }

    fn compute_b_u_into_scratch(
        &self,
        u: &DVector<f64>,
        scratch: &mut WoodburyScratch,
    ) -> Result<()> {
        self.b_eff.mul_to(u, &mut scratch.b_u);
        ensure_vector_finite(&scratch.b_u, "b_u")
    }

    fn add_coupling_columns_into(
        &self,
        coefficients: &[f64],
        input_cols: &[usize],
        out: &mut DVector<f64>,
    ) {
        let n = self.state_dim();
        let b_slice = self.b_eff.as_slice();
        let out_slice = out.as_mut_slice();
        for (coefficient, &input_col) in coefficients.iter().zip(input_cols) {
            let column = &b_slice[input_col * n..(input_col + 1) * n];
            let mut row = 0usize;
            while row + 1 < n {
                let v0 = out_slice[row] + coefficient * column[row];
                let v1 = out_slice[row + 1] + coefficient * column[row + 1];
                out_slice[row] = v0;
                out_slice[row + 1] = v1;
                row += 2;
            }
            if row < n {
                out_slice[row] += coefficient * column[row];
            }
        }
    }

    fn validate_coupling_scratch(&self, scratch: &WoodburyScratch) -> Result<()> {
        if scratch.state_dim != self.state_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "coupling scratch state dimension {} does not match model state dimension {}",
                scratch.state_dim,
                self.state_dim()
            )));
        }
        if scratch.factorization == CouplingFactorization::Unfactored {
            return Err(StateSpaceError::CouplingFactorizationRequired);
        }
        if scratch.factored_input_dim != Some(self.input_dim()) {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "coupling scratch input dimension {:?} does not match model input dimension {}",
                scratch.factored_input_dim,
                self.input_dim()
            )));
        }
        Ok(())
    }

    fn validate_state_vector(&self, vector: &DVector<f64>, stage: &'static str) -> Result<()> {
        if vector.len() != self.state_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "{stage} length {} does not match model state dimension {}",
                vector.len(),
                self.state_dim()
            )));
        }
        ensure_vector_finite(vector, stage)
    }

    fn validate_input_vector(&self, u: &DVector<f64>) -> Result<()> {
        if u.len() != self.input_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "input length {} does not match model input dimension {}",
                u.len(),
                self.input_dim()
            )));
        }
        ensure_vector_finite(u, "u")
    }

    /// Pre-prefix validation shared by the three full scalar solve entry
    /// points: checks `x`, `u`, and every `SolveScratch` buffer against the
    /// model dimensions so `fill_shared_prefix` cannot panic inside nalgebra.
    fn validate_scalar_solve_inputs(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        scratch: &SolveScratch,
    ) -> Result<()> {
        self.validate_state_vector(x, "x")?;
        self.validate_input_vector(u)?;
        let n = self.state_dim();
        if scratch.n_x.len() != n
            || scratch.b_u.len() != n
            || scratch.rhs.len() != n
            || scratch.tail_rhs.len() != n
            || scratch.gain.len() != n
            || scratch.d_agg.len() != n
        {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "scalar solve scratch dimension does not match model state dimension {n}"
            )));
        }
        Ok(())
    }

    fn validate_output_vector(&self, out: &DVector<f64>) -> Result<()> {
        if out.len() != self.state_dim() {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "output length {} does not match model state dimension {}",
                out.len(),
                self.state_dim()
            )));
        }
        Ok(())
    }

    /// Computes the step-shared prefix of the scalar ideal-input solves:
    /// `N*x` into `scratch.n_x`, `B_eff*u` into `scratch.b_u`, and their
    /// elementwise sum into `scratch.rhs`.
    ///
    /// The prefix depends only on the step's `x` and `u`, so a caller solving
    /// several targets against one `(x, u)` pair fills it once and runs only
    /// the target-dependent tails ([`Self::solve_uncoupled_tail`],
    /// [`Self::solve_identity_coupled_tail`], and
    /// [`Self::solve_column_coupled_tail`]) afterwards. The `mul_to` calls
    /// and the elementwise sum are the same operations in the same order the
    /// full solves perform, so the reused prefix is bitwise the numbers a
    /// per-call recomputation produces.
    pub(crate) fn fill_shared_prefix(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        scratch: &mut SolveScratch,
    ) {
        self.fill_n_x(x, scratch);
        self.fill_shared_prefix_from_nx(u, scratch);
    }

    /// Completes the shared prefix (`B_eff*u` and `rhs = n_x + b_u`) when
    /// `scratch.n_x` already holds this model's `N*x`.
    pub(crate) fn fill_shared_prefix_from_nx(&self, u: &DVector<f64>, scratch: &mut SolveScratch) {
        let n = self.state_dim();
        self.b_eff.mul_to(u, &mut scratch.b_u);
        let rhs = &mut scratch.rhs;
        rhs.copy_from(&scratch.n_x);
        for i in 0..n {
            rhs[i] += scratch.b_u[i];
        }
        scratch.prefix_input_dim = Some(self.input_dim());
        scratch.prefix_generation = scratch.prefix_generation.wrapping_add(1);
    }

    /// Target-dependent tail of the uncoupled scalar solve, reading the
    /// shared prefix from `scratch.rhs` (see [`Self::fill_shared_prefix`]).
    ///
    /// The tail runs on `scratch.tail_rhs`, a per-call copy of the shared
    /// `rhs`, so the shared prefix survives across the step's calls. The
    /// copy is exact and the tail applies the same operations in the same
    /// order as the full solve, so the result is bitwise equal. `x` is not
    /// read (the uncoupled solve has no couplings); it is kept in the
    /// signature so the tail mirrors the full solve it completes.
    pub(crate) fn solve_uncoupled_tail(
        &self,
        _x: &DVector<f64>,
        u: &DVector<f64>,
        y_target: f64,
        output_index: usize,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        let target = ScalarSolveTarget {
            y_target,
            output_index,
            input_index,
        };
        self.validate_scalar_tail_request(u, output_index, input_index, Some(y_target), scratch)?;
        let (tail, _) =
            self.uncoupled_free_tail_validated(u, output_index, input_index, scratch)?;
        tail.solve_for(target)
    }

    /// Target-independent uncoupled free tail: the fixed output and effective
    /// gain before any target value enters. Returns the projection and whether
    /// it came from the same-step cache.
    fn uncoupled_free_tail_validated(
        &self,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        let key = TailFreeKey {
            output_index,
            input_index,
            mode: TailGainMode::Uncoupled,
            coupling_generation: 0,
            prefix_generation: scratch.prefix_generation,
        };
        if let Some(tail) = scratch.cached_free_tail(key) {
            return Ok((tail, true));
        }
        scratch.free_tail_key = None;
        let u_i_original = self.stage_scalar_tail_rhs(u, input_index, scratch)?;

        // Gain: how much does x_next change per unit of u[input_index]?
        // The uncoupled solve divides nothing, so the gain is the column
        // itself, read directly as a view.
        let g = self.b_eff.column(input_index);

        let c_row = self.c.row(output_index);
        let d_row = self.d.row(output_index);
        let y_fixed =
            (c_row * &scratch.tail_rhs)[0] + (d_row * u)[0] - d_row[input_index] * u_i_original;

        let gain_key = TailGainKey {
            output_index,
            input_index,
            mode: TailGainMode::Uncoupled,
            coupling_generation: 0,
        };
        let effective_gain = if let Some(cached) = scratch.cached_effective_gain(gain_key) {
            cached
        } else {
            let effective_gain = (c_row * g)[0] + self.d[(output_index, input_index)];
            scratch.record_effective_gain(gain_key, effective_gain);
            effective_gain
        };
        let tail = ScalarFreeTail {
            y_fixed,
            effective_gain,
        };
        scratch.record_free_tail(key, tail);
        Ok((tail, false))
    }

    /// Public crate-visible entry for the target-independent uncoupled tail,
    /// validating the request before checking the same-step cache.
    pub(crate) fn scalar_free_tail_uncoupled(
        &self,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<(ScalarFreeTail, bool)> {
        self.validate_scalar_tail_request(u, output_index, input_index, None, scratch)?;
        self.uncoupled_free_tail_validated(u, output_index, input_index, scratch)
    }

    /// Validates the scalar tail's indices, optional target finiteness,
    /// scratch dimensions, and input vector without touching per-call buffers.
    fn validate_scalar_tail_request(
        &self,
        u: &DVector<f64>,
        output_index: usize,
        input_index: usize,
        y_target: Option<f64>,
        scratch: &SolveScratch,
    ) -> Result<()> {
        if output_index >= self.output_dim() {
            return Err(StateSpaceError::OutputIndexOutOfBounds {
                output_index,
                output_dim: self.output_dim(),
            });
        }
        if input_index >= self.input_dim() {
            return Err(StateSpaceError::InputIndexOutOfBounds {
                index: input_index,
                input_dim: self.input_dim(),
            });
        }
        if let Some(y_target) = y_target
            && !y_target.is_finite()
        {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "target",
                index: output_index,
                value: y_target,
            });
        }
        match scratch.prefix_input_dim {
            None => return Err(StateSpaceError::SharedPrefixRequired),
            Some(input_dim) if input_dim != self.input_dim() => {
                return Err(StateSpaceError::DimensionMismatch(format!(
                    "scalar solve scratch prefix input dimension {input_dim} does not match model input dimension {}",
                    self.input_dim()
                )));
            }
            Some(_) => {}
        }
        let n = self.state_dim();
        if scratch.rhs.len() != n
            || scratch.tail_rhs.len() != n
            || scratch.gain.len() != n
            || scratch.d_agg.len() != n
        {
            return Err(StateSpaceError::DimensionMismatch(format!(
                "scalar solve scratch dimension does not match model state dimension {n}"
            )));
        }
        self.validate_input_vector(u)?;
        Ok(())
    }

    /// Copies the shared prefix onto `scratch.tail_rhs` and subtracts the
    /// variable input's contribution, returning the original value of
    /// `u[input_index]`.
    fn stage_scalar_tail_rhs(
        &self,
        u: &DVector<f64>,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        let n = self.state_dim();
        let u_i_original = u[input_index];
        // Fixed-input RHS: the shared prefix minus the variable input's
        // contribution, computed on the per-call copy. The `mul_to`-produced
        // prefix is bitwise the numbers the full solve computes; the
        // elementwise subtraction reproduces `left + right - b_col·u_i`
        // operand for operand.
        scratch.tail_rhs.copy_from(&scratch.rhs);
        let b_col = self.b_eff.column(input_index);
        for i in 0..n {
            scratch.tail_rhs[i] -= b_col[i] * u_i_original;
        }
        ensure_vector_finite(&scratch.tail_rhs, "x_raw_fixed")?;
        Ok(u_i_original)
    }

    /// Shared epilogue of the scalar ideal-input tails: validates the fixed
    /// output and effective gain, rejects a zero gain, and checks the solved
    /// input is finite. Owns the finite-result invariant across every
    /// dispatch path.
    fn finish_scalar_tail(
        target: ScalarSolveTarget,
        y_fixed: f64,
        effective_gain: f64,
    ) -> Result<f64> {
        if !y_fixed.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "y_fixed",
                index: target.output_index,
                value: y_fixed,
            });
        }
        if !effective_gain.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "effective_gain",
                index: target.input_index,
                value: effective_gain,
            });
        }
        if effective_gain.abs() <= ZERO_GAIN_EPSILON {
            return Err(StateSpaceError::ZeroEffectiveGain {
                input_index: target.input_index,
            });
        }
        let solved = (target.y_target - y_fixed) / effective_gain;
        if !solved.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "scalar_solution",
                index: target.input_index,
                value: solved,
            });
        }
        Ok(solved)
    }

    fn solve_for_scalar_input(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y_target: f64,
        output_index: usize,
        input_index: usize,
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        self.validate_scalar_solve_inputs(x, u, scratch)?;
        scratch.invalidate_gain_cache();
        self.fill_shared_prefix(x, u, scratch);
        self.solve_uncoupled_tail(x, u, y_target, output_index, input_index, scratch)
    }
}

fn same_coupling_group(a: &ColumnCoupling, b: &ColumnCoupling) -> bool {
    a.state_idx == b.state_idx
        && a.input_col == b.input_col
        && a.driving_temp_c.to_bits() == b.driving_temp_c.to_bits()
}

fn validate_column_couplings(
    couplings: &[ColumnCoupling],
    state_dim: usize,
    input_dim: usize,
) -> Result<()> {
    for (index, coupling) in couplings.iter().enumerate() {
        coupling.validate(index, state_dim, input_dim)?;
    }
    Ok(())
}

/// Coalesces `raw` into `out` with signed-cancellation-safe grouping.
///
/// Records merge only when `(state_idx, input_col)` match and
/// `driving_temp_c` is bitwise identical, so opposite-sign conductances with
/// distinct driving temperatures never cancel silently. A group is dropped
/// only when both its net conductance and its net `h * T_drive` sum are zero.
/// `out` must already hold enough capacity for the distinct groups; exceeding
/// it fails closed without reallocating.
pub fn coalesce_column_couplings(
    raw: &[ColumnCoupling],
    state_dim: usize,
    input_dim: usize,
    out: &mut Vec<ColumnCoupling>,
) -> Result<()> {
    coalesce_column_couplings_impl::<true>(raw, state_dim, input_dim, out)
}

/// Coalesces raw candidates whose bounds and finite fields were already
/// validated when they were pushed.
pub(crate) fn coalesce_validated_column_couplings(
    raw: &[ColumnCoupling],
    state_dim: usize,
    input_dim: usize,
    out: &mut Vec<ColumnCoupling>,
) -> Result<()> {
    coalesce_column_couplings_impl::<false>(raw, state_dim, input_dim, out)
}

fn coalesce_column_couplings_impl<const VALIDATE: bool>(
    raw: &[ColumnCoupling],
    state_dim: usize,
    input_dim: usize,
    out: &mut Vec<ColumnCoupling>,
) -> Result<()> {
    out.clear();
    if let [coupling] = raw {
        if VALIDATE {
            coupling.validate(0, state_dim, input_dim)?;
        } else {
            debug_assert!(
                coupling.state_idx < state_dim
                    && coupling.input_col < input_dim
                    && coupling.conductance_w_k.is_finite()
                    && coupling.driving_temp_c.is_finite(),
                "validated coupling candidate must stay in bounds and finite"
            );
        }
        if coupling.conductance_w_k != 0.0
            || (0.0 + coupling.conductance_w_k * coupling.driving_temp_c) != 0.0
        {
            if out.capacity() == 0 {
                return Err(StateSpaceError::CouplingCapacityExceeded {
                    required: 1,
                    capacity: 0,
                });
            }
            out.push(*coupling);
        }
        return Ok(());
    }
    if VALIDATE {
        validate_column_couplings(raw, state_dim, input_dim)?;
    } else {
        debug_assert!(
            raw.iter().all(|coupling| {
                coupling.state_idx < state_dim
                    && coupling.input_col < input_dim
                    && coupling.conductance_w_k.is_finite()
                    && coupling.driving_temp_c.is_finite()
            }),
            "validated coupling candidates must stay in bounds and finite"
        );
    }
    let mut merged = false;
    for coupling in raw.iter().copied() {
        let existing = out
            .iter()
            .position(|group| same_coupling_group(group, &coupling));
        match existing {
            Some(index) => {
                out[index].conductance_w_k += coupling.conductance_w_k;
                merged = true;
            }
            None => {
                if out.len() >= out.capacity() {
                    let required = out.len() + 1;
                    let capacity = out.capacity();
                    out.clear();
                    return Err(StateSpaceError::CouplingCapacityExceeded { required, capacity });
                }
                out.push(coupling);
            }
        }
    }

    if merged {
        let mut write = 0;
        for read in 0..out.len() {
            let group = out[read];
            let keep = if group.conductance_w_k != 0.0 {
                true
            } else {
                let mut net_product = 0.0;
                for coupling in raw {
                    if same_coupling_group(coupling, &group) {
                        net_product += coupling.conductance_w_k * coupling.driving_temp_c;
                    }
                }
                net_product != 0.0
            };
            if keep {
                out[write] = group;
                write += 1;
            }
        }
        out.truncate(write);
    } else {
        // Every group is a single raw record: its summed `h * T_drive` is
        // already represented by the signed product, so no secondary scan is
        // needed; still drop exact zero-conductance/zero-product records.
        let mut write = 0;
        for read in 0..out.len() {
            let group = out[read];
            if group.conductance_w_k != 0.0
                || (0.0 + group.conductance_w_k * group.driving_temp_c) != 0.0
            {
                out[write] = group;
                write += 1;
            }
        }
        out.truncate(write);
    }
    Ok(())
}

fn factor_lu_in_place(m: usize, lu: &mut [f64], pivots: &mut [usize], scale: f64) -> Result<()> {
    flat_lu::factor_in_place(m, lu, pivots, scale).map_err(|err| match err {
        FlatLuError::NonFinite { row, col, value } => {
            StateSpaceError::NonFiniteCouplingMatrix { row, col, value }
        }
        FlatLuError::Singular {
            pivot_value, scale, ..
        } => StateSpaceError::SingularCouplingMatrix {
            pivot: pivot_value,
            scale,
        },
        FlatLuError::ZeroDiagonal { pivot_value, .. } => StateSpaceError::SingularCouplingMatrix {
            pivot: pivot_value,
            scale,
        },
    })
}

fn solve_factored_into(
    factorization: CouplingFactorization,
    m: usize,
    lu: &[f64],
    pivots: &[usize],
    rhs: &[f64],
    out: &mut [f64],
    stage: &'static str,
) -> Result<()> {
    for (index, &value) in rhs.iter().enumerate() {
        if !value.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index,
                value,
            });
        }
    }
    match factorization {
        CouplingFactorization::Unfactored => Err(StateSpaceError::CouplingFactorizationRequired),
        CouplingFactorization::Empty => Ok(()),
        CouplingFactorization::Scalar => {
            let value = rhs[0] / lu[0];
            if !value.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage,
                    index: 0,
                    value,
                });
            }
            out[0] = value;
            Ok(())
        }
        CouplingFactorization::ClosedTwo => {
            let q0 = lu[0] * rhs[0] + lu[1] * rhs[1];
            let q1 = lu[2] * rhs[0] + lu[3] * rhs[1];
            if !q0.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage,
                    index: 0,
                    value: q0,
                });
            }
            if !q1.is_finite() {
                return Err(StateSpaceError::NonFiniteCouplingValue {
                    stage,
                    index: 1,
                    value: q1,
                });
            }
            out[0] = q0;
            out[1] = q1;
            Ok(())
        }
        CouplingFactorization::Lu => {
            out[..m].copy_from_slice(&rhs[..m]);
            flat_lu::solve_in_place(m, lu, pivots, &mut out[..m]).map_err(|err| match err {
                FlatLuError::NonFinite { row, value, .. } => {
                    StateSpaceError::NonFiniteCouplingValue {
                        stage,
                        index: row,
                        value,
                    }
                }
                FlatLuError::Singular {
                    pivot, pivot_value, ..
                } => StateSpaceError::NonFiniteCouplingValue {
                    stage,
                    index: pivot,
                    value: pivot_value,
                },
                FlatLuError::ZeroDiagonal { pivot, pivot_value } => {
                    StateSpaceError::NonFiniteCouplingValue {
                        stage,
                        index: pivot,
                        value: pivot_value,
                    }
                }
            })
        }
    }
}

#[inline]
fn ensure_vector_finite(vector: &DVector<f64>, stage: &'static str) -> Result<()> {
    for (index, &value) in vector.as_slice().iter().enumerate() {
        if !value.is_finite() {
            return Err(StateSpaceError::NonFiniteCouplingValue {
                stage,
                index,
                value,
            });
        }
    }
    Ok(())
}

fn validate_continuous_dimensions(a_c: &DMatrix<f64>, b_c: &DMatrix<f64>) -> Result<()> {
    if a_c.nrows() != a_c.ncols() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "A_c must be square, got {}x{}",
            a_c.nrows(),
            a_c.ncols()
        )));
    }

    if b_c.nrows() != a_c.nrows() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "B_c row count ({}) must match A_c dimension ({})",
            b_c.nrows(),
            a_c.nrows()
        )));
    }

    Ok(())
}

fn validate_state_space_dimensions(
    a_d: &DMatrix<f64>,
    b_d: &DMatrix<f64>,
    c: &DMatrix<f64>,
    d: &DMatrix<f64>,
) -> Result<()> {
    if a_d.nrows() != a_d.ncols() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "A_d must be square, got {}x{}",
            a_d.nrows(),
            a_d.ncols()
        )));
    }

    if b_d.nrows() != a_d.nrows() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "B_d row count ({}) must match A_d dimension ({})",
            b_d.nrows(),
            a_d.nrows()
        )));
    }

    if c.ncols() != a_d.nrows() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "C column count ({}) must match state dimension ({})",
            c.ncols(),
            a_d.nrows()
        )));
    }

    if d.nrows() != c.nrows() || d.ncols() != b_d.ncols() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "D must have shape {}x{}, got {}x{}",
            c.nrows(),
            b_d.ncols(),
            d.nrows(),
            d.ncols()
        )));
    }

    Ok(())
}

fn build_output_matrices(
    state_dim: usize,
    input_dim: usize,
    mapping: &OutputMapping,
) -> Result<(DMatrix<f64>, DMatrix<f64>)> {
    let mut c = DMatrix::zeros(mapping.output_count, state_dim);
    let mut d = DMatrix::zeros(mapping.output_count, input_dim);

    for (output_index, node_index, coeff) in &mapping.node_to_output {
        if *output_index >= mapping.output_count {
            return Err(StateSpaceError::OutputMappingOutOfBounds {
                output_index: *output_index,
                output_dim: mapping.output_count,
            });
        }
        if *node_index >= state_dim {
            return Err(StateSpaceError::NodeMappingOutOfBounds {
                node_index: *node_index,
                node_dim: state_dim,
            });
        }
        c[(*output_index, *node_index)] += *coeff;
    }

    for (output_index, input_index, coeff) in &mapping.input_to_output {
        if *output_index >= mapping.output_count {
            return Err(StateSpaceError::OutputMappingOutOfBounds {
                output_index: *output_index,
                output_dim: mapping.output_count,
            });
        }
        if *input_index >= input_dim {
            return Err(StateSpaceError::InputMappingOutOfBounds {
                input_index: *input_index,
                input_dim,
            });
        }
        d[(*output_index, *input_index)] += *coeff;
    }

    Ok((c, d))
}

/// Classifies `C`/`D` once at construction.
///
/// `DirectOneHotZeroD` requires, for every row of `C`, exactly one entry that
/// is bit-exactly `1.0` and every other entry bit-exactly `+0.0`, and every
/// entry of `D` bit-exactly `+0.0`. Bit comparison keeps `-0.0`, `NaN` and any
/// coefficient that only rounds to `1.0` in `General`, so the fast path never
/// silently changes an output.
fn classify_output_mode(c: &DMatrix<f64>, d: &DMatrix<f64>) -> OutputMode {
    let one = 1.0_f64.to_bits();
    let mut one_hot = Vec::with_capacity(c.nrows());
    for row in 0..c.nrows() {
        let mut selected = None;
        for col in 0..c.ncols() {
            let bits = c[(row, col)].to_bits();
            if bits == one {
                if selected.is_some() {
                    return OutputMode::General;
                }
                selected = Some(col);
            } else if bits != 0 {
                return OutputMode::General;
            }
        }
        match selected {
            Some(col) => one_hot.push(col),
            None => return OutputMode::General,
        }
    }
    if d.iter().any(|v| v.to_bits() != 0) {
        return OutputMode::General;
    }
    OutputMode::DirectOneHotZeroD(one_hot)
}

fn is_singular(a: &DMatrix<f64>) -> bool {
    let lu = a.clone().lu();
    let identity = DMatrix::<f64>::identity(a.nrows(), a.ncols());
    match lu.solve(&identity) {
        None => true,
        Some(a_inv) => reciprocal_condition_estimate_1_norm(a, &a_inv) <= RCOND_THRESHOLD,
    }
}

pub fn discretize_auto(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
) -> Result<(DMatrix<f64>, DMatrix<f64>)> {
    if dt == 0.0 {
        let n = a_c.nrows();
        return Ok((
            DMatrix::<f64>::identity(n, n),
            DMatrix::<f64>::zeros(n, b_c.ncols()),
        ));
    }

    // Validate before factoring: `LU::solve` asserts its matrix is square, so a
    // non-square `A_c` must be rejected here rather than panicking inside the
    // condition estimate.
    validate_continuous_dimensions(a_c, b_c)?;

    let lu = a_c.clone().lu();
    let identity = DMatrix::<f64>::identity(a_c.nrows(), a_c.ncols());

    if let Some(a_inv) = lu.solve(&identity) {
        let rcond = reciprocal_condition_estimate_1_norm(a_c, &a_inv);
        if rcond > RCOND_THRESHOLD {
            // Reuse the factorization already computed for the condition
            // estimate instead of refactoring A_c inside `discretize_zoh`.
            validate_zoh_timestep(dt)?;
            return discretize_zoh_with_lu(a_c, b_c, dt, &lu, &identity);
        }
        tracing::warn!(
            rcond,
            threshold = RCOND_THRESHOLD,
            "A_c is severely ill-conditioned; using Van Loan fallback for discretization"
        );
    } else {
        tracing::warn!("A_c is singular; using Van Loan fallback for discretization");
    }

    van_loan_discretize(a_c, b_c, dt)
}

/// Rejects a non-finite or negative timestep. The dimension check is
/// separate so callers can run it before factoring `A_c`; `discretize_zoh`
/// runs both in the order callers observe them.
fn validate_zoh_timestep(dt: f64) -> Result<()> {
    if !dt.is_finite() || dt < 0.0 {
        return Err(StateSpaceError::InvalidTimestep(dt));
    }
    Ok(())
}

/// Zero-order hold discretization, using direct LU solve for B_d.
pub fn discretize_zoh(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
) -> Result<(DMatrix<f64>, DMatrix<f64>)> {
    validate_continuous_dimensions(a_c, b_c)?;
    validate_zoh_timestep(dt)?;
    if dt == 0.0 {
        let n = a_c.nrows();
        return Ok((
            DMatrix::<f64>::identity(n, n),
            DMatrix::<f64>::zeros(n, b_c.ncols()),
        ));
    }

    let lu = a_c.clone().lu();
    let identity = DMatrix::<f64>::identity(a_c.nrows(), a_c.ncols());
    discretize_zoh_with_lu(a_c, b_c, dt, &lu, &identity)
}

/// Core of the ZOH discretization with an already-factored `A_c`.
///
/// `discretize_auto` factors `A_c` once for the reciprocal-condition
/// estimate and forwards that same `lu` here, so `B_d` is solved with
/// `lu.solve(&rhs)` exactly as `discretize_zoh` does, never through an
/// explicit inverse. Callers must have validated the dimensions and
/// established `dt != 0.0` (see [`validate_zoh_timestep`]).
fn discretize_zoh_with_lu(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
    lu: &LU<f64, Dyn, Dyn>,
    identity: &DMatrix<f64>,
) -> Result<(DMatrix<f64>, DMatrix<f64>)> {
    debug_assert!(dt != 0.0, "discretize_zoh_with_lu requires dt != 0");
    let a_d = matrix_exp(&(a_c * dt))?;
    let rhs = (&a_d - identity) * b_c;
    let b_d = lu
        .solve(&rhs)
        .ok_or(StateSpaceError::SingularContinuousMatrix)?;

    Ok((a_d, b_d))
}

/// Van Loan augmented-matrix discretization fallback for singular A_c.
pub fn van_loan_discretize(
    a_c: &DMatrix<f64>,
    b_c: &DMatrix<f64>,
    dt: f64,
) -> Result<(DMatrix<f64>, DMatrix<f64>)> {
    validate_continuous_dimensions(a_c, b_c)?;

    if dt == 0.0 {
        let n = a_c.nrows();
        return Ok((
            DMatrix::<f64>::identity(n, n),
            DMatrix::<f64>::zeros(n, b_c.ncols()),
        ));
    }

    let n = a_c.nrows();
    let m = b_c.ncols();
    let mut block = DMatrix::<f64>::zeros(n + m, n + m);

    for row in 0..n {
        for col in 0..n {
            block[(row, col)] = a_c[(row, col)];
        }
        for col in 0..m {
            block[(row, n + col)] = b_c[(row, col)];
        }
    }

    let expm = matrix_exp(&(block * dt))?;

    let mut a_d = DMatrix::<f64>::zeros(n, n);
    let mut b_d = DMatrix::<f64>::zeros(n, m);

    for row in 0..n {
        for col in 0..n {
            a_d[(row, col)] = expm[(row, col)];
        }
        for col in 0..m {
            b_d[(row, col)] = expm[(row, n + col)];
        }
    }

    Ok((a_d, b_d))
}

/// Matrix exponential via Padé (order-13) scaling-and-squaring.
pub fn matrix_exp(m: &DMatrix<f64>) -> Result<DMatrix<f64>> {
    if m.nrows() != m.ncols() {
        return Err(StateSpaceError::DimensionMismatch(format!(
            "matrix_exp requires a square matrix, got {}x{}",
            m.nrows(),
            m.ncols()
        )));
    }

    let n = m.nrows();
    if n == 0 {
        return Ok(DMatrix::zeros(0, 0));
    }

    let norm_1 = matrix_one_norm(m);
    if norm_1 == 0.0 {
        return Ok(DMatrix::<f64>::identity(n, n));
    }

    let theta_13 = 5.371_920_351_148_152_f64;
    let s = (libm::log2(norm_1 / theta_13).ceil().max(0.0)) as u32;
    let scale = libm::ldexp(1.0, -(s as i32));
    let a = m * scale;

    let a2 = &a * &a;
    let a4 = &a2 * &a2;
    let a6 = &a4 * &a2;
    let identity = DMatrix::<f64>::identity(n, n);

    let b = [
        64_764_752_532_480_000.0,
        32_382_376_266_240_000.0,
        7_771_770_303_897_600.0,
        1_187_353_796_428_800.0,
        129_060_195_264_000.0,
        10_559_470_521_600.0,
        670_442_572_800.0,
        33_522_128_640.0,
        1_323_241_920.0,
        40_840_800.0,
        960_960.0,
        16_380.0,
        182.0,
        1.0,
    ];

    let u_inner = &a6 * (&a6 * b[13] + &a4 * b[11] + &a2 * b[9])
        + &a6 * b[7]
        + &a4 * b[5]
        + &a2 * b[3]
        + &identity * b[1];
    let u = &a * u_inner;

    let v = &a6 * (&a6 * b[12] + &a4 * b[10] + &a2 * b[8])
        + &a6 * b[6]
        + &a4 * b[4]
        + &a2 * b[2]
        + &identity * b[0];

    let p = &v + &u;
    let q = &v - &u;

    let lu = q.lu();
    let mut r = lu.solve(&p).ok_or(StateSpaceError::SingularPadeMatrix)?;

    for _ in 0..s {
        r = &r * &r;
    }

    Ok(r)
}

/// Checks RC stability; returns `Err(StabilityResult)` for recoverable failure.
pub fn eigenvalue_check(
    a_c: &DMatrix<f64>,
    a_d: &DMatrix<f64>,
) -> std::result::Result<StabilityResult, StabilityResult> {
    let continuous_eigs = a_c.clone().complex_eigenvalues();
    let discrete_eigs = a_d.clone().complex_eigenvalues();

    let continuous_stable = continuous_eigs.iter().all(|lambda| lambda.re < 0.0);
    let discrete_stable = discrete_eigs
        .iter()
        .all(|lambda| libm::hypot(lambda.re, lambda.im) < 1.0);

    let near_unity_eigenvalues = discrete_eigs
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, lambda)| libm::hypot(lambda.re, lambda.im) > NEAR_UNITY_EIGENVALUE_THRESHOLD)
        .collect::<Vec<_>>();

    for (index, eigenvalue) in &near_unity_eigenvalues {
        tracing::warn!(
            eigen_index = *index,
            eigen_real = eigenvalue.re,
            eigen_imag = eigenvalue.im,
            magnitude = libm::hypot(eigenvalue.re, eigenvalue.im),
            "Near-unity discrete eigenvalue detected; convergence may be slow"
        );
    }

    let result = StabilityResult {
        continuous_stable,
        discrete_stable,
        near_unity_eigenvalues,
    };

    if result.continuous_stable && result.discrete_stable {
        Ok(result)
    } else {
        Err(result)
    }
}

/// Conservative upper bound on the spectral radius via Gershgorin circle theorem.
///
/// Computes max over rows of `|a_ii| + Σ_{j≠i} |a_ij|` (the matrix infinity-norm).
/// This is always ≥ the true spectral radius; equality holds for diagonal matrices.
/// Runs in O(n²) time.
pub fn gershgorin_spectral_radius(a: &DMatrix<f64>) -> f64 {
    let n = a.nrows();
    let mut max_row_sum = 0.0_f64;
    for i in 0..n {
        let center = a[(i, i)].abs();
        let radius: f64 = (0..n).filter(|&j| j != i).map(|j| a[(i, j)].abs()).sum();
        max_row_sum = max_row_sum.max(center + radius);
    }
    max_row_sum
}

/// Checks if all Gershgorin discs of a matrix lie in the closed left half-plane.
///
/// For each row i, the disc is centered at `a_ii` with radius `Σ_{j≠i} |a_ij|`.
/// If `a_ii + radius <= 0` for all rows, all eigenvalues have `Re(lambda) <= 0`.
/// This is sufficient (but not necessary) for continuous-time stability, and
/// combined with CN A-stability, guarantees discrete stability.
fn gershgorin_continuous_stable(a: &DMatrix<f64>) -> bool {
    let n = a.nrows();
    for i in 0..n {
        let center = a[(i, i)];
        let radius: f64 = (0..n).filter(|&j| j != i).map(|j| a[(i, j)].abs()).sum();
        if center + radius > 1e-10 {
            return false;
        }
    }
    true
}

fn matrix_one_norm(m: &DMatrix<f64>) -> f64 {
    (0..m.ncols())
        .map(|col| (0..m.nrows()).map(|row| m[(row, col)].abs()).sum::<f64>())
        .fold(0.0, f64::max)
}

fn reciprocal_condition_estimate_1_norm(a: &DMatrix<f64>, a_inv: &DMatrix<f64>) -> f64 {
    let norm_a = matrix_one_norm(a);
    let norm_a_inv = matrix_one_norm(a_inv);

    if norm_a == 0.0 || norm_a_inv == 0.0 {
        return 0.0;
    }

    1.0 / (norm_a * norm_a_inv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nalgebra::Dyn;
    use nalgebra::linalg::LU;

    /// Asserts two vectors are equal bit for bit, reporting the first
    /// mismatching index with both values and their bit patterns.
    fn assert_vector_bits_equal(actual: &DVector<f64>, expected: &DVector<f64>, label: &str) {
        assert_eq!(actual.len(), expected.len(), "{label}: length mismatch");
        for i in 0..actual.len() {
            assert_eq!(
                actual[i].to_bits(),
                expected[i].to_bits(),
                "{label}: index {i} differs: helper={} ({:#018x}) dense={} ({:#018x})",
                actual[i],
                actual[i].to_bits(),
                expected[i],
                expected[i].to_bits()
            );
        }
    }

    fn assert_matrix_close(actual: &DMatrix<f64>, expected: &DMatrix<f64>, tol: f64) {
        assert_eq!(actual.shape(), expected.shape());
        for row in 0..actual.nrows() {
            for col in 0..actual.ncols() {
                let delta = (actual[(row, col)] - expected[(row, col)]).abs();
                assert!(
                    delta <= tol,
                    "matrix mismatch at ({row}, {col}): actual={}, expected={}, delta={delta}",
                    actual[(row, col)],
                    expected[(row, col)]
                );
            }
        }
    }

    /// Asserts two matrices are equal bit for bit, reporting the first
    /// mismatching entry with both values and their bit patterns.
    fn assert_matrix_bits_equal(actual: &DMatrix<f64>, expected: &DMatrix<f64>, label: &str) {
        assert_eq!(actual.shape(), expected.shape(), "{label}: shape mismatch");
        for row in 0..actual.nrows() {
            for col in 0..actual.ncols() {
                assert_eq!(
                    actual[(row, col)].to_bits(),
                    expected[(row, col)].to_bits(),
                    "{label}: ({row},{col}) differs: actual={} ({:#018x}) expected={} ({:#018x})",
                    actual[(row, col)],
                    actual[(row, col)].to_bits(),
                    expected[(row, col)],
                    expected[(row, col)].to_bits()
                );
            }
        }
    }

    /// Largest absolute entry over an iterator, used for residual and
    /// backward-error bounds.
    fn max_abs(values: impl Iterator<Item = f64>) -> f64 {
        values.fold(0.0_f64, |acc, v| acc.max(v.abs()))
    }

    /// Builds and factors `(I + D)` from the coupling list: the same matrix the
    /// coupled step solves in closed form, factorized here as the LU oracle the
    /// closed-form paths are checked against.
    fn factor_identity_plus_couplings(
        n: usize,
        couplings: &[(usize, f64, f64)],
    ) -> LU<f64, Dyn, Dyn> {
        let mut i_plus_d = DMatrix::<f64>::identity(n, n);
        for &(idx, d_diag, _) in couplings {
            i_plus_d[(idx, idx)] += d_diag;
        }
        i_plus_d.lu()
    }

    /// LU-oracle reference for the coupled scalar solve: builds the coupled RHS
    /// `(N - D)·x + B_eff*u + f` and resolves both the state and the gain
    /// column with a freshly factored `(I + D)` instead of the closed-form
    /// diagonal scaling.
    fn reference_coupled_scalar_solve(
        model: &StateSpaceModel,
        x: &DVector<f64>,
        u: &DVector<f64>,
        y_target: f64,
        output_index: usize,
        input_index: usize,
        couplings: &[(usize, f64, f64)],
    ) -> f64 {
        let lu = factor_identity_plus_couplings(model.state_dim(), couplings);
        let u_i_original = u[input_index];

        let mut rhs_fixed = model.n_mat() * x + model.b_eff() * u
            - model.b_eff().column(input_index) * u_i_original;
        for &(idx, d_diag, forcing) in couplings {
            rhs_fixed[idx] -= d_diag * x[idx];
            rhs_fixed[idx] += forcing;
        }

        let x_next_fixed = lu
            .solve(&rhs_fixed)
            .expect("oracle factorization of (I + D) should be nonsingular");
        let g = lu
            .solve(&model.b_eff().column(input_index).into_owned())
            .expect("oracle factorization of (I + D) should be nonsingular");

        let c_row = model.c().row(output_index);
        let d_row = model.d().row(output_index);
        let y_fixed =
            (c_row * &x_next_fixed)[0] + (d_row * u)[0] - d_row[input_index] * u_i_original;
        let effective_gain = (c_row * &g)[0] + model.d()[(output_index, input_index)];

        (y_target - y_fixed) / effective_gain
    }

    #[test]
    fn matrix_exp_matches_known_rotation_case() {
        let m = DMatrix::from_row_slice(2, 2, &[0.0, 1.0, -1.0, 0.0]);
        let expm = matrix_exp(&m).unwrap();
        let expected = DMatrix::from_row_slice(
            2,
            2,
            &[1.0_f64.cos(), 1.0_f64.sin(), -1.0_f64.sin(), 1.0_f64.cos()],
        );
        assert_matrix_close(&expm, &expected, 1.0e-12);
    }

    #[test]
    fn one_r_one_c_matches_analytic_solution() {
        let r = 1.0;
        let c = 1000.0;
        let dt = 60.0;
        let a_c = DMatrix::from_row_slice(1, 1, &[-1.0 / (r * c)]);
        let b_c = DMatrix::from_row_slice(1, 1, &[1.0 / (r * c)]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
            .expect("state-space model should build");

        let mut x = DVector::from_row_slice(&[20.0]);
        let u = DVector::from_row_slice(&[0.0]);

        for _ in 0..100 {
            x = model.step(&x, &u);
        }

        let t = 100.0 * dt;
        let expected = 0.0 + (20.0 - 0.0) * (-t / (r * c)).exp();
        assert!((x[0] - expected).abs() < 0.01);
    }

    #[test]
    fn three_r_two_c_cn_stepping_matches_zoh_reference_within_tolerance() {
        // CN discretization gives different internal matrices than ZOH, but
        // stepping behavior converges to the same steady state and tracks
        // the analytical solution within O(dt²) per step.
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.020, 0.0, 0.0, -0.010]);
        let b_c = DMatrix::from_row_slice(
            2,
            4,
            &[0.010, 0.005, 0.000, 0.002, 0.000, 0.004, 0.006, 0.001],
        );

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![(0, 2, 0.25), (1, 3, 0.10)],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("state-space model should build");

        // C and D matrices are independent of discretization method
        let c_expected = DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]);
        let d_expected = DMatrix::from_row_slice(2, 4, &[0.0, 0.0, 0.25, 0.0, 0.0, 0.0, 0.0, 0.10]);
        assert_matrix_close(model.c(), &c_expected, 1.0e-12);
        assert_matrix_close(model.d(), &d_expected, 1.0e-12);

        // Step the CN model and ZOH reference to compare behavior
        let (a_d_zoh, b_d_zoh) = discretize_zoh(&a_c, &b_c, 60.0).unwrap();
        let zoh_model =
            StateSpaceModel::from_discrete(a_d_zoh, b_d_zoh, c_expected.clone(), d_expected)
                .unwrap();

        let mut x_cn = DVector::from_row_slice(&[20.0, 15.0]);
        let mut x_zoh = x_cn.clone();
        let u = DVector::from_row_slice(&[30.0, 25.0, 10.0, 5.0]);

        for _ in 0..100 {
            x_cn = model.step(&x_cn, &u);
            x_zoh = zoh_model.step(&x_zoh, &u);
        }

        // After 100 steps (100 min), both should be close to the same steady state
        for i in 0..2 {
            assert!(
                (x_cn[i] - x_zoh[i]).abs() < 0.1,
                "CN vs ZOH diverged at state {i}: cn={}, zoh={}",
                x_cn[i],
                x_zoh[i]
            );
        }
    }

    #[test]
    fn singular_a_uses_van_loan_fallback_and_matches_expected() {
        let a_c = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, -1.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 2.0]);

        let zoh = discretize_zoh(&a_c, &b_c, 1.0);
        assert!(matches!(
            zoh,
            Err(StateSpaceError::SingularContinuousMatrix)
        ));

        let (a_d, b_d) = van_loan_discretize(&a_c, &b_c, 1.0)
            .expect("van_loan_discretize should succeed for valid dimensions");
        let a_expected = DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, (-1.0_f64).exp()]);
        let b_expected = DMatrix::from_row_slice(2, 1, &[1.0, 2.0 * (1.0 - (-1.0_f64).exp())]);

        assert_matrix_close(&a_d, &a_expected, 1.0e-12);
        assert_matrix_close(&b_d, &b_expected, 1.0e-12);

        let stability = eigenvalue_check(&a_c, &a_d)
            .expect_err("degenerate singular case should fail strict stability check");
        assert!(!stability.continuous_stable);
        assert!(!stability.discrete_stable);
        assert!(!stability.near_unity_eigenvalues.is_empty());
    }

    #[test]
    fn unstable_continuous_system_returns_err_stability_result() {
        let a_c = DMatrix::from_row_slice(1, 1, &[0.1]);
        let a_d = matrix_exp(&(&a_c * 1.0)).unwrap();

        let stability = eigenvalue_check(&a_c, &a_d)
            .expect_err("positive continuous eigenvalue should fail stability");

        assert!(!stability.continuous_stable);
        assert!(!stability.discrete_stable);
    }

    #[test]
    fn solve_for_input_recovers_exact_scalar_with_non_zero_d_column() {
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.9]),
            DMatrix::from_row_slice(1, 2, &[0.05, 0.20]),
            DMatrix::from_row_slice(1, 1, &[1.0]),
            DMatrix::from_row_slice(1, 2, &[0.0, 0.10]),
        )
        .expect("discrete model should build");

        let x = DVector::from_row_slice(&[10.0]);
        let mut u = DVector::from_row_slice(&[3.0, 0.0]);

        let known_u_i = 4.25;
        u[1] = known_u_i;
        let y_target = model.output(&model.step(&x, &u), &u)[0];

        u[1] = 0.0;
        let mut scratch = SolveScratch::new(model.state_dim());
        let solved = model
            .solve_for_input(&x, &u, y_target, 1, &mut scratch)
            .expect("input should be solvable");

        assert!((solved - known_u_i).abs() < 1.0e-9);

        u[1] = solved;
        let y_roundtrip = model.output(&model.step(&x, &u), &u)[0];
        assert!((y_roundtrip - y_target).abs() < 1.0e-9);
    }

    #[test]
    fn discrete_eigenvalues_match_continuous_exponential() {
        // Standard control theory: eigenvalues of A_d = exp(eigenvalues(A_c) * dt)
        // For a 2x2 system with known eigenvalues
        let a_c = DMatrix::from_row_slice(2, 2, &[-2.0, 0.0, 0.0, -3.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 1.0]);
        let dt = 0.5;
        let (a_d, _) = discretize_zoh(&a_c, &b_c, dt).unwrap();

        // Eigenvalues of diagonal A_c are -2, -3
        // Expected discrete eigenvalues: exp(-2*0.5) = exp(-1), exp(-3*0.5) = exp(-1.5)
        let eigs = a_d.complex_eigenvalues();
        let mut eig_reals: Vec<f64> = eigs.iter().map(|e| e.re).collect();
        eig_reals.sort_by(|a, b| a.partial_cmp(b).unwrap());

        assert!(
            (eig_reals[0] - (-1.5_f64).exp()).abs() < 1e-10,
            "λ1: {}, expected {}",
            eig_reals[0],
            (-1.5_f64).exp()
        );
        assert!(
            (eig_reals[1] - (-1.0_f64).exp()).abs() < 1e-10,
            "λ2: {}, expected {}",
            eig_reals[1],
            (-1.0_f64).exp()
        );
    }

    #[test]
    fn matrix_exp_2x2_diagonal_matches_scalar_exp() {
        // For diagonal matrix, expm(diag(a,b)) = diag(exp(a), exp(b))
        let m = DMatrix::from_row_slice(2, 2, &[-0.5, 0.0, 0.0, -2.0]);
        let result = matrix_exp(&m).unwrap();
        assert!((result[(0, 0)] - (-0.5_f64).exp()).abs() < 1e-14);
        assert!((result[(1, 1)] - (-2.0_f64).exp()).abs() < 1e-14);
        assert!(result[(0, 1)].abs() < 1e-14);
        assert!(result[(1, 0)].abs() < 1e-14);
    }

    #[test]
    fn from_continuous_accepts_singular_a_c() {
        // A_c has a zero eigenvalue (row 0 is all zeros), making it singular.
        // CN discretization should still succeed: M = I - dt/2·A_c is non-singular
        // even when A_c is singular. The equivalent A_d = M⁻¹·N has eigenvalue 1.0
        // for the zero-eigenvalue mode, which is marginally stable.
        let a_c = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, -1.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 2.0]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 1.0, &mapping)
            .expect("from_continuous should succeed for singular A_c");

        // Verify stepping behavior: state 0 should integrate input,
        // state 1 should decay toward steady state
        let mut x = DVector::from_row_slice(&[0.0, 0.0]);
        let u = DVector::from_row_slice(&[1.0]);

        x = model.step(&x, &u);
        // State 0: with A_c=0, CN gives x[k+1] = x[k] + dt*b_c[0]*u = 0 + 1*1*1 = 1.0
        assert!(
            (x[0] - 1.0).abs() < 1e-10,
            "state 0 should integrate: got {}",
            x[0]
        );
        // State 1: should move toward steady state (positive, since b_c[1]=2 and a_c[1,1]=-1)
        assert!(x[1] > 0.0, "state 1 should increase from 0: got {}", x[1]);
    }

    /// A well-conditioned continuous model's `steady_state` satisfies the
    /// equilibrium `A_c·x + B_c·u = 0` to a tight backward error.
    #[test]
    fn steady_state_continuous_equilibrium_has_tight_backward_error() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0, 0.5, 0.2, -2.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 0.5]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("well-conditioned continuous model");
        let u = DVector::from_row_slice(&[10.0]);
        let x = model.steady_state(&u).expect("non-singular solve");

        let forcing = &b_c * &u;
        let residual = &a_c * &x + &forcing;
        let scale = max_abs(a_c.iter().copied()) * max_abs(x.iter().copied())
            + max_abs(forcing.iter().copied());
        let residual_max = max_abs(residual.iter().copied());
        assert!(
            residual_max <= 1e-14 * scale,
            "continuous equilibrium residual {residual_max} exceeds backward-error bound {}",
            1e-14 * scale
        );
    }

    /// A well-conditioned discrete model's `steady_state` satisfies the
    /// equilibrium `(I - N)*x - B_eff*u = 0` to a tight backward error.
    #[test]
    fn steady_state_discrete_equilibrium_has_tight_backward_error() {
        let a_d = DMatrix::from_row_slice(2, 2, &[0.9, 0.05, 0.0, 0.85]);
        let b_d = DMatrix::from_row_slice(2, 1, &[0.1, 0.2]);
        let model = StateSpaceModel::from_discrete(
            a_d.clone(),
            b_d.clone(),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 1),
        )
        .expect("discrete model");
        let u = DVector::from_row_slice(&[5.0]);
        let x = model.steady_state(&u).expect("non-singular solve");

        let lhs = DMatrix::<f64>::identity(2, 2) - &a_d;
        let forcing = &b_d * &u;
        let residual = &lhs * &x - &forcing;
        let scale = max_abs(lhs.iter().copied()) * max_abs(x.iter().copied())
            + max_abs(forcing.iter().copied());
        let residual_max = max_abs(residual.iter().copied());
        assert!(
            residual_max <= 1e-14 * scale,
            "discrete equilibrium residual {residual_max} exceeds backward-error bound {}",
            1e-14 * scale
        );
    }

    /// A singular or rank-deficient system has no steady state: the LU solve
    /// must report `None` rather than returning a meaningless solution.
    #[test]
    fn steady_state_returns_none_for_singular_and_rank_deficient_systems() {
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        // Continuous A_c with a zero eigenvalue (row 0 is all zeros).
        let a_c = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, -1.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 2.0]);
        let continuous = StateSpaceModel::from_continuous(&a_c, &b_c, 1.0, &mapping)
            .expect("from_continuous accepts singular A_c");
        assert!(
            continuous
                .steady_state(&DVector::from_row_slice(&[1.0]))
                .is_none(),
            "a singular continuous system must not report a steady state"
        );

        // Discrete N is rank one, so (I - N) is rank deficient.
        let n = DMatrix::from_row_slice(2, 2, &[0.5, 0.5, 0.5, 0.5]);
        let b_d = DMatrix::from_row_slice(2, 1, &[0.1, 0.2]);
        let discrete =
            StateSpaceModel::from_discrete(n, b_d, DMatrix::identity(2, 2), DMatrix::zeros(2, 1))
                .expect("discrete model");
        assert!(
            discrete
                .steady_state(&DVector::from_row_slice(&[1.0]))
                .is_none(),
            "a rank-deficient discrete system must not report a steady state"
        );
    }

    /// A subnormal or tiny pivot overflows the triangular back-substitution to
    /// infinity without the factorization reporting singularity, so the
    /// finite filter is the only guard against a non-finite steady state on
    /// both the continuous and discrete paths.
    #[test]
    fn steady_state_rejects_non_finite_solution_from_subnormal_pivot() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0, 0.0, 0.0, -1e-320]);
        let b_c = DMatrix::from_row_slice(2, 1, &[0.0, 1.0]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 1.0, &mapping)
            .expect("from_continuous accepts the subnormal pivot");
        let x = model.steady_state(&DVector::from_row_slice(&[1.0]));
        assert!(
            x.is_none(),
            "a non-finite continuous LU solution must be rejected, got {x:?}"
        );

        // Discrete path: I - A_d has a tiny non-zero pivot (~1e-15) that is
        // non-singular to LU, while B_d * u = 1e300 overflows back-substitution
        // to +inf; the discrete finite filter must reject it.
        let a_d = DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 1.0 - 1e-15]);
        let b_d = DMatrix::from_row_slice(2, 1, &[0.0, 1e300]);
        let c = DMatrix::from_row_slice(1, 2, &[1.0, 0.0]);
        let d = DMatrix::zeros(1, 1);
        let discrete = StateSpaceModel::from_discrete(a_d, b_d, c, d)
            .expect("from_discrete accepts the near-unity eigenvalue");
        let x_d = discrete.steady_state(&DVector::from_row_slice(&[1.0]));
        assert!(
            x_d.is_none(),
            "a non-finite discrete LU solution must be rejected, got {x_d:?}"
        );
    }

    #[test]
    fn verify_stability_returns_stable_for_known_stable_system() {
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.3]),
            DMatrix::from_row_slice(2, 1, &[0.1, 0.2]),
            DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
            DMatrix::from_row_slice(1, 1, &[0.0]),
        )
        .unwrap();

        let verdict = model.verify_stability().unwrap();
        assert_eq!(verdict, StabilityVerdict::Stable);
    }

    #[test]
    fn verify_stability_returns_marginally_unstable_for_eigenvalue_gt_one() {
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[1.5, 0.0, 0.0, 0.3]),
            DMatrix::from_row_slice(2, 1, &[0.1, 0.2]),
            DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
            DMatrix::from_row_slice(1, 1, &[0.0]),
        )
        .unwrap();

        let verdict = model.verify_stability().unwrap();
        match verdict {
            StabilityVerdict::MarginallyUnstable {
                max_eigenvalue_magnitude,
            } => {
                assert!((max_eigenvalue_magnitude - 1.5).abs() < 1e-10);
            }
            other => panic!("expected MarginallyUnstable, got {other:?}"),
        }
    }

    #[test]
    fn verify_stability_uses_complex_eigenvalue_magnitude() {
        // Eigenvalues are +/-1.5i: their real parts are zero, but their
        // magnitudes place the discrete system outside the unit circle.
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.0, 1.5, -1.5, 0.0]),
            DMatrix::zeros(2, 1),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 1),
        )
        .unwrap();

        match model.verify_stability().unwrap() {
            StabilityVerdict::MarginallyUnstable {
                max_eigenvalue_magnitude,
            } => assert!((max_eigenvalue_magnitude - 1.5).abs() < 1e-12),
            other => panic!("expected MarginallyUnstable, got {other:?}"),
        }
    }

    #[test]
    fn eigenvalue_check_rejects_complex_eigenvalues_outside_unit_circle() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0, 0.0, 0.0, -2.0]);
        let a_d = DMatrix::from_row_slice(2, 2, &[0.0, 1.5, -1.5, 0.0]);

        let result = eigenvalue_check(&a_c, &a_d)
            .expect_err("complex eigenvalues with magnitude 1.5 must be unstable");
        assert!(result.continuous_stable);
        assert!(!result.discrete_stable);
        assert_eq!(result.near_unity_eigenvalues.len(), 2);
    }

    #[test]
    fn gershgorin_bound_is_tight_for_diagonal_matrix() {
        // For a diagonal matrix, Gershgorin radii are zero so the bound equals
        // the max absolute diagonal entry -- exactly the spectral radius.
        let diag = DMatrix::from_row_slice(3, 3, &[0.8, 0.0, 0.0, 0.0, -0.5, 0.0, 0.0, 0.0, 0.9]);
        let bound = gershgorin_spectral_radius(&diag);
        assert!((bound - 0.9).abs() < 1e-14, "expected 0.9, got {bound}");
    }

    #[test]
    fn cn_1r1c_24h_decay_matches_analytical() {
        // 1R1C thermal network: C=500kJ/K, UA=100W/K, τ=5000s
        // Zone starts at 20°C, outdoor at 0°C, free decay for 24h
        let c_th = 500_000.0; // J/K
        let ua = 100.0; // W/K
        let dt = 60.0; // s
        let steps = 1440; // 24h

        let a_c = DMatrix::from_row_slice(1, 1, &[-ua / c_th]);
        let b_c = DMatrix::from_row_slice(1, 1, &[ua / c_th]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
            .expect("1R1C model should build");

        let mut x = DVector::from_row_slice(&[20.0]);
        let u = DVector::from_row_slice(&[0.0]);

        for _ in 0..steps {
            x = model.step(&x, &u);
        }

        let t = (steps as f64) * dt;
        let t_analytical = 20.0 * (-ua / c_th * t).exp();
        assert!(
            (x[0] - t_analytical).abs() < 0.05,
            "CN result {:.6} should match analytical {:.6} within 0.05°C",
            x[0],
            t_analytical
        );
    }

    #[test]
    fn zoh_no_overshoot_where_explicit_overshoots() {
        // Massively stiff system: τ=0.1s with dt=60s (dt/τ=600)
        // Explicit Euler would wildly overshoot; ZOH (exact) decays to zero.
        let a_c = DMatrix::from_row_slice(1, 1, &[-10.0]);
        let b_c = DMatrix::from_row_slice(1, 1, &[10.0]);
        let dt = 60.0;

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping)
            .expect("ZOH model should build for stiff system");

        let x0 = DVector::from_row_slice(&[20.0]);
        let u = DVector::from_row_slice(&[0.0]);
        let x_next = model.step(&x0, &u);

        // ZOH is exact: exp(-10*60) ≈ 0, so the state decays to near zero.
        // No sign oscillation (unlike CN), no overshoot (unlike explicit Euler).
        assert!(
            x_next[0].abs() <= 20.0,
            "ZOH magnitude should not exceed initial: |T|={}, expected ≤ 20",
            x_next[0].abs()
        );
        assert!(
            x_next[0].abs() < 0.01,
            "ZOH should decay to near zero for extreme stiffness: got {}",
            x_next[0]
        );

        // Explicit ZOH: for this extreme stiffness, discretize_zoh may succeed
        // but the resulting A_d = exp(-10*60) ≈ 0 (no overshoot either for
        // exact ZOH). Use van_loan as a more general fallback.
        // Instead, manually construct the explicit (forward Euler) discrete model:
        // A_d_fe = I + dt*A_c, B_d_fe = dt*B_c
        let a_d_fe = DMatrix::from_row_slice(1, 1, &[1.0 + dt * (-10.0)]);
        let b_d_fe = DMatrix::from_row_slice(1, 1, &[dt * 10.0]);
        let c_mat = DMatrix::from_row_slice(1, 1, &[1.0]);
        let d_mat = DMatrix::from_row_slice(1, 1, &[0.0]);

        let explicit_model = StateSpaceModel::from_discrete(a_d_fe, b_d_fe, c_mat, d_mat)
            .expect("explicit model should build");

        let x_explicit = explicit_model.step(&x0, &u);
        let overshoots = x_explicit[0] < 0.0 || x_explicit[0] > 20.0;
        assert!(
            overshoots,
            "explicit forward Euler should overshoot: T={}, expected outside [0, 20]",
            x_explicit[0]
        );
    }

    #[test]
    fn step_into_produces_same_result_as_step() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.02, 0.01, 0.005, -0.015]);
        let b_c = DMatrix::from_row_slice(2, 2, &[0.01, 0.005, 0.003, 0.007]);

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("model should build");

        let x = DVector::from_row_slice(&[20.0, 15.0]);
        let u = DVector::from_row_slice(&[30.0, 25.0]);

        let x_step = model.step(&x, &u);

        let mut x_into = DVector::zeros(2);
        model.step_into(&x, &u, &mut x_into);

        for i in 0..2 {
            assert!(
                (x_step[i] - x_into[i]).abs() == 0.0,
                "step and step_into differ at index {i}: step={}, step_into={}",
                x_step[i],
                x_into[i]
            );
        }
    }

    /// The scheduled flow's variant discharges the mass node within the step.
    ///
    /// The night purge's mechanism at the operator level: the fan's conductance
    /// between the zone air node and outdoor pins the air node near the
    /// quasi-steady blend of outdoor and the surfaces, and the surfaces'
    /// within-step dynamics discharge through the interior film into that
    /// pinned air. A fan-free discretization conserves the air+surface pair's
    /// heat inside the step (the air equilibrates with the mass, the pair's
    /// mean is a near-null mode), so the mass node cannot discharge however the
    /// zone row's post-step diagonal is damped: the failure mode that held
    /// BESTEST 950's concrete at ~30 C through every purged night.
    ///
    /// Setup: two states, the zone air (C = 129 262 J/K, the BESTEST zone air
    /// capacitance) and a mass node (C = 1.0e6 J/K), an interior film of
    /// 300 W/K between them, the fan's 470 W/K (the 0.4731 m3/s BESTEST fan at
    /// ~1 kg/m3) between the air node and 10 C outdoor, both nodes at 30 C,
    /// dt = 3600 s. The series conductance of film and fan is 183 W/K, giving
    /// tau = 5460 s, so the variant's mass node gives up about 48 percent of
    /// its excess over outdoor within the hour; the fan-free
    /// discretization's mass node must not move at all.
    #[test]
    fn flow_variant_discharges_the_mass_node_within_the_step() {
        let c_air = 129_262.0;
        let c_mass = 1.0e6;
        let g_film = 300.0;
        let g_fan = 470.0;
        // States: [0] zone air, [1] mass node. Inputs: [0] outdoor temp.
        let a_c_base = DMatrix::from_row_slice(
            2,
            2,
            &[
                -g_film / c_air,
                g_film / c_air,
                g_film / c_mass,
                -g_film / c_mass,
            ],
        );
        let b_c_base = DMatrix::from_row_slice(2, 1, &[0.0, 0.0]);
        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let base = StateSpaceModel::from_continuous(&a_c_base, &b_c_base, 3600.0, &mapping)
            .expect("the fan-free model builds");

        let mut a_c_variant = a_c_base.clone();
        a_c_variant[(0, 0)] -= g_fan / c_air;
        let b_c_variant = DMatrix::from_row_slice(2, 1, &[g_fan / c_air, 0.0]);
        let variant =
            StateSpaceModel::from_continuous(&a_c_variant, &b_c_variant, 3600.0, &mapping)
                .expect("the flow variant builds");

        let x0 = DVector::from_row_slice(&[30.0, 30.0]);
        let u = DVector::from_row_slice(&[10.0]);

        let x_base = base.step(&x0, &u);
        let x_variant = variant.step(&x0, &u);

        assert!(
            x_base[1] > 29.5,
            "the fan-free discretization's mass node must stay put within the \
             step (the air+mass pair's heat is conserved inside N): got {}",
            x_base[1]
        );
        assert!(
            x_variant[1] < 25.0,
            "the flow variant's mass node must discharge into the fan-pinned \
             air within the step (tau = 5460 s, 48 percent of the excess by \
             3600 s): got {}",
            x_variant[1]
        );
        assert!(
            x_variant[0] > 10.0 && x_variant[0] < x_variant[1],
            "the variant's air node sits on the film/fan blend between outdoor \
             and the discharging mass: air {}, mass {}",
            x_variant[0],
            x_variant[1]
        );
    }

    #[test]
    fn from_discrete_backward_compat() {
        // Verify that from_discrete degenerates to x[k+1] = A_d*x + B_d*u
        let a_d = DMatrix::from_row_slice(2, 2, &[0.9, 0.05, 0.0, 0.85]);
        let b_d = DMatrix::from_row_slice(2, 2, &[0.1, 0.0, 0.0, 0.15]);
        let c_mat = DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]);
        let d_mat = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, 0.0]);

        let model = StateSpaceModel::from_discrete(a_d.clone(), b_d.clone(), c_mat, d_mat)
            .expect("discrete model should build");

        let mut x = DVector::from_row_slice(&[20.0, 15.0]);
        let u = DVector::from_row_slice(&[5.0, 3.0]);

        for _ in 0..10 {
            let x_model = model.step(&x, &u);
            let x_manual = &a_d * &x + &b_d * &u;

            for i in 0..2 {
                assert!(
                    (x_model[i] - x_manual[i]).abs() == 0.0,
                    "from_discrete should exactly match A_d*x + B_d*u at index {i}: \
                     model={}, manual={}",
                    x_model[i],
                    x_manual[i]
                );
            }
            x = x_model;
        }
    }

    #[test]
    fn step_with_coupling_no_coupling_matches_step_into() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.02, 0.01, 0.005, -0.015]);
        let b_c = DMatrix::from_row_slice(2, 2, &[0.01, 0.005, 0.003, 0.007]);

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("model should build");

        let x = DVector::from_row_slice(&[20.0, 15.0]);
        let u = DVector::from_row_slice(&[30.0, 25.0]);

        let mut buf_step = DVector::zeros(2);
        model.step_into(&x, &u, &mut buf_step);

        let mut buf_coupled = DVector::zeros(2);
        model.step_with_identity_coupling_into(&x, &u, &mut buf_coupled, &[]);

        for i in 0..2 {
            assert!(
                (buf_step[i] - buf_coupled[i]).abs() < 1e-12,
                "step_into and step_with_identity_coupling_into differ at index {i}: \
                 step={}, coupled={}",
                buf_step[i],
                buf_coupled[i]
            );
        }
    }

    /// The zero-operand step and RHS helpers must be bitwise identical to the
    /// dense `build_coupled_rhs`/`step_into` path they replace, across
    /// negative entries, signed zeros (`+0.0` and `-0.0` operands), and
    /// non-finite operands. The model's `N*0`/`B*0` are the same `mul_to` the
    /// dense path computes, so reuse cannot shift a bit.
    #[test]
    fn zero_operand_helpers_match_dense_path_bit_for_bit() {
        // Mixed-sign entries plus an all-negative row, so `N*0` and `B*0`
        // carry both `+0.0` and `-0.0`.
        let a_d =
            DMatrix::from_row_slice(3, 3, &[0.9, -0.1, 0.0, 0.05, 0.8, -0.2, -0.1, -0.2, -0.3]);
        let b_d = DMatrix::from_row_slice(3, 2, &[0.1, -0.2, 0.0, 0.3, -0.4, -0.5]);
        let c = DMatrix::identity(3, 3);
        let d = DMatrix::zeros(3, 2);
        let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model builds");
        // The all-negative row's zero product is `-0.0`, not `+0.0`: the
        // helpers must carry that signed zero through unchanged.
        assert!(
            model.n_zero[2].to_bits() == (-0.0_f64).to_bits()
                && model.b_zero[2].to_bits() == (-0.0_f64).to_bits(),
            "all-negative rows must precompute a negative-zero product"
        );

        let couplings: Vec<(usize, f64, f64)> =
            vec![(0, 0.5, 1.0), (0, 0.3, -2.0), (2, -0.25, 0.0)];

        let x_zero = DVector::zeros(3);
        let u_zero = DVector::zeros(2);
        let x_cases: [DVector<f64>; 4] = [
            DVector::from_row_slice(&[20.0, -3.5, 0.0]),
            DVector::from_row_slice(&[-0.0, -0.0, -0.0]),
            DVector::from_row_slice(&[0.0, -0.0, 0.0]),
            DVector::from_row_slice(&[f64::NAN, 1.0, f64::INFINITY]),
        ];
        let u_cases: [DVector<f64>; 4] = [
            DVector::from_row_slice(&[5.0, -2.0]),
            DVector::from_row_slice(&[-0.0, -0.0]),
            DVector::from_row_slice(&[-0.0, 0.0]),
            DVector::from_row_slice(&[f64::NEG_INFINITY, f64::NAN]),
        ];

        let mut dense = DVector::zeros(3);
        let mut helper = DVector::zeros(3);
        let mut scratch = SolveScratch::new(3);

        for x in &x_cases {
            model.fill_n_x(x, &mut scratch);
            let n_x = scratch.n_x();

            model.build_coupled_rhs(&x_zero, &u_zero, &mut dense, &couplings);
            model.build_coupled_rhs_zero(&mut helper, &couplings);
            assert_vector_bits_equal(&helper, &dense, "build_coupled_rhs_zero");

            model.build_coupled_rhs(x, &u_zero, &mut dense, &couplings);
            model.build_coupled_rhs_from_nx_u_zero(x, n_x, &mut helper, &couplings);
            assert_vector_bits_equal(&helper, &dense, "build_coupled_rhs_from_nx_u_zero");

            model.step_into(x, &u_zero, &mut dense);
            model.step_from_nx_u_zero_into(n_x, &mut helper);
            assert_vector_bits_equal(&helper, &dense, "step_from_nx_u_zero_into");
        }

        for u in &u_cases {
            model.build_coupled_rhs(&x_zero, u, &mut dense, &couplings);
            model.build_coupled_rhs_u_only(u, &mut helper, &couplings);
            assert_vector_bits_equal(&helper, &dense, "build_coupled_rhs_u_only");

            model.step_into(&x_zero, u, &mut dense);
            model.step_u_only_into(u, &mut helper);
            assert_vector_bits_equal(&helper, &dense, "step_u_only_into");
        }

        // The fully-general step/RHS reuse, both operands non-zero.
        let x = &x_cases[0];
        let u = &u_cases[0];
        model.fill_n_x(x, &mut scratch);
        let n_x = scratch.n_x();
        model.build_coupled_rhs(x, u, &mut dense, &couplings);
        model.build_coupled_rhs_from_nx(x, n_x, u, &mut helper, &couplings);
        assert_vector_bits_equal(&helper, &dense, "build_coupled_rhs_from_nx");
        model.step_into(x, u, &mut dense);
        model.step_from_nx_into(n_x, u, &mut helper);
        assert_vector_bits_equal(&helper, &dense, "step_from_nx_into");
    }

    /// An empty input matrix's dense product scales the existing buffer by
    /// one, preserving a negative zero. Adding the cached empty `B*0` must
    /// not turn that into a positive zero.
    #[test]
    fn empty_input_helpers_preserve_dense_signed_zero() {
        let a_d = DMatrix::from_row_slice(1, 1, &[-1.0]);
        let b_d = DMatrix::<f64>::zeros(1, 0);
        let c = DMatrix::identity(1, 1);
        let d = DMatrix::<f64>::zeros(1, 0);
        let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model builds");
        let x = DVector::from_row_slice(&[0.0]);
        let x_zero = DVector::zeros(1);
        let u = DVector::<f64>::zeros(0);
        let couplings = [];
        let mut scratch = SolveScratch::new(1);
        model.fill_n_x(&x, &mut scratch);
        let n_x = scratch.n_x();
        assert_eq!(n_x[0].to_bits(), (-0.0_f64).to_bits());

        let mut dense = DVector::zeros(1);
        let mut helper = DVector::zeros(1);

        model.step_into(&x, &u, &mut dense);
        model.step_from_nx_u_zero_into(n_x, &mut helper);
        assert_vector_bits_equal(&helper, &dense, "empty-input step_from_nx_u_zero_into");

        model.build_coupled_rhs(&x_zero, &u, &mut dense, &couplings);
        model.build_coupled_rhs_zero(&mut helper, &couplings);
        assert_vector_bits_equal(&helper, &dense, "empty-input build_coupled_rhs_zero");

        model.build_coupled_rhs(&x, &u, &mut dense, &couplings);
        model.build_coupled_rhs_from_nx_u_zero(&x, n_x, &mut helper, &couplings);
        assert_vector_bits_equal(
            &helper,
            &dense,
            "empty-input build_coupled_rhs_from_nx_u_zero",
        );
    }

    /// Adding a cached zero product reverses the dense kernel's per-column
    /// `product + buffer` operand order. Distinct NaN payloads make that order
    /// observable, so a non-finite `B` must retain the dense operation.
    #[test]
    fn zero_operand_product_preserves_dense_nan_payload_order() {
        let n_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let b_nan = f64::from_bits(0x7ff8_0000_0000_0002);
        let a_d = DMatrix::from_row_slice(1, 1, &[n_nan]);
        let b_d = DMatrix::from_row_slice(1, 1, &[b_nan]);
        let c = DMatrix::identity(1, 1);
        let d = DMatrix::zeros(1, 1);
        let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model builds");
        let x = DVector::from_row_slice(&[0.0]);
        let u = DVector::from_row_slice(&[0.0]);
        let couplings = [];
        let mut scratch = SolveScratch::new(1);
        model.fill_n_x(&x, &mut scratch);
        let n_x = scratch.n_x();

        let mut dense = DVector::zeros(1);
        let mut helper = DVector::zeros(1);
        model.build_coupled_rhs(&x, &u, &mut dense, &couplings);
        model.build_coupled_rhs_from_nx_u_zero(&x, n_x, &mut helper, &couplings);
        assert_vector_bits_equal(
            &helper,
            &dense,
            "NaN payload order in build_coupled_rhs_from_nx_u_zero",
        );

        model.step_into(&x, &u, &mut dense);
        model.step_from_nx_u_zero_into(n_x, &mut helper);
        assert_vector_bits_equal(
            &helper,
            &dense,
            "NaN payload order in step_from_nx_u_zero_into",
        );
    }

    /// A non-finite matrix entry makes the precomputed `N*0`/`B*0`
    /// non-finite. The zero-operand helpers must still match the dense path
    /// bit for bit, using the original dense operation where cached addition
    /// would change NaN payload propagation.
    #[test]
    fn zero_operand_helpers_match_dense_path_with_non_finite_matrix_entries() {
        let a_d = DMatrix::from_row_slice(2, 2, &[f64::INFINITY, 0.0, 0.0, 0.5]);
        let b_d = DMatrix::from_row_slice(2, 1, &[1.0, f64::NAN]);
        let c = DMatrix::identity(2, 2);
        let d = DMatrix::zeros(2, 1);
        let model = StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("model builds");

        let couplings: Vec<(usize, f64, f64)> = vec![(0, 0.5, 1.0)];
        let x_zero = DVector::zeros(2);
        let u_zero = DVector::zeros(1);
        let u = DVector::from_row_slice(&[3.0]);
        let x = DVector::from_row_slice(&[20.0, -1.0]);
        let mut scratch = SolveScratch::new(2);
        model.fill_n_x(&x, &mut scratch);
        let n_x = scratch.n_x();

        let mut dense = DVector::zeros(2);
        let mut helper = DVector::zeros(2);

        model.build_coupled_rhs(&x_zero, &u_zero, &mut dense, &couplings);
        model.build_coupled_rhs_zero(&mut helper, &couplings);
        assert_vector_bits_equal(&helper, &dense, "non-finite build_coupled_rhs_zero");

        model.build_coupled_rhs(&x_zero, &u, &mut dense, &couplings);
        model.build_coupled_rhs_u_only(&u, &mut helper, &couplings);
        assert_vector_bits_equal(&helper, &dense, "non-finite build_coupled_rhs_u_only");

        model.step_into(&x_zero, &u, &mut dense);
        model.step_u_only_into(&u, &mut helper);
        assert_vector_bits_equal(&helper, &dense, "non-finite step_u_only_into");

        model.build_coupled_rhs(&x, &u_zero, &mut dense, &couplings);
        model.build_coupled_rhs_from_nx_u_zero(&x, n_x, &mut helper, &couplings);
        assert_vector_bits_equal(&helper, &dense, "non-finite from_nx_u_zero");
    }

    #[test]
    fn step_with_coupling_large_diagonal_damps_state() {
        // Multi-step test: large coupling should damp state faster than uncoupled.
        // We run enough steps for CN oscillations to settle and compare final magnitudes.
        let a_c = DMatrix::from_row_slice(1, 1, &[-0.001]);
        let b_c = DMatrix::from_row_slice(1, 1, &[0.001]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let dt = 60.0;
        let model =
            StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).expect("model should build");

        let x0 = DVector::from_row_slice(&[20.0]);
        let u = DVector::from_row_slice(&[0.0]);

        // Uncoupled: run 10 steps
        let mut x_uncoupled = x0.clone();
        let mut buf = DVector::zeros(1);
        for _ in 0..10 {
            model.step_into(&x_uncoupled, &u, &mut buf);
            x_uncoupled.copy_from(&buf);
        }

        // Coupled: run 10 steps with large diagonal
        let mut x_coupled = x0;
        let large_d = 5.0;
        for _ in 0..10 {
            model.step_with_identity_coupling_into(&x_coupled, &u, &mut buf, &[(0, large_d, 0.0)]);
            x_coupled.copy_from(&buf);
        }

        assert!(
            x_coupled[0].abs() < x_uncoupled[0].abs(),
            "after 10 steps, coupled state {} should be closer to zero than uncoupled {}",
            x_coupled[0],
            x_uncoupled[0]
        );
    }

    /// `from_discrete` computes a Gershgorin bound on the caller-supplied `A_d`
    /// and stores it in `max_discrete_eigenvalue_magnitude`. For a clearly
    /// unstable diagonal matrix, the bound must equal the max absolute diagonal
    /// entry and exceed 1.0.
    #[test]
    fn from_discrete_gershgorin_bound_stored_for_all_paths() {
        let a_d = DMatrix::from_row_slice(2, 2, &[1.5, 0.0, 0.0, 0.3]);
        let b_d = DMatrix::from_row_slice(2, 1, &[0.0, 0.0]);
        let c = DMatrix::identity(2, 2);
        let d = DMatrix::zeros(2, 1);

        let model = StateSpaceModel::from_discrete(a_d, b_d, c, d)
            .expect("from_discrete should accept any well-formed matrices");

        let bound = model.max_discrete_eigenvalue_magnitude();
        assert!(
            bound >= 1.0,
            "Gershgorin bound for unstable matrix should exceed 1.0: got {bound}"
        );
        // For a diagonal matrix, Gershgorin radii are zero, so the bound
        // equals the max absolute diagonal entry = 1.5.
        assert!(
            (bound - 1.5).abs() < 1e-14,
            "Gershgorin bound for diagonal [[1.5, 0], [0, 0.3]] should be 1.5: got {bound}"
        );
    }

    /// `from_continuous` calls `reciprocal_condition_estimate_1_norm` inside
    /// `discretize_auto` and emits `tracing::warn!` when `rcond < RCOND_THRESHOLD`,
    /// then falls back to Van Loan discretization. This test verifies the ill-conditioned
    /// path succeeds rather than panics; the warning cannot be asserted without a
    /// tracing subscriber but the behavioral contract (success via fallback) is tested.
    #[test]
    fn from_continuous_ill_conditioned_a_c_succeeds_without_panic() {
        // A_c = diag(-1e-13, -1.0): 1-norm rcond = 1e-13, well below RCOND_THRESHOLD (1e-12).
        // discretize_auto emits tracing::warn! and falls back to van_loan_discretize.
        let a_c = DMatrix::from_row_slice(2, 2, &[-1.0e-13_f64, 0.0, 0.0, -1.0]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0e-13, 1.0]);

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };

        // Must not panic; van_loan fallback handles ill-conditioned A_c.
        let result = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping);
        assert!(
            result.is_ok(),
            "from_continuous should succeed for ill-conditioned A_c via van_loan fallback"
        );
    }

    /// `discretize_auto` reuses the factorization it computed for the
    /// reciprocal-condition estimate to solve `B_d`. For every well-conditioned
    /// `A_c` that must stay bit-for-bit identical to a direct `discretize_zoh`,
    /// across matrix shapes, coupling structure, and timesteps.
    #[test]
    fn discretize_auto_matches_zoh_bit_for_bit_when_well_conditioned() {
        let cases: [(&str, DMatrix<f64>, DMatrix<f64>); 4] = [
            (
                "scalar",
                DMatrix::from_row_slice(1, 1, &[-0.01]),
                DMatrix::from_row_slice(1, 2, &[0.01, 0.005]),
            ),
            (
                "wide conductance spread",
                DMatrix::from_row_slice(
                    3,
                    3,
                    &[-1.0e-2, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, -100.0],
                ),
                DMatrix::from_row_slice(3, 1, &[1.0e-2, 1.0, 100.0]),
            ),
            (
                "coupled",
                DMatrix::from_row_slice(2, 2, &[-0.9, 0.3, 0.4, -0.5]),
                DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.25]),
            ),
            (
                "star-mesh shaped",
                DMatrix::from_row_slice(
                    4,
                    4,
                    &[
                        -0.5, 0.1, 0.1, 0.1, 0.1, -0.7, 0.0, 0.0, 0.1, 0.0, -0.6, 0.0, 0.1, 0.0,
                        0.0, -0.8,
                    ],
                ),
                DMatrix::from_row_slice(4, 1, &[0.0, 0.2, 0.2, 0.2]),
            ),
        ];

        for (label, a_c, b_c) in &cases {
            for dt in [0.0_f64, 1.0, 60.0, 900.0] {
                let (a_auto, b_auto) = discretize_auto(a_c, b_c, dt).expect("discretize_auto");
                let (a_zoh, b_zoh) = discretize_zoh(a_c, b_c, dt).expect("discretize_zoh");
                assert_matrix_bits_equal(&a_auto, &a_zoh, &format!("{label} dt={dt} A_d"));
                assert_matrix_bits_equal(&b_auto, &b_zoh, &format!("{label} dt={dt} B_d"));
            }
        }
    }

    /// Singular and severely ill-conditioned `A_c` keep the unchanged Van Loan
    /// fallback: `discretize_auto` returns exactly what `van_loan_discretize`
    /// returns, never a ZOH solve through the condition-estimate factorization.
    #[test]
    fn discretize_auto_matches_van_loan_for_singular_and_ill_conditioned_matrices() {
        let singular_a = DMatrix::from_row_slice(2, 2, &[0.0, 0.0, 0.0, -1.0]);
        let singular_b = DMatrix::from_row_slice(2, 1, &[1.0, 2.0]);
        // diag(-1e-13, -1.0): 1-norm rcond = 1e-13, below RCOND_THRESHOLD.
        let ill_a = DMatrix::from_row_slice(2, 2, &[-1.0e-13_f64, 0.0, 0.0, -1.0]);
        let ill_b = DMatrix::from_row_slice(2, 1, &[1.0e-13, 1.0]);

        for (label, a_c, b_c) in [
            ("singular", &singular_a, &singular_b),
            ("ill-conditioned", &ill_a, &ill_b),
        ] {
            let (a_auto, b_auto) = discretize_auto(a_c, b_c, 60.0).expect("discretize_auto");
            let (a_van, b_van) = van_loan_discretize(a_c, b_c, 60.0).expect("van_loan");
            assert_matrix_bits_equal(&a_auto, &a_van, &format!("{label} A_d"));
            assert_matrix_bits_equal(&b_auto, &b_van, &format!("{label} B_d"));
        }
    }

    /// Validation order and error variants are unchanged: dimension mismatches
    /// are reported before the timestep checks, and a negative or non-finite
    /// timestep is rejected on both well-conditioned direct and automatic paths.
    #[test]
    fn discretize_auto_preserves_zoh_validation_errors() {
        let square = DMatrix::from_row_slice(2, 2, &[-1.0, 0.0, 0.0, -2.0]);
        let non_square = DMatrix::from_row_slice(2, 3, &[-1.0, 0.0, 0.0, 0.0, -2.0, 0.0]);
        let b_ok = DMatrix::from_row_slice(2, 1, &[1.0, 1.0]);
        let b_bad = DMatrix::from_row_slice(3, 1, &[1.0, 1.0, 1.0]);

        assert!(matches!(
            discretize_zoh(&non_square, &b_ok, 1.0),
            Err(StateSpaceError::DimensionMismatch(_))
        ));
        assert!(matches!(
            discretize_zoh(&square, &b_bad, 1.0),
            Err(StateSpaceError::DimensionMismatch(_))
        ));
        assert!(matches!(
            discretize_auto(&square, &b_bad, 1.0),
            Err(StateSpaceError::DimensionMismatch(_))
        ));

        // The automatic path rejects a non-square A_c cleanly rather than
        // panicking inside the condition-estimate solve.
        assert!(matches!(
            discretize_auto(&non_square, &b_ok, 1.0),
            Err(StateSpaceError::DimensionMismatch(_))
        ));

        for dt in [-1.0_f64, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for (a_c, b_c) in [(&non_square, &b_ok), (&square, &b_bad)] {
                assert!(
                    matches!(
                        discretize_zoh(a_c, b_c, dt),
                        Err(StateSpaceError::DimensionMismatch(_))
                    ),
                    "discretize_zoh must report dimensions before dt={dt}"
                );
                assert!(
                    matches!(
                        discretize_auto(a_c, b_c, dt),
                        Err(StateSpaceError::DimensionMismatch(_))
                    ),
                    "discretize_auto must report dimensions before dt={dt}"
                );
            }
            assert!(
                matches!(
                    discretize_zoh(&square, &b_ok, dt),
                    Err(StateSpaceError::InvalidTimestep(_))
                ),
                "discretize_zoh dt={dt}"
            );
            assert!(
                matches!(
                    discretize_auto(&square, &b_ok, dt),
                    Err(StateSpaceError::InvalidTimestep(_))
                ),
                "discretize_auto dt={dt}"
            );
        }
    }

    #[test]
    fn solve_coupled_matches_step_coupled() {
        let a_c = DMatrix::from_row_slice(1, 1, &[-0.01]);
        let b_c = DMatrix::from_row_slice(1, 2, &[0.01, 0.005]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let dt = 60.0;
        let model =
            StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping).expect("model should build");

        let x = DVector::from_row_slice(&[20.0]);
        let u = DVector::from_row_slice(&[30.0, 0.0]);
        let y_target = 22.0;
        let d_diag = 0.5;
        let forcing = 1.0;

        let couplings = [(0_usize, d_diag, forcing)];

        // LU oracle: factor (I + D) locally and solve the coupled scalar
        // problem with it.
        let solved_u = reference_coupled_scalar_solve(&model, &x, &u, y_target, 0, 1, &couplings);

        // The closed-form coupled solve must match the oracle.
        let mut scratch = SolveScratch::new(model.state_dim());
        let solved_identity = model
            .solve_for_scalar_input_identity_coupled(
                &x,
                &u,
                ScalarSolveTarget {
                    y_target,
                    output_index: 0,
                    input_index: 1,
                },
                &couplings,
                &mut scratch,
            )
            .expect("coupled solve should succeed");
        assert!(
            (solved_identity - solved_u).abs() <= 1.0e-10,
            "identity solve {solved_identity} should match the LU oracle {solved_u}"
        );

        // Step with the solved input and verify output matches target
        let mut u_solved = u.clone();
        u_solved[1] = solved_u;
        let mut buf = DVector::zeros(1);
        model.step_with_identity_coupling_into(&x, &u_solved, &mut buf, &couplings);
        let y_actual = model.output(&buf, &u_solved)[0];

        assert!(
            (y_actual - y_target).abs() < 1.0e-9,
            "output {y_actual} should match target {y_target}",
        );
    }

    /// Gershgorin continuous stability check fails for a non-singular A_c whose
    /// eigenvalues are in fact all strictly negative. The tiered fallback must
    /// invoke `eigenvalue_check`, confirm stability, and allow construction
    /// rather than rejecting the model.
    ///
    /// The test uses an upper-triangular A_c where row 0 fails the Gershgorin
    /// disc test (`a_00 + |a_01| = -0.9 + 1.0 = 0.1 > 0`) but the eigenvalues
    /// (-0.9, -0.5) are all negative real.
    #[test]
    fn from_continuous_gershgorin_false_positive_accepted_by_eigenvalue_fallback() {
        // A_c: row 0 has strong positive off-diagonal coupling relative to its
        // damping, causing the Gershgorin disc to cross the imaginary axis.
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.9, 1.0, 0.0, -0.5]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 1.0]);

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };

        // Verify preconditions outside the constructor.
        assert!(
            !gershgorin_continuous_stable(&a_c),
            "precondition: Gershgorin continuous must flag instability"
        );
        assert!(
            !is_singular(&a_c),
            "precondition: A_c must be non-singular so the singular exemption does not apply"
        );

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 1.0, &mapping)
            .expect("from_continuous should accept the model via eigenvalue fallback");

        // The event is the model's own record, read per model: no
        // process-global counter stands between construction and the
        // diagnostic.
        assert!(
            model.gershgorin_false_positive(),
            "the eigenvalue fallback's acceptance must be recorded on the model"
        );

        // The constructed model must work: one step should produce finite output.
        let x = DVector::from_row_slice(&[20.0, 15.0]);
        let u = DVector::from_row_slice(&[5.0]);
        let x_next = model.step(&x, &u);
        assert!(
            x_next[0].is_finite() && x_next[1].is_finite(),
            "step output must be finite"
        );
    }

    /// The eigenvalue fallback must not weaken the rejection path:
    /// when a non-singular A_c has a genuinely unstable eigenvalue
    /// (positive real part), the fallback must still reject with
    /// `Err(UnstableSystem)`.
    #[test]
    fn from_continuous_genuinely_unstable_rejected_by_eigenvalue_fallback() {
        // A_c with eigenvalue +0.5 (unstable) and -0.9 (stable).
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.9, 1.0, 0.0, 0.5]);
        let b_c = DMatrix::from_row_slice(2, 1, &[1.0, 1.0]);

        let mapping = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };

        // Verify preconditions: Gershgorin continuous fails (both rows).
        assert!(
            !gershgorin_continuous_stable(&a_c),
            "precondition: Gershgorin continuous must flag instability"
        );
        assert!(!is_singular(&a_c), "precondition: A_c must be non-singular");

        let result = StateSpaceModel::from_continuous(&a_c, &b_c, 1.0, &mapping);
        assert!(
            matches!(result, Err(StateSpaceError::UnstableSystem(_))),
            "genuinely unstable system must be rejected with UnstableSystem"
        );
    }

    // ── Identity-coupled solver tests ───────────────────────────────────────

    /// The identity-coupled step path (closed-form diagonal scaling) produces
    /// numerically identical results to a locally factored `(I + D)` LU
    /// oracle. Tests a range of state dimensions, coupling counts, and diagonal
    /// magnitudes to cover the full production parameter space.
    #[test]
    fn identity_coupled_step_matches_lu_step() {
        for n in [1, 2, 5, 10, 50] {
            for k in [0, 1, 2, 3] {
                let k = k.min(n);
                // Build a stable n×n A_c with random-ish but deterministic entries.
                let mut a_c = DMatrix::<f64>::zeros(n, n);
                for i in 0..n {
                    a_c[(i, i)] = -(0.01 + 0.001 * i as f64);
                }
                let mut c_star = DMatrix::<f64>::zeros(n, n);
                for i in 1..n {
                    c_star[(i, i - 1)] = 0.002;
                }
                c_star[(0, n - 1)] = 0.001;
                let a_c = a_c + c_star;

                let mut b_c = DMatrix::<f64>::zeros(n, n);
                for i in 0..n {
                    b_c[(i, i)] = a_c[(i, i)].abs();
                }

                let mapping = OutputMapping {
                    output_count: n,
                    node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
                    input_to_output: vec![],
                };

                let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
                    .expect("model should build");

                let x = DVector::from_fn(n, |i, _| 20.0 + i as f64);
                let u = DVector::from_fn(n, |i, _| 5.0 + 0.5 * i as f64);

                // Couplings on the first k rows with varying diagonal strengths.
                let couplings: Vec<(usize, f64, f64)> = (0..k)
                    .map(|i| (i, 0.1 + 0.3 * i as f64, 1.0 + 0.5 * i as f64))
                    .collect();

                // Identity path
                let mut buf_id = DVector::zeros(n);
                model.step_with_identity_coupling_into(&x, &u, &mut buf_id, &couplings);

                // LU oracle: solve the coupled RHS with a locally factored (I + D).
                let lu = factor_identity_plus_couplings(n, &couplings);
                let mut buf_lu = DVector::zeros(n);
                model.build_coupled_rhs(&x, &u, &mut buf_lu, &couplings);
                lu.solve_mut(&mut buf_lu);

                for i in 0..n {
                    let delta = (buf_id[i] - buf_lu[i]).abs();
                    assert!(
                        delta <= 1e-10,
                        "n={n} k={k} row {i}: identity={} lu={} delta={delta:e}",
                        buf_id[i],
                        buf_lu[i]
                    );
                }
            }
        }
    }

    /// Multiple coupling entries on the *same* state index must be aggregated
    /// (`rhs / (1 + Σ d_j)`) rather than sequentially divided
    /// (`rhs / Π(1 + d_j)`). This regression test places two couplings on
    /// state 0 and verifies the identity path matches the LU oracle and the
    /// closed-form aggregated value, not the buggy product form.
    #[test]
    fn identity_coupled_step_aggregates_multiple_couplings_same_state() {
        let n = 3;
        let mut a_c = DMatrix::<f64>::zeros(n, n);
        for i in 0..n {
            a_c[(i, i)] = -(0.02 + 0.001 * i as f64);
        }
        for i in 1..n {
            a_c[(i, i - 1)] = 0.001;
        }

        let mut b_c = DMatrix::<f64>::zeros(n, n);
        for i in 0..n {
            b_c[(i, i)] = a_c[(i, i)].abs();
        }

        let mapping = OutputMapping {
            output_count: n,
            node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("model should build");

        let x = DVector::from_fn(n, |i, _| 20.0 + i as f64);
        let u = DVector::from_fn(n, |i, _| 5.0 + 0.5 * i as f64);

        // Two couplings on state 0 (d=0.5 and d=0.3), one on state 1 (d=0.2).
        let couplings: Vec<(usize, f64, f64)> = vec![(0, 0.5, 1.0), (0, 0.3, 2.0), (1, 0.2, 0.5)];

        // Identity path
        let mut buf_id = DVector::zeros(n);
        model.step_with_identity_coupling_into(&x, &u, &mut buf_id, &couplings);

        // LU oracle (ground truth: solves (I + D)·x_next = rhs with D aggregated)
        let lu = factor_identity_plus_couplings(n, &couplings);
        let mut buf_lu = DVector::zeros(n);
        model.build_coupled_rhs(&x, &u, &mut buf_lu, &couplings);
        lu.solve_mut(&mut buf_lu);

        for i in 0..n {
            let delta = (buf_id[i] - buf_lu[i]).abs();
            assert!(
                delta <= 1e-10,
                "row {i}: identity={} lu={} delta={delta:e}",
                buf_id[i],
                buf_lu[i]
            );
        }

        // Explicit closed-form check on state 0: the aggregated divisor must
        // be (1 + 0.5 + 0.3) = 1.8, NOT the sequential product (1.5 * 1.3) = 1.95.
        // Rebuild the raw RHS (before damping) the same way build_coupled_rhs does:
        //   rhs = N*x + B_eff*u, then for each coupling subtract d*x[idx] and add f.
        let raw_rhs = model.n_mat() * &x + model.b_eff() * &u;
        let mut rhs0 = raw_rhs[0];
        for &(idx, d_diag, forcing) in &couplings {
            if idx == 0 {
                rhs0 -= d_diag * x[idx];
                rhs0 += forcing;
            }
        }
        let aggregated = rhs0 / (1.0 + 0.5 + 0.3);
        let sequential_product = rhs0 / ((1.0 + 0.5) * (1.0 + 0.3));

        assert!(
            (buf_id[0] - aggregated).abs() <= 1e-10,
            "state 0: identity={} should equal aggregated={} (divisor 1.8)",
            buf_id[0],
            aggregated
        );
        assert!(
            (buf_id[0] - sequential_product).abs() > 1e-6,
            "state 0: identity={} must NOT match the buggy sequential product={}",
            buf_id[0],
            sequential_product
        );
    }

    /// The identity-coupled scalar solve path produces numerically identical
    /// results to the LU-oracle reference that resolves `(I + D)` by
    /// factorization.
    #[test]
    fn identity_scalar_solve_matches_lu_scalar_solve() {
        for n in [1, 2, 5, 10, 20] {
            let n = n.max(3);

            let mut a_c = DMatrix::<f64>::zeros(n, n);
            for i in 0..n {
                a_c[(i, i)] = -(0.02 + 0.001 * i as f64);
            }
            for i in 1..n {
                a_c[(i, i - 1)] = 0.001;
            }

            let m = n;
            let mut b_c = DMatrix::<f64>::zeros(n, m);
            for i in 0..n {
                b_c[(i, i)] = a_c[(i, i)].abs();
            }

            let mapping = OutputMapping {
                output_count: n,
                node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
                input_to_output: vec![],
            };

            let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
                .expect("model should build");

            let x = DVector::from_fn(n, |i, _| 20.0 + i as f64);
            let u = DVector::from_fn(m, |i, _| 5.0 + (i as f64) * 0.5);

            let k = n.min(3);
            let couplings: Vec<(usize, f64, f64)> = (0..k)
                .map(|i| (i, 0.1 + 0.2 * i as f64, -0.5 + 0.5 * i as f64))
                .collect();

            // Test only (input_idx, output_idx) pairs where the path through
            // the system has non-zero effective gain. With diagonal B_eff and
            // identity C, the gain is non-zero when input_idx == output_idx
            // and the row is coupled.
            for &(row, _, _) in &couplings {
                let input_idx = row;
                let output_idx = row;
                if input_idx >= m || output_idx >= model.c().nrows() {
                    continue;
                }
                let y_target = 21.0 + output_idx as f64;

                let mut scratch = SolveScratch::new(model.state_dim());
                let solved_id = model
                    .solve_for_scalar_input_identity_coupled(
                        &x,
                        &u,
                        ScalarSolveTarget {
                            y_target,
                            output_index: output_idx,
                            input_index: input_idx,
                        },
                        &couplings,
                        &mut scratch,
                    )
                    .expect("identity scalar solve should succeed");

                let solved_lu = reference_coupled_scalar_solve(
                    &model, &x, &u, y_target, output_idx, input_idx, &couplings,
                );

                let delta = (solved_id - solved_lu).abs();
                assert!(
                    delta <= 1e-10,
                    "n={n} row={row}: id={solved_id:e} lu={solved_lu:e} delta={delta:e}"
                );
            }
        }
    }

    /// Scalar-solve counterpart of
    /// `identity_coupled_step_aggregates_multiple_couplings_same_state`:
    /// with duplicate coupling entries on the same state index, the identity
    /// scalar solve must aggregate damping (`(I + Σ d_j)⁻¹`) and match the LU
    /// oracle, not the buggy sequential-product form.
    #[test]
    fn identity_scalar_solve_aggregates_multiple_couplings_same_state() {
        let n = 3;
        let mut a_c = DMatrix::<f64>::zeros(n, n);
        for i in 0..n {
            a_c[(i, i)] = -(0.02 + 0.001 * i as f64);
        }
        for i in 1..n {
            a_c[(i, i - 1)] = 0.001;
        }

        let m = n;
        let mut b_c = DMatrix::<f64>::zeros(n, m);
        for i in 0..n {
            b_c[(i, i)] = a_c[(i, i)].abs();
        }

        let mapping = OutputMapping {
            output_count: n,
            node_to_output: (0..n).map(|i| (i, i, 1.0)).collect(),
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("model should build");

        let x = DVector::from_fn(n, |i, _| 20.0 + i as f64);
        let u = DVector::from_fn(m, |i, _| 5.0 + (i as f64) * 0.5);

        // Two couplings on state 0 (d=0.4 and d=0.2), one on state 1 (d=0.3).
        let couplings: Vec<(usize, f64, f64)> = vec![(0, 0.4, 1.0), (0, 0.2, 0.5), (1, 0.3, -0.5)];

        // With diagonal B_eff and identity C, gain is non-zero when
        // input_idx == output_idx and the row is coupled. State 0 carries two
        // couplings, so it is the discriminating case for aggregation.
        for &(row, _, _) in &couplings {
            let input_idx = row;
            let output_idx = row;
            if input_idx >= m || output_idx >= model.c().nrows() {
                continue;
            }
            let y_target = 21.0 + output_idx as f64;

            let mut scratch = SolveScratch::new(model.state_dim());
            let solved_id = model
                .solve_for_scalar_input_identity_coupled(
                    &x,
                    &u,
                    ScalarSolveTarget {
                        y_target,
                        output_index: output_idx,
                        input_index: input_idx,
                    },
                    &couplings,
                    &mut scratch,
                )
                .expect("identity scalar solve should succeed");

            let solved_lu = reference_coupled_scalar_solve(
                &model, &x, &u, y_target, output_idx, input_idx, &couplings,
            );

            let delta = (solved_id - solved_lu).abs();
            assert!(
                delta <= 1e-10,
                "row={row}: id={solved_id:e} lu={solved_lu:e} delta={delta:e}"
            );
        }
    }

    /// Round-trip: identity step + identity scalar solve must agree.
    /// Solve for an input value that produces a target, then step with
    /// that input and verify the output hits the target.
    #[test]
    fn identity_coupled_solve_round_trips_through_step() {
        let a_c = DMatrix::from_row_slice(
            3,
            3,
            &[-0.03, 0.005, 0.0, 0.005, -0.02, 0.002, 0.0, 0.002, -0.01],
        );
        let b_c = DMatrix::from_row_slice(
            3,
            4,
            &[
                0.03, 0.0, 0.01, 0.0, 0.0, 0.02, 0.005, 0.0, 0.0, 0.0, 0.01, 0.005,
            ],
        );

        let mapping = OutputMapping {
            output_count: 3,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0), (2, 2, 1.0)],
            input_to_output: vec![(0, 2, 0.1), (2, 3, 0.05)],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &mapping)
            .expect("model should build");

        let x = DVector::from_row_slice(&[21.0, 20.5, 19.0]);
        let u = DVector::from_row_slice(&[5.0, 3.0, 0.0, 0.0]);
        let couplings = vec![(0_usize, 0.5, 2.0), (1_usize, 0.3, 1.5)];

        // Solve for input 2 to hit y_target at output 0
        let y_target = 22.0;
        let mut scratch = SolveScratch::new(model.state_dim());
        let solved_u2 = model
            .solve_for_scalar_input_identity_coupled(
                &x,
                &u,
                ScalarSolveTarget {
                    y_target,
                    output_index: 0,
                    input_index: 2,
                },
                &couplings,
                &mut scratch,
            )
            .expect("solve should succeed");

        let mut u_solved = u.clone();
        u_solved[2] = solved_u2;

        let mut buf = DVector::zeros(3);
        model.step_with_identity_coupling_into(&x, &u_solved, &mut buf, &couplings);
        let y_actual = model.output(&buf, &u_solved)[0];

        assert!(
            (y_actual - y_target).abs() < 1e-9,
            "round-trip failed: y_actual={y_actual} y_target={y_target}"
        );
    }

    // ── Output classification and the one-hot fast path ────────────────────

    /// Builds a `from_discrete` model from explicit `C`/`D`, with a stable,
    /// zero `B_eff` so the output path is the only thing under test.
    fn discrete_output_model(c: DMatrix<f64>, d: DMatrix<f64>) -> StateSpaceModel {
        let n = c.ncols();
        let m = d.ncols();
        let a_d = DMatrix::<f64>::identity(n, n) * 0.5;
        let b_d = DMatrix::<f64>::zeros(n, m);
        StateSpaceModel::from_discrete(a_d, b_d, c, d).expect("output model builds")
    }

    /// Dense `C·x + D·u` computed exactly as the `General` path does: the two
    /// `mul_to` products and the elementwise sum, into fresh buffers.
    fn dense_output_reference(
        model: &StateSpaceModel,
        x: &DVector<f64>,
        u: &DVector<f64>,
    ) -> (DVector<f64>, DVector<f64>) {
        let mut y = DVector::zeros(model.output_dim());
        let mut du = DVector::zeros(model.output_dim());
        model.c().mul_to(x, &mut y);
        model.d().mul_to(u, &mut du);
        for i in 0..y.len() {
            y[i] += du[i];
        }
        (y, du)
    }

    /// `output_into` must reproduce the dense `General` output bit for bit,
    /// for `y` and the `du_scratch` half alike.
    fn assert_output_matches_dense(model: &StateSpaceModel, x: &DVector<f64>, u: &DVector<f64>) {
        let (y_ref, du_ref) = dense_output_reference(model, x, u);
        let mut y = DVector::zeros(model.output_dim());
        let mut du = DVector::zeros(model.output_dim());
        model.output_into(x, u, &mut y, &mut du);
        for i in 0..y.len() {
            assert_eq!(
                y[i].to_bits(),
                y_ref[i].to_bits(),
                "y[{i}] bits differ: output_into={} dense={} (x={x:?}, u={u:?})",
                y[i],
                y_ref[i]
            );
        }
        for i in 0..du.len() {
            assert_eq!(
                du[i].to_bits(),
                du_ref[i].to_bits(),
                "du[{i}] bits differ: output_into={} dense={} (x={x:?}, u={u:?})",
                du[i],
                du_ref[i]
            );
        }
    }

    /// A row with exactly one `1.0` and the rest `+0.0`, with zero `D`, is
    /// classified once at construction with each row's selected state index.
    #[test]
    fn one_hot_zero_d_classified_from_discrete() {
        let c = DMatrix::from_row_slice(3, 3, &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0]);
        let d = DMatrix::<f64>::zeros(3, 1);
        let model = discrete_output_model(c, d);
        match &model.output_mode {
            OutputMode::DirectOneHotZeroD(indices) => assert_eq!(indices, &vec![0, 2, 1]),
            OutputMode::General => panic!("a 1-hot C with zero D must be DirectOneHotZeroD"),
        }
    }

    /// The one-hot fast path is bitwise identical to the dense `General` path
    /// across ordinary finite values, both signed zeros, all-negative inputs,
    /// and `NaN`/`±Inf` (which must fall back to the dense products).
    #[test]
    fn one_hot_fast_path_matches_dense_across_signed_zero_and_non_finite() {
        let c = DMatrix::from_row_slice(3, 3, &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0]);
        let d = DMatrix::<f64>::zeros(3, 1);
        let model = discrete_output_model(c, d);
        assert!(matches!(
            model.output_mode,
            OutputMode::DirectOneHotZeroD(_)
        ));

        let cases: Vec<(DVector<f64>, DVector<f64>)> = vec![
            // ordinary finite values
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0]),
                DVector::from_row_slice(&[0.5]),
            ),
            // all +0.0
            (
                DVector::from_row_slice(&[0.0, 0.0, 0.0]),
                DVector::from_row_slice(&[0.0]),
            ),
            // all -0.0
            (
                DVector::from_row_slice(&[-0.0, -0.0, -0.0]),
                DVector::from_row_slice(&[-0.0]),
            ),
            // all strictly negative
            (
                DVector::from_row_slice(&[-1.0, -2.0, -3.0]),
                DVector::from_row_slice(&[-0.5]),
            ),
            // selected state -0.0 with a non-negative sibling
            (
                DVector::from_row_slice(&[-0.0, 1.0, -2.0]),
                DVector::from_row_slice(&[1.0]),
            ),
            // selected state -0.0, all-negative x and all-negative u
            (
                DVector::from_row_slice(&[-0.0, -1.0, -2.0]),
                DVector::from_row_slice(&[-1.0]),
            ),
            // selected state -0.0, all-negative x but positive u
            (
                DVector::from_row_slice(&[-0.0, -1.0, -2.0]),
                DVector::from_row_slice(&[1.0]),
            ),
            // selected state +0.0 with negative siblings
            (
                DVector::from_row_slice(&[0.0, -1.0, -2.0]),
                DVector::from_row_slice(&[-1.0]),
            ),
            // signed-zero u only
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0]),
                DVector::from_row_slice(&[-0.0]),
            ),
            // NaN in x and in u
            (
                DVector::from_row_slice(&[f64::NAN, 1.0, 2.0]),
                DVector::from_row_slice(&[1.0]),
            ),
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0]),
                DVector::from_row_slice(&[f64::NAN]),
            ),
            // +Inf / -Inf in x and in u
            (
                DVector::from_row_slice(&[f64::INFINITY, 1.0, 2.0]),
                DVector::from_row_slice(&[1.0]),
            ),
            (
                DVector::from_row_slice(&[1.0, f64::NEG_INFINITY, 2.0]),
                DVector::from_row_slice(&[-1.0]),
            ),
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0]),
                DVector::from_row_slice(&[f64::INFINITY]),
            ),
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0]),
                DVector::from_row_slice(&[f64::NEG_INFINITY]),
            ),
        ];

        for (x, u) in &cases {
            assert_output_matches_dense(&model, x, u);
        }
    }

    /// The production single-zone shape: one output row selecting the last
    /// state, zero `D`, differential-tested so the dense oracle is confirmed
    /// for a single-row `C` as well as the multi-row case.
    #[test]
    fn one_hot_fast_path_matches_dense_single_output() {
        let c = DMatrix::from_row_slice(1, 4, &[0.0, 0.0, 0.0, 1.0]);
        let d = DMatrix::<f64>::zeros(1, 2);
        let model = discrete_output_model(c, d);
        assert!(matches!(
            model.output_mode,
            OutputMode::DirectOneHotZeroD(_)
        ));

        let cases: Vec<(DVector<f64>, DVector<f64>)> = vec![
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0, 4.0]),
                DVector::from_row_slice(&[0.5, -0.5]),
            ),
            // selected state -0.0, all-negative x and all-negative u
            (
                DVector::from_row_slice(&[-0.0, -1.0, -2.0, -0.0]),
                DVector::from_row_slice(&[-1.0, -2.0]),
            ),
            // selected state -0.0 with a non-negative sibling and positive u
            (
                DVector::from_row_slice(&[1.0, 2.0, 3.0, -0.0]),
                DVector::from_row_slice(&[1.0, 1.0]),
            ),
        ];
        for (x, u) in &cases {
            assert_output_matches_dense(&model, x, u);
        }
    }

    /// A model with no inputs still has `D·u = +0.0`, which the fast path must
    /// match on both signed-zero `x` vectors.
    #[test]
    fn one_hot_fast_path_matches_dense_without_inputs() {
        let c = DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]);
        let d = DMatrix::<f64>::zeros(2, 0);
        let model = discrete_output_model(c, d);
        let u = DVector::<f64>::zeros(0);
        for x in [
            DVector::from_row_slice(&[1.0, -2.0]),
            DVector::from_row_slice(&[-0.0, -0.0]),
        ] {
            assert_output_matches_dense(&model, &x, &u);
        }
    }

    /// Every `C`/`D` that is not exactly one-hot-zero-`D` classifies `General`
    /// and still reproduces the dense output: two `1.0`s in a row, a non-`1.0`
    /// coefficient, a `-0.0` entry in `C` or `D`, a nonzero `D`, and a row with
    /// no `1.0` at all.
    #[test]
    fn non_one_hot_or_nonzero_d_is_general_and_matches_dense() {
        let cases: Vec<(DMatrix<f64>, DMatrix<f64>)> = vec![
            (
                DMatrix::from_row_slice(1, 2, &[1.0, 1.0]),
                DMatrix::zeros(1, 1),
            ),
            (
                DMatrix::from_row_slice(1, 2, &[0.5, 0.0]),
                DMatrix::zeros(1, 1),
            ),
            (
                DMatrix::from_row_slice(1, 2, &[1.0, -0.0]),
                DMatrix::zeros(1, 1),
            ),
            (
                DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
                DMatrix::from_row_slice(1, 1, &[0.25]),
            ),
            (
                DMatrix::from_row_slice(1, 2, &[1.0, 0.0]),
                DMatrix::from_row_slice(1, 1, &[-0.0]),
            ),
            (
                DMatrix::from_row_slice(1, 2, &[0.0, 0.0]),
                DMatrix::zeros(1, 1),
            ),
        ];

        for (c, d) in cases {
            let model = discrete_output_model(c, d);
            assert!(
                matches!(model.output_mode, OutputMode::General),
                "C={:?} D={:?} must classify General",
                model.c(),
                model.d()
            );
            let x = DVector::from_row_slice(&[1.5, -2.5]);
            let u = DVector::from_row_slice(&[3.0]);
            assert_output_matches_dense(&model, &x, &u);
        }
    }

    /// Both construction paths classify once: a one-hot mapping is
    /// `DirectOneHotZeroD`, a row summing two nodes is `General`.
    #[test]
    fn from_continuous_classifies_one_hot_and_general() {
        let a_c = DMatrix::from_row_slice(2, 2, &[-0.01, 0.0, 0.0, -0.02]);
        let b_c = DMatrix::from_row_slice(2, 1, &[0.01, 0.02]);

        let one_hot = OutputMapping {
            output_count: 2,
            node_to_output: vec![(0, 0, 1.0), (1, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &one_hot)
            .expect("one-hot model builds");
        assert!(matches!(
            model.output_mode,
            OutputMode::DirectOneHotZeroD(_)
        ));

        let weighted = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0), (0, 1, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, 60.0, &weighted)
            .expect("weighted model builds");
        assert!(matches!(model.output_mode, OutputMode::General));
    }

    fn column_coupling_test_model() -> StateSpaceModel {
        let a_d = DMatrix::from_row_slice(
            4,
            4,
            &[
                0.80, 0.05, 0.0, 0.0, 0.04, 0.75, 0.06, 0.0, 0.0, 0.03, 0.85, 0.04, 0.0, 0.0, 0.02,
                0.78,
            ],
        );
        let b_d = DMatrix::from_row_slice(
            4,
            4,
            &[
                0.10, 0.02, 0.0, 0.0, 0.03, 0.12, 0.01, 0.0, 0.0, 0.02, 0.09, 0.02, 0.0, 0.0, 0.03,
                0.11,
            ],
        );
        StateSpaceModel::from_discrete(a_d, b_d, DMatrix::identity(4, 4), DMatrix::zeros(4, 4))
            .expect("column coupling test model builds")
    }

    fn test_column_couplings() -> [ColumnCoupling; 4] {
        [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 2.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.5,
                driving_temp_c: -5.0,
            },
            ColumnCoupling {
                state_idx: 2,
                input_col: 2,
                conductance_w_k: 0.75,
                driving_temp_c: 22.0,
            },
            ColumnCoupling {
                state_idx: 0,
                input_col: 3,
                conductance_w_k: 1.25,
                driving_temp_c: 5.0,
            },
        ]
    }

    fn dense_column_step(
        model: &StateSpaceModel,
        x: &DVector<f64>,
        u: &DVector<f64>,
        couplings: &[ColumnCoupling],
    ) -> (DVector<f64>, DVector<f64>, DVector<f64>, DVector<f64>) {
        let b_u = model.b_eff() * u;
        let x_raw = model.n_mat() * x + &b_u;
        let m = couplings.len();
        if m == 0 {
            return (b_u, x_raw.clone(), DVector::zeros(0), x_raw);
        }
        let mut matrix = DMatrix::<f64>::identity(m, m);
        for k in 0..m {
            for l in 0..m {
                matrix[(k, l)] += couplings[k].conductance_w_k
                    * model.b_eff()[(couplings[k].state_idx, couplings[l].input_col)];
            }
        }
        let mut rhs = DVector::zeros(m);
        for k in 0..m {
            rhs[k] = couplings[k].conductance_w_k
                * (couplings[k].driving_temp_c - x_raw[couplings[k].state_idx]);
        }
        let q = matrix.lu().solve(&rhs).expect("dense oracle solves");
        let mut x_next = x_raw.clone();
        for k in 0..m {
            let col = couplings[k].input_col;
            for row in 0..model.state_dim() {
                x_next[row] += q[k] * model.b_eff()[(row, col)];
            }
        }
        (b_u, x_raw, q, x_next)
    }

    fn dense_column_response(
        model: &StateSpaceModel,
        v: &DVector<f64>,
        couplings: &[ColumnCoupling],
    ) -> DVector<f64> {
        let m = couplings.len();
        if m == 0 {
            return v.clone();
        }
        let mut matrix = DMatrix::<f64>::identity(m, m);
        for k in 0..m {
            for l in 0..m {
                matrix[(k, l)] += couplings[k].conductance_w_k
                    * model.b_eff()[(couplings[k].state_idx, couplings[l].input_col)];
            }
        }
        let mut rhs = DVector::zeros(m);
        for k in 0..m {
            rhs[k] = -couplings[k].conductance_w_k * v[couplings[k].state_idx];
        }
        let dq = matrix.lu().solve(&rhs).expect("dense response solves");
        let mut out = v.clone();
        for k in 0..m {
            let col = couplings[k].input_col;
            for row in 0..model.state_dim() {
                out[row] += dq[k] * model.b_eff()[(row, col)];
            }
        }
        out
    }

    #[test]
    fn coalesce_column_couplings_merges_only_bitwise_identical_driving_temperatures() {
        let coupling = |state_idx, input_col, conductance_w_k, driving_temp_c| ColumnCoupling {
            state_idx,
            input_col,
            conductance_w_k,
            driving_temp_c,
        };
        let raw = [
            coupling(0, 0, 2.0, 20.0),
            coupling(0, 0, 3.0, 20.0),
            coupling(0, 0, 4.0, 15.0),
            coupling(0, 0, -4.0, 25.0),
            coupling(1, 1, 7.0, 10.0),
            coupling(1, 1, -7.0, 10.0),
            coupling(0, 0, 1.0, -0.0),
            coupling(0, 0, 1.0, 0.0),
        ];
        let mut out = Vec::with_capacity(8);
        coalesce_column_couplings(&raw, 2, 2, &mut out).expect("coalescing succeeds");
        assert_eq!(out.len(), 5, "unexpected coalesced groups: {out:?}");
        assert_eq!(out[0], coupling(0, 0, 5.0, 20.0));
        assert_eq!(out[1], coupling(0, 0, 4.0, 15.0));
        assert_eq!(out[2], coupling(0, 0, -4.0, 25.0));
        assert_eq!(out[3].conductance_w_k, 1.0);
        assert_eq!(out[3].driving_temp_c.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(out[4].conductance_w_k, 1.0);
        assert_eq!(out[4].driving_temp_c.to_bits(), 0.0_f64.to_bits());
        let net_product = out
            .iter()
            .map(|c| c.conductance_w_k * c.driving_temp_c)
            .sum::<f64>();
        assert!(
            net_product.abs() > 1.0,
            "distinct-temperature cancellation must leave a nonzero net h*T_drive"
        );
    }

    #[test]
    fn coalescing_rejects_invalid_non_finite_and_over_capacity_inputs() {
        let mut out = Vec::with_capacity(2);
        let unique = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 11.0,
            },
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 12.0,
            },
        ];
        assert!(matches!(
            coalesce_column_couplings(&unique, 2, 2, &mut out),
            Err(StateSpaceError::CouplingCapacityExceeded {
                required: 3,
                capacity: 2
            })
        ));
        assert!(
            out.is_empty(),
            "capacity failure must not leave partial output"
        );

        let bad_state = [ColumnCoupling {
            state_idx: 2,
            input_col: 0,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        }];
        assert!(matches!(
            coalesce_column_couplings(&bad_state, 2, 2, &mut out),
            Err(StateSpaceError::CouplingStateIndexOutOfBounds {
                index: 0,
                state_idx: 2,
                state_dim: 2
            })
        ));
        let bad_input = [ColumnCoupling {
            state_idx: 0,
            input_col: 2,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        }];
        assert!(matches!(
            coalesce_column_couplings(&bad_input, 2, 2, &mut out),
            Err(StateSpaceError::CouplingInputIndexOutOfBounds {
                index: 0,
                input_col: 2,
                input_dim: 2
            })
        ));
        let bad_conductance = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: f64::NAN,
            driving_temp_c: 10.0,
        }];
        assert!(matches!(
            coalesce_column_couplings(&bad_conductance, 2, 2, &mut out),
            Err(StateSpaceError::NonFiniteCoupling {
                index: 0,
                field: "conductance_w_k",
                ..
            })
        ));
        let bad_temp = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 1.0,
            driving_temp_c: f64::INFINITY,
        }];
        assert!(matches!(
            coalesce_column_couplings(&bad_temp, 2, 2, &mut out),
            Err(StateSpaceError::NonFiniteCoupling {
                index: 0,
                field: "driving_temp_c",
                ..
            })
        ));
    }

    #[test]
    fn column_coupled_step_matches_dense_lu_oracle_across_coupling_counts() {
        let model = column_coupling_test_model();
        let all = test_column_couplings();
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        for m in 0..=all.len() {
            let couplings = &all[..m];
            let (b_u, x_raw, q, expected) = dense_column_step(&model, &x, &u, couplings);
            let mut scratch = WoodburyScratch::new(model.state_dim(), all.len());
            let mut out = DVector::zeros(model.state_dim());
            model
                .step_with_column_coupling_into(&x, &u, couplings, &mut scratch, &mut out)
                .expect("coupled step succeeds");
            for row in 0..model.state_dim() {
                assert!(
                    (out[row] - expected[row]).abs() <= 1e-10,
                    "m={m} row={row}: actual={} expected={}",
                    out[row],
                    expected[row]
                );
                assert!(
                    (scratch.b_u()[row] - b_u[row]).abs() <= 1e-12,
                    "m={m} row={row}: b_u mismatch"
                );
                assert!(
                    (scratch.x_raw()[row] - x_raw[row]).abs() <= 1e-12,
                    "m={m} row={row}: x_raw mismatch"
                );
            }
            assert_eq!(scratch.q().len(), m);
            for k in 0..m {
                assert!(
                    (scratch.q()[k] - q[k]).abs() <= 1e-10,
                    "m={m} k={k}: q actual={} expected={}",
                    scratch.q()[k],
                    q[k]
                );
            }
        }
    }

    #[test]
    fn scalar_m1_step_reports_each_validation_stage() {
        let one_coupling = |state_idx, input_col, conductance_w_k, driving_temp_c| {
            [ColumnCoupling {
                state_idx,
                input_col,
                conductance_w_k,
                driving_temp_c,
            }]
        };
        let model_1 = |a: f64, b: f64| {
            StateSpaceModel::from_discrete(
                DMatrix::from_row_slice(1, 1, &[a]),
                DMatrix::from_row_slice(1, 1, &[b]),
                DMatrix::identity(1, 1),
                DMatrix::zeros(1, 1),
            )
            .expect("valid 1-state model")
        };
        let run = |model: &StateSpaceModel,
                   couplings: &[ColumnCoupling],
                   n_x: DVector<f64>,
                   u: DVector<f64>| {
            let mut scratch = WoodburyScratch::new(model.state_dim(), 1);
            model
                .factor_column_couplings(couplings, &mut scratch)
                .expect("scalar factorization succeeds");
            let mut out = DVector::zeros(model.state_dim());
            model.step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut scratch)
        };

        // b_u overflow: B*u is finite-input but overflows before x_raw.
        let err = run(
            &model_1(0.5, 1.0e308),
            &one_coupling(0, 0, 0.0, 0.0),
            DVector::from_row_slice(&[0.0]),
            DVector::from_row_slice(&[2.0]),
        )
        .expect_err("b_u overflow must fail closed");
        assert!(matches!(
            err,
            StateSpaceError::NonFiniteCouplingValue {
                stage: "b_u",
                index: 0,
                ..
            }
        ));

        // x_raw overflow: finite n_x and b_u add to infinity.
        let err = run(
            &model_1(0.5, 1.0),
            &one_coupling(0, 0, 0.0, 0.0),
            DVector::from_row_slice(&[1.0e308]),
            DVector::from_row_slice(&[1.0e308]),
        )
        .expect_err("x_raw overflow must fail closed");
        assert!(matches!(
            err,
            StateSpaceError::NonFiniteCouplingValue {
                stage: "x_raw",
                index: 0,
                ..
            }
        ));

        // coupling_rhs overflow: conductance times temperature difference.
        let err = run(
            &model_1(0.5, 0.0),
            &one_coupling(0, 0, 1.0e308, 1.0e308),
            DVector::from_row_slice(&[0.0]),
            DVector::from_row_slice(&[0.0]),
        )
        .expect_err("coupling_rhs overflow must fail closed");
        assert!(matches!(
            err,
            StateSpaceError::NonFiniteCouplingValue {
                stage: "coupling_rhs",
                index: 0,
                ..
            }
        ));

        // q overflow: finite rhs divided by a near-singular scalar pivot.
        let err = run(
            &model_1(0.5, 1.0),
            &one_coupling(0, 0, -1.0 + 1.0e-10, 1.0e300),
            DVector::from_row_slice(&[0.0]),
            DVector::from_row_slice(&[0.0]),
        )
        .expect_err("q overflow must fail closed");
        assert!(matches!(
            err,
            StateSpaceError::NonFiniteCouplingValue {
                stage: "q",
                index: 0,
                ..
            }
        ));

        // x_next overflow: finite q times a large response-column entry.
        let model_2 = StateSpaceModel::from_discrete(
            DMatrix::zeros(2, 2),
            DMatrix::from_row_slice(2, 1, &[0.0, 1.0e308]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 1),
        )
        .expect("valid 2-state model");
        let err = run(
            &model_2,
            &one_coupling(0, 0, 1.0, 1.0e308),
            DVector::zeros(2),
            DVector::zeros(1),
        )
        .expect_err("x_next overflow must fail closed");
        assert!(matches!(
            err,
            StateSpaceError::NonFiniteCouplingValue {
                stage: "x_next",
                index: 1,
                ..
            }
        ));
    }

    /// The empty-node scalar balance fast path must return the same zero
    /// terms as the general path while still rejecting an unfactored scratch.
    #[test]
    fn empty_balance_terms_fast_path_matches_general_zero_and_fails_closed() {
        let model = column_coupling_test_model();
        let n_x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let x_prev = DVector::from_row_slice(&[20.0, 17.0, 23.0, 15.0]);
        let couplings = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 0.75,
            driving_temp_c: 22.0,
        }];
        let mut scratch = WoodburyScratch::new(4, 1);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("scalar factorization succeeds");
        assert!(model.scalar_column_balance_is_trivially_zero(&n_x, &scratch));
        let terms = model
            .woodbury_balance_terms_w(&n_x, &x_prev, &[], 60.0, &mut scratch)
            .expect("empty balance terms succeed");
        assert_eq!(terms, (0.0, 0.0, 0.0));

        let huge = DVector::from_element(4, 1.0e200);
        assert!(!model.scalar_column_balance_is_trivially_zero(&huge, &scratch));
        let huge_terms = model
            .woodbury_balance_terms_w(&huge, &x_prev, &[], 60.0, &mut scratch)
            .expect("finite huge state still closes with empty terms");
        assert_eq!(huge_terms, (0.0, 0.0, 0.0));

        scratch.invalidate_factorization();
        assert!(!model.scalar_column_balance_is_trivially_zero(&n_x, &scratch));
        assert!(matches!(
            model.woodbury_balance_terms_w(&n_x, &x_prev, &[], 60.0, &mut scratch),
            Err(StateSpaceError::CouplingFactorizationRequired)
        ));
    }

    /// Refactoring a scalar coupling on a live scratch must produce the same
    /// bits as a fresh factorization and must leave the scratch unfactored
    /// after a singular or malformed update.
    #[test]
    fn scalar_m1_in_place_refactor_matches_fresh_factorization_and_fails_closed() {
        let model = column_coupling_test_model();
        let n_x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let first = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 2.0,
            driving_temp_c: 10.0,
        }];
        let second = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 0.75,
            driving_temp_c: 22.0,
        }];
        let mut reused = WoodburyScratch::new(model.state_dim(), 1);
        model
            .factor_column_couplings(&first, &mut reused)
            .expect("first scalar factorization succeeds");
        let mut out = DVector::zeros(model.state_dim());
        model
            .step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut reused)
            .expect("step after first factorization succeeds");
        let generation_before = reused.coupling_generation();
        model
            .factor_column_couplings(&second, &mut reused)
            .expect("in-place scalar refactor succeeds");
        assert_eq!(
            reused.coupling_generation(),
            generation_before.wrapping_add(1),
            "an in-place scalar refactor must advance the coupling generation once"
        );

        let mut fresh = WoodburyScratch::new(model.state_dim(), 1);
        model
            .factor_column_couplings(&second, &mut fresh)
            .expect("fresh scalar factorization succeeds");
        let mut reused_out = DVector::zeros(model.state_dim());
        let mut fresh_out = DVector::zeros(model.state_dim());
        model
            .step_with_column_coupling_from_nx_into(&n_x, &u, &mut reused_out, &mut reused)
            .expect("reused step succeeds");
        model
            .step_with_column_coupling_from_nx_into(&n_x, &u, &mut fresh_out, &mut fresh)
            .expect("fresh step succeeds");
        assert_eq!(reused.q()[0].to_bits(), fresh.q()[0].to_bits());
        for row in 0..model.state_dim() {
            assert_eq!(
                reused_out[row].to_bits(),
                fresh_out[row].to_bits(),
                "in-place refactor changed row {row}"
            );
        }

        let b = model.b_eff()[(2, 2)];
        let singular = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: -1.0 / b,
            driving_temp_c: 22.0,
        }];
        assert!(matches!(
            model.factor_column_couplings(&singular, &mut reused),
            Err(StateSpaceError::SingularCouplingMatrix { .. })
        ));
        assert!(matches!(
            model.step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut reused),
            Err(StateSpaceError::CouplingFactorizationRequired)
        ));

        let malformed = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: f64::NAN,
            driving_temp_c: 22.0,
        }];
        model
            .factor_column_couplings(&second, &mut reused)
            .expect("refactor before malformed update succeeds");
        assert!(matches!(
            model.factor_column_couplings(&malformed, &mut reused),
            Err(StateSpaceError::NonFiniteCoupling {
                index: 0,
                field: "conductance_w_k",
                ..
            })
        ));
        assert!(matches!(
            model.step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut reused),
            Err(StateSpaceError::CouplingFactorizationRequired)
        ));
    }

    /// Reusing a factorization across a driving-temperature-only change must
    /// refresh the RHS metadata without refactoring and produce the same bits
    /// as a fresh factorization for every factorization path (scalar,
    /// closed-form two-coupling, and general LU).
    #[test]
    fn woodbury_scratch_reuses_factorization_across_driving_temperature_change() {
        let model = column_coupling_test_model();
        let all = test_column_couplings();
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let n_x = model.n_mat() * &x;
        for m in [1usize, 2, 4] {
            let base = &all[..m];
            let changed: Vec<ColumnCoupling> = base
                .iter()
                .enumerate()
                .map(|(k, coupling)| ColumnCoupling {
                    driving_temp_c: coupling.driving_temp_c + 7.0 + k as f64 * 0.5,
                    ..*coupling
                })
                .collect();
            assert!(
                changed
                    .iter()
                    .zip(base)
                    .all(|(changed, base)| changed.driving_temp_c.to_bits()
                        != base.driving_temp_c.to_bits()),
                "m={m}: the fixture must change the driving temperatures"
            );

            let mut reused = WoodburyScratch::new(model.state_dim(), all.len());
            model
                .factor_column_couplings(base, &mut reused)
                .expect("base factorization succeeds");
            let generation = reused.coupling_generation();
            assert!(
                reused.reuse_factorization_for_couplings(&changed),
                "m={m}: a driving-temperature-only change must reuse the factorization"
            );
            assert_eq!(
                reused.coupling_generation(),
                generation,
                "m={m}: reuse must not advance the coupling generation"
            );

            let mut fresh = WoodburyScratch::new(model.state_dim(), all.len());
            model
                .factor_column_couplings(&changed, &mut fresh)
                .expect("fresh factorization succeeds");
            let mut reused_out = DVector::zeros(model.state_dim());
            let mut fresh_out = DVector::zeros(model.state_dim());
            model
                .step_with_column_coupling_from_nx_into(&n_x, &u, &mut reused_out, &mut reused)
                .expect("reused coupled step succeeds");
            model
                .step_with_column_coupling_from_nx_into(&n_x, &u, &mut fresh_out, &mut fresh)
                .expect("fresh coupled step succeeds");
            for row in 0..model.state_dim() {
                assert_eq!(
                    reused_out[row].to_bits(),
                    fresh_out[row].to_bits(),
                    "m={m}: reused step row {row} differs from a fresh factorization"
                );
            }
            for (k, (&reused_q, &fresh_q)) in reused.q().iter().zip(fresh.q()).enumerate() {
                assert_eq!(
                    reused_q.to_bits(),
                    fresh_q.to_bits(),
                    "m={m}: reused q[{k}] differs from a fresh factorization"
                );
            }

            let mut reused_gain = DVector::zeros(model.state_dim());
            let mut fresh_gain = DVector::zeros(model.state_dim());
            let reused_gain_value = model
                .column_coupled_effective_gain(2, 2, &mut reused_gain, &mut reused)
                .expect("reused effective gain succeeds");
            let fresh_gain_value = model
                .column_coupled_effective_gain(2, 2, &mut fresh_gain, &mut fresh)
                .expect("fresh effective gain succeeds");
            assert_eq!(
                reused_gain_value.to_bits(),
                fresh_gain_value.to_bits(),
                "m={m}: reused effective gain differs from a fresh factorization"
            );
            for row in 0..model.state_dim() {
                assert_eq!(
                    reused_gain[row].to_bits(),
                    fresh_gain[row].to_bits(),
                    "m={m}: reused gain column row {row} differs from a fresh factorization"
                );
            }

            let metadata = |scratch: &WoodburyScratch| {
                (
                    scratch.state_indices[..m].to_vec(),
                    scratch.input_cols[..m].to_vec(),
                    scratch.conductances[..m]
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                    scratch.driving_temps[..m]
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                )
            };
            let metadata_before = metadata(&reused);
            assert!(
                !reused.reuse_factorization_for_couplings(&changed[..m - 1]),
                "m={m}: a shorter coupling list must refactor"
            );
            let mut changed_state_idx = changed.clone();
            for coupling in &mut changed_state_idx {
                coupling.state_idx = (coupling.state_idx + 1) % model.state_dim();
            }
            assert!(
                !reused.reuse_factorization_for_couplings(&changed_state_idx),
                "m={m}: a state index change must refactor"
            );
            let mut changed_input_col = changed.clone();
            for coupling in &mut changed_input_col {
                coupling.input_col = (coupling.input_col + 1) % model.input_dim();
            }
            assert!(
                !reused.reuse_factorization_for_couplings(&changed_input_col),
                "m={m}: an input column change must refactor"
            );
            assert_eq!(
                metadata(&reused),
                metadata_before,
                "m={m}: a rejected reuse must not mutate coupling metadata"
            );
            assert_eq!(
                reused.coupling_generation(),
                generation,
                "m={m}: a rejected reuse must not advance the coupling generation"
            );
            assert!(
                reused.reuse_factorization_for_couplings(&changed),
                "m={m}: a rejected reuse must leave the matching factorization reusable"
            );

            let mut changed_operator = changed.clone();
            changed_operator[0].conductance_w_k += 0.125;
            assert!(
                !reused.reuse_factorization_for_couplings(&changed_operator),
                "m={m}: a conductance change must refactor"
            );
            let mut non_finite_temp = changed.clone();
            non_finite_temp[0].driving_temp_c = f64::NAN;
            assert!(
                !reused.reuse_factorization_for_couplings(&non_finite_temp),
                "m={m}: a non-finite driving temperature must refactor"
            );
            reused.invalidate_factorization();
            assert!(
                !reused.reuse_factorization_for_couplings(&changed),
                "m={m}: an invalidated scratch must not reuse its factorization"
            );
        }
    }

    /// A scalar response column with one nonzero state row must reproduce the
    /// general loop's signed-zero results on the zero rows.
    #[test]
    fn scalar_m1_single_nonzero_response_column_preserves_signed_zero_bits() {
        let a_d = DMatrix::zeros(4, 4);
        let b_d = DMatrix::from_row_slice(4, 2, &[0.0, -0.0, 0.0, 0.25, 0.0, 0.0, 0.0, -0.0]);
        let model =
            StateSpaceModel::from_discrete(a_d, b_d, DMatrix::identity(4, 4), DMatrix::zeros(4, 2))
                .expect("single-response-column model builds");
        let couplings = [ColumnCoupling {
            state_idx: 1,
            input_col: 1,
            conductance_w_k: 4.0,
            driving_temp_c: 0.0,
        }];
        let mut scratch = WoodburyScratch::new(4, 1);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("scalar factorization succeeds");
        let b = model.b_eff();
        let pivot = 1.0 + 4.0 * b[(1, 1)];
        for x_raw_values in [
            [-0.0_f64, 1.0, 0.0, -0.0],
            [0.0, -2.0, -0.0, 0.0],
            [-0.0, 0.0, -0.0, 0.0],
        ] {
            let x_raw = DVector::from_row_slice(&x_raw_values);
            let mut out = DVector::zeros(4);
            model
                .step_with_column_coupling_from_raw_into(&x_raw, &mut out, &mut scratch)
                .expect("scalar coupled step succeeds");
            let q = (4.0 * (0.0 - x_raw[1])) / pivot;
            for row in 0..4 {
                let mut expected = x_raw[row];
                expected += q * b[(row, 1)];
                assert_eq!(
                    out[row].to_bits(),
                    expected.to_bits(),
                    "row {row} changed for x_raw={x_raw_values:?}"
                );
            }
        }
    }

    #[test]
    fn column_coupling_response_and_scalar_solve_match_dense_operator() {
        let model = column_coupling_test_model();
        let all = test_column_couplings();
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let v = DVector::from_row_slice(&[1.0, -2.0, 0.5, 3.0]);
        let target = ScalarSolveTarget {
            y_target: 22.5,
            output_index: 2,
            input_index: 2,
        };
        for m in 0..=all.len() {
            let couplings = &all[..m];
            let expected_response = dense_column_response(&model, &v, couplings);
            let mut scratch = WoodburyScratch::new(model.state_dim(), all.len());
            model
                .factor_column_couplings(couplings, &mut scratch)
                .expect("factor succeeds");
            let mut response = DVector::zeros(4);
            model
                .column_coupling_response_into(&v, &mut response, &mut scratch)
                .expect("response succeeds");
            for row in 0..4 {
                assert!(
                    (response[row] - expected_response[row]).abs() <= 1e-10,
                    "m={m} row={row}: response actual={} expected={}",
                    response[row],
                    expected_response[row]
                );
            }

            let mut gain = DVector::zeros(4);
            let effective_gain = model
                .column_coupled_effective_gain(2, 2, &mut gain, &mut scratch)
                .expect("effective gain succeeds");
            let b_col: DVector<f64> = model.b_eff().column(2).into_owned();
            let expected_gain = dense_column_response(&model, &b_col, couplings);
            for row in 0..4 {
                assert!(
                    (gain[row] - expected_gain[row]).abs() <= 1e-10,
                    "m={m} row={row}: gain actual={} expected={}",
                    gain[row],
                    expected_gain[row]
                );
            }
            let expected_effective = expected_gain[2] + model.d()[(2, 2)];
            assert!(
                (effective_gain - expected_effective).abs() <= 1e-10,
                "m={m}: effective gain actual={effective_gain} expected={expected_effective}"
            );

            let mut solve = SolveScratch::new(4);
            let solved = model
                .solve_for_scalar_input_column_coupled(
                    &x,
                    &u,
                    target,
                    couplings,
                    &mut solve,
                    &mut scratch,
                )
                .expect("scalar solve succeeds");
            let mut u_solved = u.clone();
            u_solved[2] = solved;
            let mut x_next = DVector::zeros(4);
            model
                .step_with_column_coupling_into(&x, &u_solved, couplings, &mut scratch, &mut x_next)
                .expect("step with solved input succeeds");
            let y = model.output(&x_next, &u_solved)[2];
            assert!(
                (y - target.y_target).abs() <= 1e-8,
                "m={m}: round trip y={y} target={}",
                target.y_target
            );
        }
    }

    #[test]
    fn committed_step_products_survive_trial_response_and_step() {
        let model = column_coupling_test_model();
        let all = test_column_couplings();
        let couplings = &all[..3];
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let trial_u = DVector::from_row_slice(&[3.0, 2.0, -1.0, 0.5]);
        let n_x = model.n_mat() * &x;
        let mut scratch = WoodburyScratch::new(4, 4);
        model
            .factor_column_couplings(couplings, &mut scratch)
            .expect("factor succeeds");
        let mut out = DVector::zeros(4);
        model
            .step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut scratch)
            .expect("step succeeds");
        scratch.commit_step_products();
        let committed_b_u = scratch.committed_b_u().clone();
        let committed_q = scratch.committed_q().to_vec();
        let v = DVector::from_row_slice(&[1.0, -2.0, 0.5, 3.0]);
        model
            .column_coupling_response_into(&v, &mut out, &mut scratch)
            .expect("response succeeds");
        model
            .step_with_column_coupling_from_nx_into(&n_x, &trial_u, &mut out, &mut scratch)
            .expect("trial step succeeds");
        assert_vector_bits_equal(scratch.committed_b_u(), &committed_b_u, "committed b_u");
        assert_eq!(scratch.committed_q().len(), committed_q.len());
        for (k, &committed) in committed_q.iter().enumerate() {
            assert_eq!(
                scratch.committed_q()[k].to_bits(),
                committed.to_bits(),
                "committed q[{k}] changed"
            );
        }
    }

    #[test]
    fn column_coupling_factorization_fails_closed_on_singular_and_bad_inputs() {
        let singular_scalar = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("model builds");
        let mut scratch = WoodburyScratch::new(1, 2);
        let scalar_singular = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: -2.0,
            driving_temp_c: 10.0,
        }];
        assert!(matches!(
            singular_scalar.factor_column_couplings(&scalar_singular, &mut scratch),
            Err(StateSpaceError::SingularCouplingMatrix { .. })
        ));

        let singular_matrix = StateSpaceModel::from_discrete(
            DMatrix::identity(2, 2) * 0.5,
            DMatrix::identity(2, 2),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("model builds");
        let mut scratch = WoodburyScratch::new(2, 2);
        let singular_two = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: -1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: -1.0,
                driving_temp_c: 10.0,
            },
        ];
        assert!(matches!(
            singular_matrix.factor_column_couplings(&singular_two, &mut scratch),
            Err(StateSpaceError::SingularCouplingMatrix { .. })
        ));

        let singular_three = StateSpaceModel::from_discrete(
            DMatrix::identity(3, 3) * 0.5,
            DMatrix::identity(3, 3),
            DMatrix::identity(3, 3),
            DMatrix::zeros(3, 3),
        )
        .expect("model builds");
        let mut scratch_three = WoodburyScratch::new(3, 3);
        let singular_m = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: -1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: -1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 2,
                input_col: 2,
                conductance_w_k: -1.0,
                driving_temp_c: 10.0,
            },
        ];
        assert!(matches!(
            singular_three.factor_column_couplings(&singular_m, &mut scratch_three),
            Err(StateSpaceError::SingularCouplingMatrix { .. })
        ));

        let near_singular = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: -1.0 + 1e-14,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 0.0,
                driving_temp_c: 10.0,
            },
        ];
        assert!(matches!(
            singular_matrix.factor_column_couplings(&near_singular, &mut scratch),
            Err(StateSpaceError::SingularCouplingMatrix { .. })
        ));

        let mut small = WoodburyScratch::new(2, 1);
        let overflow = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.0,
                driving_temp_c: 10.0,
            },
        ];
        assert!(matches!(
            singular_matrix.factor_column_couplings(&overflow, &mut small),
            Err(StateSpaceError::CouplingCapacityExceeded {
                required: 2,
                capacity: 1
            })
        ));

        let mut unfactored = WoodburyScratch::new(2, 2);
        let x = DVector::from_row_slice(&[1.0, 2.0]);
        let u = DVector::from_row_slice(&[0.0, 0.0]);
        let mut out = DVector::zeros(2);
        assert!(matches!(
            singular_matrix.step_with_column_coupling_from_nx_into(
                &x,
                &u,
                &mut out,
                &mut unfactored
            ),
            Err(StateSpaceError::CouplingFactorizationRequired)
        ));
        assert!(matches!(
            singular_matrix.column_coupling_response_into(&x, &mut out, &mut unfactored),
            Err(StateSpaceError::CouplingFactorizationRequired)
        ));

        singular_matrix
            .factor_column_couplings(&[], &mut unfactored)
            .expect("empty coupling set factors");
        let bad_x = DVector::from_row_slice(&[f64::NAN, 1.0]);
        assert!(matches!(
            singular_matrix.step_with_column_coupling_from_nx_into(
                &bad_x,
                &u,
                &mut out,
                &mut unfactored
            ),
            Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "n_x",
                index: 0,
                ..
            })
        ));
        let bad_u = DVector::from_row_slice(&[0.0, f64::INFINITY]);
        assert!(matches!(
            singular_matrix.step_with_column_coupling_from_nx_into(
                &x,
                &bad_u,
                &mut out,
                &mut unfactored
            ),
            Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "u",
                index: 1,
                ..
            })
        ));
        assert!(matches!(
            singular_matrix.column_coupling_response_into(&bad_x, &mut out, &mut unfactored),
            Err(StateSpaceError::NonFiniteCouplingValue {
                stage: "v",
                index: 0,
                ..
            })
        ));

        let nonfinite_model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[f64::NAN]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("model builds");
        let mut scratch = WoodburyScratch::new(1, 1);
        let coupling = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        }];
        assert!(matches!(
            nonfinite_model.factor_column_couplings(&coupling, &mut scratch),
            Err(StateSpaceError::NonFiniteCouplingMatrix { .. })
        ));

        let zero_gain_model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::zeros(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("model builds");
        let mut scratch = WoodburyScratch::new(1, 1);
        let mut solve = SolveScratch::new(1);
        let x1 = DVector::from_row_slice(&[1.0]);
        let u1 = DVector::from_row_slice(&[0.0]);
        assert!(matches!(
            zero_gain_model.solve_for_scalar_input_column_coupled(
                &x1,
                &u1,
                ScalarSolveTarget {
                    y_target: 1.0,
                    output_index: 0,
                    input_index: 0
                },
                &[],
                &mut solve,
                &mut scratch
            ),
            Err(StateSpaceError::ZeroEffectiveGain { input_index: 0 })
        ));
    }

    #[test]
    fn column_coupling_scratch_rejects_a_model_with_different_input_dimension() {
        let wide = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 2, &[0.25, 0.5]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 2),
        )
        .expect("wide model builds");
        let narrow = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[0.25]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("narrow model builds");
        let couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: 2.0,
            driving_temp_c: 10.0,
        }];
        let mut scratch = WoodburyScratch::new(1, 1);
        wide.factor_column_couplings(&couplings, &mut scratch)
            .expect("wide model factorization succeeds");

        let v = DVector::from_row_slice(&[1.0]);
        let mut out = DVector::zeros(1);
        assert!(matches!(
            narrow.column_coupling_response_into(&v, &mut out, &mut scratch),
            Err(StateSpaceError::DimensionMismatch(_))
        ));
    }

    #[test]
    fn badly_scaled_two_coupling_matrix_falls_back_to_pivoted_lu() {
        let huge = 1e200;
        let model = StateSpaceModel::from_discrete(
            DMatrix::identity(2, 2) * 0.5,
            DMatrix::identity(2, 2) * huge,
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("model builds");
        let couplings = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.0,
                driving_temp_c: 20.0,
            },
        ];
        let mut scratch = WoodburyScratch::new(2, 2);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("badly scaled matrix falls back to LU");
        let x = DVector::from_row_slice(&[1.0, 2.0]);
        let u = DVector::from_row_slice(&[0.0, 0.0]);
        let mut out = DVector::zeros(2);
        let n_x = model.n_mat() * &x;
        model
            .step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut scratch)
            .expect("LU fallback step succeeds");
        assert!(out.iter().all(|value| value.is_finite()));
        assert!((out[0] - 10.0).abs() <= 1e-8, "out[0]={}", out[0]);
        assert!((out[1] - 20.0).abs() <= 1e-8, "out[1]={}", out[1]);
    }

    #[test]
    fn finite_badly_scaled_two_coupling_matrix_falls_back_to_pivoted_lu() {
        let model = StateSpaceModel::from_discrete(
            DMatrix::identity(2, 2) * 0.5,
            DMatrix::from_row_slice(2, 2, &[0.0, 1.0e6, 0.0, 0.0]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("model builds");
        let couplings = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 0.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.0,
                driving_temp_c: 20.0,
            },
        ];
        let mut scratch = WoodburyScratch::new(2, 2);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("finite badly scaled determinant falls back to pivoted LU");
        let x = DVector::zeros(2);
        let u = DVector::zeros(2);
        let mut out = DVector::zeros(2);
        model
            .step_with_column_coupling_into(&x, &u, &couplings, &mut scratch, &mut out)
            .expect("LU fallback step succeeds");
        assert!(out.iter().all(|value| value.is_finite()));
        assert!((out[0] - 2.0e7).abs() <= 1e-6, "out[0]={}", out[0]);
        assert_eq!(out[1], 0.0);
    }

    #[test]
    fn stack_column_coupling_factorization_matches_woodbury_scratch() {
        let model = column_coupling_test_model();
        let all = test_column_couplings();
        let badly_scaled = StateSpaceModel::from_discrete(
            DMatrix::identity(2, 2) * 0.5,
            DMatrix::from_row_slice(2, 2, &[0.0, 1.0e6, 0.0, 0.0]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("badly scaled model builds");
        let badly_scaled_couplings = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 0.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.0,
                driving_temp_c: 20.0,
            },
        ];
        let cases: [(&str, &StateSpaceModel, &[ColumnCoupling]); 5] = [
            ("empty", &model, &all[..0]),
            ("scalar", &model, &all[..1]),
            ("closed two", &model, &all[..2]),
            ("pivoted lu two", &badly_scaled, &badly_scaled_couplings),
            ("general lu three", &model, &all[..3]),
        ];
        for (label, case_model, couplings) in cases {
            let mut scratch = WoodburyScratch::new(case_model.state_dim(), couplings.len());
            case_model
                .factor_column_couplings(couplings, &mut scratch)
                .unwrap_or_else(|err| panic!("{label}: scratch factor failed: {err}"));
            let factored = case_model
                .factor_column_couplings_stack(couplings)
                .unwrap_or_else(|err| panic!("{label}: stack factor failed: {err}"));
            let zero_damping = DVector::zeros(case_model.state_dim());
            let mut gain = DVector::zeros(case_model.state_dim());
            for output_index in 0..case_model.output_dim() {
                for input_index in 0..case_model.input_dim() {
                    let expected_coupled = case_model
                        .column_coupled_effective_gain(
                            output_index,
                            input_index,
                            &mut gain,
                            &mut scratch,
                        )
                        .unwrap_or_else(|err| panic!("{label}: scratch gain failed: {err}"));
                    let actual_coupled = factored
                        .effective_gain(output_index, input_index)
                        .unwrap_or_else(|err| panic!("{label}: stack gain failed: {err}"));
                    assert_eq!(
                        actual_coupled.to_bits(),
                        expected_coupled.to_bits(),
                        "{label}: coupled gain ({output_index}, {input_index}) must match bit-for-bit"
                    );
                    let expected_uncoupled = case_model.identity_coupled_effective_gain(
                        output_index,
                        input_index,
                        &zero_damping,
                        &mut gain,
                    );
                    let actual_uncoupled =
                        case_model.uncoupled_effective_gain(output_index, input_index);
                    let tolerance = 4.0 * f64::EPSILON * expected_uncoupled.abs().max(1.0);
                    assert!(
                        (actual_uncoupled - expected_uncoupled).abs() <= tolerance,
                        "{label}: uncoupled gain ({output_index}, {input_index}) drifted: \
                         {actual_uncoupled} vs {expected_uncoupled}"
                    );
                }
            }
        }

        // Error parity: singular and non-finite matrices, non-finite RHS and
        // dq values, and non-finite effective gains.
        let singular = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("singular model builds");
        let singular_couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: -2.0,
            driving_temp_c: 10.0,
        }];
        let nonfinite = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(1, 1, &[0.5]),
            DMatrix::from_row_slice(1, 1, &[f64::NAN]),
            DMatrix::identity(1, 1),
            DMatrix::zeros(1, 1),
        )
        .expect("non-finite model builds");
        let nonfinite_couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        }];
        let rhs_overflow = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
            DMatrix::from_row_slice(2, 2, &[1.0e308, 0.0, 0.0, 0.0]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("rhs overflow model builds");
        let rhs_overflow_couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: 10.0,
            driving_temp_c: 10.0,
        }];
        let dq_overflow = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
            DMatrix::from_row_slice(2, 2, &[-1.7e308, -0.5, 0.0, 0.0]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("dq overflow model builds");
        let dq_overflow_couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 1,
            conductance_w_k: 1.0,
            driving_temp_c: 10.0,
        }];
        let gain_overflow = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
            DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 1.0, 0.0]),
            DMatrix::from_row_slice(1, 2, &[f64::MAX, f64::MAX]),
            DMatrix::zeros(1, 2),
        )
        .expect("gain overflow model builds");
        let gain_overflow_couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 0.0,
            driving_temp_c: 10.0,
        }];
        let error_cases: [(&str, &StateSpaceModel, &[ColumnCoupling], usize, usize); 5] = [
            ("singular", &singular, &singular_couplings, 0, 0),
            ("non-finite matrix", &nonfinite, &nonfinite_couplings, 0, 0),
            (
                "non-finite rhs",
                &rhs_overflow,
                &rhs_overflow_couplings,
                0,
                0,
            ),
            ("non-finite dq", &dq_overflow, &dq_overflow_couplings, 0, 0),
            (
                "non-finite gain",
                &gain_overflow,
                &gain_overflow_couplings,
                0,
                0,
            ),
        ];
        for (label, case_model, couplings, output_index, input_index) in error_cases {
            let mut scratch = WoodburyScratch::new(case_model.state_dim(), couplings.len());
            let mut gain = DVector::zeros(case_model.state_dim());
            let scratch_result = case_model
                .factor_column_couplings(couplings, &mut scratch)
                .and_then(|()| {
                    case_model.column_coupled_effective_gain(
                        output_index,
                        input_index,
                        &mut gain,
                        &mut scratch,
                    )
                });
            let stack_result = case_model
                .factor_column_couplings_stack(couplings)
                .and_then(|factored| factored.effective_gain(output_index, input_index));
            let scratch_error =
                scratch_result.expect_err(&format!("{label}: scratch path must fail"));
            let stack_error = stack_result.expect_err(&format!("{label}: stack path must fail"));
            assert_eq!(
                stack_error.to_string(),
                scratch_error.to_string(),
                "{label}: stack and scratch paths must report the same error"
            );
        }

        let too_many = vec![
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 1.0,
                driving_temp_c: 10.0,
            };
            MAX_STACK_COUPLINGS + 1
        ];
        assert!(matches!(
            model.factor_column_couplings_stack(&too_many),
            Err(StateSpaceError::CouplingCapacityExceeded {
                required,
                capacity,
            }) if required == MAX_STACK_COUPLINGS + 1 && capacity == MAX_STACK_COUPLINGS
        ));
    }

    #[test]
    fn stack_column_coupling_capacity_boundary_is_allocation_free() {
        let n = MAX_STACK_COUPLINGS;
        let identity = DMatrix::identity(n, n);
        let model = StateSpaceModel::from_discrete(
            identity.clone() * 0.5,
            identity.clone() * 0.1,
            identity,
            DMatrix::zeros(n, n),
        )
        .expect("capacity-boundary model builds");
        let couplings: Vec<ColumnCoupling> = (0..n)
            .map(|index| ColumnCoupling {
                state_idx: index,
                input_col: index,
                conductance_w_k: 0.5 + index as f64 * 0.25,
                driving_temp_c: 20.0,
            })
            .collect();

        let mut scratch = WoodburyScratch::new(n, n);
        let mut gain = DVector::zeros(n);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("persistent-scratch factorization succeeds");
        let expected = model
            .column_coupled_effective_gain(n / 2, n / 2, &mut gain, &mut scratch)
            .expect("persistent-scratch effective gain succeeds");

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        let factored = model
            .factor_column_couplings_stack(&couplings)
            .expect("stack factorization succeeds at capacity");
        let actual = factored
            .effective_gain(n / 2, n / 2)
            .expect("stack effective gain succeeds at capacity");
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");

        assert_eq!(actual.to_bits(), expected.to_bits());
        assert_eq!(
            after - before,
            0,
            "stack factorization and effective-gain validation allocated at the {n}-coupling boundary"
        );
    }

    #[test]
    fn woodbury_scratch_in_place_effective_gain_matches_buffer_path_above_stack_capacity() {
        let n = MAX_STACK_COUPLINGS + 1;
        let identity = DMatrix::identity(n, n);
        let model = StateSpaceModel::from_discrete(
            identity.clone() * 0.5,
            identity.clone() * 0.1,
            identity,
            DMatrix::zeros(n, n),
        )
        .expect("above-stack-capacity model builds");
        let couplings: Vec<ColumnCoupling> = (0..n)
            .map(|index| ColumnCoupling {
                state_idx: index,
                input_col: index,
                conductance_w_k: 0.5 + index as f64 * 0.25,
                driving_temp_c: 20.0,
            })
            .collect();
        let mut scratch = WoodburyScratch::new(n, n);
        model
            .factor_column_couplings(&couplings, &mut scratch)
            .expect("above-stack-capacity factorization succeeds");
        let mut gain = DVector::zeros(n);
        for output_index in [0, n / 2, n - 1] {
            for input_index in [0, n / 2, n - 1] {
                let expected = model
                    .column_coupled_effective_gain(
                        output_index,
                        input_index,
                        &mut gain,
                        &mut scratch,
                    )
                    .expect("buffer-path effective gain succeeds");
                let before = hares_types::alloc_count::thread_allocations()
                    .expect("the test build installs the counting allocator");
                let actual = scratch
                    .effective_gain(&model, &couplings, output_index, input_index)
                    .expect("in-place effective gain succeeds");
                let after = hares_types::alloc_count::thread_allocations()
                    .expect("the test build installs the counting allocator");
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "in-place effective gain ({output_index}, {input_index}) must match the buffer path"
                );
                assert_eq!(
                    after - before,
                    0,
                    "in-place effective gain ({output_index}, {input_index}) allocated above the stack threshold"
                );
            }
        }
    }

    #[test]
    fn steady_state_column_coupling_operations_allocate_no_heap() {
        let model = column_coupling_test_model();
        let raw = [
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 2.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 0,
                input_col: 0,
                conductance_w_k: 3.0,
                driving_temp_c: 10.0,
            },
            ColumnCoupling {
                state_idx: 1,
                input_col: 1,
                conductance_w_k: 1.5,
                driving_temp_c: -5.0,
            },
            ColumnCoupling {
                state_idx: 2,
                input_col: 2,
                conductance_w_k: 0.75,
                driving_temp_c: 22.0,
            },
        ];
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let v = DVector::from_row_slice(&[1.0, -2.0, 0.5, 3.0]);
        let n_x = model.n_mat() * &x;
        let mut coalesced = Vec::with_capacity(raw.len());
        let mut scratch = WoodburyScratch::new(4, raw.len());
        let mut solve = SolveScratch::new(4);
        let mut out = DVector::zeros(4);
        let mut response = DVector::zeros(4);
        let mut gain = DVector::zeros(4);
        let target = ScalarSolveTarget {
            y_target: 22.5,
            output_index: 2,
            input_index: 2,
        };

        for _ in 0..2 {
            coalesce_column_couplings(&raw, 4, 4, &mut coalesced).expect("coalesce");
            model
                .factor_column_couplings(&coalesced, &mut scratch)
                .expect("factor");
            model
                .step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut scratch)
                .expect("step");
            scratch.commit_step_products();
            model
                .column_coupling_response_into(&v, &mut response, &mut scratch)
                .expect("response");
            model
                .column_coupled_effective_gain(2, 2, &mut gain, &mut scratch)
                .expect("gain");
            model.fill_shared_prefix(&x, &u, &mut solve);
            model
                .solve_column_coupled_tail(&u, target, &mut solve, &mut scratch)
                .expect("tail solve");
        }

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        for _ in 0..64 {
            coalesce_column_couplings(&raw, 4, 4, &mut coalesced).expect("coalesce");
            model
                .factor_column_couplings(&coalesced, &mut scratch)
                .expect("factor");
            model
                .step_with_column_coupling_from_nx_into(&n_x, &u, &mut out, &mut scratch)
                .expect("step");
            scratch.commit_step_products();
            model
                .column_coupling_response_into(&v, &mut response, &mut scratch)
                .expect("response");
            model
                .column_coupled_effective_gain(2, 2, &mut gain, &mut scratch)
                .expect("gain");
            model.fill_shared_prefix(&x, &u, &mut solve);
            model
                .solve_column_coupled_tail(&u, target, &mut solve, &mut scratch)
                .expect("tail solve");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "steady-state coalescing, factorization, forward step, response, and scalar tail must not allocate"
        );
    }

    #[test]
    fn scalar_solve_tails_reject_non_finite_target_consistently_across_dispatch_paths() {
        let model = column_coupling_test_model();
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let column_couplings = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 0.75,
            driving_temp_c: 22.0,
        }];
        let diag_couplings = [(2usize, 0.1_f64, 2.2_f64)];
        let mut woodbury = WoodburyScratch::new(4, 1);
        model
            .factor_column_couplings(&column_couplings, &mut woodbury)
            .expect("column coupling factorization succeeds");
        let mut solve = SolveScratch::new(4);
        model.fill_shared_prefix(&x, &u, &mut solve);

        for bad_target in [f64::NAN, f64::INFINITY] {
            let target = ScalarSolveTarget {
                y_target: bad_target,
                output_index: 2,
                input_index: 2,
            };
            assert!(
                model
                    .solve_column_coupled_tail(&u, target, &mut solve, &mut woodbury)
                    .is_err(),
                "column-coupled tail must reject non-finite target {bad_target}"
            );
            assert!(
                model
                    .solve_uncoupled_tail(&x, &u, bad_target, 2, 2, &mut solve)
                    .is_err(),
                "uncoupled tail must reject non-finite target {bad_target}"
            );
            assert!(
                model
                    .solve_identity_coupled_tail(&x, &u, target, &diag_couplings, &mut solve)
                    .is_err(),
                "identity-coupled tail must reject non-finite target {bad_target}"
            );
        }

        let mut bad_u = u.clone();
        bad_u[2] = f64::NAN;
        let good_target = ScalarSolveTarget {
            y_target: 22.5,
            output_index: 2,
            input_index: 2,
        };
        assert!(
            model
                .solve_column_coupled_tail(&bad_u, good_target, &mut solve, &mut woodbury)
                .is_err(),
            "column-coupled tail must reject a non-finite input vector"
        );
        assert!(
            model
                .solve_uncoupled_tail(&x, &bad_u, 22.5, 2, 2, &mut solve)
                .is_err(),
            "uncoupled tail must reject a non-finite input vector"
        );
        assert!(
            model
                .solve_identity_coupled_tail(&x, &bad_u, good_target, &diag_couplings, &mut solve)
                .is_err(),
            "identity-coupled tail must reject a non-finite input vector"
        );

        let mut empty_woodbury = WoodburyScratch::new(4, 1);
        model
            .factor_column_couplings(&[], &mut empty_woodbury)
            .expect("empty coupling set factors");
        model.fill_shared_prefix(&x, &u, &mut solve);
        let uncoupled = model
            .solve_uncoupled_tail(&x, &u, 22.5, 2, 2, &mut solve)
            .expect("uncoupled tail solves");
        let identity = model
            .solve_identity_coupled_tail(&x, &u, good_target, &[], &mut solve)
            .expect("identity-coupled tail solves at zero coupling");
        let column = model
            .solve_column_coupled_tail(&u, good_target, &mut solve, &mut empty_woodbury)
            .expect("column-coupled tail solves at zero coupling");
        for (label, value) in [("identity", identity), ("column", column)] {
            assert!(
                value.is_finite() && (value - uncoupled).abs() < 1e-12,
                "{label} tail at zero coupling must match the uncoupled solve: \
                 {value} vs {uncoupled}"
            );
        }
    }

    #[test]
    fn scalar_solves_return_dimension_mismatch_instead_of_panicking_across_dispatch_paths() {
        let model = column_coupling_test_model();
        let x_ok = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u_ok = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let x_bad = DVector::from_row_slice(&[21.0, 18.0]);
        let u_bad = DVector::from_row_slice(&[0.5, -1.0]);
        let target = ScalarSolveTarget {
            y_target: 22.5,
            output_index: 2,
            input_index: 2,
        };
        let diag_couplings = [(2usize, 0.1_f64, 2.2_f64)];
        let column_couplings = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 0.75,
            driving_temp_c: 22.0,
        }];

        let cases: [(&str, &DVector<f64>, &DVector<f64>, usize); 3] = [
            ("wrong state length", &x_bad, &u_ok, 4),
            ("wrong input length", &x_ok, &u_bad, 4),
            ("wrong scratch dimension", &x_ok, &u_ok, 2),
        ];

        for (label, x, u, scratch_dim) in cases {
            let mut solve = SolveScratch::new(scratch_dim);
            let uncoupled = model.solve_for_output_input(x, u, 22.5, 2, 2, &mut solve);
            assert!(
                matches!(uncoupled, Err(StateSpaceError::DimensionMismatch(_))),
                "uncoupled solve ({label}) must return DimensionMismatch, got {uncoupled:?}"
            );

            let mut solve = SolveScratch::new(scratch_dim);
            let identity = model.solve_for_scalar_input_identity_coupled(
                x,
                u,
                target,
                &diag_couplings,
                &mut solve,
            );
            assert!(
                matches!(identity, Err(StateSpaceError::DimensionMismatch(_))),
                "identity-coupled solve ({label}) must return DimensionMismatch, got {identity:?}"
            );

            let mut solve = SolveScratch::new(scratch_dim);
            let mut woodbury = WoodburyScratch::new(4, 1);
            let column = model.solve_for_scalar_input_column_coupled(
                x,
                u,
                target,
                &column_couplings,
                &mut solve,
                &mut woodbury,
            );
            assert!(
                matches!(column, Err(StateSpaceError::DimensionMismatch(_))),
                "column-coupled solve ({label}) must return DimensionMismatch, got {column:?}"
            );
        }
    }

    #[test]
    fn scalar_solve_tails_reject_unprimed_scratch() {
        let model = column_coupling_test_model();
        let x = DVector::from_row_slice(&[21.0, 18.0, 24.0, 16.0]);
        let u = DVector::from_row_slice(&[0.5, -1.0, 2.0, 0.25]);
        let target = ScalarSolveTarget {
            y_target: 22.5,
            output_index: 2,
            input_index: 2,
        };
        let column_couplings = [ColumnCoupling {
            state_idx: 2,
            input_col: 2,
            conductance_w_k: 0.75,
            driving_temp_c: 22.0,
        }];
        let diag_couplings = [(2usize, 0.1_f64, 2.2_f64)];
        let mut woodbury = WoodburyScratch::new(4, 1);
        model
            .factor_column_couplings(&column_couplings, &mut woodbury)
            .expect("column coupling factorization succeeds");

        let mut fresh_column = SolveScratch::new(4);
        assert!(
            model
                .solve_column_coupled_tail(&u, target, &mut fresh_column, &mut woodbury)
                .is_err(),
            "column-coupled tail must reject an unprimed SolveScratch instead of returning a wrong value"
        );

        let mut fresh_uncoupled = SolveScratch::new(4);
        assert!(
            model
                .solve_uncoupled_tail(&x, &u, 22.5, 2, 2, &mut fresh_uncoupled)
                .is_err(),
            "uncoupled tail must reject an unprimed SolveScratch"
        );

        let mut fresh_identity = SolveScratch::new(4);
        assert!(
            model
                .solve_identity_coupled_tail(&x, &u, target, &diag_couplings, &mut fresh_identity)
                .is_err(),
            "identity-coupled tail must reject an unprimed SolveScratch"
        );
    }

    #[test]
    fn failed_free_tail_miss_clears_cached_key_and_later_projection_restores_buffers() {
        let model = StateSpaceModel::from_discrete(
            DMatrix::from_row_slice(2, 2, &[0.5, 0.0, 0.0, 0.5]),
            DMatrix::from_row_slice(2, 2, &[2.0, 0.0, 0.0, 2.0]),
            DMatrix::identity(2, 2),
            DMatrix::zeros(2, 2),
        )
        .expect("large-gain test model builds");
        let x = DVector::from_row_slice(&[20.0, 18.0]);
        let u_good = DVector::from_row_slice(&[1.0, 2.0]);
        let mut u_bad = u_good.clone();
        u_bad[0] = f64::MAX;

        let mut solve = SolveScratch::new(2);
        model.fill_shared_prefix(&x, &u_good, &mut solve);
        let (initial, hit) = model
            .scalar_free_tail_uncoupled(&u_good, 0, 0, &mut solve)
            .expect("initial uncoupled free tail computes");
        assert!(!hit);
        let tail_rhs = solve.tail_rhs().clone();
        let gain = solve.gain().clone();
        let d_agg = solve.d_agg().clone();
        let failed = model.scalar_free_tail_uncoupled(&u_bad, 1, 0, &mut solve);
        assert!(
            failed.is_err(),
            "the finite overflowing input must fail the uncoupled miss"
        );
        assert!(
            solve.free_tail_key.is_none(),
            "a failed uncoupled miss must not keep the previous free-tail key"
        );
        let (restored, hit) = model
            .scalar_free_tail_uncoupled(&u_good, 0, 0, &mut solve)
            .expect("the later uncoupled projection computes");
        assert!(!hit, "the later uncoupled projection must recompute");
        assert_eq!(restored, initial);
        assert_vector_bits_equal(solve.tail_rhs(), &tail_rhs, "uncoupled tail_rhs");
        assert_vector_bits_equal(solve.gain(), &gain, "uncoupled gain");
        assert_vector_bits_equal(solve.d_agg(), &d_agg, "uncoupled d_agg");

        let mut solve = SolveScratch::new(2);
        model.fill_shared_prefix(&x, &u_good, &mut solve);
        let couplings = [(0usize, 0.5, 1.0)];
        let (initial, hit) = model
            .scalar_free_tail_identity_coupled(&x, &u_good, 0, 0, &couplings, &mut solve)
            .expect("initial identity-coupled free tail computes");
        assert!(!hit);
        let tail_rhs = solve.tail_rhs().clone();
        let gain = solve.gain().clone();
        let d_agg = solve.d_agg().clone();
        let failed = model.scalar_free_tail_identity_coupled(
            &x,
            &u_good,
            0,
            0,
            &[(0usize, -1.0, 0.0)],
            &mut solve,
        );
        assert!(
            failed.is_err(),
            "the singular coupled divisor must fail the identity-coupled miss"
        );
        assert!(
            solve.free_tail_key.is_none(),
            "a failed identity-coupled miss must not keep the previous free-tail key"
        );
        let (restored, hit) = model
            .scalar_free_tail_identity_coupled(&x, &u_good, 0, 0, &couplings, &mut solve)
            .expect("the later identity-coupled projection computes");
        assert!(!hit, "the later identity-coupled projection must recompute");
        assert_eq!(restored, initial);
        assert_vector_bits_equal(solve.tail_rhs(), &tail_rhs, "identity tail_rhs");
        assert_vector_bits_equal(solve.gain(), &gain, "identity gain");
        assert_vector_bits_equal(solve.d_agg(), &d_agg, "identity d_agg");

        let mut solve = SolveScratch::new(2);
        let mut woodbury = WoodburyScratch::new(2, 1);
        let couplings = [ColumnCoupling {
            state_idx: 0,
            input_col: 0,
            conductance_w_k: 0.5,
            driving_temp_c: 20.0,
        }];
        model.fill_shared_prefix(&x, &u_good, &mut solve);
        model
            .factor_column_couplings(&couplings, &mut woodbury)
            .expect("column couplings factor");
        let (initial, hit) = model
            .scalar_free_tail_column_coupled(&u_good, 0, 0, &mut solve, &mut woodbury)
            .expect("initial column-coupled free tail computes");
        assert!(!hit);
        let tail_rhs = solve.tail_rhs().clone();
        let gain = solve.gain().clone();
        let d_agg = solve.d_agg().clone();
        let failed = model.scalar_free_tail_column_coupled(&u_bad, 1, 0, &mut solve, &mut woodbury);
        assert!(
            failed.is_err(),
            "the finite overflowing input must fail the column-coupled miss"
        );
        assert!(
            solve.free_tail_key.is_none(),
            "a failed column-coupled miss must not keep the previous free-tail key"
        );
        let (restored, hit) = model
            .scalar_free_tail_column_coupled(&u_good, 0, 0, &mut solve, &mut woodbury)
            .expect("the later column-coupled projection computes");
        assert!(!hit, "the later column-coupled projection must recompute");
        assert_eq!(restored, initial);
        assert_vector_bits_equal(solve.tail_rhs(), &tail_rhs, "column tail_rhs");
        assert_vector_bits_equal(solve.gain(), &gain, "column gain");
        assert_vector_bits_equal(solve.d_agg(), &d_agg, "column d_agg");
    }
}
