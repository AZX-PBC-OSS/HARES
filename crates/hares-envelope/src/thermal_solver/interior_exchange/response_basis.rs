use super::*;

#[inline]
pub(in crate::thermal_solver) fn radiation_direct_input_weight(
    surface: &super::super::config::InteriorRadiationSurface,
    col: usize,
) -> f64 {
    let mut weight = if surface.input_col == col {
        surface.r_th_k_w
    } else {
        0.0
    };
    for &(candidate, w) in &surface.temp_from_ext {
        if candidate == col {
            weight += w;
        }
    }
    for &(candidate, w) in &surface.cross_surface_inputs {
        if candidate == col {
            weight += w;
        }
    }
    weight
}

#[inline]
pub(in crate::thermal_solver) fn radiation_direct_temperature_from_input(
    surface: &super::super::config::InteriorRadiationSurface,
    u_slice: &[f64],
) -> f64 {
    let mut t = surface.r_th_k_w * u_slice[surface.input_col];
    for &(col, weight) in &surface.temp_from_ext {
        t += weight * u_slice[col];
    }
    for &(col, weight) in &surface.cross_surface_inputs {
        t += weight * u_slice[col];
    }
    t
}

#[inline]
pub(in crate::thermal_solver) fn convection_direct_input_weight(
    surface: &super::super::config::InteriorConvectionSurface,
    col: usize,
) -> f64 {
    let mut weight = if surface.surface_input_col == col {
        surface.r_th_k_w
    } else {
        0.0
    };
    for &(candidate, w) in &surface.temp_from_ext {
        if candidate == col {
            weight += w;
        }
    }
    for &(candidate, w) in &surface.cross_surface_inputs {
        if candidate == col {
            weight += w;
        }
    }
    weight
}

#[inline]
pub(in crate::thermal_solver) fn convection_direct_temperature_from_input(
    surface: &super::super::config::InteriorConvectionSurface,
    u_slice: &[f64],
) -> f64 {
    let mut t = surface.r_th_k_w * u_slice[surface.surface_input_col];
    for &(col, weight) in &surface.temp_from_ext {
        t += weight * u_slice[col];
    }
    for &(col, weight) in &surface.cross_surface_inputs {
        t += weight * u_slice[col];
    }
    t
}

pub(in crate::thermal_solver) fn reconstruct_surface_temp_rows(
    surface: &super::super::config::InteriorRadiationSurface,
    base_state_rows: &[f64],
    row_local: &[usize],
    u: &DVector<f64>,
) -> f64 {
    let u_slice = u.as_slice();
    let mut t = surface.r_th_k_w * u_slice[surface.input_col];
    for entry in &surface.temp_from_state {
        t += entry.1 * base_state_rows[row_local[entry.0]];
    }
    for entry in &surface.temp_from_ext {
        t += entry.1 * u_slice[entry.0];
    }
    for entry in &surface.cross_surface_inputs {
        t += entry.1 * u_slice[entry.0];
    }
    t
}

/// Builds the static projection basis for one model variant from its
/// effective input matrix and precomputed TARP surface transfer responses.
pub(in crate::thermal_solver) fn build_exchange_model_basis(
    config: &ThermalSolverConfig,
    state: &InteriorExchangeState,
    model: &StateSpaceModel,
    response_d: &[DVector<f64>],
) -> ExchangeModelBasis {
    let m = state.correction_columns.len();
    let row_count = state.needed_rows.len();
    let n_inputs = model.input_dim();
    let nrows = model.state_dim();
    let b_slice = model.b_eff().as_slice();
    let b = |row: usize, col: usize| b_slice[col * nrows + row];
    let correction_raw: Vec<f64> = (0..row_count * m)
        .map(|idx| {
            let local = idx / m;
            let j = idx % m;
            b(state.needed_rows[local], state.correction_columns[j])
        })
        .collect();
    let n_tarp = config.interior_convection_surfaces.len();
    let mut tarp_raw_rows = vec![0.0_f64; row_count * n_tarp];
    for (j, response) in response_d.iter().enumerate().take(n_tarp) {
        let raw = response.as_slice();
        for (local, &row) in state.needed_rows.iter().enumerate() {
            tarp_raw_rows[local * n_tarp + j] = raw[row];
        }
    }
    let n_surface = config.interior_exchange.radiation_surfaces.len();
    let mut temp_sens_raw = vec![0.0_f64; n_surface * m];
    let mut temp_sens_u = vec![0.0_f64; n_surface * n_inputs];
    for surface_idx in 0..n_surface {
        for j in 0..m {
            let mut value = state.surface_direct_weight[surface_idx * m + j];
            for &(local, weight) in &state.radiation_state_terms[surface_idx] {
                value += weight * correction_raw[local * m + j];
            }
            temp_sens_raw[surface_idx * m + j] = value;
        }
        for col in 0..n_inputs {
            let mut value = 0.0_f64;
            for &(local, weight) in &state.radiation_state_terms[surface_idx] {
                let row = state.needed_rows[local];
                value += weight * b(row, col);
            }
            temp_sens_u[surface_idx * n_inputs + col] = value;
        }
    }
    let n_window = config.interior_exchange.window_surfaces.len();
    let mut window_sens_raw = vec![0.0_f64; n_window * m];
    let mut window_sens_u = vec![0.0_f64; n_window * n_inputs];
    for slot in 0..n_window {
        let zone_local = state.window_zone_local[slot];
        let zone_row = config.interior_exchange.window_surfaces[slot].zone_state_row;
        for j in 0..m {
            window_sens_raw[slot * m + j] = correction_raw[zone_local * m + j];
        }
        for col in 0..n_inputs {
            window_sens_u[slot * n_inputs + col] = b(zone_row, col);
        }
    }
    let mut r_port_raw = vec![0.0_f64; n_tarp * n_tarp];
    let mut r_port_u = vec![0.0_f64; n_tarp * n_inputs];
    for i in 0..n_tarp {
        let surface = &config.interior_convection_surfaces[i];
        let zone_local = state.row_local[surface.zone_state_row];
        for j in 0..n_tarp {
            let mut value = tarp_raw_rows[zone_local * n_tarp + j];
            for &(local, weight) in &state.convection_state_terms[i] {
                value -= weight * tarp_raw_rows[local * n_tarp + j];
            }
            r_port_raw[i * n_tarp + j] = value;
        }
        for col in 0..n_inputs {
            let mut value = b(surface.zone_state_row, col);
            for &(local, weight) in &state.convection_state_terms[i] {
                let row = state.needed_rows[local];
                value -= weight * b(row, col);
            }
            r_port_u[i * n_inputs + col] = value;
        }
    }
    ExchangeModelBasis {
        correction_raw,
        tarp_raw_rows,
        temp_sens_raw,
        temp_sens_u,
        window_sens_raw,
        window_sens_u,
        r_port_raw,
        r_port_u,
    }
}
