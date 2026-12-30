use super::*;
use super::{linear_algebra::*, response_basis::*};

#[inline(always)]
fn fill_fixpoint_temps_const<const M: usize>(
    base: &[f64],
    sensitivity: &[f64],
    d: &[f64],
    temps: &mut [f64],
) -> bool {
    let d_arr: &[f64; M] = d[..M].try_into().expect("fixed point dimension");
    let rows = sensitivity.as_chunks::<M>().0;
    let n = base.len().min(rows.len()).min(temps.len());
    let mut finite = true;
    let (base_pairs, base_tail) = base[..n].as_chunks::<2>();
    let (row_pairs, row_tail) = rows[..n].as_chunks::<2>();
    let (temp_pairs, temp_tail) = temps[..n].as_chunks_mut::<2>();
    for ((&base_pair, row_pair), temp_pair) in base_pairs
        .iter()
        .zip(row_pairs.iter())
        .zip(temp_pairs.iter_mut())
    {
        let (t0, t1) = pair_dot_const(
            base_pair[0],
            &row_pair[0],
            base_pair[1],
            &row_pair[1],
            d_arr,
        );
        temp_pair[0] = t0;
        temp_pair[1] = t1;
        finite &= t0.is_finite() & t1.is_finite();
    }
    if let (Some(&base_value), Some(row), Some(slot)) =
        (base_tail.first(), row_tail.first(), temp_tail.first_mut())
    {
        let mut t = base_value;
        for j in 0..M {
            t += row[j] * d_arr[j];
        }
        *slot = t;
        finite &= t.is_finite();
    }
    finite
}

impl InteriorExchangeState {
    pub(in crate::thermal_solver) fn invalidate_operator_cache(&mut self) {
        self.operator_valid = false;
    }

    pub(in crate::thermal_solver) fn invalidate_capacity_cache(&mut self) {
        self.capacity_cache_valid = false;
    }

    pub(in crate::thermal_solver) fn new(
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        n_states: usize,
        n_inputs: usize,
        zone_state_rows: &[usize],
    ) -> Result<Self, ThermalSolverError> {
        let initial_pressure_pa = env.weather.pressure_pa();
        let exchange = &config.interior_exchange;
        if !exchange.window_surfaces.is_empty() {
            super::projection::validate_window_pressure(initial_pressure_pa)
                .map_err(|err| ThermalSolverError::Configuration(err.to_string()))?;
        }
        let mut needed_rows = Vec::new();
        let mut row_local = vec![usize::MAX; n_states];
        let mut add_row = |row: usize| {
            if row < n_states && row_local[row] == usize::MAX {
                row_local[row] = needed_rows.len();
                needed_rows.push(row);
            }
        };
        for surface in &exchange.radiation_surfaces {
            for &(row, _) in &surface.temp_from_state {
                add_row(row);
            }
        }
        for surface in &config.interior_convection_surfaces {
            for &(row, _) in &surface.temp_from_state {
                add_row(row);
            }
            add_row(surface.zone_state_row);
        }
        for window in &exchange.window_surfaces {
            add_row(window.zone_state_row);
        }
        for &row in zone_state_rows {
            add_row(row);
        }
        if !exchange.is_active() {
            return Ok(Self {
                correction_columns: Vec::new(),
                radiation_corr_index: Vec::new(),
                window_surface_corr_index: Vec::new(),
                window_zone_corr_index: Vec::new(),
                surface_direct_weight: Vec::new(),
                radiation_direct_weights: Vec::new(),
                convection_direct_weights: Vec::new(),
                radiation_direct_terms: Vec::new(),
                convection_direct_terms: Vec::new(),
                correction_responses: Vec::new(),
                temperature_sensitivity: Vec::new(),
                window_zone_sensitivity: Vec::new(),
                correction_d: Vec::new(),
                correction_next_d: Vec::new(),
                correction_prev_d: Vec::new(),
                enclosure_coeffs: Vec::new(),
                radiation_temps_buf: Vec::new(),
                radiation_delta_buf: Vec::new(),
                radiation_diag_buf: Vec::new(),
                radiation_total_deriv_buf: Vec::new(),
                radiation_reference_temps: Vec::new(),
                radiation_base_temps: Vec::new(),
                radiation_ea: Vec::new(),
                radiation_ea_weight: Vec::new(),
                radiation_radiosity_weight: Vec::new(),
                radiation_linear_h_area: Vec::new(),
                radiation_linear_grad: Vec::new(),
                window_base_zone_temps: Vec::new(),
                zone_input_surface_sensitivity: Vec::new(),
                zero_zone_u: DVector::zeros(0),
                capacity_background_u: DVector::zeros(0),
                capacity_trial_u: DVector::zeros(0),
                step_base_state: DVector::zeros(0),
                prepared_window_convection: Vec::new(),
                window_humidity: Vec::new(),
                window_specific_heat: Vec::new(),
                window_humidity_factor: Vec::new(),
                initial_window_humidity: Vec::new(),
                initial_window_specific_heat: Vec::new(),
                initial_window_humidity_factor: Vec::new(),
                environment_save_window_humidity: Vec::new(),
                window_live_h_buf: Vec::new(),
                window_dh_surface_buf: Vec::new(),
                window_dh_air_buf: Vec::new(),
                pressure_pa: initial_pressure_pa,
                initial_pressure_pa,
                environment_save_pressure_pa: initial_pressure_pa,
                capacity_cache_valid: false,
                capacity_cache_raw_u: DVector::zeros(0),
                capacity_cache_d: Vec::new(),
                capacity_cache_flux: Vec::new(),
                capacity_cache_pressure_pa: initial_pressure_pa,
                capacity_cache_humidity: Vec::new(),
                capacity_cache_coupling_generation: 0,
                capacity_cache_model: None,
                model_bases: Vec::new(),
                coupling_raw_states_buf: Vec::new(),
                coupling_dq_buf: Vec::new(),
                coupling_u_rows_buf: Vec::new(),
                coupling_input_cols_buf: Vec::new(),
                correction_dq_buf: Vec::new(),
                needed_rows,
                row_local,
                zone_local_rows: Vec::new(),
                radiation_state_terms: Vec::new(),
                convection_state_terms: Vec::new(),
                window_zone_local: Vec::new(),
                tarp_direct_weight_corr: Vec::new(),
                warm_d: Vec::new(),
                new_d: Vec::new(),
                fixpoint_jac_buf: Vec::new(),
                fixpoint_jac_factor_buf: Vec::new(),
                fixpoint_z_rhs_buf: Vec::new(),
                fixpoint_rhs_buf: Vec::new(),
                fixpoint_step_buf: Vec::new(),
                fixpoint_prev_f_buf: Vec::new(),
                fixpoint_pivot_buf: Vec::new(),
                operator_valid: false,
                operator_model: None,
                operator_coupling_generation: 0,
                operator_coupled: false,
                operator_version: 0,
                fixpoint_memos: Vec::new(),
                fixpoint_memo_next: 0,
                capacity_surface_sensitivity_buf: Vec::new(),
                capacity_window_gain_buf: Vec::new(),
                capacity_dd_dz_buf: Vec::new(),
                capacity_u_deriv_buf: Vec::new(),
                capacity_row_deriv_buf: Vec::new(),
                capacity_x0_deriv_buf: Vec::new(),
                capacity_tarp_x0_const: Vec::new(),
                capacity_tarp_x0_z: Vec::new(),
                capacity_tarp_x0_d: Vec::new(),
                multi_zone_response_rows: Vec::new(),
                multi_zone_correction_coeff: Vec::new(),
                multi_zone_dd_dz: Vec::new(),
                multi_zone_dx0_dz: Vec::new(),
                multi_zone_tarp_dq_dz: Vec::new(),
                multi_zone_state_rows: Vec::new(),
                multi_zone_jac: Vec::new(),
            });
        }

        let mut correction_columns: Vec<usize> = Vec::new();
        let mut corr_index_by_col = std::collections::HashMap::new();
        let mut radiation_corr_index = Vec::with_capacity(exchange.radiation_surfaces.len());
        for surface in &exchange.radiation_surfaces {
            if correction_columns.contains(&surface.input_col) {
                return Err(ThermalSolverError::Configuration(format!(
                    "duplicate interior radiation surface input column {}",
                    surface.input_col
                )));
            }
            let col_idx = correction_columns.len();
            correction_columns.push(surface.input_col);
            corr_index_by_col.insert(surface.input_col, col_idx);
            radiation_corr_index.push(col_idx);
        }
        let mut window_surface_corr_index = Vec::with_capacity(exchange.window_surfaces.len());
        for (idx, window) in exchange.window_surfaces.iter().enumerate() {
            let corr_idx = *corr_index_by_col
                .get(&window.surface_input_col)
                .ok_or_else(|| {
                    ThermalSolverError::Configuration(format!(
                        "window interior convection surface {idx} input column {} is not a \
                     radiation surface column",
                        window.surface_input_col
                    ))
                })?;
            window_surface_corr_index.push(corr_idx);
        }
        let mut window_zone_corr_index = Vec::with_capacity(exchange.window_surfaces.len());
        for window in &exchange.window_surfaces {
            let corr_idx = if let Some(&col_idx) = corr_index_by_col.get(&window.zone_input_col) {
                col_idx
            } else {
                let col_idx = correction_columns.len();
                correction_columns.push(window.zone_input_col);
                corr_index_by_col.insert(window.zone_input_col, col_idx);
                col_idx
            };
            window_zone_corr_index.push(corr_idx);
        }

        let m = correction_columns.len();
        let n_surface = exchange.radiation_surfaces.len();
        let row_count = needed_rows.len();
        let mut seen_zone_locals = vec![false; row_count];
        let mut zone_local_rows = Vec::with_capacity(zone_state_rows.len());
        for &row in zone_state_rows {
            let local = row_local.get(row).copied().unwrap_or(usize::MAX);
            if local != usize::MAX && !seen_zone_locals[local] {
                seen_zone_locals[local] = true;
                zone_local_rows.push(local);
            }
        }
        let mut surface_direct_weight = vec![0.0_f64; n_surface * m];
        for (i, surface) in exchange.radiation_surfaces.iter().enumerate() {
            for (j, &col) in correction_columns.iter().enumerate() {
                let mut weight = if surface.input_col == col {
                    surface.r_th_k_w
                } else {
                    0.0
                };
                for &(candidate, w) in surface
                    .temp_from_ext
                    .iter()
                    .chain(&surface.cross_surface_inputs)
                {
                    if candidate == col {
                        weight += w;
                    }
                }
                surface_direct_weight[i * m + j] = weight;
            }
        }

        let geometry: Vec<crate::longwave_radiation::InteriorSurface> = exchange
            .radiation_surfaces
            .iter()
            .map(|surface| crate::longwave_radiation::InteriorSurface {
                area_m2: surface.area_m2,
                emissivity: surface.emissivity,
            })
            .collect();
        let enclosure_coeffs: Vec<crate::longwave_radiation::ScriptFCoefficients> = exchange
            .radiation_enclosures
            .iter()
            .map(|enclosure| {
                let start = enclosure.surface_start;
                let end = start + enclosure.surface_len;
                crate::longwave_radiation::ScriptFCoefficients::compute(&geometry[start..end])
            })
            .collect();
        let max_enclosure_surfaces = exchange
            .radiation_enclosures
            .iter()
            .map(|enclosure| enclosure.surface_len)
            .max()
            .unwrap_or(0);
        let n_window = exchange.window_surfaces.len();
        let prepared_window_convection: Vec<WindowInteriorConvectionPrepared> = exchange
            .window_surfaces
            .iter()
            .map(|window| WindowInteriorConvectionPrepared::new(window.height_m, window.tilt_deg))
            .collect();
        let radiation_ea: Vec<f64> = exchange
            .radiation_surfaces
            .iter()
            .map(|surface| surface.area_m2 * surface.emissivity)
            .collect();
        let radiation_linear_h_area: Vec<f64> = exchange
            .radiation_surfaces
            .iter()
            .map(|surface| {
                crate::longwave_radiation::linearised_h_r(
                    surface.emissivity,
                    STAR_MESH_REFERENCE_TEMP_C,
                ) * surface.area_m2
            })
            .collect();
        let mut radiation_ea_weight = vec![0.0_f64; n_surface];
        let mut radiation_radiosity_weight = vec![0.0_f64; n_surface];
        for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
            let coeffs = &enclosure_coeffs[enclosure_idx];
            let total_ea = coeffs.total_ea();
            let weights = coeffs.radiosity_weights();
            for i in 0..enclosure.surface_len {
                let idx = enclosure.surface_start + i;
                if total_ea > 0.0 {
                    radiation_ea_weight[idx] = radiation_ea[idx] / total_ea;
                }
                radiation_radiosity_weight[idx] = weights[i];
            }
        }
        let initial_window_humidity: Vec<f64> = exchange
            .window_surfaces
            .iter()
            .map(|window| {
                env.zones
                    .iter()
                    .find(|zone| zone.id == window.zone_id)
                    .map(|zone| zone.humidity_ratio)
                    .ok_or_else(|| {
                        ThermalSolverError::Configuration(format!(
                            "window interior convection zone {:?} is missing from the environment",
                            window.zone_id
                        ))
                    })
                    .and_then(|humidity_ratio| {
                        super::projection::validate_window_humidity(window.zone_id, humidity_ratio)
                            .map_err(|err| ThermalSolverError::Configuration(err.to_string()))?;
                        Ok(humidity_ratio)
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (initial_window_specific_heat, initial_window_humidity_factor): (Vec<f64>, Vec<f64>) =
            initial_window_humidity
                .iter()
                .map(|&humidity| WindowInteriorConvectionPrepared::runtime_constants(humidity))
                .unzip();
        let radiation_state_terms: Vec<Vec<(usize, f64)>> = exchange
            .radiation_surfaces
            .iter()
            .map(|surface| {
                surface
                    .temp_from_state
                    .iter()
                    .map(|&(row, weight)| (row_local[row], weight))
                    .collect()
            })
            .collect();
        let convection_state_terms: Vec<Vec<(usize, f64)>> = config
            .interior_convection_surfaces
            .iter()
            .map(|surface| {
                surface
                    .temp_from_state
                    .iter()
                    .map(|&(row, weight)| (row_local[row], weight))
                    .collect()
            })
            .collect();
        let window_zone_local: Vec<usize> = exchange
            .window_surfaces
            .iter()
            .map(|window| row_local[window.zone_state_row])
            .collect();
        let n_tarp_precomputed = config.interior_convection_surfaces.len();
        let mut tarp_direct_weight_corr = vec![0.0_f64; n_tarp_precomputed * m];
        for (i, surface) in config.interior_convection_surfaces.iter().enumerate() {
            for j in 0..m {
                tarp_direct_weight_corr[i * m + j] =
                    convection_direct_input_weight(surface, correction_columns[j]);
            }
        }
        let mut radiation_direct_weights =
            vec![0.0_f64; exchange.radiation_surfaces.len() * n_inputs];
        for (i, surface) in exchange.radiation_surfaces.iter().enumerate() {
            for col in 0..n_inputs {
                radiation_direct_weights[i * n_inputs + col] =
                    radiation_direct_input_weight(surface, col);
            }
        }
        let mut convection_direct_weights =
            vec![0.0_f64; config.interior_convection_surfaces.len() * n_inputs];
        for (i, surface) in config.interior_convection_surfaces.iter().enumerate() {
            for col in 0..n_inputs {
                convection_direct_weights[i * n_inputs + col] =
                    convection_direct_input_weight(surface, col);
            }
        }
        let radiation_direct_terms: Vec<Vec<(usize, f64)>> = exchange
            .radiation_surfaces
            .iter()
            .map(|surface| {
                surface
                    .temp_from_ext
                    .iter()
                    .chain(&surface.cross_surface_inputs)
                    .copied()
                    .collect()
            })
            .collect();
        let convection_direct_terms: Vec<Vec<(usize, f64)>> = config
            .interior_convection_surfaces
            .iter()
            .map(|surface| {
                surface
                    .temp_from_ext
                    .iter()
                    .chain(&surface.cross_surface_inputs)
                    .copied()
                    .collect()
            })
            .collect();
        Ok(Self {
            correction_columns,
            radiation_corr_index,
            window_surface_corr_index,
            window_zone_corr_index,
            surface_direct_weight,
            radiation_direct_weights,
            convection_direct_weights,
            radiation_direct_terms,
            convection_direct_terms,
            correction_responses: vec![0.0; m * row_count],
            temperature_sensitivity: vec![0.0; n_surface * m],
            window_zone_sensitivity: vec![0.0; n_window * m],
            correction_d: vec![0.0; m],
            correction_next_d: vec![0.0; m],
            correction_prev_d: vec![0.0; m],
            enclosure_coeffs,
            radiation_temps_buf: vec![0.0; n_surface],
            radiation_delta_buf: vec![0.0; max_enclosure_surfaces],
            radiation_diag_buf: vec![0.0; max_enclosure_surfaces],
            radiation_total_deriv_buf: vec![0.0; max_enclosure_surfaces],
            radiation_reference_temps: vec![0.0; n_surface],
            radiation_base_temps: vec![0.0; n_surface],
            radiation_ea,
            radiation_ea_weight,
            radiation_radiosity_weight,
            radiation_linear_h_area,
            radiation_linear_grad: vec![0.0; n_surface * m],
            window_base_zone_temps: vec![0.0; n_window],
            zone_input_surface_sensitivity: vec![0.0; n_surface],
            zero_zone_u: DVector::zeros(n_inputs),
            capacity_background_u: DVector::zeros(n_inputs),
            capacity_trial_u: DVector::zeros(n_inputs),
            step_base_state: DVector::zeros(row_count),
            prepared_window_convection,
            window_humidity: initial_window_humidity.clone(),
            window_specific_heat: initial_window_specific_heat.clone(),
            window_humidity_factor: initial_window_humidity_factor.clone(),
            initial_window_specific_heat,
            initial_window_humidity_factor,
            initial_window_humidity: initial_window_humidity.clone(),
            environment_save_window_humidity: initial_window_humidity,
            window_live_h_buf: vec![0.0; n_window],
            window_dh_surface_buf: vec![0.0; n_window],
            window_dh_air_buf: vec![0.0; n_window],
            pressure_pa: initial_pressure_pa,
            initial_pressure_pa,
            environment_save_pressure_pa: initial_pressure_pa,
            capacity_cache_valid: false,
            capacity_cache_raw_u: DVector::zeros(n_inputs),
            capacity_cache_d: vec![0.0; m],
            capacity_cache_flux: vec![0.0; n_surface],
            capacity_cache_pressure_pa: initial_pressure_pa,
            capacity_cache_humidity: vec![0.0; n_window],
            capacity_cache_coupling_generation: 0,
            capacity_cache_model: None,
            model_bases: Vec::new(),
            coupling_raw_states_buf: vec![
                0.0;
                (env.zones.len() + config.exterior_surfaces.len()).max(1)
            ],
            coupling_dq_buf: vec![0.0; (env.zones.len() + config.exterior_surfaces.len()).max(1)],
            coupling_u_rows_buf: vec![
                0.0;
                row_count
                    * (env.zones.len() + config.exterior_surfaces.len())
                        .max(1)
            ],
            coupling_input_cols_buf: vec![
                0;
                (env.zones.len() + config.exterior_surfaces.len()).max(1)
            ],
            correction_dq_buf: vec![
                0.0;
                m * (env.zones.len() + config.exterior_surfaces.len()).max(1)
            ],
            needed_rows,
            row_local,
            zone_local_rows,
            radiation_state_terms,
            convection_state_terms,
            window_zone_local,
            tarp_direct_weight_corr,
            warm_d: vec![0.0; m],
            new_d: vec![0.0; m],
            fixpoint_jac_buf: vec![0.0; m * m],
            fixpoint_jac_factor_buf: vec![0.0; m * m],
            fixpoint_z_rhs_buf: vec![0.0; m],
            fixpoint_rhs_buf: vec![0.0; m],
            fixpoint_step_buf: vec![0.0; m],
            fixpoint_prev_f_buf: vec![0.0; m],
            fixpoint_pivot_buf: vec![0; m],
            operator_valid: false,
            operator_model: None,
            operator_coupling_generation: 0,
            operator_coupled: false,
            operator_version: 0,
            fixpoint_memos: (0..FIXPOINT_MEMO_ENTRIES)
                .map(|_| FixpointMemoEntry::new(n_surface, n_window, m))
                .collect(),
            fixpoint_memo_next: 0,
            capacity_surface_sensitivity_buf: vec![0.0; n_surface],
            capacity_window_gain_buf: vec![0.0; n_window],
            capacity_dd_dz_buf: vec![0.0; m],
            capacity_u_deriv_buf: vec![0.0; n_inputs],
            capacity_row_deriv_buf: vec![0.0; row_count],
            capacity_x0_deriv_buf: vec![0.0; config.interior_convection_surfaces.len()],
            capacity_tarp_x0_const: vec![0.0; config.interior_convection_surfaces.len()],
            capacity_tarp_x0_z: vec![0.0; config.interior_convection_surfaces.len()],
            capacity_tarp_x0_d: vec![0.0; config.interior_convection_surfaces.len() * m],
            multi_zone_response_rows: vec![0.0; zone_state_rows.len() * row_count],
            multi_zone_correction_coeff: vec![0.0; zone_state_rows.len() * m],
            multi_zone_dd_dz: vec![0.0; m],
            multi_zone_dx0_dz: vec![0.0; config.interior_convection_surfaces.len()],
            multi_zone_tarp_dq_dz: vec![0.0; config.interior_convection_surfaces.len()],
            multi_zone_state_rows: vec![0.0; row_count],
            multi_zone_jac: vec![0.0; zone_state_rows.len() * zone_state_rows.len()],
        })
    }

    pub(in crate::thermal_solver) fn needed_rows(&self) -> &[usize] {
        &self.needed_rows
    }

    pub(in crate::thermal_solver) fn row_local_basis(&self) -> &[usize] {
        &self.row_local
    }

    pub(in crate::thermal_solver) fn row_local_index(&self, state_row: usize) -> usize {
        let local = self.row_local[state_row];
        debug_assert!(
            local != usize::MAX,
            "state row {state_row} is not in the projection row basis"
        );
        local
    }

    pub(in crate::thermal_solver) fn set_model_bases(&mut self, bases: Vec<ExchangeModelBasis>) {
        self.model_bases = bases;
    }

    pub(in crate::thermal_solver) fn set_pressure_pa(&mut self, pressure_pa: f64) {
        self.pressure_pa = pressure_pa;
    }

    pub(in crate::thermal_solver) fn restore_initial_window_humidity(&mut self) {
        self.window_humidity
            .copy_from_slice(&self.initial_window_humidity);
        self.refresh_window_constants();
    }

    pub(in crate::thermal_solver) fn window_environment(&self) -> (f64, &[f64]) {
        (self.pressure_pa, &self.window_humidity)
    }

    pub(in crate::thermal_solver) fn restore_window_environment(
        &mut self,
        pressure_pa: f64,
        window_humidity: &[f64],
    ) {
        self.pressure_pa = pressure_pa;
        self.window_humidity.copy_from_slice(window_humidity);
        self.refresh_window_constants();
    }

    pub(in crate::thermal_solver) fn save_environment(&mut self) {
        self.environment_save_pressure_pa = self.pressure_pa;
        self.environment_save_window_humidity
            .copy_from_slice(&self.window_humidity);
    }

    pub(in crate::thermal_solver) fn restore_saved_environment(&mut self) {
        self.pressure_pa = self.environment_save_pressure_pa;
        self.window_humidity
            .copy_from_slice(&self.environment_save_window_humidity);
        self.refresh_window_constants();
    }

    fn refresh_window_constants(&mut self) {
        for slot in 0..self.window_humidity.len() {
            let (specific_heat, humidity_factor) =
                WindowInteriorConvectionPrepared::runtime_constants(self.window_humidity[slot]);
            self.window_specific_heat[slot] = specific_heat;
            self.window_humidity_factor[slot] = humidity_factor;
        }
    }

    pub(in crate::thermal_solver) fn reset(&mut self) {
        self.pressure_pa = self.initial_pressure_pa;
        self.environment_save_pressure_pa = self.initial_pressure_pa;
        self.window_humidity
            .copy_from_slice(&self.initial_window_humidity);
        self.environment_save_window_humidity
            .copy_from_slice(&self.initial_window_humidity);
        self.window_specific_heat
            .copy_from_slice(&self.initial_window_specific_heat);
        self.window_humidity_factor
            .copy_from_slice(&self.initial_window_humidity_factor);
        self.correction_d.fill(0.0);
        self.correction_next_d.fill(0.0);
        self.correction_prev_d.fill(0.0);
        self.correction_responses.fill(0.0);
        self.temperature_sensitivity.fill(0.0);
        self.window_zone_sensitivity.fill(0.0);
        self.radiation_temps_buf.fill(0.0);
        self.radiation_delta_buf.fill(0.0);
        self.radiation_diag_buf.fill(0.0);
        self.radiation_total_deriv_buf.fill(0.0);
        self.radiation_reference_temps.fill(0.0);
        self.radiation_base_temps.fill(0.0);
        self.radiation_linear_grad.fill(0.0);
        self.window_base_zone_temps.fill(0.0);
        self.window_live_h_buf.fill(0.0);
        self.window_dh_surface_buf.fill(0.0);
        self.window_dh_air_buf.fill(0.0);
        self.capacity_cache_valid = false;
        self.capacity_cache_raw_u.fill(0.0);
        self.capacity_cache_d.fill(0.0);
        self.capacity_cache_flux.fill(0.0);
        self.capacity_cache_humidity.fill(0.0);
        self.capacity_cache_coupling_generation = 0;
        self.capacity_cache_model = None;
        self.zone_input_surface_sensitivity.fill(0.0);
        self.zero_zone_u.fill(0.0);
        self.capacity_background_u.fill(0.0);
        self.capacity_trial_u.fill(0.0);
        self.step_base_state.fill(0.0);
        self.warm_d.fill(0.0);
        self.new_d.fill(0.0);
        self.fixpoint_jac_buf.fill(0.0);
        self.fixpoint_jac_factor_buf.fill(0.0);
        self.fixpoint_z_rhs_buf.fill(0.0);
        self.fixpoint_rhs_buf.fill(0.0);
        self.fixpoint_step_buf.fill(0.0);
        self.fixpoint_prev_f_buf.fill(0.0);
        self.operator_valid = false;
        self.operator_model = None;
        self.operator_coupling_generation = 0;
        self.operator_coupled = false;
        self.operator_version = 0;
        self.fixpoint_memo_next = 0;
        for memo in &mut self.fixpoint_memos {
            memo.clear();
        }
        self.capacity_surface_sensitivity_buf.fill(0.0);
        self.capacity_window_gain_buf.fill(0.0);
        self.capacity_dd_dz_buf.fill(0.0);
        self.capacity_u_deriv_buf.fill(0.0);
        self.capacity_row_deriv_buf.fill(0.0);
        self.capacity_x0_deriv_buf.fill(0.0);
        self.capacity_tarp_x0_const.fill(0.0);
        self.capacity_tarp_x0_z.fill(0.0);
        self.capacity_tarp_x0_d.fill(0.0);
    }

    pub(in crate::thermal_solver) fn store_fixpoint_memo_outputs(&mut self, slot: usize, m: usize) {
        if self.fixpoint_memos[slot].operator_version != self.operator_version {
            return;
        }
        if self.correction_d.len() < m {
            return;
        }
        let memo = &mut self.fixpoint_memos[slot];
        memo.valid = true;
        memo.d[..m].copy_from_slice(&self.correction_d[..m]);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the six-surface fixed point borrows its preallocated scratch slices separately to stay allocation-free"
    )]
    pub(in crate::thermal_solver) fn run_fixpoint_six_surface_radiation(
        coeffs: &crate::longwave_radiation::ScriptFCoefficients,
        radiation_ea: &[f64],
        radiation_linear_h_area: &[f64],
        temperature_sensitivity: &[f64],
        radiation_temps_buf: &mut [f64],
        radiation_delta_buf: &mut [f64],
        base_surface_temps: &[f64],
        d_vec: &mut [f64],
        next_vec: &mut [f64],
        prev_vec: &mut [f64],
        warm_d: Option<&[f64]>,
    ) -> Result<(), HaresError> {
        let mut d = [0.0_f64; 6];
        let mut next = [0.0_f64; 6];
        let mut prev = [0.0_f64; 6];
        let mut temps = [0.0_f64; 6];
        let mut delta = [0.0_f64; 6];
        if let Some(warm) = warm_d {
            d.copy_from_slice(&warm[..6]);
        }
        prev.copy_from_slice(&d);
        let area: &[f64; 6] = radiation_ea.try_into().expect("six surfaces");
        let linear: &[f64; 6] = radiation_linear_h_area.try_into().expect("six surfaces");
        let sensitivity: &[f64; 36] = temperature_sensitivity
            .try_into()
            .expect("six by six sensitivity");
        let base: &[f64; 6] = base_surface_temps.try_into().expect("six surfaces");
        let mut converged = false;
        for iteration in 0..INTERIOR_EXCHANGE_MAX_ITERATIONS {
            let mut temps_finite = true;
            for surface in 0..6 {
                let mut t = base[surface];
                let offset = surface * 6;
                for j in 0..6 {
                    t += sensitivity[offset + j] * d[j];
                }
                temps[surface] = t;
                temps_finite &= t.is_finite();
            }
            if !temps_finite {
                break;
            }
            coeffs.exact_correction_w_into_slice(area, linear, &temps, &mut delta);
            next.copy_from_slice(&delta);
            if next.iter().any(|value| !value.is_finite()) {
                break;
            }
            let mut max_delta = 0.0_f64;
            for j in 0..6 {
                let value = (next[j] - d[j]).abs();
                if value > max_delta {
                    max_delta = value;
                }
            }
            if max_delta <= INTERIOR_EXCHANGE_TOLERANCE_W {
                d.copy_from_slice(&next);
                converged = true;
                break;
            }
            if iteration == 1 {
                for j in 0..6 {
                    let x0 = prev[j];
                    let x1 = d[j];
                    let x2 = next[j];
                    let denominator = x2 - 2.0 * x1 + x0;
                    let mut extrapolated = x2;
                    if denominator.is_finite() && denominator.abs() > 1e-18 * x2.abs().max(1.0) {
                        let candidate = x2 - (x2 - x1) * (x2 - x1) / denominator;
                        if candidate.is_finite()
                            && (candidate - x2).abs() <= max_delta.max(1e-9) * 100.0
                        {
                            extrapolated = candidate;
                        }
                    }
                    d[j] = extrapolated;
                }
            } else {
                std::mem::swap(&mut d, &mut next);
            }
        }
        radiation_temps_buf.copy_from_slice(&temps);
        radiation_delta_buf[..6].copy_from_slice(&delta);
        d_vec.copy_from_slice(&d);
        next_vec.copy_from_slice(&next);
        prev_vec.copy_from_slice(&prev);
        if converged {
            Ok(())
        } else {
            Err(HaresError::Envelope(format!(
                "interior longwave/window correction did not converge in \
             {INTERIOR_EXCHANGE_MAX_ITERATIONS} iterations"
            )))
        }
    }

    /// Solves the combined longwave/window fixed point with a Newton iteration
    /// on the small correction vector, using the exact-T^4 analytic Jacobian
    /// and the analytic ISO 15099 window-film temperature derivatives. Returns
    /// false when the iteration does not converge so the caller can fall back
    /// to the original path; no corrected input is committed on that path.
    ///
    /// When `derivative_out`, `base_surface_sensitivity`, and
    /// `base_window_sensitivity` are supplied (capacity fold), it also writes
    /// the implicit derivative `d(correction)/dz` at the converged root.
    #[expect(
        clippy::too_many_arguments,
        reason = "the capacity fold needs the optional derivative inputs while the regular projection passes none"
    )]
    pub(in crate::thermal_solver) fn run_fixpoint_newton(
        &mut self,
        exchange: &InteriorExchangeConfig,
        base_surface_temps: &[f64],
        base_window_zone_temps: &[f64],
        warm_d: Option<&[f64]>,
        derivative_out: Option<&mut [f64]>,
        base_surface_sensitivity: Option<&[f64]>,
        base_window_sensitivity: Option<&[f64]>,
    ) -> bool {
        let m = self.correction_columns.len();
        let need_derivative = derivative_out.is_some();
        let base_surface_sens = base_surface_sensitivity.unwrap_or(&[]);
        let base_window_sens = base_window_sensitivity.unwrap_or(&[]);
        let Self {
            enclosure_coeffs,
            radiation_temps_buf,
            radiation_delta_buf,
            radiation_diag_buf,
            radiation_total_deriv_buf,
            radiation_ea,
            radiation_ea_weight,
            radiation_radiosity_weight,
            radiation_linear_h_area,
            radiation_linear_grad,
            temperature_sensitivity,
            window_zone_sensitivity,
            radiation_corr_index,
            window_surface_corr_index,
            window_zone_corr_index,
            prepared_window_convection,
            window_humidity,
            window_specific_heat,
            window_humidity_factor,
            window_live_h_buf,
            window_dh_surface_buf,
            window_dh_air_buf,
            pressure_pa,
            correction_d,
            correction_next_d,
            correction_prev_d,
            fixpoint_jac_buf,
            fixpoint_jac_factor_buf,
            fixpoint_z_rhs_buf,
            fixpoint_rhs_buf,
            fixpoint_step_buf,
            fixpoint_pivot_buf,
            ..
        } = self;
        let pressure_pa = *pressure_pa;
        let d = &mut correction_d[..m];
        let next_d = &mut correction_next_d[..m];
        let prev_d = &mut correction_prev_d[..m];
        if let Some(warm) = warm_d {
            d.copy_from_slice(&warm[..m]);
        } else {
            d.fill(0.0);
        }
        prev_d.copy_from_slice(d);
        let n_surfaces = radiation_temps_buf.len();
        let tolerance = INTERIOR_EXCHANGE_TOLERANCE_W;
        let jac = &mut fixpoint_jac_buf[..m * m];
        let z_rhs = &mut fixpoint_z_rhs_buf[..m];
        let rhs = &mut fixpoint_rhs_buf[..m];
        let jac_vec1 = &mut fixpoint_step_buf[..m];
        let mut converged = false;
        for _iteration in 0..24 {
            let mut temps_finite = true;
            for surface in 0..n_surfaces {
                let offset = surface * m;
                let srow = &temperature_sensitivity[offset..offset + m];
                let mut t = base_surface_temps[surface];
                for (&s, &dj) in srow.iter().zip(d.iter()) {
                    t += s * dj;
                }
                radiation_temps_buf[surface] = t;
                temps_finite &= t.is_finite();
            }
            if !temps_finite {
                return false;
            }
            next_d.fill(0.0);
            jac.fill(0.0);
            z_rhs.fill(0.0);
            for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
                let start = enclosure.surface_start;
                let len = enclosure.surface_len;
                let end = start + len;
                let temps = &radiation_temps_buf[start..end];
                let coeffs = &enclosure_coeffs[enclosure_idx];
                coeffs.exact_correction_and_row_factors_w_into_slice(
                    &radiation_ea[start..end],
                    &radiation_linear_h_area[start..end],
                    temps,
                    &mut radiation_delta_buf[..len],
                    &mut radiation_diag_buf[..len],
                    &mut radiation_total_deriv_buf[..len],
                );
                for (offset, &value) in radiation_delta_buf[..len].iter().enumerate() {
                    next_d[radiation_corr_index[start + offset]] = value;
                }
                jac_vec1.fill(0.0);
                for k in 0..len {
                    let derivative = radiation_total_deriv_buf[k];
                    if derivative == 0.0 {
                        continue;
                    }
                    let sensitivity_offset = (start + k) * m;
                    let srow = &temperature_sensitivity[sensitivity_offset..sensitivity_offset + m];
                    for (slot, &s) in jac_vec1.iter_mut().zip(srow.iter()) {
                        *slot += derivative * s;
                    }
                }
                let mut z_first = 0.0_f64;
                let mut z_second = 0.0_f64;
                if need_derivative {
                    for k in 0..len {
                        z_first += radiation_total_deriv_buf[k] * base_surface_sens[start + k];
                        z_second += radiation_ea_weight[start + k] * base_surface_sens[start + k];
                    }
                }
                for i in 0..len {
                    let row = radiation_corr_index[start + i];
                    let sensitivity_offset = (start + i) * m;
                    let srow = &temperature_sensitivity[sensitivity_offset..sensitivity_offset + m];
                    let lrow = &radiation_linear_grad[sensitivity_offset..sensitivity_offset + m];
                    let jrow = &mut jac[row * m..(row + 1) * m];
                    let diag_i = radiation_diag_buf[i];
                    let weight_i = radiation_radiosity_weight[start + i];
                    for (((slot, &s), &v), &lg) in jrow
                        .iter_mut()
                        .zip(srow.iter())
                        .zip(jac_vec1.iter())
                        .zip(lrow.iter())
                    {
                        *slot += diag_i * s + weight_i * v + lg;
                    }
                    if need_derivative {
                        z_rhs[row] += diag_i * base_surface_sens[start + i] + weight_i * z_first
                            - radiation_linear_h_area[start + i] * z_second;
                    }
                }
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                let sensitivity_offset = slot * m;
                let zone_sensitivity =
                    &window_zone_sensitivity[sensitivity_offset..sensitivity_offset + m];
                let mut t_zone = base_window_zone_temps[slot];
                for (&s, &dj) in zone_sensitivity.iter().zip(d.iter()) {
                    t_zone += s * dj;
                }
                let t_glass = radiation_temps_buf[window.radiation_surface_index];
                let (h_live, dh_dt_glass, dh_dt_zone) = prepared_window_convection[slot]
                    .h_and_derivatives_w_m2_k_prepared(
                        t_glass,
                        t_zone,
                        pressure_pa,
                        window_humidity[slot],
                        window_specific_heat[slot],
                        window_humidity_factor[slot],
                    );
                window_live_h_buf[slot] = h_live;
                window_dh_surface_buf[slot] = dh_dt_glass;
                window_dh_air_buf[slot] = dh_dt_zone;
                let delta_t = t_glass - t_zone;
                let q_w = (h_live - window.h_static_w_m2_k) * window.area_m2 * delta_t;
                next_d[window_surface_corr_index[slot]] -= q_w;
                next_d[window_zone_corr_index[slot]] += q_w;
            }
            if next_d.iter().any(|value| !value.is_finite()) {
                return false;
            }
            let mut max_residual = 0.0_f64;
            for j in 0..m {
                let residual = next_d[j] - d[j];
                max_residual = max_residual.max(residual.abs());
                rhs[j] = -residual;
            }
            let converged_now = max_residual <= tolerance;
            if converged_now && !need_derivative {
                converged = true;
                break;
            }
            for j in 0..m {
                jac[j * m + j] -= 1.0;
            }
            for (slot, window) in exchange.window_surfaces.iter().enumerate() {
                let sensitivity_offset = slot * m;
                let zone_sensitivity =
                    &window_zone_sensitivity[sensitivity_offset..sensitivity_offset + m];
                let mut t_zone = base_window_zone_temps[slot];
                for (&s, &dj) in zone_sensitivity.iter().zip(d.iter()) {
                    t_zone += s * dj;
                }
                let t_glass = radiation_temps_buf[window.radiation_surface_index];
                let h_live = window_live_h_buf[slot];
                let dh_dt_glass = window_dh_surface_buf[slot];
                let dh_dt_zone = window_dh_air_buf[slot];
                let delta_t = t_glass - t_zone;
                let q_scale = window.area_m2 * delta_t;
                let q0 = (h_live - window.h_static_w_m2_k) * window.area_m2;
                let dq_dt_glass = dh_dt_glass * q_scale + q0;
                let dq_dt_zone = dh_dt_zone * q_scale - q0;
                let glass_sensitivity = window.radiation_surface_index * m;
                let glass_slice =
                    &temperature_sensitivity[glass_sensitivity..glass_sensitivity + m];
                let row_surface = window_surface_corr_index[slot] * m;
                let row_zone = window_zone_corr_index[slot] * m;
                for j in 0..m {
                    let dq_dd = dq_dt_glass * glass_slice[j] + dq_dt_zone * zone_sensitivity[j];
                    jac[row_surface + j] -= dq_dd;
                    jac[row_zone + j] += dq_dd;
                }
                if need_derivative {
                    let dq_dz = dq_dt_glass * base_surface_sens[window.radiation_surface_index]
                        + dq_dt_zone * base_window_sens[slot];
                    z_rhs[window_surface_corr_index[slot]] -= dq_dz;
                    z_rhs[window_zone_corr_index[slot]] += dq_dz;
                }
            }
            fixpoint_jac_factor_buf[..m * m].copy_from_slice(jac);
            if !factor_dense_lu(
                &mut fixpoint_jac_factor_buf[..m * m],
                m,
                &mut fixpoint_pivot_buf[..m],
            ) {
                return false;
            }
            if converged_now {
                let derivative =
                    derivative_out.expect("derivative output is present when requested");
                for (slot, &value) in rhs.iter_mut().zip(z_rhs.iter()) {
                    *slot = -value;
                }
                if !solve_dense_lu_factored(
                    &fixpoint_jac_factor_buf[..m * m],
                    m,
                    &fixpoint_pivot_buf[..m],
                    rhs,
                ) {
                    return false;
                }
                derivative[..m].copy_from_slice(rhs);
                converged = true;
                break;
            }
            if !solve_dense_lu_factored(
                &fixpoint_jac_factor_buf[..m * m],
                m,
                &fixpoint_pivot_buf[..m],
                rhs,
            ) {
                return false;
            }
            let mut max_step = 0.0_f64;
            for (&step, slot) in rhs.iter().zip(d.iter_mut()) {
                if !step.is_finite() || !max_step.is_finite() {
                    return false;
                }
                max_step = max_step.max(step.abs());
                *slot += step;
            }
            if !max_step.is_finite() {
                return false;
            }
        }
        let _ = fixpoint_pivot_buf;
        converged
    }

    /// Newton fixed-point solve that also returns the implicit derivative of
    /// the correction vector with respect to the capacity zone input `z`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the capacity fold passes its optional derivative inputs separately from the fixed-point state"
    )]
    pub(in crate::thermal_solver) fn run_fixpoint_capacity(
        &mut self,
        exchange: &InteriorExchangeConfig,
        base_surface_temps: &[f64],
        base_window_zone_temps: &[f64],
        warm_d: Option<&[f64]>,
        derivative_out: &mut [f64],
        base_surface_sensitivity: &[f64],
        base_window_sensitivity: &[f64],
    ) -> Result<bool, HaresError> {
        let m = self.correction_columns.len();
        if m == 0 {
            return Ok(false);
        }
        let single_six_surface_radiation = exchange.window_surfaces.is_empty()
            && exchange.radiation_enclosures.len() == 1
            && exchange.radiation_enclosures[0].surface_start == 0
            && exchange.radiation_enclosures[0].surface_len == 6
            && m == 6
            && self.enclosure_coeffs.len() == 1
            && self.radiation_ea.len() == 6
            && self.radiation_linear_h_area.len() == 6
            && self.radiation_corr_index.len() == 6
            && self
                .radiation_corr_index
                .iter()
                .enumerate()
                .all(|(index, &column)| column == index)
            && self.temperature_sensitivity.len() == 36
            && self.correction_d.len() == 6
            && self.correction_next_d.len() == 6
            && self.correction_prev_d.len() == 6;
        if single_six_surface_radiation {
            let mut d = std::mem::take(&mut self.correction_d);
            let mut next_d = std::mem::take(&mut self.correction_next_d);
            let mut prev_d = std::mem::take(&mut self.correction_prev_d);
            let result = Self::run_fixpoint_six_surface_radiation(
                &self.enclosure_coeffs[0],
                &self.radiation_ea,
                &self.radiation_linear_h_area,
                &self.temperature_sensitivity,
                &mut self.radiation_temps_buf,
                &mut self.radiation_delta_buf,
                base_surface_temps,
                &mut d,
                &mut next_d,
                &mut prev_d,
                warm_d,
            );
            self.correction_d = d;
            self.correction_next_d = next_d;
            self.correction_prev_d = prev_d;
            result?;
            return Ok(false);
        }
        if self.run_fixpoint_newton(
            exchange,
            base_surface_temps,
            base_window_zone_temps,
            warm_d,
            Some(derivative_out),
            Some(base_surface_sensitivity),
            Some(base_window_sensitivity),
        ) {
            return Ok(true);
        }
        self.run_fixpoint_fixed_point(
            exchange,
            base_surface_temps,
            base_window_zone_temps,
            warm_d,
        )?;
        Ok(false)
    }

    pub(in crate::thermal_solver) fn run_fixpoint_fixed_point(
        &mut self,
        exchange: &InteriorExchangeConfig,
        base_surface_temps: &[f64],
        base_window_zone_temps: &[f64],
        warm_d: Option<&[f64]>,
    ) -> Result<(), HaresError> {
        let m = self.correction_columns.len();
        if m == 0 {
            return Ok(());
        }
        let has_windows = !exchange.window_surfaces.is_empty();
        let initial_matches = |memo: &FixpointMemoEntry| {
            if let Some(warm) = warm_d {
                exact_bits_eq(&warm[..m], &memo.initial_d[..m])
            } else {
                memo.initial_d[..m]
                    .iter()
                    .all(|value| value.to_bits() == 0.0_f64.to_bits())
            }
        };
        let matches_key = |memo: &FixpointMemoEntry| {
            memo.valid
                && memo.operator_version == self.operator_version
                && exact_bits_eq(base_surface_temps, &memo.base_temps)
                && exact_bits_eq(base_window_zone_temps, &memo.base_windows)
                && initial_matches(memo)
                && (!has_windows
                    || (self.pressure_pa.to_bits() == memo.pressure_bits
                        && exact_bits_eq(&self.window_humidity, &memo.humidity)))
        };
        let mut hit_slot = None;
        for (slot, memo) in self.fixpoint_memos.iter().enumerate() {
            if matches_key(memo) {
                hit_slot = Some(slot);
                break;
            }
        }
        if let Some(slot) = hit_slot {
            let memo = &self.fixpoint_memos[slot];
            self.correction_d[..m].copy_from_slice(&memo.d[..m]);
            return Ok(());
        }
        let memo_slot = self.fixpoint_memo_next % FIXPOINT_MEMO_ENTRIES;
        self.fixpoint_memo_next = self.fixpoint_memo_next.wrapping_add(1);
        {
            let memo = &mut self.fixpoint_memos[memo_slot];
            memo.valid = false;
            if base_surface_temps.len() == memo.base_temps.len()
                && base_window_zone_temps.len() == memo.base_windows.len()
            {
                memo.base_temps.copy_from_slice(base_surface_temps);
                memo.base_windows.copy_from_slice(base_window_zone_temps);
                if let Some(warm) = warm_d {
                    memo.initial_d[..m].copy_from_slice(&warm[..m]);
                } else {
                    memo.initial_d[..m].fill(0.0);
                }
                memo.pressure_bits = self.pressure_pa.to_bits();
                if has_windows && self.window_humidity.len() == memo.humidity.len() {
                    memo.humidity.copy_from_slice(&self.window_humidity);
                }
                memo.operator_version = self.operator_version;
            }
        }
        let single_six_surface_radiation = exchange.window_surfaces.is_empty()
            && exchange.radiation_enclosures.len() == 1
            && exchange.radiation_enclosures[0].surface_start == 0
            && exchange.radiation_enclosures[0].surface_len == 6
            && m == 6
            && self.enclosure_coeffs.len() == 1
            && self.radiation_ea.len() == 6
            && self.radiation_linear_h_area.len() == 6
            && self.radiation_corr_index.len() == 6
            && self
                .radiation_corr_index
                .iter()
                .enumerate()
                .all(|(index, &column)| column == index)
            && self.temperature_sensitivity.len() == 36
            && self.correction_d.len() == 6
            && self.correction_next_d.len() == 6
            && self.correction_prev_d.len() == 6;
        if single_six_surface_radiation {
            let mut d = std::mem::take(&mut self.correction_d);
            let mut next_d = std::mem::take(&mut self.correction_next_d);
            let mut prev_d = std::mem::take(&mut self.correction_prev_d);
            let result = Self::run_fixpoint_six_surface_radiation(
                &self.enclosure_coeffs[0],
                &self.radiation_ea,
                &self.radiation_linear_h_area,
                &self.temperature_sensitivity,
                &mut self.radiation_temps_buf,
                &mut self.radiation_delta_buf,
                base_surface_temps,
                &mut d,
                &mut next_d,
                &mut prev_d,
                warm_d,
            );
            self.correction_d = d;
            self.correction_next_d = next_d;
            self.correction_prev_d = prev_d;
            if result.is_ok() {
                self.store_fixpoint_memo_outputs(memo_slot, m);
            }
            return result;
        }
        let mut d = std::mem::take(&mut self.correction_d);
        let mut next_d = std::mem::take(&mut self.correction_next_d);
        let mut prev_d = std::mem::take(&mut self.correction_prev_d);
        if let Some(warm) = warm_d {
            d[..m].copy_from_slice(&warm[..m]);
        } else {
            d[..m].fill(0.0);
        }
        prev_d[..m].copy_from_slice(&d[..m]);
        let result: Result<(), HaresError> = {
            let Self {
                enclosure_coeffs,
                radiation_temps_buf,
                radiation_delta_buf,
                radiation_ea,
                radiation_linear_h_area,
                temperature_sensitivity,
                window_zone_sensitivity,
                radiation_corr_index,
                window_surface_corr_index,
                window_zone_corr_index,
                prepared_window_convection,
                window_humidity,
                window_specific_heat,
                window_humidity_factor,
                window_live_h_buf,
                pressure_pa,
                fixpoint_rhs_buf,
                fixpoint_step_buf,
                fixpoint_prev_f_buf,
                ..
            } = self;
            let prev_f = &mut fixpoint_prev_f_buf[..m];
            let mut have_prev_iterate = false;
            let mut converged = false;
            for _iteration in 0..INTERIOR_EXCHANGE_MAX_ITERATIONS {
                let d_slice = &d[..m];
                let temps_finite = if m == 14 {
                    fill_fixpoint_temps_const::<14>(
                        base_surface_temps,
                        temperature_sensitivity,
                        d_slice,
                        radiation_temps_buf,
                    )
                } else if m == 6 {
                    fill_fixpoint_temps_const::<6>(
                        base_surface_temps,
                        temperature_sensitivity,
                        d_slice,
                        radiation_temps_buf,
                    )
                } else {
                    let mut temps_finite = true;
                    let n_surfaces = radiation_temps_buf.len();
                    for ((base, sensitivity_row), temp_slot) in base_surface_temps
                        .iter()
                        .zip(temperature_sensitivity[..n_surfaces * m].chunks_exact(m))
                        .zip(radiation_temps_buf.iter_mut())
                    {
                        let mut t = *base;
                        for (&sensitivity, &delta) in sensitivity_row.iter().zip(d_slice.iter()) {
                            t += sensitivity * delta;
                        }
                        *temp_slot = t;
                        temps_finite &= t.is_finite();
                    }
                    temps_finite
                };
                if !temps_finite {
                    break;
                }
                next_d[..m].fill(0.0);
                for (enclosure_idx, enclosure) in exchange.radiation_enclosures.iter().enumerate() {
                    let start = enclosure.surface_start;
                    let len = enclosure.surface_len;
                    let end = start + len;
                    let temps = &radiation_temps_buf[start..end];
                    let coeffs = &enclosure_coeffs[enclosure_idx];
                    let correction = &mut radiation_delta_buf[..len];
                    coeffs.exact_correction_w_into_slice(
                        &radiation_ea[start..end],
                        &radiation_linear_h_area[start..end],
                        temps,
                        correction,
                    );
                    for (&index, &value) in radiation_corr_index[start..end]
                        .iter()
                        .zip(correction.iter())
                    {
                        next_d[index] = value;
                    }
                }
                fill_window_tzones(
                    base_window_zone_temps,
                    window_zone_sensitivity,
                    d_slice,
                    window_live_h_buf,
                    m,
                );
                for (slot, (window, prepared_window)) in exchange
                    .window_surfaces
                    .iter()
                    .zip(prepared_window_convection.iter())
                    .enumerate()
                {
                    let t_zone = window_live_h_buf[slot];
                    let t_glass = radiation_temps_buf[window.radiation_surface_index];
                    let h_live = prepared_window.h_w_m2_k_prepared(
                        t_glass,
                        t_zone,
                        *pressure_pa,
                        window_humidity[slot],
                        window_specific_heat[slot],
                        window_humidity_factor[slot],
                    );
                    let q_w =
                        (h_live - window.h_static_w_m2_k) * window.area_m2 * (t_glass - t_zone);
                    next_d[window_surface_corr_index[slot]] -= q_w;
                    next_d[window_zone_corr_index[slot]] += q_w;
                }
                if next_d[..m].iter().any(|value| !value.is_finite()) {
                    break;
                }
                let mut max_delta = 0.0_f64;
                let mut f_norm_sq = 0.0_f64;
                for ((residual_slot, &next), &current) in fixpoint_rhs_buf[..m]
                    .iter_mut()
                    .zip(next_d[..m].iter())
                    .zip(d_slice.iter())
                {
                    let residual = next - current;
                    *residual_slot = residual;
                    f_norm_sq += residual * residual;
                    let delta = residual.abs();
                    if delta > max_delta {
                        max_delta = delta;
                    }
                }
                if max_delta <= INTERIOR_EXCHANGE_TOLERANCE_W {
                    d[..m].copy_from_slice(&next_d[..m]);
                    converged = true;
                    break;
                }
                let mut accelerated = false;
                if have_prev_iterate && f_norm_sq > 0.0 {
                    let mut dot = 0.0_f64;
                    let mut norm_sq = 0.0_f64;
                    for (&residual, &previous) in fixpoint_rhs_buf[..m].iter().zip(prev_f.iter()) {
                        let df = residual - previous;
                        dot += residual * df;
                        norm_sq += df * df;
                    }
                    if norm_sq.is_finite() && norm_sq > 1e-300 && dot.is_finite() {
                        let alpha = dot / norm_sq;
                        if alpha.is_finite() {
                            let alpha0 = 1.0 - alpha;
                            let mut ok = true;
                            for (step_slot, ((&prev_d_value, &prev_f_value), &next)) in
                                fixpoint_step_buf[..m].iter_mut().zip(
                                    prev_d[..m]
                                        .iter()
                                        .zip(prev_f[..m].iter())
                                        .zip(next_d[..m].iter()),
                                )
                            {
                                let g_prev = prev_d_value + prev_f_value;
                                let candidate = alpha0 * next + alpha * g_prev;
                                if !candidate.is_finite() {
                                    ok = false;
                                    break;
                                }
                                *step_slot = candidate;
                            }
                            if ok {
                                let limit = max_delta.max(1e-9) * 100.0;
                                let mut bounded = true;
                                for (&step, &next) in
                                    fixpoint_step_buf[..m].iter().zip(next_d[..m].iter())
                                {
                                    if (step - next).abs() > limit {
                                        bounded = false;
                                        break;
                                    }
                                }
                                if bounded {
                                    prev_d[..m].copy_from_slice(&d[..m]);
                                    prev_f[..m].copy_from_slice(&fixpoint_rhs_buf[..m]);
                                    d[..m].copy_from_slice(&fixpoint_step_buf[..m]);
                                    accelerated = true;
                                }
                            }
                        }
                    }
                }
                if !accelerated {
                    prev_d[..m].copy_from_slice(&d[..m]);
                    prev_f[..m].copy_from_slice(&fixpoint_rhs_buf[..m]);
                    d[..m].copy_from_slice(&next_d[..m]);
                    have_prev_iterate = true;
                }
            }
            if converged {
                Ok(())
            } else {
                Err(HaresError::Envelope(format!(
                    "interior longwave/window correction did not converge in \
                     {INTERIOR_EXCHANGE_MAX_ITERATIONS} iterations"
                )))
            }
        };
        self.correction_d = d;
        self.correction_next_d = next_d;
        self.correction_prev_d = prev_d;
        if result.is_ok() {
            self.store_fixpoint_memo_outputs(memo_slot, m);
        }
        result
    }
}
