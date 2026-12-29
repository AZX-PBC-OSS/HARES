use super::super::ideal_multi_zone::{
    TARGET_KIND_BAND, TARGET_KIND_COOLING, TARGET_KIND_FIXED, TARGET_KIND_HEATING,
};
use super::response_basis::{
    convection_direct_input_weight, radiation_direct_input_weight,
    radiation_direct_temperature_from_input,
};
use super::*;

const MULTI_ZONE_CAPACITY_TEMP_TOLERANCE_K: f64 = 1e-10;
const MULTI_ZONE_CAPACITY_MAX_NEWTON: usize = 32;
const MULTI_ZONE_CAPACITY_MAX_ACTIVE_SET: usize = 24;

impl ThermalSolver {
    pub(in crate::thermal_solver) fn store_multi_zone_response_rows(&mut self, pos: usize) {
        let row_count = self.interior_exchange_state.needed_rows.len();
        let required = (pos + 1) * row_count;
        if self.interior_exchange_state.multi_zone_response_rows.len() < required {
            self.interior_exchange_state
                .multi_zone_response_rows
                .resize(required, 0.0);
        }
        for local in 0..row_count {
            let row = self.interior_exchange_state.needed_rows[local];
            let value = self.ideal_response_buf[row];
            self.interior_exchange_state.multi_zone_response_rows[pos * row_count + local] = value;
        }
    }

    fn ensure_multi_zone_exchange_scratch(
        &mut self,
        request_count: usize,
    ) -> Result<(), ThermalSolverError> {
        let n_surface = self.config.interior_exchange.radiation_surfaces.len();
        let n_window = self.config.interior_exchange.window_surfaces.len();
        let n_tarp = self.config.interior_convection_surfaces.len();
        let row_count = self.interior_exchange_state.needed_rows.len();
        let m = self.interior_exchange_state.correction_columns.len();
        let zone_count = self.zone_solve_indices.len();
        let state = &mut self.interior_exchange_state;
        let resize = |buf: &mut Vec<f64>, len: usize| {
            if buf.len() < len {
                buf.resize(len, 0.0);
            }
        };
        resize(&mut state.radiation_base_temps, n_surface);
        resize(&mut state.window_base_zone_temps, n_window);
        resize(&mut state.new_d, m);
        resize(&mut state.warm_d, m);
        resize(&mut state.capacity_surface_sensitivity_buf, n_surface);
        resize(&mut state.capacity_window_gain_buf, n_window);
        resize(&mut state.multi_zone_dd_dz, m);
        resize(&mut state.multi_zone_dx0_dz, n_tarp);
        resize(&mut state.multi_zone_tarp_dq_dz, n_tarp);
        resize(&mut state.multi_zone_state_rows, row_count);
        resize(
            &mut state.multi_zone_response_rows,
            zone_count.saturating_mul(row_count),
        );
        resize(
            &mut state.multi_zone_correction_coeff,
            zone_count.saturating_mul(m),
        );
        resize(
            &mut state.multi_zone_jac,
            zone_count.saturating_mul(zone_count),
        );
        if request_count > zone_count {
            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!(
                    "multi-zone interior exchange solve requested {request_count} zones for {zone_count} solved zones"
                ),
            });
        }
        Ok(())
    }

    fn prepare_multi_zone_correction_output_coefficients(
        &mut self,
        request_count: usize,
    ) -> Result<(), ThermalSolverError> {
        let row_count = self.interior_exchange_state.needed_rows.len();
        let m = self.interior_exchange_state.correction_columns.len();
        let active_flow_model = self.active_flow_model;
        let Self {
            model,
            config,
            zone_solve_indices,
            ideal_order,
            interior_exchange_state: state,
            ..
        } = self;
        let active_model = match active_flow_model {
            Some(idx) => &config.ventilation.flow_models[idx].model,
            None => model,
        };
        for pos in 0..request_count {
            let zone_idx = ideal_order[pos];
            let output_idx = zone_solve_indices[zone_idx].2;
            let c_row = active_model.c().row(output_idx);
            let d_matrix = active_model.d();
            for j in 0..m {
                let mut coeff = 0.0_f64;
                for local in 0..row_count {
                    let row = state.needed_rows[local];
                    let c = c_row[row];
                    if c != 0.0 {
                        coeff += c * state.correction_responses[local * m + j];
                    }
                }
                let col = state.correction_columns[j];
                if col < active_model.input_dim() {
                    coeff += d_matrix[(output_idx, col)];
                }
                if !coeff.is_finite() {
                    return Err(ThermalSolverError::IdealCapacitySolveFailed {
                        detail: format!(
                            "non-finite interior-exchange correction coefficient for zone {:?}",
                            state_zone_to_requested(zone_idx, zone_solve_indices)
                        ),
                    });
                }
                state.multi_zone_correction_coeff[pos * m + j] = coeff;
            }
        }
        Ok(())
    }

    fn linear_active_initial_guess(
        &mut self,
        request_count: usize,
    ) -> Result<(), ThermalSolverError> {
        self.ideal_active_order.clear();
        for pos in 0..request_count {
            if self.ideal_active[pos] {
                self.ideal_active_order.push(pos);
            } else {
                self.ideal_capacities[pos] = self.ideal_neutral_buf[pos];
            }
        }
        let active_count = self.ideal_active_order.len();
        if active_count == 0 {
            return Ok(());
        }
        for p in 0..active_count {
            let row_pos = self.ideal_active_order[p];
            for q in 0..active_count {
                let col_pos = self.ideal_active_order[q];
                self.ideal_system_matrix[p * active_count + q] =
                    self.ideal_gain_matrix[row_pos * request_count + col_pos];
            }
            let mut rhs = self.ideal_targets[row_pos] - self.ideal_base_temps[row_pos];
            for col_pos in 0..request_count {
                if !self.ideal_active[col_pos] {
                    rhs -= self.ideal_gain_matrix[row_pos * request_count + col_pos]
                        * self.ideal_neutral_buf[col_pos];
                }
            }
            self.ideal_rhs_buf[p] = rhs;
        }
        self.ideal_gain_lu
            .factor(
                active_count,
                &self.ideal_system_matrix[..active_count * active_count],
            )
            .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!(
                    "multi-zone interior-exchange sensitivity factorization failed: {err}"
                ),
            })?;
        self.ideal_gain_lu
            .solve(active_count, &mut self.ideal_rhs_buf[..active_count])
            .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!("multi-zone interior-exchange sensitivity solve failed: {err}"),
            })?;
        for p in 0..active_count {
            let pos = self.ideal_active_order[p];
            let value = self.ideal_rhs_buf[p];
            if !value.is_finite() {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: "non-finite multi-zone interior-exchange initial capacity".to_string(),
                });
            }
            self.ideal_capacities[pos] = value;
        }
        Ok(())
    }

    fn solve_active_exact_newton(
        &mut self,
        request_count: usize,
    ) -> Result<(), ThermalSolverError> {
        self.linear_active_initial_guess(request_count)?;
        let active_count = self.ideal_active_order.len();
        if active_count == 0 {
            self.evaluate_joint_exact_point(request_count, false)?;
            return Ok(());
        }
        for iteration in 0..=MULTI_ZONE_CAPACITY_MAX_NEWTON {
            self.evaluate_joint_exact_point(request_count, true)?;
            let mut max_residual = 0.0_f64;
            for p in 0..active_count {
                let pos = self.ideal_active_order[p];
                let residual = self.ideal_targets[pos] - self.ideal_final_temps[pos];
                if !residual.is_finite() {
                    return Err(ThermalSolverError::IdealCapacitySolveFailed {
                        detail: "non-finite multi-zone interior-exchange residual".to_string(),
                    });
                }
                max_residual = max_residual.max(residual.abs());
                self.ideal_rhs_buf[p] = residual;
            }
            if max_residual <= MULTI_ZONE_CAPACITY_TEMP_TOLERANCE_K {
                return Ok(());
            }
            if iteration == MULTI_ZONE_CAPACITY_MAX_NEWTON {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "coupled multi-zone interior-exchange Newton did not converge: residual {max_residual} K"
                    ),
                });
            }
            for p in 0..active_count {
                let row_pos = self.ideal_active_order[p];
                for q in 0..active_count {
                    let col_pos = self.ideal_active_order[q];
                    self.ideal_system_matrix[p * active_count + q] = self
                        .interior_exchange_state
                        .multi_zone_jac[row_pos * request_count + col_pos];
                }
            }
            self.ideal_gain_lu
                .factor(
                    active_count,
                    &self.ideal_system_matrix[..active_count * active_count],
                )
                .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "multi-zone interior-exchange Jacobian factorization failed: {err}"
                    ),
                })?;
            self.ideal_gain_lu
                .solve(active_count, &mut self.ideal_rhs_buf[..active_count])
                .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!("multi-zone interior-exchange Jacobian solve failed: {err}"),
                })?;
            for p in 0..active_count {
                let pos = self.ideal_active_order[p];
                let step = self.ideal_rhs_buf[p];
                if !step.is_finite() {
                    return Err(ThermalSolverError::IdealCapacitySolveFailed {
                        detail: "non-finite multi-zone interior-exchange Newton step".to_string(),
                    });
                }
                self.ideal_capacities[pos] += step;
            }
        }
        Err(ThermalSolverError::IdealCapacitySolveFailed {
            detail: "multi-zone interior-exchange Newton terminated unexpectedly".to_string(),
        })
    }

    fn evaluate_joint_exact_point(
        &mut self,
        request_count: usize,
        need_jacobian: bool,
    ) -> Result<(), ThermalSolverError> {
        let row_count = self.interior_exchange_state.needed_rows.len();
        let m = self.interior_exchange_state.correction_columns.len();
        let n_surface = self.config.interior_exchange.radiation_surfaces.len();
        let n_window = self.config.interior_exchange.window_surfaces.len();
        let n_tarp = self.config.interior_convection_surfaces.len();

        let mut base_temps = std::mem::take(&mut self.interior_exchange_state.radiation_base_temps);
        let mut base_windows =
            std::mem::take(&mut self.interior_exchange_state.window_base_zone_temps);
        let mut d_cur = std::mem::take(&mut self.interior_exchange_state.new_d);
        let mut warm_d = std::mem::take(&mut self.interior_exchange_state.warm_d);
        let mut surface_sens = std::mem::take(
            &mut self
                .interior_exchange_state
                .capacity_surface_sensitivity_buf,
        );
        let mut window_sens =
            std::mem::take(&mut self.interior_exchange_state.capacity_window_gain_buf);
        let mut dd = std::mem::take(&mut self.interior_exchange_state.multi_zone_dd_dz);
        let mut dx0 = std::mem::take(&mut self.interior_exchange_state.multi_zone_dx0_dz);
        let mut dq = std::mem::take(&mut self.interior_exchange_state.multi_zone_tarp_dq_dz);
        let mut state_rows =
            std::mem::take(&mut self.interior_exchange_state.multi_zone_state_rows);
        let mut trial_u = std::mem::take(&mut self.ideal_convection_trial_u);

        let outcome = (|| -> Result<(), ThermalSolverError> {
            trial_u.copy_from(&self.ideal_background_buf);
            for pos in 0..request_count {
                let zone_idx = self.ideal_order[pos];
                let (_, input_col, _) = self.zone_solve_indices[zone_idx];
                trial_u[input_col] = self.ideal_capacities[pos];
            }

            for local in 0..row_count {
                let row = self.interior_exchange_state.needed_rows[local];
                let mut value = self.ideal_base_state[row];
                for pos in 0..request_count {
                    value += self.interior_exchange_state.multi_zone_response_rows
                        [pos * row_count + local]
                        * self.ideal_capacities[pos];
                }
                state_rows[local] = value;
            }

            for i in 0..n_surface {
                let surface = &self.config.interior_exchange.radiation_surfaces[i];
                let mut t = radiation_direct_temperature_from_input(surface, trial_u.as_slice());
                for &(row, weight) in &surface.temp_from_state {
                    let local = self.interior_exchange_state.row_local[row];
                    t += weight * state_rows[local];
                }
                base_temps[i] = t;
            }
            for slot in 0..n_window {
                let window = &self.config.interior_exchange.window_surfaces[slot];
                let local = self.interior_exchange_state.row_local[window.zone_state_row];
                base_windows[slot] = state_rows[local];
            }

            {
                let Self {
                    config,
                    interior_exchange_state: state,
                    ..
                } = self;
                let exchange = &config.interior_exchange;
                let warm = Some(&warm_d[..m]);
                let ok = state.run_fixpoint_newton(
                    exchange,
                    &base_temps[..n_surface],
                    &base_windows[..n_window],
                    warm,
                    None,
                    None,
                    None,
                );
                if !ok {
                    state
                        .run_fixpoint_fixed_point(
                            exchange,
                            &base_temps[..n_surface],
                            &base_windows[..n_window],
                            warm,
                        )
                        .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                            detail: format!(
                                "multi-zone interior-exchange correction failed: {err}"
                            ),
                        })?;
                }
                d_cur[..m].copy_from_slice(&state.correction_d[..m]);
            }

            for local in 0..row_count {
                let row = self.interior_exchange_state.needed_rows[local];
                let mut value = state_rows[local];
                for j in 0..m {
                    value +=
                        self.interior_exchange_state.correction_responses[local * m + j] * d_cur[j];
                }
                state_rows[local] = value;
                self.interior_convection_base_next[row] = value;
            }
            for j in 0..m {
                let col = self.interior_exchange_state.correction_columns[j];
                trial_u[col] += d_cur[j];
            }
            if n_tarp > 0 {
                self.interior_convection_surface_fluxes_with_warm(&trial_u, false)
                    .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                        detail: format!("multi-zone TARP convection solve failed: {err}"),
                    })?;
            }

            for pos in 0..request_count {
                let mut temp = self.ideal_base_temps[pos];
                for col_pos in 0..request_count {
                    temp += self.ideal_gain_matrix[pos * request_count + col_pos]
                        * self.ideal_capacities[col_pos];
                }
                for c in 0..m {
                    temp += self.interior_exchange_state.multi_zone_correction_coeff[pos * m + c]
                        * d_cur[c];
                }
                for s in 0..n_tarp {
                    temp += self.ideal_convection_coeff[pos * n_tarp + s]
                        * self.interior_convection_flux_buf[s];
                }
                self.ideal_final_temps[pos] = temp;
            }

            if need_jacobian {
                for col_pos in 0..request_count {
                    let zone_idx = self.ideal_order[col_pos];
                    let (_, zone_col_k, _) = self.zone_solve_indices[zone_idx];
                    for i in 0..n_surface {
                        let surface = &self.config.interior_exchange.radiation_surfaces[i];
                        let mut sens = radiation_direct_input_weight(surface, zone_col_k);
                        for &(local, weight) in
                            &self.interior_exchange_state.radiation_state_terms[i]
                        {
                            sens += weight
                                * self.interior_exchange_state.multi_zone_response_rows
                                    [col_pos * row_count + local];
                        }
                        surface_sens[i] = sens;
                    }
                    for slot in 0..n_window {
                        let local = self.interior_exchange_state.window_zone_local[slot];
                        window_sens[slot] = self.interior_exchange_state.multi_zone_response_rows
                            [col_pos * row_count + local];
                    }
                    {
                        let Self {
                            config,
                            interior_exchange_state: state,
                            ..
                        } = self;
                        let ok = state.run_fixpoint_newton(
                            &config.interior_exchange,
                            &base_temps[..n_surface],
                            &base_windows[..n_window],
                            Some(&d_cur[..m]),
                            Some(&mut dd[..m]),
                            Some(&surface_sens[..n_surface]),
                            Some(&window_sens[..n_window]),
                        );
                        if !ok {
                            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                                detail: "multi-zone interior-exchange correction derivative failed"
                                    .to_string(),
                            });
                        }
                    }
                    if n_tarp > 0 {
                        for i in 0..n_tarp {
                            let surface = &self.config.interior_convection_surfaces[i];
                            let mut t_sens = convection_direct_input_weight(surface, zone_col_k);
                            for j in 0..m {
                                t_sens += self.interior_exchange_state.tarp_direct_weight_corr
                                    [i * m + j]
                                    * dd[j];
                            }
                            for &(local, weight) in
                                &self.interior_exchange_state.convection_state_terms[i]
                            {
                                let mut ds = self.interior_exchange_state.multi_zone_response_rows
                                    [col_pos * row_count + local];
                                for j in 0..m {
                                    ds += self.interior_exchange_state.correction_responses
                                        [local * m + j]
                                        * dd[j];
                                }
                                t_sens += weight * ds;
                            }
                            let zone_local =
                                self.interior_exchange_state.row_local[surface.zone_state_row];
                            let mut zone_sens = self
                                .interior_exchange_state
                                .multi_zone_response_rows[col_pos * row_count + zone_local];
                            for j in 0..m {
                                zone_sens += self.interior_exchange_state.correction_responses
                                    [zone_local * m + j]
                                    * dd[j];
                            }
                            dx0[i] = t_sens - zone_sens;
                        }
                        if !self.interior_convection_tarp_flux_derivative(
                            &dx0[..n_tarp],
                            &mut dq[..n_tarp],
                        ) {
                            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                                detail: "multi-zone TARP flux derivative failed".to_string(),
                            });
                        }
                    } else {
                        dq[..0].fill(0.0);
                    }
                    for row_pos in 0..request_count {
                        let mut deriv = self.ideal_gain_matrix[row_pos * request_count + col_pos];
                        for c in 0..m {
                            deriv += self.interior_exchange_state.multi_zone_correction_coeff
                                [row_pos * m + c]
                                * dd[c];
                        }
                        for s in 0..n_tarp {
                            deriv += self.ideal_convection_coeff[row_pos * n_tarp + s] * dq[s];
                        }
                        if !deriv.is_finite() {
                            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                                detail: "non-finite multi-zone interior-exchange derivative"
                                    .to_string(),
                            });
                        }
                        self.interior_exchange_state.multi_zone_jac
                            [row_pos * request_count + col_pos] = deriv;
                    }
                }
                self.interior_exchange_state.correction_d[..m].copy_from_slice(&d_cur[..m]);
            }

            warm_d[..m].copy_from_slice(&d_cur[..m]);
            Ok(())
        })();

        self.interior_exchange_state.radiation_base_temps = base_temps;
        self.interior_exchange_state.window_base_zone_temps = base_windows;
        self.interior_exchange_state.new_d = d_cur;
        self.interior_exchange_state.warm_d = warm_d;
        self.interior_exchange_state
            .capacity_surface_sensitivity_buf = surface_sens;
        self.interior_exchange_state.capacity_window_gain_buf = window_sens;
        self.interior_exchange_state.multi_zone_dd_dz = dd;
        self.interior_exchange_state.multi_zone_dx0_dz = dx0;
        self.interior_exchange_state.multi_zone_tarp_dq_dz = dq;
        self.interior_exchange_state.multi_zone_state_rows = state_rows;
        self.ideal_convection_trial_u = trial_u;
        outcome
    }

    pub(in crate::thermal_solver) fn solve_joint_exact_capacities(
        &mut self,
        request_count: usize,
        out: &mut Vec<(ZoneId, f64)>,
    ) -> Result<(), ThermalSolverError> {
        self.ensure_multi_zone_exchange_scratch(request_count)?;
        self.build_interior_exchange_operator().map_err(|err| {
            ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!("multi-zone interior-exchange operator build failed: {err}"),
            }
        })?;
        self.interior_exchange_state.invalidate_capacity_cache();
        self.prepare_multi_zone_correction_output_coefficients(request_count)?;
        self.interior_exchange_state.warm_d.fill(0.0);
        for pos in 0..request_count {
            let kind = self.ideal_target_kind[pos];
            self.ideal_active[pos] = kind == TARGET_KIND_FIXED;
            self.ideal_targets[pos] = if kind == TARGET_KIND_COOLING {
                self.ideal_cool_bounds[pos]
            } else {
                self.ideal_heat_bounds[pos]
            };
            self.ideal_capacities[pos] = self.ideal_neutral_buf[pos];
        }
        for iteration in 0..=MULTI_ZONE_CAPACITY_MAX_ACTIVE_SET {
            self.solve_active_exact_newton(request_count)?;
            let mut band_changed = false;
            for pos in 0..request_count {
                let kind = self.ideal_target_kind[pos];
                let heat = self.ideal_heat_bounds[pos];
                let cool = self.ideal_cool_bounds[pos];
                let final_temp = self.ideal_final_temps[pos];
                match kind {
                    TARGET_KIND_HEATING => {
                        if self.ideal_active[pos] {
                            let share = self.ideal_capacities[pos] - self.ideal_neutral_buf[pos];
                            if share <= 0.0 {
                                self.ideal_active[pos] = false;
                                band_changed = true;
                            }
                        } else if final_temp < heat {
                            self.ideal_active[pos] = true;
                            self.ideal_targets[pos] = heat;
                            band_changed = true;
                        }
                    }
                    TARGET_KIND_COOLING => {
                        if self.ideal_active[pos] {
                            let share = self.ideal_capacities[pos] - self.ideal_neutral_buf[pos];
                            if share >= 0.0 {
                                self.ideal_active[pos] = false;
                                band_changed = true;
                            }
                        } else if final_temp > cool {
                            self.ideal_active[pos] = true;
                            self.ideal_targets[pos] = cool;
                            band_changed = true;
                        }
                    }
                    TARGET_KIND_BAND => {
                        if self.ideal_active[pos] {
                            let share = self.ideal_capacities[pos] - self.ideal_neutral_buf[pos];
                            let on_heat = self.ideal_targets[pos].to_bits() == heat.to_bits();
                            if (on_heat && share <= 0.0) || (!on_heat && share >= 0.0) {
                                self.ideal_active[pos] = false;
                                self.ideal_targets[pos] = heat;
                                band_changed = true;
                            }
                        } else if final_temp < heat {
                            self.ideal_active[pos] = true;
                            self.ideal_targets[pos] = heat;
                            band_changed = true;
                        } else if final_temp > cool {
                            self.ideal_active[pos] = true;
                            self.ideal_targets[pos] = cool;
                            band_changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if !band_changed {
                for pos in 0..request_count {
                    let zone = self.ideal_request_zones[pos];
                    let hvac_share = if self.ideal_active[pos]
                        || self.ideal_target_kind[pos] == TARGET_KIND_FIXED
                    {
                        self.ideal_capacities[pos] - self.ideal_neutral_buf[pos]
                    } else {
                        0.0
                    };
                    self.last_good_capacity_w.insert(zone, hvac_share);
                    self.ideal_capacity_failure_counts.remove(&zone);
                    out.push((zone, hvac_share));
                }
                return Ok(());
            }
            if iteration == MULTI_ZONE_CAPACITY_MAX_ACTIVE_SET {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "coupled multi-zone interior-exchange active set did not converge in {MULTI_ZONE_CAPACITY_MAX_ACTIVE_SET} iterations"
                    ),
                });
            }
        }
        Err(ThermalSolverError::IdealCapacitySolveFailed {
            detail: "multi-zone interior-exchange active set terminated unexpectedly".to_string(),
        })
    }
}

fn state_zone_to_requested(
    zone_idx: usize,
    zone_solve_indices: &[(ZoneId, usize, usize)],
) -> ZoneId {
    zone_solve_indices[zone_idx].0
}
