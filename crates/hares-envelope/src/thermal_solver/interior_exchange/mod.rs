//! Exact-T^4 interior longwave and dynamic ISO 15099 window-convection
//! projection, and the combined nonlinear ideal-capacity fold.
//!
//! The StarMesh A-matrix bakes interior radiation conductances linearised at
//! 293.15 K and the simple-window decomposition bakes a fixed interior
//! convection film into each glass node. This module reconstructs every
//! participating surface temperature from its floating-node Schur map, then:
//!
//! - for each radiation enclosure, injects the difference between the exact
//!   area-weighted T^4 net flux and the baked 293.15 K linearised flux at that
//!   surface's input column; and
//! - for each conditioned exterior window, evaluates the ISO 15099 interior
//!   convection coefficient at the solved glass and zone-air temperatures and
//!   injects the difference from the baked static film as an equal-and-opposite
//!   glass-node/zone-air transfer.
//!
//! Both projections are linear in the step input around a fixed state-space
//! operator, so the per-step fixed point is solved over the small vector of
//! correction-column deltas using a precomputed temperature-sensitivity
//! matrix; the step state is evaluated once, not once per iteration. The
//! ideal-capacity fold likewise operates on the same response basis and the
//! TARP convection response basis, so its scalar root solve performs no state
//! steps. All scratch buffers are construction-sized, so the per-step path
//! performs no heap allocation.

#![allow(clippy::needless_range_loop)] // fixed-stride index loops preserve operation order without iterator overhead on the hot projection path.

use hares_physics::scalar_solver::{
    ScalarSample, safeguarded_newton_with_stats_early_certification,
};
use hares_physics::window_convection::WindowInteriorConvectionPrepared;
use hares_types::{EnvironmentState, HaresError, ZoneId};

use nalgebra::DVector;

use super::ThermalSolver;
use super::config::{InteriorExchangeConfig, ThermalSolverConfig, ThermalSolverError};
use super::exact_bits_eq;
use super::interior_convection::{
    INTERIOR_CONVECTION_FLUX_REL_TOLERANCE, tarp_flux_and_derivative_y, tarp_flux_value_y,
};
use crate::state_space::StateSpaceModel;

/// Fixed-point iteration cap for the combined LWR/window correction.
const INTERIOR_EXCHANGE_MAX_ITERATIONS: usize = 64;

/// Convergence tolerance [W] on the correction vector between fixed-point
/// iterates.
const INTERIOR_EXCHANGE_TOLERANCE_W: f64 = 1e-9;

/// Target landing tolerance [K] for the combined ideal-capacity fold; well
/// inside the declared thermostat bounds the dwelling asserts.
const INTERIOR_EXCHANGE_CAPACITY_TEMP_TOLERANCE_K: f64 = 1e-9;

/// Floor on the safeguarded-Newton bracket width [W] so the solver's
/// termination tolerance is always representable.
const INTERIOR_EXCHANGE_CAPACITY_MIN_X_TOL_W: f64 = 1e-10;

/// Iteration cap for the safeguarded-Newton capacity root solve.
const INTERIOR_EXCHANGE_CAPACITY_MAX_ITERATIONS: u32 = 32;

/// Maximum bracket expansions before the capacity root solve fails closed.
const INTERIOR_EXCHANGE_CAPACITY_MAX_BRACKET_STEPS: usize = 24;

/// Initial bracket step [W] when the linear gain estimate cannot seed one.
const INTERIOR_EXCHANGE_CAPACITY_INITIAL_STEP_W: f64 = 1.0;

/// The 293.15 K reference the StarMesh A-matrix bakes its linearised
/// radiation conductances at; equivalently 20 C for the linearised helper.
const STAR_MESH_REFERENCE_TEMP_C: f64 = 20.0;

const FIXPOINT_MEMO_ENTRIES: usize = 4;

/// Adds one sensitivity row times a correction vector, preserving the
/// per-row left-to-right accumulation order while sharing the vector loads
/// across two rows for the compiler's two-lane vector codegen.
#[inline(always)]
pub(super) fn pair_dot_const<const M: usize>(
    base0: f64,
    row0: &[f64; M],
    base1: f64,
    row1: &[f64; M],
    d: &[f64; M],
) -> (f64, f64) {
    let mut t0 = base0;
    let mut t1 = base1;
    for j in 0..M {
        let dj = d[j];
        t0 += row0[j] * dj;
        t1 += row1[j] * dj;
    }
    (t0, t1)
}

#[inline(always)]
pub(super) fn fill_window_tzones_const<const M: usize>(
    base: &[f64],
    sensitivity: &[f64],
    d: &[f64],
    out: &mut [f64],
) {
    let d_arr: &[f64; M] = d[..M].try_into().expect("fixed point dimension");
    let rows = sensitivity.as_chunks::<M>().0;
    let n = base.len().min(rows.len()).min(out.len());
    let (base_pairs, base_tail) = base[..n].as_chunks::<2>();
    let (row_pairs, row_tail) = rows[..n].as_chunks::<2>();
    let (out_pairs, out_tail) = out[..n].as_chunks_mut::<2>();
    for ((&base_pair, row_pair), out_pair) in base_pairs
        .iter()
        .zip(row_pairs.iter())
        .zip(out_pairs.iter_mut())
    {
        let (t0, t1) = pair_dot_const(
            base_pair[0],
            &row_pair[0],
            base_pair[1],
            &row_pair[1],
            d_arr,
        );
        out_pair[0] = t0;
        out_pair[1] = t1;
    }
    if let (Some(&base_value), Some(row), Some(slot)) =
        (base_tail.first(), row_tail.first(), out_tail.first_mut())
    {
        let mut t = base_value;
        for j in 0..M {
            t += row[j] * d_arr[j];
        }
        *slot = t;
    }
}

#[inline(always)]
pub(super) fn fill_window_tzones(
    base: &[f64],
    sensitivity: &[f64],
    d: &[f64],
    out: &mut [f64],
    m: usize,
) {
    match m {
        14 => fill_window_tzones_const::<14>(base, sensitivity, d, out),
        6 => fill_window_tzones_const::<6>(base, sensitivity, d, out),
        _ => {
            if m == 0 {
                return;
            }
            let n = base.len().min(out.len()).min(sensitivity.len() / m);
            for slot in 0..n {
                let offset = slot * m;
                let mut t = base[slot];
                for j in 0..m {
                    t += sensitivity[offset + j] * d[j];
                }
                out[slot] = t;
            }
        }
    }
}

/// One exact-input memo entry for the combined longwave/window fixed point.
/// A hit replays the converged correction bitwise; the key covers every input
/// that determines the solve.
#[derive(Debug, Clone)]
struct FixpointMemoEntry {
    valid: bool,
    operator_version: u64,
    base_temps: Vec<f64>,
    base_windows: Vec<f64>,
    initial_d: Vec<f64>,
    pressure_bits: u64,
    humidity: Vec<f64>,
    d: Vec<f64>,
}

impl FixpointMemoEntry {
    fn new(n_surface: usize, n_window: usize, m: usize) -> Self {
        Self {
            valid: false,
            operator_version: 0,
            base_temps: vec![0.0; n_surface],
            base_windows: vec![0.0; n_window],
            initial_d: vec![0.0; m],
            pressure_bits: 0,
            humidity: vec![0.0; n_window],
            d: vec![0.0; m],
        }
    }

    fn clear(&mut self) {
        self.valid = false;
        self.operator_version = 0;
        self.base_temps.fill(0.0);
        self.base_windows.fill(0.0);
        self.initial_d.fill(0.0);
        self.pressure_bits = 0;
        self.humidity.fill(0.0);
        self.d.fill(0.0);
    }
}

/// Construction-time per-model-variant projection basis. Every entry is a
/// pure function of the static model matrices and the configured surfaces, so
/// it is built once and reused across steps; only the small coupling response
/// `dq` changes with the active Woodbury factorization.
#[derive(Debug, Clone, Default)]
pub(super) struct ExchangeModelBasis {
    correction_raw: Vec<f64>,
    tarp_raw_rows: Vec<f64>,
    temp_sens_raw: Vec<f64>,
    temp_sens_u: Vec<f64>,
    window_sens_raw: Vec<f64>,
    window_sens_u: Vec<f64>,
    r_port_raw: Vec<f64>,
    r_port_u: Vec<f64>,
}

#[derive(Debug, Clone)]
pub(super) struct InteriorExchangeState {
    correction_columns: Vec<usize>,
    radiation_corr_index: Vec<usize>,
    window_surface_corr_index: Vec<usize>,
    window_zone_corr_index: Vec<usize>,
    surface_direct_weight: Vec<f64>,
    correction_responses: Vec<f64>,
    temperature_sensitivity: Vec<f64>,
    window_zone_sensitivity: Vec<f64>,
    correction_d: Vec<f64>,
    correction_next_d: Vec<f64>,
    correction_prev_d: Vec<f64>,
    enclosure_coeffs: Vec<crate::longwave_radiation::ScriptFCoefficients>,
    radiation_temps_buf: Vec<f64>,
    radiation_delta_buf: Vec<f64>,
    radiation_diag_buf: Vec<f64>,
    radiation_total_deriv_buf: Vec<f64>,
    radiation_reference_temps: Vec<f64>,
    radiation_base_temps: Vec<f64>,
    radiation_ea: Vec<f64>,
    radiation_ea_weight: Vec<f64>,
    radiation_radiosity_weight: Vec<f64>,
    radiation_linear_h_area: Vec<f64>,
    /// Precomputed `-linear_h_area_i * sum_l (A*eps)_l/total_ea * dT_l/dd_j`
    /// rank-one Jacobian contribution, row-major `n_surface x m`.
    radiation_linear_grad: Vec<f64>,
    window_base_zone_temps: Vec<f64>,
    zone_input_surface_sensitivity: Vec<f64>,
    zero_zone_u: DVector<f64>,
    capacity_background_u: DVector<f64>,
    capacity_trial_u: DVector<f64>,
    step_base_state: DVector<f64>,
    prepared_window_convection: Vec<WindowInteriorConvectionPrepared>,
    window_humidity: Vec<f64>,
    window_specific_heat: Vec<f64>,
    window_humidity_factor: Vec<f64>,
    initial_window_humidity: Vec<f64>,
    initial_window_specific_heat: Vec<f64>,
    initial_window_humidity_factor: Vec<f64>,
    /// Committed environment saved before a prepare/integrate build so a
    /// rejected step cannot leak its pressure or humidity into the next solve.
    environment_save_window_humidity: Vec<f64>,
    window_live_h_buf: Vec<f64>,
    window_dh_surface_buf: Vec<f64>,
    window_dh_air_buf: Vec<f64>,
    pressure_pa: f64,
    initial_pressure_pa: f64,
    environment_save_pressure_pa: f64,
    capacity_cache_valid: bool,
    capacity_cache_raw_u: DVector<f64>,
    capacity_cache_d: Vec<f64>,
    capacity_cache_flux: Vec<f64>,
    capacity_cache_pressure_pa: f64,
    capacity_cache_humidity: Vec<f64>,
    capacity_cache_coupling_generation: u64,
    capacity_cache_model: Option<usize>,
    model_bases: Vec<ExchangeModelBasis>,
    coupling_raw_states_buf: Vec<f64>,
    coupling_dq_buf: Vec<f64>,
    coupling_u_rows_buf: Vec<f64>,
    coupling_input_cols_buf: Vec<usize>,
    correction_dq_buf: Vec<f64>,
    /// Deduplicated state rows needed by the radiation/window/TARP projection:
    /// surface temperature reconstructions, window/TARP zone rows, and every
    /// wired zone state row. All response algebra is projected onto this basis.
    needed_rows: Vec<usize>,
    /// `needed_rows` inverse map indexed by state row; `usize::MAX` for rows the
    /// interior projection never reads.
    row_local: Vec<usize>,
    /// Local basis indices of the zone state rows, the only rows of the
    /// coupled TARP responses read by the zone response accessors.
    zone_local_rows: Vec<usize>,
    /// Per-radiation-surface state terms mapped to `needed_rows` local indices.
    radiation_state_terms: Vec<Vec<(usize, f64)>>,
    /// Per-TARP-surface state terms mapped to `needed_rows` local indices.
    convection_state_terms: Vec<Vec<(usize, f64)>>,
    /// Static direct input weights for every radiation surface and input column.
    radiation_direct_weights: Vec<f64>,
    /// Static direct input weights for every TARP surface and input column.
    convection_direct_weights: Vec<f64>,
    /// Non-state direct input terms (external then cross-surface) per radiation surface.
    radiation_direct_terms: Vec<Vec<(usize, f64)>>,
    /// Non-state direct input terms (external then cross-surface) per TARP surface.
    convection_direct_terms: Vec<Vec<(usize, f64)>>,
    /// Per-window zone state row mapped to its local row index.
    window_zone_local: Vec<usize>,
    /// Precomputed direct input weights for each TARP surface and correction column.
    tarp_direct_weight_corr: Vec<f64>,
    warm_d: Vec<f64>,
    new_d: Vec<f64>,
    fixpoint_jac_buf: Vec<f64>,
    fixpoint_jac_factor_buf: Vec<f64>,
    fixpoint_z_rhs_buf: Vec<f64>,
    fixpoint_rhs_buf: Vec<f64>,
    fixpoint_step_buf: Vec<f64>,
    fixpoint_prev_f_buf: Vec<f64>,
    fixpoint_pivot_buf: Vec<usize>,
    operator_valid: bool,
    operator_model: Option<usize>,
    operator_coupling_generation: u64,
    operator_coupled: bool,
    operator_version: u64,
    fixpoint_memos: Vec<FixpointMemoEntry>,
    fixpoint_memo_next: usize,
    capacity_surface_sensitivity_buf: Vec<f64>,
    capacity_window_gain_buf: Vec<f64>,
    capacity_dd_dz_buf: Vec<f64>,
    capacity_u_deriv_buf: Vec<f64>,
    capacity_row_deriv_buf: Vec<f64>,
    capacity_x0_deriv_buf: Vec<f64>,
    capacity_tarp_x0_const: Vec<f64>,
    capacity_tarp_x0_z: Vec<f64>,
    capacity_tarp_x0_d: Vec<f64>,
    /// Per-request-zone state rows in `needed_rows` basis for the coupled
    /// multi-zone ideal-capacity fold.
    multi_zone_response_rows: Vec<f64>,
    /// Per-request-zone output response to each correction column.
    multi_zone_correction_coeff: Vec<f64>,
    /// Implicit derivative of the correction vector for one zone direction.
    multi_zone_dd_dz: Vec<f64>,
    /// TARP unaugmented surface-air derivative and implicit flux derivative
    /// buffers for one zone direction.
    multi_zone_dx0_dz: Vec<f64>,
    multi_zone_tarp_dq_dz: Vec<f64>,
    /// Scratch state rows in `needed_rows` basis for one trial input.
    multi_zone_state_rows: Vec<f64>,
    /// Full requested-zone Jacobian of final zone temperature wrt zone input.
    multi_zone_jac: Vec<f64>,
}

mod capacity;
mod capacity_root;
mod linear_algebra;
mod multi_zone;
mod projection;
mod response_basis;
mod state;
#[cfg(test)]
mod tests;

pub(super) use capacity_root::interior_exchange_target_is_physical;
pub(super) use linear_algebra::{factor_dense_lu, solve_dense_lu_factored};
pub(super) use response_basis::build_exchange_model_basis;
