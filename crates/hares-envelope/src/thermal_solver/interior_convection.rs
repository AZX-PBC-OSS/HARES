//! Two-sided StarMesh Schur/Norton interior TARP convection projection.
//!
//! Every conditioned interior RC surface in StarMesh mode carries an exact
//! Schur map of its floating surface node. Each step reconstructs the true
//! surface temperature, evaluates the EnergyPlus `CalcASHRAEDetailedIntConvCoeff`
//! interior TARP coefficient, and applies the difference from the A-matrix's
//! frozen ASHRAE Simple film as an equal-and-opposite surface-to-zone input
//! transfer. The transfer is solved as a monotone backward-Euler balance, so
//! the First Law holds to machine precision in both the `h_live > h_static`
//! and `h_live < h_static` regimes.

use hares_physics::film_coefficients::{InteriorConvectionPrepared, TARP_LOW_H_CONV_LIMIT_W_M2_K};
use hares_physics::scalar_solver::{ScalarSample, ScalarSolveError, safeguarded_newton};
use hares_types::{HaresError, ZoneId};
use nalgebra::DVector;
use thiserror::Error;

use super::ActiveModelToken;
use super::ThermalSolver;
use super::config::InteriorConvectionSurface;
use super::interior_exchange::{factor_dense_lu, solve_dense_lu_factored};

/// Maximum safeguarded-Newton iterations for one scalar interior convection
/// balance. The balance is a strictly increasing quartic in the cube root of
/// the temperature difference.
const INTERIOR_CONVECTION_MAX_ITERATIONS: u32 = 64;

/// Convergence tolerance on the surface-to-air difference [K] for the scalar
/// interior convection balance.
const INTERIOR_CONVECTION_TOLERANCE_K: f64 = 1e-12;

/// Maximum Gauss-Seidel sweeps for a coupled multi-surface interior convection
/// solve.
const INTERIOR_CONVECTION_COUPLED_MAX_ITERATIONS: usize = 64;

/// Relative flux residual tolerance for the coupled interior convection solve.
pub(super) const INTERIOR_CONVECTION_FLUX_REL_TOLERANCE: f64 = 1e-12;

/// Fixed-point iteration cap for the ideal-capacity interior convection fold.
const INTERIOR_CONVECTION_CAPACITY_MAX_ITERATIONS: usize = 32;

/// Convergence tolerance [W] on the pre-transfer zone input for the
/// ideal-capacity interior convection fold.
const INTERIOR_CONVECTION_CAPACITY_TOLERANCE_W: f64 = 1e-7;

/// Failure modes of the scalar interior TARP balance.
#[derive(Debug, Clone, PartialEq, Error)]
pub(super) enum InteriorConvectionScalarError {
    #[error("invalid scalar input: {0}")]
    InvalidInput(&'static str),
    #[error("Thevenin stability condition failed: 1 - r_eff*A*h_static = {margin}")]
    TheveninCondition { margin: f64 },
    #[error("scalar balance solve failed: {0}")]
    Solver(#[source] ScalarSolveError),
    #[error(
        "scalar balance residual {residual} K exceeds tolerance {tolerance} K (x0={x0}, x={x})"
    )]
    Residual {
        x0: f64,
        x: f64,
        residual: f64,
        tolerance: f64,
    },
}

/// Typed failure modes of the two-sided interior convection projection.
#[derive(Debug, Clone, PartialEq, Error)]
pub(super) enum InteriorConvectionProjectionError {
    #[error(
        "interior convection projection for surface {surface_index} produced a non-positive \
         effective resistance {r_eff} K/W"
    )]
    EffectiveResistance { surface_index: usize, r_eff: f64 },
    #[error(
        "interior convection projection for surface {surface_index} violates the Thevenin \
         condition: 1 - r_eff*A*h_static = {margin} (r_eff={r_eff}, area={area_m2}, \
         h_static={h_static_w_m2_k})"
    )]
    TheveninCondition {
        surface_index: usize,
        r_eff: f64,
        area_m2: f64,
        h_static_w_m2_k: f64,
        margin: f64,
    },
    #[error("interior convection projection for surface {surface_index} failed: {source}")]
    ScalarBalance {
        surface_index: usize,
        #[source]
        source: InteriorConvectionScalarError,
    },
    #[error(
        "interior convection solve did not converge in {iterations} iterations: \
         residual {residual_w} exceeds tolerance {tolerance_w}"
    )]
    NonConvergence {
        iterations: usize,
        residual_w: f64,
        tolerance_w: f64,
    },
    #[error(
        "interior convection projection: active ventilation model {model_index} has no \
         precomputed transfer response"
    )]
    MissingModelResponse { model_index: usize },
    #[error("interior convection projection operation failed: {detail}")]
    Operation { detail: String },
}

impl From<InteriorConvectionProjectionError> for HaresError {
    fn from(err: InteriorConvectionProjectionError) -> Self {
        HaresError::Envelope(err.to_string())
    }
}

/// Solves the strictly monotone backward-Euler interior TARP balance
///
/// `x + r_eff_area * (h_live(x) - h_static) * x = x0`
///
/// for the signed surface-to-air difference `x` in the branch selected by the
/// sign of `x0`, where `h_live(x)` is the detailed interior TARP coefficient
/// clamped from below at [`TARP_LOW_H_CONV_LIMIT_W_M2_K`].
///
/// Returns `(x, delta_h)` with `delta_h = h_live(x) - h_static`. Substituting
/// `y = |x|^(1/3)` turns the balance in a fixed orientation branch into a
/// strictly increasing quartic in `y`; the Thevenin condition
/// `1 - r_eff_area * h_static > 0` guarantees a positive coefficient for every
/// positive `h_live`, so the root preserves the sign of `x0` and is
/// unconditionally stable for either sign of `delta_h`.
pub(super) fn solve_interior_tarp_convection(
    x0: f64,
    r_eff_area: f64,
    prepared: &InteriorConvectionPrepared,
    h_static: f64,
) -> std::result::Result<(f64, f64), InteriorConvectionScalarError> {
    if !x0.is_finite()
        || !r_eff_area.is_finite()
        || !h_static.is_finite()
        || r_eff_area < 0.0
        || h_static < 0.0
    {
        return Err(InteriorConvectionScalarError::InvalidInput(
            "delta-T must be finite; effective resistance times area and h_static must be finite and non-negative",
        ));
    }
    let theta = 1.0 - r_eff_area * h_static;
    if !theta.is_finite() || theta <= 0.0 {
        return Err(InteriorConvectionScalarError::TheveninCondition { margin: theta });
    }
    if x0 == 0.0 {
        let delta_h = prepared.h_w_m2_k(0.0) - h_static;
        return Ok((0.0, delta_h));
    }
    if r_eff_area == 0.0 {
        let delta_h = prepared.h_w_m2_k(x0) - h_static;
        return Ok((x0, delta_h));
    }
    let slope = if x0 > 0.0 {
        prepared.surface_warmer_slope_w_m2_k43()
    } else {
        prepared.surface_cooler_slope_w_m2_k43()
    };
    if !slope.is_finite() || slope <= 0.0 {
        return Err(InteriorConvectionScalarError::InvalidInput(
            "prepared TARP slope must be finite and positive",
        ));
    }
    let sign = if x0 > 0.0 { 1.0 } else { -1.0 };
    let abs_x0 = x0.abs();
    let h_low = TARP_LOW_H_CONV_LIMIT_W_M2_K;
    let denom_low = theta + r_eff_area * h_low;
    let u_hi = abs_x0 / denom_low;
    let y_hi = libm::cbrt(u_hi);
    let clamp_y = h_low / slope;
    let (y, h_live) = if y_hi <= clamp_y {
        (y_hi, h_low)
    } else {
        let lo = clamp_y;
        let hi = y_hi;
        let eval = |y: f64| -> ScalarSample {
            let h = slope * y;
            let y2 = y * y;
            let y3 = y2 * y;
            let residual = y3 * (theta + r_eff_area * h) - abs_x0;
            let derivative = y2 * (3.0 * theta + 4.0 * r_eff_area * h);
            ScalarSample {
                residual,
                derivative,
            }
        };
        let f_hi = eval(hi);
        let initial = if f_hi.derivative.is_finite() && f_hi.derivative > 0.0 {
            hi - f_hi.residual / f_hi.derivative
        } else {
            0.5 * (lo + hi)
        };
        let y_tol = (INTERIOR_CONVECTION_TOLERANCE_K / (3.0 * hi * hi).max(1.0)).max(1e-15);
        let root = safeguarded_newton(
            lo,
            hi,
            initial,
            y_tol,
            INTERIOR_CONVECTION_MAX_ITERATIONS,
            eval,
        )
        .map_err(InteriorConvectionScalarError::Solver)?;
        (root, slope * root)
    };
    let u = y * y * y;
    let x = sign * u;
    let delta_h = h_live - h_static;
    let residual = x + r_eff_area * delta_h * x - x0;
    let tolerance = 1e-10 * x0.abs().max(1.0);
    if !residual.is_finite() || residual.abs() > tolerance {
        return Err(InteriorConvectionScalarError::Residual {
            x0,
            x,
            residual,
            tolerance,
        });
    }
    Ok((x, delta_h))
}

pub(super) fn validate_diagonal_port(
    surface_index: usize,
    surface: &InteriorConvectionSurface,
    r_eff: f64,
) -> std::result::Result<(), InteriorConvectionProjectionError> {
    if !r_eff.is_finite() || r_eff <= 0.0 {
        return Err(InteriorConvectionProjectionError::EffectiveResistance {
            surface_index,
            r_eff,
        });
    }
    let margin = 1.0 - r_eff * surface.area_m2 * surface.h_static_w_m2_k;
    if !margin.is_finite() || margin <= 0.0 {
        return Err(InteriorConvectionProjectionError::TheveninCondition {
            surface_index,
            r_eff,
            area_m2: surface.area_m2,
            h_static_w_m2_k: surface.h_static_w_m2_k,
            margin,
        });
    }
    Ok(())
}

fn map_scalar_error(
    surface_index: usize,
    err: InteriorConvectionScalarError,
) -> InteriorConvectionProjectionError {
    InteriorConvectionProjectionError::ScalarBalance {
        surface_index,
        source: err,
    }
}

fn reconstruction_input_weight(surface: &InteriorConvectionSurface, col: usize) -> f64 {
    let mut weight = if surface.surface_input_col == col {
        surface.r_th_k_w
    } else {
        0.0
    };
    for &(c, w) in &surface.temp_from_ext {
        if c == col {
            weight += w;
        }
    }
    for &(c, w) in &surface.cross_surface_inputs {
        if c == col {
            weight += w;
        }
    }
    weight
}

/// The signed surface-air difference response of `surface` to a unit
/// equal-and-opposite transfer on `port`, returned negated as the effective
/// resistance `R_port` entry.
pub(super) fn interior_convection_r_port_entry(
    surface: &InteriorConvectionSurface,
    port: &InteriorConvectionSurface,
    response: &[f64],
) -> f64 {
    let mut state_projection = 0.0;
    for &(row, weight) in &surface.temp_from_state {
        state_projection += weight * response[row];
    }
    let delta_t_surface = state_projection
        + reconstruction_input_weight(surface, port.zone_input_col)
        - reconstruction_input_weight(surface, port.surface_input_col);
    let delta_t_zone = response[surface.zone_state_row];
    -(delta_t_surface - delta_t_zone)
}

/// The port-pair input-weight constant `w(zone_col) - w(surface_col)` for
/// every `(surface, port)` pair, precomputed at construction so the per-step
/// response update does not rescan each surface's ext/cross input lists.
pub(super) fn build_interior_convection_r_port_constants(
    surfaces: &[InteriorConvectionSurface],
) -> Vec<f64> {
    let n = surfaces.len();
    let mut constants = vec![0.0_f64; n * n];
    for j in 0..n {
        let port = &surfaces[j];
        for i in 0..n {
            let surface = &surfaces[i];
            constants[i * n + j] = reconstruction_input_weight(surface, port.zone_input_col)
                - reconstruction_input_weight(surface, port.surface_input_col);
        }
    }
    constants
}

/// [`interior_convection_r_port_entry_rows`] with the port-pair input-weight
/// constant already precomputed.
#[inline]
pub(super) fn interior_convection_r_port_entry_rows_with_const(
    surface: &InteriorConvectionSurface,
    response: &[f64],
    row_local: &[usize],
    input_weight_constant: f64,
) -> f64 {
    let mut state_projection = 0.0;
    for &(row, weight) in &surface.temp_from_state {
        state_projection += weight * response[row_local[row]];
    }
    let delta_t_surface = state_projection + input_weight_constant;
    let delta_t_zone = response[row_local[surface.zone_state_row]];
    -(delta_t_surface - delta_t_zone)
}

/// Builds the `n_surface x n_surface` port interaction response matrix for one
/// model variant's unit transfer responses.
pub(super) fn build_interior_convection_r_port(
    surfaces: &[InteriorConvectionSurface],
    responses: &[DVector<f64>],
) -> Vec<f64> {
    let n = surfaces.len();
    let mut r_port = vec![0.0_f64; n * n];
    for (j, response) in responses.iter().enumerate() {
        for (i, surface) in surfaces.iter().enumerate() {
            r_port[i * n + j] =
                interior_convection_r_port_entry(surface, &surfaces[j], response.as_slice());
        }
    }
    r_port
}

#[inline(always)]
pub(super) fn tarp_flux_value_y(
    prepared: &InteriorConvectionPrepared,
    h_static: f64,
    area: f64,
    y: f64,
) -> f64 {
    let abs_y = y.abs();
    let slope = prepared.slope_for_delta_t(y);
    let raw_h = slope * abs_y;
    let h = raw_h.max(TARP_LOW_H_CONV_LIMIT_W_M2_K);
    let delta_h = h - h_static;
    let y2 = y * y;
    let x = y2 * y;
    area * delta_h * x
}

#[inline(always)]
pub(super) fn tarp_flux_and_derivative_y(
    prepared: &InteriorConvectionPrepared,
    h_static: f64,
    area: f64,
    y: f64,
) -> (f64, f64, f64) {
    let abs_y = y.abs();
    let slope = prepared.slope_for_delta_t(y);
    let raw_h = slope * abs_y;
    let h = raw_h.max(TARP_LOW_H_CONV_LIMIT_W_M2_K);
    let delta_h = h - h_static;
    let y2 = y * y;
    let x = y2 * y;
    let q = area * delta_h * x;
    let dq_dy = if raw_h <= TARP_LOW_H_CONV_LIMIT_W_M2_K {
        3.0 * area * delta_h * y2
    } else {
        area * y2 * (4.0 * slope * abs_y - 3.0 * h_static)
    };
    (x, q, dq_dy)
}

/// Evaluates the coupled TARP balance residuals at `y`, filling `flux`.
/// Returns `(max_residual, max_flux)` or `None` on a non-finite value.
fn tarp_balance_residual_norm(
    y: &[f64],
    x0: &[f64],
    r_port: &[f64],
    surfaces: &[InteriorConvectionSurface],
    prepared: &[InteriorConvectionPrepared],
    flux: &mut [f64],
) -> Option<(f64, f64)> {
    let n = y.len();
    for i in 0..n {
        let surface = &surfaces[i];
        let (_, q, _) = tarp_flux_and_derivative_y(
            &prepared[i],
            surface.h_static_w_m2_k,
            surface.area_m2,
            y[i],
        );
        if !q.is_finite() {
            return None;
        }
        flux[i] = q;
    }
    let mut max_residual = 0.0_f64;
    let mut max_flux = 0.0_f64;
    for i in 0..n {
        let yi = y[i];
        let mut residual = yi * yi * yi - x0[i];
        let row = i * n;
        for j in 0..n {
            residual += r_port[row + j] * flux[j];
        }
        if !residual.is_finite() {
            return None;
        }
        max_residual = max_residual.max(residual.abs());
        max_flux = max_flux.max(flux[i].abs());
    }
    Some((max_residual, max_flux))
}

#[inline(always)]
fn factor_diagonally_dominant<const N: usize>(jac: &mut [f64]) -> bool {
    let n = N;
    for k in 0..n {
        let pivot_offset = k * n + k;
        let pivot = jac[pivot_offset];
        if !pivot.is_finite() || pivot.abs() < 1e-24 {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        let row_base = k * n;
        for i in k + 1..n {
            let row_offset = i * n;
            let factor = jac[row_offset + k] * inv_pivot;
            jac[row_offset + k] = factor;
            if factor != 0.0 {
                for j in k + 1..n {
                    jac[row_offset + j] -= factor * jac[row_base + j];
                }
            }
        }
    }
    true
}

#[inline(always)]
fn solve_factored_lu<const N: usize>(jac: &[f64], rhs: &mut [f64]) -> bool {
    let n = N;
    for i in 0..n {
        let row_offset = i * n;
        let mut value = rhs[i];
        for j in 0..i {
            value -= jac[row_offset + j] * rhs[j];
        }
        rhs[i] = value;
    }
    for i in (0..n).rev() {
        let row_offset = i * n;
        let mut value = rhs[i];
        for j in i + 1..n {
            value -= jac[row_offset + j] * rhs[j];
        }
        let diag = jac[row_offset + i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let v = value / diag;
        if !v.is_finite() {
            return false;
        }
        rhs[i] = v;
    }
    true
}

/// Dense Newton solve of the coupled multi-surface TARP balance
/// `x_i + sum_j R_port[i,j] * q_j(x_j) = x0_i`, carried in the signed
/// cube-root coordinate `x_j = y_j^3` so every iteration is polynomial and
/// performs no cube root. Each Newton iteration assembles and factors the
/// current small Jacobian (strongly diagonally dominant, changing only
/// through y); a false result lets the caller run the original bounded
/// Gauss-Seidel path unchanged.
#[expect(
    clippy::too_many_arguments,
    reason = "the Newton solve borrows its fixed inputs and preallocated per-solve scratch slices separately to stay allocation-free"
)]
fn solve_coupled_tarp_newton<const N: usize>(
    surfaces: &[InteriorConvectionSurface],
    prepared: &[InteriorConvectionPrepared],
    r_port: &[f64],
    x0: &[f64],
    y_buf: &mut [f64],
    dq_dy_buf: &mut [f64],
    jac: &mut [f64],
    rhs: &mut [f64],
    flux: &mut [f64],
    prev_x0: &mut [f64],
    warm_start: bool,
) -> bool {
    let n = N;
    if surfaces.len() != n
        || prepared.len() != n
        || y_buf.len() != n
        || dq_dy_buf.len() != n
        || rhs.len() != n
        || flux.len() != n
        || jac.len() < n * n
        || x0.len() != n
        || r_port.len() < n * n
    {
        return false;
    }
    let y = &mut y_buf[..n];
    let dq = &mut dq_dy_buf[..n];
    let rhs = &mut rhs[..n];
    let flux = &mut flux[..n];
    let prev_x0 = &mut prev_x0[..n];
    let warm_valid = warm_start
        && y.iter().all(|value| value.is_finite())
        && prev_x0.iter().all(|value| value.is_finite());
    if warm_valid {
        for i in 0..n {
            let old = prev_x0[i];
            let new = x0[i];
            if old != 0.0 && new / old > 0.0 {
                let ratio = new / old;
                let delta = ratio - 1.0;
                let scale = if ratio > 0.5 && ratio < 2.0 {
                    1.0 + delta / 3.0 - delta * delta / 9.0 + 5.0 * delta * delta * delta / 81.0
                } else {
                    libm::cbrt(ratio)
                };
                y[i] *= scale;
            } else if new != old {
                y[i] = libm::cbrt(new);
            }
        }
    } else {
        for i in 0..n {
            let xi = x0[i];
            if !xi.is_finite() {
                return false;
            }
            let surface = &surfaces[i];
            let area = surface.area_m2;
            let h_static = surface.h_static_w_m2_k;
            let r_diag = r_port[i * n + i];
            let abs_x = xi.abs();
            let mut y_abs = libm::cbrt(abs_x);
            if abs_x > 0.0 {
                let slope = prepared[i].slope_for_delta_t(xi);
                let theta = 1.0 - r_diag * area * h_static;
                let b = r_diag * area * slope;
                if theta.is_finite() && theta > 0.0 && b.is_finite() && b >= 0.0 {
                    let y2 = y_abs * y_abs;
                    let residual = y2 * y_abs * (theta + b * y_abs) - abs_x;
                    let derivative = y2 * (3.0 * theta + 4.0 * b * y_abs);
                    if derivative.is_finite() && derivative > 0.0 {
                        let candidate = y_abs - residual / derivative;
                        if candidate.is_finite() && candidate > 0.0 {
                            y_abs = candidate;
                        }
                    }
                }
            }
            y[i] = if xi < 0.0 { -y_abs } else { y_abs };
        }
    }
    prev_x0.copy_from_slice(x0);
    for _iteration in 0..12 {
        for i in 0..n {
            let surface = &surfaces[i];
            let (_, q, dq_i) = tarp_flux_and_derivative_y(
                &prepared[i],
                surface.h_static_w_m2_k,
                surface.area_m2,
                y[i],
            );
            if !q.is_finite() || !dq_i.is_finite() {
                return false;
            }
            flux[i] = q;
            dq[i] = dq_i;
        }
        let mut max_residual = 0.0_f64;
        let mut max_flux = 0.0_f64;
        for i in 0..n {
            let yi = y[i];
            let mut residual = yi * yi * yi - x0[i];
            let row_offset = i * n;
            for j in 0..n {
                residual += r_port[row_offset + j] * flux[j];
            }
            if !residual.is_finite() {
                return false;
            }
            rhs[i] = -residual;
            max_residual = max_residual.max(residual.abs());
            max_flux = max_flux.max(flux[i].abs());
        }
        let tolerance = INTERIOR_CONVECTION_FLUX_REL_TOLERANCE * (1.0 + max_flux);
        if max_residual <= tolerance {
            return true;
        }
        {
            for i in 0..n {
                let row_offset = i * n;
                for j in 0..n {
                    jac[row_offset + j] = r_port[row_offset + j] * dq[j];
                }
                jac[row_offset + i] += 3.0 * y[i] * y[i];
            }
            if !factor_diagonally_dominant::<N>(jac) {
                return false;
            }
        }
        if !solve_factored_lu::<N>(jac, rhs) {
            return false;
        }
        let mut max_step = 0.0_f64;
        let mut scale = 0.0_f64;
        for i in 0..n {
            max_step = max_step.max(rhs[i].abs());
            scale = scale.max(y[i].abs());
        }
        if max_step <= 4.0 * (1.0 + scale) {
            for (y_slot, &step) in y.iter_mut().zip(rhs.iter()) {
                *y_slot += step;
                if !y_slot.is_finite() {
                    return false;
                }
            }
            continue;
        }
        let mut accepted = false;
        let mut alpha = 1.0_f64;
        for _ in 0..6 {
            for i in 0..n {
                let candidate = y[i] + alpha * rhs[i];
                if !candidate.is_finite() {
                    return false;
                }
                dq[i] = candidate;
            }
            if let Some((trial_residual, _)) =
                tarp_balance_residual_norm(dq, x0, r_port, surfaces, prepared, flux)
                && trial_residual < max_residual
            {
                y.copy_from_slice(dq);
                accepted = true;
                break;
            }
            alpha *= 0.5;
        }
        if !accepted {
            return false;
        }
    }
    false
}

#[inline(always)]
fn factor_diagonally_dominant_six(jac: &mut [f64; 36]) -> bool {
    for k in 0..6 {
        let pivot = jac[k * 6 + k];
        if !pivot.is_finite() || pivot.abs() < 1e-24 {
            return false;
        }
        let inv_pivot = 1.0 / pivot;
        for i in k + 1..6 {
            let factor = jac[i * 6 + k] * inv_pivot;
            jac[i * 6 + k] = factor;
            if factor != 0.0 {
                for j in k + 1..6 {
                    jac[i * 6 + j] -= factor * jac[k * 6 + j];
                }
            }
        }
    }
    true
}

#[inline(always)]
fn solve_factored_lu_six(jac: &[f64; 36], rhs: &mut [f64; 6]) -> bool {
    for i in 0..6 {
        let mut value = rhs[i];
        for j in 0..i {
            value -= jac[i * 6 + j] * rhs[j];
        }
        rhs[i] = value;
    }
    for i in (0..6).rev() {
        let mut value = rhs[i];
        for j in i + 1..6 {
            value -= jac[i * 6 + j] * rhs[j];
        }
        let diag = jac[i * 6 + i];
        if !diag.is_finite() || diag == 0.0 {
            return false;
        }
        let v = value / diag;
        if !v.is_finite() {
            return false;
        }
        rhs[i] = v;
    }
    true
}

/// Six-surface specialization of the coupled TARP Newton solve, kept in
/// fixed arrays so the common single-zone enclosure gets fully unrolled,
/// bounds-check-free arithmetic while preserving the exact iteration order
/// of the generic solver.
#[expect(
    clippy::too_many_arguments,
    reason = "the six-surface solver borrows its fixed inputs and preallocated scratch slices separately to stay allocation-free"
)]
fn solve_coupled_tarp_newton_six(
    surfaces: &[InteriorConvectionSurface],
    prepared: &[InteriorConvectionPrepared],
    r_port: &[f64],
    x0: &[f64],
    y_buf: &mut [f64],
    dq_dy_buf: &mut [f64],
    jac: &mut [f64],
    rhs_buf: &mut [f64],
    flux_buf: &mut [f64],
    prev_x0_buf: &mut [f64],
    warm_start: bool,
) -> bool {
    if surfaces.len() < 6
        || prepared.len() < 6
        || r_port.len() < 36
        || x0.len() < 6
        || y_buf.len() < 6
        || dq_dy_buf.len() < 6
        || jac.len() < 36
        || rhs_buf.len() < 6
        || flux_buf.len() < 6
        || prev_x0_buf.len() < 6
    {
        return false;
    }
    let surfaces: &[InteriorConvectionSurface; 6] =
        surfaces.first_chunk::<6>().expect("length checked above");
    let prepared: &[InteriorConvectionPrepared; 6] =
        prepared.first_chunk::<6>().expect("length checked above");
    let r_port: &[f64; 36] = r_port.first_chunk::<36>().expect("length checked above");
    let x0: &[f64; 6] = x0.first_chunk::<6>().expect("length checked above");
    let y: &mut [f64; 6] = y_buf.first_chunk_mut::<6>().expect("length checked above");
    let dq: &mut [f64; 6] = dq_dy_buf
        .first_chunk_mut::<6>()
        .expect("length checked above");
    let jac: &mut [f64; 36] = jac.first_chunk_mut::<36>().expect("length checked above");
    let rhs: &mut [f64; 6] = rhs_buf
        .first_chunk_mut::<6>()
        .expect("length checked above");
    let flux: &mut [f64; 6] = flux_buf
        .first_chunk_mut::<6>()
        .expect("length checked above");
    let prev_x0: &mut [f64; 6] = prev_x0_buf
        .first_chunk_mut::<6>()
        .expect("length checked above");
    let warm_valid = warm_start
        && y.iter().all(|value| value.is_finite())
        && prev_x0.iter().all(|value| value.is_finite());
    if warm_valid {
        for i in 0..6 {
            let old = prev_x0[i];
            let new = x0[i];
            if old != 0.0 && new / old > 0.0 {
                let ratio = new / old;
                let delta = ratio - 1.0;
                let scale = if ratio > 0.5 && ratio < 2.0 {
                    1.0 + delta / 3.0 - delta * delta / 9.0 + 5.0 * delta * delta * delta / 81.0
                } else {
                    libm::cbrt(ratio)
                };
                y[i] *= scale;
            } else if new != old {
                y[i] = libm::cbrt(new);
            }
        }
    } else {
        for i in 0..6 {
            let xi = x0[i];
            if !xi.is_finite() {
                return false;
            }
            let surface = &surfaces[i];
            let area = surface.area_m2;
            let h_static = surface.h_static_w_m2_k;
            let r_diag = r_port[i * 6 + i];
            let abs_x = xi.abs();
            let mut y_abs = libm::cbrt(abs_x);
            if abs_x > 0.0 {
                let slope = prepared[i].slope_for_delta_t(xi);
                let theta = 1.0 - r_diag * area * h_static;
                let b = r_diag * area * slope;
                if theta.is_finite() && theta > 0.0 && b.is_finite() && b >= 0.0 {
                    let y2 = y_abs * y_abs;
                    let residual = y2 * y_abs * (theta + b * y_abs) - abs_x;
                    let derivative = y2 * (3.0 * theta + 4.0 * b * y_abs);
                    if derivative.is_finite() && derivative > 0.0 {
                        let candidate = y_abs - residual / derivative;
                        if candidate.is_finite() && candidate > 0.0 {
                            y_abs = candidate;
                        }
                    }
                }
            }
            y[i] = if xi < 0.0 { -y_abs } else { y_abs };
        }
    }
    prev_x0.copy_from_slice(x0);
    for _iteration in 0..12 {
        for i in 0..6 {
            let surface = &surfaces[i];
            let (_, q, dq_i) = tarp_flux_and_derivative_y(
                &prepared[i],
                surface.h_static_w_m2_k,
                surface.area_m2,
                y[i],
            );
            if !q.is_finite() || !dq_i.is_finite() {
                return false;
            }
            flux[i] = q;
            dq[i] = dq_i;
        }
        let mut max_residual = 0.0_f64;
        let mut max_flux = 0.0_f64;
        for i in 0..6 {
            let yi = y[i];
            let mut residual = yi * yi * yi - x0[i];
            let row = i * 6;
            for j in 0..6 {
                residual += r_port[row + j] * flux[j];
            }
            if !residual.is_finite() {
                return false;
            }
            rhs[i] = -residual;
            max_residual = max_residual.max(residual.abs());
            max_flux = max_flux.max(flux[i].abs());
        }
        let tolerance = INTERIOR_CONVECTION_FLUX_REL_TOLERANCE * (1.0 + max_flux);
        if max_residual <= tolerance {
            return true;
        }
        {
            for i in 0..6 {
                let row = i * 6;
                for j in 0..6 {
                    jac[row + j] = r_port[row + j] * dq[j];
                }
                jac[row + i] += 3.0 * y[i] * y[i];
            }
            if !factor_diagonally_dominant_six(jac) {
                return false;
            }
        }
        if !solve_factored_lu_six(jac, rhs) {
            return false;
        }
        let mut max_step = 0.0_f64;
        let mut scale = 0.0_f64;
        for i in 0..6 {
            max_step = max_step.max(rhs[i].abs());
            scale = scale.max(y[i].abs());
        }
        if max_step <= 4.0 * (1.0 + scale) {
            for i in 0..6 {
                y[i] += rhs[i];
                if !y[i].is_finite() {
                    return false;
                }
            }
            continue;
        }
        let mut accepted = false;
        let mut alpha = 1.0_f64;
        for _ in 0..6 {
            for i in 0..6 {
                let candidate = y[i] + alpha * rhs[i];
                if !candidate.is_finite() {
                    return false;
                }
                dq[i] = candidate;
            }
            if let Some((trial_residual, _)) =
                tarp_balance_residual_norm(dq, x0, r_port, surfaces, prepared, flux)
                && trial_residual < max_residual
            {
                y.copy_from_slice(dq);
                accepted = true;
                break;
            }
            alpha *= 0.5;
        }
        if !accepted {
            return false;
        }
    }
    false
}

impl ThermalSolver {
    /// Applies the equal-and-opposite transfers currently stored in
    /// `interior_convection_flux_buf` to `u`.
    pub(super) fn apply_interior_convection_flux_buf(&self, u: &mut DVector<f64>) {
        for (surface, &q) in self
            .config
            .interior_convection_surfaces
            .iter()
            .zip(&self.interior_convection_flux_buf)
        {
            if q != 0.0 {
                u[surface.surface_input_col] -= q;
                u[surface.zone_input_col] += q;
            }
        }
    }

    /// Apply the conservative backward-Euler interior TARP convection
    /// projection to the step's input vector.
    ///
    /// Reconstructs each eligible surface's true temperature through its exact
    /// Schur map, solves the bounded monotone two-sided balance, and transfers
    /// the signed difference from the frozen static film as exact
    /// equal-and-opposite surface and zone inputs so the First Law holds to
    /// machine precision.
    pub(super) fn apply_interior_convection_forcing(
        &mut self,
        u: &mut DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        if self.config.interior_convection_surfaces.is_empty() {
            return Ok(());
        }
        self.interior_convection_fluxes(u)?;
        self.apply_interior_convection_flux_buf(u);
        Ok(())
    }

    /// Computes each surface's signed convection transfer flux [W] for the
    /// pre-transfer input vector `u`, filling `interior_convection_flux_buf`
    /// and leaving the base next-step state in `interior_convection_base_next`.
    pub(super) fn interior_convection_fluxes(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        self.interior_convection_base_next_into(u)?;
        self.interior_convection_surface_fluxes(u)
    }

    /// Computes the base (pre-transfer) next-step state for the input vector
    /// `u` into `interior_convection_base_next`, reusing `solve_scratch.n_x()`
    /// when valid for the active flow model.
    fn interior_convection_base_next_into(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        self.ensure_n_x(false);
        let n_states = self.model.state_dim();
        if self.interior_convection_base_next.len() != n_states {
            self.interior_convection_base_next = DVector::zeros(n_states);
        }
        if self.coupling_buf.is_empty() || self.coupling_is_inert {
            let n_x = self.solve_scratch.n_x();
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.step_from_nx_into(n_x, u, &mut self.interior_convection_base_next);
        } else {
            let result = {
                let n_x = self.solve_scratch.n_x();
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_with_column_coupling_from_nx_into(
                    n_x,
                    u,
                    &mut self.interior_convection_base_next,
                    &mut self.woodbury_scratch,
                )
            };
            result.map_err(|err| InteriorConvectionProjectionError::Operation {
                detail: format!("interior convection base next-state step failed: {err}"),
            })?;
        }
        let mut base_next = std::mem::take(&mut self.interior_convection_base_next);
        let doorway = self.apply_doorway_operator_to_base(&mut base_next);
        self.interior_convection_base_next = base_next;
        doorway.map_err(|err| InteriorConvectionProjectionError::Operation {
            detail: format!("interior convection doorway operator failed: {err}"),
        })?;
        Ok(())
    }

    /// Ensures `interior_convection_r_port_buf` holds the active operator's
    /// `N_surface x N_surface` port interaction response matrix, and validates
    /// every diagonal Thevenin margin once per operator change.
    pub(super) fn prepare_interior_convection_r_port(
        &mut self,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        let n_surfaces = self.config.interior_convection_surfaces.len();
        if n_surfaces == 0 {
            return Ok(());
        }
        let token = ActiveModelToken(self.active_flow_model);
        let coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        let signature = self.active_woodbury_operator_signature();
        if self.interior_convection_r_port_validated
            && self.interior_convection_r_port_valid_model == Some(token)
            && (!coupled
                || (signature.is_some()
                    && self.interior_convection_r_port_valid_generation
                        == signature.unwrap_or(u64::MAX)))
            && self.interior_convection_r_port_valid_coupled == coupled
        {
            return Ok(());
        }
        self.interior_convection_r_port_validated = false;
        self.ensure_doorway_operator().map_err(|err| {
            InteriorConvectionProjectionError::Operation {
                detail: format!("doorway operator build failed: {err}"),
            }
        })?;
        let Self {
            model,
            config,
            active_flow_model,
            interior_convection_responses,
            interior_convection_coupled_responses,
            interior_convection_r_port_buf,
            interior_convection_r_port_const,
            woodbury_scratch,
            interior_exchange_state,
            doorway_connections,
            last_mixing,
            doorway_lu,
            doorway_rhs_buf,
            doorway_g_buf,
            doorway_operator_active,
            ..
        } = self;
        let response = match *active_flow_model {
            None => &interior_convection_responses.base,
            Some(idx) => interior_convection_responses.variants.get(idx).ok_or(
                InteriorConvectionProjectionError::MissingModelResponse { model_index: idx },
            )?,
        };
        if coupled {
            let active_model = match *active_flow_model {
                Some(idx) => &config.ventilation.flow_models[idx].model,
                None => model,
            };
            let rows = interior_exchange_state.needed_rows();
            let row_local = interior_exchange_state.row_local_basis();
            let row_count = rows.len();
            active_model
                .column_coupling_responses_rows_prevalidated_into(
                    &response.d,
                    rows,
                    interior_convection_coupled_responses,
                    woodbury_scratch,
                )
                .map_err(|err| InteriorConvectionProjectionError::Operation {
                    detail: format!("coupled transfer responses failed: {err}"),
                })?;
            for j in 0..n_surfaces {
                let response_buf =
                    &interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                for i in 0..n_surfaces {
                    let surface = &config.interior_convection_surfaces[i];
                    interior_convection_r_port_buf[i * n_surfaces + j] =
                        interior_convection_r_port_entry_rows_with_const(
                            surface,
                            response_buf,
                            row_local,
                            interior_convection_r_port_const[i * n_surfaces + j],
                        );
                }
            }
        } else {
            interior_convection_r_port_buf.copy_from_slice(&response.r_port);
        }
        if *doorway_operator_active && n_surfaces > 0 {
            let n_states = model.state_dim();
            let rows = interior_exchange_state.needed_rows();
            let row_count = rows.len();
            if !coupled {
                for j in 0..n_surfaces {
                    let raw = response.d[j].as_slice();
                    for (local, &row) in rows.iter().enumerate() {
                        interior_convection_coupled_responses[j * row_count + local] = raw[row];
                    }
                }
            }
            Self::apply_doorway_operator_to_row_columns(
                doorway_connections,
                last_mixing,
                doorway_lu,
                doorway_rhs_buf,
                doorway_g_buf,
                n_states,
                rows,
                interior_exchange_state.row_local_basis(),
                interior_convection_coupled_responses,
                n_surfaces,
                true,
            )
            .map_err(|err| InteriorConvectionProjectionError::Operation {
                detail: format!("TARP doorway response failed: {err}"),
            })?;
            for j in 0..n_surfaces {
                let response_buf =
                    &interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                for i in 0..n_surfaces {
                    let surface = &config.interior_convection_surfaces[i];
                    interior_convection_r_port_buf[i * n_surfaces + j] =
                        interior_convection_r_port_entry_rows_with_const(
                            surface,
                            response_buf,
                            interior_exchange_state.row_local_basis(),
                            interior_convection_r_port_const[i * n_surfaces + j],
                        );
                }
            }
        }
        for i in 0..n_surfaces {
            let r_eff = self.interior_convection_r_port_buf[i * n_surfaces + i];
            validate_diagonal_port(i, &self.config.interior_convection_surfaces[i], r_eff)?;
        }
        self.interior_convection_r_port_valid_model = Some(token);
        self.interior_convection_r_port_valid_generation = signature.unwrap_or(u64::MAX);
        self.interior_convection_r_port_valid_coupled = coupled;
        self.interior_convection_r_port_validated = true;
        Ok(())
    }

    /// Returns the next-state response of `zone_row` to a unit
    /// equal-and-opposite transfer on surface `surface_idx` through the active
    /// operator. Requires `prepare_interior_convection_r_port` for coupled
    /// steps.
    pub(super) fn interior_convection_zone_response(
        &self,
        surface_idx: usize,
        zone_row: usize,
    ) -> f64 {
        if (self.coupling_buf.is_empty() || self.coupling_is_inert) && !self.doorway_operator_active
        {
            let response = match self.active_flow_model {
                None => &self.interior_convection_responses.base,
                Some(idx) => &self.interior_convection_responses.variants[idx],
            };
            response.d[surface_idx][zone_row]
        } else {
            let row_count = self.interior_exchange_state.needed_rows().len();
            let local = self.interior_exchange_state.row_local_index(zone_row);
            self.interior_convection_coupled_responses[surface_idx * row_count + local]
        }
    }

    /// Implicit derivative of every surface's TARP transfer flux with respect
    /// to a scalar direction, given the derivative of each unaugmented
    /// surface-air difference. Uses the solved TARP state and coupled port
    /// response matrix currently in the solver scratch. Returns false when the
    /// surface count exceeds the compact dense capacity or factorization fails.
    pub(super) fn interior_convection_tarp_flux_derivative(
        &mut self,
        dx0_dz: &[f64],
        out: &mut [f64],
    ) -> bool {
        let n = self.config.interior_convection_surfaces.len();
        if n == 0 {
            return true;
        }
        if n > 16 || dx0_dz.len() < n || out.len() < n {
            return false;
        }
        let mut dq_dx = [0.0_f64; 16];
        for (i, dq_slot) in dq_dx[..n].iter_mut().enumerate() {
            let surface = &self.config.interior_convection_surfaces[i];
            let mut x = self.interior_convection_x0_buf[i];
            let row = i * n;
            for (j, &flux_j) in self.interior_convection_flux_buf[..n].iter().enumerate() {
                x -= self.interior_convection_r_port_buf[row + j] * flux_j;
            }
            if !x.is_finite() {
                return false;
            }
            let slope_delta = TARP_LOW_H_CONV_LIMIT_W_M2_K - surface.h_static_w_m2_k;
            let low_limit = surface.area_m2 * slope_delta;
            *dq_slot = if x == 0.0 {
                low_limit
            } else {
                let y = if x < 0.0 {
                    -libm::cbrt(-x)
                } else {
                    libm::cbrt(x)
                };
                let (_, _, dq_dy) = tarp_flux_and_derivative_y(
                    &self.prepared_interior_convection[i],
                    surface.h_static_w_m2_k,
                    surface.area_m2,
                    y,
                );
                if !dq_dy.is_finite() {
                    return false;
                }
                let y2 = y * y;
                if y2 == 0.0 {
                    low_limit
                } else {
                    let candidate = dq_dy / (3.0 * y2);
                    if !candidate.is_finite() {
                        return false;
                    }
                    candidate
                }
            };
        }
        for (i, &dx0_i) in dx0_dz[..n].iter().enumerate() {
            let row = i * n;
            for (j, &dq_j) in dq_dx[..n].iter().enumerate() {
                let mut value = self.interior_convection_r_port_buf[row + j] * dq_j;
                if i == j {
                    value += 1.0;
                }
                self.interior_convection_newton_jac_buf[row + j] = value;
            }
            self.interior_convection_newton_rhs_buf[i] = dx0_i;
        }
        let mut pivots = [0usize; 16];
        if !factor_dense_lu(
            &mut self.interior_convection_newton_jac_buf[..n * n],
            n,
            &mut pivots[..n],
        ) {
            return false;
        }
        if !solve_dense_lu_factored(
            &self.interior_convection_newton_jac_buf[..n * n],
            n,
            &pivots[..n],
            &mut self.interior_convection_newton_rhs_buf[..n],
        ) {
            return false;
        }
        for i in 0..n {
            let dx = self.interior_convection_newton_rhs_buf[i];
            if !dx.is_finite() {
                return false;
            }
            out[i] = dq_dx[i] * dx;
        }
        true
    }

    /// Implicit derivative of the TARP zone-temperature contribution with
    /// respect to the capacity zone input `z`, given the derivative of each
    /// surface's unaugmented surface-air difference `dx0/dz`. Returns `None`
    /// when the small dense factorization is unavailable so the caller can
    /// fall back to its secant derivative.
    pub(super) fn interior_convection_tarp_zone_derivative(
        &mut self,
        zone_row: usize,
        dx0_dz: &[f64],
    ) -> Option<f64> {
        let n = self.config.interior_convection_surfaces.len();
        if n == 0 {
            return Some(0.0);
        }
        if n > 16 || dx0_dz.len() < n {
            return None;
        }
        let coupled = (!self.coupling_buf.is_empty() && !self.coupling_is_inert)
            || self.doorway_operator_active;
        let active_flow_model = self.active_flow_model;
        let Self {
            config,
            interior_convection_responses,
            prepared_interior_convection,
            interior_convection_r_port_buf,
            interior_convection_x0_buf,
            interior_convection_flux_buf,
            interior_convection_newton_x_buf,
            interior_convection_newton_dq_dx_buf,
            interior_convection_newton_jac_buf,
            interior_convection_newton_rhs_buf,
            interior_convection_coupled_responses,
            interior_exchange_state,
            ..
        } = self;
        let r_port = &interior_convection_r_port_buf[..n * n];
        for i in 0..n {
            let mut x = interior_convection_x0_buf[i];
            let row = i * n;
            for j in 0..n {
                x -= r_port[row + j] * interior_convection_flux_buf[j];
            }
            if !x.is_finite() {
                return None;
            }
            let y = if x == 0.0 {
                0.0
            } else if x < 0.0 {
                -libm::cbrt(-x)
            } else {
                libm::cbrt(x)
            };
            let surface = &config.interior_convection_surfaces[i];
            let (_, _, dq_dy) = tarp_flux_and_derivative_y(
                &prepared_interior_convection[i],
                surface.h_static_w_m2_k,
                surface.area_m2,
                y,
            );
            if !dq_dy.is_finite() {
                return None;
            }
            interior_convection_newton_x_buf[i] = y;
            interior_convection_newton_dq_dx_buf[i] = dq_dy;
        }
        for i in 0..n {
            let row = i * n;
            for j in 0..n {
                interior_convection_newton_jac_buf[row + j] =
                    r_port[row + j] * interior_convection_newton_dq_dx_buf[j];
            }
            interior_convection_newton_jac_buf[row + i] +=
                3.0 * interior_convection_newton_x_buf[i] * interior_convection_newton_x_buf[i];
            interior_convection_newton_rhs_buf[i] = dx0_dz[i];
        }
        let mut pivots = [0usize; 16];
        if !factor_dense_lu(
            &mut interior_convection_newton_jac_buf[..n * n],
            n,
            &mut pivots[..n],
        ) {
            return None;
        }
        if !solve_dense_lu_factored(
            &interior_convection_newton_jac_buf[..n * n],
            n,
            &pivots[..n],
            &mut interior_convection_newton_rhs_buf[..n],
        ) {
            return None;
        }
        let response = match active_flow_model {
            None => &interior_convection_responses.base,
            Some(idx) => interior_convection_responses.variants.get(idx)?,
        };
        let row_count = interior_exchange_state.needed_rows().len();
        let zone_local = if coupled {
            interior_exchange_state.row_local_index(zone_row)
        } else {
            0
        };
        let mut zone_flux_derivative = 0.0_f64;
        for i in 0..n {
            let zone_response = if coupled {
                interior_convection_coupled_responses[i * row_count + zone_local]
            } else {
                response.d[i][zone_row]
            };
            zone_flux_derivative += zone_response
                * interior_convection_newton_dq_dx_buf[i]
                * interior_convection_newton_rhs_buf[i];
        }
        Some(zone_flux_derivative)
    }

    /// Runs the two-sided interior TARP balance for every surface against the
    /// current `interior_convection_base_next`, filling
    /// `interior_convection_flux_buf`.
    pub(super) fn interior_convection_surface_fluxes(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        self.interior_convection_surface_fluxes_with_warm(u, false)
    }

    /// [`Self::interior_convection_surface_fluxes`] with an explicit cold or
    /// warm Newton start for the coupled multi-surface balance. The warm start
    /// is used only inside a single capacity root solve and never becomes
    /// solver state the next phase or checkpoint depends on.
    pub(super) fn interior_convection_surface_fluxes_with_warm(
        &mut self,
        u: &DVector<f64>,
        warm_start: bool,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        let n_surfaces = self.config.interior_convection_surfaces.len();
        if n_surfaces == 0 {
            return Ok(());
        }
        self.prepare_interior_convection_r_port()?;
        let u_slice = u.as_slice();
        let base_next_slice = self.interior_convection_base_next.as_slice();
        for i in 0..n_surfaces {
            let surface = &self.config.interior_convection_surfaces[i];
            let mut t_surface = surface.r_th_k_w * u_slice[surface.surface_input_col];
            for &(row, weight) in &surface.temp_from_state {
                t_surface += weight * base_next_slice[row];
            }
            for &(col, weight) in &surface.temp_from_ext {
                t_surface += weight * u_slice[col];
            }
            for &(col, weight) in &surface.cross_surface_inputs {
                t_surface += weight * u_slice[col];
            }
            self.interior_convection_x0_buf[i] =
                t_surface - base_next_slice[surface.zone_state_row];
        }
        self.interior_convection_flux_buf.fill(0.0);
        if n_surfaces == 1 {
            let surface = &self.config.interior_convection_surfaces[0];
            let r_eff = self.interior_convection_r_port_buf[0];
            let prepared = self.prepared_interior_convection[0];
            let (x, delta_h) = solve_interior_tarp_convection(
                self.interior_convection_x0_buf[0],
                r_eff * surface.area_m2,
                &prepared,
                surface.h_static_w_m2_k,
            )
            .map_err(|err| map_scalar_error(0, err))?;
            self.interior_convection_flux_buf[0] = delta_h * surface.area_m2 * x;
            return Ok(());
        }
        macro_rules! try_coupled_newton {
            ($dimension:expr) => {
                solve_coupled_tarp_newton::<$dimension>(
                    &self.config.interior_convection_surfaces,
                    &self.prepared_interior_convection,
                    &self.interior_convection_r_port_buf,
                    &self.interior_convection_x0_buf,
                    &mut self.interior_convection_newton_x_buf,
                    &mut self.interior_convection_newton_dq_dx_buf,
                    &mut self.interior_convection_newton_jac_buf,
                    &mut self.interior_convection_newton_rhs_buf,
                    &mut self.interior_convection_flux_buf,
                    &mut self.interior_convection_newton_prev_x0_buf,
                    warm_start,
                )
            };
        }
        let solved = match n_surfaces {
            2 => try_coupled_newton!(2),
            3 => try_coupled_newton!(3),
            4 => try_coupled_newton!(4),
            5 => try_coupled_newton!(5),
            6 => solve_coupled_tarp_newton_six(
                &self.config.interior_convection_surfaces,
                &self.prepared_interior_convection,
                &self.interior_convection_r_port_buf,
                &self.interior_convection_x0_buf,
                &mut self.interior_convection_newton_x_buf,
                &mut self.interior_convection_newton_dq_dx_buf,
                &mut self.interior_convection_newton_jac_buf,
                &mut self.interior_convection_newton_rhs_buf,
                &mut self.interior_convection_flux_buf,
                &mut self.interior_convection_newton_prev_x0_buf,
                warm_start,
            ),
            7 => try_coupled_newton!(7),
            8 => try_coupled_newton!(8),
            _ => false,
        };
        if solved {
            return Ok(());
        }
        self.interior_convection_flux_buf.fill(0.0);
        let mut last_residual = f64::INFINITY;
        let mut last_tolerance = f64::INFINITY;
        for _iteration in 0..INTERIOR_CONVECTION_COUPLED_MAX_ITERATIONS {
            for i in 0..n_surfaces {
                let mut x0_eff = self.interior_convection_x0_buf[i];
                for j in 0..n_surfaces {
                    if j != i {
                        x0_eff -= self.interior_convection_r_port_buf[i * n_surfaces + j]
                            * self.interior_convection_flux_buf[j];
                    }
                }
                let surface = &self.config.interior_convection_surfaces[i];
                let r_eff = self.interior_convection_r_port_buf[i * n_surfaces + i];
                let prepared = self.prepared_interior_convection[i];
                let (x, delta_h) = solve_interior_tarp_convection(
                    x0_eff,
                    r_eff * surface.area_m2,
                    &prepared,
                    surface.h_static_w_m2_k,
                )
                .map_err(|err| map_scalar_error(i, err))?;
                self.interior_convection_flux_buf[i] = delta_h * surface.area_m2 * x;
            }
            let mut max_residual = 0.0_f64;
            let mut max_flux = 0.0_f64;
            for i in 0..n_surfaces {
                let mut x = self.interior_convection_x0_buf[i];
                for j in 0..n_surfaces {
                    x -= self.interior_convection_r_port_buf[i * n_surfaces + j]
                        * self.interior_convection_flux_buf[j];
                }
                let surface = &self.config.interior_convection_surfaces[i];
                let prepared = self.prepared_interior_convection[i];
                let h_live = prepared.h_w_m2_k(x);
                let expected_q = (h_live - surface.h_static_w_m2_k) * surface.area_m2 * x;
                let residual = (self.interior_convection_flux_buf[i] - expected_q).abs();
                max_residual = max_residual.max(residual);
                max_flux = max_flux.max(
                    self.interior_convection_flux_buf[i]
                        .abs()
                        .max(expected_q.abs()),
                );
            }
            let tolerance = INTERIOR_CONVECTION_FLUX_REL_TOLERANCE * (1.0 + max_flux);
            if max_residual <= tolerance {
                return Ok(());
            }
            last_residual = max_residual;
            last_tolerance = tolerance;
        }
        Err(InteriorConvectionProjectionError::NonConvergence {
            iterations: INTERIOR_CONVECTION_COUPLED_MAX_ITERATIONS,
            residual_w: last_residual,
            tolerance_w: last_tolerance,
        })
    }

    /// Folds the nonlinear interior convection transfer into the
    /// ideal-capacity solve's absolute zone-column result, returning
    /// `(pre_transfer_input, fluxes_valid_for_input)`.
    ///
    /// Reuses the base next-step reference and gain column already computed by
    /// the immediately preceding scalar solve tail with zero matvecs. A single
    /// surface serving the target zone solves the coupled fixed point
    /// analytically through the effective folded resistance; multiple surfaces
    /// run the bounded fixed-point iteration. Both paths read the prepared
    /// background and the active operator's precomputed `R_port`.
    pub(super) fn interior_convection_capacity_share(
        &mut self,
        zone: ZoneId,
        total: f64,
        coupled: bool,
    ) -> std::result::Result<(f64, bool), InteriorConvectionProjectionError> {
        #[cfg(any(test, feature = "profiling"))]
        {
            self.ideal_capacity_counters.floor_folds += 1;
        }
        let Some(&zone_row) = self.wiring.zone_state_indices.get(&zone) else {
            return Ok((total, false));
        };
        let Some(&zone_col) = self.wiring.zone_sensible_input_indices.get(&zone) else {
            return Ok((total, false));
        };
        let active_flow_model = self.active_flow_model;
        let (b_zone, n_states) = {
            let model = match active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            (model.b_eff()[(zone_row, zone_col)], model.state_dim())
        };
        if !(b_zone.is_finite() && b_zone > 0.0) {
            return Ok((total, false));
        }
        let n_surfaces = self.config.interior_convection_surfaces.len();
        if n_surfaces == 0
            || !self
                .config
                .interior_convection_surfaces
                .iter()
                .any(|surface| surface.zone_state_row == zone_row)
        {
            return Ok((total, false));
        }
        self.prepare_interior_convection_r_port()?;
        if n_surfaces == 1 {
            let surface = &self.config.interior_convection_surfaces[0];
            if surface.zone_state_row != zone_row {
                return Ok((total, false));
            }
            if surface.surface_input_col != zone_col
                && !surface
                    .temp_from_ext
                    .iter()
                    .any(|&(col, _)| col == zone_col)
                && !surface
                    .cross_surface_inputs
                    .iter()
                    .any(|&(col, _)| col == zone_col)
            {
                let model = match active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let gain_col = model.b_eff().column(zone_col);
                let g_zone = if coupled {
                    self.solve_scratch.gain()[zone_row]
                } else {
                    gain_col[zone_row]
                };
                let base_ref_zone = self.solve_scratch.tail_rhs()[zone_row];
                let pre_u = &self.ideal_background_buf;
                let surface = &self.config.interior_convection_surfaces[0];
                let mut t_surface_total = surface.r_th_k_w * pre_u[surface.surface_input_col];
                let mut alpha = 0.0;
                for &(row, weight) in &surface.temp_from_state {
                    let g = if coupled {
                        self.solve_scratch.gain()[row]
                    } else {
                        gain_col[row]
                    };
                    t_surface_total += weight * (self.solve_scratch.tail_rhs()[row] + g * total);
                    alpha += weight * g;
                }
                for &(col, weight) in &surface.temp_from_ext {
                    t_surface_total += weight * pre_u[col];
                }
                for &(col, weight) in &surface.cross_surface_inputs {
                    t_surface_total += weight * pre_u[col];
                }
                alpha -= g_zone;
                let x0_total = t_surface_total - (base_ref_zone + g_zone * total);
                if !x0_total.is_finite() {
                    return Err(map_scalar_error(
                        0,
                        InteriorConvectionScalarError::InvalidInput(
                            "single-surface capacity fold produced a non-finite surface-air difference",
                        ),
                    ));
                }
                if !(g_zone.is_finite() && g_zone > 0.0) {
                    return Ok((total, false));
                }
                let r_eff = self.interior_convection_r_port_buf[0];
                validate_diagonal_port(0, surface, r_eff)?;
                let beta = self.interior_convection_zone_response(0, zone_row) / g_zone;
                let fold_key = (zone_row, zone_col, self.solve_scratch.gain_cache_key());
                let fold_cached = self.interior_convection_single_fold_valid
                    && self.interior_convection_single_fold_zone_row == fold_key.0
                    && self.interior_convection_single_fold_zone_col == fold_key.1
                    && self.interior_convection_single_fold_gain_key == fold_key.2;
                if !fold_cached {
                    #[cfg(test)]
                    {
                        self.interior_convection_single_fold_misses += 1;
                    }
                    let r_eff_fold = r_eff + alpha * beta;
                    let margin = 1.0 - r_eff_fold * surface.area_m2 * surface.h_static_w_m2_k;
                    if r_eff_fold.is_finite()
                        && r_eff_fold > 0.0
                        && margin.is_finite()
                        && margin > 0.0
                    {
                        self.interior_convection_single_fold_valid = true;
                        self.interior_convection_single_fold_zone_row = fold_key.0;
                        self.interior_convection_single_fold_zone_col = fold_key.1;
                        self.interior_convection_single_fold_gain_key = fold_key.2;
                        self.interior_convection_single_fold_beta = beta;
                        self.interior_convection_single_fold_r_eff = r_eff_fold;
                    } else {
                        self.interior_convection_single_fold_valid = false;
                    }
                }
                if self.interior_convection_single_fold_valid {
                    let surface = &self.config.interior_convection_surfaces[0];
                    let prepared = self.prepared_interior_convection[0];
                    let (x, delta_h) = solve_interior_tarp_convection(
                        x0_total,
                        self.interior_convection_single_fold_r_eff * surface.area_m2,
                        &prepared,
                        surface.h_static_w_m2_k,
                    )
                    .map_err(|err| map_scalar_error(0, err))?;
                    let q = delta_h * surface.area_m2 * x;
                    self.interior_convection_flux_buf.fill(0.0);
                    self.interior_convection_flux_buf[0] = q;
                    return Ok((total - self.interior_convection_single_fold_beta * q, true));
                }
            }
        }
        self.interior_convection_capacity_share_fixed_point(
            zone_row, zone_col, b_zone, n_states, total, coupled,
        )
    }

    /// Multi-surface (and fallback) fixed-point fold for
    /// [`Self::interior_convection_capacity_share`], reading the zero-zone-input
    /// reference state and gain column from `self.solve_scratch`.
    pub(super) fn interior_convection_capacity_share_fixed_point(
        &mut self,
        zone_row: usize,
        zone_col: usize,
        b_zone: f64,
        n_states: usize,
        total: f64,
        coupled: bool,
    ) -> std::result::Result<(f64, bool), InteriorConvectionProjectionError> {
        let active_flow_model = self.active_flow_model;
        if !(b_zone.is_finite() && b_zone > 0.0) {
            return Ok((total, false));
        }
        if self.interior_convection_base_next.len() != n_states {
            self.interior_convection_base_next = DVector::zeros(n_states);
        }
        if self.interior_convection_base_next_ref.len() != n_states {
            self.interior_convection_base_next_ref = DVector::zeros(n_states);
        }
        self.interior_convection_base_next_ref
            .copy_from(self.solve_scratch.tail_rhs());
        self.interior_convection_zone_gain.resize(n_states, 0.0);
        if coupled {
            self.interior_convection_zone_gain
                .copy_from_slice(self.solve_scratch.gain().as_slice());
        } else {
            let model = match active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let b_col = model.b_eff().column(zone_col);
            for row in 0..n_states {
                self.interior_convection_zone_gain[row] = b_col[row];
            }
        }
        let gain_zone = self.interior_convection_zone_gain[zone_row];
        if !(gain_zone.is_finite() && gain_zone > 0.0) {
            return Ok((total, false));
        }
        let n_surfaces = self.config.interior_convection_surfaces.len();
        let mut trial_u = std::mem::take(&mut self.interior_convection_trial_u);
        trial_u.copy_from(&self.ideal_background_buf);
        let mut z = total;
        let mut previous_eval: Option<(f64, f64)> = None;
        let mut last_residual = f64::INFINITY;
        for _ in 0..INTERIOR_CONVECTION_CAPACITY_MAX_ITERATIONS {
            for row in 0..n_states {
                self.interior_convection_base_next[row] = self.interior_convection_base_next_ref
                    [row]
                    + self.interior_convection_zone_gain[row] * z;
            }
            trial_u[zone_col] = z;
            if let Err(err) = self.interior_convection_surface_fluxes(&trial_u) {
                self.interior_convection_trial_u = trial_u;
                return Err(err);
            }
            let mut q_eff = 0.0;
            for i in 0..n_surfaces {
                let response_zone = self.interior_convection_zone_response(i, zone_row);
                q_eff += (response_zone / gain_zone) * self.interior_convection_flux_buf[i];
            }
            let next = total - q_eff;
            let residual = next - z;
            if residual.abs() < INTERIOR_CONVECTION_CAPACITY_TOLERANCE_W {
                self.interior_convection_trial_u = trial_u;
                return Ok((z, true));
            }
            last_residual = residual.abs();
            let secant = previous_eval.and_then(|(z_old, f_old)| {
                let denominator = residual - f_old;
                (denominator.is_finite() && denominator.abs() > 1e-15)
                    .then(|| z - residual * (z - z_old) / denominator)
            });
            previous_eval = Some((z, residual));
            z = match secant {
                Some(candidate) if candidate.is_finite() => candidate,
                _ => next,
            };
        }
        self.interior_convection_trial_u = trial_u;
        Err(InteriorConvectionProjectionError::NonConvergence {
            iterations: INTERIOR_CONVECTION_CAPACITY_MAX_ITERATIONS,
            residual_w: last_residual,
            tolerance_w: INTERIOR_CONVECTION_CAPACITY_TOLERANCE_W,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floor_prepared() -> InteriorConvectionPrepared {
        InteriorConvectionPrepared::new(180.0)
    }

    fn floor_h_static() -> f64 {
        0.948
    }

    #[test]
    fn scalar_balance_covers_both_sides_of_the_static_film() {
        let prepared = floor_prepared();
        let h_static = floor_h_static();
        // A warm sunlit floor: TARP enhanced coefficient exceeds 0.948.
        let (x_high, delta_high) =
            solve_interior_tarp_convection(4.0, 0.5, &prepared, h_static).unwrap();
        assert!(delta_high > 0.0, "h_live > h_static: delta={delta_high}");
        assert!(x_high > 0.0 && x_high < 4.0);
        // A cool floor at small delta-T: TARP reduced coefficient is below 0.948.
        let (x_low, delta_low) =
            solve_interior_tarp_convection(-0.3, 0.5, &prepared, h_static).unwrap();
        assert!(delta_low < 0.0, "h_live < h_static: delta={delta_low}");
        assert!(x_low < 0.0 && x_low.abs() > 0.3);
    }

    #[test]
    fn scalar_balance_respects_thevenin_condition() {
        let prepared = floor_prepared();
        let h_static = floor_h_static();
        let r_bad = 1.0 / h_static;
        let err = solve_interior_tarp_convection(1.0, r_bad, &prepared, h_static)
            .expect_err("margin <= 0 must fail closed");
        assert!(matches!(
            err,
            InteriorConvectionScalarError::TheveninCondition { .. }
        ));
    }

    #[test]
    fn scalar_balance_clamps_near_zero_delta_t() {
        let prepared = floor_prepared();
        let h_static = floor_h_static();
        let (x_zero, delta_zero) =
            solve_interior_tarp_convection(0.0, 0.5, &prepared, h_static).unwrap();
        assert_eq!(x_zero, 0.0);
        assert_eq!(delta_zero, TARP_LOW_H_CONV_LIMIT_W_M2_K - h_static);
        let x0 = 1e-12;
        let (x, delta) = solve_interior_tarp_convection(x0, 0.5, &prepared, h_static).unwrap();
        assert!(x > 0.0 && x.is_finite());
        assert_eq!(delta, TARP_LOW_H_CONV_LIMIT_W_M2_K - h_static);
        let residual = x + 0.5 * delta * x - x0;
        assert!(residual.abs() <= 1e-24, "residual {residual}");
    }
}
