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

/// Failure modes of [`safeguarded_newton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScalarSolveError {
    /// The bracket or tolerance is malformed: non-finite or `lo > hi`
    /// bounds, or a non-positive `x_tol`.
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

/// Solve `f(x) = 0` on the bracket `[lo, hi]` with a safeguarded Newton
/// iteration.
///
/// `initial` seeds the first Newton step when it lies strictly inside the
/// bracket; otherwise the midpoint is used. Each iteration evaluates the
/// current estimate, narrows the sign-change bracket to the side that still
/// straddles the root, and then takes a Newton step when it lands strictly
/// inside the updated bracket, falling back to the midpoint otherwise. The
/// solve stops when the bracket is narrower than `x_tol` (so the returned
/// endpoint is within `x_tol` of the root), when the two endpoints become
/// adjacent floats (returning the endpoint with the smaller residual
/// magnitude), or on an exact zero. A residual whose iterates stay on one
/// side of a multiple root never narrows the bracket, so the solve fails
/// closed with [`ScalarSolveError::IterationLimit`] rather than returning an
/// out-of-tolerance estimate.
///
/// # Errors
///
/// [`ScalarSolveError::InvalidBracket`] when `lo`/`hi` are non-finite, `lo > hi`,
/// or `x_tol` is non-positive or `NaN`; [`ScalarSolveError::NonFiniteEvaluation`]
/// when a residual is non-finite; [`ScalarSolveError::NoSignChange`] when the
/// endpoints share a sign; and [`ScalarSolveError::IterationLimit`] when
/// `max_iter` is exhausted.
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
    if !lo.is_finite() || !hi.is_finite() || lo > hi || x_tol.is_nan() || x_tol <= 0.0 {
        return Err(ScalarSolveError::InvalidBracket);
    }

    let mut lo = lo;
    let mut hi = hi;
    let mut f_lo = eval(lo);
    let mut f_hi = eval(hi);
    if !f_lo.residual.is_finite() || !f_hi.residual.is_finite() {
        return Err(ScalarSolveError::NonFiniteEvaluation);
    }
    if f_lo.residual == 0.0 {
        return Ok(lo);
    }
    if f_hi.residual == 0.0 {
        return Ok(hi);
    }
    // Compare signs directly rather than the product: `f_lo * f_hi` can
    // overflow to infinity or NaN for large endpoint residuals.
    if (f_lo.residual < 0.0) == (f_hi.residual < 0.0) {
        return Err(ScalarSolveError::NoSignChange);
    }

    let mut x = if initial.is_finite() && initial > lo && initial < hi {
        initial
    } else {
        bracket_midpoint(lo, hi)
    };

    for _ in 0..max_iter {
        // Bracket-width and adjacent-float termination. The endpoint with the
        // smaller residual magnitude is the better root estimate.
        if hi - lo <= x_tol || hi <= lo.next_up() {
            return Ok(if f_lo.residual.abs() <= f_hi.residual.abs() {
                lo
            } else {
                hi
            });
        }

        let f_x = eval(x);
        if !f_x.residual.is_finite() {
            return Err(ScalarSolveError::NonFiniteEvaluation);
        }
        if f_x.residual == 0.0 {
            return Ok(x);
        }
        if (f_x.residual < 0.0) == (f_lo.residual < 0.0) {
            lo = x;
            f_lo = f_x;
        } else {
            hi = x;
            f_hi = f_x;
        }

        let newton = if f_x.derivative.is_finite() && f_x.derivative != 0.0 {
            x - f_x.residual / f_x.derivative
        } else {
            f64::NAN
        };
        x = if newton.is_finite() && newton > lo && newton < hi {
            newton
        } else {
            bracket_midpoint(lo, hi)
        };
    }

    Err(ScalarSolveError::IterationLimit)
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
    fn rejects_non_positive_tolerance() {
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, 0.0, 64, linear(0.5)),
            Err(ScalarSolveError::InvalidBracket)
        );
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, -1e-10, 64, linear(0.5)),
            Err(ScalarSolveError::InvalidBracket)
        );
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, f64::NAN, 64, linear(0.5)),
            Err(ScalarSolveError::InvalidBracket)
        );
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
        // A residual whose endpoints share a sign is not bracketed. The
        // values are large enough that their product would overflow, so the
        // sign check must not form the product.
        let sample = |_: f64| ScalarSample {
            residual: 1e200,
            derivative: 1.0,
        };
        assert_eq!(
            safeguarded_newton(0.0, 1.0, 0.5, 1e-10, 64, sample),
            Err(ScalarSolveError::NoSignChange)
        );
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
    fn slow_convergence_to_a_multiple_root_fails_closed() {
        // x^5 has a multiple root at 0, so Newton converges linearly and every
        // iterate stays on the positive side: the bracket's lower endpoint
        // never moves and its width never reaches x_tol. The solve must fail
        // closed with an explicit error rather than certify a step as a root
        // outside the requested tolerance.
        let result = safeguarded_newton(-1.0, 1.0, 0.0002, 1e-10, 64, |x| ScalarSample {
            residual: x.powi(5),
            derivative: 5.0 * x.powi(4),
        });
        assert_eq!(result, Err(ScalarSolveError::IterationLimit));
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
}
