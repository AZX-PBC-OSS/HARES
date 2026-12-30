/// Solves a small dense linear system in place without pivoting. The matrix is
/// row-major `n x n` and the right-hand side is overwritten with the solution.
/// Returns false on a singular or non-finite factorization so the caller can
/// use its bounded fallback.
pub(in crate::thermal_solver) fn factor_contiguous<const N: usize>(a: &mut [[f64; N]; N]) -> bool {
    for k in 0..N {
        let pivot = a[k][k];
        if !pivot.is_finite() || pivot.abs() < 1e-30 {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        for i in (k + 1)..N {
            let factor = a[i][k] * inv_pivot;
            if !factor.is_finite() {
                return false;
            }
            a[i][k] = factor;
            if factor != 0.0 {
                let mut j = k + 1;
                while j + 3 < N {
                    let p0 = a[k][j];
                    let p1 = a[k][j + 1];
                    let p2 = a[k][j + 2];
                    let p3 = a[k][j + 3];
                    let v0 = a[i][j] - factor * p0;
                    let v1 = a[i][j + 1] - factor * p1;
                    let v2 = a[i][j + 2] - factor * p2;
                    let v3 = a[i][j + 3] - factor * p3;
                    a[i][j] = v0;
                    a[i][j + 1] = v1;
                    a[i][j + 2] = v2;
                    a[i][j + 3] = v3;
                    j += 4;
                }
                while j + 1 < N {
                    let p0 = a[k][j];
                    let p1 = a[k][j + 1];
                    let v0 = a[i][j] - factor * p0;
                    let v1 = a[i][j + 1] - factor * p1;
                    a[i][j] = v0;
                    a[i][j + 1] = v1;
                    j += 2;
                }
                if j < N {
                    a[i][j] -= factor * a[k][j];
                }
            }
        }
    }
    true
}

pub(in crate::thermal_solver) fn solve_contiguous_pair<const N: usize>(
    a: &[[f64; N]; N],
    b0: &mut [f64; N],
    b1: &mut [f64; N],
) -> bool {
    for i in 0..N {
        let mut value0 = b0[i];
        let mut value1 = b1[i];
        let mut j = 0usize;
        while j + 1 < i {
            let c0 = a[i][j];
            let c1 = a[i][j + 1];
            value0 -= c0 * b0[j];
            value1 -= c0 * b1[j];
            value0 -= c1 * b0[j + 1];
            value1 -= c1 * b1[j + 1];
            j += 2;
        }
        while j < i {
            let coefficient = a[i][j];
            value0 -= coefficient * b0[j];
            value1 -= coefficient * b1[j];
            j += 1;
        }
        b0[i] = value0;
        b1[i] = value1;
    }
    for i in (0..N).rev() {
        let mut value0 = b0[i];
        let mut value1 = b1[i];
        let mut j = i + 1;
        while j + 1 < N {
            let c0 = a[i][j];
            let c1 = a[i][j + 1];
            value0 -= c0 * b0[j];
            value1 -= c0 * b1[j];
            value0 -= c1 * b0[j + 1];
            value1 -= c1 * b1[j + 1];
            j += 2;
        }
        if j < N {
            let coefficient = a[i][j];
            value0 -= coefficient * b0[j];
            value1 -= coefficient * b1[j];
        }
        let diag = a[i][i];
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

pub(in crate::thermal_solver) fn factor_dense_lu(
    matrix: &mut [f64],
    n: usize,
    pivots: &mut [usize],
) -> bool {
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

pub(in crate::thermal_solver) fn factor_dense_lu_const<const N: usize>(
    matrix: &mut [f64],
    pivots: &mut [usize],
) -> bool {
    if matrix.len() < N * N || pivots.len() < N {
        return false;
    }
    let a = &mut matrix[..N * N];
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

pub(in crate::thermal_solver) fn factor_dense_lu_dynamic(
    matrix: &mut [f64],
    n: usize,
    pivots: &mut [usize],
) -> bool {
    if n == 0 || matrix.len() < n * n || pivots.len() < n {
        return false;
    }
    for k in 0..n {
        let mut pivot_row = k;
        let mut pivot_abs = matrix[k * n + k].abs();
        for i in k + 1..n {
            let candidate = matrix[i * n + k].abs();
            if candidate > pivot_abs {
                pivot_abs = candidate;
                pivot_row = i;
            }
        }
        if !pivot_abs.is_finite() || pivot_abs < 1e-30 {
            return false;
        }
        pivots[k] = pivot_row;
        if pivot_row != k {
            for j in 0..n {
                matrix.swap(k * n + j, pivot_row * n + j);
            }
        }
        let pivot = matrix[k * n + k];
        if !pivot.is_finite() || pivot == 0.0 {
            return false;
        }
        for i in k + 1..n {
            let factor = matrix[i * n + k] / pivot;
            if !factor.is_finite() {
                return false;
            }
            matrix[i * n + k] = factor;
            if factor != 0.0 {
                for j in k + 1..n {
                    matrix[i * n + j] -= factor * matrix[k * n + j];
                }
            }
        }
    }
    true
}

pub(in crate::thermal_solver) fn solve_dense_lu_factored(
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

pub(in crate::thermal_solver) fn solve_dense_lu_factored_const<const N: usize>(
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
    for k in 0..N {
        let pivot_row = p[k];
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

pub(in crate::thermal_solver) fn solve_dense_lu_factored_dynamic(
    factors: &[f64],
    n: usize,
    pivots: &[usize],
    rhs: &mut [f64],
) -> bool {
    if n == 0 || factors.len() < n * n || pivots.len() < n || rhs.len() < n {
        return false;
    }
    for k in 0..n {
        let pivot_row = pivots[k];
        if pivot_row != k {
            rhs.swap(k, pivot_row);
        }
    }
    for i in 0..n {
        let mut value = rhs[i];
        let row_offset = i * n;
        for j in 0..i {
            value -= factors[row_offset + j] * rhs[j];
        }
        rhs[i] = value;
    }
    for i in (0..n).rev() {
        let mut value = rhs[i];
        let row_offset = i * n;
        for j in i + 1..n {
            value -= factors[row_offset + j] * rhs[j];
        }
        let diag = factors[row_offset + i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let value = value / diag;
        if !value.is_finite() {
            return false;
        }
        rhs[i] = value;
    }
    true
}

pub(in crate::thermal_solver) fn factor_tarp<const N: usize>(a: &mut [[f64; 8]; 8]) -> bool {
    for k in 0..N {
        let pivot = a[k][k];
        if !pivot.is_finite() || pivot.abs() < 1e-30 {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        for i in (k + 1)..N {
            let factor = a[i][k] * inv_pivot;
            if !factor.is_finite() {
                return false;
            }
            a[i][k] = factor;
            if factor != 0.0 {
                let mut j = k + 1;
                while j + 1 < N {
                    let p0 = a[k][j];
                    let p1 = a[k][j + 1];
                    let v0 = a[i][j] - factor * p0;
                    let v1 = a[i][j + 1] - factor * p1;
                    a[i][j] = v0;
                    a[i][j + 1] = v1;
                    j += 2;
                }
                if j < N {
                    a[i][j] -= factor * a[k][j];
                }
            }
        }
    }
    true
}

pub(in crate::thermal_solver) fn solve_tarp<const N: usize>(
    a: &[[f64; 8]; 8],
    b: &mut [f64; 8],
) -> bool {
    for i in 0..N {
        let mut value = b[i];
        for j in 0..i {
            value -= a[i][j] * b[j];
        }
        b[i] = value;
    }
    for i in (0..N).rev() {
        let mut value = b[i];
        for j in (i + 1)..N {
            value -= a[i][j] * b[j];
        }
        let diag = a[i][i];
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
