use super::capacity_root::*;
use super::*;
use crate::flat_lu::{
    factor_tarp, factor_unpivoted_contiguous, solve_tarp, solve_unpivoted_pair_contiguous,
};

#[inline(always)]
fn add_scaled_response_const<const M: usize>(out: &mut [f64], response: &[f64], scale: f64) {
    let out_arr: &mut [f64; M] = (&mut out[..M]).try_into().expect("correction dimension");
    let response_arr: &[f64; M] = response[..M].try_into().expect("correction dimension");
    let mut j = 0usize;
    while j + 1 < M {
        let y0 = out_arr[j] + scale * response_arr[j];
        let y1 = out_arr[j + 1] + scale * response_arr[j + 1];
        out_arr[j] = y0;
        out_arr[j + 1] = y1;
        j += 2;
    }
    if j < M {
        out_arr[j] += scale * response_arr[j];
    }
}

#[inline(always)]
fn add_scaled_response(out: &mut [f64], response: &[f64], scale: f64, m: usize) {
    match m {
        14 => add_scaled_response_const::<14>(out, response, scale),
        6 => add_scaled_response_const::<6>(out, response, scale),
        _ => {
            for j in 0..m {
                out[j] += scale * response[j];
            }
        }
    }
}

#[inline(always)]
fn subtract_response_const<const M: usize>(out: &mut [f64], response: &[f64]) {
    let out_arr: &mut [f64; M] = (&mut out[..M]).try_into().expect("correction dimension");
    let response_arr: &[f64; M] = response[..M].try_into().expect("correction dimension");
    let mut j = 0usize;
    while j + 1 < M {
        let y0 = out_arr[j] - response_arr[j];
        let y1 = out_arr[j + 1] - response_arr[j + 1];
        out_arr[j] = y0;
        out_arr[j + 1] = y1;
        j += 2;
    }
    if j < M {
        out_arr[j] -= response_arr[j];
    }
}

#[inline(always)]
fn subtract_response(out: &mut [f64], response: &[f64], m: usize) {
    match m {
        14 => subtract_response_const::<14>(out, response),
        6 => subtract_response_const::<6>(out, response),
        _ => {
            for j in 0..m {
                out[j] -= response[j];
            }
        }
    }
}

#[inline(always)]
fn add_scaled_fixed<const M: usize>(out: &mut [f64; M], scale: f64, src: &[f64; M]) {
    let mut j = 0usize;
    while j + 1 < M {
        let y0 = out[j] + scale * src[j];
        let y1 = out[j + 1] + scale * src[j + 1];
        out[j] = y0;
        out[j + 1] = y1;
        j += 2;
    }
    if j < M {
        out[j] += scale * src[j];
    }
}

#[inline(always)]
fn update_jdd_row<const M: usize>(
    jrow: &mut [f64; M],
    diag: f64,
    srow: &[f64; M],
    weight: f64,
    jac: &[f64; M],
    lrow: &[f64; M],
) {
    let mut j = 0usize;
    while j + 1 < M {
        let s0 = srow[j];
        let s1 = srow[j + 1];
        let j0 = jac[j];
        let j1 = jac[j + 1];
        let l0 = lrow[j];
        let l1 = lrow[j + 1];
        let y0 = jrow[j] + (diag * s0 + weight * j0 + l0);
        let y1 = jrow[j + 1] + (diag * s1 + weight * j1 + l1);
        jrow[j] = y0;
        jrow[j + 1] = y1;
        j += 2;
    }
    if j < M {
        jrow[j] += diag * srow[j] + weight * jac[j] + lrow[j];
    }
}

#[inline(always)]
fn update_window_jdd_rows<const M: usize>(
    surface_row: &mut [f64; M],
    zone_row: &mut [f64; M],
    dq_glass: f64,
    glass: &[f64; M],
    dq_zone: f64,
    zone_sensitivity: &[f64],
) {
    let mut j = 0usize;
    while j + 1 < M {
        let dq0 = dq_glass * glass[j] + dq_zone * zone_sensitivity[j];
        let dq1 = dq_glass * glass[j + 1] + dq_zone * zone_sensitivity[j + 1];
        let s0 = surface_row[j] - dq0;
        let s1 = surface_row[j + 1] - dq1;
        let z0 = zone_row[j] + dq0;
        let z1 = zone_row[j + 1] + dq1;
        surface_row[j] = s0;
        surface_row[j + 1] = s1;
        zone_row[j] = z0;
        zone_row[j + 1] = z1;
        j += 2;
    }
    if j < M {
        let dq = dq_glass * glass[j] + dq_zone * zone_sensitivity[j];
        surface_row[j] -= dq;
        zone_row[j] += dq;
    }
}

impl ThermalSolver {
    fn factor_stride_8(a: &mut [[f64; 8]; 8], n: usize) -> bool {
        match n {
            0 => true,
            1 => factor_tarp::<1>(a),
            2 => factor_tarp::<2>(a),
            3 => factor_tarp::<3>(a),
            4 => factor_tarp::<4>(a),
            5 => factor_tarp::<5>(a),
            6 => factor_tarp::<6>(a),
            7 => factor_tarp::<7>(a),
            8 => factor_tarp::<8>(a),
            _ => false,
        }
    }

    fn solve_stride_8(a: &[[f64; 8]; 8], n: usize, b: &mut [f64; 8]) -> bool {
        match n {
            0 => true,
            1 => solve_tarp::<1>(a, b),
            2 => solve_tarp::<2>(a, b),
            3 => solve_tarp::<3>(a, b),
            4 => solve_tarp::<4>(a, b),
            5 => solve_tarp::<5>(a, b),
            6 => solve_tarp::<6>(a, b),
            7 => solve_tarp::<7>(a, b),
            8 => solve_tarp::<8>(a, b),
            _ => false,
        }
    }

    /// Fused block-ordered Newton solve of the capacity fold over the
    /// radiation/window correction vector `d`, the TARP cube-root coordinates
    /// `y`, and the zone input `z`. Returns `Some(z)` when the exact residual
    /// equations meet their existing tolerances; otherwise returns `None` so
    /// the caller runs the original nested solver as the fail-closed fallback.
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the fused capacity solve borrows its preallocated projection scratch and working vectors without allocating"
    )]
    fn try_capacity_joint_newton(
        &mut self,
        zone_row: usize,
        zone_col: usize,
        target_c: f64,
        total: f64,
        background: &DVector<f64>,
        surface_sensitivity: &[f64],
        window_gain: &[f64],
        new_d: &mut [f64],
        base_temps: &mut [f64],
        base_window_temps: &mut [f64],
        trial_u: &mut DVector<f64>,
    ) -> Option<f64> {
        let m = self.interior_exchange_state.correction_columns.len();
        macro_rules! dispatch {
            ($($dim:literal),* $(,)?) => {
                match m {
                    $( $dim => self.try_capacity_joint_newton_dim::<$dim>(
                        zone_row,
                        zone_col,
                        target_c,
                        total,
                        background,
                        surface_sensitivity,
                        window_gain,
                        new_d,
                        base_temps,
                        base_window_temps,
                        trial_u,
                    ), )*
                    _ => None,
                }
            };
        }
        dispatch!(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16)
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the fused capacity solve borrows its preallocated projection scratch and working vectors without allocating"
    )]
    fn try_capacity_joint_newton_dim<const M: usize>(
        &mut self,
        zone_row: usize,
        zone_col: usize,
        target_c: f64,
        total: f64,
        background: &DVector<f64>,
        surface_sensitivity: &[f64],
        window_gain: &[f64],
        new_d: &mut [f64],
        base_temps: &mut [f64],
        base_window_temps: &mut [f64],
        trial_u: &mut DVector<f64>,
    ) -> Option<f64> {
        let Self {
            config,
            active_flow_model,
            coupling_buf,
            coupling_is_inert,
            interior_convection_responses,
            interior_convection_coupled_responses,
            interior_convection_r_port_buf,
            interior_convection_newton_x_buf,
            interior_convection_newton_prev_x0_buf,
            interior_convection_flux_buf,
            interior_convection_x0_buf,
            interior_convection_base_next,
            interior_convection_base_next_ref,
            interior_convection_zone_gain,
            interior_exchange_state: state,
            prepared_interior_convection,
            ..
        } = self;
        let exchange = &config.interior_exchange;
        let surfaces = &config.interior_convection_surfaces;
        let n_tarp = surfaces.len();
        let n_rad = state.radiation_reference_temps.len();
        let window_count = exchange.window_surfaces.len();
        if state.correction_columns.len() != M || n_tarp > 8 || n_rad > 16 {
            return None;
        }
        let row_count = state.needed_rows.len();
        let zone_local = state.row_local[zone_row];
        let coupling_is_inert = *coupling_is_inert;
        let coupled = !coupling_buf.is_empty() && !coupling_is_inert;
        let base_ref = interior_convection_base_next_ref.as_slice();
        let gain_slice = interior_convection_zone_gain.as_slice();
        let pressure_pa = state.pressure_pa;
        let mut d = [0.0_f64; M];
        let mut y = [0.0_f64; 8];
        let mut q = [0.0_f64; 8];
        let mut dqdy = [0.0_f64; 8];
        let mut x0_work = [0.0_f64; 8];
        let mut ry = [0.0_f64; 8];
        let mut jdd = [[0.0_f64; M]; M];
        let mut jdz = [0.0_f64; M];
        let mut rd = [0.0_f64; M];
        let mut jac_vec1 = [0.0_f64; M];
        let mut jyy = [[0.0_f64; 8]; 8];
        let mut jyd = [[0.0_f64; M]; 8];
        let mut jyz = [0.0_f64; 8];
        let mut jzd = [0.0_f64; M];
        let mut jzy = [0.0_f64; 8];
        let mut r_port = [[0.0_f64; 8]; 8];
        let mut x0_const = [0.0_f64; 8];
        let mut x0_z = [0.0_f64; 8];
        let mut x0_d = [[0.0_f64; M]; 8];
        let mut tarp_theta = [0.0_f64; 8];
        let mut tarp_theta_valid = [false; 8];
        let mut tarp_b_warmer = [0.0_f64; 8];
        let mut tarp_b_cooler = [0.0_f64; 8];
        let mut tarp_b_warmer_valid = [false; 8];
        let mut tarp_b_cooler_valid = [false; 8];
        let mut zone_resp = [0.0_f64; 8];
        let mut schur_d0 = [0.0_f64; M];
        let mut schur_d1 = [0.0_f64; M];
        let mut schur_y0 = [0.0_f64; 8];
        let mut schur_y1 = [0.0_f64; 8];
        for i in 0..n_tarp {
            x0_const[i] = state.capacity_tarp_x0_const[i];
            x0_z[i] = state.capacity_tarp_x0_z[i];
            x0_d[i].copy_from_slice(&state.capacity_tarp_x0_d[i * M..(i + 1) * M]);
            r_port[i][..n_tarp]
                .copy_from_slice(&interior_convection_r_port_buf[i * n_tarp..(i + 1) * n_tarp]);
            jyd[i].copy_from_slice(&x0_d[i]);
            for slot in &mut jyd[i] {
                *slot = -*slot;
            }
            jyz[i] = -x0_z[i];
            let area = surfaces[i].area_m2;
            let r_area = r_port[i][i] * area;
            let theta = 1.0 - r_area * surfaces[i].h_static_w_m2_k;
            tarp_theta[i] = theta;
            tarp_theta_valid[i] = theta.is_finite() && theta > 0.0;
            let b_warmer = r_area * prepared_interior_convection[i].surface_warmer_slope_w_m2_k43();
            let b_cooler = r_area * prepared_interior_convection[i].surface_cooler_slope_w_m2_k43();
            tarp_b_warmer[i] = b_warmer;
            tarp_b_cooler[i] = b_cooler;
            tarp_b_warmer_valid[i] = b_warmer.is_finite() && b_warmer >= 0.0;
            tarp_b_cooler_valid[i] = b_cooler.is_finite() && b_cooler >= 0.0;
        }
        let mut t_zone_work = [0.0_f64; 8];
        {
            let response = match *active_flow_model {
                None => &interior_convection_responses.base,
                Some(idx) => interior_convection_responses.variants.get(idx)?,
            };
            for i in 0..n_tarp {
                zone_resp[i] = if coupled {
                    interior_convection_coupled_responses[i * row_count + zone_local]
                } else {
                    response.d[i][zone_row]
                };
            }
        }
        jzd.copy_from_slice(&state.correction_responses[zone_local * M..zone_local * M + M]);
        let mut rad_linear_scalar = [0.0_f64; 16];
        for enclosure in &exchange.radiation_enclosures {
            let start = enclosure.surface_start;
            let len = enclosure.surface_len;
            let mut scalar_second = 0.0_f64;
            for k in 0..len {
                scalar_second +=
                    state.radiation_ea_weight[start + k] * surface_sensitivity[start + k];
            }
            for i in 0..len {
                rad_linear_scalar[start + i] =
                    -state.radiation_linear_h_area[start + i] * scalar_second;
            }
        }
        let mut z = total;
        for i in 0..n_tarp {
            let x0_i = x0_const[i] + x0_z[i] * z;
            let abs_x = x0_i.abs();
            let mut y_abs = libm::cbrt(abs_x);
            if abs_x > 0.0 {
                let theta = tarp_theta[i];
                let (b, b_valid) = if x0_i < 0.0 {
                    (tarp_b_cooler[i], tarp_b_cooler_valid[i])
                } else {
                    (tarp_b_warmer[i], tarp_b_warmer_valid[i])
                };
                if tarp_theta_valid[i] && b_valid {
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
            y[i] = if x0_i < 0.0 { -y_abs } else { y_abs };
        }
        {
            let mut q_seed = [0.0_f64; 8];
            for i in 0..n_tarp {
                let surface = &surfaces[i];
                let value = tarp_flux_value_y(
                    &prepared_interior_convection[i],
                    surface.h_static_w_m2_k,
                    surface.area_m2,
                    y[i],
                );
                if !value.is_finite() {
                    return None;
                }
                q_seed[i] = value;
            }
            let mut zone_temp = base_ref[zone_row] + gain_slice[zone_row] * z;
            for i in 0..n_tarp {
                zone_temp += zone_resp[i] * q_seed[i];
            }
            let error = target_c - zone_temp;
            if error.is_finite() {
                let dz = error / gain_slice[zone_row];
                if dz.is_finite() {
                    z += dz;
                }
            }
            let radiation_temps_buf = &mut state.radiation_temps_buf;
            for i in 0..n_rad {
                base_temps[i] = state.radiation_reference_temps[i] + surface_sensitivity[i] * z;
                radiation_temps_buf[i] = base_temps[i];
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                base_window_temps[slot] =
                    base_ref[window.zone_state_row] + gain_slice[window.zone_state_row] * z;
            }
            let mut diag_entries = [0.0_f64; 16];
            let mut rd_init = [0.0_f64; 16];
            rd_init[..M].fill(0.0);
            diag_entries[..M].fill(0.0);
            let radiation_delta_buf = &mut state.radiation_delta_buf;
            let radiation_diag_buf = &mut state.radiation_diag_buf;
            let radiation_total_deriv_buf = &mut state.radiation_total_deriv_buf;
            let mut colsum = [0.0_f64; M];
            for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
                let start = enclosure.surface_start;
                let len = enclosure.surface_len;
                let end = start + len;
                let coeffs = &state.enclosure_coeffs[enclosure_idx];
                coeffs.exact_correction_and_row_factors_w_into_slice(
                    &state.radiation_ea[start..end],
                    &state.radiation_linear_h_area[start..end],
                    &radiation_temps_buf[start..end],
                    &mut radiation_delta_buf[..len],
                    &mut radiation_diag_buf[..len],
                    &mut radiation_total_deriv_buf[..len],
                );
                for offset in 0..len {
                    rd_init[state.radiation_corr_index[start + offset]] =
                        radiation_delta_buf[offset];
                }
                colsum.fill(0.0);
                let sensitivity_rows = state.temperature_sensitivity.as_chunks::<M>().0;
                for k in 0..len {
                    let derivative = radiation_total_deriv_buf[k];
                    if derivative == 0.0 {
                        continue;
                    }
                    add_scaled_fixed::<M>(&mut colsum, derivative, &sensitivity_rows[start + k]);
                }
                let weight_slice = &state.radiation_radiosity_weight[start..end];
                let corr_index_slice = &state.radiation_corr_index[start..end];
                for i in 0..len {
                    let row = corr_index_slice[i];
                    let offset = (start + i) * M;
                    let diag_i = radiation_diag_buf[i];
                    diag_entries[row] += diag_i * state.temperature_sensitivity[offset + row]
                        + weight_slice[i] * colsum[row]
                        + state.radiation_linear_grad[offset + row];
                }
            }
            if window_count <= t_zone_work.len() {
                fill_window_tzones_const::<M>(
                    &base_window_temps[..window_count],
                    &state.window_zone_sensitivity,
                    &d,
                    &mut t_zone_work[..window_count],
                );
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                let sensitivity_offset = slot * M;
                let zone_sensitivity =
                    &state.window_zone_sensitivity[sensitivity_offset..sensitivity_offset + M];
                let t_zone = if window_count <= t_zone_work.len() {
                    t_zone_work[slot]
                } else {
                    let mut t_zone = base_window_temps[slot];
                    for j in 0..M {
                        t_zone += zone_sensitivity[j] * d[j];
                    }
                    t_zone
                };
                let t_glass = radiation_temps_buf[window.radiation_surface_index];
                let delta_t = t_glass - t_zone;
                let (h_live, dh_dt_glass, dh_dt_zone) = state.prepared_window_convection[slot]
                    .h_and_derivatives_w_m2_k_prepared(
                        t_glass,
                        t_zone,
                        pressure_pa,
                        state.window_humidity[slot],
                        state.window_specific_heat[slot],
                        state.window_humidity_factor[slot],
                    );
                let q_w = (h_live - window.h_static_w_m2_k) * window.area_m2 * delta_t;
                rd_init[state.window_surface_corr_index[slot]] -= q_w;
                rd_init[state.window_zone_corr_index[slot]] += q_w;
                let q_scale = window.area_m2 * delta_t;
                let q0 = (h_live - window.h_static_w_m2_k) * window.area_m2;
                let dq_dt_glass = dh_dt_glass * q_scale + q0;
                let dq_dt_zone = dh_dt_zone * q_scale - q0;
                let glass_sensitivity = window.radiation_surface_index * M;
                let glass_slice =
                    &state.temperature_sensitivity[glass_sensitivity..glass_sensitivity + M];
                let j_surface = state.window_surface_corr_index[slot];
                let j_zone = state.window_zone_corr_index[slot];
                let dq_surface =
                    dq_dt_glass * glass_slice[j_surface] + dq_dt_zone * zone_sensitivity[j_surface];
                let dq_zone =
                    dq_dt_glass * glass_slice[j_zone] + dq_dt_zone * zone_sensitivity[j_zone];
                diag_entries[j_surface] -= dq_surface;
                diag_entries[j_zone] += dq_zone;
            }
            for j in 0..M {
                diag_entries[j] -= 1.0;
                if diag_entries[j].is_finite()
                    && diag_entries[j].abs() > 1e-12
                    && rd_init[j].is_finite()
                {
                    let candidate = -rd_init[j] / diag_entries[j];
                    if candidate.is_finite() && candidate.abs() < 1.0e6 {
                        d[j] = candidate;
                    }
                }
            }
            for i in 0..n_tarp {
                let mut x0_i = x0_const[i] + x0_z[i] * z;
                for j in 0..M {
                    x0_i += x0_d[i][j] * d[j];
                }
                let abs_x = x0_i.abs();
                let mut y_abs = libm::cbrt(abs_x);
                if abs_x > 0.0 {
                    let theta = tarp_theta[i];
                    let (b, b_valid) = if x0_i < 0.0 {
                        (tarp_b_cooler[i], tarp_b_cooler_valid[i])
                    } else {
                        (tarp_b_warmer[i], tarp_b_warmer_valid[i])
                    };
                    if tarp_theta_valid[i] && b_valid {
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
                y[i] = if x0_i < 0.0 { -y_abs } else { y_abs };
            }
            let mut x0_base = [0.0_f64; 8];
            for i in 0..n_tarp {
                let mut x0_i = x0_const[i] + x0_z[i] * z;
                for (&x0d, &dj) in x0_d[i][..M].iter().zip(&d[..M]) {
                    x0_i += x0d * dj;
                }
                x0_base[i] = x0_i;
                let surface = &surfaces[i];
                let value = tarp_flux_value_y(
                    &prepared_interior_convection[i],
                    surface.h_static_w_m2_k,
                    surface.area_m2,
                    y[i],
                );
                if !value.is_finite() {
                    return None;
                }
                q_seed[i] = value;
            }
            for _sweep in 0..4 {
                for i in 0..n_tarp {
                    let mut x0_eff = x0_base[i];
                    for k in 0..i {
                        x0_eff -= r_port[i][k] * q_seed[k];
                    }
                    for k in (i + 1)..n_tarp {
                        x0_eff -= r_port[i][k] * q_seed[k];
                    }
                    let surface = &surfaces[i];
                    let theta = tarp_theta[i];
                    let mut yi = y[i];
                    let (b, b_valid) = if x0_eff < 0.0 {
                        (tarp_b_cooler[i], tarp_b_cooler_valid[i])
                    } else {
                        (tarp_b_warmer[i], tarp_b_warmer_valid[i])
                    };
                    if tarp_theta_valid[i] && b_valid {
                        let abs_y = yi.abs();
                        let y2 = yi * yi;
                        let f = y2 * yi * (theta + b * abs_y) - x0_eff;
                        let fp = y2 * (3.0 * theta + 4.0 * b * abs_y);
                        if fp.is_finite() && fp > 0.0 {
                            let candidate = yi - f / fp;
                            if candidate.is_finite() && (candidate < 0.0) == (x0_eff < 0.0) {
                                yi = candidate;
                            }
                        }
                    }
                    y[i] = yi;
                    let value = tarp_flux_value_y(
                        &prepared_interior_convection[i],
                        surface.h_static_w_m2_k,
                        surface.area_m2,
                        yi,
                    );
                    if !value.is_finite() {
                        return None;
                    }
                    q_seed[i] = value;
                }
            }
        }
        let tolerance_rd = INTERIOR_EXCHANGE_TOLERANCE_W;
        let tolerance_rz = INTERIOR_EXCHANGE_CAPACITY_TEMP_TOLERANCE_K;
        let tolerance_ry = INTERIOR_CONVECTION_FLUX_REL_TOLERANCE;
        let mut converged = false;
        let radiation_temps_buf = &mut state.radiation_temps_buf;
        let radiation_delta_buf = &mut state.radiation_delta_buf;
        let radiation_diag_buf = &mut state.radiation_diag_buf;
        let radiation_total_deriv_buf = &mut state.radiation_total_deriv_buf;
        let window_dq_glass_buf = &mut state.window_live_h_buf;
        let window_dq_zone_buf = &mut state.window_dh_surface_buf;
        for iteration in 0..12 {
            for i in 0..n_rad {
                base_temps[i] = state.radiation_reference_temps[i] + surface_sensitivity[i] * z;
            }
            {
                let d_slice = &d;
                let sensitivity_rows = state.temperature_sensitivity.as_chunks::<M>().0;
                let mut i = 0usize;
                while i + 1 < n_rad {
                    let c0 = base_temps[i];
                    let c1 = base_temps[i + 1];
                    let srow0 = &sensitivity_rows[i];
                    let srow1 = &sensitivity_rows[i + 1];
                    let mut t0 = c0;
                    let mut t1 = c1;
                    for j in 0..M {
                        let dj = d_slice[j];
                        t0 += srow0[j] * dj;
                        t1 += srow1[j] * dj;
                    }
                    radiation_temps_buf[i] = t0;
                    radiation_temps_buf[i + 1] = t1;
                    if !t0.is_finite() || !t1.is_finite() {
                        return None;
                    }
                    i += 2;
                }
                if i < n_rad {
                    let srow = &sensitivity_rows[i];
                    let mut t = base_temps[i];
                    for j in 0..M {
                        t += srow[j] * d_slice[j];
                    }
                    radiation_temps_buf[i] = t;
                    if !t.is_finite() {
                        return None;
                    }
                }
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                base_window_temps[slot] =
                    base_ref[window.zone_state_row] + gain_slice[window.zone_state_row] * z;
            }
            rd.fill(0.0);
            {
                for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
                    let start = enclosure.surface_start;
                    let len = enclosure.surface_len;
                    let end = start + len;
                    let coeffs = &state.enclosure_coeffs[enclosure_idx];
                    coeffs.exact_correction_and_row_factors_w_into_slice(
                        &state.radiation_ea[start..end],
                        &state.radiation_linear_h_area[start..end],
                        &radiation_temps_buf[start..end],
                        &mut radiation_delta_buf[..len],
                        &mut radiation_diag_buf[..len],
                        &mut radiation_total_deriv_buf[..len],
                    );
                    for (&index, &value) in state.radiation_corr_index[start..end]
                        .iter()
                        .zip(radiation_delta_buf[..len].iter())
                    {
                        rd[index] = value;
                    }
                }
            }
            if window_count <= t_zone_work.len() {
                fill_window_tzones_const::<M>(
                    &base_window_temps[..window_count],
                    &state.window_zone_sensitivity,
                    &d,
                    &mut t_zone_work[..window_count],
                );
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                let sensitivity_offset = slot * M;
                let zone_sensitivity =
                    &state.window_zone_sensitivity[sensitivity_offset..sensitivity_offset + M];
                let t_zone = if window_count <= t_zone_work.len() {
                    t_zone_work[slot]
                } else {
                    let mut t_zone = base_window_temps[slot];
                    for (&s, &dj) in zone_sensitivity.iter().zip(&d[..M]) {
                        t_zone += s * dj;
                    }
                    t_zone
                };
                let t_glass = radiation_temps_buf[window.radiation_surface_index];
                let delta_t = t_glass - t_zone;
                let (h_live, dh_dt_glass, dh_dt_zone) = state.prepared_window_convection[slot]
                    .h_and_derivatives_w_m2_k_prepared(
                        t_glass,
                        t_zone,
                        pressure_pa,
                        state.window_humidity[slot],
                        state.window_specific_heat[slot],
                        state.window_humidity_factor[slot],
                    );
                let q_w = (h_live - window.h_static_w_m2_k) * window.area_m2 * delta_t;
                rd[state.window_surface_corr_index[slot]] -= q_w;
                rd[state.window_zone_corr_index[slot]] += q_w;
                let q_scale = window.area_m2 * delta_t;
                let q0 = (h_live - window.h_static_w_m2_k) * window.area_m2;
                window_dq_glass_buf[slot] = dh_dt_glass * q_scale + q0;
                window_dq_zone_buf[slot] = dh_dt_zone * q_scale - q0;
            }
            for i in 0..n_tarp {
                let yi = y[i];
                let surface = &surfaces[i];
                let (_, value, derivative) = tarp_flux_and_derivative_y(
                    &prepared_interior_convection[i],
                    surface.h_static_w_m2_k,
                    surface.area_m2,
                    yi,
                );
                if !value.is_finite() || !derivative.is_finite() {
                    return None;
                }
                q[i] = value;
                dqdy[i] = derivative;
            }
            let mut max_ry = 0.0_f64;
            let mut max_q = 0.0_f64;
            for i in 0..n_tarp {
                let yi = y[i];
                let mut x0_i = x0_const[i] + x0_z[i] * z;
                for j in 0..M {
                    x0_i += x0_d[i][j] * d[j];
                }
                x0_work[i] = x0_i;
                let mut residual = yi * yi * yi - x0_i;
                for k in 0..n_tarp {
                    residual += r_port[i][k] * q[k];
                }
                if !residual.is_finite() {
                    return None;
                }
                max_ry = max_ry.max(residual.abs());
                max_q = max_q.max(q[i].abs());
                ry[i] = residual;
            }
            let tolerance_ry = tolerance_ry * (1.0 + max_q);
            let mut max_rd = 0.0_f64;
            for j in 0..M {
                rd[j] -= d[j];
                max_rd = max_rd.max(rd[j].abs());
            }
            let mut zone_temp = base_ref[zone_row] + gain_slice[zone_row] * z;
            for j in 0..M {
                zone_temp += jzd[j] * d[j];
            }
            for i in 0..n_tarp {
                let response = zone_resp[i];
                zone_temp += response * q[i];
            }
            let residual_z = zone_temp - target_c;
            if !residual_z.is_finite() {
                return None;
            }
            if max_rd <= tolerance_rd && max_ry <= tolerance_ry && residual_z.abs() <= tolerance_rz
            {
                converged = true;
                break;
            }
            if iteration == 11 {
                return None;
            }
            for row in &mut jdd {
                row.fill(0.0);
            }
            jdz.fill(0.0);
            {
                let linear_rows = state.radiation_linear_grad.as_chunks::<M>().0;
                for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
                    let start = enclosure.surface_start;
                    let len = enclosure.surface_len;
                    let end = start + len;
                    let sensitivity_rows = state.temperature_sensitivity.as_chunks::<M>().0;
                    jac_vec1.fill(0.0);
                    for k in 0..len {
                        let derivative = radiation_total_deriv_buf[k];
                        let srow = &sensitivity_rows[start + k];
                        add_scaled_fixed::<M>(&mut jac_vec1, derivative, srow);
                    }
                    let mut scalar_first = 0.0_f64;
                    for k in 0..len {
                        scalar_first +=
                            radiation_total_deriv_buf[k] * surface_sensitivity[start + k];
                    }
                    let weight_slice = &state.radiation_radiosity_weight[start..end];
                    let corr_index_slice = &state.radiation_corr_index[start..end];
                    for i in 0..len {
                        let row = corr_index_slice[i];
                        let diag_i = radiation_diag_buf[i];
                        let weight_i = weight_slice[i];
                        let srow = &sensitivity_rows[start + i];
                        let lrow = &linear_rows[start + i];
                        let jrow = &mut jdd[row];
                        update_jdd_row::<M>(jrow, diag_i, srow, weight_i, &jac_vec1, lrow);
                        jdz[row] += diag_i * surface_sensitivity[start + i]
                            + weight_i * scalar_first
                            + rad_linear_scalar[start + i];
                    }
                    let _ = enclosure_idx;
                }
            }
            let sensitivity_rows = state.temperature_sensitivity.as_chunks::<M>().0;
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                let sensitivity_offset = slot * M;
                let zone_sensitivity =
                    &state.window_zone_sensitivity[sensitivity_offset..sensitivity_offset + M];
                let dq_dt_glass = window_dq_glass_buf[slot];
                let dq_dt_zone = window_dq_zone_buf[slot];
                let glass_slice = &sensitivity_rows[window.radiation_surface_index];
                let row_surface = state.window_surface_corr_index[slot];
                let row_zone = state.window_zone_corr_index[slot];
                if row_surface != row_zone {
                    let (low_index, high_index, surface_high) = if row_surface < row_zone {
                        (row_surface, row_zone, false)
                    } else {
                        (row_zone, row_surface, true)
                    };
                    let (head, tail) = jdd.split_at_mut(high_index);
                    let low_row = &mut head[low_index];
                    let high_row = &mut tail[0];
                    let (surface_row, zone_row) = if surface_high {
                        (high_row, low_row)
                    } else {
                        (low_row, high_row)
                    };
                    update_window_jdd_rows::<M>(
                        surface_row,
                        zone_row,
                        dq_dt_glass,
                        glass_slice,
                        dq_dt_zone,
                        zone_sensitivity,
                    );
                } else {
                    for j in 0..M {
                        let dq_dd = dq_dt_glass * glass_slice[j] + dq_dt_zone * zone_sensitivity[j];
                        jdd[row_surface][j] -= dq_dd;
                        jdd[row_surface][j] += dq_dd;
                    }
                }
                let dq_dz = dq_dt_glass * surface_sensitivity[window.radiation_surface_index]
                    + dq_dt_zone * window_gain[slot];
                jdz[state.window_surface_corr_index[slot]] -= dq_dz;
                jdz[state.window_zone_corr_index[slot]] += dq_dz;
            }
            for j in 0..M {
                jdd[j][j] -= 1.0;
            }
            for row in &mut jyy {
                row.fill(0.0);
            }
            for i in 0..n_tarp {
                let yi = y[i];
                for k in 0..n_tarp {
                    jyy[i][k] = r_port[i][k] * dqdy[k];
                }
                jyy[i][i] += 3.0 * yi * yi;
                jzy[i] = zone_resp[i] * dqdy[i];
            }
            if !factor_unpivoted_contiguous::<M>(&mut jdd, 1e-30) {
                return None;
            }
            if n_tarp > 0 && !Self::factor_stride_8(&mut jyy, n_tarp) {
                return None;
            }
            for j in 0..M {
                schur_d0[j] = -rd[j];
                schur_d1[j] = -jdz[j];
            }
            if !solve_unpivoted_pair_contiguous::<M>(&jdd, &mut schur_d0, &mut schur_d1) {
                return None;
            }
            if n_tarp > 0 {
                for i in 0..n_tarp {
                    let mut y0 = -ry[i];
                    let mut y1 = -jyz[i];
                    for j in 0..M {
                        let coefficient = -jyd[i][j];
                        y0 += coefficient * schur_d0[j];
                        y1 += coefficient * schur_d1[j];
                    }
                    schur_y0[i] = y0;
                    schur_y1[i] = y1;
                }
                if !Self::solve_stride_8(&jyy, n_tarp, &mut schur_y0)
                    || !Self::solve_stride_8(&jyy, n_tarp, &mut schur_y1)
                {
                    return None;
                }
            }
            let mut denominator = gain_slice[zone_row];
            let mut rhs_z = -residual_z;
            for j in 0..M {
                denominator += jzd[j] * schur_d1[j];
                rhs_z -= jzd[j] * schur_d0[j];
            }
            for i in 0..n_tarp {
                denominator += jzy[i] * schur_y1[i];
                rhs_z -= jzy[i] * schur_y0[i];
            }
            if !denominator.is_finite() || denominator.abs() < 1.0e-24 {
                return None;
            }
            let z_step = rhs_z / denominator;
            if !z_step.is_finite() {
                return None;
            }
            for j in 0..M {
                let step = schur_d0[j] + schur_d1[j] * z_step;
                if !step.is_finite() {
                    return None;
                }
                d[j] += step;
            }
            for i in 0..n_tarp {
                let step = schur_y0[i] + schur_y1[i] * z_step;
                if !step.is_finite() {
                    return None;
                }
                y[i] += step;
            }
            z += z_step;
        }
        if !converged {
            return None;
        }
        new_d[..M].copy_from_slice(&d);
        state.correction_d[..M].copy_from_slice(&d);
        state.correction_next_d[..M].copy_from_slice(&d);
        state.correction_prev_d[..M].copy_from_slice(&d);
        interior_convection_flux_buf[..n_tarp].copy_from_slice(&q[..n_tarp]);
        interior_convection_newton_x_buf[..n_tarp].copy_from_slice(&y[..n_tarp]);
        interior_convection_newton_prev_x0_buf[..n_tarp].copy_from_slice(&x0_work[..n_tarp]);
        interior_convection_x0_buf[..n_tarp].copy_from_slice(&x0_work[..n_tarp]);
        trial_u.copy_from(background);
        {
            let trial_slice = trial_u.as_mut_slice();
            trial_slice[zone_col] = z;
            for j in 0..M {
                trial_slice[state.correction_columns[j]] += d[j];
            }
            let dest = interior_convection_base_next.as_mut_slice();
            let rows = &state.needed_rows[..];
            for (local, &row) in rows.iter().enumerate() {
                let mut value = base_ref[row] + gain_slice[row] * z;
                let response = &state.correction_responses[local * M..(local + 1) * M];
                for j in 0..M {
                    value += response[j] * d[j];
                }
                dest[row] = value;
            }
        }
        Some(z)
    }

    /// Solves the combined nonlinear interior-exchange ideal-capacity fold.
    ///
    /// With no radiation/window configuration this dispatches to the
    /// TARP-only fold unchanged. Otherwise it solves for the pre-transfer zone
    /// sensible input whose fully corrected step lands the zone on `target_c`.
    /// Returns `(pre_transfer_zone_input, fluxes_ready)`; `fluxes_ready` is
    /// always false. Integrate replays the cached correction only when every
    /// replay key matches and otherwise re-evaluates it on the final input.
    pub(in crate::thermal_solver) fn interior_exchange_capacity_share(
        &mut self,
        zone: ZoneId,
        target_c: f64,
        total: f64,
        coupled: bool,
    ) -> Result<(f64, bool), HaresError> {
        if !self.config.interior_exchange.is_active() {
            return self
                .interior_convection_capacity_share(zone, total, coupled)
                .map_err(|err| HaresError::Envelope(err.to_string()));
        }
        if !interior_exchange_target_is_physical(target_c) {
            return Ok((total, false));
        }
        let Some(&zone_row) = self.wiring.zone_state_indices.get(&zone) else {
            return Ok((total, false));
        };
        let Some(&zone_col) = self.wiring.zone_sensible_input_indices.get(&zone) else {
            return Ok((total, false));
        };
        let actual_coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        self.interior_convection_base_next_ref
            .copy_from(self.solve_scratch.tail_rhs());
        if actual_coupled {
            self.interior_convection_zone_gain
                .copy_from_slice(self.solve_scratch.gain().as_slice());
        } else {
            let Self {
                config,
                model,
                active_flow_model,
                interior_convection_zone_gain,
                ..
            } = self;
            let active_model = match *active_flow_model {
                Some(idx) => &config.ventilation.flow_models[idx].model,
                None => model,
            };
            let gain_column = active_model.b_eff().column(zone_col);
            for row in 0..interior_convection_zone_gain.len() {
                interior_convection_zone_gain[row] = gain_column[row];
            }
        }
        let gain = self.interior_convection_zone_gain[zone_row];
        if !(gain.is_finite() && gain > 0.0) {
            return Err(HaresError::Envelope(format!(
                "interior exchange capacity fold: zone input gain is not finite positive ({gain})"
            )));
        }
        self.build_interior_exchange_operator()?;

        let mut background =
            std::mem::take(&mut self.interior_exchange_state.capacity_background_u);
        background.copy_from(&self.ideal_background_buf);
        let mut trial_u = std::mem::take(&mut self.interior_exchange_state.capacity_trial_u);
        let mut base_temps = std::mem::take(&mut self.interior_exchange_state.radiation_base_temps);
        let mut base_window_temps =
            std::mem::take(&mut self.interior_exchange_state.window_base_zone_temps);
        let mut warm_d = std::mem::take(&mut self.interior_exchange_state.warm_d);
        let mut new_d = std::mem::take(&mut self.interior_exchange_state.new_d);
        let mut surface_sensitivity = std::mem::take(
            &mut self
                .interior_exchange_state
                .capacity_surface_sensitivity_buf,
        );
        let mut window_gain =
            std::mem::take(&mut self.interior_exchange_state.capacity_window_gain_buf);
        let mut dd_dz = std::mem::take(&mut self.interior_exchange_state.capacity_dd_dz_buf);
        let mut u_deriv = std::mem::take(&mut self.interior_exchange_state.capacity_u_deriv_buf);
        let mut row_deriv =
            std::mem::take(&mut self.interior_exchange_state.capacity_row_deriv_buf);
        let mut x0_deriv = std::mem::take(&mut self.interior_exchange_state.capacity_x0_deriv_buf);
        let m = self.interior_exchange_state.correction_columns.len();
        {
            let state = &mut self.interior_exchange_state;
            let zero_u = &mut state.zero_zone_u;
            zero_u.copy_from(&background);
            zero_u[zone_col] = 0.0;
            let zero_u_slice = zero_u.as_slice();
            let base_ref_slice = self.interior_convection_base_next_ref.as_slice();
            let n_inputs = zero_u_slice.len();
            for (surface_idx, surface) in self
                .config
                .interior_exchange
                .radiation_surfaces
                .iter()
                .enumerate()
            {
                let mut t = surface.r_th_k_w * zero_u_slice[surface.input_col];
                for &(col, weight) in &state.radiation_direct_terms[surface_idx] {
                    t += weight * zero_u_slice[col];
                }
                let mut sensitivity =
                    state.radiation_direct_weights[surface_idx * n_inputs + zone_col];
                for &(row, weight) in &surface.temp_from_state {
                    t += weight * base_ref_slice[row];
                    sensitivity += weight * self.interior_convection_zone_gain[row];
                }
                state.radiation_reference_temps[surface_idx] = t;
                state.zone_input_surface_sensitivity[surface_idx] = sensitivity;
                surface_sensitivity[surface_idx] = sensitivity;
            }
            let window_count = self.config.interior_exchange.window_surfaces.len();
            for slot in 0..window_count {
                let row = self.config.interior_exchange.window_surfaces[slot].zone_state_row;
                window_gain[slot] = self.interior_convection_zone_gain[row];
            }
            let tarp_count = self.config.interior_convection_surfaces.len();
            let zero_u = &state.zero_zone_u;
            let zero_u_slice = zero_u.as_slice();
            let base_ref = self.interior_convection_base_next_ref.as_slice();
            let gain_slice = self.interior_convection_zone_gain.as_slice();
            let tarp_direct_weight_corr = &state.tarp_direct_weight_corr;
            let convection_state_terms = &state.convection_state_terms;
            let correction_responses = &state.correction_responses;
            let row_local = &state.row_local;
            let capacity_tarp_x0_d = &mut state.capacity_tarp_x0_d;
            for i in 0..tarp_count {
                let surface = &self.config.interior_convection_surfaces[i];
                let mut constant = surface.r_th_k_w * zero_u_slice[surface.surface_input_col];
                for &(col, weight) in &state.convection_direct_terms[i] {
                    constant += weight * zero_u_slice[col];
                }
                for &(local, weight) in &convection_state_terms[i] {
                    let row = state.needed_rows[local];
                    constant += weight * base_ref[row];
                }
                state.capacity_tarp_x0_const[i] = constant - base_ref[surface.zone_state_row];
                let mut z_coefficient = state.convection_direct_weights[i * n_inputs + zone_col];
                for &(local, weight) in &convection_state_terms[i] {
                    let row = state.needed_rows[local];
                    z_coefficient += weight * gain_slice[row];
                }
                z_coefficient -= gain_slice[surface.zone_state_row];
                state.capacity_tarp_x0_z[i] = z_coefficient;
                let out = &mut capacity_tarp_x0_d[i * m..(i + 1) * m];
                out.copy_from_slice(&tarp_direct_weight_corr[i * m..(i + 1) * m]);
                for &(local, weight) in &convection_state_terms[i] {
                    let response = &correction_responses[local * m..(local + 1) * m];
                    add_scaled_response(out, response, weight, m);
                }
                let zone_local = row_local[surface.zone_state_row];
                let zone_response = &correction_responses[zone_local * m..(zone_local + 1) * m];
                subtract_response(out, zone_response, m);
            }
        }
        let mut have_warm_start = false;
        let mut tarp_warm_start = false;
        let mut last_eval_z: Option<f64> = None;
        let mut evaluation_error: Option<HaresError> = None;
        let joint_zone_input = self.try_capacity_joint_newton(
            zone_row,
            zone_col,
            target_c,
            total,
            &background,
            &surface_sensitivity,
            &window_gain,
            &mut new_d,
            &mut base_temps,
            &mut base_window_temps,
            &mut trial_u,
        );
        let result = if let Some(zone_input) = joint_zone_input {
            last_eval_z = Some(zone_input);
            Ok(zone_input)
        } else {
            let mut evaluate = |z: f64| -> Result<(f64, Option<f64>), HaresError> {
                for (slot, (&reference, &sensitivity)) in base_temps.iter_mut().zip(
                    self.interior_exchange_state
                        .radiation_reference_temps
                        .iter()
                        .zip(
                            self.interior_exchange_state
                                .zone_input_surface_sensitivity
                                .iter(),
                        ),
                ) {
                    *slot = reference + sensitivity * z;
                }
                let reference = self.interior_convection_base_next_ref.as_slice();
                let gain = self.interior_convection_zone_gain.as_slice();
                for (slot, window) in self
                    .config
                    .interior_exchange
                    .window_surfaces
                    .iter()
                    .enumerate()
                {
                    base_window_temps[slot] =
                        reference[window.zone_state_row] + gain[window.zone_state_row] * z;
                }
                let derivative_valid = {
                    let state = &mut self.interior_exchange_state;
                    let exchange = &self.config.interior_exchange;
                    let warm = have_warm_start.then_some(&warm_d[..m]);
                    let valid = state.run_fixpoint_capacity(
                        exchange,
                        &base_temps,
                        &base_window_temps,
                        warm,
                        &mut dd_dz,
                        &surface_sensitivity,
                        &window_gain,
                    )?;
                    new_d[..m].copy_from_slice(&state.correction_d[..m]);
                    valid
                };

                trial_u.copy_from(&background);
                trial_u.as_mut_slice()[zone_col] = z;
                {
                    let state = &self.interior_exchange_state;
                    let trial_slice = trial_u.as_mut_slice();
                    for (&column, &delta) in state.correction_columns[..m].iter().zip(&new_d[..m]) {
                        trial_slice[column] += delta;
                    }
                    let reference = self.interior_convection_base_next_ref.as_slice();
                    let gain = self.interior_convection_zone_gain.as_slice();
                    let rows = state.needed_rows();
                    let dest = self.interior_convection_base_next.as_mut_slice();
                    let deltas = &new_d[..m];
                    for (local, &row) in rows.iter().enumerate() {
                        let mut value = reference[row] + gain[row] * z;
                        let response = &state.correction_responses[local * m..(local + 1) * m];
                        for (&coefficient, &delta) in response.iter().zip(deltas) {
                            value += coefficient * delta;
                        }
                        dest[row] = value;
                    }
                }
                let final_zone_temp = if self.config.interior_convection_surfaces.is_empty() {
                    self.interior_convection_base_next[zone_row]
                } else {
                    self.interior_convection_surface_fluxes_with_warm(&trial_u, tarp_warm_start)
                        .map_err(|err| HaresError::Envelope(err.to_string()))?;
                    tarp_warm_start = true;
                    let mut zone_temp = self.interior_convection_base_next[zone_row];
                    for i in 0..self.config.interior_convection_surfaces.len() {
                        zone_temp += self.interior_convection_zone_response(i, zone_row)
                            * self.interior_convection_flux_buf[i];
                    }
                    zone_temp
                };
                let mut zone_derivative = None;
                if derivative_valid {
                    {
                        let state = &self.interior_exchange_state;
                        let rows = state.needed_rows();
                        u_deriv.fill(0.0);
                        u_deriv[zone_col] = 1.0;
                        for j in 0..m {
                            u_deriv[state.correction_columns[j]] += dd_dz[j];
                        }
                        let gain_slice = self.interior_convection_zone_gain.as_slice();
                        let dd_dz_slice = &dd_dz[..m];
                        for (local, &row) in rows.iter().enumerate() {
                            let mut value = gain_slice[row];
                            let response = &state.correction_responses[local * m..(local + 1) * m];
                            for (&coefficient, &derivative) in response.iter().zip(dd_dz_slice) {
                                value += coefficient * derivative;
                            }
                            row_deriv[local] = value;
                        }
                        let row_local = state.row_local_basis();
                        let base_zone_derivative = row_deriv[row_local[zone_row]];
                        if self.config.interior_convection_surfaces.is_empty() {
                            zone_derivative = Some(base_zone_derivative);
                        } else {
                            for (i, surface) in
                                self.config.interior_convection_surfaces.iter().enumerate()
                            {
                                let mut t_deriv =
                                    surface.r_th_k_w * u_deriv[surface.surface_input_col];
                                for &(row, weight) in &surface.temp_from_state {
                                    t_deriv += weight * row_deriv[row_local[row]];
                                }
                                for &(col, weight) in &surface.temp_from_ext {
                                    t_deriv += weight * u_deriv[col];
                                }
                                for &(col, weight) in &surface.cross_surface_inputs {
                                    t_deriv += weight * u_deriv[col];
                                }
                                x0_deriv[i] =
                                    t_deriv - row_deriv[row_local[surface.zone_state_row]];
                            }
                            if let Some(tarp_derivative) =
                                self.interior_convection_tarp_zone_derivative(zone_row, &x0_deriv)
                            {
                                zone_derivative = Some(base_zone_derivative + tarp_derivative);
                            }
                        }
                    }
                }
                std::mem::swap(&mut warm_d, &mut new_d);
                have_warm_start = true;
                tarp_warm_start = true;
                last_eval_z = Some(z);
                Ok((final_zone_temp, zone_derivative))
            };
            solve_interior_exchange_capacity_root(
                target_c,
                total,
                gain,
                &mut evaluation_error,
                &mut evaluate,
            )
        };
        let result = {
            if let Some(err) = evaluation_error {
                Err(err)
            } else {
                result
            }
        };
        if let Ok(zone_input) = result {
            let n_tarp = self.interior_convection_flux_buf.len();
            if last_eval_z == Some(zone_input)
                && n_tarp <= self.interior_exchange_state.capacity_cache_flux.len()
            {
                let capacity_generation = self.woodbury_scratch.coupling_generation();
                let state = &mut self.interior_exchange_state;
                state.capacity_cache_raw_u.copy_from(&background);
                state.capacity_cache_raw_u[zone_col] = zone_input;
                state.capacity_cache_d[..m].copy_from_slice(&state.correction_d[..m]);
                state.capacity_cache_flux[..n_tarp]
                    .copy_from_slice(&self.interior_convection_flux_buf[..n_tarp]);
                state.capacity_cache_pressure_pa = state.pressure_pa;
                state
                    .capacity_cache_humidity
                    .copy_from_slice(&state.window_humidity);
                state.capacity_cache_coupling_generation = capacity_generation;
                state.capacity_cache_model = self.active_flow_model;
                state.capacity_cache_valid = true;
            } else {
                self.interior_exchange_state.capacity_cache_valid = false;
            }
        }
        self.interior_exchange_state.capacity_background_u = background;
        self.interior_exchange_state.capacity_trial_u = trial_u;
        self.interior_exchange_state.radiation_base_temps = base_temps;
        self.interior_exchange_state.window_base_zone_temps = base_window_temps;
        self.interior_exchange_state.warm_d = warm_d;
        self.interior_exchange_state.new_d = new_d;
        self.interior_exchange_state
            .capacity_surface_sensitivity_buf = surface_sensitivity;
        self.interior_exchange_state.capacity_window_gain_buf = window_gain;
        self.interior_exchange_state.capacity_dd_dz_buf = dd_dz;
        self.interior_exchange_state.capacity_u_deriv_buf = u_deriv;
        self.interior_exchange_state.capacity_row_deriv_buf = row_deriv;
        self.interior_exchange_state.capacity_x0_deriv_buf = x0_deriv;
        result.map(|zone_input| (zone_input, false))
    }
}
