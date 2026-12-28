//! Allocation-free flat row-major partial-pivoting LU kernel shared by the
//! Woodbury coupling factorization and the interzone mixing solver.

/// Relative pivot threshold below which a matrix is treated as singular.
pub(crate) const RCOND_THRESHOLD: f64 = 1.0e-12;

/// Failure mode of the flat LU kernel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FlatLuError {
    /// A pivot or elimination result was not finite.
    NonFinite { row: usize, col: usize, value: f64 },
    /// The matrix is singular or ill-conditioned at `pivot`.
    Singular {
        pivot: usize,
        pivot_value: f64,
        scale: f64,
    },
    /// A diagonal factor is zero or non-finite during back substitution.
    ZeroDiagonal { pivot: usize, pivot_value: f64 },
}

/// Factors the `dim x dim` row-major matrix in `lu[..dim * dim]` in place with
/// partial pivoting, recording the pivot row per column in `pivots`.
pub(crate) fn factor_in_place(
    dim: usize,
    lu: &mut [f64],
    pivots: &mut [usize],
    scale: f64,
) -> Result<(), FlatLuError> {
    for k in 0..dim {
        let mut pivot_row = k;
        let mut pivot_abs = lu[k * dim + k].abs();
        for row in (k + 1)..dim {
            let candidate = lu[row * dim + k].abs();
            if candidate > pivot_abs {
                pivot_abs = candidate;
                pivot_row = row;
            }
        }
        let pivot = lu[pivot_row * dim + k];
        if !pivot.is_finite() {
            return Err(FlatLuError::NonFinite {
                row: pivot_row,
                col: k,
                value: pivot,
            });
        }
        if pivot_abs <= RCOND_THRESHOLD * scale {
            return Err(FlatLuError::Singular {
                pivot: k,
                pivot_value: pivot,
                scale,
            });
        }
        pivots[k] = pivot_row;
        if pivot_row != k {
            for col in 0..dim {
                lu.swap(k * dim + col, pivot_row * dim + col);
            }
        }
        let diagonal = lu[k * dim + k];
        for row in (k + 1)..dim {
            let factor = lu[row * dim + k] / diagonal;
            if !factor.is_finite() {
                return Err(FlatLuError::NonFinite {
                    row,
                    col: k,
                    value: factor,
                });
            }
            lu[row * dim + k] = factor;
            for col in (k + 1)..dim {
                let updated = lu[row * dim + col] - factor * lu[k * dim + col];
                if !updated.is_finite() {
                    return Err(FlatLuError::NonFinite {
                        row,
                        col,
                        value: updated,
                    });
                }
                lu[row * dim + col] = updated;
            }
        }
    }
    Ok(())
}

/// Solves `A x = rhs` in place from the LU factor and pivot order produced by
/// [`factor_in_place`], writing the solution into `rhs[..dim]`.
pub(crate) fn solve_in_place(
    dim: usize,
    lu: &[f64],
    pivots: &[usize],
    rhs: &mut [f64],
) -> Result<(), FlatLuError> {
    for (k, &pivot_row) in pivots[..dim].iter().enumerate() {
        if pivot_row != k {
            rhs.swap(k, pivot_row);
        }
    }
    for row in 0..dim {
        let mut value = rhs[row];
        for col in 0..row {
            value -= lu[row * dim + col] * rhs[col];
        }
        if !value.is_finite() {
            return Err(FlatLuError::NonFinite { row, col: 0, value });
        }
        rhs[row] = value;
    }
    for row in (0..dim).rev() {
        let mut value = rhs[row];
        for col in (row + 1)..dim {
            value -= lu[row * dim + col] * rhs[col];
        }
        let diagonal = lu[row * dim + row];
        if !(diagonal.is_finite() && diagonal != 0.0) {
            return Err(FlatLuError::ZeroDiagonal {
                pivot: row,
                pivot_value: diagonal,
            });
        }
        let solved = value / diagonal;
        if !solved.is_finite() {
            return Err(FlatLuError::NonFinite {
                row,
                col: 0,
                value: solved,
            });
        }
        rhs[row] = solved;
    }
    Ok(())
}
