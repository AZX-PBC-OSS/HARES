//! Inter-zone doorway buoyancy exchange and allocation-free linear solvers.
//!
//! The doorway exchange uses the Brown and Solvason (1962) vertical-opening
//! law under the temperature-only ideal-gas/Boussinesq approximation:
//!
//! ```text
//! W_eff = open_fraction * W
//! Q_vol = (1 / 3) * C_D * W_eff * H^(3/2) * sqrt(g * |dT| / T_avg)
//! m_dot = rho_da * Q_vol
//! h_mix = rho_da * c_p * Q_vol
//! ```
//!
//! The sensible conductance `h_mix` is evaluated directly from `Q_vol`
//! (equivalently `K * sqrt(|dT|)`) and never by dividing by `|dT|`, so
//! `dT = 0` yields exact zero flow and conductance with no singularity.
//! The same dry-air mass flow carries both sensible heat and water vapour.
//!
//! References:
//! - W. G. Brown and K. R. Solvason (1962), "Natural convection through
//!   rectangular openings in partitions - I: Vertical partitions",
//!   International Journal of Heat and Mass Transfer 5(9):859-868,
//!   NRC Paper No. 170, p. 861 Eq. (6).
//! - W. G. Brown, A. G. Wilson, and K. R. Solvason (1963), "Heat and
//!   Moisture Through Openings by Convection", ASHRAE Transactions
//!   69:351-357, Eqs. (2)-(5).
//!
//! The sensible conductance depends on the step-start temperature difference
//! and is frozen for the step (one pass, no Picard iteration). The linear
//! solvers below keep their matrices and factorizations in caller-owned flat
//! `Vec<f64>` storage so the coupled thermal and humidity solvers allocate
//! nothing in steady state.

use hares_physics::air_properties::moist_air_density_kg_m3;
use hares_physics::constants::{CELSIUS_TO_KELVIN, CP_DRY_AIR_J_KG_K, GRAVITY_STANDARD_M_S2};
use hares_types::ZoneId;
use thiserror::Error;

use crate::flat_lu::{self, FlatLuError};

/// Failure modes of the flat linear solvers and doorway flow evaluation.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum InterzoneMixingError {
    /// A matrix or vector dimension did not match its scratch capacity.
    #[error("interzone mixing dimension mismatch: {0}")]
    DimensionMismatch(String),
    /// A doorway geometry, discharge coefficient, fraction, or state input is
    /// outside its physical domain.
    #[error("invalid doorway exchange input: {0}")]
    InvalidInput(String),
    /// The symmetric positive-definite Cholesky factorization hit a
    /// non-positive or non-finite pivot.
    #[error("mixing Cholesky factorization failed at pivot {pivot}: {value}")]
    NotPositiveDefinite { pivot: usize, value: f64 },
    /// The pivoted LU factorization found a singular or ill-conditioned matrix.
    #[error(
        "mixing linear system is singular or ill-conditioned at pivot {pivot}: pivot {pivot_value:e}, scale {scale:e}"
    )]
    Singular {
        pivot: usize,
        pivot_value: f64,
        scale: f64,
    },
    /// A matrix or right-hand side entry was not finite.
    #[error("mixing linear system entry ({row}, {col}) is non-finite: {value}")]
    NonFinite { row: usize, col: usize, value: f64 },
}

/// One doorway opening's evaluated buoyancy exchange at the step-start state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DoorwayFlow {
    /// One-way volumetric exchange flow [m^3/s].
    pub volume_flow_m3_s: f64,
    /// Dry-air mass flow [kg_da/s].
    pub mass_flow_kg_s: f64,
    /// Sensible heat conductance [W/K], `h_mix = rho_da * c_p * Q_vol`.
    pub sensible_conductance_w_k: f64,
}

/// Evaluates the Brown and Solvason doorway buoyancy exchange at the current
/// step-start temperatures.
///
/// `zone_a_temp_c` / `zone_b_temp_c` and the humidity ratios set the
/// dry-air-basis density at the two-zone mean temperature and mean humidity
/// ratio. `pressure_pa` is the ambient pressure. `open_fraction` scales the
/// opening width and must be in `[0, 1]`; the discharge coefficient must be
/// strictly positive and at most 1.
///
/// The returned conductance is `h_mix = rho_da * c_p_avg * Q_vol` evaluated
/// without dividing by the temperature difference, so equal temperatures
/// return exact zero flow and conductance.
///
/// # Errors
///
/// [`InterzoneMixingError::InvalidInput`] when any geometry, coefficient,
/// fraction, temperature, pressure, or humidity input is non-finite or out of
/// its physical domain.
#[expect(
    clippy::too_many_arguments,
    reason = "the Brown-Solvason flow takes the opening geometry, discharge coefficient, open fraction, both zone states, and ambient pressure as independent physical inputs"
)]
pub fn brown_solvason_doorway_flow(
    width_m: f64,
    height_m: f64,
    discharge_coefficient: f64,
    open_fraction: f64,
    zone_a_temp_c: f64,
    zone_b_temp_c: f64,
    pressure_pa: f64,
    zone_a_humidity_ratio: f64,
    zone_b_humidity_ratio: f64,
) -> Result<DoorwayFlow, InterzoneMixingError> {
    if !width_m.is_finite() || width_m <= 0.0 {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway width must be finite and positive, got {width_m}"
        )));
    }
    if !height_m.is_finite() || height_m <= 0.0 {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway height must be finite and positive, got {height_m}"
        )));
    }
    if !discharge_coefficient.is_finite()
        || discharge_coefficient <= 0.0
        || discharge_coefficient > 1.0
    {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway discharge coefficient must be finite and in (0, 1], got \
             {discharge_coefficient}"
        )));
    }
    if !open_fraction.is_finite() || !(0.0..=1.0).contains(&open_fraction) {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway open fraction must be finite and in [0, 1], got {open_fraction}"
        )));
    }
    if !zone_a_temp_c.is_finite() || !zone_b_temp_c.is_finite() {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway zone temperatures must be finite, got {zone_a_temp_c} and {zone_b_temp_c}"
        )));
    }
    if !pressure_pa.is_finite() || pressure_pa <= 0.0 {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway pressure must be finite and positive, got {pressure_pa}"
        )));
    }
    if !zone_a_humidity_ratio.is_finite() || !zone_b_humidity_ratio.is_finite() {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway humidity ratios must be finite, got {zone_a_humidity_ratio} and \
             {zone_b_humidity_ratio}"
        )));
    }

    let t_avg_c = 0.5 * (zone_a_temp_c + zone_b_temp_c);
    let t_avg_k = t_avg_c + CELSIUS_TO_KELVIN;
    if t_avg_k <= 0.0 {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway mean absolute temperature must be positive, got {t_avg_k} K"
        )));
    }
    let w_avg = 0.5 * (zone_a_humidity_ratio + zone_b_humidity_ratio);
    let rho_da = moist_air_density_kg_m3(pressure_pa, t_avg_c, w_avg);
    if !rho_da.is_finite() || rho_da <= 0.0 {
        return Err(InterzoneMixingError::InvalidInput(format!(
            "doorway dry-air density must be finite and positive, got {rho_da}"
        )));
    }

    let delta_t_k = (zone_a_temp_c - zone_b_temp_c).abs();
    if delta_t_k == 0.0 || open_fraction == 0.0 {
        return Ok(DoorwayFlow {
            volume_flow_m3_s: 0.0,
            mass_flow_kg_s: 0.0,
            sensible_conductance_w_k: 0.0,
        });
    }

    let w_eff = open_fraction * width_m;
    let height_pow = height_m * libm::sqrt(height_m);
    let buoyancy_root = libm::sqrt(GRAVITY_STANDARD_M_S2 * delta_t_k / t_avg_k);
    let volume_flow_m3_s = (1.0 / 3.0) * discharge_coefficient * w_eff * height_pow * buoyancy_root;
    let mass_flow_kg_s = rho_da * volume_flow_m3_s;
    let sensible_conductance_w_k = mass_flow_kg_s * CP_DRY_AIR_J_KG_K;

    Ok(DoorwayFlow {
        volume_flow_m3_s,
        mass_flow_kg_s,
        sensible_conductance_w_k,
    })
}

/// One evaluated doorway connection record ready for publication and linear
/// operator assembly.
#[derive(Debug, Clone, PartialEq)]
pub struct InterzoneMixingRecord {
    /// Stable connection identifier.
    pub connection_id: String,
    /// Zone on the from side of the connection.
    pub from_zone: ZoneId,
    /// Zone on the to side of the connection.
    pub to_zone: ZoneId,
    /// Opening fraction evaluated at this step.
    pub open_fraction: f64,
    /// One-way volumetric exchange flow [m^3/s].
    pub volume_flow_m3_s: f64,
    /// Dry-air mass flow [kg_da/s].
    pub mass_flow_kg_s: f64,
    /// Frozen sensible mixing conductance [W/K].
    pub sensible_conductance_w_k: f64,
}

/// One undirected edge of a symmetric mixing Laplacian.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixingEdge {
    /// Row/column index of the first zone.
    pub zone_a: usize,
    /// Row/column index of the second zone.
    pub zone_b: usize,
    /// Symmetric exchange conductance between the two zones.
    pub conductance: f64,
}

/// Assembles a symmetric M-matrix `diag(diagonal) + L(edges)` into row-major
/// `matrix`, whose first `dim * dim` entries are overwritten.
///
/// Each edge contributes `+conductance` to both diagonal entries and
/// `-conductance` to both off-diagonal entries, so row sums equal `diagonal`.
///
/// # Errors
///
/// Fails closed on a too-small matrix, out-of-range edge indices, a
/// self-edge, or a non-finite/negative diagonal or conductance.
pub fn assemble_mixing_laplacian(
    dim: usize,
    diagonal: &[f64],
    edges: &[MixingEdge],
    matrix: &mut [f64],
) -> Result<(), InterzoneMixingError> {
    if matrix.len() < dim.saturating_mul(dim) {
        return Err(InterzoneMixingError::DimensionMismatch(format!(
            "mixing matrix scratch has length {}, needs {}",
            matrix.len(),
            dim.saturating_mul(dim)
        )));
    }
    if diagonal.len() < dim {
        return Err(InterzoneMixingError::DimensionMismatch(format!(
            "mixing diagonal has length {}, needs {dim}",
            diagonal.len()
        )));
    }
    matrix[..dim * dim].fill(0.0);
    for (i, &value) in diagonal.iter().take(dim).enumerate() {
        if !value.is_finite() || value <= 0.0 {
            return Err(InterzoneMixingError::InvalidInput(format!(
                "mixing diagonal entry {i} must be finite and positive, got {value}"
            )));
        }
        matrix[i * dim + i] = value;
    }
    for (edge_index, edge) in edges.iter().enumerate() {
        if edge.zone_a >= dim || edge.zone_b >= dim {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "mixing edge {edge_index} references zone {} or {} outside dimension {dim}",
                edge.zone_a, edge.zone_b
            )));
        }
        if edge.zone_a == edge.zone_b {
            return Err(InterzoneMixingError::InvalidInput(format!(
                "mixing edge {edge_index} connects zone {} to itself",
                edge.zone_a
            )));
        }
        if !edge.conductance.is_finite() || edge.conductance < 0.0 {
            return Err(InterzoneMixingError::InvalidInput(format!(
                "mixing edge {edge_index} conductance must be finite and non-negative, got {}",
                edge.conductance
            )));
        }
        let a = edge.zone_a;
        let b = edge.zone_b;
        matrix[a * dim + a] += edge.conductance;
        matrix[b * dim + b] += edge.conductance;
        matrix[a * dim + b] -= edge.conductance;
        matrix[b * dim + a] -= edge.conductance;
    }
    Ok(())
}

/// In-place symmetric positive-definite Cholesky solver over flat `Vec<f64>`
/// scratch storage.
///
/// The factor is stored row-major in the lower triangle: entry `(row, col)`
/// for `col <= row` holds `L[row, col]`. `factor` and `solve` allocate nothing
/// after construction.
#[derive(Debug, Clone)]
pub struct InlineCholesky {
    dim: usize,
    capacity: usize,
    factors: Vec<f64>,
}

impl InlineCholesky {
    /// Allocates scratch for matrices up to `capacity x capacity`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            dim: 0,
            capacity,
            factors: vec![0.0; capacity.saturating_mul(capacity)],
        }
    }

    /// Reallocates the scratch for a larger capacity. Used only when a solver
    /// is cloned from another with empty vector capacities.
    pub fn ensure_capacity(&mut self, capacity: usize) {
        if capacity > self.capacity {
            self.capacity = capacity;
            self.factors.resize(capacity.saturating_mul(capacity), 0.0);
        }
    }

    /// Factors the symmetric positive-definite matrix in row-major `matrix`
    /// (its first `dim * dim` entries).
    ///
    /// # Errors
    ///
    /// [`InterzoneMixingError::DimensionMismatch`] when the scratch or input
    /// is too small, and [`InterzoneMixingError::NotPositiveDefinite`] /
    /// [`InterzoneMixingError::NonFinite`] when a pivot is not strictly
    /// positive and finite.
    pub fn factor(&mut self, dim: usize, matrix: &[f64]) -> Result<(), InterzoneMixingError> {
        if dim > self.capacity {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "Cholesky scratch capacity {} cannot hold dimension {dim}",
                self.capacity
            )));
        }
        let len = dim.saturating_mul(dim);
        if matrix.len() < len {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "Cholesky matrix has length {}, needs {len}",
                matrix.len()
            )));
        }
        self.dim = dim;
        self.factors[..len].fill(0.0);
        for row in 0..dim {
            for col in 0..=row {
                let mut sum = matrix[row * dim + col];
                if !sum.is_finite() {
                    return Err(InterzoneMixingError::NonFinite {
                        row,
                        col,
                        value: sum,
                    });
                }
                for k in 0..col {
                    sum -= self.factors[row * dim + k] * self.factors[col * dim + k];
                }
                if row == col {
                    if !sum.is_finite() || sum <= 0.0 {
                        return Err(InterzoneMixingError::NotPositiveDefinite {
                            pivot: row,
                            value: sum,
                        });
                    }
                    self.factors[row * dim + row] = libm::sqrt(sum);
                } else {
                    let diag = self.factors[col * dim + col];
                    if !(diag.is_finite() && diag > 0.0) {
                        return Err(InterzoneMixingError::NotPositiveDefinite {
                            pivot: col,
                            value: diag,
                        });
                    }
                    self.factors[row * dim + col] = sum / diag;
                }
            }
        }
        Ok(())
    }

    /// Solves `A x = rhs` in place using the active factor, writing the
    /// solution back into `rhs`.
    ///
    /// # Errors
    ///
    /// Fails closed if no factor is active, the dimension differs, the vector
    /// is too short, or the result is non-finite.
    pub fn solve(&self, dim: usize, rhs: &mut [f64]) -> Result<(), InterzoneMixingError> {
        if dim != self.dim || self.dim == 0 && dim != 0 {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "Cholesky solve dimension {dim} does not match factored dimension {}",
                self.dim
            )));
        }
        if rhs.len() < dim {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "Cholesky right-hand side has length {}, needs {dim}",
                rhs.len()
            )));
        }
        let rhs = &mut rhs[..dim];
        for row in 0..dim {
            let mut value = rhs[row];
            for (col, &column_value) in rhs.iter().enumerate().take(row) {
                value -= self.factors[row * dim + col] * column_value;
            }
            let diag = self.factors[row * dim + row];
            if !(diag.is_finite() && diag > 0.0) {
                return Err(InterzoneMixingError::NotPositiveDefinite {
                    pivot: row,
                    value: diag,
                });
            }
            rhs[row] = value / diag;
        }
        for row in (0..dim).rev() {
            let mut value = rhs[row];
            for (col, &column_value) in rhs.iter().enumerate().skip(row + 1) {
                value -= self.factors[col * dim + row] * column_value;
            }
            let diag = self.factors[row * dim + row];
            if !(diag.is_finite() && diag > 0.0) {
                return Err(InterzoneMixingError::NotPositiveDefinite {
                    pivot: row,
                    value: diag,
                });
            }
            rhs[row] = value / diag;
        }
        for (index, value) in rhs.iter().take(dim).enumerate() {
            if !value.is_finite() {
                return Err(InterzoneMixingError::NonFinite {
                    row: index,
                    col: 0,
                    value: *value,
                });
            }
        }
        Ok(())
    }
}

/// In-place pivoted general `dim x dim` LU solver over flat `Vec<f64>`
/// scratch storage, with finite-pivot and scale-aware singularity checks.
///
/// The factor and pivot order are retained so repeated `solve` calls reuse the
/// same factorization without allocating.
#[derive(Debug, Clone)]
pub struct PivotedLu {
    dim: usize,
    capacity: usize,
    lu: Vec<f64>,
    pivots: Vec<usize>,
    scale: f64,
}

impl Default for PivotedLu {
    fn default() -> Self {
        Self::new(0)
    }
}

impl PivotedLu {
    /// Allocates scratch for matrices up to `capacity x capacity`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            dim: 0,
            capacity,
            lu: vec![0.0; capacity.saturating_mul(capacity)],
            pivots: vec![0; capacity],
            scale: 0.0,
        }
    }

    /// Reallocates the scratch for a larger capacity. Used only when a solver
    /// is cloned from another with empty vector capacities.
    pub fn ensure_capacity(&mut self, capacity: usize) {
        if capacity > self.capacity {
            self.capacity = capacity;
            self.lu.resize(capacity.saturating_mul(capacity), 0.0);
            self.pivots.resize(capacity, 0);
        }
    }

    /// Stages the capacity rehydration [`Self::ensure_capacity`] would perform
    /// so a restore commit can swap it in without allocating.
    pub(crate) fn restore_replacement_if_needed(&self, capacity: usize) -> Option<Self> {
        if self.capacity >= capacity {
            return None;
        }
        let mut replacement = self.clone();
        replacement.ensure_capacity(capacity);
        Some(replacement)
    }

    /// Factors the row-major matrix in the first `dim * dim` entries of
    /// `matrix` using partial pivoting.
    ///
    /// # Errors
    ///
    /// [`InterzoneMixingError::DimensionMismatch`] when the scratch or input
    /// is too small, [`InterzoneMixingError::NonFinite`] for a non-finite
    /// entry, and [`InterzoneMixingError::Singular`] when a pivot is zero,
    /// non-finite, or below `RCOND_THRESHOLD` times the matrix scale.
    pub fn factor(&mut self, dim: usize, matrix: &[f64]) -> Result<(), InterzoneMixingError> {
        if dim > self.capacity {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "LU scratch capacity {} cannot hold dimension {dim}",
                self.capacity
            )));
        }
        let len = dim.saturating_mul(dim);
        if matrix.len() < len {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "LU matrix has length {}, needs {len}",
                matrix.len()
            )));
        }
        self.dim = dim;
        let lu = &mut self.lu[..len];
        lu.copy_from_slice(&matrix[..len]);
        let mut scale = 0.0_f64;
        for (index, value) in lu.iter().enumerate() {
            if !value.is_finite() {
                return Err(InterzoneMixingError::NonFinite {
                    row: index / dim.max(1),
                    col: index % dim.max(1),
                    value: *value,
                });
            }
            scale = scale.max(value.abs());
        }
        if dim == 0 {
            self.scale = scale;
            return Ok(());
        }
        if scale == 0.0 {
            return Err(InterzoneMixingError::Singular {
                pivot: 0,
                pivot_value: 0.0,
                scale,
            });
        }
        flat_lu::factor_in_place(dim, &mut self.lu[..len], &mut self.pivots[..dim], scale)
            .map_err(|err| match err {
                FlatLuError::NonFinite { row, col, value } => {
                    InterzoneMixingError::NonFinite { row, col, value }
                }
                FlatLuError::Singular {
                    pivot,
                    pivot_value,
                    scale,
                } => InterzoneMixingError::Singular {
                    pivot,
                    pivot_value,
                    scale,
                },
                FlatLuError::ZeroDiagonal { pivot, pivot_value } => {
                    InterzoneMixingError::Singular {
                        pivot,
                        pivot_value,
                        scale,
                    }
                }
            })?;
        self.scale = scale;
        Ok(())
    }

    /// Solves `A x = rhs` in place using the active factorization, writing the
    /// solution back into `rhs`.
    ///
    /// # Errors
    ///
    /// Fails closed when the dimension differs, the right-hand side is short,
    /// or a forward/back substitution result is non-finite.
    pub fn solve(&self, dim: usize, rhs: &mut [f64]) -> Result<(), InterzoneMixingError> {
        if dim != self.dim {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "LU solve dimension {dim} does not match factored dimension {}",
                self.dim
            )));
        }
        if rhs.len() < dim {
            return Err(InterzoneMixingError::DimensionMismatch(format!(
                "LU right-hand side has length {}, needs {dim}",
                rhs.len()
            )));
        }
        let lu = &self.lu[..dim * dim];
        flat_lu::solve_in_place(dim, lu, &self.pivots[..dim], &mut rhs[..dim]).map_err(|err| {
            match err {
                FlatLuError::NonFinite { row, col, value } => {
                    InterzoneMixingError::NonFinite { row, col, value }
                }
                FlatLuError::Singular {
                    pivot,
                    pivot_value,
                    scale,
                } => InterzoneMixingError::Singular {
                    pivot,
                    pivot_value,
                    scale: if scale == 0.0 { self.scale } else { scale },
                },
                FlatLuError::ZeroDiagonal { pivot, pivot_value } => {
                    InterzoneMixingError::Singular {
                        pivot,
                        pivot_value,
                        scale: self.scale,
                    }
                }
            }
        })
    }
}

/// The doorway flow and linear solver unit tests live in the owning module.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brown_solvason_matches_pinned_numeric_witness() {
        // 31.85 C and 21.85 C have mean 26.85 C = 300 K and dT = 10 K.
        let witness =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 1.0, 31.85, 21.85, 101_325.0, 0.008, 0.008)
                .expect("valid witness");
        assert!(
            (witness.volume_flow_m3_s - 0.313_185_147_320).abs() < 1e-11,
            "pinned witness mismatch: {}",
            witness.volume_flow_m3_s
        );
        assert!(witness.mass_flow_kg_s > 0.0);
        assert!(witness.sensible_conductance_w_k > 0.0);
    }

    #[test]
    fn zero_and_reversed_delta_t_are_finite_and_reverse_sensible_direction() {
        let zero =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 1.0, 20.0, 20.0, 101_325.0, 0.008, 0.008)
                .expect("zero delta");
        assert_eq!(zero.volume_flow_m3_s, 0.0);
        assert_eq!(zero.mass_flow_kg_s, 0.0);
        assert_eq!(zero.sensible_conductance_w_k, 0.0);
        let forward =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 1.0, 25.0, 20.0, 101_325.0, 0.008, 0.008)
                .expect("forward");
        let reverse =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 1.0, 20.0, 25.0, 101_325.0, 0.008, 0.008)
                .expect("reverse");
        assert!((forward.volume_flow_m3_s - reverse.volume_flow_m3_s).abs() < 1e-15);
        assert!(
            (forward.sensible_conductance_w_k - reverse.sensible_conductance_w_k).abs() < 1e-12
        );
    }

    #[test]
    fn open_fraction_scales_flow_and_conductance_linearly() {
        let full =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 1.0, 25.0, 20.0, 101_325.0, 0.008, 0.008)
                .unwrap();
        let half =
            brown_solvason_doorway_flow(0.9, 2.1, 0.60, 0.5, 25.0, 20.0, 101_325.0, 0.008, 0.008)
                .unwrap();
        assert!((half.volume_flow_m3_s * 2.0 - full.volume_flow_m3_s).abs() < 1e-15);
        assert!(
            (half.sensible_conductance_w_k * 2.0 - full.sensible_conductance_w_k).abs() < 1e-12
        );
    }

    #[test]
    fn matches_energyplus_simple_opening_identity_at_neutral_plane() {
        // EnergyPlus SimpleOpening at zero imposed pressure and Y = H / 2:
        // F0 = (2/3) * sqrt(2) * W * C_D * sqrt(g_ep * d_rho * H/2) * (H/2),
        // mass flow = sqrt(rho) * F0, with EnergyPlus's 9.8 gravity literal.
        let width = 0.9;
        let height = 2.1;
        let cd = 0.60;
        let g_ep = 9.8_f64;
        let t_a = 25.0_f64;
        let t_b = 20.0_f64;
        let rho_a = moist_air_density_kg_m3(101_325.0, t_a, 0.008);
        let rho_b = moist_air_density_kg_m3(101_325.0, t_b, 0.008);
        let drho = (rho_a - rho_b).abs();
        let rho_bar = 0.5 * (rho_a + rho_b);
        let c = libm::sqrt(2.0) * width * cd;
        let y = 0.5 * height;
        let f0 = (2.0 / 3.0) * c * libm::sqrt(g_ep * drho * y) * y;
        let ep_mass = libm::sqrt(rho_bar) * f0;
        let ep_volume = ep_mass / rho_bar;

        // Evaluate the production function, scaling only gravity to the
        // EnergyPlus literal used by this identity.
        let height_pow = height * libm::sqrt(height);
        let hares_volume =
            brown_solvason_doorway_flow(width, height, cd, 1.0, t_a, t_b, 101_325.0, 0.008, 0.008)
                .expect("valid EnergyPlus comparison")
                .volume_flow_m3_s
                * libm::sqrt(g_ep / GRAVITY_STANDARD_M_S2);
        // The temperature-only Boussinesq approximation replaces
        // |d_rho|/rho_bar with |dT|/T_avg; compare through the same ratio.
        let boussinesq_volume =
            (1.0 / 3.0) * cd * width * height_pow * libm::sqrt(g_ep * drho / rho_bar);
        assert!(
            (ep_volume - boussinesq_volume).abs() < 1e-12,
            "EnergyPlus identity mismatch: ep={ep_volume}, hares={boussinesq_volume}"
        );
        // And the temperature-only form differs only by the documented
        // Boussinesq ratio approximation.
        let ratio_approx = libm::sqrt(
            (t_a - t_b) / (0.5 * (t_a + t_b + 2.0 * CELSIUS_TO_KELVIN)) * rho_bar / drho,
        );
        assert!(ratio_approx > 0.99 && ratio_approx < 1.01);
        assert!((hares_volume * ratio_approx - boussinesq_volume).abs() < 1e-12);
    }

    #[test]
    fn cholesky_solves_spd_m_matrix() {
        // 2x2 strictly SPD M-matrix from two-zone moisture coupling.
        let matrix = [6.0, -2.0, -2.0, 5.0];
        let mut rhs = [8.0, 3.0];
        let mut chol = InlineCholesky::new(2);
        chol.factor(2, &matrix).unwrap();
        chol.solve(2, &mut rhs).unwrap();
        // Exact solution: x = (23/13, 17/13) = (1.76923, 1.30769).
        assert!((rhs[0] - 23.0 / 13.0).abs() < 1e-12);
        assert!((rhs[1] - 17.0 / 13.0).abs() < 1e-12);
    }

    #[test]
    fn inline_cholesky_solve_ignores_trailing_elements_in_oversized_rhs() {
        let matrix = [6.0, -2.0, -2.0, 5.0];
        let mut rhs = [8.0, 3.0, 999.0, -42.0];
        let mut chol = InlineCholesky::new(2);
        chol.factor(2, &matrix).unwrap();
        chol.solve(2, &mut rhs).unwrap();
        assert!((rhs[0] - 23.0 / 13.0).abs() < 1e-12);
        assert!((rhs[1] - 17.0 / 13.0).abs() < 1e-12);
        assert_eq!(rhs[2], 999.0);
        assert_eq!(rhs[3], -42.0);
    }

    #[test]
    fn pivoted_lu_solves_non_symmetric_system_and_fails_closed_on_singular() {
        let matrix = [0.0, 2.0, 1.0, 3.0];
        let mut rhs = [4.0, 5.0];
        let mut lu = PivotedLu::new(2);
        lu.factor(2, &matrix).unwrap();
        lu.solve(2, &mut rhs).unwrap();
        // 2 y = 4 -> y = 2; x + 3*2 = 5 -> x = -1.
        assert!((rhs[0] + 1.0).abs() < 1e-12);
        assert!((rhs[1] - 2.0).abs() < 1e-12);

        let singular = [1.0, 2.0, 2.0, 4.0];
        let mut bad = PivotedLu::new(2);
        assert!(bad.factor(2, &singular).is_err());
    }

    #[test]
    fn laplacian_assembly_produces_symmetric_conservative_operator() {
        let edges = [MixingEdge {
            zone_a: 0,
            zone_b: 1,
            conductance: 3.0,
        }];
        let diagonal = [5.0, 4.0];
        let mut matrix = [0.0; 4];
        assemble_mixing_laplacian(2, &diagonal, &edges, &mut matrix).unwrap();
        assert_eq!(matrix, [8.0, -3.0, -3.0, 7.0]);
        assert!((matrix[0] + matrix[1] - 5.0).abs() < 1e-12);
        assert!((matrix[2] + matrix[3] - 4.0).abs() < 1e-12);
    }
}
