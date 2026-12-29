use super::response_basis::*;
use super::*;

pub(super) fn validate_window_pressure(pressure_pa: f64) -> Result<(), HaresError> {
    if !(pressure_pa.is_finite() && pressure_pa > 0.0) {
        return Err(HaresError::Envelope(format!(
            "window interior convection site pressure {pressure_pa} Pa must be finite and positive"
        )));
    }
    Ok(())
}

pub(super) fn validate_window_humidity(
    zone_id: ZoneId,
    humidity_ratio: f64,
) -> Result<(), HaresError> {
    if !(humidity_ratio.is_finite() && humidity_ratio >= 0.0) {
        return Err(HaresError::Envelope(format!(
            "window interior convection zone {zone_id:?} humidity ratio {humidity_ratio} \
             must be finite and non-negative"
        )));
    }
    Ok(())
}

impl ThermalSolver {
    /// Checks that `env` carries every configured window zone, a positive
    /// site pressure, and non-negative humidity ratios so
    /// [`Self::capture_interior_exchange_environment`] cannot fail after a
    /// restore has already mutated the solver.
    pub(in crate::thermal_solver) fn validate_interior_exchange_environment(
        &self,
        env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        if self.config.interior_exchange.window_surfaces.is_empty() {
            return Ok(());
        }
        let pressure_pa = env.weather.pressure_pa();
        validate_window_pressure(pressure_pa)?;
        for window in &self.config.interior_exchange.window_surfaces {
            let zone = env
                .zones
                .iter()
                .find(|zone| zone.id == window.zone_id)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "window interior convection zone {:?} is missing from the environment",
                        window.zone_id
                    ))
                })?;
            validate_window_humidity(window.zone_id, zone.humidity_ratio)?;
        }
        Ok(())
    }

    /// Captures the environment values the window ISO 15099 correlation reads:
    /// site pressure and each window zone's solved humidity ratio.
    pub(in crate::thermal_solver) fn capture_interior_exchange_environment(
        &mut self,
        env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        let pressure_pa = env.weather.pressure_pa();
        if self.config.interior_exchange.window_surfaces.is_empty() {
            return Ok(());
        }
        validate_window_pressure(pressure_pa)?;
        self.interior_exchange_state.pressure_pa = pressure_pa;
        for (slot, window) in self
            .config
            .interior_exchange
            .window_surfaces
            .iter()
            .enumerate()
        {
            let zone = env
                .zones
                .iter()
                .find(|zone| zone.id == window.zone_id)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "window interior convection zone {:?} is missing from the environment",
                        window.zone_id
                    ))
                })?;
            validate_window_humidity(window.zone_id, zone.humidity_ratio)?;
            self.interior_exchange_state.window_humidity[slot] = zone.humidity_ratio;
        }
        Ok(())
    }

    /// Advances the active state-space model one step from the cached `N*x`
    /// into the interior projection's needed state rows using the active
    /// coupling operator when present.
    fn predict_linear_step_rows_into(
        &mut self,
        u: &DVector<f64>,
        out: &mut DVector<f64>,
        context: &'static str,
    ) -> Result<(), HaresError> {
        self.ensure_n_x(false);
        let rows = self.interior_exchange_state.needed_rows();
        let coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        let result = {
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let n_x = self.solve_scratch.n_x();
            if coupled {
                model.step_rows_with_column_coupling_from_nx_into(
                    n_x,
                    u,
                    rows,
                    out.as_mut_slice(),
                    &mut self.woodbury_scratch,
                )
            } else {
                model.step_rows_from_nx_into(n_x, u, rows, out.as_mut_slice())
            }
        };
        result.map_err(|err| HaresError::Envelope(format!("{context}: {err}")))
    }

    /// Add the dynamic interior-exchange contributions to every configured
    /// window diagnostic. Surface temperatures and each enclosure's exact-T^4
    /// correction are evaluated once at the committed state and corrected input.
    pub(in crate::thermal_solver) fn apply_dynamic_window_diagnostic_residuals(
        &mut self,
        u: &DVector<f64>,
    ) {
        let Self {
            config,
            x,
            interior_exchange_state: state,
            window_diagnostic_residual_w,
            ..
        } = self;
        let u_slice = u.as_slice();
        for (surface_idx, surface) in config
            .interior_exchange
            .radiation_surfaces
            .iter()
            .enumerate()
        {
            let mut temperature = surface.r_th_k_w * u_slice[surface.input_col];
            for &(row, weight) in &surface.temp_from_state {
                temperature += weight * x[row];
            }
            for &(col, weight) in &surface.temp_from_ext {
                temperature += weight * u_slice[col];
            }
            for &(col, weight) in &surface.cross_surface_inputs {
                temperature += weight * u_slice[col];
            }
            state.radiation_temps_buf[surface_idx] = temperature;
        }
        for (enclosure_idx, enclosure) in config
            .interior_exchange
            .radiation_enclosures
            .iter()
            .enumerate()
        {
            let start = enclosure.surface_start;
            let len = enclosure.surface_len;
            let end = start + len;
            if !config
                .interior_exchange
                .window_surfaces
                .iter()
                .any(|window| {
                    (start..end).contains(&window.radiation_surface_index)
                        && window.diagnostic_index.is_some()
                })
            {
                continue;
            }
            state.enclosure_coeffs[enclosure_idx].exact_correction_w_into_slice(
                &state.radiation_ea[start..end],
                &state.radiation_linear_h_area[start..end],
                &state.radiation_temps_buf[start..end],
                &mut state.radiation_delta_buf[..len],
            );
            for (slot, window) in config.interior_exchange.window_surfaces.iter().enumerate() {
                if !(start..end).contains(&window.radiation_surface_index) {
                    continue;
                }
                let Some(diag_idx) = window.diagnostic_index else {
                    continue;
                };
                let glass_c = state.radiation_temps_buf[window.radiation_surface_index];
                let zone_c = x[window.zone_state_row];
                let h_live = state.prepared_window_convection[slot].h_w_m2_k(
                    glass_c,
                    zone_c,
                    state.pressure_pa,
                    state.window_humidity[slot],
                );
                let convection_w =
                    (h_live - window.h_static_w_m2_k) * window.area_m2 * (glass_c - zone_c);
                let longwave_w = state.radiation_delta_buf[window.radiation_surface_index - start];
                window_diagnostic_residual_w[diag_idx] += convection_w + longwave_w;
            }
        }
    }

    /// Applies the exact-T^4 interior longwave and dynamic window-convection
    /// corrections to the step input vector using the environment's site
    /// pressure and solved zone humidity, then the existing TARP convection
    /// projection.
    pub(in crate::thermal_solver) fn apply_interior_exchange_forcing(
        &mut self,
        u: &mut DVector<f64>,
        env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        if self.config.interior_exchange.is_active() {
            self.capture_interior_exchange_environment(env)?;
            if self.try_apply_cached_capacity_exchange(u) {
                return Ok(());
            }
            // A replay miss invalidates the cached result. Its correction must
            // not seed this solve: identical delivered inputs must produce the
            // same state whether or not a capacity solve populated the cache.
            self.apply_interior_exchange_core(u)?;
            if !self.config.interior_convection_surfaces.is_empty() {
                self.apply_interior_convection_forcing_from_base_next(u)?;
            }
        } else if !self.config.interior_convection_surfaces.is_empty() {
            self.apply_interior_convection_forcing(u)?;
        }
        Ok(())
    }

    /// Applies the combined interior-exchange projection using the most
    /// recently captured pressure and window-zone humidity (the design-day
    /// sizing path, which has no live environment state).
    pub(in crate::thermal_solver) fn apply_interior_exchange_forcing_at(
        &mut self,
        u: &mut DVector<f64>,
    ) -> Result<(), HaresError> {
        if self.config.interior_exchange.is_active() {
            if self.try_apply_cached_capacity_exchange(u) {
                return Ok(());
            }
            self.apply_interior_exchange_core(u)?;
            if !self.config.interior_convection_surfaces.is_empty() {
                self.apply_interior_convection_forcing_from_base_next(u)?;
            }
        } else if !self.config.interior_convection_surfaces.is_empty() {
            self.apply_interior_convection_forcing(u)?;
        }
        Ok(())
    }

    fn apply_interior_convection_forcing_from_base_next(
        &mut self,
        u: &mut DVector<f64>,
    ) -> Result<(), HaresError> {
        if self.config.interior_convection_surfaces.is_empty() {
            return Ok(());
        }
        self.interior_convection_surface_fluxes_with_warm(u, false)
            .map_err(|err| HaresError::Envelope(err.to_string()))?;
        self.apply_interior_convection_flux_buf(u);
        Ok(())
    }

    /// Applies the exact interior correction cached by the capacity root solve
    /// when the integration phase presents the identical raw input vector
    /// under the same operator and environment, avoiding a duplicate nonlinear
    /// solve. Any mismatch invalidates the one-step cache and returns false.
    fn try_apply_cached_capacity_exchange(&mut self, u: &mut DVector<f64>) -> bool {
        if !self.interior_exchange_state.capacity_cache_valid {
            return false;
        }
        let state = &self.interior_exchange_state;
        let matches = state.capacity_cache_model == self.active_flow_model
            && state.capacity_cache_coupling_generation
                == self.woodbury_scratch.coupling_generation()
            && state.capacity_cache_pressure_pa.to_bits() == state.pressure_pa.to_bits()
            && exact_bits_eq(&state.capacity_cache_humidity, &state.window_humidity)
            && exact_bits_eq(u.as_slice(), state.capacity_cache_raw_u.as_slice());
        if !matches {
            self.interior_exchange_state.capacity_cache_valid = false;
            return false;
        }
        let Self {
            interior_exchange_state: state,
            interior_convection_flux_buf,
            ..
        } = self;
        let n_tarp = interior_convection_flux_buf.len();
        for j in 0..state.correction_columns.len() {
            let col = state.correction_columns[j];
            u[col] += state.capacity_cache_d[j];
        }
        state.correction_d.copy_from_slice(&state.capacity_cache_d);
        if n_tarp <= state.capacity_cache_flux.len() {
            interior_convection_flux_buf[..n_tarp]
                .copy_from_slice(&state.capacity_cache_flux[..n_tarp]);
        }
        state.capacity_cache_valid = false;
        self.apply_interior_convection_flux_buf(u);
        true
    }

    fn apply_interior_exchange_core(&mut self, u: &mut DVector<f64>) -> Result<(), HaresError> {
        if !self.config.interior_exchange.is_active() {
            return Ok(());
        }
        let mut base_state = std::mem::take(&mut self.interior_exchange_state.step_base_state);
        let mut base_temps = std::mem::take(&mut self.interior_exchange_state.radiation_base_temps);
        let mut base_window_temps =
            std::mem::take(&mut self.interior_exchange_state.window_base_zone_temps);
        let result = (|| -> Result<(), HaresError> {
            self.predict_linear_step_rows_into(u, &mut base_state, "interior exchange prediction")?;
            self.apply_doorway_operator_to_needed_rows(base_state.as_mut_slice())?;
            {
                let row_local = self.interior_exchange_state.row_local_basis();
                for (i, surface) in self
                    .config
                    .interior_exchange
                    .radiation_surfaces
                    .iter()
                    .enumerate()
                {
                    let t =
                        reconstruct_surface_temp_rows(surface, base_state.as_slice(), row_local, u);
                    if !t.is_finite() {
                        return Err(HaresError::Envelope(format!(
                            "interior radiation surface {i} reconstructed a non-finite temperature {t}"
                        )));
                    }
                    base_temps[i] = t;
                }
                for (slot, window) in self
                    .config
                    .interior_exchange
                    .window_surfaces
                    .iter()
                    .enumerate()
                {
                    base_window_temps[slot] = base_state[row_local[window.zone_state_row]];
                }
            }
            self.build_interior_exchange_operator()?;
            {
                let state = &mut self.interior_exchange_state;
                let exchange = &self.config.interior_exchange;
                state.run_fixpoint_fixed_point(exchange, &base_temps, &base_window_temps, None)?;
            }
            let m = self.interior_exchange_state.correction_columns.len();
            for j in 0..m {
                let col = self.interior_exchange_state.correction_columns[j];
                let delta = self.interior_exchange_state.correction_d[j];
                u[col] += delta;
            }
            if !self.config.interior_convection_surfaces.is_empty() {
                let dest = self.interior_convection_base_next.as_mut_slice();
                let state = &self.interior_exchange_state;
                let rows = state.needed_rows();
                let d_slice = &state.correction_d[..m];
                for (local, &row) in rows.iter().enumerate() {
                    let mut value = base_state[local];
                    let response = &state.correction_responses[local * m..(local + 1) * m];
                    for (&coefficient, &delta) in response.iter().zip(d_slice) {
                        value += coefficient * delta;
                    }
                    dest[row] = value;
                }
            }
            Ok(())
        })();
        self.interior_exchange_state.step_base_state = base_state;
        self.interior_exchange_state.radiation_base_temps = base_temps;
        self.interior_exchange_state.window_base_zone_temps = base_window_temps;
        result
    }

    /// Builds the active operator's temperature-sensitivity matrix and zone
    /// response columns for the configured correction columns.
    pub(super) fn build_interior_exchange_operator(&mut self) -> Result<(), HaresError> {
        if !self.config.interior_exchange.is_active() {
            return Ok(());
        }
        let active_flow_model = self.active_flow_model;
        let coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        let coupling_signature = self.active_woodbury_operator_signature();
        if self.interior_exchange_state.operator_valid
            && self.interior_exchange_state.operator_model == active_flow_model
            && (!coupled
                || (coupling_signature.is_some()
                    && self.interior_exchange_state.operator_coupling_generation
                        == coupling_signature.unwrap_or(u64::MAX)))
            && self.interior_exchange_state.operator_coupled == coupled
        {
            return Ok(());
        }
        self.ensure_doorway_operator()?;
        let Self {
            model,
            config,
            interior_exchange_state: state,
            woodbury_scratch,
            interior_convection_responses,
            interior_convection_coupled_responses,
            interior_convection_r_port_buf,
            interior_convection_r_port_const,
            doorway_connections,
            last_mixing,
            doorway_lu,
            doorway_rhs_buf,
            doorway_g_buf,
            doorway_operator_active,
            ..
        } = self;
        let active_model = match active_flow_model {
            Some(idx) => &config.ventilation.flow_models[idx].model,
            None => model,
        };
        let model_response = match active_flow_model {
            None => &interior_convection_responses.base,
            Some(idx) => interior_convection_responses
                .variants
                .get(idx)
                .ok_or_else(|| HaresError::Envelope("missing interior transfer response".into()))?,
        };
        let InteriorExchangeState {
            correction_columns,
            correction_responses,
            temperature_sensitivity,
            window_zone_sensitivity,
            radiation_ea_weight,
            radiation_linear_h_area,
            radiation_linear_grad,
            fixpoint_rhs_buf,
            model_bases,
            needed_rows,
            coupling_raw_states_buf,
            coupling_dq_buf,
            coupling_u_rows_buf,
            coupling_input_cols_buf,
            correction_dq_buf,
            row_local,
            surface_direct_weight,
            radiation_state_terms,
            window_zone_local,
            ..
        } = state;
        let basis_index = match active_flow_model {
            None => 0,
            Some(idx) => idx + 1,
        };
        let basis = model_bases.get(basis_index).ok_or_else(|| {
            HaresError::Envelope("interior exchange model basis is not initialized".into())
        })?;
        let m = correction_columns.len();
        let row_count = needed_rows.len();
        let n_inputs = active_model.input_dim();
        let nrows = active_model.state_dim();
        let b_slice = active_model.b_eff().as_slice();
        let m_c = if coupled {
            woodbury_scratch.coupling_count()
        } else {
            0
        };
        if coupled && m_c > 0 {
            let input_cols = woodbury_scratch.coupling_input_cols();
            for k in 0..m_c {
                let col = input_cols[k];
                coupling_input_cols_buf[k] = col;
                for (local, &row) in needed_rows.iter().enumerate() {
                    coupling_u_rows_buf[k * row_count + local] = b_slice[col * nrows + row];
                }
            }
        }
        if coupled && m_c > 0 {
            for j in 0..m {
                let col = correction_columns[j];
                for (k, &state_idx) in woodbury_scratch.coupling_state_indices().iter().enumerate()
                {
                    coupling_raw_states_buf[k] = b_slice[col * nrows + state_idx];
                }
                woodbury_scratch
                    .solve_coupling_response_into(
                        &coupling_raw_states_buf[..m_c],
                        &mut correction_dq_buf[j * m_c..(j + 1) * m_c],
                    )
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior exchange response failed: {err}"))
                    })?;
            }
            for local in 0..row_count {
                let out = &mut correction_responses[local * m..(local + 1) * m];
                out.copy_from_slice(&basis.correction_raw[local * m..(local + 1) * m]);
                for k in 0..m_c {
                    let u = coupling_u_rows_buf[k * row_count + local];
                    for j in 0..m {
                        out[j] += correction_dq_buf[j * m_c + k] * u;
                    }
                }
            }
            for surface_idx in 0..config.interior_exchange.radiation_surfaces.len() {
                let out = &mut temperature_sensitivity[surface_idx * m..(surface_idx + 1) * m];
                out.copy_from_slice(&basis.temp_sens_raw[surface_idx * m..(surface_idx + 1) * m]);
                for k in 0..m_c {
                    let coefficient =
                        basis.temp_sens_u[surface_idx * n_inputs + coupling_input_cols_buf[k]];
                    for j in 0..m {
                        out[j] += correction_dq_buf[j * m_c + k] * coefficient;
                    }
                }
            }
            for slot in 0..config.interior_exchange.window_surfaces.len() {
                let out = &mut window_zone_sensitivity[slot * m..(slot + 1) * m];
                out.copy_from_slice(&basis.window_sens_raw[slot * m..(slot + 1) * m]);
                for k in 0..m_c {
                    let coefficient =
                        basis.window_sens_u[slot * n_inputs + coupling_input_cols_buf[k]];
                    for j in 0..m {
                        out[j] += correction_dq_buf[j * m_c + k] * coefficient;
                    }
                }
            }
        } else {
            correction_responses.copy_from_slice(&basis.correction_raw[..row_count * m]);
            temperature_sensitivity[..config.interior_exchange.radiation_surfaces.len() * m]
                .copy_from_slice(&basis.temp_sens_raw);
            window_zone_sensitivity[..config.interior_exchange.window_surfaces.len() * m]
                .copy_from_slice(&basis.window_sens_raw);
        }
        if *doorway_operator_active {
            Self::apply_doorway_operator_to_row_columns(
                doorway_connections,
                last_mixing,
                doorway_lu,
                doorway_rhs_buf,
                doorway_g_buf,
                nrows,
                needed_rows,
                row_local,
                correction_responses,
                m,
                false,
            )?;
            for surface_idx in 0..config.interior_exchange.radiation_surfaces.len() {
                let out = &mut temperature_sensitivity[surface_idx * m..(surface_idx + 1) * m];
                out.copy_from_slice(&surface_direct_weight[surface_idx * m..(surface_idx + 1) * m]);
                for &(local, weight) in &radiation_state_terms[surface_idx] {
                    let response = &correction_responses[local * m..(local + 1) * m];
                    for (slot, &value) in out.iter_mut().zip(response.iter()) {
                        *slot += weight * value;
                    }
                }
            }
            for slot in 0..config.interior_exchange.window_surfaces.len() {
                let local = window_zone_local[slot];
                window_zone_sensitivity[slot * m..(slot + 1) * m]
                    .copy_from_slice(&correction_responses[local * m..(local + 1) * m]);
            }
        }
        for enclosure in config.interior_exchange.radiation_enclosures.iter() {
            let start = enclosure.surface_start;
            let len = enclosure.surface_len;
            for j in 0..m {
                let mut ea_projection = 0.0_f64;
                for l in 0..len {
                    ea_projection += radiation_ea_weight[start + l]
                        * temperature_sensitivity[(start + l) * m + j];
                }
                fixpoint_rhs_buf[j] = ea_projection;
            }
            for i in 0..len {
                let linear = radiation_linear_h_area[start + i];
                let offset = (start + i) * m;
                for j in 0..m {
                    radiation_linear_grad[offset + j] = -linear * fixpoint_rhs_buf[j];
                }
            }
        }
        let n_tarp = config.interior_convection_surfaces.len();
        if coupled && m_c > 0 {
            for j in 0..n_tarp {
                let response_raw = model_response.d[j].as_slice();
                for (k, &state_idx) in woodbury_scratch.coupling_state_indices().iter().enumerate()
                {
                    coupling_raw_states_buf[k] = response_raw[state_idx];
                }
                woodbury_scratch
                    .solve_coupling_response_into(
                        &coupling_raw_states_buf[..m_c],
                        &mut coupling_dq_buf[..m_c],
                    )
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior convection response failed: {err}"))
                    })?;
                for local in 0..row_count {
                    let mut value = basis.tarp_raw_rows[local * n_tarp + j];
                    for k in 0..m_c {
                        value += coupling_dq_buf[k] * coupling_u_rows_buf[k * row_count + local];
                    }
                    interior_convection_coupled_responses[j * row_count + local] = value;
                }
                for i in 0..n_tarp {
                    let mut value = -interior_convection_r_port_const[i * n_tarp + j]
                        + basis.r_port_raw[i * n_tarp + j];
                    for k in 0..m_c {
                        value += coupling_dq_buf[k]
                            * basis.r_port_u[i * n_inputs + coupling_input_cols_buf[k]];
                    }
                    interior_convection_r_port_buf[i * n_tarp + j] = value;
                }
            }
        } else {
            for j in 0..n_tarp {
                for local in 0..row_count {
                    interior_convection_coupled_responses[j * row_count + local] =
                        basis.tarp_raw_rows[local * n_tarp + j];
                }
                for i in 0..n_tarp {
                    interior_convection_r_port_buf[i * n_tarp + j] =
                        -interior_convection_r_port_const[i * n_tarp + j]
                            + basis.r_port_raw[i * n_tarp + j];
                }
            }
        }
        if *doorway_operator_active && n_tarp > 0 {
            Self::apply_doorway_operator_to_row_columns(
                doorway_connections,
                last_mixing,
                doorway_lu,
                doorway_rhs_buf,
                doorway_g_buf,
                nrows,
                needed_rows,
                row_local,
                interior_convection_coupled_responses,
                n_tarp,
                false,
            )?;
            for j in 0..n_tarp {
                let response_buf =
                    &interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                for i in 0..n_tarp {
                    let surface = &config.interior_convection_surfaces[i];
                    interior_convection_r_port_buf[i * n_tarp + j] =
                        super::super::interior_convection::interior_convection_r_port_entry_rows_with_const(
                            surface,
                            response_buf,
                            row_local,
                            interior_convection_r_port_const[i * n_tarp + j],
                        );
                }
            }
        }
        for i in 0..n_tarp {
            let r_eff = interior_convection_r_port_buf[i * n_tarp + i];
            super::super::interior_convection::validate_diagonal_port(
                i,
                &config.interior_convection_surfaces[i],
                r_eff,
            )
            .map_err(|err| HaresError::Envelope(err.to_string()))?;
        }
        let token = super::super::ActiveModelToken(active_flow_model);
        self.interior_convection_r_port_validated = true;
        self.interior_convection_r_port_valid_model = Some(token);
        self.interior_convection_r_port_valid_generation = coupling_signature.unwrap_or(u64::MAX);
        self.interior_convection_r_port_valid_coupled = coupled;
        self.interior_exchange_state.operator_valid = true;
        self.interior_exchange_state.operator_model = active_flow_model;
        self.interior_exchange_state.operator_coupling_generation =
            coupling_signature.unwrap_or(u64::MAX);
        self.interior_exchange_state.operator_coupled = coupled;
        self.interior_exchange_state.operator_version = self
            .interior_exchange_state
            .operator_version
            .wrapping_add(1);
        Ok(())
    }
}
