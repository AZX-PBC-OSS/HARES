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
const INTERIOR_CONVECTION_FLUX_REL_TOLERANCE: f64 = 1e-12;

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

fn validate_diagonal_port(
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

    /// Fills `interior_convection_response_buf` with the next-state response
    /// of a unit equal-and-opposite surface-to-zone transfer for surface
    /// `surface_idx` through the active coupled operator.
    fn interior_convection_transfer_response(
        &mut self,
        surface_idx: usize,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        let active_flow_model = self.active_flow_model;
        let response = match active_flow_model {
            None => &self.interior_convection_responses.base,
            Some(idx) => self.interior_convection_responses.variants.get(idx).ok_or(
                InteriorConvectionProjectionError::MissingModelResponse { model_index: idx },
            )?,
        };
        let raw = response.d.get(surface_idx).ok_or_else(|| {
            InteriorConvectionProjectionError::Operation {
                detail: format!(
                    "interior convection surface {surface_idx} has no precomputed transfer \
                     response for active ventilation model {active_flow_model:?}"
                ),
            }
        })?;
        if self.coupling_buf.is_empty() || self.coupling_is_inert {
            self.interior_convection_response_buf.copy_from(raw);
        } else {
            let result = {
                let model = match active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.column_coupling_response_into(
                    raw,
                    &mut self.interior_convection_response_buf,
                    &mut self.woodbury_scratch,
                )
            };
            result.map_err(|err| InteriorConvectionProjectionError::Operation {
                detail: format!(
                    "coupled transfer response for surface {surface_idx} failed: {err}"
                ),
            })?;
        }
        let mut response = std::mem::take(&mut self.interior_convection_response_buf);
        let doorway = self.apply_doorway_operator_to_base(&mut response);
        self.interior_convection_response_buf = response;
        doorway.map_err(|err| InteriorConvectionProjectionError::Operation {
            detail: format!(
                "interior convection transfer-response doorway operator failed: {err}"
            ),
        })?;
        Ok(())
    }

    /// Ensures `interior_convection_r_port_buf` holds the active operator's
    /// `N_surface x N_surface` port interaction response matrix.
    fn prepare_interior_convection_r_port(
        &mut self,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        let n_surfaces = self.config.interior_convection_surfaces.len();
        if n_surfaces == 0 {
            return Ok(());
        }
        if (self.coupling_buf.is_empty() || self.coupling_is_inert)
            && !self.doorway_mixing_active()
        {
            let response = match self.active_flow_model {
                None => &self.interior_convection_responses.base,
                Some(idx) => self.interior_convection_responses.variants.get(idx).ok_or(
                    InteriorConvectionProjectionError::MissingModelResponse { model_index: idx },
                )?,
            };
            self.interior_convection_r_port_buf
                .copy_from_slice(&response.r_port);
            return Ok(());
        }
        let token = ActiveModelToken(self.active_flow_model);
        if self.interior_convection_coupled_r_port_token == Some(token) {
            return Ok(());
        }
        let n_states = self.model.state_dim();
        for j in 0..n_surfaces {
            self.interior_convection_transfer_response(j)?;
            let response_buf = &self.interior_convection_response_buf;
            self.interior_convection_coupled_responses[j * n_states..(j + 1) * n_states]
                .copy_from_slice(response_buf.as_slice());
            for i in 0..n_surfaces {
                let surface = &self.config.interior_convection_surfaces[i];
                let port = &self.config.interior_convection_surfaces[j];
                self.interior_convection_r_port_buf[i * n_surfaces + j] =
                    interior_convection_r_port_entry(surface, port, response_buf.as_slice());
            }
        }
        self.interior_convection_coupled_r_port_token = Some(token);
        Ok(())
    }

    /// Returns the next-state response of `zone_row` to a unit
    /// equal-and-opposite transfer on surface `surface_idx` through the active
    /// operator. Requires `prepare_interior_convection_r_port` for coupled
    /// steps.
    fn interior_convection_zone_response(&self, surface_idx: usize, zone_row: usize) -> f64 {
        if (self.coupling_buf.is_empty() || self.coupling_is_inert)
            && !self.doorway_mixing_active()
        {
            let response = match self.active_flow_model {
                None => &self.interior_convection_responses.base,
                Some(idx) => &self.interior_convection_responses.variants[idx],
            };
            response.d[surface_idx][zone_row]
        } else {
            let n_states = self.model.state_dim();
            self.interior_convection_coupled_responses[surface_idx * n_states + zone_row]
        }
    }

    /// Runs the two-sided interior TARP balance for every surface against the
    /// current `interior_convection_base_next`, filling
    /// `interior_convection_flux_buf`.
    fn interior_convection_surface_fluxes(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), InteriorConvectionProjectionError> {
        let n_surfaces = self.config.interior_convection_surfaces.len();
        if n_surfaces == 0 {
            return Ok(());
        }
        self.prepare_interior_convection_r_port()?;
        for i in 0..n_surfaces {
            let surface = &self.config.interior_convection_surfaces[i];
            let mut t_surface = surface.r_th_k_w * u[surface.surface_input_col];
            for &(row, weight) in &surface.temp_from_state {
                t_surface += weight * self.interior_convection_base_next[row];
            }
            for &(col, weight) in surface
                .temp_from_ext
                .iter()
                .chain(&surface.cross_surface_inputs)
            {
                t_surface += weight * u[col];
            }
            self.interior_convection_x0_buf[i] =
                t_surface - self.interior_convection_base_next[surface.zone_state_row];
            let r_eff = self.interior_convection_r_port_buf[i * n_surfaces + i];
            validate_diagonal_port(i, surface, r_eff)?;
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
