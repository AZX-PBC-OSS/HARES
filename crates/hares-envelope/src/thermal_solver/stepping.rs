//! State-space integration and ideal HVAC capacity solving.
//!
//! Contains `resolve_internal` (the per-timestep ZOH step with full-column
//! Woodbury coupling), the ideal capacity solving method, and design-day
//! autosizing simulation.
//!
//! - `solve_ideal_capacity_for_target`: compute HVAC capacity needed to reach an explicit target
//! - `autosize_design_day_heating`: iterative design-day simulation for heating sizing
//! - `autosize_design_day_cooling`: iterative design-day simulation for cooling sizing
//!
//! All methods operate on pre-allocated buffers owned by `ThermalSolver` -- zero per-step heap
//! allocation.

#[cfg(any(test, debug_assertions))]
use chrono::Datelike as _;
use hares_physics::film_coefficients::tarp_h_natural_with_abs_cos;
use hares_physics::scalar_solver::{ScalarSample, ScalarSolveError, safeguarded_newton};
use hares_physics::solar::{
    clear_sky_irradiance, perez_tilted_irradiance, perez_tilted_irradiance_with_overhang,
    solar_position,
};
use hares_types::{
    DEFAULT_GROUND_ALBEDO, DomainUpdate, EnvironmentState, HaresError, PortSlots,
    SurfaceIrradiance, ZoneId,
};
use nalgebra::{DMatrix, DVector};

use super::ActiveModelToken;
use super::IdealCapacityTarget;
use super::ThermalInputPhase;
use super::ThermalSolver;
use super::config::{AirflowControl, FilmCoefficientModel, StateSpaceWiring, ThermalSolverError};
use super::longwave::SKIN_DAMPING_COUPLING_THRESHOLD;
#[cfg(any(test, debug_assertions))]
use super::solar::resnet_is_winter;
use crate::state_space::{ScalarFreeTail, ScalarSolveTarget};

/// Site coordinates and elevation for the solar-geometry and film-model
/// inputs of the autosizing entry points.
#[derive(Clone, Copy, Debug, Default)]
pub struct SiteLocation {
    /// Site latitude in decimal degrees.
    pub latitude_deg: f64,
    /// Site longitude in decimal degrees.
    pub longitude_deg: f64,
    /// Site elevation in meters above sea level.
    pub elevation_m: f64,
}

/// One prepared scalar ideal-capacity projection: the registered zone's
/// solve-site indices plus the target-independent free tail and coupling mode
/// the directed classification and any full root share.
#[derive(Clone, Copy)]
struct ScalarProjection {
    zone: ZoneId,
    input_idx: usize,
    output_idx: usize,
    free: ScalarFreeTail,
    coupled: bool,
}

/// Targets the directed scalar path rejects at the boundary and hands to the
/// legacy full root: non-finite bounds and malformed or equal bands keep the
/// exact legacy behaviour (including its band resolution and failure
/// accounting).
fn directed_target_needs_legacy_fallback(target: IdealCapacityTarget) -> bool {
    match target {
        IdealCapacityTarget::Fixed(_) => true,
        IdealCapacityTarget::Heating(value) | IdealCapacityTarget::Cooling(value) => {
            !value.is_finite()
        }
        IdealCapacityTarget::Band {
            heating_c,
            cooling_c,
        } => !heating_c.is_finite() || !cooling_c.is_finite() || heating_c >= cooling_c,
    }
}

/// One DC-gain autosize request: the design target, wiring indices, boundary
/// conditions, and iterative opaque-surface irradiance.
#[derive(Clone, Copy, Debug)]
struct DcGainDesign<'a> {
    target_c: f64,
    zone: ZoneId,
    input_idx: usize,
    output_idx: usize,
    design_outdoor_c: f64,
    iterative_irradiance: &'a [SurfaceIrradiance],
    caller: &'a str,
}

/// One exterior surface in the coupled DC-gain steady-state system.
#[derive(Clone, Copy, Debug)]
struct CoupledDcGainSurface {
    surface_index: usize,
    state_idx: usize,
    response_idx: usize,
}

/// Linear model response and surface layout for the coupled DC-gain
/// steady-state Newton solve.
struct CoupledDcGainResponse {
    x_base: DVector<f64>,
    y_base_zone_c: f64,
    x_responses: Vec<DVector<f64>>,
    y_responses: Vec<f64>,
    hvac_response_idx: usize,
    surfaces: Vec<CoupledDcGainSurface>,
    target_c: f64,
    t_ext_c: f64,
}

/// Evaluate the exact nonlinear coupled steady-state residual and, when
/// requested, its analytic Jacobian.
///
/// State rows express `x - x_base - q·g_hvac - Σ J_s(x_s)·g_s`; the final row
/// expresses the zone output temperature minus the target. `J_s` is the exact
/// exterior longwave (plus iterative-branch solar) input injection, so its
/// derivative is local to the surface's state column.
fn coupled_dc_gain_residual(
    work: &ThermalSolver,
    response: &CoupledDcGainResponse,
    x: &DVector<f64>,
    capacity_w: f64,
    iterative_irradiance: &[SurfaceIrradiance],
    build_jacobian: bool,
) -> Result<(DVector<f64>, Option<DMatrix<f64>>), HaresError> {
    let n = x.len();
    let g_hvac = &response.x_responses[response.hvac_response_idx];
    let h_hvac = response.y_responses[response.hvac_response_idx];
    let mut residual = DVector::zeros(n + 1);
    for i in 0..n {
        residual[i] = x[i] - response.x_base[i] - capacity_w * g_hvac[i];
    }
    residual[n] = response.y_base_zone_c + capacity_w * h_hvac - response.target_c;

    let mut jacobian = if build_jacobian {
        let mut matrix = DMatrix::<f64>::zeros(n + 1, n + 1);
        for i in 0..n {
            matrix[(i, i)] = 1.0;
            matrix[(i, n)] = -g_hvac[i];
        }
        matrix[(n, n)] = h_hvac;
        Some(matrix)
    } else {
        None
    };

    for surface in &response.surfaces {
        let injection = work.steady_state_exterior_injection(
            surface.surface_index,
            x[surface.state_idx],
            response.t_ext_c,
            iterative_irradiance,
        )?;
        if !injection.injection_w.is_finite() || !injection.derivative_w_k.is_finite() {
            return Err(HaresError::Envelope(format!(
                "exterior surface {}: non-finite steady-state injection ({}, derivative {})",
                surface.surface_index, injection.injection_w, injection.derivative_w_k
            )));
        }
        let g_surface = &response.x_responses[surface.response_idx];
        let h_surface = response.y_responses[surface.response_idx];
        for i in 0..n {
            residual[i] -= g_surface[i] * injection.injection_w;
        }
        residual[n] += h_surface * injection.injection_w;
        if let Some(matrix) = jacobian.as_mut() {
            let column = surface.state_idx;
            for i in 0..n {
                matrix[(i, column)] -= g_surface[i] * injection.derivative_w_k;
            }
            matrix[(n, column)] += h_surface * injection.derivative_w_k;
        }
    }
    Ok((residual, jacobian))
}

fn max_abs_residual(residual: &DVector<f64>) -> f64 {
    residual
        .iter()
        .fold(0.0_f64, |max, value| max.max(value.abs()))
}

/// The outdoor profile of one design day: the diurnal dry-bulb range and the
/// optional pre-computed hourly solar series.
#[derive(Clone, Copy, Debug)]
struct DesignDayProfile<'a> {
    /// Diurnal dry-bulb range [K] for the ASHRAE design-day profile
    /// (0 for constant, heating; ∼12 °C for cooling).
    daily_range_c: f64,
    /// Pre-computed hourly solar data for the design day, or `None` for
    /// zero solar (heating design day).
    solar_data: Option<&'a [Option<HourlySolar>]>,
}

/// The Woodbury coupled zone-air balance residual [W]: the stored energy rate
/// minus the direct zone injection and every matrix and coupling term, with
/// the zone column's within-step absorption and the committed coupling
/// corrections folded into the effective zone input. Kept as a pure function
/// so its closure and term sensitivities can be exercised directly.
#[expect(
    clippy::too_many_arguments,
    reason = "the residual takes each independent operator term explicitly so tests can perturb it"
)]
pub(super) fn woodbury_zone_air_balance_residual_w(
    c_zone: f64,
    dt_s: f64,
    t_prev: f64,
    t_next: f64,
    exchange_w: f64,
    b_zz: f64,
    u_zone_w: f64,
    q_zone: f64,
    q_other_exchange: f64,
) -> f64 {
    let stored_w = c_zone * (t_next - t_prev) / dt_s;
    let scale = c_zone / dt_s;
    let exchange_w = exchange_w + scale * q_other_exchange;
    let u_eff_zone = u_zone_w + q_zone;
    let exchange_total = exchange_w + (scale * b_zz - 1.0) * u_eff_zone;
    let terms_w = u_eff_zone + exchange_total;
    stored_w - terms_w
}

#[cold]
#[inline(never)]
fn raw_coupling_capacity_error(max_column_couplings: usize) -> HaresError {
    HaresError::Envelope(format!(
        "raw column coupling count exceeds preallocated capacity {max_column_couplings}"
    ))
}

#[cold]
#[inline(never)]
fn column_coupling_validation_error(err: crate::state_space::StateSpaceError) -> HaresError {
    HaresError::Envelope(format!(
        "column coupling candidate validation failed: {err}"
    ))
}

#[cold]
#[inline(never)]
fn column_coupling_coalesce_error(err: crate::state_space::StateSpaceError) -> HaresError {
    HaresError::Envelope(format!("column coupling coalescing failed: {err}"))
}

/// Validates one raw column coupling candidate and pushes it to `raw` unless
/// its active model input column has zero transfer in `B_eff`. Validated inert
/// candidates set `saw_inert_coupling` and are omitted so they cannot inflate
/// the active Woodbury system or trigger refactorizations.
#[inline(always)]
fn push_validated_coupling_candidate(
    raw: &mut Vec<crate::state_space::ColumnCoupling>,
    candidate: crate::state_space::ColumnCoupling,
    zero_transfer_columns: &[bool],
    max_column_couplings: usize,
    saw_inert_coupling: &mut bool,
) -> std::result::Result<(), HaresError> {
    if zero_transfer_columns[candidate.input_col] {
        *saw_inert_coupling = true;
        return Ok(());
    }
    if raw.len() >= max_column_couplings {
        return Err(raw_coupling_capacity_error(max_column_couplings));
    }
    raw.push(candidate);
    Ok(())
}

#[inline(always)]
fn push_coupling_candidate(
    raw: &mut Vec<crate::state_space::ColumnCoupling>,
    candidate: crate::state_space::ColumnCoupling,
    zero_transfer_columns: &[bool],
    state_dim: usize,
    input_dim: usize,
    max_column_couplings: usize,
    saw_inert_coupling: &mut bool,
) -> std::result::Result<(), HaresError> {
    candidate
        .validate(raw.len(), state_dim, input_dim)
        .map_err(column_coupling_validation_error)?;
    push_validated_coupling_candidate(
        raw,
        candidate,
        zero_transfer_columns,
        max_column_couplings,
        saw_inert_coupling,
    )
}

impl ThermalSolver {
    /// Compute the HVAC capacity (W) required to maintain `target_c` at
    /// design outdoor conditions.
    ///
    /// Sets all non-outdoor inputs to zero (no solar, no internal gains),
    /// sets the outdoor temperature to `design_outdoor_c`, clears infiltration
    /// coupling, and solves for the zone sensible input that drives the zone
    /// temperature to `target_c` at steady state.
    ///
    /// The steady-state capacity is computed from the DC gain (steady-state gain)
    /// of the state-space model. This avoids the overshoot that a one-step back-
    /// solve from a cold-start state produces for high-R envelopes: the one-step
    /// solve includes the energy to warm up thermally massive envelope nodes from
    /// their uniform initial temperatures, inflating the apparent capacity by
    /// multiples of the true steady-state load.
    ///
    /// For models without configured exterior surfaces, the DC gain from the
    /// HVAC input column to the zone temperature output row is computed by
    /// evaluating the steady-state response with zero HVAC and with a 1 W unit
    /// perturbation; the model is linear, so one perturbation gives the exact
    /// slope. Models with configured exterior surfaces solve the same nonlinear
    /// exterior longwave and skin balance used by runtime stepping together
    /// with the zone-temperature constraint by damped Newton.
    ///
    /// Returns the required capacity in watts (positive = heating, negative = cooling),
    /// or 0.0 if the zone is unknown or solving fails.
    ///
    /// This method does NOT modify the solver's persistent state (`x`, `last_u`,
    /// or `last_coupling`).
    pub fn autosize_capacity(&self, zone: ZoneId, target_c: f64, design_outdoor_c: f64) -> f64 {
        let Some(&input_idx) = self.wiring.zone_sensible_input_indices.get(&zone) else {
            return 0.0;
        };
        let Some(&output_idx) = self.wiring.zone_output_indices.get(&zone) else {
            return 0.0;
        };

        // Build a design-condition input vector: outdoor temp = design_outdoor_c,
        // all other inputs (solar, ground, internal gains) = 0.0.
        let mut u_design = self.last_u.clone();
        u_design.fill(0.0);

        // Set outdoor temperature at the outdoor temp column(s).
        for &col in &self.wiring.outdoor_temp_input_indices {
            if col < u_design.len() {
                u_design[col] = design_outdoor_c;
            }
        }

        // Ground temperature columns: approximate as design_outdoor_c for
        // conservative sizing (cold ground in heating, warm ground in cooling).
        for &col in &self.wiring.ground_temp_input_indices {
            if col < u_design.len() {
                u_design[col] = design_outdoor_c;
            }
        }

        // ── Steady-state capacity via DC gain ─────────────────────────────
        // Legacy `f64` boundary: keep the 0.0 sentinel and log the typed
        // failure once here rather than inside the solver.
        self.dc_gain_autosize(
            &mut u_design,
            DcGainDesign {
                target_c,
                zone,
                input_idx,
                output_idx,
                design_outdoor_c,
                iterative_irradiance: &[],
                caller: "autosize_capacity",
            },
        )
        .unwrap_or_else(|err| {
            tracing::warn!(
                ?zone,
                target_c,
                design_outdoor_c,
                error = %err,
                "autosize_capacity: solving failed, returning 0"
            );
            0.0
        })
    }

    /// Access the wiring (zone ↔ state-space index mappings) for autosizing.
    pub fn wiring(&self) -> &StateSpaceWiring {
        &self.wiring
    }

    /// Builds a scratch clone of the solver reset for design-day sizing: no
    /// infiltration, no ventilation variant, the frozen-film operator, no
    /// stale couplings or factorization, and iterative exterior-surface
    /// irradiance slots wired in configuration order. Shared by the design-day
    /// loop and the coupled DC-gain autosizers so both share the same
    /// design-condition setup and iterative-surface irradiance slot wiring.
    fn prepare_design_day_work_clone(&self) -> ThermalSolver {
        let mut work = self.clone();
        work.raw_coupling_buf.clear();
        work.coupling_buf.clear();
        work.last_coupling.clear();
        work.lwr_coupling_buf.clear();
        work.window_live_delta_ua_buf.clear();
        work.window_diagnostic_residual_w.fill(0.0);
        work.skin_damping_buf.clear();
        work.infiltration_buf.clear();
        work.diag_coupling_buf.clear();
        work.last_diag_coupling = None;
        // Design-day sizing retains the frozen-film operator; the runtime's
        // experimental PerStepTarp correction is not part of this path.
        work.config.film_coefficient_model = FilmCoefficientModel::AshraeSimple;
        work.active_flow_model = None;
        work.invalidate_woodbury_factorization();
        work.reset_doorway_mixing_state();
        work.invalidate_shared_prefix();
        // The shared iterative LWR path reads irradiance through these slots.
        // Use a compact design-day vector containing only iterative opaque
        // surfaces, in configuration order; other branches do not read it.
        let n_inputs = work.model.input_dim();
        let mut iterative_solar_slot = 0;
        for (info, prep) in work
            .config
            .exterior_surfaces
            .iter()
            .zip(work.prepared_exterior_surfaces.iter_mut())
        {
            if self.is_design_day_iterative_opaque_surface(info, n_inputs) {
                prep.set_irr_slot(Some(iterative_solar_slot));
                iterative_solar_slot += 1;
            } else {
                prep.set_irr_slot(None);
            }
        }
        work
    }

    /// Whether `info` is an opaque (non-window) exterior surface whose solar
    /// input column lands inside `n_inputs`. Every design-day loop filters
    /// surfaces through this predicate so irradiance slot assignment and
    /// iterative irradiance vectors can never disagree.
    fn is_design_day_opaque_surface(
        &self,
        info: &super::config::ExteriorSurfaceInfo,
        n_inputs: usize,
    ) -> bool {
        info.input_index < n_inputs
            && info.boundary_category != Some(super::config::BoundaryCategory::Window)
            && !self.config.window_properties.contains_key(&info.surface_id)
    }

    /// Opaque surfaces routed through the iterative exterior-skin solar path:
    /// they receive absorbed solar through the LWR skin balance instead of
    /// the direct full-strength zone-column input.
    fn is_design_day_iterative_opaque_surface(
        &self,
        info: &super::config::ExteriorSurfaceInfo,
        n_inputs: usize,
    ) -> bool {
        self.is_design_day_opaque_surface(info, n_inputs) && info.rad_frac > 0.0
    }

    /// Compute the required HVAC capacity from the DC gain of the state-space
    /// model, given a fully-prepared design-condition input vector `u_design`.
    ///
    /// Models without exterior surfaces evaluate the steady-state response with
    /// the HVAC input at zero and with a 1 W unit perturbation to measure the
    /// steady-state gain (K/W) of the zone temperature output with respect to
    /// the HVAC input column. Models with exterior surfaces solve the nonlinear
    /// exterior-skin and longwave steady state together with the zone
    /// temperature constraint by damped Newton.
    ///
    /// Returns the required capacity in watts (positive = heating, negative =
    /// cooling), or a typed [`ThermalSolverError::AutosizeFailed`] naming the
    /// zone and failing stage. `caller` is carried into the error detail so the
    /// two upstream callers can be distinguished in logs.
    fn dc_gain_autosize(
        &self,
        u_design: &mut DVector<f64>,
        design: DcGainDesign<'_>,
    ) -> Result<f64, ThermalSolverError> {
        if self.config.exterior_surfaces.is_empty() {
            return self.dc_gain_autosize_uncoupled(
                u_design,
                design.target_c,
                design.zone,
                design.input_idx,
                design.output_idx,
                design.caller,
            );
        }
        self.dc_gain_autosize_coupled(u_design, design)
    }

    /// Records a DC-gain autosize failure with the zone and calling stage.
    fn autosize_failure(
        zone: ZoneId,
        caller: &str,
        detail: impl Into<String>,
    ) -> ThermalSolverError {
        ThermalSolverError::AutosizeFailed {
            zone,
            detail: format!("{caller}: {}", detail.into()),
        }
    }

    /// Coupled DC-gain autosize: solves the nonlinear exterior-skin/state
    /// steady state and zone-temperature constraint together by damped Newton.
    fn dc_gain_autosize_coupled(
        &self,
        u_design: &DVector<f64>,
        design: DcGainDesign<'_>,
    ) -> Result<f64, ThermalSolverError> {
        let DcGainDesign {
            target_c,
            zone,
            input_idx,
            output_idx,
            design_outdoor_c,
            iterative_irradiance,
            caller,
        } = design;
        let work = self.prepare_design_day_work_clone();
        let state_dim = work.model.state_dim();
        let input_dim = work.model.input_dim();
        if input_idx >= input_dim {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!("HVAC input index {input_idx} is out of bounds for {input_dim} inputs"),
            ));
        }

        let mut request_columns = vec![input_idx];
        let mut surfaces = Vec::new();
        for (surface_index, info) in work.config.exterior_surfaces.iter().enumerate() {
            if !work.is_design_day_opaque_surface(info, input_dim) {
                continue;
            }
            if info.state_index >= state_dim {
                continue;
            }
            let response_idx = match request_columns
                .iter()
                .position(|&column| column == info.input_index)
            {
                Some(index) => index,
                None => {
                    request_columns.push(info.input_index);
                    request_columns.len() - 1
                }
            };
            surfaces.push(CoupledDcGainSurface {
                surface_index,
                state_idx: info.state_index,
                response_idx,
            });
        }

        let Some((x_base, x_responses)) =
            work.model.steady_state_columns(u_design, &request_columns)
        else {
            return Err(Self::autosize_failure(
                zone,
                caller,
                "coupled steady-state linear response failed",
            ));
        };
        let zero_x = DVector::zeros(state_dim);
        let zero_u = DVector::zeros(input_dim);
        let y_zero_zone = work.model.output(&zero_x, &zero_u)[output_idx];
        let y_base_zone = work.model.output(&x_base, u_design)[output_idx];
        let mut y_responses = Vec::with_capacity(request_columns.len());
        for (index, &column) in request_columns.iter().enumerate() {
            let mut unit_u = zero_u.clone();
            unit_u[column] = 1.0;
            let y_response =
                work.model.output(&x_responses[index], &unit_u)[output_idx] - y_zero_zone;
            y_responses.push(y_response);
        }
        let hvac_response_idx = request_columns
            .iter()
            .position(|&column| column == input_idx)
            .expect("HVAC input column is always requested");
        let h_hvac = y_responses[hvac_response_idx];
        if !h_hvac.is_finite() || h_hvac.abs() <= f64::EPSILON {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!("zero steady-state gain (h_hvac = {h_hvac:e})"),
            ));
        }
        let response = CoupledDcGainResponse {
            x_base,
            y_base_zone_c: y_base_zone,
            x_responses,
            y_responses,
            hvac_response_idx,
            surfaces,
            target_c,
            t_ext_c: design_outdoor_c,
        };

        const MAX_NEWTON_ITERATIONS: usize = 50;
        const CONVERGENCE_TOLERANCE_K: f64 = 1.0e-9;
        const MAX_LINE_SEARCH_HALVINGS: usize = 20;
        let mut x = response.x_base.clone();
        let mut capacity_w = (target_c - response.y_base_zone_c) / h_hvac;
        if !capacity_w.is_finite() {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!("non-finite steady-state capacity ({capacity_w})"),
            ));
        }
        let mut trial_x = x.clone();
        let mut converged = false;
        for _ in 0..MAX_NEWTON_ITERATIONS {
            let (residual, jacobian) = match coupled_dc_gain_residual(
                &work,
                &response,
                &x,
                capacity_w,
                iterative_irradiance,
                true,
            ) {
                Ok(result) => result,
                Err(err) => {
                    return Err(Self::autosize_failure(
                        zone,
                        caller,
                        format!("coupled steady-state residual failed: {err}"),
                    ));
                }
            };
            let residual_norm = max_abs_residual(&residual);
            if residual_norm < CONVERGENCE_TOLERANCE_K {
                converged = true;
                break;
            }
            let jacobian = jacobian.expect("Jacobian requested for Newton iteration");
            let Some(delta) = jacobian.lu().solve(&(-&residual)) else {
                return Err(Self::autosize_failure(
                    zone,
                    caller,
                    format!(
                        "coupled steady-state Jacobian solve failed (residual norm {residual_norm:e})"
                    ),
                ));
            };
            if !delta.iter().all(|value| value.is_finite()) {
                return Err(Self::autosize_failure(
                    zone,
                    caller,
                    format!(
                        "non-finite coupled steady-state Newton step (residual norm {residual_norm:e})"
                    ),
                ));
            }
            let mut accepted = false;
            let mut alpha = 1.0;
            for _ in 0..MAX_LINE_SEARCH_HALVINGS {
                for i in 0..state_dim {
                    trial_x[i] = x[i] + alpha * delta[i];
                }
                let trial_capacity_w = capacity_w + alpha * delta[state_dim];
                if trial_capacity_w.is_finite()
                    && trial_x.iter().all(|value| value.is_finite())
                    && let Ok((trial_residual, _)) = coupled_dc_gain_residual(
                        &work,
                        &response,
                        &trial_x,
                        trial_capacity_w,
                        iterative_irradiance,
                        false,
                    )
                {
                    let trial_norm = max_abs_residual(&trial_residual);
                    if trial_norm < residual_norm || trial_norm < CONVERGENCE_TOLERANCE_K {
                        x.copy_from(&trial_x);
                        capacity_w = trial_capacity_w;
                        accepted = true;
                        break;
                    }
                }
                alpha *= 0.5;
            }
            if !accepted {
                return Err(Self::autosize_failure(
                    zone,
                    caller,
                    format!(
                        "coupled steady-state line search failed (residual norm {residual_norm:e}, capacity {capacity_w:e} W)"
                    ),
                ));
            }
        }
        if !converged || !capacity_w.is_finite() {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!(
                    "coupled steady-state Newton solve did not converge after {MAX_NEWTON_ITERATIONS} iterations (capacity {capacity_w:e} W)"
                ),
            ));
        }
        Ok(capacity_w)
    }

    /// Direct two-solve DC-gain autosize for models without exterior surfaces.
    fn dc_gain_autosize_uncoupled(
        &self,
        u_design: &mut DVector<f64>,
        target_c: f64,
        zone: ZoneId,
        input_idx: usize,
        output_idx: usize,
        caller: &str,
    ) -> Result<f64, ThermalSolverError> {
        let Some(x_ss_base) = self.model.steady_state(u_design) else {
            return Err(Self::autosize_failure(
                zone,
                caller,
                "steady-state solve failed for baseline",
            ));
        };
        let y_ss_base = self.model.output(&x_ss_base, u_design);

        // Perturb the HVAC input by 1 W, recompute the steady state, and
        // measure the output difference to get the DC gain in K/W.
        // Perturbation is base + 1 W (not a fixed 1 W) so that internal
        // gains and other non-zero base contributions are preserved.
        const UNIT_PERTURBATION_W: f64 = 1.0;
        let saved = u_design[input_idx];
        u_design[input_idx] = saved + UNIT_PERTURBATION_W;
        let x_ss_pert = match self.model.steady_state(u_design) {
            Some(x) => x,
            None => {
                u_design[input_idx] = saved;
                return Err(Self::autosize_failure(
                    zone,
                    caller,
                    "steady-state solve failed for perturbation",
                ));
            }
        };
        let y_ss_pert = self.model.output(&x_ss_pert, u_design);
        u_design[input_idx] = saved;

        let gain_k_per_w = y_ss_pert[output_idx] - y_ss_base[output_idx];
        if !gain_k_per_w.is_finite() || gain_k_per_w.abs() <= f64::EPSILON {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!("zero or non-finite steady-state gain ({gain_k_per_w:e} K/W)"),
            ));
        }

        let baseline_zone_temp = y_ss_base[output_idx];
        let capacity_w = (target_c - baseline_zone_temp) / gain_k_per_w;
        if !capacity_w.is_finite() {
            return Err(Self::autosize_failure(
                zone,
                caller,
                format!("non-finite steady-state capacity ({capacity_w})"),
            ));
        }
        Ok(capacity_w)
    }

    /// Compute the cooling HVAC capacity (W) required to maintain `target_c` at
    /// design outdoor conditions with peak solar gains and internal gains.
    ///
    /// Unlike [`Self::autosize_capacity`] which zeros all solar inputs, this method
    /// computes clear-sky solar irradiance for July 21 solar noon at the given
    /// latitude/longitude and applies per-surface solar gains before solving.
    /// Opaque surfaces with `rad_frac > 0` receive their absorbed solar through
    /// the exterior-longwave forcing scaled by `rad_frac`, while `rad_frac == 0`
    /// surfaces inject the full absorbed irradiance directly. Configured
    /// exterior longwave coupling and that skin balance enter the coupled
    /// steady-state solve exactly as in [`Self::autosize_capacity`]. This
    /// produces a higher (more realistic) cooling capacity for buildings with
    /// significant window area facing the summer solar azimuth.
    ///
    /// Per ACCA Manual J-2016: cooling design uses peak solar conditions
    /// (July 21 solar noon). Solar irradiance is computed using the ASHRAE
    /// clear-sky model and the Perez (1990) anisotropic tilted irradiance model
    /// for each surface. Internal gains from occupancy, lighting, and appliances
    /// are also included per ACCA Manual J-2016 §7 (cooling load includes
    /// internal gains).
    ///
    /// As with [`Self::autosize_capacity`], the steady-state capacity is computed
    /// from the DC gain of the state-space model rather than a one-step back-
    /// solve from the cold-start state. This avoids inflating the apparent
    /// capacity due to transient wall-mass warm-up.
    ///
    /// Returns the required capacity in watts (positive = heating, negative = cooling),
    /// or 0.0 when the zone has no sensible input or output mapping. Numerical
    /// solve failures return [`ThermalSolverError::AutosizeFailed`].
    ///
    /// This method does NOT modify the solver's persistent state (`x`, `last_u`,
    /// or `last_coupling`).
    ///
    /// * `site_elevation_m` — site elevation in meters
    ///
    /// The input screen is unconditional: `internal_gains_w` must be
    /// non-negative and plausible for a single-family residence (< 5 kW
    /// sensible); a violation is a typed error in every build profile.
    pub fn autosize_capacity_cooling(
        &self,
        zone: ZoneId,
        target_c: f64,
        design_outdoor_c: f64,
        site: SiteLocation,
        internal_gains_w: f64,
    ) -> Result<f64, ThermalSolverError> {
        use chrono::{Datelike, FixedOffset, TimeZone};

        let SiteLocation {
            latitude_deg: site_lat_deg,
            longitude_deg: site_lon_deg,
            elevation_m: site_elevation_m,
        } = site;
        let Some(&input_idx) = self.wiring.zone_sensible_input_indices.get(&zone) else {
            return Ok(0.0);
        };
        let Some(&output_idx) = self.wiring.zone_output_indices.get(&zone) else {
            return Ok(0.0);
        };

        // ── Build design-condition input vector ────────────────────────────
        let mut u_design = self.last_u.clone();
        u_design.fill(0.0);

        // Outdoor temperature
        for &col in &self.wiring.outdoor_temp_input_indices {
            if col < u_design.len() {
                u_design[col] = design_outdoor_c;
            }
        }

        // Ground temperature: approximate as design_outdoor_c for
        // conservative sizing.
        for &col in &self.wiring.ground_temp_input_indices {
            if col < u_design.len() {
                u_design[col] = design_outdoor_c;
            }
        }

        // ── Compute July 21 solar noon position and clear-sky irradiance ──
        // July 21 is day 202 (non-leap year). Use 2025 (non-leap) for day-of-year.
        let mut dt = FixedOffset::east_opt(0)
            .and_then(|tz| tz.with_ymd_and_hms(2025, 7, 21, 12, 0, 0).single());
        if dt.is_none() {
            // Longitude == -180.0 edge case; fall back far enough east.
            dt = FixedOffset::east_opt(12 * 3600)
                .and_then(|tz| tz.with_ymd_and_hms(2025, 7, 21, 12, 0, 0).single());
        }
        // Adjust UTC hour so local solar noon is at 12:00 local (approximate).
        let utc_hour = (12.0 - site_lon_deg / 15.0).round() as i64;
        let base_utc = dt.expect("valid July 21 noon UTC");
        let local_noon = base_utc + chrono::Duration::hours((utc_hour - 12).clamp(-12, 12));
        let doy = local_noon.ordinal();
        let pos = solar_position(site_lat_deg, site_lon_deg, local_noon, doy);

        let (dni_clear, dhi_clear, ghi_clear) = clear_sky_irradiance(doy, pos.altitude_deg);
        let solar_zenith_deg = (90.0 - pos.altitude_deg).max(0.0);

        // ── Apply per-window solar gains ───────────────────────────────────
        for (surface_id, win_props) in &self.config.window_properties {
            let Some(&solar_idx) = self.wiring.solar_input_indices.get(surface_id) else {
                continue;
            };
            if solar_idx >= u_design.len() {
                continue;
            }

            let irr = perez_tilted_irradiance_with_overhang(
                *surface_id,
                hares_physics::solar::SkyIrradiance {
                    ghi: ghi_clear,
                    dni: dni_clear,
                    dhi: dhi_clear,
                },
                hares_physics::solar::SunPosition {
                    zenith_deg: solar_zenith_deg,
                    azimuth_deg: pos.azimuth_deg,
                    day_of_year: doy,
                },
                hares_physics::solar::SurfaceOrientation {
                    tilt_deg: win_props.tilt_deg,
                    azimuth_deg: win_props.azimuth_deg,
                },
                DEFAULT_GROUND_ALBEDO,
                site_elevation_m,
                win_props.overhang,
            );

            // Design-day approximation: total window solar gain = POA × SHGC × area.
            // This bypasses the per-timestep beam/diffuse split and IAM correction
            // used in full simulation, but captures the dominant solar heat gain
            // for equipment sizing at a single solar position.
            let poa_w_m2 = irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2;
            u_design[solar_idx] += poa_w_m2 * win_props.shgc * win_props.area_m2;
        }

        // ── Apply per-opaque-surface solar gains ───────────────────────────
        // Iterative-path surfaces (rad_frac > 0) receive their absorbed solar
        // through the exterior-LWR skin balance, scaled by rad_frac exactly as
        // at runtime; linearised surfaces keep the direct full-strength input.
        let mut iterative_irradiance = Vec::new();
        let n_inputs = u_design.len();
        for info in &self.config.exterior_surfaces {
            if !self.is_design_day_opaque_surface(info, n_inputs) {
                continue;
            }

            let irr = perez_tilted_irradiance(
                info.surface_id,
                hares_physics::solar::SkyIrradiance {
                    ghi: ghi_clear,
                    dni: dni_clear,
                    dhi: dhi_clear,
                },
                hares_physics::solar::SunPosition {
                    zenith_deg: solar_zenith_deg,
                    azimuth_deg: pos.azimuth_deg,
                    day_of_year: doy,
                },
                hares_physics::solar::SurfaceOrientation {
                    tilt_deg: info.tilt_deg,
                    azimuth_deg: info.azimuth_deg,
                },
                DEFAULT_GROUND_ALBEDO,
                site_elevation_m,
            );

            if self.is_design_day_iterative_opaque_surface(info, n_inputs) {
                iterative_irradiance.push(SurfaceIrradiance {
                    surface_id: info.surface_id,
                    direct_w_m2: irr.direct_w_m2,
                    diffuse_w_m2: irr.diffuse_w_m2,
                    reflected_w_m2: irr.reflected_w_m2,
                    angle_of_incidence_rad: irr.angle_of_incidence_rad,
                });
            } else {
                let poa_w_m2 = irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2;
                u_design[info.input_index] += info.absorptance * info.area_m2 * poa_w_m2;
            }
        }

        // ── Internal gains ────────────────────────────────────────────────
        // ACCA Manual J-2016 §7: cooling design loads must include sensible
        // internal gains from occupancy, lighting, and appliances.
        // ASHRAE HoF 2021 Ch.18 Table 1: seated adult
        //     sensible = 75 W, latent = 55 W.
        // ASHRAE 62.2-2022 Appendix B: typical lights/plug density ≈ 5 W/m².
        // Internal gains enter through the zone sensible input column; the DC
        // gain method saves/restores this value, so the perturbation is
        // correctly always 1 W while the baseline includes internal gains.
        u_design[input_idx] += internal_gains_w;

        // ── Invariant: cooling internal gains must be non-negative and
        //    plausible for a single-family residence (< 5 kW sensible) ──
        // Unconditional in every build profile: the gains are caller input.
        if internal_gains_w < 0.0 {
            return Err(ThermalSolverError::Configuration(format!(
                "autosize_capacity_cooling: internal_gains_w ({internal_gains_w}) must be non-negative"
            )));
        }
        if internal_gains_w >= 5_000.0 {
            return Err(ThermalSolverError::Configuration(format!(
                "autosize_capacity_cooling: internal_gains_w ({internal_gains_w}) implausibly large \
                 for a single-family residence (>= 5 kW)"
            )));
        }

        // ── Steady-state capacity via DC gain ─────────────────────────────
        // Compute the zone temperature at steady state with zero HVAC input
        // but all other design inputs (outdoor temp, solar gains) present.
        self.dc_gain_autosize(
            &mut u_design,
            DcGainDesign {
                target_c,
                zone,
                input_idx,
                output_idx,
                design_outdoor_c,
                iterative_irradiance: &iterative_irradiance,
                caller: "autosize_capacity_cooling",
            },
        )
    }

    /// Estimate the ideal HVAC capacity needed to reach an explicit target temperature.
    ///
    /// Uses the pre-buoyancy input vector when floor buoyancy is configured
    /// and `last_u` otherwise; a non-empty `last_coupling` selects the
    /// full-column Woodbury tail, while the experimental `PerStepTarp`
    /// diagonal entries keep the legacy diagonal tail.
    /// When `prepare_inputs()` has been called first (two-phase path), these
    /// contain current-step weather/solar/infiltration data.
    ///
    /// Allocation behaviour: every intermediate of the scalar solve
    /// (`N·x`, `B_eff·u`, the RHS, the gain column, the aggregated damping)
    /// lives in the solver-owned [`crate::state_space::SolveScratch`] and
    /// [`crate::state_space::WoodburyScratch`], sized at construction, so a
    /// steady-state call performs no heap allocation. The zero-allocation
    /// test `thermal_solver_step_allocation_free_after_first_step` proves it:
    /// its allocation bracket wraps prepare → three ideal-capacity solves
    /// per zone → integrate and reads zero over 100 steps after the first, with
    /// couplings active and without, including the Woodbury factorization's
    /// reused LU storage.
    ///
    /// Shared-prefix reuse: the solve's prefix (`N·x`, `B_eff·u` and their
    /// elementwise sum) depends only on the step's `x` and background inputs, so the
    /// first call of a step fills it and computes the target-independent free
    /// tail. Later calls for the same site and coupling (the remaining
    /// equipment of `collect_and_solve`) reuse both and evaluate only the
    /// target division, floor fold, and netting; a different solve site
    /// recomputes the free tail while retaining the shared prefix.
    /// `prepare_inputs`, `integrate` and `restore_state` invalidate
    /// the prefix, so the validity window is exactly "same x and u as when
    /// the prefix was filled"; reuse of unchanged values is bitwise
    /// identical to recomputation, and the test
    /// `shared_terms_computed_once_per_step` proves the counts and the
    /// bitwise equality.
    ///
    /// Returns the required HVAC capacity in watts (positive = heating,
    /// negative = cooling), or 0.0 if the zone is unknown or solving fails.
    /// The solve first computes the absolute zone sensible input, then subtracts
    /// the current step's non-port environmental zone-column injection (window
    /// solar, exterior-skin share, interior ScriptF longwave) and the non-HVAC
    /// port input vector: the prepare build's convective, radiant, and
    /// shortwave port contributions across every input column (less the HVAC
    /// categories) plus the previous integrate's late-arrival delta for
    /// equipment gains deposited after prepare, including late radiant and
    /// shortwave surface injections. The late delta augments a prepared
    /// background only; an integrated background already contains it. A
    /// standalone integrate without an immediately preceding prepare publishes
    /// no delta. The dispatcher hands the returned HVAC share to equipment that
    /// delivers exactly it (OCHRE's contract,
    /// HVAC.py:424 "h_desired should be equal to self.delivered_heat"), so
    /// delivering that share with the other gains and stepping lands the zone
    /// on the target for prepared and late gains alike.
    ///
    /// Logging behaviour: failure emits `tracing::warn!` with structured context
    /// (zone, target, zone temp, outdoor temp, error) on the first failure in a
    /// consecutive run; subsequent consecutive failures are suppressed to `debug!`
    /// to avoid log flood in pathological runs. When the solver next succeeds after
    /// one or more failures, a single `info!` recovery log is emitted.
    pub fn solve_ideal_capacity_for_target(&mut self, zone: ZoneId, target_c: f64) -> f64 {
        let Some(&(_, input_idx, output_idx)) =
            self.zone_solve_indices.iter().find(|(z, _, _)| *z == zone)
        else {
            return 0.0;
        };
        let (prior_failure_count, prior_warned, prior_degraded_warned) =
            self.scalar_accounting_state(zone);
        if self.doorway_mixing_active() {
            return match self.solve_ideal_capacity_doorway_coupled(zone, target_c) {
                Ok(capacity) => self.record_scalar_ideal_capacity_success(
                    zone,
                    capacity,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                ),
                Err(err) => self.record_scalar_ideal_capacity_failure(zone, target_c, &err),
            };
        }
        match self.prepare_scalar_projection(zone, input_idx, output_idx) {
            Ok(projection) => self.resolve_scalar_root_from_projection(
                projection,
                target_c,
                prior_failure_count,
                prior_warned,
                prior_degraded_warned,
            ),
            Err(err) => self.record_scalar_ideal_capacity_failure(zone, target_c, &err),
        }
    }

    /// Solves a typed ideal-capacity target, skipping a root that the exact
    /// pre-fold free-float projection proves non-delivering.
    ///
    /// `Fixed` always resolves the existing full scalar root unchanged.
    /// `Heating` and `Cooling` skip a root whose exact pre-fold HVAC share is
    /// non-positive (heating) or non-negative (cooling) when no
    /// floor-buoyancy surface can fold the share back into delivery; a
    /// delivering root resolves through the same full netting, floor fold,
    /// and accounting as [`Self::solve_ideal_capacity_for_target`]. A
    /// malformed or non-finite band, doorway mixing, or any free-tail
    /// validation, coupling, or zero-gain error falls back to the existing
    /// scalar sequence once, so failure counters and logs are never
    /// double-counted.
    ///
    /// Returns watts with the target's permitted sign: positive heating,
    /// negative cooling, or zero for a proven non-delivering target. An
    /// unknown zone returns zero without accounting.
    pub fn solve_ideal_capacity_for_target_directed(
        &mut self,
        zone: ZoneId,
        target: IdealCapacityTarget,
    ) -> f64 {
        if let IdealCapacityTarget::Fixed(target_c) = target {
            return self.solve_ideal_capacity_for_target(zone, target_c);
        }
        let Some(&(_, input_idx, output_idx)) =
            self.zone_solve_indices.iter().find(|(z, _, _)| *z == zone)
        else {
            return 0.0;
        };
        self.solve_directed_scalar_target(zone, input_idx, output_idx, target)
    }

    fn solve_directed_scalar_target(
        &mut self,
        zone: ZoneId,
        input_idx: usize,
        output_idx: usize,
        target: IdealCapacityTarget,
    ) -> f64 {
        if self.doorway_mixing_active() || directed_target_needs_legacy_fallback(target) {
            return self.solve_directed_legacy_fallback(zone, target);
        }
        let projection = match self.prepare_scalar_projection(zone, input_idx, output_idx) {
            Ok(projection) => projection,
            Err(_) => return self.solve_directed_legacy_fallback(zone, target),
        };
        match target {
            IdealCapacityTarget::Heating(heating_c) => {
                let Ok(total) = projection.free.solve_for(ScalarSolveTarget {
                    y_target: heating_c,
                    output_index: output_idx,
                    input_index: input_idx,
                }) else {
                    return self.solve_directed_legacy_fallback(zone, target);
                };
                if self.net_scalar_zone_share(zone, input_idx, total) <= 0.0 {
                    return self.record_directed_scalar_skip(zone);
                }
                let (prior_failure_count, prior_warned, prior_degraded_warned) =
                    self.scalar_accounting_state(zone);
                let capacity = self.resolve_scalar_root_from_projection(
                    projection,
                    heating_c,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                );
                if capacity > 0.0 { capacity } else { 0.0 }
            }
            IdealCapacityTarget::Cooling(cooling_c) => {
                let Ok(total) = projection.free.solve_for(ScalarSolveTarget {
                    y_target: cooling_c,
                    output_index: output_idx,
                    input_index: input_idx,
                }) else {
                    return self.solve_directed_legacy_fallback(zone, target);
                };
                let pre_fold_share = self.net_scalar_zone_share(zone, input_idx, total);
                if !self.floor_buoyancy_affects_zone(zone) && pre_fold_share >= 0.0 {
                    return self.record_directed_scalar_skip(zone);
                }
                let (prior_failure_count, prior_warned, prior_degraded_warned) =
                    self.scalar_accounting_state(zone);
                let capacity = self.resolve_scalar_root_from_projection(
                    projection,
                    cooling_c,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                );
                if capacity < 0.0 { capacity } else { 0.0 }
            }
            IdealCapacityTarget::Band {
                heating_c,
                cooling_c,
            } => {
                let Ok(total_heat) = projection.free.solve_for(ScalarSolveTarget {
                    y_target: heating_c,
                    output_index: output_idx,
                    input_index: input_idx,
                }) else {
                    return self.solve_directed_legacy_fallback(zone, target);
                };
                let Ok(total_cool) = projection.free.solve_for(ScalarSolveTarget {
                    y_target: cooling_c,
                    output_index: output_idx,
                    input_index: input_idx,
                }) else {
                    return self.solve_directed_legacy_fallback(zone, target);
                };
                let heating_share = self.net_scalar_zone_share(zone, input_idx, total_heat);
                let cooling_share = self.net_scalar_zone_share(zone, input_idx, total_cool);
                if heating_share > 0.0 {
                    let (prior_failure_count, prior_warned, prior_degraded_warned) =
                        self.scalar_accounting_state(zone);
                    let q_heat = self.resolve_scalar_root_from_projection(
                        projection,
                        heating_c,
                        prior_failure_count,
                        prior_warned,
                        prior_degraded_warned,
                    );
                    if q_heat > 0.0 {
                        return q_heat;
                    }
                } else {
                    self.record_directed_scalar_skip(zone);
                }
                if !self.floor_buoyancy_affects_zone(zone) && cooling_share >= 0.0 {
                    self.record_directed_scalar_skip(zone);
                    return 0.0;
                }
                let (prior_failure_count, prior_warned, prior_degraded_warned) =
                    self.scalar_accounting_state(zone);
                let q_cool = self.resolve_scalar_root_from_projection(
                    projection,
                    cooling_c,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                );
                if q_cool < 0.0 { q_cool } else { 0.0 }
            }
            IdealCapacityTarget::Fixed(target_c) => {
                let (prior_failure_count, prior_warned, prior_degraded_warned) =
                    self.scalar_accounting_state(zone);
                self.resolve_scalar_root_from_projection(
                    projection,
                    target_c,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                )
            }
        }
    }

    /// Existing full scalar behaviour for a target that cannot take the
    /// directed projection path: doorway mixing, a malformed or non-finite
    /// target, or a free-tail preparation error. Each root runs through
    /// [`Self::solve_ideal_capacity_for_target`] exactly once so failure,
    /// recovery, and last-good accounting and log text stay unchanged.
    fn solve_directed_legacy_fallback(&mut self, zone: ZoneId, target: IdealCapacityTarget) -> f64 {
        match target {
            IdealCapacityTarget::Fixed(target_c) => {
                self.solve_ideal_capacity_for_target(zone, target_c)
            }
            IdealCapacityTarget::Heating(heating_c) => {
                let q = self.solve_ideal_capacity_for_target(zone, heating_c);
                if q > 0.0 { q } else { 0.0 }
            }
            IdealCapacityTarget::Cooling(cooling_c) => {
                let q = self.solve_ideal_capacity_for_target(zone, cooling_c);
                if q < 0.0 { q } else { 0.0 }
            }
            IdealCapacityTarget::Band {
                heating_c,
                cooling_c,
            } => {
                let q_heat = self.solve_ideal_capacity_for_target(zone, heating_c);
                if q_heat > 0.0 {
                    q_heat
                } else {
                    let q_cool = self.solve_ideal_capacity_for_target(zone, cooling_c);
                    if q_cool < 0.0 { q_cool } else { 0.0 }
                }
            }
        }
    }

    /// Records a proven non-delivering directed target exactly like a
    /// successful zero scalar solve: zero capacity becomes the last-good
    /// value, failure and warning state clears, and the step-scoped degraded
    /// set is left untouched.
    fn record_directed_scalar_skip(&mut self, zone: ZoneId) -> f64 {
        #[cfg(any(test, feature = "profiling"))]
        {
            self.ideal_capacity_counters.roots_skipped += 1;
        }
        let (prior_failure_count, prior_warned, prior_degraded_warned) =
            self.scalar_accounting_state(zone);
        self.record_scalar_ideal_capacity_success(
            zone,
            0.0,
            prior_failure_count,
            prior_warned,
            prior_degraded_warned,
        )
    }

    fn scalar_accounting_state(&self, zone: ZoneId) -> (usize, bool, bool) {
        (
            self.ideal_capacity_failure_counts
                .get(&zone)
                .copied()
                .unwrap_or(0),
            self.ideal_capacity_warned_zones.contains(&zone),
            self.ideal_capacity_degraded_warned_zones.contains(&zone),
        )
    }

    /// Prepares the target-independent scalar projection for `zone`: coupling
    /// operator setup, background assembly, Kiva cross-source refresh, shared
    /// prefix fill, and the free-tail computation. Errors are returned for the
    /// caller to route through the legacy full root (accounting happens only
    /// there) and committed solver state is left exactly as the legacy setup
    /// leaves it.
    fn prepare_scalar_projection(
        &mut self,
        zone: ZoneId,
        input_idx: usize,
        output_idx: usize,
    ) -> std::result::Result<ScalarProjection, HaresError> {
        let has_diag = !self.diag_coupling_buf.is_empty();
        let legacy_result = if has_diag {
            self.build_legacy_couplings()
        } else {
            Ok(())
        };
        let woodbury_factor_result = if !has_diag && !self.last_coupling.is_empty() {
            Some(self.ensure_woodbury_factorization())
        } else {
            None
        };
        // The solve's background is the pre-buoyancy vector when the floor
        // projection is active: the absolute zone-column result is then the
        // pre-transfer value the integration projects, so the nonlinear
        // transfer is not counted twice. Without floor surfaces it is `last_u`.
        let mut late_delta_applied = false;
        {
            let base_background = if self.config.floor_buoyancy_surfaces.is_empty() {
                &self.last_u
            } else {
                &self.floor_buoyancy_pre_u
            };
            self.ideal_background_buf.copy_from(base_background);
            match self.input_phase {
                ThermalInputPhase::Prepared => {
                    for (value, &late) in self
                        .ideal_background_buf
                        .iter_mut()
                        .zip(self.late_non_hvac_port_input_delta.iter())
                    {
                        if late != 0.0 {
                            late_delta_applied = true;
                        }
                        *value += late;
                    }
                }
                ThermalInputPhase::Unprepared | ThermalInputPhase::Integrated => {}
            }
        }
        // A non-zero late delta can move a cross-source input that drives a
        // massless Kiva ground interface, so re-solve the coupled driver
        // columns before building the prefix and running the solve tails.
        let background_refresh_result =
            if late_delta_applied && self.ground_system.has_cross_surface_sources() {
                self.ground_system.refresh_coupled_driver_columns(
                    &self.x,
                    &mut self.ideal_background_buf,
                    &mut self.kiva_temperatures_buf,
                )
            } else {
                Ok(())
            };
        if background_refresh_result.is_err() {
            self.invalidate_solve_prefix();
        }
        let background: &DVector<f64> = &self.ideal_background_buf;

        // Shared per-step prefix: filled by the first solve call of the step
        // (or after any invalidation); later calls with unchanged x/background
        // reuse it. The prefix depends on x and the background only, not on
        // whether couplings are active.
        if background_refresh_result.is_ok() && !self.shared_prefix_valid {
            let token = ActiveModelToken(self.active_flow_model);
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            if self.n_x_valid && self.n_x_model == token {
                model.fill_shared_prefix_from_nx(background, &mut self.solve_scratch);
            } else {
                model.fill_shared_prefix(&self.x, background, &mut self.solve_scratch);
                // The fill computed `N·x` from the current `x` and active model:
                // the same step's integrate phase may reuse it (the token guards a
                // model switch) until the post-step swap changes `x`.
                self.n_x_valid = true;
                self.n_x_model = token;
            }
            self.shared_prefix_valid = true;
            #[cfg(test)]
            {
                self.shared_prefix_fills += 1;
            }
        }
        #[cfg(test)]
        {
            self.solve_tail_calls += 1;
        }

        let projection_result: std::result::Result<(ScalarFreeTail, bool), HaresError> =
            if let Err(err) = background_refresh_result {
                Err(err)
            } else if has_diag {
                legacy_result.and_then(|()| {
                    let model = match self.active_flow_model {
                        Some(idx) => &self.config.ventilation.flow_models[idx].model,
                        None => &self.model,
                    };
                    model
                        .scalar_free_tail_identity_coupled(
                            &self.x,
                            background,
                            output_idx,
                            input_idx,
                            &self.legacy_coupling_buf,
                            &mut self.solve_scratch,
                        )
                        .map_err(|err| HaresError::Envelope(err.to_string()))
                })
            } else if self.last_coupling.is_empty() {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model
                    .scalar_free_tail_uncoupled(
                        background,
                        output_idx,
                        input_idx,
                        &mut self.solve_scratch,
                    )
                    .map_err(|err| HaresError::Envelope(err.to_string()))
            } else {
                woodbury_factor_result.unwrap_or(Ok(())).and_then(|()| {
                    let model = match self.active_flow_model {
                        Some(idx) => &self.config.ventilation.flow_models[idx].model,
                        None => &self.model,
                    };
                    model
                        .scalar_free_tail_column_coupled(
                            background,
                            output_idx,
                            input_idx,
                            &mut self.solve_scratch,
                            &mut self.woodbury_scratch,
                        )
                        .map_err(|err| HaresError::Envelope(err.to_string()))
                })
            };
        let (free, cache_hit) = projection_result?;
        if !cache_hit {
            self.record_free_float_projection();
        }
        Ok(ScalarProjection {
            zone,
            input_idx,
            output_idx,
            free,
            coupled: !self.last_coupling.is_empty() || !self.diag_coupling_buf.is_empty(),
        })
    }

    /// Records one computed free-float projection when the counters are
    /// compiled in; a no-op in the default release build.
    #[inline]
    fn record_free_float_projection(&mut self) {
        #[cfg(any(test, feature = "profiling"))]
        {
            self.ideal_capacity_counters.free_float_projections += 1;
        }
    }

    /// Resolves one target through a prepared projection: the same free-tail
    /// solve expression, floor fold, netting grouping, and success/failure
    /// accounting the legacy full scalar path uses.
    fn resolve_scalar_root_from_projection(
        &mut self,
        projection: ScalarProjection,
        target_c: f64,
        prior_failure_count: usize,
        prior_warned: bool,
        prior_degraded_warned: bool,
    ) -> f64 {
        let target = ScalarSolveTarget {
            y_target: target_c,
            output_index: projection.output_idx,
            input_index: projection.input_idx,
        };
        let total: std::result::Result<f64, HaresError> = projection
            .free
            .solve_for(target)
            .map_err(|err| HaresError::Envelope(err.to_string()));
        match total {
            Ok(capacity) => {
                #[cfg(any(test, feature = "profiling"))]
                {
                    self.ideal_capacity_counters.roots_solved += 1;
                }
                let zone = projection.zone;
                // The solve returns the zone sensible column's absolute value;
                // the HVAC equipment must deliver only its own share of that
                // column. Two non-HVAC injections are netted out: the current
                // step's non-port environmental injection (window solar,
                // exterior-skin share, interior longwave) and the non-HVAC
                // port share of the zone column: the current prepare build's
                // port-only vector plus the previous integrate's full-column
                // late-arrival delta, which also covers late radiant and
                // shortwave surface injections in the solve background.
                let zone_input = if self.config.floor_buoyancy_surfaces.is_empty() {
                    capacity
                } else {
                    // Fold the nonlinear upward buoyancy into the target: the
                    // integration rebuilds the transfer, so the pre-transfer
                    // zone input the equipment must reach is below the
                    // absolute solve's result.
                    self.floor_buoyancy_capacity_share(zone, capacity, projection.coupled)
                        .0
                };
                let hvac_share = self.net_scalar_zone_share(zone, projection.input_idx, zone_input);
                self.record_scalar_ideal_capacity_success(
                    zone,
                    hvac_share,
                    prior_failure_count,
                    prior_warned,
                    prior_degraded_warned,
                )
            }
            Err(err) => self.record_scalar_ideal_capacity_failure(projection.zone, target_c, &err),
        }
    }

    /// The scalar path's exact non-HVAC netting: absolute zone input less the
    /// non-port environmental injection and the non-HVAC port share in the
    /// legacy left-associative grouping.
    fn net_scalar_zone_share(&self, zone: ZoneId, input_idx: usize, zone_input: f64) -> f64 {
        let non_port_w = self
            .non_port_zone_input_w
            .iter()
            .find(|(z, _)| *z == zone)
            .map(|(_, w)| *w)
            .unwrap_or(0.0);
        let non_hvac_w = self
            .non_hvac_port_input_w
            .get(input_idx)
            .copied()
            .unwrap_or(0.0)
            + self
                .late_non_hvac_port_input_delta
                .get(input_idx)
                .copied()
                .unwrap_or(0.0);
        zone_input - non_port_w - non_hvac_w
    }

    /// Whether any configured floor-buoyancy surface can fold this zone's
    /// pre-transfer input; a surface belonging to another zone leaves this
    /// zone's fold the identity.
    fn floor_buoyancy_affects_zone(&self, zone: ZoneId) -> bool {
        if self.config.floor_buoyancy_surfaces.is_empty() {
            return false;
        }
        let Some(&zone_row) = self.wiring.zone_state_indices.get(&zone) else {
            return false;
        };
        self.config
            .floor_buoyancy_surfaces
            .iter()
            .any(|surface| surface.zone_state_row == zone_row)
    }

    /// Scalar ideal-capacity success accounting: records the zone's last-good
    /// capacity and clears its failure, warning and degraded-warning state,
    /// logging recovery when the captured prior state shows a warning or
    /// degraded fallback. The step-scoped active degraded set is left to
    /// `prepare_inputs`.
    fn record_scalar_ideal_capacity_success(
        &mut self,
        zone: ZoneId,
        hvac_share: f64,
        prior_failure_count: usize,
        prior_warned: bool,
        prior_degraded_warned: bool,
    ) -> f64 {
        self.last_good_capacity_w.insert(zone, hvac_share);
        let prethreshold = self.ideal_capacity_warned_zones.remove(&zone) || prior_warned;
        let degraded =
            self.ideal_capacity_degraded_warned_zones.remove(&zone) || prior_degraded_warned;
        self.ideal_capacity_failure_counts.remove(&zone);
        if prethreshold || degraded {
            tracing::info!(
                zone_id = zone.0,
                consecutive_failures = prior_failure_count,
                degraded_fallback = degraded,
                "solve_ideal_capacity_for_target: recovered after {prior_failure_count} \
                 consecutive failures"
            );
        }
        hvac_share
    }

    /// Scalar ideal-capacity failure accounting: increments the zone's
    /// consecutive failure count, degrades to its last-good capacity at the
    /// configured threshold, and logs each state transition once.
    fn record_scalar_ideal_capacity_failure(
        &mut self,
        zone: ZoneId,
        target_c: f64,
        error: &dyn std::fmt::Display,
    ) -> f64 {
        let t_zone = self
            .wiring
            .zone_state_indices
            .get(&zone)
            .map(|&idx| self.x[idx])
            .unwrap_or(f64::NAN);
        let t_out = self
            .wiring
            .outdoor_temp_input_indices
            .first()
            .map(|&idx| self.last_u[idx])
            .unwrap_or(f64::NAN);
        let count = self
            .ideal_capacity_failure_counts
            .entry(zone)
            .and_modify(|c| *c += 1)
            .or_insert(1);

        let threshold = self.config.ideal_capacity_degraded_threshold;
        if *count >= threshold
            && let Some(&last_good) = self.last_good_capacity_w.get(&zone)
        {
            self.ideal_capacity_degraded_zones.insert(zone);
            if self.ideal_capacity_degraded_warned_zones.insert(zone) {
                tracing::error!(
                    zone_id = zone.0,
                    target_c,
                    t_zone_c = t_zone,
                    oat_c = t_out,
                    consecutive_failures = count,
                    last_good_capacity_w = last_good,
                    error = %error,
                    "solve_ideal_capacity_for_target: threshold {threshold} exceeded, \
                         falling back to last-good capacity {last_good:.0} W"
                );
            } else {
                tracing::debug!(
                    zone_id = zone.0,
                    target_c,
                    consecutive_failures = count,
                    last_good_capacity_w = last_good,
                    "solve_ideal_capacity_for_target: degraded fallback \
                         (suppressed), using last-good {last_good:.0} W"
                );
            }
            return last_good;
        }

        if self.ideal_capacity_warned_zones.insert(zone) {
            tracing::warn!(
                zone_id = zone.0,
                target_c,
                t_zone_c = t_zone,
                oat_c = t_out,
                consecutive_failures = count,
                threshold,
                error = %error,
                "solve_ideal_capacity_for_target failed, returning 0"
            );
        } else {
            tracing::debug!(
                zone_id = zone.0,
                target_c,
                consecutive_failures = count,
                threshold,
                error = %error,
                "solve_ideal_capacity_for_target failed (suppressed), returning 0"
            );
        }
        0.0
    }

    pub(super) fn build_coupling(&mut self) -> std::result::Result<(), HaresError> {
        use crate::state_space::{ColumnCoupling, coalesce_validated_column_couplings};

        if !self.doorway_connections.is_empty() {
            self.invalidate_doorway_operator();
        }
        if self.raw_coupling_buf.capacity() < self.max_column_couplings
            || self.coupling_buf.capacity() < self.max_column_couplings
            || self.last_coupling.capacity() < self.max_column_couplings
            || self.legacy_coupling_buf.capacity()
                < self.max_column_couplings + self.max_diag_couplings
            || self.diag_coupling_buf.capacity() < self.max_diag_couplings
            || self
                .last_diag_coupling
                .as_ref()
                .is_some_and(|diag| diag.capacity() < self.max_diag_couplings)
        {
            self.ensure_coupling_buffer_capacities();
        }
        self.raw_coupling_buf.clear();
        self.diag_coupling_buf.clear();
        let diag_active = self.config.film_coefficient_model == FilmCoefficientModel::PerStepTarp
            && !self.config.interior_convection_injections.is_empty();
        if !diag_active
            && self.infiltration_buf.is_empty()
            && self.lwr_coupling_buf.is_empty()
            && self.skin_damping_buf.is_empty()
        {
            self.coupling_buf.clear();
            self.coupling_is_inert = false;
            if self.woodbury_factorized_model.is_some() {
                self.invalidate_woodbury_factorization();
            }
            return Ok(());
        }
        // The scheduled flow's share of the indoor zone's airflow conductance
        // rides the active variant's discretized matrices (the conductance is
        // folded into the continuous matrices before discretization); the
        // coupling carries only the residual: the recovery offset, the
        // operating density's ratio, and the infiltration and natural-ventilation
        // shares. Without an
        // active variant the whole conductance rides the coupling.
        let indoor_forced_conductance_w_k = self.active_forced_conductance_w_k();
        let indoor_zone = self.config.indoor_zone_id;
        let active_model = match self.active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        let b_eff = active_model.b_eff();
        let state_dim = active_model.state_dim();
        let input_dim = active_model.input_dim();
        let table_idx = self.active_flow_model.map_or(0, |idx| idx + 1);
        let zero_transfer_columns = self.zero_transfer_columns[table_idx].as_slice();
        let mut saw_inert_coupling = false;
        for inf in &self.infiltration_buf {
            let Some(&(_, state_idx, input_idx)) = self
                .zone_coupling_indices
                .iter()
                .find(|(z, _, _)| *z == inf.zone)
            else {
                continue;
            };
            // A zero current total still needs a negative residual when the
            // active variant carries a nonzero baked share.
            let h_coupled_w_k = match indoor_forced_conductance_w_k {
                Some(g) if inf.zone == indoor_zone => inf.h_inf_w_k - g,
                _ => inf.h_inf_w_k,
            };
            if h_coupled_w_k.abs() < 1e-15 {
                continue;
            }
            push_coupling_candidate(
                &mut self.raw_coupling_buf,
                ColumnCoupling {
                    state_idx,
                    input_col: input_idx,
                    conductance_w_k: h_coupled_w_k,
                    driving_temp_c: inf.t_forcing_c,
                },
                zero_transfer_columns,
                state_dim,
                input_dim,
                self.max_column_couplings,
                &mut saw_inert_coupling,
            )?;
        }

        // Linearised exterior LWR coupling for rad_frac == 0 surfaces.
        //
        // The full T^4 LWR flux is split into a forcing part (h_rad * T_eff,
        // dependent on sky/air temperature only) and a conductance part
        // (h_rad * T_surf, dependent on the zone state). The full-column
        // Woodbury operator applies the solved correction through every row
        // of the surface's input column.
        for &(state_idx, input_idx, h_rad_w_k, t_eff_c) in &self.lwr_coupling_buf {
            if h_rad_w_k.abs() < 1e-15 {
                continue;
            }
            push_coupling_candidate(
                &mut self.raw_coupling_buf,
                ColumnCoupling {
                    state_idx,
                    input_col: input_idx,
                    conductance_w_k: h_rad_w_k,
                    driving_temp_c: t_eff_c,
                },
                zero_transfer_columns,
                state_dim,
                input_dim,
                self.max_column_couplings,
                &mut saw_inert_coupling,
            )?;
        }

        // Eliminated-skin damping above the dimensionless feedback-gain
        // threshold, routed through the same full-column operator. The
        // driving temperature is the current node temperature, so the
        // correction vanishes at its fixed point and adds no bias.
        for &(state_idx, input_idx, coupling_w_k, _) in &self.skin_damping_buf {
            if coupling_w_k.abs() < 1e-15 {
                continue;
            }
            let candidate = ColumnCoupling {
                state_idx,
                input_col: input_idx,
                conductance_w_k: coupling_w_k,
                driving_temp_c: self.x.get(state_idx).copied().unwrap_or(f64::NAN),
            };
            candidate
                .validate(self.raw_coupling_buf.len(), state_dim, input_dim)
                .map_err(column_coupling_validation_error)?;
            let b_coeff = b_eff[(state_idx, input_idx)];
            if coupling_w_k * b_coeff <= SKIN_DAMPING_COUPLING_THRESHOLD {
                continue;
            }
            push_validated_coupling_candidate(
                &mut self.raw_coupling_buf,
                candidate,
                zero_transfer_columns,
                self.max_column_couplings,
                &mut saw_inert_coupling,
            )?;
        }

        if self.raw_coupling_buf.is_empty() {
            self.coupling_buf.clear();
        } else {
            coalesce_validated_column_couplings(
                &self.raw_coupling_buf,
                state_dim,
                input_dim,
                &mut self.coupling_buf,
            )
            .map_err(column_coupling_coalesce_error)?;
        }

        // Build the experimental diagonal correction before selecting the
        // operator. A combined legacy step must not be rejected merely because
        // its column-only Woodbury matrix is singular.
        if diag_active {
            self.apply_convection_forcing()?;
        }
        if self.coupling_buf.is_empty() || !self.diag_coupling_buf.is_empty() {
            // Keep the uncoupled step on the legacy dense product so a
            // zero-coupling control stays bitwise identical to the operator
            // without the Woodbury tail. Diagonal corrections select the
            // combined legacy operator instead.
            self.coupling_is_inert = self.coupling_buf.is_empty()
                && self.diag_coupling_buf.is_empty()
                && saw_inert_coupling;
            self.invalidate_woodbury_factorization();
            return Ok(());
        }
        self.coupling_is_inert = false;
        self.factor_woodbury_couplings(false, true, "woodbury coupling factorization failed")
    }

    /// Compute per-step interior convection correction using semi-implicit coupling.
    ///
    /// For each interior boundary, evaluates `tarp_h_natural(tilt_deg, |T_surface - T_zone|, ...)`
    /// and pushes per-node coupling entries into `self.diag_coupling_buf` for the correction
    /// Δh = h_tarp − h_static (difference between per-step TARP coefficient and the frozen
    /// ASHRAE Simple value in the A-matrix).
    ///
    /// The correction is only applied when Δh > 0 (h_tarp exceeds the frozen value).
    /// When Δh < 0 (h_tarp is lower than the frozen value, common for walls/ceilings at
    /// typical indoor ΔT), the A-matrix already overestimates convection — a conservative
    /// overestimate that is numerically stable. Applying a negative semi-implicit diagonal
    /// would make the M matrix ill-conditioned. See Known Limitations.
    ///
    /// When applied (Δh > 0), each surface–zone pair produces two coupling entries:
    /// - Surface node: `d = dt·Δh·A / C_surface` (implicit diagonal, stabilising)
    ///   `forcing = dt·Δh·A·T_zone / C_surface` (explicit off-diagonal)
    /// - Zone node:    `d = dt·Δh·A / C_zone` (implicit diagonal, stabilising)
    ///   `forcing = dt·Δh·A·T_surface / C_zone` (explicit off-diagonal)
    ///
    /// Reference: Walton, G. N. 1983. TARP Reference Manual, NBSSIR 83-2655, Eqs. 90–92.
    fn apply_convection_forcing(&mut self) -> std::result::Result<(), HaresError> {
        if self.config.film_coefficient_model != FilmCoefficientModel::PerStepTarp
            || self.config.interior_convection_injections.is_empty()
        {
            return Ok(());
        }
        self.diag_coupling_buf.clear();

        let dt = self.dt_s;
        // Per-step count: the injections this coupling build withheld. The
        // skip condition reads the state only (the films and the state
        // temperatures), so the prepare and integrate builds count the
        // same skips and the step's count is exact either way.
        self.tarp_negative_delta_skips = 0;

        for (i, inj) in self
            .config
            .interior_convection_injections
            .iter()
            .enumerate()
        {
            let t_surface = self.x[inj.surface_state_index];
            let t_zone = self.x[inj.zone_state_index];

            let delta_t_k = (t_surface - t_zone).abs();

            if delta_t_k < 1e-15 {
                continue;
            }

            // EnergyPlus selects the enhanced upward-flow branch by
            // `(T_zone - T_surface)·cos(tilt_outward) > 0`, not by the raw
            // surface-air ordering: a horizontal floor's outward normal points
            // down (tilt 180°, cos = -1), so it is enhanced when the surface is
            // warmer, while a roof's outward normal points up (tilt 0°) and is
            // enhanced when the zone is warmer. The precomputed signed cosine
            // keeps the branch selection a function of static geometry.
            let above_hotter = (t_zone - t_surface) * self.per_injection_cos_tilt[i] > 0.0;
            let h_tarp = tarp_h_natural_with_abs_cos(
                inj.tilt_deg,
                self.per_injection_cos_tilt[i].abs(),
                delta_t_k,
                above_hotter,
            );

            let static_r_film = self.per_boundary_static_r_film[i];
            let h_static = if static_r_film > 1e-12 {
                1.0 / static_r_film
            } else {
                0.0
            };

            let delta_h = h_tarp - h_static;

            // Correction only applied when TARP exceeds the frozen static
            // coefficient. When h_tarp < h_static, the A-matrix already
            // overestimates convection — a conservative overestimate that
            // is numerically stable (the implicit diagonal would go negative
            // if we attempted to subtract damping via semi-implicit coupling).
            //
            // Known Limitation: walls and ceilings at typical indoor
            // ΔT (1–10 K) have h_tarp < h_static and are not corrected.
            // Full correction requires partial A-matrix reassembly (approach (a)
            // in the ticket), which recomputes the affected rows each timestep.
            if delta_h <= 0.0 {
                // The withheld correction is the documented limitation's
                // reach: counted per injection, in every build profile.
                self.tarp_negative_delta_skips += 1;
                continue;
            }

            let area = inj.area_m2;
            let c_surface = inj.c_surface_j_k.max(1e-12);
            let c_zone = inj.c_zone_j_k.max(1e-12);

            // Semi-implicit diagonal damping: added to M for unconditional stability.
            // delta_h > 0 guarantees d > 0, so M remains positive definite.
            let d_surface = dt * delta_h * area / c_surface;
            let d_zone = dt * delta_h * area / c_zone;

            // Explicit off-diagonal coupling: uses current (bounded) state.
            let forcing_surface = dt * delta_h * area * t_zone / c_surface;
            let forcing_zone = dt * delta_h * area * t_surface / c_zone;

            if self.diag_coupling_buf.len() + 2 > self.max_diag_couplings {
                return Err(HaresError::Envelope(format!(
                    "legacy diagonal coupling count exceeds preallocated capacity {}",
                    self.max_diag_couplings
                )));
            }
            self.diag_coupling_buf
                .push((inj.surface_state_index, d_surface, forcing_surface));
            self.diag_coupling_buf
                .push((inj.zone_state_index, d_zone, forcing_zone));
        }
        Ok(())
    }

    /// Ensures `solve_scratch.n_x` holds `N*x` for the current `self.x` and
    /// `self.active_flow_model`, reusing the cached product when valid.
    fn ensure_n_x(&mut self, count_step_fill: bool) {
        let token = ActiveModelToken(self.active_flow_model);
        if !(self.n_x_valid && self.n_x_model == token) {
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.fill_n_x(&self.x, &mut self.solve_scratch);
            self.n_x_valid = true;
            self.n_x_model = token;
            #[cfg(test)]
            if count_step_fill {
                self.step_n_x_fills += 1;
            }
            #[cfg(not(test))]
            let _ = count_step_fill;
        }
    }

    /// Applies the equal-and-opposite transfers currently stored in
    /// `floor_buoyancy_flux_buf` to `u`.
    fn apply_floor_buoyancy_flux_buf(&self, u: &mut DVector<f64>) {
        for (surface, &q) in self
            .config
            .floor_buoyancy_surfaces
            .iter()
            .zip(&self.floor_buoyancy_flux_buf)
        {
            if q != 0.0 {
                u[surface.surface_input_col] -= q;
                u[surface.zone_input_col] += q;
            }
        }
    }

    /// Apply the conservative backward-Euler TARP upward floor buoyancy
    /// projection to the step's input vector.
    ///
    /// Runs after the coupling build in both the prepare and integrate phases.
    /// The projection reconstructs each eligible floor's true surface
    /// temperature (including the self and cross-surface `G_FF^-1 * Q_s`
    /// source terms the reduced states do not carry), evaluates the
    /// backward-Euler balance against the unaugmented next-step surface-air
    /// difference (the base coupled step's, not the current state's), solves
    /// the strictly monotone scalar balance for the upward flux, and transfers
    /// it as exact equal-and-opposite surface and zone inputs so the First Law
    /// holds to machine precision. It is a strict no-op below the activation
    /// threshold and allocates nothing.
    ///
    /// # Errors
    ///
    /// A surface whose effective response resistance is non-finite or
    /// non-positive fails closed rather than injecting an unbounded flux.
    pub(super) fn apply_floor_buoyancy_forcing(
        &mut self,
        u: &mut DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        if self.config.floor_buoyancy_surfaces.is_empty() {
            return Ok(());
        }
        self.floor_buoyancy_fluxes(u)?;
        self.apply_floor_buoyancy_flux_buf(u);
        Ok(())
    }

    /// Variant of [`Self::apply_floor_buoyancy_forcing`] for `prepare_inputs_inner`
    /// when `solve_scratch.rhs()` already holds `N*x + B_eff*u` for the current
    /// `x`, active model, and pre-transfer `u`.
    fn apply_floor_buoyancy_forcing_from_rhs(
        &mut self,
        u: &mut DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        if self.config.floor_buoyancy_surfaces.is_empty() {
            return Ok(());
        }
        self.floor_buoyancy_base_next_from_rhs()?;
        self.floor_buoyancy_surface_fluxes(u)?;
        self.apply_floor_buoyancy_flux_buf(u);
        Ok(())
    }

    /// Computes each floor surface's upward buoyancy flux [W] for the
    /// pre-transfer input vector `u`, filling `floor_buoyancy_flux_buf` and
    /// leaving the base next-step state in `floor_buoyancy_base_next`.
    ///
    /// Does not mutate `u` or the persistent state. The base next-step state
    /// carries the production coupled operator and is advanced by each
    /// sequential contraction, matching the operator the step applies to the
    /// corrected inputs.
    pub(super) fn floor_buoyancy_fluxes(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.floor_buoyancy_base_next_into(u)?;
        self.floor_buoyancy_surface_fluxes(u)
    }

    /// Computes the base (pre-transfer) next-step state for the input vector
    /// `u` into `floor_buoyancy_base_next`, reusing `solve_scratch.n_x()`
    /// when valid for the active flow model.
    fn floor_buoyancy_base_next_into(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.ensure_n_x(false);
        let n_states = self.model.state_dim();
        if self.floor_buoyancy_d_agg.len() != n_states {
            self.floor_buoyancy_d_agg.resize(n_states, 0.0);
        }
        if self.floor_buoyancy_base_next.len() != n_states {
            self.floor_buoyancy_base_next = DVector::zeros(n_states);
        }
        if !self.diag_coupling_buf.is_empty() {
            self.build_legacy_couplings()?;
            let base_next = &mut self.floor_buoyancy_base_next;
            let d_agg = &mut self.floor_buoyancy_d_agg;
            let n_x = self.solve_scratch.n_x();
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.step_with_identity_coupling_from_nx_into_scratch(
                &self.x,
                n_x,
                u,
                base_next,
                &self.legacy_coupling_buf,
                d_agg,
            );
        } else {
            self.floor_buoyancy_d_agg.fill(0.0);
            if self.coupling_buf.is_empty() || self.coupling_is_inert {
                let n_x = self.solve_scratch.n_x();
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_from_nx_into(n_x, u, &mut self.floor_buoyancy_base_next);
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
                        &mut self.floor_buoyancy_base_next,
                        &mut self.woodbury_scratch,
                    )
                };
                result.map_err(|err| {
                    HaresError::Envelope(format!(
                        "floor buoyancy base next-state step failed: {err}"
                    ))
                })?;
            }
        }
        let mut base_next = std::mem::take(&mut self.floor_buoyancy_base_next);
        let result = self.apply_doorway_operator_to_base(&mut base_next);
        self.floor_buoyancy_base_next = base_next;
        result
    }

    /// Builds `floor_buoyancy_base_next` from an already-computed
    /// `solve_scratch.rhs() = N*x + B_eff*u` with zero matvecs.
    fn floor_buoyancy_base_next_from_rhs(&mut self) -> std::result::Result<(), HaresError> {
        let n_states = self.model.state_dim();
        if self.floor_buoyancy_d_agg.len() != n_states {
            self.floor_buoyancy_d_agg.resize(n_states, 0.0);
        }
        if self.floor_buoyancy_base_next.len() != n_states {
            self.floor_buoyancy_base_next = DVector::zeros(n_states);
        }
        if !self.diag_coupling_buf.is_empty() {
            self.build_legacy_couplings()?;
            let base_next = &mut self.floor_buoyancy_base_next;
            let d_agg = &mut self.floor_buoyancy_d_agg;
            let rhs = self.solve_scratch.rhs();
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.step_with_identity_coupling_from_rhs_into_scratch(
                &self.x,
                rhs,
                base_next,
                &self.legacy_coupling_buf,
                d_agg,
            );
        } else {
            self.floor_buoyancy_d_agg.fill(0.0);
            if self.coupling_buf.is_empty() || self.coupling_is_inert {
                let rhs = self.solve_scratch.rhs();
                self.floor_buoyancy_base_next.copy_from(rhs);
            } else {
                let result = {
                    let rhs = self.solve_scratch.rhs();
                    let model = match self.active_flow_model {
                        Some(idx) => &self.config.ventilation.flow_models[idx].model,
                        None => &self.model,
                    };
                    model.step_with_column_coupling_from_raw_into(
                        rhs,
                        &mut self.floor_buoyancy_base_next,
                        &mut self.woodbury_scratch,
                    )
                };
                result.map_err(|err| {
                    HaresError::Envelope(format!(
                        "floor buoyancy base next-state step failed: {err}"
                    ))
                })?;
            }
        }
        let mut base_next = std::mem::take(&mut self.floor_buoyancy_base_next);
        let result = self.apply_doorway_operator_to_base(&mut base_next);
        self.floor_buoyancy_base_next = base_next;
        result
    }

    /// Fills `floor_buoyancy_response_buf` with the next-state response of a
    /// unit equal-and-opposite surface-to-zone transfer for surface
    /// `surface_idx` through the active coupled operator.
    fn floor_buoyancy_transfer_response(
        &mut self,
        surface_idx: usize,
    ) -> std::result::Result<(), HaresError> {
        let active_flow_model = self.active_flow_model;
        let response = &self.floor_buoyancy_responses[surface_idx];
        let raw = match active_flow_model {
            Some(idx) => response.d_variants.get(idx).ok_or_else(|| {
                HaresError::Envelope(format!(
                    "floor buoyancy projection: active ventilation model {idx} has no \
                     precomputed response ({} variants built)",
                    response.d_variants.len()
                ))
            })?,
            None => &response.d_base,
        };
        let mut output = std::mem::take(&mut self.floor_buoyancy_response_buf);
        if self.diag_coupling_buf.is_empty()
            && (self.coupling_buf.is_empty() || self.coupling_is_inert)
        {
            output.copy_from(raw);
        } else if !self.diag_coupling_buf.is_empty() {
            for row in 0..self.model.state_dim() {
                let damp = self.floor_buoyancy_d_agg[row];
                output[row] = if damp != 0.0 {
                    raw[row] / (1.0 + damp)
                } else {
                    raw[row]
                };
            }
        } else {
            let result = {
                let model = match active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.column_coupling_response_into(raw, &mut output, &mut self.woodbury_scratch)
            };
            if let Err(err) = result {
                self.floor_buoyancy_response_buf = output;
                return Err(HaresError::Envelope(format!(
                    "floor buoyancy transfer response failed for surface {surface_idx}: {err}"
                )));
            }
        }
        let doorway = self.apply_doorway_operator_to_base(&mut output);
        self.floor_buoyancy_response_buf = output;
        doorway
    }

    /// Runs the sequential per-surface buoyancy balance against the current
    /// `floor_buoyancy_base_next`, filling `floor_buoyancy_flux_buf` and
    /// advancing the base state by each contraction so the next surface sees
    /// the same sources the step will. The caller must have set
    /// `floor_buoyancy_base_next` for the same `u`.
    fn floor_buoyancy_surface_fluxes(
        &mut self,
        u: &DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        let n_surfaces = self.config.floor_buoyancy_surfaces.len();
        let single_surface = n_surfaces == 1;
        // When multiple surfaces share the star, contract sequentially on a
        // working copy so later surfaces read earlier corrected sources. A
        // single surface has no successor and reads `u` directly.
        if !single_surface {
            self.floor_buoyancy_work_u.copy_from(u);
        }
        self.floor_buoyancy_flux_buf.clear();
        self.floor_buoyancy_flux_buf.resize(n_surfaces, 0.0);

        for i in 0..n_surfaces {
            // Reconstruct the true surface temperature: the source at this
            // surface node, the base next-step reduced states, the fixed
            // external driving temperatures, and the sibling surface sources
            // sharing the star.
            let (
                surface_input_col,
                zone_input_col,
                zone_state_row,
                x0,
                x_thresh_k,
                r_eff,
                area_m2,
                c_up_w_m2_k43,
                h_static_w_m2_k,
            ) = {
                let surface = &self.config.floor_buoyancy_surfaces[i];
                let u_read = if single_surface {
                    u
                } else {
                    &self.floor_buoyancy_work_u
                };
                let mut t_surface = surface.r_th_k_w * u_read[surface.surface_input_col];
                for &(row, weight) in &surface.temp_from_state {
                    t_surface += weight * self.floor_buoyancy_base_next[row];
                }
                for &(col, weight) in &surface.temp_from_ext {
                    t_surface += weight * u_read[col];
                }
                for &(col, weight) in &surface.cross_surface_inputs {
                    t_surface += weight * u_read[col];
                }
                let x0 = t_surface - self.floor_buoyancy_base_next[surface.zone_state_row];
                (
                    surface.surface_input_col,
                    surface.zone_input_col,
                    surface.zone_state_row,
                    x0,
                    surface.x_thresh_k,
                    surface.r_th_k_w,
                    surface.area_m2,
                    surface.c_up_w_m2_k43,
                    surface.h_static_w_m2_k,
                )
            };
            // Non-finite differences skip like the inactive path rather than
            // reaching the solve; the threshold gate is the fast path.
            if !x0.is_finite() || x0 <= x_thresh_k {
                continue;
            }
            self.floor_buoyancy_transfer_response(i)?;
            let mut r_eff = r_eff;
            for &(row, weight) in &self.config.floor_buoyancy_surfaces[i].temp_from_state {
                r_eff -= weight * self.floor_buoyancy_response_buf[row];
            }
            r_eff += self.floor_buoyancy_response_buf[zone_state_row];
            if !(r_eff.is_finite() && r_eff > 0.0) {
                return Err(HaresError::Envelope(format!(
                    "floor buoyancy projection for surface input column {surface_input_col} \
                     produced a non-positive effective resistance {r_eff} K/W"
                )));
            }

            let (y, x) = solve_floor_buoyancy(x0, r_eff * area_m2, c_up_w_m2_k43, h_static_w_m2_k)
                .map_err(|err| {
                    HaresError::Envelope(format!(
                        "floor buoyancy projection for surface input column {surface_input_col} \
                     failed: {err}"
                    ))
                })?;
            let delta_h = (c_up_w_m2_k43 * y - h_static_w_m2_k).max(0.0);
            let q = delta_h * area_m2 * x;
            if q <= 0.0 {
                continue;
            }
            self.floor_buoyancy_flux_buf[i] = q;
            if !single_surface {
                // Contract the working inputs so the next surface sees the same
                // sources the step will, then advance the base next-step state by
                // this transfer's response for the same reason.
                self.floor_buoyancy_work_u[surface_input_col] -= q;
                self.floor_buoyancy_work_u[zone_input_col] += q;
                for (row, &r) in self.floor_buoyancy_response_buf.iter().enumerate() {
                    self.floor_buoyancy_base_next[row] += r * q;
                }
            }
        }
        Ok(())
    }

    /// Folds the nonlinear upward floor buoyancy into the ideal-capacity
    /// solve's absolute zone-column result, returning `(pre_transfer_input,
    /// fluxes_valid_for_input)`.
    ///
    /// Reuses the base next-step reference (`solve_scratch.tail_rhs`) and
    /// gain column already computed by the immediately preceding scalar solve
    /// tail (`solve_uncoupled_tail`, `solve_column_coupled_tail`, or the
    /// legacy `solve_identity_coupled_tail`) with zero matvecs. When a single
    /// buoyancy surface serves the target zone, the coupled fixed point
    /// `z = total - beta * q(z)` collapses analytically into a single quartic
    /// solve with effective resistance `r_eff_fold = r_eff + alpha * beta`.
    /// Multiple surfaces (or a non-positive folded resistance fallback) run
    /// the bounded fixed-point iteration. Both paths read the caller-staged
    /// `ideal_background_buf` alongside `solve_scratch`.
    pub(super) fn floor_buoyancy_capacity_share(
        &mut self,
        zone: ZoneId,
        total: f64,
        coupled: bool,
    ) -> (f64, bool) {
        #[cfg(any(test, feature = "profiling"))]
        {
            self.ideal_capacity_counters.floor_folds += 1;
        }
        let Some(&zone_row) = self.wiring.zone_state_indices.get(&zone) else {
            return (total, false);
        };
        let Some(&zone_col) = self.wiring.zone_sensible_input_indices.get(&zone) else {
            return (total, false);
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
            return (total, false);
        }

        if self.config.floor_buoyancy_surfaces.len() == 1 {
            let surface = &self.config.floor_buoyancy_surfaces[0];
            if surface.zone_state_row != zone_row {
                return (total, false);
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
                let surface = &self.config.floor_buoyancy_surfaces[0];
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
                if !x0_total.is_finite() || x0_total <= surface.x_thresh_k {
                    self.floor_buoyancy_flux_buf.clear();
                    self.floor_buoyancy_flux_buf.push(0.0);
                    return (total, true);
                }

                if !(g_zone.is_finite() && g_zone > 0.0) {
                    return (total, false);
                }
                if !self.floor_buoyancy_single_response_valid {
                    #[cfg(test)]
                    {
                        self.floor_buoyancy_single_response_misses += 1;
                    }
                    if !self.diag_coupling_buf.is_empty() && coupled {
                        if self.floor_buoyancy_d_agg.len() != n_states {
                            self.floor_buoyancy_d_agg.resize(n_states, 0.0);
                        }
                        self.floor_buoyancy_d_agg
                            .copy_from_slice(self.solve_scratch.d_agg().as_slice());
                    }
                    if self.floor_buoyancy_transfer_response(0).is_err() {
                        return (total, false);
                    }
                    self.floor_buoyancy_single_response_valid = true;
                    self.floor_buoyancy_single_fold_valid = false;
                }
                let fold_key = (zone_row, zone_col, self.solve_scratch.gain_cache_key());
                let fold_cached = self.floor_buoyancy_single_fold_valid
                    && self.floor_buoyancy_single_fold_zone_row == fold_key.0
                    && self.floor_buoyancy_single_fold_zone_col == fold_key.1
                    && self.floor_buoyancy_single_fold_gain_key == fold_key.2;
                if !fold_cached {
                    #[cfg(test)]
                    {
                        self.floor_buoyancy_single_fold_misses += 1;
                    }
                    let surface = &self.config.floor_buoyancy_surfaces[0];
                    let mut r_eff = surface.r_th_k_w;
                    for &(row, weight) in &surface.temp_from_state {
                        r_eff -= weight * self.floor_buoyancy_response_buf[row];
                    }
                    r_eff += self.floor_buoyancy_response_buf[zone_row];
                    if !(r_eff.is_finite() && r_eff > 0.0) {
                        self.floor_buoyancy_single_fold_valid = false;
                        return (total, false);
                    }
                    let beta = self.floor_buoyancy_response_buf[zone_row] / g_zone;
                    let r_eff_fold = r_eff + alpha * beta;
                    if r_eff_fold.is_finite() && r_eff_fold > 0.0 {
                        self.floor_buoyancy_single_fold_valid = true;
                        self.floor_buoyancy_single_fold_zone_row = fold_key.0;
                        self.floor_buoyancy_single_fold_zone_col = fold_key.1;
                        self.floor_buoyancy_single_fold_gain_key = fold_key.2;
                        self.floor_buoyancy_single_fold_beta = beta;
                        self.floor_buoyancy_single_fold_r_eff = r_eff_fold;
                    } else {
                        self.floor_buoyancy_single_fold_valid = false;
                    }
                }
                if self.floor_buoyancy_single_fold_valid {
                    let surface = &self.config.floor_buoyancy_surfaces[0];
                    let Ok((y, x)) = solve_floor_buoyancy(
                        x0_total,
                        self.floor_buoyancy_single_fold_r_eff * surface.area_m2,
                        surface.c_up_w_m2_k43,
                        surface.h_static_w_m2_k,
                    ) else {
                        return (total, false);
                    };
                    let delta_h = (surface.c_up_w_m2_k43 * y - surface.h_static_w_m2_k).max(0.0);
                    let q = (delta_h * surface.area_m2 * x).max(0.0);
                    self.floor_buoyancy_flux_buf.clear();
                    self.floor_buoyancy_flux_buf.push(q);
                    return (total - self.floor_buoyancy_single_fold_beta * q, true);
                }
            }
        }

        self.floor_buoyancy_capacity_share_fixed_point(
            zone_row, zone_col, b_zone, n_states, total, coupled,
        )
    }

    /// Multi-surface (and fallback) fixed-point fold for
    /// [`Self::floor_buoyancy_capacity_share`], reading the zero-zone-input
    /// reference state and gain column from `self.solve_scratch`.
    pub(super) fn floor_buoyancy_capacity_share_fixed_point(
        &mut self,
        zone_row: usize,
        zone_col: usize,
        b_zone: f64,
        n_states: usize,
        total: f64,
        coupled: bool,
    ) -> (f64, bool) {
        let active_flow_model = self.active_flow_model;
        if !(b_zone.is_finite() && b_zone > 0.0) {
            return (total, false);
        }
        if self.floor_buoyancy_d_agg.len() != n_states {
            self.floor_buoyancy_d_agg.resize(n_states, 0.0);
        }
        if self.floor_buoyancy_base_next.len() != n_states {
            self.floor_buoyancy_base_next = DVector::zeros(n_states);
        }
        if self.floor_buoyancy_base_next_ref.len() != n_states {
            self.floor_buoyancy_base_next_ref = DVector::zeros(n_states);
        }
        self.floor_buoyancy_base_next_ref
            .copy_from(self.solve_scratch.tail_rhs());
        self.floor_buoyancy_zone_gain.resize(n_states, 0.0);
        if coupled {
            if !self.diag_coupling_buf.is_empty() {
                self.floor_buoyancy_d_agg
                    .copy_from_slice(self.solve_scratch.d_agg().as_slice());
            } else {
                self.floor_buoyancy_d_agg.fill(0.0);
            }
            self.floor_buoyancy_zone_gain
                .copy_from_slice(self.solve_scratch.gain().as_slice());
        } else {
            self.floor_buoyancy_d_agg.fill(0.0);
            let model = match active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let b_col = model.b_eff().column(zone_col);
            for row in 0..n_states {
                self.floor_buoyancy_zone_gain[row] = b_col[row];
            }
        }
        let gain_zone = self.floor_buoyancy_zone_gain[zone_row];
        if !(gain_zone.is_finite() && gain_zone > 0.0) {
            return (total, false);
        }

        let mut trial_u = std::mem::take(&mut self.floor_buoyancy_trial_u);
        trial_u.copy_from(&self.ideal_background_buf);

        let mut z = total;
        let mut converged = false;
        for _ in 0..FLOOR_BUOYANCY_CAPACITY_MAX_ITERATIONS {
            for row in 0..n_states {
                self.floor_buoyancy_base_next[row] =
                    self.floor_buoyancy_base_next_ref[row] + self.floor_buoyancy_zone_gain[row] * z;
            }
            trial_u[zone_col] = z;
            if self.floor_buoyancy_surface_fluxes(&trial_u).is_err() {
                self.floor_buoyancy_trial_u = trial_u;
                return (total, false);
            }
            let mut q_eff = 0.0;
            let n_surfaces = self.config.floor_buoyancy_surfaces.len();
            for i in 0..n_surfaces {
                if self.config.floor_buoyancy_surfaces[i].zone_state_row != zone_row {
                    continue;
                }
                if self.floor_buoyancy_transfer_response(i).is_err() {
                    self.floor_buoyancy_trial_u = trial_u;
                    return (total, false);
                }
                let d_zone = self.floor_buoyancy_response_buf[zone_row];
                q_eff += (d_zone / gain_zone) * self.floor_buoyancy_flux_buf[i];
            }
            let next = total - q_eff;
            if (next - z).abs() < FLOOR_BUOYANCY_CAPACITY_TOLERANCE_W {
                z = next;
                converged = true;
                break;
            }
            z = next;
        }
        self.floor_buoyancy_trial_u = trial_u;
        (z, converged)
    }

    /// Save the persisted radiative warm starts before a speculative build.
    #[inline(always)]
    fn save_lwr_warm_starts(&mut self) {
        if !self.exterior_surface_temps.is_empty() {
            self.ext_temps_save_buf
                .copy_from_slice(&self.exterior_surface_temps);
        }
        if !self.interior_surface_temps.is_empty() {
            for (save, committed) in self
                .interior_surface_temps_save_buf
                .iter_mut()
                .zip(&self.interior_surface_temps)
            {
                save.copy_from_slice(committed);
            }
        }
        if !self.interior_surface_prev_temps.is_empty() {
            for (save, committed) in self
                .interior_surface_prev_temps_save_buf
                .iter_mut()
                .zip(&self.interior_surface_prev_temps)
            {
                save.copy_from_slice(committed);
            }
        }
    }

    /// Restore the persisted radiative warm starts after a failed build.
    #[cold]
    #[inline(never)]
    fn restore_lwr_warm_starts(&mut self) {
        if !self.exterior_surface_temps.is_empty() {
            self.exterior_surface_temps
                .copy_from_slice(&self.ext_temps_save_buf);
        }
        if !self.interior_surface_temps.is_empty() {
            for (committed, save) in self
                .interior_surface_temps
                .iter_mut()
                .zip(&self.interior_surface_temps_save_buf)
            {
                committed.copy_from_slice(save);
            }
        }
        if !self.interior_surface_prev_temps.is_empty() {
            for (committed, save) in self
                .interior_surface_prev_temps
                .iter_mut()
                .zip(&self.interior_surface_prev_temps_save_buf)
            {
                committed.copy_from_slice(save);
            }
        }
    }

    /// Phase 1: build input vector and coupling from current weather/solar/infiltration.
    /// Stores results in `last_u` and `last_coupling` so that
    /// `solve_ideal_capacity_for_target` sees current-step data.
    ///
    /// This phase's build evaluates the environment half (outdoor columns,
    /// solar, exterior solar, exterior longwave with the skin fixed point)
    /// and stages the capture for the same step's integrate phase to adopt:
    /// the half reads only the environment, the state vector and the
    /// exterior warm start, all unchanged between the two builds, so the
    /// capture reproduces the work exactly and the integrate build skips
    /// the re-evaluation. The capture's validity is exactly one step (see
    /// `env_cache_valid`): a solar override, an exterior fixed-point
    /// update, a restore, a timestep change, or any schedule/environment
    /// identity change between the phases rebuilds.
    ///
    /// Zero allocation: the exterior surface temperatures are saved into and
    /// restored from `ext_temps_save_buf` with `copy_from_slice` (no per-step
    /// clone), and the latent map returned by `build_input_vector` goes back
    /// into `latent_buf` so its table is reused, not reallocated, next step.
    /// The restore keeps this phase side-effect-free on the exterior warm
    /// start: a checkpoint taken between the phases captures the pre-step
    /// temperatures, and the reuse check verifies the warm start the capture
    /// ran from. The converged fixed point itself travels in the capture and
    /// the integrate phase installs it.
    pub(super) fn prepare_inputs_inner(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        control: AirflowControl,
    ) -> Result<(), HaresError> {
        let previous_active_flow_model = self.active_flow_model;
        self.save_lwr_warm_starts();
        if !self.doorway_connections.is_empty() {
            self.save_doorway_mixing();
        }
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_trial_u
                .copy_from(&self.floor_buoyancy_pre_u);
        }
        let result = self.prepare_inputs_inner_commit(ports, env, control);
        if result.is_err() {
            self.restore_failed_prepare(previous_active_flow_model);
        } else {
            self.full_prepare_calls += 1;
        }
        result
    }

    #[cold]
    #[inline(never)]
    fn restore_failed_prepare(&mut self, previous_active_flow_model: Option<usize>) {
        // A failed prepare has not committed a new step. Restore every
        // working input the ideal-capacity solve reads beside last_u and
        // last_coupling so it cannot mix the failed step's inputs with the
        // previously committed operator.
        self.active_flow_model = previous_active_flow_model;
        self.restore_lwr_warm_starts();
        self.restore_doorway_mixing();
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_pre_u
                .copy_from(&self.floor_buoyancy_trial_u);
        }
        self.coupling_buf.clone_from(&self.last_coupling);
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        match &self.last_diag_coupling {
            Some(diag) => self.diag_coupling_buf.clone_from(diag),
            None => self.diag_coupling_buf.clear(),
        }
        self.invalidate_shared_prefix();
        self.invalidate_woodbury_factorization();
    }

    fn prepare_inputs_inner_commit(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        control: AirflowControl,
    ) -> Result<(), HaresError> {
        // Clear per-step degradation tracking: a new step starts fresh.
        self.ideal_capacity_degraded_zones.clear();

        // The step's inputs (last_u, last_coupling) are
        // rebuilt below: any shared ideal-capacity prefix is stale.
        self.invalidate_shared_prefix();

        let (mut u, latent) = self.build_input_vector(ports, env, true, control)?;
        self.exterior_surface_temps
            .copy_from_slice(&self.ext_temps_save_buf);

        self.build_coupling()?;
        if !self.doorway_connections.is_empty() {
            self.refresh_doorway_mixing(env)?;
        }
        // The ideal-capacity solve reads the pre-buoyancy vector: its absolute
        // zone-column result is the pre-transfer value the integration then
        // projects, so the nonlinear transfer is not counted twice. The raw
        // vector is cached separately from the corrected `last_u` and travels
        // in the checkpoint, so a solve before the next prepare reads the same
        // background the written run did.
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_pre_u.copy_from(&u);
            // Fill the shared ideal-capacity prefix (`N*x`, `B_eff*u`, `rhs`)
            // once from the pre-buoyancy input vector so both the buoyancy base
            // step here and subsequent `solve_ideal_capacity_for_target` calls
            // reuse both matrix-vector products.
            let token = ActiveModelToken(self.active_flow_model);
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.fill_shared_prefix(&self.x, &u, &mut self.solve_scratch);
            self.n_x_valid = true;
            self.n_x_model = token;
            // Identical buoyancy in both phases, after the coupling setup so the
            // effective resistance sees the same active coupling operator.
            self.apply_floor_buoyancy_forcing_from_rhs(&mut u)?;
            // Buoyancy rewrites the sibling source columns used by a massless
            // Kiva reconstruction. Refresh only the corrected vector; the
            // separate pre-buoyancy background remains the ideal solve's input.
            if self.ground_system.has_cross_surface_sources() {
                self.refresh_kiva_ground_temperatures(&mut u)?;
            }
            // The prefix was built from the prepared vector; when the previous
            // integrate left a late-arrival delta, the solve's background is
            // `prepared + late` and must refill `B_eff * background`.
            self.shared_prefix_valid = self
                .late_non_hvac_port_input_delta
                .iter()
                .all(|&delta| delta == 0.0);
        }

        // Publish the staged non-port environmental injection and the current
        // prepare build's non-HVAC port share once every fallible part of the
        // build has succeeded. The late-arrival estimate from the previous
        // step stays in place for this step's post-prepare equipment gains.
        std::mem::swap(
            &mut self.non_port_zone_input_w,
            &mut self.non_port_zone_input_buf,
        );
        std::mem::swap(
            &mut self.non_hvac_port_input_w,
            &mut self.non_hvac_port_input_buf,
        );
        self.record_prepared_non_hvac_ports(ports);
        self.input_phase = ThermalInputPhase::Prepared;

        self.last_u.copy_from(&u);
        self.last_coupling.clear();
        for &coupling in &self.coupling_buf {
            self.last_coupling.push(coupling);
        }
        if let Some(diag) = self.last_diag_coupling.as_mut() {
            diag.clone_from(&self.diag_coupling_buf);
        }
        self.u_buf = u;
        // Return the latent buffer's allocation to `latent_buf`: the next
        // `build_input_vector` call reuses it instead of allocating a fresh
        // Vec every step.
        self.latent_buf = latent;
        Ok(())
    }

    /// Re-evaluate the airflow diagnostic gains at the committed post-step
    /// zone temperatures.
    ///
    /// The component conductances were computed from the solved airflow in
    /// `apply_infiltration_and_ventilation`; `build_input_vector` evaluated
    /// their gains against the pre-step zone temperature. After the state swap
    /// `self.x` holds `T_z^{n+1}`, so re-deriving each component gain as
    /// `h_component · (T_forcing − T_z^{n+1})` makes the reported gains and
    /// their sum close at the committed temperature. No AFN, AIM-2, duct
    /// leakage, flow-model selection, or humidity work is repeated, and no
    /// committed state entry, latent payload, or equipment output is touched.
    ///
    /// Zero allocation: the couplings and the per-zone report vector update in
    /// place; their lengths and zone order are unchanged.
    #[inline(always)]
    fn recompute_airflow_diagnostics(&mut self) {
        let indoor_zone = self.config.indoor_zone_id;
        for c in &mut self.infiltration_buf {
            let Some(state_idx) = self
                .zone_coupling_indices
                .iter()
                .find(|(z, _, _)| *z == c.zone)
                .map(|&(_, idx, _)| idx)
                .or_else(|| self.wiring.zone_state_indices.get(&c.zone).copied())
            else {
                continue;
            };
            if state_idx >= self.x.len() {
                continue;
            }
            let delta_t_c = c.t_forcing_c - self.x[state_idx];
            c.q_infiltration_w = c.h_infiltration_w_k * delta_t_c;
            c.q_forced_vent_w = c.h_forced_sensible_w_k * delta_t_c;
            c.q_natural_vent_w = c.h_natural_w_k * delta_t_c;
            c.q_sensible_diagnostic_w = c.h_inf_w_k * delta_t_c;
        }
        for entry in &mut self.component_gains.infiltration_by_zone {
            if let Some(c) = self.infiltration_buf.iter().find(|c| c.zone == entry.0) {
                entry.1 = c.q_infiltration_w;
            }
        }
        if self.component_gains.by_zone.len() == 1 {
            let zone = self.component_gains.by_zone[0].0;
            for coupling in &self.infiltration_buf {
                if coupling.zone == zone {
                    let gains = &mut self.component_gains.by_zone[0].1;
                    gains.infiltration_w = coupling.q_infiltration_w;
                    gains.ventilation_w = coupling.q_forced_vent_w;
                    gains.natural_ventilation_w = coupling.q_natural_vent_w;
                }
            }
        } else {
            for coupling in &self.infiltration_buf {
                if let Ok(index) = self
                    .component_gains
                    .by_zone
                    .binary_search_by_key(&coupling.zone, |(zone, _)| *zone)
                {
                    let gains = &mut self.component_gains.by_zone[index].1;
                    gains.infiltration_w = coupling.q_infiltration_w;
                    gains.ventilation_w = coupling.q_forced_vent_w;
                    gains.natural_ventilation_w = coupling.q_natural_vent_w;
                }
            }
        }
        if let Some(c) = self.infiltration_buf.iter().find(|c| c.zone == indoor_zone) {
            self.component_gains.infiltration_w = c.q_infiltration_w;
            self.component_gains.ventilation_w = c.q_forced_vent_w;
            self.component_gains.natural_ventilation_w = c.q_natural_vent_w;
            self.component_gains.combined_airflow_sensible_w = c.q_sensible_diagnostic_w;
        }
    }

    /// Phase 2: rebuild u from post-dispatch ports, rebuild coupling, run ZOH integration.
    ///
    /// The build adopts the prepare phase's captured environment half when
    /// the reuse check passes (one unchanged environment and thermal state
    /// since the capture): the environment passes re-run only on a miss.
    /// The post-dispatch port passes always run fresh here. The airflow solve
    /// has its own bitwise cache, keyed on the post-dispatch HVAC state and its
    /// other runtime-mutable inputs, so unchanged inputs restore its result
    /// without discarding any port contribution.
    pub(super) fn integrate_inner(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        out: &mut DomainUpdate,
        control: AirflowControl,
    ) -> Result<(), HaresError> {
        let previous_active_flow_model = self.active_flow_model;
        let previous_input_phase = self.input_phase;
        self.save_lwr_warm_starts();
        if !self.doorway_connections.is_empty() {
            self.save_doorway_mixing();
        }
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_pre_u_save_buf
                .copy_from(&self.floor_buoyancy_pre_u);
        }
        let mut state_swapped = false;
        let mut ground_advanced = false;
        let result = self.integrate_inner_commit(
            ports,
            env,
            out,
            control,
            &mut state_swapped,
            &mut ground_advanced,
        );
        if result.is_err() {
            self.restore_failed_integrate(
                previous_active_flow_model,
                previous_input_phase,
                state_swapped,
                ground_advanced,
            );
        }
        result
    }

    #[cold]
    #[inline(never)]
    fn restore_failed_integrate(
        &mut self,
        previous_active_flow_model: Option<usize>,
        previous_input_phase: ThermalInputPhase,
        state_swapped: bool,
        ground_advanced: bool,
    ) {
        // A failed integrate has not committed a new step. Restore every
        // state member the next ideal-capacity solve reads beside last_u
        // and last_coupling so it cannot mix the failed step's inputs with
        // the committed operator, and put the previous state back if it
        // had already swapped. Invalidate caches so the restored model and
        // background refill instead of reusing the failed step's scratch.
        self.active_flow_model = previous_active_flow_model;
        self.input_phase = previous_input_phase;
        self.restore_lwr_warm_starts();
        self.restore_doorway_mixing();
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_pre_u
                .copy_from(&self.floor_buoyancy_pre_u_save_buf);
        }
        self.coupling_buf.clone_from(&self.last_coupling);
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        match &self.last_diag_coupling {
            Some(diag) => self.diag_coupling_buf.clone_from(diag),
            None => self.diag_coupling_buf.clear(),
        }
        if ground_advanced {
            self.ground_system.restore_backup();
        }
        if state_swapped {
            std::mem::swap(&mut self.x, &mut self.rhs_buf);
        }
        // The debug/test port receipt takes its input and response scratch
        // before the fallible coupled step and can return without putting
        // them back. Restore their fixed dimensions so a corrected retry
        // cannot panic on an empty receipt vector. This allocates only
        // after failure.
        #[cfg(any(test, debug_assertions))]
        {
            if self.port_receipt_u_buf.len() != self.model.input_dim() {
                self.port_receipt_u_buf = DVector::zeros(self.model.input_dim());
            }
            if self.port_receipt_bd_buf.len() != self.model.state_dim() {
                self.port_receipt_bd_buf = DVector::zeros(self.model.state_dim());
            }
        }
        self.invalidate_solve_prefix();
        self.invalidate_n_x();
        self.invalidate_woodbury_factorization();
    }

    fn integrate_inner_commit(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        out: &mut DomainUpdate,
        control: AirflowControl,
        state_swapped: &mut bool,
        ground_advanced: &mut bool,
    ) -> Result<(), HaresError> {
        // last_u (rebuilt here) changes on this path, so the u-dependent
        // ideal-capacity prefix is stale. `x` does not change until the swap
        // below, so the cached `N·x` survives into the step and balance; the
        // step's token check guards a model switch from `build_input_vector`.
        self.invalidate_solve_prefix();
        if self.input_phase != ThermalInputPhase::Prepared && !self.doorway_connections.is_empty() {
            self.refresh_doorway_mixing(env)?;
        }

        // Save pre-step exterior surface temperatures so an error before the
        // step commits never advances the checkpointed `lwr_t_prev_c` warm
        // start past the last committed step (matching `prepare_inputs_inner`).
        self.ext_temps_save_buf
            .copy_from_slice(&self.exterior_surface_temps);
        let (mut u, latent_by_zone) = match self.build_input_vector(ports, env, false, control) {
            Ok(built) => built,
            Err(err) => {
                self.exterior_surface_temps
                    .copy_from_slice(&self.ext_temps_save_buf);
                return Err(err);
            }
        };

        let diag_active = self.config.film_coefficient_model == FilmCoefficientModel::PerStepTarp
            && !self.config.interior_convection_injections.is_empty();
        if !self.coupling_inputs_reusable || diag_active {
            self.build_coupling()?;
        }
        // The step's state product `N*x`, shared across floor buoyancy, the
        // state step, and the balance decomposition below. An ideal-capacity
        // solve or prepare phase for this step may have already filled it from
        // this `x`; reuse it when the active model variant is unchanged (the
        // token guards a schedule-driven switch), otherwise refill once.
        self.ensure_n_x(true);

        let buoyancy_base_next_valid = if self.config.floor_buoyancy_surfaces.is_empty() {
            false
        } else {
            self.apply_integrate_floor_buoyancy(&mut u)?
        };
        // The integrate-time buoyancy projection can change the same sibling
        // sources as the prepare-time projection. Keep the committed ground
        // driver and the exact soil-energy integral on the corrected vector.
        if !self.config.floor_buoyancy_surfaces.is_empty()
            && self.ground_system.has_cross_surface_sources()
        {
            self.refresh_kiva_ground_temperatures(&mut u)?;
        }

        // Build the receipt's port vector while the previous state is still
        // available. Buoyancy makes the corrected input nonlinear in the raw
        // ports, so its port share is the full-step transfer minus the
        // environment-only transfer, not the full transfer by itself.
        #[cfg(any(test, debug_assertions))]
        let receipt_shortwave_glazing_out_w;
        #[cfg(any(test, debug_assertions))]
        let receipt_u_port = {
            let mut u_port = std::mem::take(&mut self.port_receipt_u_buf);
            u_port.fill(0.0);
            debug_assert_eq!(
                u_port.len(),
                u.len(),
                "the receipt scratch must track the input dimension"
            );
            let receipt_is_winter = resnet_is_winter(env.current_time.month());
            self.apply_port_convective_inputs(&mut u_port, ports);
            self.apply_port_radiant_inputs(&mut u_port, ports);
            let (_shortwave_injected_w, shortwave_glazing_out_w) =
                self.apply_port_shortwave_inputs(&mut u_port, ports, receipt_is_winter);
            receipt_shortwave_glazing_out_w = shortwave_glazing_out_w;

            if !self.config.floor_buoyancy_surfaces.is_empty() {
                let mut full_flux = std::mem::take(&mut self.port_receipt_buoyancy_flux_buf);
                full_flux.copy_from_slice(&self.floor_buoyancy_flux_buf);
                let mut u_env = std::mem::take(&mut self.floor_buoyancy_trial_u);
                u_env.copy_from(&self.floor_buoyancy_pre_u);
                // Remove every raw port contribution from the raw full vector.
                for (env, port) in u_env.iter_mut().zip(&u_port) {
                    *env -= port;
                }

                let env_result = self.floor_buoyancy_fluxes(&u_env);
                if env_result.is_ok() {
                    for (i, surface) in self.config.floor_buoyancy_surfaces.iter().enumerate() {
                        let q_port = full_flux[i] - self.floor_buoyancy_flux_buf[i];
                        if q_port != 0.0 {
                            u_port[surface.surface_input_col] -= q_port;
                            u_port[surface.zone_input_col] += q_port;
                        }
                    }
                }
                self.floor_buoyancy_flux_buf.copy_from_slice(&full_flux);
                self.floor_buoyancy_trial_u = u_env;
                self.port_receipt_buoyancy_flux_buf = full_flux;
                if let Err(err) = env_result {
                    self.port_receipt_u_buf = u_port;
                    self.exterior_surface_temps
                        .copy_from_slice(&self.ext_temps_save_buf);
                    return Err(err);
                }
            }
            u_port
        };

        // The experimental PerStepTarp correction was built with the column
        // records, so the combined legacy operator is validated before use.
        if !self.diag_coupling_buf.is_empty() {
            self.build_legacy_couplings()?;
        }
        // The coupling build computed the withheld-TARP-correction count;
        // replace the pre-step input assembly's placeholder with this step's
        // own count.
        self.component_gains.tarp_negative_delta_skips = self.tarp_negative_delta_skips;

        // Reuse the staged floor-buoyancy base state when all buoyancy fluxes
        // were zero and convection forcing added no diagonal couplings;
        // otherwise step from the already-cached `N*x`.
        if !(buoyancy_base_next_valid && self.diag_coupling_buf.is_empty()) {
            if !self.diag_coupling_buf.is_empty() {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_with_identity_coupling_from_nx_into_scratch(
                    &self.x,
                    self.solve_scratch.n_x(),
                    &u,
                    &mut self.rhs_buf,
                    &self.legacy_coupling_buf,
                    &mut self.balance_d_agg,
                );
            } else if self.coupling_buf.is_empty() || self.coupling_is_inert {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_from_nx_into(self.solve_scratch.n_x(), &u, &mut self.rhs_buf);
            } else {
                let result = {
                    let model = match self.active_flow_model {
                        Some(idx) => &self.config.ventilation.flow_models[idx].model,
                        None => &self.model,
                    };
                    model.step_with_column_coupling_from_nx_into(
                        self.solve_scratch.n_x(),
                        &u,
                        &mut self.rhs_buf,
                        &mut self.woodbury_scratch,
                    )
                };
                result.map_err(|err| {
                    HaresError::Envelope(format!("woodbury coupled step failed: {err}"))
                })?;
                self.woodbury_scratch.commit_step_products();
            }
        }
        // The staged floor-buoyancy base state already carries the doorway
        // operator; every other branch formed the fixed-operator base and
        // completes the combined step here.
        let base_has_doorway = buoyancy_base_next_valid && self.diag_coupling_buf.is_empty();
        if !self.doorway_connections.is_empty() && !base_has_doorway {
            let mut next = std::mem::take(&mut self.rhs_buf);
            let result = self.apply_doorway_operator_to_base(&mut next);
            self.rhs_buf = next;
            result?;
        }

        std::mem::swap(&mut self.x, &mut self.rhs_buf);
        *state_swapped = true;
        // `self.x` is now the next state: the cached `N·x` describes the
        // previous one and must not be reused by the next step.
        self.invalidate_n_x();
        // -- Thermal balance terms for invariant check -----------------------------
        //
        // Compute the three terms the dwelling's thermal invariant needs.  For
        // uncoupled steps the discrete-time identities are exact.  For coupled
        // steps we use the SAME affine operator that production uses, so the
        // balance closes to machine precision.
        //
        // Uncoupled:  x_next = A_d*x + B_d*u
        // Coupled:    x_next = F*x + G*u + h   for the active coupled operator
        //             (full-column Woodbury or legacy PerStepTarp diagonal)
        //
        // Partition stored (Sum C_i*dT_i/dt) into external (G*u), internal
        // ((F-I)*x), and affine coupling (h) contributions.  Without coupling
        // (h = 0) the three-term balance is identically zero for a correct
        // solver.  With coupling, including h in the gain terms makes the
        // balance exact.
        //
        // Computed in every build profile: the dwelling's
        // check_step_invariants consumes the terms unconditionally.
        {
            self.thermal_balance_q_gains.clear();
            self.thermal_balance_q_loss = 0.0;
            let dt_s = self.dt_s;

            let has_diag = !self.diag_coupling_buf.is_empty();
            let column_coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
            if self.doorway_operator_active {
                let x_prev = std::mem::take(&mut self.rhs_buf);
                let terms = self.combined_balance_terms_w(&u, &x_prev);
                self.rhs_buf = x_prev;
                let (external_w, internal_w, affine_w) = terms?;
                self.thermal_balance_q_gains.push(external_w);
                self.thermal_balance_q_gains.push(affine_w);
                self.thermal_balance_q_loss = -internal_w;
            } else if !column_coupled && !has_diag {
                // Uncoupled step: external = B_d*u, internal = (A_d-I)*x_prev.
                // The zero-state input product reuses the model's precomputed
                // `N*0` so the control path stays bitwise with the uncoupled
                // operator before the Woodbury tail existed.
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_u_only_into(&u, &mut self.balance_buf_a);
                let mut external_w = 0.0_f64;
                for &(idx, c_j_k) in &self.balance_node_terms {
                    external_w += c_j_k * self.balance_buf_a[idx] / dt_s;
                }
                self.thermal_balance_q_gains.push(external_w);
                if self.coupling_is_inert {
                    // An inert column coupling has an exact zero affine term;
                    // keep the coupled gain layout for the invariant consumer.
                    self.thermal_balance_q_gains.push(0.0);
                }

                // (A_d*x_prev - x_prev) = (A_d - I)*x_prev
                let a_d_x = &mut self.balance_buf_b;
                model.step_from_nx_u_zero_into(self.solve_scratch.n_x(), a_d_x);
                let mut internal_w = 0.0_f64;
                for &(idx, c_j_k) in &self.balance_node_terms {
                    internal_w += c_j_k * (a_d_x[idx] - self.rhs_buf[idx]) / dt_s;
                }
                self.thermal_balance_q_loss = -internal_w;
            } else if has_diag {
                let (external_w, internal_w, affine_w) = self.legacy_balance_terms(&u, dt_s)?;
                self.thermal_balance_q_gains.push(external_w);
                self.thermal_balance_q_gains.push(affine_w);
                self.thermal_balance_q_loss = -internal_w;
            } else {
                let (external_w, internal_w, affine_w) = self.woodbury_balance_terms()?;
                self.thermal_balance_q_gains.push(external_w);
                self.thermal_balance_q_gains.push(affine_w);
                self.thermal_balance_q_loss = -internal_w;
            }

            // The meter-versus-network reconciliation's read side (test
            // and debug builds): the port-only input vector through the
            // same operator the balance block just applied to the full
            // vector (`B_d` when uncoupled, the full-column Woodbury
            // response on a coupled step, or the legacy diagonal response
            // under PerStepTarp). For buoyancy, the full-minus-environment corrected
            // input difference restores that linear split. This is the
            // ports' share of the gains term, the delivery the network
            // actually receives, so the ports' meters compare against it
            // directly (the delivered column of the run's energy-closure
            // report is the meters' side of that comparison). The gap
            // column beside it explains the meters-minus-receipt residual
            // exactly: the port input total minus the receipt (the
            // within-step boundary conduction and, on a coupled step, the
            // coupling response it carries) plus the
            // short-wave pass's glazing back-out (the visible gain's
            // re-transmitted share that never enters `u`). A dropped
            // injection is in neither part.
            // The port passes are deterministic functions of the ports,
            // wiring and season flag. They run before the state swap so the
            // environment-only buoyancy baseline uses the previous state;
            // they mutate only receipt scratch, not the integration input.
            // On a capacitance-less model the node list is empty and
            // the receipt reads zero: production cannot reach that state
            // (the assembly errors on a capacitance-less zone), and the
            // reconciliation treats a zero receipt against a live meter
            // as the gap it is.
            #[cfg(any(test, debug_assertions))]
            {
                // The corrected port vector was built before the state swap,
                // including the full-minus-environment buoyancy attribution.
                let u_port = receipt_u_port;
                let shortwave_glazing_out_w = receipt_shortwave_glazing_out_w;
                let mut b_d_port = std::mem::take(&mut self.port_receipt_bd_buf);
                b_d_port.fill(0.0);
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.b_eff().mul_to(&u_port, &mut self.balance_buf_b);
                if !self.doorway_connections.is_empty() {
                    let b_u_port = std::mem::take(&mut self.balance_buf_b);
                    let response = self.fixed_linear_response_into(&b_u_port, &mut b_d_port);
                    self.balance_buf_b = b_u_port;
                    response?;
                    self.apply_doorway_operator_to_base(&mut b_d_port)?;
                } else if self.diag_coupling_buf.is_empty()
                    && (self.coupling_buf.is_empty() || self.coupling_is_inert)
                {
                    model.step_u_only_into(&u_port, &mut b_d_port);
                } else if !self.diag_coupling_buf.is_empty() {
                    // Legacy PerStepTarp response: `(I + D)^-1*B_d*u`, the
                    // `u`-dependent half of the balance block's `g_u`.
                    model.build_coupled_rhs_u_only(
                        &u_port,
                        &mut b_d_port,
                        &self.legacy_coupling_buf,
                    );
                    for i in 0..b_d_port.len() {
                        let d = self.balance_d_agg[i];
                        if d != 0.0 {
                            b_d_port[i] /= 1.0 + d;
                        }
                        b_d_port[i] -= self.balance_buf_a[i];
                    }
                } else {
                    // Full-column Woodbury response R(B_d u_port), the
                    // port-only share through the same coupled operator the
                    // step and balance decomposition apply.
                    let response_result = {
                        let model = match self.active_flow_model {
                            Some(idx) => &self.config.ventilation.flow_models[idx].model,
                            None => &self.model,
                        };
                        model.column_coupling_response_into(
                            &self.balance_buf_b,
                            &mut b_d_port,
                            &mut self.woodbury_scratch,
                        )
                    };
                    response_result.map_err(|err| {
                        HaresError::Envelope(format!("port receipt coupled response failed: {err}"))
                    })?;
                }
                let mut receipt_w = 0.0;
                for &(idx, c_j_k) in &self.balance_node_terms {
                    receipt_w += c_j_k * b_d_port[idx] / self.dt_s;
                }
                let mut uncoupled_receipt_w = 0.0;
                for &(idx, c_j_k) in &self.balance_node_terms {
                    uncoupled_receipt_w += c_j_k * self.balance_buf_b[idx] / self.dt_s;
                }
                // The within-step loss the receipt cannot store: the port
                // input total minus the capacitance-weighted receipt. The
                // column gains are the per-column form of the same identity,
                // `Sum_j u_j*(1 - g_j)`, with `g_j` the column's storage share
                // through the applied operator.
                let u_port_total: f64 = u_port.iter().sum();
                let mut gap_w = u_port_total - receipt_w;
                // The short-wave pass's glazing back-out: the visible gain
                // the meters carry whose re-transmitted share never enters
                // `u` (the pass pools the port's short-wave with the
                // transmitted diffuse solar, and the windows' transmittance
                // share leaves back out through the glazing). A dropped
                // injection is deliberately NOT part of this term: it is
                // not a glazing loss, so it stays in the residual the
                // reconciliation pins to zero.
                gap_w += shortwave_glazing_out_w;
                self.port_receipt_w = receipt_w;
                self.port_receipt_uncoupled_w = uncoupled_receipt_w;
                self.port_receipt_gap_w = gap_w;
                self.port_receipt_bd_buf = b_d_port;
                self.port_receipt_u_buf = u_port;
            }
        }

        // Two-way Kiva operator splitting commits here: the HARES step has
        // advanced against the start-of-step soil interface temperatures in
        // `u`, and `self.rhs_buf` now holds the pre-step state `x_prev`. The
        // equal-and-opposite interface energy computed from that exact discrete
        // step updates the mapped soil face and advances each domain by the
        // exact step `dt_s`. The balance/port-receipt block above is the last
        // fallible work in the step so nothing can fail after ground commits;
        // a multi-domain failure rolls back from the backup captured first,
        // while a single-domain advance restores its own face boundaries.
        if !self.ground_system.is_empty() {
            let single_domain = self.ground_system.domains().len() == 1;
            if !single_domain || cfg!(any(test, debug_assertions)) {
                self.ground_system.capture_backup()?;
            }
            if !single_domain {
                *ground_advanced = true;
            }
            let variant_index = self.active_flow_model.map_or(0, |idx| idx + 1);
            self.ground_system
                .advance(&self.rhs_buf, &u, self.dt_s, env, variant_index)?;
            if single_domain {
                *ground_advanced = true;
            }
        }
        // The airflow diagnostics were evaluated at the pre-step zone
        // temperature when `build_input_vector` ran. Re-evaluate them at the
        // committed post-step temperature now, so the reported component gains
        // and their sum close at `T_z^{n+1}` without re-solving AFN, AIM-2,
        // duct leakage, or humidity.
        self.recompute_airflow_diagnostics();

        // Zero-allocation output: y_next = C·x + D·u into the persistent
        // `y_buf`, with `du_buf` holding the D·u half. Write in place so a
        // later error leaves the reusable output buffer allocated, then move
        // it out only once for `format_domain_update`.
        let model = match self.active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        model.output_into(&self.x, &u, &mut self.y_buf, &mut self.du_buf);

        // Net interior-face convection per boundary category. This feeds the
        // "Wall/Floor/Roof/Window/Internal Mass Heat Gain - Indoor (W)"
        // output columns and the zone-load budget metric
        // (`EnvelopeComponentLoadsKwh::opaque_conduction_kwh`), so it is
        // computed in every build configuration — gating it behind
        // debug/observe_detailed would silently report 0 W zone loads in
        // release builds. The cost is one pass over the boundary list per
        // timestep (a cbrt per surface), negligible next to the coupled
        // solve above.
        if !self.config.boundary_diagnostics.is_empty() {
            self.accumulate_boundary_diagnostics(&u);
        }

        // ── Complete zone air heat-balance residual ───────────────────
        //
        // residual = C_zone·ΔT/dt − (direct air injections + exact matrix
        // exchange + exact coupling contribution).
        //
        // The matrix-exchange term is read from the state
        // equation itself — C/dt·(A_d−I)[zone]·x_prev + C/dt·B_d[zone, env]
        // — which captures inside-face convection AND StarMesh interior LWR
        // AND steady-state boundary conduction exactly as the solver moves
        // them, immune to the reporting gap that made the column-field sum
        // show a spurious 1 kW mean on 600FF (the per-boundary columns are
        // convection-only and per-step TARP by E+/OCHRE convention — they
        // stay as attribution reporting; the residual is computed from the
        // quantities that actually moved the state).
        //
        // The formula absorbs the committed Woodbury corrections into the
        // effective input vector and includes the zone column's within-step
        // absorption, so both free-floating and conditioned steps close to
        // machine precision.
        if !self.zone_energy_balance_specs.is_empty() {
            let n_states = self.model.state_dim();
            let active = self.active_flow_model;
            let rows = match active {
                Some(idx) => &self.zone_exchange_rows[idx + 1],
                None => &self.zone_exchange_rows[0],
            };
            let model = match active {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let b_eff = model.b_eff();
            let single_exchange_row = rows.len() == 1;
            let single_by_zone = self.component_gains.by_zone.len() == 1;
            let indoor_zone = self.config.indoor_zone_id;
            for &(zone, zone_state_idx, c_zone, zone_input_idx) in &self.zone_energy_balance_specs {
                let exchange = if single_exchange_row {
                    if rows[0].0 == zone {
                        Some(&rows[0].1)
                    } else {
                        None
                    }
                } else {
                    rows.iter().find(|(z, _)| *z == zone).map(|(_, r)| r)
                };
                let Some(exchange) = exchange else {
                    continue;
                };
                if exchange.row_w.is_empty()
                    || zone_state_idx >= self.x.len()
                    || zone_state_idx >= self.rhs_buf.len()
                    || zone_input_idx >= u.len()
                {
                    continue;
                }
                // After the swap, self.x is T_next and self.rhs_buf is T_prev.
                let t_prev = self.rhs_buf[zone_state_idx];
                let t_next = self.x[zone_state_idx];
                let stored_w = c_zone * (t_next - t_prev) / self.dt_s;
                // Exact RC exchange into zone air (all matrix paths) for the
                // active model variant: the discrete operator's own row, so a
                // scheduled forced-flow step closes against the matrices that
                // moved it.
                let mut exchange_w: f64 = exchange
                    .row_w
                    .iter()
                    .zip(self.rhs_buf.iter())
                    .map(|(c, t)| c * t)
                    .sum();
                for &(col, coeff) in &exchange.env_col_coeffs {
                    if col < u.len() {
                        exchange_w += coeff * u[col];
                    }
                }
                let scale = c_zone / self.dt_s;
                let mut doorway_response = 0.0;
                if self.doorway_operator_active {
                    for (edge, connection) in self.doorway_connections.iter().enumerate() {
                        let h_mix = self.last_mixing[edge].sensible_conductance_w_k;
                        let injection_w =
                            h_mix * (self.x[connection.state_b] - self.x[connection.state_a]);
                        doorway_response +=
                            self.doorway_g_buf[edge * n_states + zone_state_idx] * injection_w;
                    }
                }
                let mut residual = if self.diag_coupling_buf.is_empty() {
                    let b_row = b_eff.row(zone_state_idx);
                    let committed_q = self.woodbury_scratch.committed_q();
                    let mut q_zone = 0.0;
                    let mut q_other_exchange = 0.0;
                    for (cc, &q_k) in self.coupling_buf.iter().zip(committed_q) {
                        if cc.input_col == zone_input_idx {
                            q_zone += q_k;
                        } else if cc.input_col < b_row.len() {
                            q_other_exchange += q_k * b_row[cc.input_col];
                        }
                    }
                    woodbury_zone_air_balance_residual_w(
                        c_zone,
                        self.dt_s,
                        t_prev,
                        t_next,
                        exchange_w,
                        b_row[zone_input_idx],
                        u[zone_input_idx],
                        q_zone,
                        q_other_exchange,
                    )
                } else {
                    let t_base = t_next - doorway_response;
                    let coupled_w: f64 = self
                        .legacy_coupling_buf
                        .iter()
                        .filter(|&&(idx, _, _)| idx == zone_state_idx)
                        .map(|&(_, d_j, f_j)| scale * (f_j - d_j * (t_prev + t_base)))
                        .sum();
                    let b_zz = b_eff[(zone_state_idx, zone_input_idx)];
                    let direct_input_w =
                        u[zone_input_idx] + (scale * b_zz - 1.0) * u[zone_input_idx];
                    let terms_w = direct_input_w + exchange_w + coupled_w;
                    stored_w - terms_w
                };
                if self.doorway_operator_active {
                    residual -= scale * doorway_response;
                }
                if single_by_zone {
                    if self.component_gains.by_zone[0].0 == zone {
                        self.component_gains.by_zone[0]
                            .1
                            .zone_air_balance_residual_w = residual;
                    }
                } else if let Ok(index) = self
                    .component_gains
                    .by_zone
                    .binary_search_by_key(&zone, |(z, _)| *z)
                {
                    self.component_gains.by_zone[index]
                        .1
                        .zone_air_balance_residual_w = residual;
                }
                if zone == indoor_zone {
                    self.component_gains.zone_air_balance_residual_w = residual;
                }
            }
        }

        // ── Zone energy balance closure check ────────────────────────────────────
        //
        // Per-zone first-law check: compare C_zone × ΔT / dt against the direct
        // port sensible injection for each conditioned zone. EnergyPlus Engineering
        // Reference (2024) "Basis for the Zone and Air System Integration" states
        // that the heat balance method must conserve energy; ASHRAE HoF 2021 Ch.18
        // codifies this as the fundamental requirement of any zone heat balance.
        //
        // This check is intentionally loose: wall-mass energy redistribution
        // (multi-node RC models) and envelope conduction losses are not accounted
        // for here — they flow through the A-matrix coupling and are balanced
        // by construction of the ZOH state equation. The check catches gross
        // errors: sign flips in port injection, wrong B_d columns, mis-wired
        // port indices. A properly configured model should not approach the
        // assertion threshold; the warning threshold will fire on multi-node
        // models during transient conditions where wall-mass exchange dominates
        // the zone air energy balance (~kW-range residuals).
        //
        // Thresholds are wider than the EnergyPlus 0.001 W check because HARES
        // multi-node models distribute energy across wall-mass nodes. The actual
        // residual for a working multi-node model can approach 6 kW during step
        // changes (see invariants.rs:2770-2777 comment).
        self.zone_energy_residuals_buf.clear();
        let update_maps_in_place = self.energy_balance_residuals.len()
            == self.zone_energy_balance_specs.len()
            && self.zone_air_stored_w.len() == self.zone_energy_balance_specs.len();
        if !update_maps_in_place {
            self.energy_balance_residuals.clear();
            self.zone_air_stored_w.clear();
        }
        for &(zone, state_idx, c_zone, input_idx) in &self.zone_energy_balance_specs {
            let t_prev = self.rhs_buf[state_idx];
            let t_next = self.x[state_idx];
            let delta_stored = c_zone * (t_next - t_prev) / self.dt_s;
            let q_port = u[input_idx];
            let residual = (delta_stored - q_port).abs();

            self.zone_energy_residuals_buf
                .push((zone, residual, delta_stored));
            if !update_maps_in_place {
                self.energy_balance_residuals.insert(zone, residual);
                self.zone_air_stored_w.insert(zone, delta_stored);
            }

            // Diagnostic: residual above 5 kW may indicate port-wiring errors.
            // Wall-mass energy redistribution in multi-node RC models can produce
            // residuals of several kW when q_port is large and zone air capacitance
            // is small relative to wall-node capacitances (see invariants.rs:2770-2777).
            // The 5 kW threshold is a practical compromise: catches gross errors
            // (sign flips, missing B_d entries) while tolerating transient wall-mass
            // exchange in models with realistic envelope construction.
            // No assertion is performed — the residual magnitude depends on model
            // complexity and cannot be bounded by a single constant.
            if residual > 5000.0 {
                tracing::warn!(
                    zone = zone.0,
                    residual_w = residual,
                    delta_stored_w = delta_stored,
                    q_port_w = q_port,
                    "zone energy balance residual exceeds 5000 W — \
                     possible port wiring or sign error"
                );
            }
        }
        if update_maps_in_place {
            for (&zone, val) in &mut self.energy_balance_residuals {
                if let Some(&(_, residual, _)) = self
                    .zone_energy_residuals_buf
                    .iter()
                    .find(|(z, _, _)| *z == zone)
                {
                    *val = residual;
                }
            }
            for (&zone, val) in &mut self.zone_air_stored_w {
                if let Some(&(_, _, delta_stored)) = self
                    .zone_energy_residuals_buf
                    .iter()
                    .find(|(z, _, _)| *z == zone)
                {
                    *val = delta_stored;
                }
            }
        }

        // ── Full-system energy balance diagnostic ───────────────────────────────
        //
        // Compute Σ C_i × ΔT_i / dt over ALL thermal nodes (not just zone air).
        // This accounts for wall-mass energy redistribution, conduction through
        // the A-matrix, and all B_d column contributions. The ZOH discretization
        // conserves energy by construction, so at steady state this approaches
        // zero. Non-zero values during transients reflect energy being stored
        // in or released from thermal capacitances.
        //
        // This is a diagnostic — not an assertion or correction. The per-zone
        // check above catches gross port-wiring errors; this full-system check
        // provides visibility into total stored energy for multi-node RC models.
        //
        // Reference: EnergyPlus Engineering Reference
        // "Basis for the Zone and Air System Integration" — the heat balance
        // method requires that the sum of all thermal energy flows across the
        // system boundary equals the rate of change of stored energy in all
        // thermal capacitances.
        self.full_system_stored_energy_w = 0.0;
        if !self.wiring.node_capacitances.is_empty() {
            let mut stored_energy_w: f64 = 0.0;
            for &(idx, c_j_k) in &self.balance_node_terms {
                // After the swap, self.x is T_next and self.rhs_buf is T_prev.
                stored_energy_w += c_j_k * (self.x[idx] - self.rhs_buf[idx]) / self.dt_s;
            }
            self.full_system_stored_energy_w = stored_energy_w;
            tracing::debug!(stored_energy_w, "full-system stored energy change rate [W]");
        }

        // Publish the staged non-port environmental injection and the step's
        // non-HVAC convective share now that every fallible step has
        // succeeded.
        std::mem::swap(
            &mut self.non_port_zone_input_w,
            &mut self.non_port_zone_input_buf,
        );
        // Record each zone's non-HVAC convective share of the sensible input
        // column (`non_hvac_zone_inputs`): the full port accumulation (this
        // step's equipment has stepped) minus the HVAC categories. The
        // sequential-allocation residual is subtracted alongside the physical
        // HVAC categories, so the solver treats it as HVAC service rather
        // than crediting it to a non-HVAC gain. Retained for legacy snapshot
        // compatibility and round-tripped through `ThermalSnapshot`; built-in
        // HVAC no longer consumes it. The prepare phase's partial accumulation
        // does not write this estimate; the ideal-capacity solve nets
        // `non_hvac_port_input_w` plus `late_non_hvac_port_input_delta` at the
        // zone column instead.
        if ports.thermal.is_empty() {
            self.non_hvac_zone_input_w.clear();
        } else {
            let mut in_place_ok = self.non_hvac_zone_input_w.len() == ports.thermal.len()
                && self
                    .non_hvac_zone_input_w
                    .keys()
                    .all(|&zone| ports.thermal.iter().any(|acc| acc.zone == zone));
            if in_place_ok {
                for acc in &ports.thermal {
                    let non_hvac_w = acc.sensible_gain_w
                        - acc.sensible_for_category(hares_types::ThermalCategory::HvacHeating)
                        - acc.sensible_for_category(hares_types::ThermalCategory::HvacCooling)
                        - acc.sensible_for_category(
                            hares_types::ThermalCategory::HvacDehumidification,
                        )
                        - acc
                            .sensible_for_category(hares_types::ThermalCategory::ResidualIdealHvac);
                    if let Some((_, value)) = self
                        .non_hvac_zone_input_w
                        .iter_mut()
                        .find(|(zone, _)| **zone == acc.zone)
                    {
                        *value = non_hvac_w;
                    } else {
                        in_place_ok = false;
                        break;
                    }
                }
            }
            if !in_place_ok {
                self.non_hvac_zone_input_w.clear();
                for acc in &ports.thermal {
                    let non_hvac_w = acc.sensible_gain_w
                        - acc.sensible_for_category(hares_types::ThermalCategory::HvacHeating)
                        - acc.sensible_for_category(hares_types::ThermalCategory::HvacCooling)
                        - acc.sensible_for_category(
                            hares_types::ThermalCategory::HvacDehumidification,
                        )
                        - acc
                            .sensible_for_category(hares_types::ThermalCategory::ResidualIdealHvac);
                    self.non_hvac_zone_input_w.insert(acc.zone, non_hvac_w);
                }
            }
        }

        // Publish the late-arrival non-HVAC port input vector for the next
        // step's ideal-capacity solve: the integrated build's port-only vector
        // minus this step's prepared vector, across every input column. The
        // prepared vector is left in place, so after integrate the two sum to
        // the integrated non-HVAC port injection. A standalone integrate
        // without an immediately preceding prepare has no current baseline;
        // its gains are part of the integrated input, not late arrivals to
        // estimate again. Publish that integrated port vector so an ideal solve
        // before the next prepare nets the same gains its background contains.
        // Matching on the phase also prevents a direct integrate after an
        // earlier step from differencing against that stale prepare.
        match self.input_phase {
            ThermalInputPhase::Prepared => {
                for i in 0..self.late_non_hvac_port_input_delta.len() {
                    self.late_non_hvac_port_input_delta[i] =
                        self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
                }
            }
            ThermalInputPhase::Unprepared | ThermalInputPhase::Integrated => {
                self.late_non_hvac_port_input_delta.fill(0.0);
                self.non_hvac_port_input_w
                    .copy_from(&self.non_hvac_port_input_buf);
            }
        }
        self.input_phase = ThermalInputPhase::Integrated;

        self.last_u.copy_from(&u);
        self.last_coupling.clear();
        for &coupling in &self.coupling_buf {
            self.last_coupling.push(coupling);
        }
        if self.config.film_coefficient_model == FilmCoefficientModel::PerStepTarp {
            match self.last_diag_coupling.as_mut() {
                Some(diag) => diag.clone_from(&self.diag_coupling_buf),
                None => self.last_diag_coupling = Some(self.diag_coupling_buf.clone()),
            }
        } else {
            self.last_diag_coupling = None;
        }
        self.u_buf = u;
        if !self.doorway_connections.is_empty() {
            self.commit_doorway_sensible_flows();
            self.apply_doorway_zone_gains();
        }
        if self.is_multi_zone() {
            self.recompute_multi_zone_aggregate_gains();
        }

        let y_next = std::mem::replace(&mut self.y_buf, DVector::zeros(0));
        self.format_domain_update(&y_next, latent_by_zone, out);
        self.y_buf = y_next;
        Ok(())
    }

    #[inline(never)]
    fn apply_integrate_floor_buoyancy(&mut self, u: &mut DVector<f64>) -> Result<bool, HaresError> {
        self.floor_buoyancy_pre_u.copy_from(u);
        if let Err(err) = self.apply_floor_buoyancy_forcing(u) {
            self.exterior_surface_temps
                .copy_from_slice(&self.ext_temps_save_buf);
            return Err(err);
        }
        if self.floor_buoyancy_flux_buf.iter().all(|&q| q == 0.0) {
            // Zero buoyancy transfer leaves `u` unchanged, so
            // `floor_buoyancy_base_next` (and `floor_buoyancy_d_agg` when
            // coupled) already holds the exact next state for this
            // `(x, u, coupling_buf)`. Stage into `rhs_buf` before the
            // debug port receipt overwrites `floor_buoyancy_base_next`.
            self.rhs_buf.copy_from(&self.floor_buoyancy_base_next);
            if self.diag_coupling_buf.is_empty()
                && !self.coupling_buf.is_empty()
                && !self.coupling_is_inert
            {
                // The base next-state step left the coupled step products
                // in the Woodbury scratch; isolate them before the debug
                // port receipt's trial buoyancy solve reuses the scratch.
                self.woodbury_scratch.commit_step_products();
            }
            if !self.coupling_buf.is_empty() || !self.diag_coupling_buf.is_empty() {
                self.balance_d_agg
                    .copy_from_slice(&self.floor_buoyancy_d_agg);
            }
            return Ok(true);
        }
        Ok(false)
    }

    #[inline(never)]
    fn accumulate_boundary_diagnostics(&mut self, u: &DVector<f64>) {
        // Live window exterior-film conductance deltas augment the static
        // steady-state window conduction when that exact surface owns a
        // diagnostic, so window_heat_gain_w reports the solved U_live. The
        // surface-to-diagnostic association is precomputed at construction.
        self.window_diagnostic_residual_w.fill(0.0);
        for &(surface_id, state_idx, delta_ua) in &self.window_live_delta_ua_buf {
            if let Some(&diag_idx) = self.window_diagnostic_by_surface.get(&surface_id) {
                self.window_diagnostic_residual_w[diag_idx] +=
                    delta_ua * (self.cached_outdoor_temp_c - self.x[state_idx]);
            }
        }
        for (i, diag) in self.config.boundary_diagnostics.iter().enumerate() {
            use super::config::{BoundaryDiagnosticInfo, DrivingTemp};
            let (q, category, zone_id) = match diag {
                BoundaryDiagnosticInfo::RCNode {
                    inner_state_index,
                    zone_id,
                    area_m2,
                    tilt_deg,
                    radiation_frac,
                    category,
                } => {
                    let zone_output_idx = self
                        .wiring
                        .zone_output_indices
                        .get(zone_id)
                        .copied()
                        .expect(
                            "diagnostic zone output index must exist in the wiring; \
                             validated at ThermalSolver construction",
                        );
                    let t_zone = self.y_buf[zone_output_idx];
                    let t_surface = if let Some(surface_idx) = self.floor_buoyancy_by_diagnostic[i]
                    {
                        // An exact-Schur slab's diagnostic must include
                        // the same source-driven surface lift and upward
                        // transfer the state step used. The legacy
                        // two-path divider omits both.
                        let surface = &self.config.floor_buoyancy_surfaces[surface_idx];
                        let mut reconstructed = surface.r_th_k_w * u[surface.surface_input_col];
                        for &(row, weight) in &surface.temp_from_state {
                            reconstructed += weight * self.x[row];
                        }
                        for &(col, weight) in &surface.temp_from_ext {
                            reconstructed += weight * u[col];
                        }
                        for &(col, weight) in &surface.cross_surface_inputs {
                            reconstructed += weight * u[col];
                        }
                        reconstructed
                    } else {
                        let t_node = self.x[*inner_state_index];
                        radiation_frac * t_node + (1.0 - radiation_frac) * t_zone
                    };
                    let delta_t_k = (t_surface - t_zone).abs();
                    // 0.1 K floor for numerical stability at exactly-equal
                    // temperatures (matches the floor in film_coefficients.rs
                    // exterior TARP path). At ΔT = 0 K, h_conv = 0 (cbrt(0) = 0),
                    // which is physically correct: no buoyancy-driven convection
                    // without a temperature difference.
                    let delta_t_clamped = delta_t_k.max(0.1);
                    // above_hotter: true when the surface is warmer than the
                    // zone air (heat flows from surface to air: enhanced
                    // convection for upward heat flow, reduced for downward).
                    let above_hotter = t_surface > t_zone;
                    // Per-step TARP natural convection coefficient [W/(m²·K)].
                    // Replaces the frozen init-time film resistance with the
                    // ΔT-dependent EnergyPlus default interior convection model.
                    // Eq. 90-92, Walton 1983 NBSSIR 83-2655.
                    // Note: the A-matrix conductance is still frozen (per
                    // the Known Limitations); this diagnostic-only fix
                    // reports the physically correct convective flux without
                    // changing the state-space discretization.
                    // Precomputed `|cos(tilt)|`, static per boundary and
                    // bit-identical to `tarp_h_natural`'s own evaluation.
                    let h_nat = tarp_h_natural_with_abs_cos(
                        *tilt_deg,
                        self.abs_cos_tilt[i],
                        delta_t_clamped,
                        above_hotter,
                    );
                    let q_conv_w = h_nat * area_m2 * (t_surface - t_zone);
                    (q_conv_w, *category, *zone_id)
                }
                BoundaryDiagnosticInfo::SteadyState {
                    zone_id,
                    ua_w_k,
                    driving_temp,
                    category,
                    ..
                } => {
                    let zone_output_idx = self
                        .wiring
                        .zone_output_indices
                        .get(zone_id)
                        .copied()
                        .expect(
                            "steady-state diagnostic zone output index must exist; \
                                 validated at ThermalSolver construction",
                        );
                    let t_zone = self.y_buf[zone_output_idx];
                    let t_driving = match driving_temp {
                        DrivingTemp::Outdoor => self.cached_outdoor_temp_c,
                        DrivingTemp::Zone(driving_zone) => {
                            let driving_output_idx = self
                                .wiring
                                .zone_output_indices
                                .get(driving_zone)
                                .copied()
                                .expect(
                                    "steady-state diagnostic driving-zone output index must exist; \
                                     validated at ThermalSolver construction",
                                );
                            self.y_buf[driving_output_idx]
                        }
                        DrivingTemp::Ground(driver) => {
                            // Look up the cached start-of-step driving
                            // temperature by canonical driver key.
                            let key = driver.key();
                            self.cached_ground_temps_c
                                .iter()
                                .zip(self.wiring.ground_drivers.iter())
                                .find(|(_, d)| d.key() == key)
                                .map(|(t, _)| *t)
                                .expect(
                                    "ground driver key must exist in the parallel \
                                     driver cache; both are built in the same loop \
                                     in apply_outdoor_inputs",
                                )
                        }
                    };
                    (
                        ua_w_k * (t_driving - t_zone) + self.window_diagnostic_residual_w[i],
                        *category,
                        *zone_id,
                    )
                }
            };
            let zone_entry = self
                .component_gains
                .by_zone
                .binary_search_by_key(&zone_id, |(z, _)| *z)
                .ok()
                .map(|index| &mut self.component_gains.by_zone[index].1);
            match category {
                super::config::BoundaryCategory::Wall => {
                    self.component_gains.wall_heat_gain_w += q;
                    if let Some(gains) = zone_entry {
                        gains.wall_heat_gain_w += q;
                    }
                }
                super::config::BoundaryCategory::Floor => {
                    self.component_gains.floor_heat_gain_w += q;
                    if let Some(gains) = zone_entry {
                        gains.floor_heat_gain_w += q;
                    }
                }
                super::config::BoundaryCategory::Roof => {
                    self.component_gains.roof_heat_gain_w += q;
                    if let Some(gains) = zone_entry {
                        gains.roof_heat_gain_w += q;
                    }
                }
                super::config::BoundaryCategory::Window => {
                    self.component_gains.window_heat_gain_w += q;
                    if let Some(gains) = zone_entry {
                        gains.window_heat_gain_w += q;
                    }
                }
                super::config::BoundaryCategory::InternalMass => {
                    self.component_gains.internal_mass_heat_gain_w += q;
                    if let Some(gains) = zone_entry {
                        gains.internal_mass_heat_gain_w += q;
                    }
                }
                super::config::BoundaryCategory::InterzonePartition => {
                    if let Some(gains) = zone_entry {
                        gains.interzone_partition_heat_gain_w += q;
                    }
                }
            }
        }
    }

    /// Publishes the legacy aggregate gains mirrored by
    /// `component_gains.by_zone` as their multi-zone sums. Single-zone models
    /// leave the legacy indoor aliases untouched bit-for-bit.
    fn recompute_multi_zone_aggregate_gains(&mut self) {
        if !self.is_multi_zone() {
            return;
        }
        let mut window_solar = 0.0;
        let mut window_through_glass = 0.0;
        let mut wall = 0.0;
        let mut floor = 0.0;
        let mut roof = 0.0;
        let mut window = 0.0;
        let mut internal_mass = 0.0;
        let mut infiltration = 0.0;
        let mut ventilation = 0.0;
        let mut natural_ventilation = 0.0;
        let mut interior_lwr = 0.0;
        let mut internal_gain = 0.0;
        let mut hvac_heating = 0.0;
        let mut hvac_cooling = 0.0;
        let mut residual = 0.0;
        for (zone, gains) in &self.component_gains.by_zone {
            if !self.is_legacy_aggregate_zone(*zone) {
                continue;
            }
            window_solar += gains.window_injected_w;
            window_through_glass += gains.window_solar_w;
            wall += gains.wall_heat_gain_w;
            floor += gains.floor_heat_gain_w;
            roof += gains.roof_heat_gain_w;
            window += gains.window_heat_gain_w;
            internal_mass += gains.internal_mass_heat_gain_w;
            infiltration += gains.infiltration_w;
            ventilation += gains.ventilation_w;
            natural_ventilation += gains.natural_ventilation_w;
            interior_lwr += gains.interior_lwr_w;
            internal_gain += gains.internal_gain_w;
            hvac_heating += gains.hvac_heating_w;
            hvac_cooling += gains.hvac_cooling_w;
            residual += gains.zone_air_balance_residual_w;
        }
        let combined_airflow_sensible_w = self
            .infiltration_buf
            .iter()
            .filter(|coupling| self.is_legacy_aggregate_zone(coupling.zone))
            .map(|coupling| coupling.q_sensible_diagnostic_w)
            .sum();
        let gains = &mut self.component_gains;
        gains.combined_airflow_sensible_w = combined_airflow_sensible_w;
        gains.window_solar_w = window_solar;
        gains.window_through_glass_w = window_through_glass;
        gains.wall_heat_gain_w = wall;
        gains.floor_heat_gain_w = floor;
        gains.roof_heat_gain_w = roof;
        gains.window_heat_gain_w = window;
        gains.internal_mass_heat_gain_w = internal_mass;
        gains.infiltration_w = infiltration;
        gains.ventilation_w = ventilation;
        gains.natural_ventilation_w = natural_ventilation;
        gains.interior_lwr_w = interior_lwr;
        gains.internal_gain_w = internal_gain;
        gains.hvac_heating_w = hvac_heating;
        gains.hvac_cooling_w = hvac_cooling;
        gains.zone_air_balance_residual_w = residual;
    }

    #[inline(never)]
    fn legacy_balance_terms(
        &mut self,
        u: &DVector<f64>,
        dt_s: f64,
    ) -> Result<(f64, f64, f64), HaresError> {
        let n_states = self.x.len();
        let balance_bufs = (
            &mut self.balance_buf_a,
            &mut self.balance_buf_b,
            &mut self.balance_buf_c,
        );
        let h = balance_bufs.0;
        let g_u = balance_bufs.1;
        let f_minus_i_x = balance_bufs.2;
        let model = match self.active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        let d_agg = &self.balance_d_agg;

        model.build_coupled_rhs_zero(h, &self.legacy_coupling_buf);
        for i in 0..n_states {
            if d_agg[i] != 0.0 {
                h[i] /= 1.0 + d_agg[i];
            }
        }

        model.build_coupled_rhs_u_only(u, g_u, &self.legacy_coupling_buf);
        for i in 0..n_states {
            if d_agg[i] != 0.0 {
                g_u[i] /= 1.0 + d_agg[i];
            }
        }
        for i in 0..n_states {
            g_u[i] -= h[i];
        }

        model.build_coupled_rhs_from_nx_u_zero(
            &self.rhs_buf,
            self.solve_scratch.n_x(),
            f_minus_i_x,
            &self.legacy_coupling_buf,
        );
        for i in 0..n_states {
            if d_agg[i] != 0.0 {
                f_minus_i_x[i] /= 1.0 + d_agg[i];
            }
        }
        for i in 0..n_states {
            f_minus_i_x[i] = f_minus_i_x[i] - h[i] - self.rhs_buf[i];
        }

        let mut external_w = 0.0_f64;
        let mut internal_w = 0.0_f64;
        let mut affine_w = 0.0_f64;
        for &(idx, c_j_k) in &self.balance_node_terms {
            external_w += c_j_k * g_u[idx] / dt_s;
            internal_w += c_j_k * f_minus_i_x[idx] / dt_s;
            affine_w += c_j_k * h[idx] / dt_s;
        }
        Ok((external_w, internal_w, affine_w))
    }

    #[inline(never)]
    fn woodbury_balance_terms(&mut self) -> Result<(f64, f64, f64), HaresError> {
        let model = match self.active_flow_model {
            Some(idx) => &self.config.ventilation.flow_models[idx].model,
            None => &self.model,
        };
        if self.balance_node_terms.is_empty()
            && model.scalar_column_balance_is_trivially_zero(
                self.solve_scratch.n_x(),
                &self.woodbury_scratch,
            )
        {
            return Ok((0.0, 0.0, 0.0));
        }
        model
            .woodbury_balance_terms_w(
                self.solve_scratch.n_x(),
                &self.rhs_buf,
                &self.balance_node_terms,
                self.dt_s,
                &mut self.woodbury_scratch,
            )
            .map_err(|err| {
                HaresError::Envelope(format!("thermal balance affine step failed: {err}"))
            })
    }

    /// Capture the committed state `resolve_internal` must restore when either
    /// phase fails, reusing preallocated buffers so the steady-state hot path
    /// stays allocation-free.
    #[inline(always)]
    fn capture_resolve_backup(&mut self) {
        {
            let backup = &mut self.resolve_backup;
            std::mem::swap(&mut backup.last_u, &mut self.last_u);
            std::mem::swap(&mut backup.last_coupling, &mut self.last_coupling);
            std::mem::swap(
                &mut backup.non_hvac_port_input_w,
                &mut self.non_hvac_port_input_w,
            );
            std::mem::swap(
                &mut backup.non_port_zone_input_w,
                &mut self.non_port_zone_input_w,
            );
            std::mem::swap(
                &mut backup.ideal_capacity_degraded_zones,
                &mut self.ideal_capacity_degraded_zones,
            );
        }
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.capture_floor_resolve_backup();
        }
        if !self.interior_surface_temps.is_empty() || !self.interior_surface_prev_temps.is_empty() {
            self.capture_interior_resolve_backup();
        }
        let backup = &mut self.resolve_backup;
        backup.last_diag_coupling.clear();
        match &self.last_diag_coupling {
            Some(diag) => {
                backup.last_diag_coupling.extend_from_slice(diag);
                backup.last_diag_coupling_present = true;
            }
            None => backup.last_diag_coupling_present = false,
        }
        backup.active_flow_model = self.active_flow_model;
        backup.input_phase = self.input_phase;
        backup.last_prepared_natural_vent_flow_m3_s = self.last_prepared_natural_vent_flow_m3_s;
        for (save, live) in backup.doorway_mixing.iter_mut().zip(&self.last_mixing) {
            save.open_fraction = live.open_fraction;
            save.volume_flow_m3_s = live.volume_flow_m3_s;
            save.mass_flow_kg_s = live.mass_flow_kg_s;
            save.sensible_conductance_w_k = live.sensible_conductance_w_k;
        }
    }

    #[inline(never)]
    fn capture_floor_resolve_backup(&mut self) {
        let backup = &mut self.resolve_backup;
        backup
            .floor_buoyancy_pre_u
            .copy_from(&self.floor_buoyancy_pre_u);
    }

    #[inline(never)]
    fn capture_interior_resolve_backup(&mut self) {
        let backup = &mut self.resolve_backup;
        for (save, committed) in backup
            .interior_surface_temps
            .iter_mut()
            .zip(&self.interior_surface_temps)
        {
            save.copy_from_slice(committed);
        }
        for (save, committed) in backup
            .interior_surface_prev_temps
            .iter_mut()
            .zip(&self.interior_surface_prev_temps)
        {
            save.copy_from_slice(committed);
        }
    }

    /// Restore the committed state captured before `resolve_internal`: both
    /// phases are rolled back together so a failed resolve leaves the
    /// simulation state at its entry point rather than at the committed
    /// prepare, including the non-port environmental share.
    #[cold]
    #[inline(never)]
    fn restore_resolve_backup(&mut self) {
        let backup = &mut self.resolve_backup;
        self.active_flow_model = backup.active_flow_model;
        self.input_phase = backup.input_phase;
        std::mem::swap(&mut backup.last_u, &mut self.last_u);
        std::mem::swap(&mut backup.last_coupling, &mut self.last_coupling);
        std::mem::swap(
            &mut backup.non_hvac_port_input_w,
            &mut self.non_hvac_port_input_w,
        );
        std::mem::swap(
            &mut backup.non_port_zone_input_w,
            &mut self.non_port_zone_input_w,
        );
        std::mem::swap(
            &mut backup.ideal_capacity_degraded_zones,
            &mut self.ideal_capacity_degraded_zones,
        );
        if !self.config.floor_buoyancy_surfaces.is_empty() {
            self.floor_buoyancy_pre_u
                .copy_from(&backup.floor_buoyancy_pre_u);
        }
        if !self.interior_surface_temps.is_empty() {
            for (committed, save) in self
                .interior_surface_temps
                .iter_mut()
                .zip(&backup.interior_surface_temps)
            {
                committed.copy_from_slice(save);
            }
        }
        if !self.interior_surface_prev_temps.is_empty() {
            for (committed, save) in self
                .interior_surface_prev_temps
                .iter_mut()
                .zip(&backup.interior_surface_prev_temps)
            {
                committed.copy_from_slice(save);
            }
        }
        if backup.last_diag_coupling_present {
            match &mut self.last_diag_coupling {
                Some(diag) => diag.clone_from(&backup.last_diag_coupling),
                None => self.last_diag_coupling = Some(backup.last_diag_coupling.clone()),
            }
        } else {
            self.last_diag_coupling = None;
        }
        self.coupling_buf.clone_from(&self.last_coupling);
        match &self.last_diag_coupling {
            Some(diag) => self.diag_coupling_buf.clone_from(diag),
            None => self.diag_coupling_buf.clear(),
        }
        self.last_prepared_natural_vent_flow_m3_s = backup.last_prepared_natural_vent_flow_m3_s;
        for (live, save) in self.last_mixing.iter_mut().zip(&backup.doorway_mixing) {
            live.open_fraction = save.open_fraction;
            live.volume_flow_m3_s = save.volume_flow_m3_s;
            live.mass_flow_kg_s = save.mass_flow_kg_s;
            live.sensible_conductance_w_k = save.sensible_conductance_w_k;
        }
        if !self.doorway_connections.is_empty() {
            self.invalidate_doorway_operator();
        }
        self.non_port_zone_input_buf.clear();
        self.non_hvac_port_input_buf.fill(0.0);
        self.raw_coupling_buf.clear();
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        self.legacy_coupling_buf.clear();
        self.invalidate_shared_prefix();
        self.invalidate_n_x();
        self.invalidate_woodbury_factorization();
        self.airflow_cache.invalidate();
        self.env_cache_valid = false;
    }

    /// Convenience: calls both phases with the same ports/env.
    /// Used by `DomainSolver::resolve` for non-dwelling callers.
    ///
    /// The two phases are transactional together: if either prepare or
    /// integrate fails, the solver restores the committed state captured at
    /// entry rather than the just-committed prepare, honoring the
    /// `DomainSolver::resolve` contract that a failing step leaves the
    /// simulation state untouched.
    #[inline(always)]
    pub(super) fn resolve_internal(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        out: &mut DomainUpdate,
    ) -> Result<(), HaresError> {
        // A non-dwelling caller drives both phases with the same ports. The
        // predictive interlock bit stays false because this path has no
        // dwelling pipeline to set it; the solver's actual-port failsafe and
        // its legacy port-derived dehumidifier scope still apply.
        let control = AirflowControl::default();
        self.capture_resolve_backup();
        let result = self
            .prepare_inputs_inner(ports, env, control)
            .and_then(|()| self.integrate_inner(ports, env, out, control));
        if result.is_err() {
            self.restore_resolve_backup();
        }
        result
    }

    // ── Design-day autosizing ───────────────────────────────────────────────────

    /// Run a design-day simulation for heating equipment sizing.
    ///
    /// Simulates `WARMUP_DAYS` warmup days + 1 recording day at the heating
    /// design outdoor condition. Outdoor temperature is constant at
    /// `design_outdoor_c` (heating design days have minimal diurnal variation;
    /// constant is worst-case for sizing). Zero solar, zero internal gains,
    /// zero infiltration. Exterior longwave uses the runtime forcing with the
    /// missing-sky fallback `T_sky = T_air` because a synthetic design day has
    /// no sky-temperature input.
    ///
    /// At each timestep the ideal HVAC input that drives zone temperature to
    /// `target_c` in one step is computed through the active coupling operator
    /// (the full-column Woodbury tail when couplings are present, the
    /// uncoupled tail otherwise), applied to the input vector, and the solver
    /// is stepped with that same operator. The peak HVAC input across the
    /// recording day timesteps is the sizing capacity.
    ///
    /// Uses the solver's native timestep `dt_s`. Does NOT modify the solver's
    /// persistent state (`x`, `last_u`, couplings).
    ///
    /// Returns the required heating capacity in watts (positive), or 0.0 if
    /// the zone is unknown. The legacy scalar path returns 0.0 when its solve
    /// fails; the simultaneous path propagates solver errors.
    ///
    /// Reference: EnergyPlus `SizingManager.cc:285-390` (ZoneSizingCalc
    /// design-day methodology using ideal loads).
    pub fn autosize_design_day_heating(
        &self,
        zone: ZoneId,
        target_c: f64,
        design_outdoor_c: f64,
    ) -> Result<f64, ThermalSolverError> {
        if !self.wiring.zone_sensible_input_indices.contains_key(&zone)
            || !self.wiring.zone_output_indices.contains_key(&zone)
        {
            return Ok(0.0);
        }
        let targets = [(zone, target_c)];
        let gains = [0.0];
        let results = self.run_design_day(
            &targets,
            design_outdoor_c,
            DesignDayProfile {
                daily_range_c: 0.0,
                solar_data: None,
            },
            &gains,
            SiteLocation::default(),
        )?;
        Ok(results[0].1)
    }

    /// Run a simultaneous multi-zone design-day simulation for heating
    /// equipment sizing.
    ///
    /// Every requested zone is held at its own target through the coupled
    /// `K x K` ideal-capacity solve while all other zones float. Returns one
    /// `(zone, capacity_w)` peak per requested zone in request order.
    ///
    /// # Errors
    ///
    /// Fails closed on a duplicate zone target, a non-finite target or design
    /// temperature, an unregistered zone, or a coupled solve failure. An
    /// empty target list returns an empty result.
    pub fn autosize_design_day_heating_multizone(
        &self,
        zone_targets: &[(ZoneId, f64)],
        design_outdoor_c: f64,
    ) -> Result<Vec<(ZoneId, f64)>, ThermalSolverError> {
        let gains = vec![0.0; zone_targets.len()];
        self.run_design_day(
            zone_targets,
            design_outdoor_c,
            DesignDayProfile {
                daily_range_c: 0.0,
                solar_data: None,
            },
            &gains,
            SiteLocation::default(),
        )
    }

    /// Run a design-day simulation for cooling equipment sizing.
    ///
    /// Simulates `WARMUP_DAYS` warmup days + 1 recording day on July 21 with
    /// ASHRAE cooling design-day diurnal dry-bulb profile and clear-sky solar.
    ///
    /// Outdoor temperature follows the ASHRAE 2017 HoF Ch.14 Table 1 profile
    /// with a diurnal range of `COOLING_DESIGN_DAY_RANGE_C`. Clear-sky
    /// solar irradiance is computed at hourly intervals using the ASHRAE
    /// clear-sky model and Perez (1990) anisotropic tilted irradiance model
    /// for each window and opaque surface. Exterior longwave uses the runtime
    /// forcing with the missing-sky fallback `T_sky = T_air`.
    ///
    /// Internal gains (`internal_gains_w` sensible) are included per ACCA
    /// Manual J-2016 §7.
    ///
    /// * `site_elevation_m` — site elevation in meters
    ///
    /// Returns the peak HVAC input (positive) across the recording day
    /// timesteps as the sizing capacity, or 0.0 if the zone is unknown. The
    /// legacy scalar path returns 0.0 when its solve fails; the simultaneous
    /// path propagates solver errors.
    pub fn autosize_design_day_cooling(
        &self,
        zone: ZoneId,
        target_c: f64,
        design_outdoor_c: f64,
        site: SiteLocation,
        internal_gains_w: f64,
    ) -> Result<f64, ThermalSolverError> {
        if !self.wiring.zone_sensible_input_indices.contains_key(&zone)
            || !self.wiring.zone_output_indices.contains_key(&zone)
        {
            return Ok(0.0);
        }
        let SiteLocation {
            latitude_deg: site_lat_deg,
            longitude_deg: site_lon_deg,
            elevation_m: site_elevation_m,
        } = site;
        let solar = precompute_hourly_solar_july21(site_lat_deg, site_lon_deg);
        let targets = [(zone, target_c)];
        let gains = [internal_gains_w];
        let results = self.run_design_day(
            &targets,
            design_outdoor_c,
            DesignDayProfile {
                daily_range_c: COOLING_DESIGN_DAY_RANGE_C,
                solar_data: Some(&solar),
            },
            &gains,
            SiteLocation {
                latitude_deg: site_lat_deg,
                longitude_deg: site_lon_deg,
                elevation_m: site_elevation_m,
            },
        )?;
        Ok(results[0].1)
    }

    /// Run a simultaneous multi-zone design-day simulation for cooling
    /// equipment sizing.
    ///
    /// Every requested zone is held at its own target through the coupled
    /// `K x K` ideal-capacity solve while all other zones float.
    /// `internal_gains_by_zone` supplies the sensible internal gain in watts for
    /// every requested zone; an absent, duplicate, or unknown entry fails
    /// closed.
    ///
    /// # Errors
    ///
    /// Fails closed on a duplicate zone target, a non-finite target or design
    /// temperature, an unregistered zone, incomplete or duplicate per-zone
    /// internal gains, a negative or implausible gain, or a coupled solve
    /// failure. An empty target list returns an empty result.
    pub fn autosize_design_day_cooling_multizone(
        &self,
        zone_targets: &[(ZoneId, f64)],
        design_outdoor_c: f64,
        site: SiteLocation,
        internal_gains_by_zone: &[(ZoneId, f64)],
    ) -> Result<Vec<(ZoneId, f64)>, ThermalSolverError> {
        let mut gains = Vec::with_capacity(zone_targets.len());
        for (zone, _) in zone_targets {
            let matches: Vec<f64> = internal_gains_by_zone
                .iter()
                .filter(|(candidate, _)| candidate == zone)
                .map(|(_, gain)| *gain)
                .collect();
            match matches.as_slice() {
                [gain] => gains.push(*gain),
                [] => {
                    return Err(ThermalSolverError::Configuration(format!(
                        "multi-zone cooling autosizing: no internal_gains_w supplied for zone {}",
                        zone.0
                    )));
                }
                _ => {
                    return Err(ThermalSolverError::Configuration(format!(
                        "multi-zone cooling autosizing: duplicate internal_gains_w entries for zone {}",
                        zone.0
                    )));
                }
            }
        }
        if let Some((zone, _)) = internal_gains_by_zone
            .iter()
            .find(|(zone, _)| !zone_targets.iter().any(|(target, _)| target == zone))
        {
            return Err(ThermalSolverError::Configuration(format!(
                "multi-zone cooling autosizing: internal_gains_w names zone {}, which is not a sizing target",
                zone.0
            )));
        }
        let SiteLocation {
            latitude_deg: site_lat_deg,
            longitude_deg: site_lon_deg,
            elevation_m: site_elevation_m,
        } = site;
        let solar = precompute_hourly_solar_july21(site_lat_deg, site_lon_deg);
        self.run_design_day(
            zone_targets,
            design_outdoor_c,
            DesignDayProfile {
                daily_range_c: COOLING_DESIGN_DAY_RANGE_C,
                solar_data: Some(&solar),
            },
            &gains,
            SiteLocation {
                latitude_deg: site_lat_deg,
                longitude_deg: site_lon_deg,
                elevation_m: site_elevation_m,
            },
        )
    }

    /// Shared design-day simulation loop.
    ///
    /// Parameters:
    /// - `zone_targets`: `(zone, target_c)` pairs to hold simultaneously via
    ///   the coupled `K x K` ideal-capacity solve; other zones float.
    /// - `profile`: the design-day outdoor profile: the diurnal range for the
    ///   dry-bulb profile (0 for constant, heating; ~12 C for cooling) and
    ///   pre-computed hourly solar data, or `None` for zero solar (heating
    ///   design day)
    /// - `internal_gains_by_zone`: sensible internal gains [W] parallel to
    ///   `zone_targets`, added to each zone's HVAC load for cooling design
    ///   days (solar is `Some`). Zero for heating design days (conservative
    ///   per Manual J).
    /// - `site`: site coordinates; only the elevation is read here.
    ///
    /// Returns one `(zone, peak_load_w)` per target in target order.
    fn run_design_day(
        &self,
        zone_targets: &[(ZoneId, f64)],
        design_outdoor_c: f64,
        profile: DesignDayProfile<'_>,
        internal_gains_by_zone: &[f64],
        site: SiteLocation,
    ) -> Result<Vec<(ZoneId, f64)>, ThermalSolverError> {
        if zone_targets.is_empty() {
            return Ok(Vec::new());
        }
        if internal_gains_by_zone.len() != zone_targets.len() {
            return Err(ThermalSolverError::Configuration(format!(
                "design-day autosizing: {} targets require {} per-zone gains, got {}",
                zone_targets.len(),
                zone_targets.len(),
                internal_gains_by_zone.len()
            )));
        }
        if !design_outdoor_c.is_finite() {
            return Err(ThermalSolverError::Configuration(format!(
                "design-day autosizing: design_outdoor_c ({design_outdoor_c}) must be finite"
            )));
        }
        let DesignDayProfile {
            daily_range_c,
            solar_data,
        } = profile;
        let SiteLocation {
            latitude_deg: _,
            longitude_deg: _,
            elevation_m: site_elevation_m,
        } = site;
        let target_count = zone_targets.len();
        let mut input_indices = Vec::with_capacity(target_count);
        let mut output_indices = Vec::with_capacity(target_count);
        for (position, &(zone, target_c)) in zone_targets.iter().enumerate() {
            if !target_c.is_finite() {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: target_c ({target_c}) for zone {} must be finite",
                    zone.0
                )));
            }
            if zone_targets[..position]
                .iter()
                .any(|(earlier, _)| *earlier == zone)
            {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: duplicate target for zone {}",
                    zone.0
                )));
            }
            let Some(&input_idx) = self.wiring.zone_sensible_input_indices.get(&zone) else {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: zone {} has no sensible input column",
                    zone.0
                )));
            };
            let Some(&output_idx) = self.wiring.zone_output_indices.get(&zone) else {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: zone {} has no output row",
                    zone.0
                )));
            };
            input_indices.push(input_idx);
            output_indices.push(output_idx);
        }
        // A configured doorway activates the coupled multi-zone path, so
        // only a solver with neither the multi-zone flag nor doorways keeps
        // the legacy scalar design-day loop.
        let scalar_legacy = target_count == 1 && !self.is_multi_zone();
        if !scalar_legacy {
            for (&(zone, _), &gain) in zone_targets.iter().zip(internal_gains_by_zone) {
                if !gain.is_finite() {
                    return Err(ThermalSolverError::Configuration(format!(
                        "design-day autosizing: internal_gains_w ({gain}) for zone {} must be finite",
                        zone.0
                    )));
                }
            }
        }
        let input_idx = input_indices[0];
        let output_idx = output_indices[0];
        let zone = zone_targets[0].0;
        let target_c = zone_targets[0].1;
        let internal_gains_w = internal_gains_by_zone[0];

        let dt_s = self.dt_s;
        let timesteps_per_hour = (3600.0 / dt_s).round().max(1.0) as usize;
        let timesteps_per_day = 24 * timesteps_per_hour;
        let total_timesteps = (WARMUP_DAYS + 1) * timesteps_per_day;

        let n_inputs = self.model.input_dim();
        let n_states = self.model.state_dim();
        let mut u = DVector::zeros(n_inputs);
        let mut x_next = DVector::zeros(n_states);
        let mut background_zone_w = vec![0.0_f64; target_count];
        let mut hvac_inputs = vec![0.0_f64; target_count];
        let mut raw_state = DVector::zeros(n_states);
        let requests: Vec<super::IdealCapacityRequest> = zone_targets
            .iter()
            .map(|&(zone, target_c)| super::IdealCapacityRequest::fixed(zone, target_c))
            .collect();
        let mut capacities = Vec::with_capacity(target_count);
        // The design day must size against the runtime's base coupled
        // operator, including the upward floor buoyancy projection and its
        // ideal-capacity fold; otherwise an autosized slab home is sized
        // without the floor-to-air transfer the runtime delivers. `work` is a
        // scratch copy of the solver so that projection runs against this
        // loop's local state without mutating the live solver. The design day
        // has zero infiltration and no ventilation variant, so the projection
        // uses the base model with any exterior-LWR column couplings.
        let mut work = self.prepare_design_day_work_clone();
        // Derive one deterministic window order for the whole sizing run so
        // floating-point accumulation does not depend on HashMap iteration.
        let mut window_ids: Vec<u32> = self.config.window_properties.keys().copied().collect();
        window_ids.sort_unstable();

        // Precompute the 24 hourly solar input deltas and iterative-surface
        // irradiance once before stepping: solar position and irradiance on
        // the design day depend only on the hour index (0..23), not on the
        // timestep within the hour or thermal state.
        let (hourly_solar_deltas, hourly_iterative_solar) = solar_data
            .map(|solar| {
                let mut solar_u = DVector::zeros(n_inputs);
                let mut per_hour = Vec::with_capacity(24);
                let mut per_hour_iterative = Vec::with_capacity(24);
                for hour_idx in 0..24 {
                    let mut deltas = Vec::new();
                    let mut iterative_irradiance = Vec::new();
                    if let Some(sol) = solar.get(hour_idx).and_then(|o| o.as_ref()) {
                        let ghi = sol.0;
                        let dni = sol.1;
                        let dhi = sol.2;
                        let zenith_deg = sol.3;
                        let azimuth_deg = sol.4;
                        if zenith_deg < 90.0 {
                            let doy: u32 = 202; // July 21 (non-leap year)
                            solar_u.fill(0.0);
                            // Window solar: the glass absorbs its inward share;
                            // transmitted beam and diffuse pools follow the same
                            // prepared interior distribution as the runtime, so a
                            // sunlit slab receives the source the buoyancy
                            // projection reconstructs.
                            work.solar_beam_stamp = work.solar_beam_stamp.wrapping_add(1);
                            for surface_id in window_ids.iter().copied() {
                                let win_props = &self.config.window_properties[&surface_id];
                                let Some(&solar_idx) =
                                    self.wiring.solar_input_indices.get(&surface_id)
                                else {
                                    continue;
                                };
                                if solar_idx >= n_inputs {
                                    continue;
                                }
                                let irr = perez_tilted_irradiance_with_overhang(
                                    surface_id,
                                    hares_physics::solar::SkyIrradiance { ghi, dni, dhi },
                                    hares_physics::solar::SunPosition {
                                        zenith_deg,
                                        azimuth_deg,
                                        day_of_year: doy,
                                    },
                                    hares_physics::solar::SurfaceOrientation {
                                        tilt_deg: win_props.tilt_deg,
                                        azimuth_deg: win_props.azimuth_deg,
                                    },
                                    DEFAULT_GROUND_ALBEDO,
                                    site_elevation_m,
                                    win_props.overhang,
                                );
                                let transmitted_beam_w =
                                    irr.direct_w_m2 * win_props.transmittance * win_props.area_m2;
                                let transmitted_diffuse_w = (irr.diffuse_w_m2 + irr.reflected_w_m2)
                                    * win_props.transmittance
                                    * win_props.area_m2;
                                let transmitted_total_w =
                                    transmitted_beam_w + transmitted_diffuse_w;
                                let absorbed_zone_w = (win_props.shgc - win_props.transmittance)
                                    .max(0.0)
                                    * (irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2)
                                    * win_props.area_m2;
                                let zone_id = self.config.window_zone_ids.get(&surface_id).copied();
                                let air_input_index = zone_id
                                    .and_then(|zone| {
                                        self.wiring.zone_sensible_input_indices.get(&zone).copied()
                                    })
                                    .unwrap_or(solar_idx);
                                // The inward-absorbed share is zone-air heat, not
                                // a window-node source. This is the same routing
                                // as `apply_solar_inputs` in the runtime path.
                                solar_u[air_input_index] += absorbed_zone_w;
                                let distributed = zone_id.and_then(|window_zone| {
                                    work.distribute_transmitted_solar(
                                        &mut solar_u,
                                        window_zone,
                                        false,
                                        transmitted_beam_w,
                                        transmitted_diffuse_w,
                                        90.0 - zenith_deg,
                                        azimuth_deg,
                                    )
                                });
                                if distributed.is_none() {
                                    solar_u[air_input_index] += transmitted_total_w;
                                }
                            }
                            // Opaque surface solar. Iterative surfaces receive
                            // irradiance through the shared LWR skin balance,
                            // which injects their rad_frac share exactly once.
                            // The linearised rad_frac == 0 branch retains direct
                            // full-strength solar input.
                            for info in &self.config.exterior_surfaces {
                                if !self.is_design_day_opaque_surface(info, n_inputs) {
                                    continue;
                                }
                                let irr = perez_tilted_irradiance(
                                    info.surface_id,
                                    hares_physics::solar::SkyIrradiance { ghi, dni, dhi },
                                    hares_physics::solar::SunPosition {
                                        zenith_deg,
                                        azimuth_deg,
                                        day_of_year: doy,
                                    },
                                    hares_physics::solar::SurfaceOrientation {
                                        tilt_deg: info.tilt_deg,
                                        azimuth_deg: info.azimuth_deg,
                                    },
                                    DEFAULT_GROUND_ALBEDO,
                                    site_elevation_m,
                                );
                                if self.is_design_day_iterative_opaque_surface(info, n_inputs) {
                                    iterative_irradiance.push(SurfaceIrradiance {
                                        surface_id: info.surface_id,
                                        direct_w_m2: irr.direct_w_m2,
                                        diffuse_w_m2: irr.diffuse_w_m2,
                                        reflected_w_m2: irr.reflected_w_m2,
                                        angle_of_incidence_rad: irr.angle_of_incidence_rad,
                                    });
                                } else {
                                    let poa_w_m2 =
                                        irr.direct_w_m2 + irr.diffuse_w_m2 + irr.reflected_w_m2;
                                    solar_u[info.input_index] +=
                                        info.absorptance * info.area_m2 * poa_w_m2;
                                }
                            }
                            for col in 0..n_inputs {
                                let delta = solar_u[col];
                                if delta != 0.0 {
                                    deltas.push((col, delta));
                                }
                            }
                        }
                    }
                    per_hour.push(deltas);
                    per_hour_iterative.push(iterative_irradiance);
                }
                (per_hour, per_hour_iterative)
            })
            .unzip();

        let mut peak_load: f64 = 0.0;
        let mut peak_loads = vec![0.0_f64; target_count];
        #[cfg(feature = "observe")]
        let mut peak_timestep: usize = 0;

        #[cfg(feature = "observe")]
        let zone_state_idx = self
            .wiring
            .zone_state_indices
            .get(&zone_targets[0].0)
            .copied();
        #[cfg(feature = "observe")]
        let (mut observe_loads, mut observe_temps) = (
            Vec::with_capacity(timesteps_per_day),
            Vec::with_capacity(timesteps_per_day),
        );

        let has_floor_buoyancy = !work.config.floor_buoyancy_surfaces.is_empty();
        for t in 0..total_timesteps {
            let timestep_in_day = t % timesteps_per_day;
            // Hour of day at the midpoint of the timestep
            let hour_of_day = (timestep_in_day as f64 + 0.5) * dt_s / 3600.0;
            let t_out = ashrae_design_day_dry_bulb(design_outdoor_c, daily_range_c, hour_of_day);

            // Build simplified input vector
            u.fill(0.0);

            // Outdoor temperature inputs
            for &col in &self.wiring.outdoor_temp_input_indices {
                if col < n_inputs {
                    u[col] = t_out;
                }
            }

            // Ground temperature: approximate as design_outdoor_c for
            // conservative sizing (cold ground for heating, warm for cooling).
            for &col in &self.wiring.ground_temp_input_indices {
                if col < n_inputs {
                    u[col] = design_outdoor_c;
                }
            }

            // Solar gains (cooling design day only), replayed from the 24-hour table.
            if let Some(ref per_hour) = hourly_solar_deltas {
                let hour_idx = (hour_of_day as usize).min(23);
                for &(col, delta) in &per_hour[hour_idx] {
                    u[col] += delta;
                }
            }

            // Apply the same exterior longwave forcing and full-column
            // coupling the runtime step uses. The synthetic design day has no
            // sky-temperature input, so it takes the runtime missing-sky
            // fallback T_sky = T_air: the sky term collapses onto the outdoor
            // air temperature while the opaque exterior conductance and
            // forcing remain active. Design days also have zero infiltration
            // and no ventilation variant, so only exterior LWR contributes to
            // the coupling list.
            let solar_irradiance = hourly_iterative_solar.as_ref().map_or(&[][..], |hours| {
                let hour_idx = (hour_of_day as usize).min(23);
                hours[hour_idx].as_slice()
            });
            #[cfg(any(debug_assertions, feature = "observe_detailed"))]
            work.ext_surface_diag_buf.clear();
            work.apply_exterior_longwave_forcing(&mut u, t_out, t_out, solar_irradiance)
                .map_err(|err| {
                    ThermalSolverError::Configuration(format!(
                        "design-day exterior longwave forcing failed at timestep {t}: {err}"
                    ))
                })?;
            work.build_coupling().map_err(|err| {
                ThermalSolverError::Configuration(format!(
                    "design-day coupling build failed at timestep {t}: {err}"
                ))
            })?;
            let coupled = !work.coupling_buf.is_empty();

            if scalar_legacy {
                // The untouched single-zone scalar loop.
                let zone_non_hvac_w = u[input_idx];
                if has_floor_buoyancy {
                    work.ideal_background_buf.copy_from(&u);
                }
                let total_result = if coupled {
                    work.model
                        .fill_shared_prefix(&work.x, &u, &mut work.solve_scratch);
                    work.model.solve_column_coupled_tail(
                        &u,
                        ScalarSolveTarget {
                            y_target: target_c,
                            output_index: output_idx,
                            input_index: input_idx,
                        },
                        &mut work.solve_scratch,
                        &mut work.woodbury_scratch,
                    )
                } else {
                    work.model.solve_for_output_input(
                        &work.x,
                        &u,
                        target_c,
                        output_idx,
                        input_idx,
                        &mut work.solve_scratch,
                    )
                };
                let total = match total_result {
                    Ok(val) if val.is_finite() => Some(val),
                    _other => {
                        tracing::debug!(
                            timestep = t,
                            coupled,
                            "design-day ideal-input solve returned non-finite or \
                             errored; using 0.0 for this timestep"
                        );
                        None
                    }
                };
                work.n_x_valid = true;
                work.n_x_model = ActiveModelToken(None);
                let (hvac_input, buoyancy_fluxes_ready) = match total {
                    Some(total) => {
                        if !has_floor_buoyancy {
                            (total - zone_non_hvac_w, true)
                        } else {
                            let (required, fluxes_ready) =
                                work.floor_buoyancy_capacity_share(zone, total, coupled);
                            (required - zone_non_hvac_w, fluxes_ready)
                        }
                    }
                    None => (0.0, false),
                };
                hvac_inputs[0] = hvac_input;
                u[input_idx] += hvac_input;
                if has_floor_buoyancy {
                    if buoyancy_fluxes_ready {
                        work.apply_floor_buoyancy_flux_buf(&mut u);
                    } else {
                        work.apply_floor_buoyancy_forcing(&mut u).map_err(|err| {
                            ThermalSolverError::Configuration(format!(
                                "design-day floor buoyancy projection failed at timestep {t}: {err}"
                            ))
                        })?;
                    }
                    if work.ground_system.has_cross_surface_sources() {
                        work.refresh_kiva_ground_temperatures(&mut u)
                            .map_err(|err| {
                                ThermalSolverError::Configuration(format!(
                                    "design-day Kiva ground refresh failed at timestep {t}: {err}"
                                ))
                            })?;
                    }
                }

                if coupled {
                    work.model
                        .step_with_column_coupling_from_nx_into(
                            work.solve_scratch.n_x(),
                            &u,
                            &mut x_next,
                            &mut work.woodbury_scratch,
                        )
                        .map_err(|err| {
                            ThermalSolverError::Configuration(format!(
                                "design-day coupled step failed at timestep {t}: {err}"
                            ))
                        })?;
                } else {
                    work.model
                        .step_from_nx_into(work.solve_scratch.n_x(), &u, &mut x_next);
                }
                std::mem::swap(&mut work.x, &mut x_next);
                work.invalidate_n_x();
            } else {
                // Simultaneous multi-zone design day: hold every requested
                // zone at its target through the coupled K x K ideal solve
                // while unrequested zones float.
                work.refresh_doorway_mixing_for_design_day()
                    .map_err(|err| {
                        ThermalSolverError::Configuration(format!(
                            "design-day doorway mixing failed at timestep {t}: {err}"
                        ))
                    })?;
                for pos in 0..target_count {
                    background_zone_w[pos] = u[input_indices[pos]];
                }
                work.invalidate_shared_prefix();
                work.input_phase = ThermalInputPhase::Unprepared;
                work.late_non_hvac_port_input_delta.fill(0.0);
                work.non_port_zone_input_w.clear();
                work.non_hvac_port_input_w.fill(0.0);
                work.last_u.copy_from(&u);
                if has_floor_buoyancy {
                    work.floor_buoyancy_pre_u.copy_from(&u);
                }
                work.solve_ideal_capacities_for_targets(&requests, &mut capacities)
                    .map_err(|err| {
                        ThermalSolverError::Configuration(format!(
                            "design-day multi-zone ideal solve failed at timestep {t}: {err}"
                        ))
                    })?;
                for pos in 0..target_count {
                    let (zone_id, _) = zone_targets[pos];
                    let capacity = capacities
                        .iter()
                        .find(|(zone, _)| *zone == zone_id)
                        .map(|(_, capacity)| *capacity)
                        .ok_or_else(|| {
                            ThermalSolverError::Configuration(format!(
                                "design-day multi-zone ideal solve omitted zone {}",
                                zone_id.0
                            ))
                        })?;
                    if !capacity.is_finite() {
                        return Err(ThermalSolverError::Configuration(format!(
                            "design-day multi-zone ideal solve returned non-finite capacity {capacity} for zone {}",
                            zone_id.0
                        )));
                    }
                    hvac_inputs[pos] = capacity - background_zone_w[pos];
                    u[input_indices[pos]] = capacity;
                }
                if has_floor_buoyancy {
                    work.apply_floor_buoyancy_flux_buf(&mut u);
                    if work.ground_system.has_cross_surface_sources() {
                        work.refresh_kiva_ground_temperatures(&mut u)
                            .map_err(|err| {
                                ThermalSolverError::Configuration(format!(
                                    "design-day Kiva ground refresh failed at timestep {t}: {err}"
                                ))
                            })?;
                    }
                }
                work.invalidate_shared_prefix();
                work.model
                    .fill_shared_prefix(&work.x, &u, &mut work.solve_scratch);
                work.n_x_valid = true;
                work.n_x_model = ActiveModelToken(None);
                raw_state.copy_from(work.solve_scratch.rhs());
                work.combined_step_from_raw_into(&raw_state, &mut x_next)
                    .map_err(|err| {
                        ThermalSolverError::Configuration(format!(
                            "design-day multi-zone coupled step failed at timestep {t}: {err}"
                        ))
                    })?;
                std::mem::swap(&mut work.x, &mut x_next);
                work.invalidate_n_x();
            }

            // ── Record on the recording day ────────────────────────────
            if t >= WARMUP_DAYS * timesteps_per_day {
                if scalar_legacy {
                    // ACCA Manual J-2016 section 7: cooling design loads must include
                    // internal gains from occupancy, lighting, and appliances.
                    // Internal gains are added to the required HVAC input:
                    // they increase the cooling requirement because the HVAC
                    // must remove additional heat generated inside the zone.
                    let hvac_input = hvac_inputs[0];
                    let load = hvac_input.abs() + internal_gains_w;
                    if load > peak_load {
                        peak_load = load;
                        #[cfg(feature = "observe")]
                        {
                            peak_timestep = timestep_in_day;
                        }
                    }
                    #[cfg(feature = "observe")]
                    {
                        observe_loads.push(hvac_input);
                        let zone_db = if let Some(si) = zone_state_idx {
                            observe_temps.push(work.x[si]);
                            work.x[si]
                        } else {
                            f64::NAN
                        };
                        tracing::debug!(
                            sizing.timestep = timestep_in_day,
                            sizing.zone_db_c = zone_db,
                            sizing.hvac_input_w = hvac_input,
                            "design-day per-timestep telemetry"
                        );
                    }
                } else {
                    for pos in 0..target_count {
                        // Opposite-mode demand is not capacity for this design
                        // day. Cooling gains offset a positive (heating) base
                        // load before the directional peak is taken.
                        let signed_load = if solar_data.is_some() {
                            internal_gains_by_zone[pos] - hvac_inputs[pos]
                        } else {
                            hvac_inputs[pos]
                        };
                        let load = signed_load.max(0.0);
                        if load > peak_loads[pos] {
                            peak_loads[pos] = load;
                        }
                        #[cfg(feature = "observe")]
                        tracing::debug!(
                            sizing.timestep = timestep_in_day,
                            sizing.zone_id = zone_targets[pos].0.0,
                            sizing.hvac_input_w = hvac_inputs[pos],
                            "design-day multi-zone per-timestep telemetry"
                        );
                    }
                }
            }
        }

        // ── Invariant: peak load must be non-negative and finite; the gains
        //    input must be in range. Unconditional in every build profile:
        //    the peak is a solver product and the gains are caller input. ──
        if scalar_legacy {
            if !peak_load.is_finite() || peak_load < 0.0 {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: peak_load ({peak_load}) must be non-negative and finite"
                )));
            }
            if internal_gains_w < 0.0 {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: internal_gains_w ({internal_gains_w}) must be non-negative"
                )));
            }
            if internal_gains_w >= 5_000.0 {
                return Err(ThermalSolverError::Configuration(format!(
                    "design-day autosizing: internal_gains_w ({internal_gains_w}) implausibly large \
                     for a single-family residence (>= 5 kW)"
                )));
            }
        } else {
            for pos in 0..target_count {
                let zone_id = zone_targets[pos].0;
                let peak = peak_loads[pos];
                if !peak.is_finite() || peak < 0.0 {
                    return Err(ThermalSolverError::Configuration(format!(
                        "design-day autosizing: peak_load ({peak}) for zone {} must be non-negative and finite",
                        zone_id.0
                    )));
                }
                let gain = internal_gains_by_zone[pos];
                if gain < 0.0 {
                    return Err(ThermalSolverError::Configuration(format!(
                        "design-day autosizing: internal_gains_w ({gain}) for zone {} must be non-negative",
                        zone_id.0
                    )));
                }
                if gain >= 5_000.0 {
                    return Err(ThermalSolverError::Configuration(format!(
                        "design-day autosizing: internal_gains_w ({gain}) for zone {} is implausibly large for a single-family residence (>= 5 kW)",
                        zone_id.0
                    )));
                }
            }
        }

        // ── Telemetry ──────────────────────────────────────────────────────
        #[cfg(feature = "observe")]
        {
            if scalar_legacy {
                let mean_load = if observe_loads.is_empty() {
                    f64::NAN
                } else {
                    observe_loads.iter().sum::<f64>() / observe_loads.len() as f64
                };
                let mean_temp = if observe_temps.is_empty() {
                    f64::NAN
                } else {
                    observe_temps.iter().sum::<f64>() / observe_temps.len() as f64
                };
                tracing::info!(
                    sizing.peak_load_w = peak_load,
                    sizing.peak_timestep = peak_timestep,
                    sizing.num_warmup_days = WARMUP_DAYS,
                    sizing.mean_load_w = mean_load,
                    sizing.mean_zone_db_c = mean_temp,
                    sizing.daily_range_c = daily_range_c,
                    sizing.timesteps_per_day = timesteps_per_day,
                    sizing.internal_gains_w = internal_gains_w,
                    "design-day autosizing complete"
                );
            } else {
                for pos in 0..target_count {
                    tracing::info!(
                        sizing.zone_id = zone_targets[pos].0.0,
                        sizing.peak_load_w = peak_loads[pos],
                        sizing.num_warmup_days = WARMUP_DAYS,
                        sizing.daily_range_c = daily_range_c,
                        sizing.timesteps_per_day = timesteps_per_day,
                        sizing.internal_gains_w = internal_gains_by_zone[pos],
                        "design-day multi-zone autosizing complete"
                    );
                }
            }
        }

        if scalar_legacy {
            Ok(vec![(zone, peak_load)])
        } else {
            Ok(zone_targets
                .iter()
                .zip(peak_loads)
                .map(|(&(zone, _), peak)| (zone, peak))
                .collect())
        }
    }
}

// ── Helper functions ────────────────────────────────────────────────────────

/// ASHRAE 2017 HoF Ch.14 daily dry-bulb temperature range for a clear-sky
/// cooling design day [°C]. The range is the difference between maximum
/// and minimum dry-bulb temperature over a 24-hour period.
///
/// ASHRAE 2017 HoF Ch.14 §4 Table 1: "Profile for Daily Dry-Bulb Temperature"
/// uses a mean coincident dry-bulb range of 11.7 °C (21 °F) for cooling
/// design days.
const COOLING_DESIGN_DAY_RANGE_C: f64 = 11.7;

/// Fixed iteration cap for the floor buoyancy scalar projection. Newton on a
/// strictly monotone scalar function with a bisection fallback converges in a
/// handful of iterations; the cap bounds the work on a pathological bracket.
const FLOOR_BUOYANCY_MAX_ITERATIONS: u32 = 32;

/// Convergence tolerance on the surface-air difference [K] for the floor
/// buoyancy projection.
const FLOOR_BUOYANCY_TOLERANCE_K: f64 = 1e-12;

/// Fixed iteration cap for the ideal-capacity buoyancy fixed point. The
/// projection's zone-input sensitivity is far below one, so the iteration
/// contracts in a few steps; the cap bounds a pathological surface.
const FLOOR_BUOYANCY_CAPACITY_MAX_ITERATIONS: usize = 16;

/// Convergence tolerance [W] on the pre-transfer zone input for the
/// ideal-capacity buoyancy fixed point.
const FLOOR_BUOYANCY_CAPACITY_TOLERANCE_W: f64 = 1e-9;

/// Solve the strictly monotone backward-Euler floor buoyancy balance
/// `x + ra * delta_h(x) * x = x0` for `x` in `[0, x0]`, where
/// `delta_h(x) = max(0, c_up * x^(1/3) - h_static)` and `ra = R_eff * area`.
///
/// Returns `(y, x)` with `y = x^(1/3)` so callers evaluate `delta_h(y)`
/// without a second `libm::cbrt`. Substituting `y = x^(1/3)` turns the balance
/// above the activation threshold `y_thresh = h_static / c_up` into a strictly
/// increasing, strictly convex quartic polynomial in `y`, requiring a single
/// `libm::cbrt(x0)` call per solve instead of one per Newton iteration.
fn solve_floor_buoyancy(
    x0: f64,
    ra: f64,
    c_up: f64,
    h_static: f64,
) -> Result<(f64, f64), ScalarSolveError> {
    if !x0.is_finite()
        || !ra.is_finite()
        || !c_up.is_finite()
        || !h_static.is_finite()
        || x0 < 0.0
        || ra < 0.0
        || c_up < 0.0
        || h_static < 0.0
    {
        return Err(ScalarSolveError::InvalidBracket);
    }
    if x0 == 0.0 {
        return Ok((0.0, 0.0));
    }
    let y_hi_raw = libm::cbrt(x0);
    if ra == 0.0 || c_up == 0.0 {
        return Ok((y_hi_raw, x0));
    }
    let y_lo = h_static / c_up;
    if y_hi_raw <= y_lo || c_up * y_hi_raw <= h_static {
        return Ok((y_hi_raw, x0));
    }

    let eval = |y: f64| {
        let delta_h = (c_up * y - h_static).max(0.0);
        let y2 = y * y;
        let y3 = y2 * y;
        let residual = y3 + ra * delta_h * y3 - x0;
        let derivative = y2 * (3.0 + ra * (c_up * y + 3.0 * delta_h));
        ScalarSample {
            residual,
            derivative,
        }
    };

    if eval(y_lo).residual >= 0.0 {
        return Ok((y_lo, x0));
    }
    let mut y_hi = y_hi_raw;
    let mut f_hi = eval(y_hi);
    let mut bumps = 0_u32;
    while f_hi.residual < 0.0 && y_hi.is_finite() && bumps < 16 {
        y_hi = y_hi.next_up();
        f_hi = eval(y_hi);
        bumps += 1;
    }
    if f_hi.residual == 0.0 {
        return Ok((y_hi, (y_hi * y_hi * y_hi).min(x0)));
    }
    // Convexity on [y_lo, y_hi] guarantees one Newton step from y_hi lands
    // strictly inside (y_star, y_hi) when it stays above y_lo.
    let initial = y_hi - f_hi.residual / f_hi.derivative;
    let y_tol = (FLOOR_BUOYANCY_TOLERANCE_K / (3.0 * y_hi * y_hi).max(1.0)).max(1e-15);
    let y = safeguarded_newton(
        y_lo,
        y_hi,
        initial,
        y_tol,
        FLOOR_BUOYANCY_MAX_ITERATIONS,
        eval,
    )?;
    Ok((y, (y * y * y).min(x0)))
}

/// Number of warmup days to run before recording the design-day peak load.
///
/// EnergyPlus uses 1 to 3 warmup days (SizingManager.cc:122-126). Two warmup
/// days are sufficient for the building thermal mass to reach a steady
/// periodic state for typical residential constructions with time constants
/// of 12 to 72 hours.
const WARMUP_DAYS: usize = 2;

/// Solar irradiance data at a single hour: (ghi, dni, dhi, zenith_deg, azimuth_deg)
/// all in [W/m²] for irradiance and [°] for angles.
type HourlySolar = (f64, f64, f64, f64, f64);

/// ASHRAE 2017 HoF Ch.14 design-day dry-bulb temperature [°C].
///
/// Returns the outdoor dry-bulb temperature at the given fractional hour of
/// day (0.0–23.999...) using a sinusoidal approximation to the ASHRAE
/// design-day profile:
///
/// ```text
///   T(h) = T_design − DR × f(h)
///   f(h) = 0.5 − 0.5 × sin(2π × (h − 9) / 24)
/// ```
///
/// The profile peaks at h = 15 (3 PM local, the hottest part of the day)
/// and troughs at h = 3 (3 AM local). This matches the observed 2–3 hour
/// lag between peak solar irradiance (noon) and peak air temperature
/// (ASHRAE HoF 2021 Ch.14 §4 Table 14.6).
///
/// When `daily_range_c` ≤ 0, returns `design_db_c` constant (used for
/// heating design days where sustained cold is the worst case).
fn ashrae_design_day_dry_bulb(design_db_c: f64, daily_range_c: f64, hour_of_day: f64) -> f64 {
    if daily_range_c <= 0.0 {
        return design_db_c;
    }
    // f(h) = 0.5 - 0.5 × sin(2π × (h − 9) / 24)
    let fraction = 0.5 - 0.5 * libm::sin(std::f64::consts::TAU * (hour_of_day - 9.0) / 24.0);
    design_db_c - daily_range_c * fraction
}

/// Pre-compute hourly solar position and clear-sky irradiance for July 21.
///
/// Returns 24 entries, one per hour (0..23), each `None` when the sun is
/// below the horizon or `Some((ghi, dni, dhi, zenith_deg, azimuth_deg))`
/// when the sun is above the horizon.
///
/// ASHRAE 2017 HoF Ch.14 clear-sky model for direct normal and diffuse
/// horizontal irradiance. Perez (1990) anisotropic model for tilted
/// irradiance is applied downstream by the caller.
fn precompute_hourly_solar_july21(
    site_lat_deg: f64,
    site_lon_deg: f64,
) -> Vec<Option<HourlySolar>> {
    use chrono::{Datelike, FixedOffset, TimeZone};
    let mut data = Vec::with_capacity(24);
    // July 21 = day 202 (non-leap year, 2025)
    if let Some(base) =
        FixedOffset::east_opt(0).and_then(|tz| tz.with_ymd_and_hms(2025, 7, 21, 0, 0, 0).single())
    {
        for h in 0..24 {
            let dt = base + chrono::Duration::hours(h);
            let pos = solar_position(site_lat_deg, site_lon_deg, dt, dt.ordinal());
            let zenith_deg = (90.0 - pos.altitude_deg).max(0.0);
            if pos.altitude_deg > 0.0 {
                let (dni, dhi, ghi) = clear_sky_irradiance(dt.ordinal(), pos.altitude_deg);
                data.push(Some((ghi, dni, dhi, zenith_deg, pos.azimuth_deg)));
            } else {
                data.push(None);
            }
        }
    } else {
        data.resize(24, None);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::{FLOOR_BUOYANCY_TOLERANCE_K, ScalarSolveError, solve_floor_buoyancy};

    /// The horizontal-floor TARP coefficient and the ASHRAE Simple winter
    /// downward static film the projection enhances above.
    const C_UP: f64 = 1.520;
    const H_STATIC: f64 = 0.948;

    fn x_threshold() -> f64 {
        (H_STATIC / C_UP).powi(3)
    }

    #[test]
    fn solve_floor_buoyancy_is_a_no_op_at_or_below_the_threshold() {
        for scale in [0.0_f64, 0.5, 1.0] {
            let x0 = x_threshold() * scale;
            let (y, x) = solve_floor_buoyancy(x0, 0.5, C_UP, H_STATIC).unwrap();
            assert_eq!(
                x, x0,
                "scale={scale}: below/at activation threshold the balance is the identity"
            );
            assert!(
                (y - libm::cbrt(x0)).abs() <= 1e-15,
                "scale={scale}: y must match cbrt(x0)"
            );
        }
    }

    #[test]
    fn solve_floor_buoyancy_satisfies_the_backward_euler_balance() {
        let x_thresh = x_threshold();
        let x0_cases = [
            x_thresh * (1.0 + 1e-12),
            x_thresh * (1.0 + 1e-6),
            x_thresh * 1.01,
            0.5,
            1.0,
            3.0,
            10.0,
            50.0,
            1000.0,
        ];
        for &x0 in &x0_cases {
            for ra in [0.0_f64, 1e-4, 0.01, 0.1, 1.0, 10.0] {
                for (c_up, h_static) in [(C_UP, H_STATIC), (1.31, 0.0), (2.5, 1.8)] {
                    let (y, x) = solve_floor_buoyancy(x0, ra, c_up, h_static).unwrap();
                    assert!(
                        x >= 0.0 && x <= x0,
                        "the projection must contract: x={x}, x0={x0}"
                    );
                    let residual = x + ra * (c_up * libm::cbrt(x) - h_static).max(0.0) * x - x0;
                    assert!(
                        residual.abs() <= 1e-11 * x0.max(1.0),
                        "x0={x0} ra={ra} c_up={c_up} h={h_static}: residual {residual} (x={x})"
                    );
                    let y_residual = y * y * y - x;
                    assert!(
                        y_residual.abs() <= 1e-12 * x0.max(1.0),
                        "x0={x0}: y^3 ({}) must match x ({x})",
                        y * y * y
                    );
                }
            }
        }
    }

    #[test]
    fn solve_floor_buoyancy_transfers_more_heat_as_the_source_rises() {
        let ra = 0.1;
        let (_, low) = solve_floor_buoyancy(1.0, ra, C_UP, H_STATIC).unwrap();
        let (_, high) = solve_floor_buoyancy(5.0, ra, C_UP, H_STATIC).unwrap();
        assert!(
            high > low,
            "the corrected difference must grow with the unaugmented one: {low} vs {high}"
        );
    }

    #[test]
    fn solve_floor_buoyancy_converges_within_the_tolerance() {
        // A large source and a large response still converge to a root.
        let (_, x) = solve_floor_buoyancy(1000.0, 5.0, C_UP, H_STATIC).unwrap();
        let residual = x + 5.0 * (C_UP * libm::cbrt(x) - H_STATIC).max(0.0) * x - 1000.0;
        assert!(residual.abs() < FLOOR_BUOYANCY_TOLERANCE_K.max(1e-9));
    }

    #[test]
    fn solve_floor_buoyancy_rejects_invalid_bracket_inputs() {
        let invalid_cases = [
            (f64::NAN, 0.1, C_UP, H_STATIC),
            (f64::INFINITY, 0.1, C_UP, H_STATIC),
            (f64::NEG_INFINITY, 0.1, C_UP, H_STATIC),
            (-1e-6, 0.1, C_UP, H_STATIC),
            (1.0, f64::NAN, C_UP, H_STATIC),
            (1.0, f64::INFINITY, C_UP, H_STATIC),
            (1.0, f64::NEG_INFINITY, C_UP, H_STATIC),
            (1.0, -1e-6, C_UP, H_STATIC),
            (1.0, 0.1, f64::NAN, H_STATIC),
            (1.0, 0.1, f64::INFINITY, H_STATIC),
            (1.0, 0.1, f64::NEG_INFINITY, H_STATIC),
            (1.0, 0.1, -0.5, H_STATIC),
            (1.0, 0.1, C_UP, f64::NAN),
            (1.0, 0.1, C_UP, f64::INFINITY),
            (1.0, 0.1, C_UP, f64::NEG_INFINITY),
            (1.0, 0.1, C_UP, -0.5),
        ];
        for (x0, ra, c_up, h_static) in invalid_cases {
            assert_eq!(
                solve_floor_buoyancy(x0, ra, c_up, h_static),
                Err(ScalarSolveError::InvalidBracket),
                "expected InvalidBracket for x0={x0}, ra={ra}, c_up={c_up}, h_static={h_static}"
            );
        }
        // Zero c_up with non-negative h_static is a valid inactive balance.
        let (y, x) = solve_floor_buoyancy(4.0, 0.5, 0.0, H_STATIC).unwrap();
        assert_eq!(x, 4.0);
        assert_eq!(y.to_bits(), libm::cbrt(4.0).to_bits());
    }

    #[test]
    fn solve_floor_buoyancy_closes_near_four_and_threshold_with_tiny_ra() {
        let x_thresh = x_threshold();
        let x0_cases = [
            4.0_f64.next_down(),
            4.0,
            4.0_f64.next_up(),
            2.0,
            3.0,
            5.0,
            7.0,
            x_thresh.next_up(),
            x_thresh * (1.0 + 1e-15),
            x_thresh * (1.0 + 1e-12),
        ];
        for &x0 in &x0_cases {
            for ra in [1e-15_f64, 1e-12, 1e-9, 1e-6] {
                for (c_up, h_static) in [(C_UP, H_STATIC), (1.31, 0.0)] {
                    let (y, x) =
                        solve_floor_buoyancy(x0, ra, c_up, h_static).unwrap_or_else(|err| {
                            panic!(
                                "solve_floor_buoyancy failed with {err:?} for \
                                 x0={x0}, ra={ra}, c_up={c_up}, h_static={h_static}"
                            )
                        });
                    assert!(
                        x >= 0.0 && x <= x0,
                        "x must contract into [0, x0]: x={x}, x0={x0}"
                    );
                    let residual = x + ra * (c_up * libm::cbrt(x) - h_static).max(0.0) * x - x0;
                    assert!(
                        residual.abs() <= 1e-11 * x0.max(1.0),
                        "x0={x0} ra={ra} c_up={c_up} h={h_static}: residual={residual} (x={x})"
                    );
                    let y_residual = y * y * y - x;
                    assert!(
                        y_residual.abs() <= 1e-12 * x0.max(1.0),
                        "x0={x0} ra={ra}: y^3 ({}) must match x ({x})",
                        y * y * y
                    );
                }
            }
        }
    }
}
