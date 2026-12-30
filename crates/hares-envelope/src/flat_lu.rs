//! Allocation-free row-major LU kernels shared by Woodbury coupling
//! factorization, interzone mixing, and the small dense/unpivoted systems in
//! interior-exchange and interior-convection solves.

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

/// Factors a dense row-major `n x n` matrix with partial pivoting and a
/// fixed absolute pivot floor, using unrolled kernels for the small dimensions
/// reached by the interior-exchange and interior-convection solvers.
pub(crate) fn factor_dense_lu(matrix: &mut [f64], n: usize, pivots: &mut [usize]) -> bool {
    match n {
        1 => factor_dense_lu_const::<1>(matrix, pivots),
        2 => factor_dense_lu_const::<2>(matrix, pivots),
        3 => factor_dense_lu_const::<3>(matrix, pivots),
        4 => factor_dense_lu_const::<4>(matrix, pivots),
        5 => factor_dense_lu_const::<5>(matrix, pivots),
        6 => factor_dense_lu_const::<6>(matrix, pivots),
        7 => factor_dense_lu_const::<7>(matrix, pivots),
        8 => factor_dense_lu_const::<8>(matrix, pivots),
        9 => factor_dense_lu_const::<9>(matrix, pivots),
        10 => factor_dense_lu_const::<10>(matrix, pivots),
        11 => factor_dense_lu_const::<11>(matrix, pivots),
        12 => factor_dense_lu_const::<12>(matrix, pivots),
        13 => factor_dense_lu_const::<13>(matrix, pivots),
        14 => factor_dense_lu_const::<14>(matrix, pivots),
        15 => factor_dense_lu_const::<15>(matrix, pivots),
        16 => factor_dense_lu_const::<16>(matrix, pivots),
        _ => factor_dense_lu_dynamic(matrix, n, pivots),
    }
}

fn factor_dense_lu_const<const N: usize>(matrix: &mut [f64], pivots: &mut [usize]) -> bool {
    if matrix.len() < N * N || pivots.len() < N {
        return false;
    }
    let a = &mut matrix[..N * N];
    if a.iter().any(|value| !value.is_finite()) {
        return false;
    }
    let p = &mut pivots[..N];
    for k in 0..N {
        let mut pivot_row = k;
        let mut pivot_abs = a[k * N + k].abs();
        for i in k + 1..N {
            let candidate = a[i * N + k].abs();
            if candidate > pivot_abs {
                pivot_abs = candidate;
                pivot_row = i;
            }
        }
        if !pivot_abs.is_finite() || pivot_abs < 1e-30 {
            return false;
        }
        p[k] = pivot_row;
        if pivot_row != k {
            let (top, bottom) = a.split_at_mut(pivot_row * N);
            let row_k = &mut top[k * N..(k + 1) * N];
            let row_p = &mut bottom[..N];
            for (left, right) in row_k.iter_mut().zip(row_p.iter_mut()) {
                std::mem::swap(left, right);
            }
        }
        let pivot = a[k * N + k];
        if !pivot.is_finite() || pivot == 0.0 {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        let (head, tail) = a.split_at_mut((k + 1) * N);
        let pivot_slice = &head[k * N..(k + 1) * N];
        let (rows, _) = tail.as_chunks_mut::<N>();
        for row in rows {
            let factor = row[k] * inv_pivot;
            if !factor.is_finite() {
                return false;
            }
            row[k] = factor;
            if factor != 0.0 {
                for (slot, &pivot_value) in row[k + 1..].iter_mut().zip(&pivot_slice[k + 1..]) {
                    *slot -= factor * pivot_value;
                }
            }
        }
    }
    true
}

fn factor_dense_lu_dynamic(matrix: &mut [f64], n: usize, pivots: &mut [usize]) -> bool {
    if n == 0 || matrix.len() < n * n || pivots.len() < n {
        return false;
    }
    let mut scale = 0.0_f64;
    for &value in &matrix[..n * n] {
        if !value.is_finite() {
            return false;
        }
        scale = scale.max(value.abs());
    }
    if scale == 0.0 {
        return false;
    }
    factor_in_place(n, matrix, pivots, scale).is_ok()
}

/// Solves a factored dense row-major system in place using the matching
/// const-dimensional or dynamic kernel selected by [`factor_dense_lu`].
pub(crate) fn solve_dense_lu_factored(
    factors: &[f64],
    n: usize,
    pivots: &[usize],
    rhs: &mut [f64],
) -> bool {
    match n {
        1 => solve_dense_lu_factored_const::<1>(factors, pivots, rhs),
        2 => solve_dense_lu_factored_const::<2>(factors, pivots, rhs),
        3 => solve_dense_lu_factored_const::<3>(factors, pivots, rhs),
        4 => solve_dense_lu_factored_const::<4>(factors, pivots, rhs),
        5 => solve_dense_lu_factored_const::<5>(factors, pivots, rhs),
        6 => solve_dense_lu_factored_const::<6>(factors, pivots, rhs),
        7 => solve_dense_lu_factored_const::<7>(factors, pivots, rhs),
        8 => solve_dense_lu_factored_const::<8>(factors, pivots, rhs),
        9 => solve_dense_lu_factored_const::<9>(factors, pivots, rhs),
        10 => solve_dense_lu_factored_const::<10>(factors, pivots, rhs),
        11 => solve_dense_lu_factored_const::<11>(factors, pivots, rhs),
        12 => solve_dense_lu_factored_const::<12>(factors, pivots, rhs),
        13 => solve_dense_lu_factored_const::<13>(factors, pivots, rhs),
        14 => solve_dense_lu_factored_const::<14>(factors, pivots, rhs),
        15 => solve_dense_lu_factored_const::<15>(factors, pivots, rhs),
        16 => solve_dense_lu_factored_const::<16>(factors, pivots, rhs),
        _ => solve_dense_lu_factored_dynamic(factors, n, pivots, rhs),
    }
}

fn solve_dense_lu_factored_const<const N: usize>(
    factors: &[f64],
    pivots: &[usize],
    rhs: &mut [f64],
) -> bool {
    if factors.len() < N * N || pivots.len() < N || rhs.len() < N {
        return false;
    }
    let a = &factors[..N * N];
    let p = &pivots[..N];
    let b = &mut rhs[..N];
    for (k, &pivot_row) in p.iter().enumerate() {
        if pivot_row != k {
            b.swap(k, pivot_row);
        }
    }
    for i in 0..N {
        let mut value = b[i];
        let row = &a[i * N..i * N + i];
        for (&coefficient, &known) in row.iter().zip(&b[..i]) {
            value -= coefficient * known;
        }
        b[i] = value;
    }
    for i in (0..N).rev() {
        let mut value = b[i];
        let row = &a[i * N + i + 1..i * N + N];
        for (&coefficient, &known) in row.iter().zip(&b[i + 1..N]) {
            value -= coefficient * known;
        }
        let diag = a[i * N + i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let value = value / diag;
        if !value.is_finite() {
            return false;
        }
        b[i] = value;
    }
    true
}

fn solve_dense_lu_factored_dynamic(
    factors: &[f64],
    n: usize,
    pivots: &[usize],
    rhs: &mut [f64],
) -> bool {
    if n == 0 || factors.len() < n * n || pivots.len() < n || rhs.len() < n {
        return false;
    }
    solve_in_place(n, factors, pivots, rhs).is_ok()
}

#[inline(always)]
fn factor_unpivoted_strided<const N: usize, const STRIDE: usize>(
    rows: &mut [[f64; STRIDE]; N],
    threshold: f64,
) -> bool {
    for k in 0..N {
        let pivot = rows[k][k];
        if !pivot.is_finite() || pivot.abs() < threshold {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        let (head, tail) = rows.split_at_mut(k + 1);
        let pivot_row = &head[k];
        for row in tail {
            let factor = row[k] * inv_pivot;
            if !factor.is_finite() {
                return false;
            }
            row[k] = factor;
            if factor != 0.0 {
                let mut j = k + 1;
                while j + 3 < N {
                    let p0 = pivot_row[j];
                    let p1 = pivot_row[j + 1];
                    let p2 = pivot_row[j + 2];
                    let p3 = pivot_row[j + 3];
                    let v0 = row[j] - factor * p0;
                    let v1 = row[j + 1] - factor * p1;
                    let v2 = row[j + 2] - factor * p2;
                    let v3 = row[j + 3] - factor * p3;
                    row[j] = v0;
                    row[j + 1] = v1;
                    row[j + 2] = v2;
                    row[j + 3] = v3;
                    j += 4;
                }
                while j + 1 < N {
                    let p0 = pivot_row[j];
                    let p1 = pivot_row[j + 1];
                    let v0 = row[j] - factor * p0;
                    let v1 = row[j + 1] - factor * p1;
                    row[j] = v0;
                    row[j + 1] = v1;
                    j += 2;
                }
                if j < N {
                    row[j] -= factor * pivot_row[j];
                }
            }
        }
    }
    true
}

/// Factors a small contiguous matrix whose caller guarantees pivoting is
/// unnecessary, with the supplied pivot floor.
pub(crate) fn factor_unpivoted_contiguous<const N: usize>(
    rows: &mut [[f64; N]; N],
    threshold: f64,
) -> bool {
    factor_unpivoted_strided::<N, N>(rows, threshold)
}

#[inline(always)]
fn solve_unpivoted_strided<const N: usize, const STRIDE: usize>(
    rows: &[[f64; STRIDE]; N],
    rhs: &mut [f64; N],
) -> bool {
    for i in 0..N {
        let row = &rows[i];
        let mut value = rhs[i];
        let mut j = 0usize;
        while j + 1 < i {
            value -= row[j] * rhs[j];
            value -= row[j + 1] * rhs[j + 1];
            j += 2;
        }
        if j < i {
            value -= row[j] * rhs[j];
        }
        if !value.is_finite() {
            return false;
        }
        rhs[i] = value;
    }
    for i in (0..N).rev() {
        let row = &rows[i];
        let mut value = rhs[i];
        let mut j = i + 1;
        while j + 1 < N {
            value -= row[j] * rhs[j];
            value -= row[j + 1] * rhs[j + 1];
            j += 2;
        }
        if j < N {
            value -= row[j] * rhs[j];
        }
        let diag = row[i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let solved = value / diag;
        if !solved.is_finite() {
            return false;
        }
        rhs[i] = solved;
    }
    true
}

/// Solves a contiguous system factored by [`factor_unpivoted_contiguous`].
pub(crate) fn solve_unpivoted_contiguous<const N: usize>(
    rows: &[[f64; N]; N],
    rhs: &mut [f64; N],
) -> bool {
    solve_unpivoted_strided::<N, N>(rows, rhs)
}

/// Solves two right-hand sides against one contiguous unpivoted factor,
/// sharing each coefficient's loads across both substitutions.
pub(crate) fn solve_unpivoted_pair_contiguous<const N: usize>(
    rows: &[[f64; N]; N],
    b0: &mut [f64; N],
    b1: &mut [f64; N],
) -> bool {
    for i in 0..N {
        let row = &rows[i];
        let mut value0 = b0[i];
        let mut value1 = b1[i];
        let mut j = 0usize;
        while j + 1 < i {
            let c0 = row[j];
            let c1 = row[j + 1];
            value0 -= c0 * b0[j];
            value1 -= c0 * b1[j];
            value0 -= c1 * b0[j + 1];
            value1 -= c1 * b1[j + 1];
            j += 2;
        }
        if j < i {
            let coefficient = row[j];
            value0 -= coefficient * b0[j];
            value1 -= coefficient * b1[j];
        }
        if !value0.is_finite() || !value1.is_finite() {
            return false;
        }
        b0[i] = value0;
        b1[i] = value1;
    }
    for i in (0..N).rev() {
        let row = &rows[i];
        let mut value0 = b0[i];
        let mut value1 = b1[i];
        let mut j = i + 1;
        while j + 1 < N {
            let c0 = row[j];
            let c1 = row[j + 1];
            value0 -= c0 * b0[j];
            value1 -= c0 * b1[j];
            value0 -= c1 * b0[j + 1];
            value1 -= c1 * b1[j + 1];
            j += 2;
        }
        if j < N {
            let coefficient = row[j];
            value0 -= coefficient * b0[j];
            value1 -= coefficient * b1[j];
        }
        let diag = row[i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let value0 = value0 / diag;
        let value1 = value1 / diag;
        if !value0.is_finite() || !value1.is_finite() {
            return false;
        }
        b0[i] = value0;
        b1[i] = value1;
    }
    true
}

/// Factors the leading `N x N` block of an 8-row stride matrix without
/// pivoting, preserving the TARP hot path's fixed row layout.
pub(crate) fn factor_tarp<const N: usize>(a: &mut [[f64; 8]; 8]) -> bool {
    let Some(rows) = a.first_chunk_mut::<N>() else {
        return false;
    };
    factor_unpivoted_strided::<N, 8>(rows, 1e-30)
}

/// Solves the leading `N` rows of an 8-row stride matrix factored by
/// [`factor_tarp`].
pub(crate) fn solve_tarp<const N: usize>(a: &[[f64; 8]; 8], b: &mut [f64; 8]) -> bool {
    let (Some(rows), Some(rhs)) = (a.first_chunk::<N>(), b.first_chunk_mut::<N>()) else {
        return false;
    };
    solve_unpivoted_strided::<N, 8>(rows, rhs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dense_system(dim: usize) -> (Vec<f64>, Vec<f64>) {
        let mut matrix = vec![0.0; dim * dim];
        for i in 0..dim {
            for j in 0..dim {
                matrix[i * dim + j] = if i == j {
                    2.0 + (i as f64) * 0.25
                } else if i + j == dim - 1 {
                    3.0 + j as f64
                } else {
                    ((i * 3 + j * 5) % 7) as f64 * 0.125 - 0.25
                };
            }
        }
        let rhs = (0..dim).map(|i| 1.0 + i as f64 * 0.5).collect();
        (matrix, rhs)
    }

    #[test]
    fn dense_const_kernels_match_the_flat_pivoted_kernel_across_sizes() {
        for dim in (1..=16).chain([17]) {
            let (matrix, rhs) = dense_system(dim);
            let mut const_factors = matrix.clone();
            let mut const_pivots = vec![0; dim];
            let mut dynamic_factors = matrix.clone();
            let mut dynamic_pivots = vec![0; dim];
            assert!(factor_dense_lu(&mut const_factors, dim, &mut const_pivots));
            assert!(factor_in_place(dim, &mut dynamic_factors, &mut dynamic_pivots, 1.0).is_ok());
            assert_eq!(const_pivots, dynamic_pivots, "dim={dim}");
            for (left, right) in const_factors.iter().zip(&dynamic_factors) {
                assert!(
                    (left - right).abs() <= 1e-12 * (1.0 + right.abs()),
                    "dim={dim}: {left} vs {right}"
                );
            }
            let mut const_rhs = rhs.clone();
            let mut dynamic_rhs = rhs.clone();
            assert!(solve_dense_lu_factored(
                &const_factors,
                dim,
                &const_pivots,
                &mut const_rhs
            ));
            assert!(
                solve_in_place(dim, &dynamic_factors, &dynamic_pivots, &mut dynamic_rhs).is_ok()
            );
            for (left, right) in const_rhs.iter().zip(&dynamic_rhs) {
                assert!(
                    (left - right).abs() <= 1e-10 * (1.0 + right.abs()),
                    "dim={dim}: {left} vs {right}"
                );
            }
        }
    }

    #[test]
    fn dense_kernels_fail_closed_on_singular_and_nonfinite_systems() {
        let mut singular = [1.0, 2.0, 2.0, 4.0];
        let mut pivots = [0; 2];
        assert!(!factor_dense_lu(&mut singular, 2, &mut pivots));
        let mut nonfinite = [1.0, f64::NAN, 0.0, 1.0];
        assert!(!factor_dense_lu(&mut nonfinite, 2, &mut pivots));
    }

    #[test]
    fn unpivoted_contiguous_pair_and_strided_tarp_match_dense_solutions() {
        let matrix = [
            8.0, -1.0, 0.5, //
            0.25, 9.0, -1.5, //
            -0.5, 0.75, 10.0,
        ];
        let rhs = [1.0, 2.0, 3.0];

        let mut dense_factors = matrix;
        let mut dense_pivots = [0; 3];
        assert!(factor_dense_lu(&mut dense_factors, 3, &mut dense_pivots));
        let mut dense_rhs = rhs;
        assert!(solve_dense_lu_factored(
            &dense_factors,
            3,
            &dense_pivots,
            &mut dense_rhs
        ));

        let mut strided = [[0.0; 8]; 8];
        for i in 0..3 {
            strided[i][..3].copy_from_slice(&matrix[i * 3..(i + 1) * 3]);
        }
        assert!(factor_tarp::<3>(&mut strided));
        let mut tarp_rhs = [0.0; 8];
        tarp_rhs[..3].copy_from_slice(&rhs);
        assert!(solve_tarp::<3>(&strided, &mut tarp_rhs));
        for i in 0..3 {
            assert!((tarp_rhs[i] - dense_rhs[i]).abs() < 1e-12);
        }

        let mut contiguous = [[0.0; 3]; 3];
        for i in 0..3 {
            contiguous[i].copy_from_slice(&matrix[i * 3..(i + 1) * 3]);
        }
        assert!(factor_unpivoted_contiguous::<3>(&mut contiguous, 1e-30));
        let mut pair0 = rhs;
        let mut pair1 = rhs;
        assert!(solve_unpivoted_pair_contiguous::<3>(
            &contiguous,
            &mut pair0,
            &mut pair1
        ));
        let mut single = rhs;
        assert!(solve_unpivoted_contiguous::<3>(&contiguous, &mut single));
        for i in 0..3 {
            assert_eq!(pair0[i].to_bits(), pair1[i].to_bits());
            assert_eq!(pair0[i].to_bits(), single[i].to_bits());
            assert!((single[i] - dense_rhs[i]).abs() < 1e-12);
        }
    }
}
