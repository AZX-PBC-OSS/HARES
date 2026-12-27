//! Allocation-free safeguarded Newton root-finding for scalar equations.
//!
//! The kernel combines an analytic Newton step with a sign-change bracket:
//! every iterate is kept strictly inside a bracket whose endpoints straddle
//! the root, so the solve cannot leave the interval or diverge. When the
//! Newton step is unusable (a zero, non-finite, or out-of-bracket step) the
//! kernel falls back to the bracket midpoint, which is plain bisection.
//!
//! The residual closure returns both the residual and its analytic
//! derivative, so no finite-difference perturbation is needed and the
//! iteration stays allocation-free.

/// One evaluation of a scalar residual and its analytic derivative.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSample {
    /// Residual `f(x)`; the root is where this is zero.
    pub residual: f64,
    /// Analytic derivative `f'(x)`.
    pub derivative: f64,
}

/// A certified solve outcome from [`safeguarded_newton_with_stats`] or
/// [`safeguarded_newton_with_stats_early_certification`].
///
/// `root` is the returned iterate. `iterations` counts the loop iterations
/// (and therefore interior residual evaluations) performed after the endpoint
/// check. `bracket_width` is the final sign-change bracket width in the same
/// units as `x`; an exact zero residual reports `0.0`. `residual` is the
/// returned root's residual `f(root)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSolveOutcome {
    /// The certified root estimate.
    pub root: f64,
    /// Loop iterations executed after the initial endpoint evaluation.
    pub iterations: u32,
    /// Final certified bracket width (`0.0` for an exact zero root).
    pub bracket_width: f64,
    /// Residual `f(root)` at the returned root.
    pub residual: f64,
}

/// Failure modes of [`safeguarded_newton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScalarSolveError {
    /// The bracket or tolerance is malformed: non-finite or `lo > hi`
    /// bounds, or a non-finite or non-positive `x_tol`.
    InvalidBracket,
    /// An evaluation returned a non-finite residual.
    NonFiniteEvaluation,
    /// The endpoint residuals share a sign, so no root is bracketed.
    NoSignChange,
    /// The iteration budget was exhausted before the tolerance was met.
    IterationLimit,
}

impl core::fmt::Display for ScalarSolveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidBracket => write!(f, "invalid bracket or tolerance"),
            Self::NonFiniteEvaluation => write!(f, "non-finite residual evaluation"),
            Self::NoSignChange => write!(f, "bracket endpoints do not straddle a root"),
            Self::IterationLimit => write!(f, "iteration limit reached before convergence"),
        }
    }
}

impl std::error::Error for ScalarSolveError {}

/// One residual-only bracket endpoint evaluation with caller context.
///
/// The endpoint hook exists so hot-loop callers can validate the bracket
/// without paying derivative arithmetic at `lo` and `hi`; the context travels
/// with the sample for error and outcome diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarEndpointSample<C> {
    /// Residual `f(x)`; the bracket straddles a root when the endpoint
    /// residuals have opposite nonzero signs.
    pub residual: f64,
    /// Caller context associated with this endpoint evaluation.
    pub context: C,
}

/// One interior safeguarded-Newton evaluation with caller context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSampleWithContext<C> {
    /// Residual `f(x)`; the root is where this is zero.
    pub residual: f64,
    /// Analytic derivative `f'(x)`.
    pub derivative: f64,
    /// Caller context associated with this evaluation.
    pub context: C,
}

/// A certified solve outcome carrying the returned endpoint's context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSolveOutcomeWithContext<C> {
    /// Certified root, iterations, bracket width, and residual.
    pub outcome: ScalarSolveOutcome,
    /// Context from the evaluation that produced the returned root.
    pub context: C,
}

/// A failed solve carrying the context of the failing or last evaluated
/// sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScalarSolveErrorWithContext<C> {
    /// Underlying solver failure mode.
    pub error: ScalarSolveError,
    /// Context of the failing sample, or the smaller-residual bracket endpoint
    /// when no sample failed evaluation; `None` before any evaluation.
    pub last_context: Option<C>,
}

/// Formats only the underlying [`ScalarSolveError`]; callers that need the
/// carried context should include [`ScalarSolveErrorWithContext::last_context`]
/// in their diagnostic.
impl<C> core::fmt::Display for ScalarSolveErrorWithContext<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.error, f)
    }
}

impl<C: core::fmt::Debug> std::error::Error for ScalarSolveErrorWithContext<C> {}

fn bracket_midpoint(lo: f64, hi: f64) -> f64 {
    // Preserve direct-sum rounding on ordinary brackets; the standard
    // midpoint handles a sum that overflows.
    let sum = lo + hi;
    if sum.is_finite() {
        0.5 * sum
    } else {
        lo.midpoint(hi)
    }
}

/// Maximum consecutive iterations without halving the bracket before forcing
/// bisection to guarantee geometric progress.
const MAX_NON_HALVING_ITERS: u32 = 10;

/// Solve `f(x) = 0` on the bracket `[lo, hi]` with a safeguarded Newton
/// iteration.
///
/// `initial` seeds the first Newton step when it lies strictly inside the
/// bracket; otherwise the midpoint is used. Each iteration evaluates the
/// current estimate, narrows the sign-change bracket to the side that still
/// straddles the root, and takes a Newton step when it lands strictly inside
/// the updated bracket and continues to contract. When a Newton step is
/// sub-ULP (`x - dx == x`), or stalls while already within `0.5 * x_tol`, the
/// kernel takes a certification step of `0.5 * x_tol` (or one ULP) across the
/// root to enclose it within `x_tol` in a single extra evaluation on one-sided
/// convex or concave curves.
/// When a Newton step is unusable, fails to contract, fails a certification
/// step, or leaves the bracket un-halved across consecutive iterations, the
/// kernel falls back to bisection with backoff so worst-case progress remains
/// geometric even on multiple roots or noisy residuals. The solve stops only
/// on a certified condition: an exact zero, `hi - lo <= x_tol`, or adjacent
/// representable floats (returning the endpoint with the smaller residual
/// magnitude). If `max_iter` is too small to certify the bracket, the solve
/// fails closed with [`ScalarSolveError::IterationLimit`] rather than
/// returning an uncertified iterate.
///
/// # Errors
///
/// [`ScalarSolveError::InvalidBracket`] when `lo`/`hi` are non-finite, `lo > hi`,
/// or `x_tol` is non-finite or non-positive; [`ScalarSolveError::NonFiniteEvaluation`]
/// when a residual is non-finite; [`ScalarSolveError::NoSignChange`] when the
/// endpoints share a sign; and [`ScalarSolveError::IterationLimit`] when
/// `max_iter` is exhausted.
#[inline]
pub fn safeguarded_newton<F>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval: F,
) -> Result<f64, ScalarSolveError>
where
    F: Fn(f64) -> ScalarSample,
{
    safeguarded_newton_legacy::<F, false>(lo, hi, initial, x_tol, max_iter, eval)
        .map(|outcome| outcome.root)
}

/// [`safeguarded_newton`] returning iteration count and the certified bracket
/// width and residual alongside the root.
///
/// The root is bit-for-bit identical to [`safeguarded_newton`]: both call the
/// polishing kernel. The signature stays allocation-free and keeps the same
/// convergence and failure contract.
///
/// # Errors
///
/// Same as [`safeguarded_newton`]: [`ScalarSolveError::InvalidBracket`],
/// [`ScalarSolveError::NonFiniteEvaluation`],
/// [`ScalarSolveError::NoSignChange`], or [`ScalarSolveError::IterationLimit`].
#[inline]
pub fn safeguarded_newton_with_stats<F>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval: F,
) -> Result<ScalarSolveOutcome, ScalarSolveError>
where
    F: Fn(f64) -> ScalarSample,
{
    safeguarded_newton_legacy::<F, false>(lo, hi, initial, x_tol, max_iter, eval)
}

/// [`safeguarded_newton_with_stats`] with early interior bracket certification.
///
/// When a Newton step already falls within `0.5 * x_tol` of the estimate, this
/// variant takes the certification step immediately instead of waiting for a
/// sub-ULP Newton step or a stall. Warm-started callers use it to close a
/// near-root solve in one extra evaluation; the result obeys the same
/// `x_tol` bracket certificate and failure contract as [`safeguarded_newton`].
///
/// # Errors
///
/// Same as [`safeguarded_newton`]: [`ScalarSolveError::InvalidBracket`],
/// [`ScalarSolveError::NonFiniteEvaluation`],
/// [`ScalarSolveError::NoSignChange`], or [`ScalarSolveError::IterationLimit`].
#[inline]
pub fn safeguarded_newton_with_stats_early_certification<F>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval: F,
) -> Result<ScalarSolveOutcome, ScalarSolveError>
where
    F: Fn(f64) -> ScalarSample,
{
    safeguarded_newton_legacy::<F, true>(lo, hi, initial, x_tol, max_iter, eval)
}

/// [`safeguarded_newton_with_stats_early_certification`] carrying caller context
/// from separate residual-only endpoint and derivative-carrying interior hooks.
///
/// `eval_endpoint` runs once for each initial bracket endpoint so a hot-loop
/// caller can validate the bracket without derivative arithmetic there;
/// `eval_interior` runs for every loop iterate. Each hook returns a `Copy`
/// context value: the outcome carries the context of the endpoint (or
/// exact-zero iterate) that produced the returned root, and a failure carries
/// the failing sample's context or the smaller-residual endpoint's context.
///
/// # Errors
///
/// Same as [`safeguarded_newton`], wrapped in [`ScalarSolveErrorWithContext`].
#[inline(always)]
pub fn safeguarded_newton_with_context_early_certification<FE, FI, C>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval_endpoint: FE,
    eval_interior: FI,
) -> Result<ScalarSolveOutcomeWithContext<C>, ScalarSolveErrorWithContext<C>>
where
    FE: Fn(f64) -> ScalarEndpointSample<C>,
    FI: Fn(f64) -> ScalarSampleWithContext<C>,
    C: Copy,
{
    safeguarded_newton_impl::<FE, FI, C, true>(
        lo,
        hi,
        initial,
        x_tol,
        max_iter,
        eval_endpoint,
        eval_interior,
    )
}

#[inline]
fn safeguarded_newton_legacy<F, const EARLY_CERTIFICATION: bool>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval: F,
) -> Result<ScalarSolveOutcome, ScalarSolveError>
where
    F: Fn(f64) -> ScalarSample,
{
    safeguarded_newton_impl::<_, _, (), EARLY_CERTIFICATION>(
        lo,
        hi,
        initial,
        x_tol,
        max_iter,
        |x| {
            let sample = eval(x);
            ScalarEndpointSample {
                residual: sample.residual,
                context: (),
            }
        },
        |x| {
            let sample = eval(x);
            ScalarSampleWithContext {
                residual: sample.residual,
                derivative: sample.derivative,
                context: (),
            }
        },
    )
    .map(|outcome| outcome.outcome)
    .map_err(|err| err.error)
}

/// One bracket endpoint's residual and caller context.
#[derive(Clone, Copy)]
struct BracketEnd<C> {
    residual: f64,
    context: C,
}

#[inline]
fn safeguarded_newton_impl<FE, FI, C, const EARLY_CERTIFICATION: bool>(
    lo: f64,
    hi: f64,
    initial: f64,
    x_tol: f64,
    max_iter: u32,
    eval_endpoint: FE,
    eval_interior: FI,
) -> Result<ScalarSolveOutcomeWithContext<C>, ScalarSolveErrorWithContext<C>>
where
    FE: Fn(f64) -> ScalarEndpointSample<C>,
    FI: Fn(f64) -> ScalarSampleWithContext<C>,
    C: Copy,
{
    if !lo.is_finite() || !hi.is_finite() || lo > hi || !x_tol.is_finite() || x_tol <= 0.0 {
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::InvalidBracket,
            last_context: None,
        });
    }

    let mut lo = lo;
    let mut hi = hi;
    let endpoint_lo = eval_endpoint(lo);
    if !endpoint_lo.residual.is_finite() {
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::NonFiniteEvaluation,
            last_context: Some(endpoint_lo.context),
        });
    }
    let endpoint_hi = eval_endpoint(hi);
    if !endpoint_hi.residual.is_finite() {
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::NonFiniteEvaluation,
            last_context: Some(endpoint_hi.context),
        });
    }
    let mut f_lo = BracketEnd {
        residual: endpoint_lo.residual,
        context: endpoint_lo.context,
    };
    let mut f_hi = BracketEnd {
        residual: endpoint_hi.residual,
        context: endpoint_hi.context,
    };
    if f_lo.residual == 0.0 {
        return Ok(ScalarSolveOutcomeWithContext {
            outcome: ScalarSolveOutcome {
                root: lo,
                iterations: 0,
                bracket_width: 0.0,
                residual: 0.0,
            },
            context: f_lo.context,
        });
    }
    if f_hi.residual == 0.0 {
        return Ok(ScalarSolveOutcomeWithContext {
            outcome: ScalarSolveOutcome {
                root: hi,
                iterations: 0,
                bracket_width: 0.0,
                residual: 0.0,
            },
            context: f_hi.context,
        });
    }
    // Compare signs directly rather than the product: `f_lo * f_hi` can
    // overflow to infinity or underflow to zero for extreme residuals.
    if (f_lo.residual < 0.0) == (f_hi.residual < 0.0) {
        let last_context = if f_lo.residual.abs() <= f_hi.residual.abs() {
            f_lo.context
        } else {
            f_hi.context
        };
        return Err(ScalarSolveErrorWithContext {
            error: ScalarSolveError::NoSignChange,
            last_context: Some(last_context),
        });
    }

    let mut x = if initial.is_finite() && initial > lo && initial < hi {
        initial
    } else {
        bracket_midpoint(lo, hi)
    };
    let mut prev_step = f64::INFINITY;
    let mut prev_prev_step = f64::INFINITY;
    let mut slow_steps: u32 = 0;
    let mut linear_steps: u32 = 0;
    let mut last_was_cert_step = false;
    let mut last_was_forced_bisect = false;
    let mut stagnations: u32 = 0;
    let mut bisect_remaining: u32 = 0;
    let mut ref_width = hi - lo;
    let mut iters_since_halving: u32 = 0;
    let mut iterations: u32 = 0;

    let bracketed =
        |lo: f64, f_lo: BracketEnd<C>, hi: f64, f_hi: BracketEnd<C>, iterations: u32| {
            if !f_lo.residual.is_finite() {
                return Err(ScalarSolveErrorWithContext {
                    error: ScalarSolveError::NonFiniteEvaluation,
                    last_context: Some(f_lo.context),
                });
            }
            if !f_hi.residual.is_finite() {
                return Err(ScalarSolveErrorWithContext {
                    error: ScalarSolveError::NonFiniteEvaluation,
                    last_context: Some(f_hi.context),
                });
            }
            if (f_lo.residual < 0.0) == (f_hi.residual < 0.0) {
                let last_context = if f_lo.residual.abs() <= f_hi.residual.abs() {
                    f_lo.context
                } else {
                    f_hi.context
                };
                return Err(ScalarSolveErrorWithContext {
                    error: ScalarSolveError::NoSignChange,
                    last_context: Some(last_context),
                });
            }
            let (root, residual, context) = if f_lo.residual.abs() <= f_hi.residual.abs() {
                (lo, f_lo.residual, f_lo.context)
            } else {
                (hi, f_hi.residual, f_hi.context)
            };
            Ok(ScalarSolveOutcomeWithContext {
                outcome: ScalarSolveOutcome {
                    root,
                    iterations,
                    bracket_width: hi - lo,
                    residual,
                },
                context,
            })
        };

    for _ in 0..max_iter {
        if hi - lo <= x_tol || hi <= lo.next_up() {
            return bracketed(lo, f_lo, hi, f_hi, iterations);
        }

        iterations = iterations.saturating_add(1);
        let f_x = eval_interior(x);
        if !f_x.residual.is_finite() {
            return Err(ScalarSolveErrorWithContext {
                error: ScalarSolveError::NonFiniteEvaluation,
                last_context: Some(f_x.context),
            });
        }
        if f_x.residual == 0.0 {
            return Ok(ScalarSolveOutcomeWithContext {
                outcome: ScalarSolveOutcome {
                    root: x,
                    iterations,
                    bracket_width: 0.0,
                    residual: 0.0,
                },
                context: f_x.context,
            });
        }

        let updated_lo = (f_x.residual < 0.0) == (f_lo.residual < 0.0);
        let bracket_end = BracketEnd {
            residual: f_x.residual,
            context: f_x.context,
        };
        if updated_lo {
            lo = x;
            f_lo = bracket_end;
        } else {
            hi = x;
            f_hi = bracket_end;
        }

        let width = hi - lo;
        if width <= x_tol || hi <= lo.next_up() {
            return bracketed(lo, f_lo, hi, f_hi, iterations);
        }

        if width <= 0.5 * ref_width {
            ref_width = width;
            iters_since_halving = 0;
            if !last_was_forced_bisect && slow_steps == 0 && linear_steps == 0 {
                stagnations = 0;
            }
        } else {
            iters_since_halving += 1;
        }

        if bisect_remaining > 0 {
            bisect_remaining -= 1;
            last_was_cert_step = false;
            last_was_forced_bisect = true;
            prev_prev_step = f64::INFINITY;
            prev_step = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = bracket_midpoint(lo, hi);
            continue;
        }

        // A certification step that did not cross the root means the step
        // estimate was optimistic (for example near a multiple root); force
        // bisection rather than creeping by half-tolerance increments.
        if last_was_cert_step {
            last_was_cert_step = false;
            last_was_forced_bisect = true;
            stagnations = stagnations.saturating_add(1);
            bisect_remaining = 1_u32 << (stagnations + 1).min(4);
            prev_prev_step = f64::INFINITY;
            prev_step = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = bracket_midpoint(lo, hi);
            continue;
        }

        let step = if f_x.derivative.is_finite() && f_x.derivative != 0.0 {
            f_x.residual / f_x.derivative
        } else {
            f64::NAN
        };
        let newton = x - step;
        let abs_step = step.abs();
        let half_tol = 0.5 * x_tol;
        let points_inward = step.is_finite() && if updated_lo { step <= 0.0 } else { step >= 0.0 };
        if abs_step > 0.5 * prev_prev_step {
            slow_steps += 1;
        } else {
            slow_steps = 0;
        }
        // Outside `0.5 * x_tol`, detect any linear contraction with ratio >= 0.5
        // (every multiple root m >= 2 has asymptotic Newton ratio (m - 1)/m >= 0.5,
        // including x^3 at 2/3 whose two-step ratio 4/9 falls below 0.5).
        if abs_step > half_tol && abs_step >= 0.5 * prev_step {
            linear_steps += 1;
        } else {
            linear_steps = 0;
        }
        let stalled = slow_steps >= 3 || iters_since_halving >= MAX_NON_HALVING_ITERS;

        // One-step interior bracket certification: once the Newton step reaches
        // machine precision (`newton == x`) or stalls while inside `0.5 * x_tol`
        // (residual noise floor), step `0.5 * x_tol` (at least 1 ULP) across
        // the root to certify a `<= x_tol` bracket in one evaluation without
        // stalling on one-sided curves or cutting off a polishing Newton step.
        // Warm-started callers opt into certifying as soon as the step is
        // inside `0.5 * x_tol`, closing the solve in one extra evaluation.
        let certify_now = if EARLY_CERTIFICATION {
            abs_step <= half_tol
        } else {
            newton == x || (abs_step <= half_tol && stalled)
        };
        if points_inward && certify_now {
            let cert_x = if updated_lo {
                (lo + half_tol).max(lo.next_up())
            } else {
                (hi - half_tol).min(hi.next_down())
            };
            if cert_x > lo && cert_x < hi {
                last_was_cert_step = true;
                last_was_forced_bisect = false;
                prev_prev_step = prev_step;
                prev_step = abs_step;
                x = cert_x;
            } else {
                last_was_cert_step = false;
                last_was_forced_bisect = false;
                prev_prev_step = f64::INFINITY;
                prev_step = f64::INFINITY;
                slow_steps = 0;
                linear_steps = 0;
                x = bracket_midpoint(lo, hi);
            }
            continue;
        }

        if !newton.is_finite() || newton <= lo || newton >= hi {
            last_was_cert_step = false;
            last_was_forced_bisect = false;
            prev_prev_step = f64::INFINITY;
            prev_step = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = bracket_midpoint(lo, hi);
        } else if stalled || linear_steps >= 3 {
            last_was_cert_step = false;
            last_was_forced_bisect = true;
            stagnations = stagnations.saturating_add(1);
            bisect_remaining = 1_u32 << (stagnations + 1).min(4);
            prev_prev_step = f64::INFINITY;
            prev_step = f64::INFINITY;
            slow_steps = 0;
            linear_steps = 0;
            x = bracket_midpoint(lo, hi);
        } else {
            last_was_cert_step = false;
            last_was_forced_bisect = false;
            prev_prev_step = prev_step;
            prev_step = abs_step;
            x = newton;
        }
    }

    let last_context = if f_lo.residual.abs() <= f_hi.residual.abs() {
        f_lo.context
    } else {
        f_hi.context
    };
    Err(ScalarSolveErrorWithContext {
        error: ScalarSolveError::IterationLimit,
        last_context: Some(last_context),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(root: f64) -> impl Fn(f64) -> ScalarSample {
        move |x| ScalarSample {
            residual: x - root,
            derivative: 1.0,
        }
    }

    #[test]
    fn rejects_lo_greater_than_hi() {
        assert_eq!(
            safeguarded_newton(2.0, 1.0, 1.5, 1e-10, 64, linear(1.5)),
            Err(ScalarSolveError::InvalidBracket)
        );
    }

    #[test]
    fn rejects_non_finite_bounds() {
        for (lo, hi) in [
            (f64::NAN, 1.0),
            (0.0, f64::INFINITY),
            (f64::NEG_INFINITY, 1.0),
        ] {
            assert_eq!(
                safeguarded_newton(lo, hi, 0.5, 1e-10, 64, linear(0.5)),
                Err(ScalarSolveError::InvalidBracket)
            );
        }
    }

    #[test]
    fn rejects_invalid_tolerance() {
        for tolerance in [0.0, -1e-10, f64::NAN, f64::INFINITY] {
            assert_eq!(
                safeguarded_newton(0.0, 1.0, 0.5, tolerance, 64, linear(0.5)),
                Err(ScalarSolveError::InvalidBracket),
                "tolerance={tolerance}"
            );
        }
    }

    #[test]
    fn rejects_non_finite_evaluations() {
        let at_endpoint = |x: f64| ScalarSample {
            residual: if x > 0.5 { f64::NAN } else { x },
            derivative: 1.0,
        };
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, at_endpoint),
            Err(ScalarSolveError::NonFiniteEvaluation)
        );

        let at_interior = |x: f64| ScalarSample {
            residual: if x == 0.5 { f64::NAN } else { x - 0.25 },
            derivative: 1.0,
        };
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, at_interior),
            Err(ScalarSolveError::NonFiniteEvaluation)
        );
    }

    #[test]
    fn rejects_a_bracket_without_a_sign_change() {
        for residual in [1e200, -1e200] {
            let sample = |_: f64| ScalarSample {
                residual,
                derivative: 1.0,
            };
            assert_eq!(
                safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, sample),
                Err(ScalarSolveError::NoSignChange)
            );
        }
        // Opposite-sign residuals whose product underflows to zero must still
        // be recognized as bracketing a root.
        let tiny_opposite_signs = |x: f64| ScalarSample {
            residual: (x - 0.25) * 1e-200,
            derivative: 1e-200,
        };
        let root = safeguarded_newton(0.0, 1.0, 0.75, 1e-10, 64, tiny_opposite_signs).unwrap();
        assert!((root - 0.25).abs() <= 1e-10, "got {root}");
    }

    #[test]
    fn returns_an_exact_zero_endpoint() {
        let at_lo = |x: f64| ScalarSample {
            residual: x - 0.0,
            derivative: 1.0,
        };
        assert_eq!(safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, at_lo), Ok(0.0));

        let at_hi = |x: f64| ScalarSample {
            residual: x - 1.0,
            derivative: 1.0,
        };
        assert_eq!(safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, at_hi), Ok(1.0));
    }

    #[test]
    fn invalid_initial_guesses_fall_back_to_the_midpoint() {
        for initial in [f64::NAN, f64::INFINITY, -1.0, 2.0] {
            let root = safeguarded_newton(0.0, 1.0, initial, 1e-12, 64, linear(0.25)).unwrap();
            assert!(
                (root - 0.25).abs() <= 1e-12,
                "initial={initial}, got {root}"
            );
        }
    }

    #[test]
    fn falls_back_to_the_midpoint_on_a_non_finite_newton_step() {
        // The derivative is non-finite at the seed, so the first Newton step
        // is unusable and the kernel bisects; the root is still found.
        let sample = |x: f64| ScalarSample {
            residual: x - 2.0,
            derivative: 1.0 / (x - 1.0),
        };
        let root = safeguarded_newton(0.0, 4.0, 1.0, 1e-12, 64, sample).unwrap();
        assert!((root - 2.0).abs() <= 1e-10, "got {root}");
    }

    #[test]
    fn falls_back_to_the_midpoint_on_an_out_of_bracket_newton_step() {
        // A tiny derivative makes the Newton step jump far outside the
        // bracket, so the kernel bisects instead.
        let sample = |x: f64| ScalarSample {
            residual: x - 2.0,
            derivative: 0.001,
        };
        let root = safeguarded_newton(0.0, 4.0, 3.0, 1e-12, 64, sample).unwrap();
        assert!((root - 2.0).abs() <= 1e-10, "got {root}");
    }

    #[test]
    fn convex_simple_root_converges_in_few_evaluations() {
        // x^2 - 2 on [0, 2] is convex and has a simple root. The safeguarded
        // Newton steps narrow the bracket quickly, so the solve terminates in
        // a handful of evaluations rather than bisecting the full bracket.
        let evaluations = std::cell::Cell::new(0_u32);
        let sample = |x: f64| {
            evaluations.set(evaluations.get() + 1);
            ScalarSample {
                residual: x * x - 2.0,
                derivative: 2.0 * x,
            }
        };
        let root = safeguarded_newton(0.0, 2.0, 0.5, 1e-10, 64, sample).unwrap();
        assert!(
            (root - 2.0_f64.sqrt()).abs() <= 1e-10,
            "got {root}, expected {}",
            2.0_f64.sqrt()
        );
        assert!(
            evaluations.get() <= 10,
            "a simple root must terminate in few evaluations, used {}",
            evaluations.get()
        );
    }

    #[test]
    fn concave_simple_root_converges_in_few_evaluations() {
        let evaluations = std::cell::Cell::new(0_u32);
        let sample = |x: f64| {
            evaluations.set(evaluations.get() + 1);
            ScalarSample {
                residual: 2.0 - x * x,
                derivative: -2.0 * x,
            }
        };
        let root = safeguarded_newton(0.0, 2.0, 1.8, 1e-10, 64, sample).unwrap();
        assert!(
            (root - 2.0_f64.sqrt()).abs() <= 1e-10,
            "got {root}, expected {}",
            2.0_f64.sqrt()
        );
        assert!(
            evaluations.get() <= 10,
            "a simple root must terminate in few evaluations, used {}",
            evaluations.get()
        );
    }

    #[test]
    fn one_sided_simple_root_converges_without_an_exact_zero_evaluation() {
        // The closest float to the root retains a tiny positive residual;
        // adjacent floats have much larger nonzero residuals. Termination
        // therefore cannot rely on landing on an exact zero.
        let expected = 0.3;
        let root = safeguarded_newton(0.0, 2.0, 1.5, 1e-10, 64, |x| ScalarSample {
            residual: (x - expected) * (x + 1.0) + 1e-300,
            derivative: 2.0 * x + 0.7,
        })
        .unwrap();
        assert!((root - expected).abs() <= 1e-10, "got {root}");
    }

    #[test]
    fn multiple_root_recovers_via_stagnation_bisection_and_never_returns_uncertified() {
        // Odd multiple roots x^m have asymptotic Newton contraction (m - 1)/m >= 2/3
        // on one side of the root; signed quadratic x * |x| contracts by 1/2.
        // Stagnation bisection must shrink the opposite endpoint so a normal
        // budget certifies every bracketed multiple root within x_tol.
        for power in [3_i32, 5, 7] {
            let sample = move |x: f64| ScalarSample {
                residual: x.powi(power),
                derivative: f64::from(power) * x.powi(power - 1),
            };
            for initial in [0.5, 0.0002] {
                let root = safeguarded_newton(-1.0, 1.0, initial, 1e-10, 64, sample)
                    .unwrap_or_else(|err| {
                        panic!("x^{power} from {initial} must certify within budget: {err}")
                    });
                assert!(
                    root.abs() <= 1e-10,
                    "x^{power} from {initial}: expected |root| <= 1e-10, got {root}"
                );
            }
        }

        let shifted_cubic = |x: f64| {
            let d = x - 0.3;
            ScalarSample {
                residual: d * d * d,
                derivative: 3.0 * d * d,
            }
        };
        let shifted = safeguarded_newton(-1.0, 1.0, 0.9, 1e-10, 64, shifted_cubic)
            .expect("shifted cubic must certify within budget");
        assert!(
            (shifted - 0.3).abs() <= 1e-10,
            "expected shifted cubic root near 0.3, got {shifted}"
        );

        let signed_quadratic = |x: f64| ScalarSample {
            residual: x * x.abs(),
            derivative: 2.0 * x.abs(),
        };
        let quad_root = safeguarded_newton(-1.0, 1.0, 0.5, 1e-10, 64, signed_quadratic)
            .expect("signed quadratic (contraction 1/2) must certify within budget");
        assert!(
            quad_root.abs() <= 1e-10,
            "expected |root| <= 1e-10, got {quad_root}"
        );

        // Even when |dx| <= 0.5 * x_tol at the seed (2e-10 has |dx| = 4e-11),
        // the certification step fails to cross 0 and an insufficient budget
        // must fail closed rather than return an out-of-tolerance iterate.
        let quintic = |x: f64| ScalarSample {
            residual: x.powi(5),
            derivative: 5.0 * x.powi(4),
        };
        let insufficient = safeguarded_newton(-1.0, 1.0, 2e-10, 1e-10, 5, quintic);
        assert_eq!(insufficient, Err(ScalarSolveError::IterationLimit));
    }

    #[test]
    fn one_sided_ulp_creep_at_residual_noise_floor_certifies_and_terminates() {
        // Models a monotone curve whose residual hits a tiny rounding floor
        // just below zero while its analytic derivative keeps pushing Newton
        // forward by a few ULPs without crossing the root. Both the one-step
        // certification (at 1e-10) and stagnation bisection (at MIN_POSITIVE)
        // must converge within max_iter = 64.
        let expected = 1.0_f64;
        let sample = |x: f64| {
            let raw = x - expected;
            // Artificially hold a tiny negative floor for 50 ULPs below the root
            // so naive safeguarded Newton creeps a few ULPs per iteration.
            let residual = if raw < 0.0 && raw > -1e-13 {
                -5e-15
            } else {
                raw
            };
            ScalarSample {
                residual,
                derivative: 1.0,
            }
        };

        let evals = std::cell::Cell::new(0_u32);
        let root_tol = safeguarded_newton(0.0, 10.0, expected - 5e-14, 1e-10, 64, |x| {
            evals.set(evals.get() + 1);
            sample(x)
        })
        .expect("one-step certification must terminate on noise-floor creep");
        assert!((root_tol - expected).abs() <= 1e-10, "got {root_tol}");
        assert!(
            evals.get() <= 10,
            "certification step should terminate in few evaluations, used {}",
            evals.get()
        );

        let root_tight =
            safeguarded_newton(0.0, 10.0, expected - 5e-14, f64::MIN_POSITIVE, 64, sample).expect(
                "stagnation bisection must converge to adjacent floats within 64 iterations",
            );
        assert!((root_tight - expected).abs() <= 1e-12, "got {root_tight}");
    }

    #[test]
    fn overestimated_derivative_stagnation_converges_within_budget() {
        // An overestimated derivative makes each Newton step advance only 1%
        // toward the root on a wide bracket; exponential bisection backoff
        // must still certify the root within 64 iterations.
        let sample = |x: f64| ScalarSample {
            residual: x - 0.123_456_789,
            derivative: 100.0,
        };
        let root = safeguarded_newton(-100.0, 200.0, 10.0, 1e-10, 64, sample)
            .expect("worst-case stagnation must still converge within 64 iterations");
        assert!(
            (root - 0.123_456_789).abs() <= 1e-10,
            "expected root near 0.123456789, got {root}"
        );
    }

    #[test]
    fn adjacent_float_termination_returns_the_smaller_residual_endpoint() {
        // A jump discontinuity whose sign change sits between two adjacent
        // floats. With a tolerance below the float spacing, the solve can
        // only stop on adjacency, and must return the endpoint whose
        // residual is closer to zero.
        let lo = 0.1_f64.next_down();
        let hi = 0.1_f64;
        let sample = |x: f64| ScalarSample {
            residual: if x < hi { -1.0 } else { 2.0 },
            derivative: 0.0,
        };
        let root = safeguarded_newton(lo, hi, 0.5 * (lo + hi), 1e-320, 64, sample).unwrap();
        assert_eq!(
            root, lo,
            "must return the endpoint with the smaller residual"
        );
    }

    #[test]
    fn wide_finite_brackets_use_a_finite_midpoint() {
        let root = 1.05e308;
        let solved = safeguarded_newton(1.0e308, 1.1e308, f64::NAN, 1e292, 64, linear(root))
            .expect("a finite bracket must not produce an infinite midpoint");
        assert!((solved - root).abs() <= 1e292, "got {solved}");
    }

    #[test]
    fn exhausted_budget_is_an_iteration_limit() {
        // The derivative is zero, so every step bisects; a tiny tolerance
        // and a small budget cannot reach the root.
        let sample = |x: f64| ScalarSample {
            residual: x - 0.3,
            derivative: 0.0,
        };
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, 1e-320, 5, sample),
            Err(ScalarSolveError::IterationLimit)
        );
    }
    #[test]
    fn default_solver_polishes_past_a_half_tolerance_newton_step() {
        let expected = 2.0_f64.sqrt();
        let sample = |x: f64| ScalarSample {
            residual: x * x - 2.0,
            derivative: 2.0 * x,
        };
        let direct = safeguarded_newton(0.0, 2.0, expected + 2e-11, 1e-10, 64, sample).unwrap();
        let stats =
            safeguarded_newton_with_stats(0.0, 2.0, expected + 2e-11, 1e-10, 64, sample).unwrap();
        assert_eq!(stats.root.to_bits(), direct.to_bits());
        assert!(
            (direct - expected).abs() <= 1e-14,
            "a Newton step inside half tolerance must keep polishing, got {direct} for {expected}"
        );
    }

    #[test]
    fn early_certification_closes_a_near_root_solve_within_tolerance() {
        let expected = 2.0_f64.sqrt();
        let outcome = safeguarded_newton_with_stats_early_certification(
            0.0,
            2.0,
            expected + 2e-11,
            1e-10,
            64,
            |x| ScalarSample {
                residual: x * x - 2.0,
                derivative: 2.0 * x,
            },
        )
        .unwrap();
        assert!(outcome.bracket_width <= 1e-10);
        assert!(
            (outcome.root - expected).abs() <= 1e-10,
            "early certification must stay inside x_tol, got {} for {expected}",
            outcome.root
        );
    }

    #[test]
    fn stats_report_root_iterations_certified_bracket_and_residual() {
        let sample = |x: f64| ScalarSample {
            residual: x * x - 2.0,
            derivative: 2.0 * x,
        };
        let direct = safeguarded_newton(0.0, 2.0, 0.5, 1e-10, 64, sample).unwrap();
        let outcome = safeguarded_newton_with_stats(0.0, 2.0, 0.5, 1e-10, 64, sample).unwrap();
        assert_eq!(outcome.root.to_bits(), direct.to_bits());
        assert!(outcome.iterations > 0);
        assert!(
            outcome.bracket_width <= 1e-10,
            "certified bracket must close within x_tol, got {}",
            outcome.bracket_width
        );
        assert!(
            outcome.residual.abs() < 1e-9,
            "reported residual must be close to zero, got {}",
            outcome.residual
        );
    }

    #[test]
    fn stats_report_exact_roots_with_zero_bracket() {
        let endpoint = safeguarded_newton_with_stats(0.0, 1.0, 0.5, 1e-10, 64, |x| ScalarSample {
            residual: x,
            derivative: 1.0,
        })
        .unwrap();
        assert_eq!(endpoint.root, 0.0);
        assert_eq!(endpoint.iterations, 0);
        assert_eq!(endpoint.bracket_width, 0.0);
        assert_eq!(endpoint.residual, 0.0);

        let interior = safeguarded_newton_with_stats(0.0, 1.0, 0.5, 1e-10, 64, |x| ScalarSample {
            residual: x - 0.5,
            derivative: 1.0,
        })
        .unwrap();
        assert_eq!(interior.root, 0.5);
        assert_eq!(interior.iterations, 1);
        assert_eq!(interior.bracket_width, 0.0);
        assert_eq!(interior.residual, 0.0);
    }

    #[test]
    fn singular_derivative_seed_falls_back_to_bisection() {
        let evals = std::cell::Cell::new(0_u32);
        let sample = |x: f64| {
            evals.set(evals.get() + 1);
            let derivative = if x == 0.0 {
                f64::NAN
            } else {
                1.0 + 0.1 / (3.0 * x.abs().powf(2.0 / 3.0)) * x.signum()
            };
            ScalarSample {
                residual: x - 0.3 + 0.1 * libm::cbrt(x.abs()),
                derivative,
            }
        };
        let outcome = safeguarded_newton_with_stats(0.0, 1.0, 0.0, 1e-10, 64, sample)
            .expect("bisection fallback must certify a bracketed root");
        assert!(outcome.iterations > 0);
        assert!(outcome.bracket_width <= 1e-10);
        assert!(
            outcome.residual.abs() < 1e-9,
            "residual at root {} is {}",
            outcome.root,
            outcome.residual
        );
        assert!(evals.get() > 2);
    }

    #[test]
    fn context_entry_point_keeps_endpoint_hook_residual_only_and_carries_winning_context() {
        let endpoint_calls = std::cell::Cell::new(0_u32);
        let interior_calls = std::cell::Cell::new(0_u32);
        let outcome = safeguarded_newton_with_context_early_certification::<_, _, f64>(
            0.0,
            2.0,
            0.5,
            1e-10,
            64,
            |x| {
                endpoint_calls.set(endpoint_calls.get() + 1);
                ScalarEndpointSample {
                    residual: x * x - 2.0,
                    context: 1_000_000.0 + x,
                }
            },
            |x| {
                interior_calls.set(interior_calls.get() + 1);
                ScalarSampleWithContext {
                    residual: x * x - 2.0,
                    derivative: 2.0 * x,
                    context: 2_000_000.0 + x,
                }
            },
        )
        .unwrap();
        assert_eq!(
            endpoint_calls.get(),
            2,
            "only lo and hi use the endpoint hook"
        );
        assert!(interior_calls.get() > 0);
        assert!(
            (outcome.outcome.root - 2.0_f64.sqrt()).abs() <= 1e-10,
            "got {}",
            outcome.outcome.root
        );
        assert!(
            outcome.context == 1_000_000.0 + outcome.outcome.root
                || outcome.context == 2_000_000.0 + outcome.outcome.root,
            "outcome context must belong to the returned root (got {})",
            outcome.context
        );
    }

    #[test]
    fn context_entry_point_reports_failing_and_bracketed_context() {
        let endpoint_non_finite = safeguarded_newton_with_context_early_certification::<_, _, u32>(
            0.0,
            1.0,
            0.5,
            1e-10,
            64,
            |x| ScalarEndpointSample {
                residual: if x == 0.0 { f64::NAN } else { x - 0.5 },
                context: 7,
            },
            |x| ScalarSampleWithContext {
                residual: x - 0.5,
                derivative: 1.0,
                context: 9,
            },
        )
        .unwrap_err();
        assert_eq!(
            endpoint_non_finite.error,
            ScalarSolveError::NonFiniteEvaluation
        );
        assert_eq!(endpoint_non_finite.last_context, Some(7));

        let interior_non_finite = safeguarded_newton_with_context_early_certification::<_, _, u32>(
            0.0,
            1.0,
            0.5,
            1e-10,
            64,
            |x| ScalarEndpointSample {
                residual: x - 0.25,
                context: 1,
            },
            |x| ScalarSampleWithContext {
                residual: if x == 0.5 { f64::NAN } else { x - 0.25 },
                derivative: 1.0,
                context: 42,
            },
        )
        .unwrap_err();
        assert_eq!(
            interior_non_finite.error,
            ScalarSolveError::NonFiniteEvaluation
        );
        assert_eq!(interior_non_finite.last_context, Some(42));

        let no_straddle = safeguarded_newton_with_context_early_certification::<_, _, u32>(
            0.0,
            1.0,
            0.5,
            1e-10,
            64,
            |x| ScalarEndpointSample {
                residual: x + 1.0,
                context: if x == 0.0 { 11 } else { 22 },
            },
            |x| ScalarSampleWithContext {
                residual: x + 1.0,
                derivative: 1.0,
                context: 33,
            },
        )
        .unwrap_err();
        assert_eq!(no_straddle.error, ScalarSolveError::NoSignChange);
        assert_eq!(no_straddle.last_context, Some(11));

        // One bisection iteration leaves the original lo endpoint with the
        // smaller residual, so the limit error reports that endpoint's
        // context rather than the last evaluated interior iterate.
        let limited = safeguarded_newton_with_context_early_certification::<_, _, f64>(
            0.0,
            1.0,
            0.5,
            1e-320,
            1,
            |x| ScalarEndpointSample {
                residual: x - 0.1,
                context: x,
            },
            |x| ScalarSampleWithContext {
                residual: x - 0.1,
                derivative: 0.0,
                context: x,
            },
        )
        .unwrap_err();
        assert_eq!(limited.error, ScalarSolveError::IterationLimit);
        assert_eq!(limited.last_context, Some(0.0));
    }

    #[test]
    fn context_entry_point_orients_an_opposite_sign_bracket() {
        let outcome = safeguarded_newton_with_context_early_certification::<_, _, ()>(
            0.0,
            1.0,
            0.5,
            1e-12,
            64,
            |x| ScalarEndpointSample {
                residual: 0.3 - x,
                context: (),
            },
            |x| ScalarSampleWithContext {
                residual: 0.3 - x,
                derivative: -1.0,
                context: (),
            },
        )
        .unwrap();
        assert!(
            (outcome.outcome.root - 0.3).abs() <= 1e-12,
            "f(lo) > 0 > f(hi) must still orient the bracket: got {}",
            outcome.outcome.root
        );
    }

    #[test]
    fn context_entry_point_forces_bisection_on_steep_linear_contraction() {
        let sample_endpoint = |y: f64| ScalarEndpointSample {
            residual: y.powi(12) - 1.0e12,
            context: y,
        };
        let sample_interior = |y: f64| ScalarSampleWithContext {
            residual: y.powi(12) - 1.0e12,
            derivative: 12.0 * y.powi(11),
            context: y,
        };
        let outcome = safeguarded_newton_with_context_early_certification::<_, _, f64>(
            0.0,
            1.0e5,
            0.5e5,
            1e-9,
            64,
            sample_endpoint,
            sample_interior,
        )
        .expect("steep y^12 tail must certify within the iteration budget");
        assert!(
            (outcome.outcome.root - 10.0).abs() <= 1e-8,
            "expected the y^12 root near 10, got {}",
            outcome.outcome.root
        );
    }

    #[test]
    fn outward_pointing_newton_step_falls_back_and_certifies() {
        // The bad derivative points out of the updated bracket and is already
        // within the early-certification threshold. The inward guard must
        // reject the certification step at 0.25005 (which fails evaluation)
        // and fall back to a usable midpoint instead.
        let certification_x = 0.2501 - 0.5 * 1e-4;
        let residual = |x: f64| {
            if x == certification_x {
                f64::NAN
            } else {
                x - 0.25
            }
        };
        let outcome = safeguarded_newton_with_context_early_certification::<_, _, ()>(
            0.0,
            1.0,
            0.2501,
            1e-4,
            64,
            |x| ScalarEndpointSample {
                residual: residual(x),
                context: (),
            },
            |x| ScalarSampleWithContext {
                residual: residual(x),
                derivative: if x == 0.2501 { -10.0 } else { 1.0 },
                context: (),
            },
        )
        .expect("the inward guard must skip the failing outward certification step");
        assert!(
            (outcome.outcome.root - 0.25).abs() <= 1e-4,
            "an outward Newton step must not derail certification: got {}",
            outcome.outcome.root
        );
    }
}
