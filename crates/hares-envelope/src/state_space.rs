//! State-space representation with ZOH discretization and semi-implicit coupling support.

use nalgebra::linalg::LU;
use nalgebra::{Complex, DMatrix, DVector, Dyn};
use thiserror::Error;

const RCOND_THRESHOLD: f64 = 1.0e-12;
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
/// is that conductance at the construction-time operating density; the
/// per-step semi-implicit coupling subtracts it from the step's total airflow
/// conductance so only the residual (the density's ratio and the infiltration
/// and natural-ventilation shares) rides the diagonal correction.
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
    /// The flow's sensible conductance at the construction-time operating
    /// density [W/K]: `ρ_nom · flow · cp` (times the balanced-recovery's
    /// sensible factor when one is configured).
    pub forced_conductance_w_k: f64,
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

/// Discrete-time state-space model (ZOH base step) with per-step diagonal couplings.
///
/// The step is `x[k+1] = N·x[k] + B_eff·u[k]`. For `from_continuous`:
/// N = A_d = expm(A_c·dt), B_eff = B_d = A_c⁻¹·(A_d − I)·B_c. For
/// `from_discrete`: N and B_eff are caller-supplied.
///
/// The coupled step applies the per-step diagonal couplings in closed form:
/// `(I + D)·x = b` ⇒ `x[i] = b[i]` for uncoupled rows,
/// `x[i] = b[i] / (1 + d_i)` for coupled rows.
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
    /// Precomputed `N·0`: the zero-operand state product of the immutable
    /// `n_mat`. The coupled balance decomposition's affine term and its
    /// state-zero variants reuse it in place of a per-call dense product.
    /// The value is the same `mul_to` the dense path computes from the same
    /// immutable matrix, so reuse is bitwise identical.
    n_zero: DVector<f64>,
    /// Precomputed `B·0`: the zero-operand input product of the immutable
    /// `b_eff`. See `n_zero`.
    b_zero: DVector<f64>,
    /// Whether adding `b_zero` reproduces the dense `B·0` accumulation.
    /// Non-finite matrices require the original operation order, and an empty
    /// input matrix's dense product scales the destination by one instead.
    b_zero_reusable: bool,
    /// Construction-time zero input for the allocation-free dense fallback.
    u_zero: DVector<f64>,
}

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

/// Split representation of a step's coupling list: the full `(state_idx, d,
/// forcing)` slice alongside the sparse `(state_idx, d)` subset carrying
/// non-zero diagonal damping.
#[derive(Clone, Copy)]
pub(crate) struct SplitCouplings<'a> {
    pub(crate) d: &'a [(usize, f64)],
    pub(crate) all: &'a [(usize, f64, f64)],
}

/// Persistent scratch for the scalar ideal-input solves
/// ([`StateSpaceModel::solve_for_output_input`],
/// [`StateSpaceModel::solve_for_input`],
/// [`StateSpaceModel::solve_for_scalar_input_identity_coupled`]), split into
/// the step-shared prefix (`fill_shared_prefix`) and the
/// per-call target-dependent tail (the `solve_*_tail` methods).
///
/// Sized once to the state dimension and reused across calls so a hot loop
/// that solves every step performs no heap allocation. The solver's owned
/// scratch must not be shared across threads; each concurrent caller passes
/// its own.
#[derive(Debug, Clone)]
pub struct SolveScratch {
    /// Receives `N·x`: the shared per-step prefix.
    n_x: DVector<f64>,
    /// Receives `B_eff·u`: the shared per-step prefix.
    b_u: DVector<f64>,
    /// Receives the shared per-step prefix `N·x + B_eff·u`: the fixed-input
    /// RHS before the target-dependent tail. The tails must not write it:
    /// they copy it into `tail_rhs` first, so the prefix survives across the
    /// step's calls.
    rhs: DVector<f64>,
    /// Per-call copy of the shared `rhs`: the target-dependent tail (the
    /// `b_col·u_i` subtraction, the couplings, the divisions) runs here so
    /// the shared `rhs` is left untouched.
    tail_rhs: DVector<f64>,
    /// Receives the effective-gain column of the identity-coupled solve.
    gain: DVector<f64>,
    /// Receives the aggregated diagonal damping per state index.
    d_agg: DVector<f64>,
}

impl SolveScratch {
    /// Scratch sized for a model with `state_dim` state variables.
    #[must_use]
    pub fn new(state_dim: usize) -> Self {
        Self {
            n_x: DVector::zeros(state_dim),
            b_u: DVector::zeros(state_dim),
            rhs: DVector::zeros(state_dim),
            tail_rhs: DVector::zeros(state_dim),
            gain: DVector::zeros(state_dim),
            d_agg: DVector::zeros(state_dim),
        }
    }

    /// The cached `N·x` shared-prefix half, filled by
    /// [`StateSpaceModel::fill_n_x`] or [`StateSpaceModel::fill_shared_prefix`].
    /// The step and balance paths read it here so one state product serves the
    /// whole step.
    #[must_use]
    pub(crate) fn n_x(&self) -> &DVector<f64> {
        &self.n_x
    }

    /// The cached `N·x + B_eff·u` shared prefix, filled by
    /// [`StateSpaceModel::fill_shared_prefix`] or
    /// [`StateSpaceModel::fill_shared_prefix_from_nx`].
    #[must_use]
    pub(crate) fn rhs(&self) -> &DVector<f64> {
        &self.rhs
    }

    /// The per-call fixed-input next-state reference produced by the most
    /// recent `solve_uncoupled_tail` or `solve_identity_coupled_tail` call.
    #[must_use]
    pub(crate) fn tail_rhs(&self) -> &DVector<f64> {
        &self.tail_rhs
    }

    /// The per-state effective gain column `(I + D)⁻¹·b_col` produced by the
    /// most recent `solve_identity_coupled_tail` call.
    #[must_use]
    pub(crate) fn gain(&self) -> &DVector<f64> {
        &self.gain
    }

    /// The per-state aggregated diagonal damping produced by the most recent
    /// `solve_identity_coupled_tail` call.
    #[must_use]
    pub(crate) fn d_agg(&self) -> &DVector<f64> {
        &self.d_agg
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
    /// The step is `x[k+1] = A_d·x + B_d·u`.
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
    /// Discrete path: solves `(I - N)·x = B_eff·u`.
    /// Returns None if the system matrix is singular (e.g., integrating
    /// system) or if the LU solve yields a non-finite entry (a subnormal
    /// pivot can overflow the triangular back-substitution without the
    /// factorization reporting singularity).
    pub fn steady_state(&self, u: &DVector<f64>) -> Option<DVector<f64>> {
        if let (Some(a_c), Some(b_c)) = (&self.a_c, &self.b_c) {
            let rhs = -(b_c * u);
            a_c.clone()
                .lu()
                .solve(&rhs)
                .filter(|x| x.iter().all(|v| v.is_finite()))
        } else {
            // This branch is only correct when n_mat = A_d (from_discrete path).
            // For from_continuous models, a_c/b_c are always Some and the branch above handles it.
            debug_assert!(
                self.a_c.is_none(),
                "discrete steady_state branch reached with a_c present"
            );
            let n = self.state_dim();
            let eye = DMatrix::<f64>::identity(n, n);
            let lhs = eye - &self.n_mat;
            let rhs = &self.b_eff * u;
            lhs.lu()
                .solve(&rhs)
                .filter(|x| x.iter().all(|v| v.is_finite()))
        }
    }

    /// Constructs from continuous A_c, B_c using ZOH (matrix exponential) discretization.
    ///
    /// ZOH is unconditionally stable and matches OCHRE's approach. The step becomes:
    /// `x[k+1] = A_d·x[k] + B_d·u[k]`. Semi-implicit infiltration coupling enters
    /// through the per-step coupling API.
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

        let (a_d, b_d) = discretize_auto(a_c, b_c, dt)?;

        // Stability check on discrete A_d.
        //
        // Tiered approach:
        //   1. Fast Gershgorin pass (O(n²)) for the common stable case.
        //   2. Singular A_c exemption: ZOH maps a singular A_c's zero pole
        //      to a discrete eigenvalue at exactly |λ|=1; the explicit step
        //      x[k+1] = N·x[k] + B_eff·u[k] amplifies each mode by its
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
        buf.gemv(1.0, &self.n_mat, x, 0.0); // buf = N·x
        buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff·u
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
    /// Full computation: fills the step-shared prefix into `scratch` (see
    /// `fill_shared_prefix`) and runs the target-dependent tail. A
    /// caller solving several targets against one `(x, u)` pair can fill the
    /// prefix once with `fill_shared_prefix` and call
    /// `solve_uncoupled_tail` per target instead.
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

    /// Builds the coupled RHS into `buf`: `(N - D)·x + B_eff·u + f`.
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
        buf.gemv(1.0, &self.n_mat, x, 0.0); // buf = N·x
        for &(idx, d, _) in couplings {
            debug_assert!(idx < self.state_dim(), "coupling index {idx} out of bounds");
            buf[idx] -= d * x[idx]; // subtract D·x from explicit half
        }
        buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff·u
        for &(idx, _, forcing) in couplings {
            buf[idx] += forcing; // add forcing
        }
    }

    /// Builds the coupled RHS from an already-computed state product `n_x =
    /// N·x` and, when `u` is `Some`, an input product computed into `buf`.
    /// When `u` is `None` the zero-input product comes from the cached-or-
    /// dense mechanism below. When `x` is `None` the coupling subtraction is
    /// `d * 0.0`, reproducing the original zero operand's sign.
    ///
    /// `buf = n_x - D·x + b_u + f`, bitwise identical to
    /// `build_coupled_rhs`, including signed zeros and NaN payloads. The
    /// step and balance paths use it to share one `N·x` across the whole
    /// coupled step.
    fn build_coupled_rhs_from_products(
        &self,
        x: Option<&DVector<f64>>,
        n_x: &DVector<f64>,
        u: Option<&DVector<f64>>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        buf.copy_from(n_x);
        {
            let buf_slice = buf.as_mut_slice();
            if let Some(x) = x {
                let x_slice = x.as_slice();
                for &(idx, d, _) in couplings {
                    debug_assert!(idx < buf_slice.len(), "coupling index {idx} out of bounds");
                    if d.to_bits() != 0 {
                        buf_slice[idx] -= d * x_slice[idx];
                    }
                }
            } else {
                for &(idx, d, _) in couplings {
                    debug_assert!(idx < buf_slice.len(), "coupling index {idx} out of bounds");
                    if d.to_bits() != 0 {
                        buf_slice[idx] -= d * 0.0;
                    }
                }
            }
        }
        match u {
            Some(u) => {
                buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff·u
            }
            None => self.add_b_zero_into(buf),
        }
        let buf_slice = buf.as_mut_slice();
        for &(idx, _, forcing) in couplings {
            buf_slice[idx] += forcing; // add forcing
        }
    }

    /// Same as [`Self::build_coupled_rhs_from_products`], reading the non-zero
    /// diagonal damping terms from `couplings.d` so the `-D·x` pass visits
    /// only the sparse damped rows rather than every zero-damping forcing row.
    fn build_coupled_rhs_split_from_products(
        &self,
        x: Option<&DVector<f64>>,
        n_x: &DVector<f64>,
        u: Option<&DVector<f64>>,
        buf: &mut DVector<f64>,
        couplings: SplitCouplings<'_>,
    ) {
        buf.copy_from(n_x);
        {
            let buf_slice = buf.as_mut_slice();
            if let Some(x) = x {
                let x_slice = x.as_slice();
                for &(idx, d) in couplings.d {
                    debug_assert!(idx < buf_slice.len(), "coupling index {idx} out of bounds");
                    buf_slice[idx] -= d * x_slice[idx];
                }
            } else {
                for &(idx, d) in couplings.d {
                    debug_assert!(idx < buf_slice.len(), "coupling index {idx} out of bounds");
                    buf_slice[idx] -= d * 0.0;
                }
            }
        }
        match u {
            Some(u) => {
                buf.gemv(1.0, &self.b_eff, u, 1.0); // buf += B_eff·u
            }
            None => self.add_b_zero_into(buf),
        }
        let buf_slice = buf.as_mut_slice();
        for &(idx, _, forcing) in couplings.all {
            buf_slice[idx] += forcing; // add forcing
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

    /// Coupled RHS for a zero state and zero input: `N·0 + B·0 + f` with the
    /// `-D·0` coupling subtraction. Reuses the construction-time `N·0` and
    /// the cached-or-dense zero-input product.
    #[cfg(test)]
    pub(crate) fn build_coupled_rhs_zero(
        &self,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
    ) {
        self.build_coupled_rhs_from_products(None, &self.n_zero, None, buf, couplings);
    }

    /// Coupled RHS for a zero state and the given input: `N·0 + B_eff·u + f`
    /// with the `-D·0` coupling subtraction. Reuses the construction-time
    /// `N·0` and computes only `B_eff·u`.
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
    /// already-computed `n_x = N·x`: `n_x - D·x + B·0 + f`. A finite,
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
    /// `n_x = N·x`: `n_x - D·x + B_eff·u + f`. This is the coupled step's RHS
    /// build; the balance decomposition then reuses the same `n_x`.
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

    pub(crate) fn build_coupled_rhs_zero_split(
        &self,
        buf: &mut DVector<f64>,
        couplings: SplitCouplings<'_>,
    ) {
        self.build_coupled_rhs_split_from_products(None, &self.n_zero, None, buf, couplings);
    }

    pub(crate) fn build_coupled_rhs_u_only_split(
        &self,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: SplitCouplings<'_>,
    ) {
        self.build_coupled_rhs_split_from_products(None, &self.n_zero, Some(u), buf, couplings);
    }

    pub(crate) fn build_coupled_rhs_from_nx_u_zero_split(
        &self,
        x: &DVector<f64>,
        n_x: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: SplitCouplings<'_>,
    ) {
        self.build_coupled_rhs_split_from_products(Some(x), n_x, None, buf, couplings);
    }

    /// Uncoupled step for a zero state and the given input: `N·0 + B_eff·u`.
    /// Reuses the construction-time `N·0` and computes only `B_eff·u`.
    pub(crate) fn step_u_only_into(&self, u: &DVector<f64>, buf: &mut DVector<f64>) {
        buf.copy_from(&self.n_zero);
        buf.gemv(1.0, &self.b_eff, u, 1.0);
    }

    /// Uncoupled step for the given state and a zero input, reusing an
    /// already-computed `n_x = N·x`: `n_x + B·0`. The zero-input product uses
    /// the same cached-or-dense mechanism as the coupled RHS helpers.
    pub(crate) fn step_from_nx_u_zero_into(&self, n_x: &DVector<f64>, buf: &mut DVector<f64>) {
        buf.copy_from(n_x);
        self.add_b_zero_into(buf);
    }

    /// Uncoupled step for the given state and input, reusing an already
    /// computed `n_x = N·x`: `n_x + B_eff·u`. This is the uncoupled step's
    /// state advance; the balance decomposition then reuses the same `n_x`.
    pub(crate) fn step_from_nx_into(
        &self,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
    ) {
        buf.copy_from(n_x);
        buf.gemv(1.0, &self.b_eff, u, 1.0);
    }

    /// Fills `scratch.n_x` with this model's `N·x`. The step reuses the
    /// ideal-capacity solve's fill when the active model and state are
    /// unchanged; otherwise it refills through here.
    pub(crate) fn fill_n_x(&self, x: &DVector<f64>, scratch: &mut SolveScratch) {
        self.n_mat.mul_to(x, &mut scratch.n_x);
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

    /// Same as [`Self::step_with_identity_coupling_into_scratch`] but reuses
    /// an already-computed `n_x = N·x` instead of recomputing the state
    /// product. The step and the balance decomposition then share one
    /// `N·x` per coupled step; `n_x` must be this model's `N·x`.
    pub(crate) fn step_with_identity_coupling_from_nx_into_scratch(
        &self,
        x: &DVector<f64>,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
        d_agg: &mut [f64],
    ) {
        self.build_coupled_rhs_from_nx(x, n_x, u, buf, couplings);
        self.apply_identity_coupling_divide(buf, couplings, d_agg);
    }

    pub(crate) fn step_with_identity_coupling_from_nx_split_into_scratch(
        &self,
        x: &DVector<f64>,
        n_x: &DVector<f64>,
        u: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: SplitCouplings<'_>,
        d_agg: &mut [f64],
    ) {
        self.build_coupled_rhs_split_from_products(Some(x), n_x, Some(u), buf, couplings);
        self.apply_identity_coupling_divide_split(buf, couplings.d, d_agg);
    }

    fn apply_identity_coupling_divide_split(
        &self,
        buf: &mut DVector<f64>,
        d_couplings: &[(usize, f64)],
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
        for &(idx, d_diag) in d_couplings {
            debug_assert!(idx < n, "coupling index {idx} out of bounds");
            d_agg[idx] += d_diag;
        }
        let buf_slice = buf.as_mut_slice();
        for i in 0..n {
            if d_agg[i] != 0.0 {
                buf_slice[i] /= 1.0 + d_agg[i];
            }
        }
    }

    /// Applies semi-implicit identity coupling to an already-computed uncoupled
    /// RHS `rhs = N·x + B_eff·u`, writing `(I + D)⁻¹·(rhs - D·x + f)` into
    /// `buf` and the aggregated damping diagonal into `d_agg`.
    pub(crate) fn step_with_identity_coupling_from_rhs_into_scratch(
        &self,
        x: &DVector<f64>,
        rhs: &DVector<f64>,
        buf: &mut DVector<f64>,
        couplings: &[(usize, f64, f64)],
        d_agg: &mut [f64],
    ) {
        buf.copy_from(rhs);
        for &(idx, d, forcing) in couplings {
            debug_assert!(idx < self.state_dim(), "coupling index {idx} out of bounds");
            buf[idx] -= d * x[idx];
            buf[idx] += forcing;
        }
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
            if d_diag.to_bits() != 0 {
                d_agg[idx] += d_diag;
            }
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
    ///   RHS uses (N - D)·x instead of N·x, plus forcing terms.
    ///   LHS solves (I + D)·x_next = rhs by closed-form diagonal scaling.
    ///
    /// `couplings` entries are `(state_idx, d_diag, forcing)` -- same format as
    /// `step_with_identity_coupling_into`.
    ///
    /// Zero allocation: every intermediate (`N·x`, `B_eff·u`, the RHS, the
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
    /// the 1×1 products are recomputed per target from inputs that are
    /// unchanged within the step. The copy is exact and the tail applies the
    /// same operations in the same order as the full solve, so the result is
    /// bitwise equal.
    pub(crate) fn solve_identity_coupled_tail(
        &self,
        x: &DVector<f64>,
        u: &DVector<f64>,
        target: ScalarSolveTarget,
        couplings: &[(usize, f64, f64)],
        scratch: &mut SolveScratch,
    ) -> Result<f64> {
        let ScalarSolveTarget {
            y_target,
            output_index,
            input_index,
        } = target;
        if output_index >= self.c.nrows() {
            return Err(StateSpaceError::OutputIndexOutOfBounds {
                output_index,
                output_dim: self.c.nrows(),
            });
        }
        if input_index >= self.b_eff.ncols() {
            return Err(StateSpaceError::InputIndexOutOfBounds {
                index: input_index,
                input_dim: self.b_eff.ncols(),
            });
        }

        let u_i_original = u[input_index];
        let n = self.state_dim();

        // Fixed-input RHS: the shared prefix minus the variable input's
        // contribution, computed on the per-call copy. The `mul_to`-produced
        // prefix is bitwise the numbers the full solve computes; the
        // elementwise subtraction reproduces `left + right - b_col·u_i`
        // operand for operand.
        scratch.tail_rhs.copy_from(&scratch.rhs);
        {
            let rhs = &mut scratch.tail_rhs;
            let b_col = self.b_eff.column(input_index);
            for i in 0..n {
                rhs[i] -= b_col[i] * u_i_original;
            }
        }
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

        // Closed-form solve: (I + D)⁻¹ · rhs_fixed
        for i in 0..n {
            if scratch.d_agg[i] != 0.0 {
                scratch.tail_rhs[i] /= 1.0 + scratch.d_agg[i];
            }
        }

        let effective_gain = self.identity_coupled_effective_gain(
            output_index,
            input_index,
            &scratch.d_agg,
            &mut scratch.gain,
        );

        let c_row = self.c.row(output_index);
        let d_row = self.d.row(output_index);
        let y_fixed =
            (c_row * &scratch.tail_rhs)[0] + (d_row * u)[0] - d_row[input_index] * u_i_original;

        if effective_gain.abs() <= ZERO_GAIN_EPSILON {
            return Err(StateSpaceError::ZeroEffectiveGain { input_index });
        }

        Ok((y_target - y_fixed) / effective_gain)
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

    /// Computes the step-shared prefix of the scalar ideal-input solves:
    /// `N·x` into `scratch.n_x`, `B_eff·u` into `scratch.b_u`, and their
    /// elementwise sum into `scratch.rhs`.
    ///
    /// The prefix depends only on the step's `x` and `u`, so a caller solving
    /// several targets against one `(x, u)` pair fills it once and runs only
    /// the target-dependent tails ([`Self::solve_uncoupled_tail`],
    /// [`Self::solve_identity_coupled_tail`]) afterwards. The `mul_to` calls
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

    /// Completes the shared prefix (`B_eff·u` and `rhs = n_x + b_u`) when
    /// `scratch.n_x` already holds this model's `N·x`.
    pub(crate) fn fill_shared_prefix_from_nx(&self, u: &DVector<f64>, scratch: &mut SolveScratch) {
        let n = self.state_dim();
        self.b_eff.mul_to(u, &mut scratch.b_u);
        let rhs = &mut scratch.rhs;
        rhs.copy_from(&scratch.n_x);
        for i in 0..n {
            rhs[i] += scratch.b_u[i];
        }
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
        if output_index >= self.c.nrows() {
            return Err(StateSpaceError::OutputIndexOutOfBounds {
                output_index,
                output_dim: self.c.nrows(),
            });
        }
        if input_index >= self.b_eff.ncols() {
            return Err(StateSpaceError::InputIndexOutOfBounds {
                index: input_index,
                input_dim: self.b_eff.ncols(),
            });
        }

        let u_i_original = u[input_index];
        let n = self.state_dim();

        // Fixed-input RHS: the shared prefix minus the variable input's
        // contribution, computed on the per-call copy. The `mul_to`-produced
        // prefix is bitwise the numbers the full solve computes; the
        // elementwise subtraction reproduces `left + right - b_col·u_i`
        // operand for operand.
        scratch.tail_rhs.copy_from(&scratch.rhs);
        {
            let rhs = &mut scratch.tail_rhs;
            let b_col = self.b_eff.column(input_index);
            for i in 0..n {
                rhs[i] -= b_col[i] * u_i_original;
            }
        }

        // Gain: how much does x_next change per unit of u[input_index]?
        // The uncoupled solve divides nothing, so the gain is the column
        // itself, read directly as a view.
        let g = self.b_eff.column(input_index);

        let c_row = self.c.row(output_index);
        let d_row = self.d.row(output_index);
        let y_fixed =
            (c_row * &scratch.tail_rhs)[0] + (d_row * u)[0] - d_row[input_index] * u_i_original;

        let effective_gain = (c_row * g)[0] + self.d[(output_index, input_index)];

        if effective_gain.abs() <= ZERO_GAIN_EPSILON {
            return Err(StateSpaceError::ZeroEffectiveGain { input_index });
        }

        Ok((y_target - y_fixed) / effective_gain)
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
        self.fill_shared_prefix(x, u, scratch);
        self.solve_uncoupled_tail(x, u, y_target, output_index, input_index, scratch)
    }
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
    /// `(N - D)·x + B_eff·u + f` and resolves both the state and the gain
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
    /// equilibrium `(I - N)·x - B_eff·u = 0` to a tight backward error.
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
    /// non-finite operands. The model's `N·0`/`B·0` are the same `mul_to` the
    /// dense path computes, so reuse cannot shift a bit.
    #[test]
    fn zero_operand_helpers_match_dense_path_bit_for_bit() {
        // Mixed-sign entries plus an all-negative row, so `N·0` and `B·0`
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
    /// one, preserving a negative zero. Adding the cached empty `B·0` must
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

    /// A non-finite matrix entry makes the precomputed `N·0`/`B·0`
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
        //   rhs = N·x + B_eff·u, then for each coupling subtract d·x[idx] and add f.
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
}
