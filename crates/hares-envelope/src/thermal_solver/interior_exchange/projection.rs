use super::*;
use crate::thermal_solver::doorway::RowBlockLayout;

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

#[inline(always)]
fn fill_two_weighted_const<const M: usize>(
    out: &mut [f64],
    raw: &[f64],
    dq0: &[f64],
    dq1: &[f64],
    u0: f64,
    u1: f64,
) {
    let out_arr: &mut [f64; M] = (&mut out[..M]).try_into().expect("correction dimension");
    let raw_arr: &[f64; M] = raw[..M].try_into().expect("correction dimension");
    let dq0_arr: &[f64; M] = dq0[..M].try_into().expect("correction dimension");
    let dq1_arr: &[f64; M] = dq1[..M].try_into().expect("correction dimension");
    let mut j = 0usize;
    while j + 1 < M {
        let mut v0 = raw_arr[j];
        v0 += dq0_arr[j] * u0;
        v0 += dq1_arr[j] * u1;
        let mut v1 = raw_arr[j + 1];
        v1 += dq0_arr[j + 1] * u0;
        v1 += dq1_arr[j + 1] * u1;
        out_arr[j] = v0;
        out_arr[j + 1] = v1;
        j += 2;
    }
    if j < M {
        let mut value = raw_arr[j];
        value += dq0_arr[j] * u0;
        value += dq1_arr[j] * u1;
        out_arr[j] = value;
    }
}

#[inline(always)]
fn fill_two_weighted(
    out: &mut [f64],
    raw: &[f64],
    dq0: &[f64],
    dq1: &[f64],
    u0: f64,
    u1: f64,
    m: usize,
) {
    match m {
        14 => fill_two_weighted_const::<14>(out, raw, dq0, dq1, u0, u1),
        6 => fill_two_weighted_const::<6>(out, raw, dq0, dq1, u0, u1),
        _ => {
            for j in 0..m {
                let mut value = raw[j];
                value += dq0[j] * u0;
                value += dq1[j] * u1;
                out[j] = value;
            }
        }
    }
}

#[inline(always)]
fn fill_one_weighted_const<const M: usize>(out: &mut [f64], raw: &[f64], dq: &[f64], u: f64) {
    let out_arr: &mut [f64; M] = (&mut out[..M]).try_into().expect("correction dimension");
    let raw_arr: &[f64; M] = raw[..M].try_into().expect("correction dimension");
    let dq_arr: &[f64; M] = dq[..M].try_into().expect("correction dimension");
    let mut j = 0usize;
    while j + 1 < M {
        let v0 = raw_arr[j] + dq_arr[j] * u;
        let v1 = raw_arr[j + 1] + dq_arr[j + 1] * u;
        out_arr[j] = v0;
        out_arr[j + 1] = v1;
        j += 2;
    }
    if j < M {
        out_arr[j] = raw_arr[j] + dq_arr[j] * u;
    }
}

#[inline(always)]
fn fill_one_weighted(out: &mut [f64], raw: &[f64], dq: &[f64], u: f64, m: usize) {
    match m {
        14 => fill_one_weighted_const::<14>(out, raw, dq, u),
        6 => fill_one_weighted_const::<6>(out, raw, dq, u),
        _ => {
            for j in 0..m {
                out[j] = raw[j] + dq[j] * u;
            }
        }
    }
}

#[inline(always)]
fn ea_projection_const<const M: usize>(
    ea_weight: &[f64],
    sensitivity: &[f64],
    len: usize,
    out: &mut [f64],
) {
    let rows = sensitivity[..len * M].as_chunks::<M>().0;
    let out_arr: &mut [f64; M] = (&mut out[..M]).try_into().expect("correction dimension");
    let mut j = 0usize;
    while j + 1 < M {
        let mut v0 = 0.0_f64;
        let mut v1 = 0.0_f64;
        for l in 0..len {
            let weight = ea_weight[l];
            let row = &rows[l];
            v0 += weight * row[j];
            v1 += weight * row[j + 1];
        }
        out_arr[j] = v0;
        out_arr[j + 1] = v1;
        j += 2;
    }
    if j < M {
        let mut value = 0.0_f64;
        for l in 0..len {
            value += ea_weight[l] * rows[l][j];
        }
        out_arr[j] = value;
    }
}

#[inline(always)]
fn ea_projection(ea_weight: &[f64], sensitivity: &[f64], len: usize, out: &mut [f64], m: usize) {
    match m {
        14 => ea_projection_const::<14>(ea_weight, sensitivity, len, out),
        6 => ea_projection_const::<6>(ea_weight, sensitivity, len, out),
        _ => {
            for j in 0..m {
                let mut value = 0.0_f64;
                for l in 0..len {
                    value += ea_weight[l] * sensitivity[l * m + j];
                }
                out[j] = value;
            }
        }
    }
}

#[inline(always)]
fn fill_linear_grad_const<const M: usize>(
    linear: &[f64],
    rhs: &[f64],
    out: &mut [f64],
    len: usize,
) {
    let rows = out[..len * M].as_chunks_mut::<M>().0;
    let rhs_arr: &[f64; M] = rhs[..M].try_into().expect("correction dimension");
    for i in 0..len {
        let weight = linear[i];
        let row = &mut rows[i];
        let mut j = 0usize;
        while j + 1 < M {
            let v0 = -weight * rhs_arr[j];
            let v1 = -weight * rhs_arr[j + 1];
            row[j] = v0;
            row[j + 1] = v1;
            j += 2;
        }
        if j < M {
            row[j] = -weight * rhs_arr[j];
        }
    }
}

#[inline(always)]
fn fill_linear_grad(linear: &[f64], rhs: &[f64], out: &mut [f64], len: usize, m: usize) {
    match m {
        14 => fill_linear_grad_const::<14>(linear, rhs, out, len),
        6 => fill_linear_grad_const::<6>(linear, rhs, out, len),
        _ => {
            for i in 0..len {
                let weight = linear[i];
                let offset = i * m;
                for j in 0..m {
                    out[offset + j] = -weight * rhs[j];
                }
            }
        }
    }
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
            let (specific_heat, humidity_factor) =
                WindowInteriorConvectionPrepared::runtime_constants(zone.humidity_ratio);
            self.interior_exchange_state.window_specific_heat[slot] = specific_heat;
            self.interior_exchange_state.window_humidity_factor[slot] = humidity_factor;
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
        if !self.config.interior_exchange.is_active() {
            return;
        }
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
            for &(col, weight) in &state.radiation_direct_terms[surface_idx] {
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
                let h_live = state.prepared_window_convection[slot].h_w_m2_k_prepared(
                    glass_c,
                    zone_c,
                    state.pressure_pa,
                    state.window_humidity[slot],
                    state.window_specific_heat[slot],
                    state.window_humidity_factor[slot],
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
            // not seed this solve: the same delivered inputs must converge to
            // the same state within solver tolerance whether or not a capacity
            // solve populated the cache.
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
                let state = &self.interior_exchange_state;
                let row_local = state.row_local_basis();
                let base_state_slice = base_state.as_slice();
                let u_slice = u.as_slice();
                for (i, surface) in self
                    .config
                    .interior_exchange
                    .radiation_surfaces
                    .iter()
                    .enumerate()
                {
                    let mut t = surface.r_th_k_w * u_slice[surface.input_col];
                    for &(local, weight) in &state.radiation_state_terms[i] {
                        t += weight * base_state_slice[local];
                    }
                    for &(col, weight) in &state.radiation_direct_terms[i] {
                        t += weight * u_slice[col];
                    }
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
                    base_window_temps[slot] = base_state_slice[row_local[window.zone_state_row]];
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
            zone_local_rows,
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
        if coupled && m_c == 2 && woodbury_scratch.coupling_is_closed_two() {
            let states = woodbury_scratch.coupling_state_indices();
            let state0 = states[0];
            let state1 = states[1];
            let input_col0 = coupling_input_cols_buf[0];
            let input_col1 = coupling_input_cols_buf[1];
            for (j, &col) in correction_columns.iter().enumerate() {
                let offset = col * nrows;
                let (dq0, dq1) = woodbury_scratch
                    .solve_closed_two_coupling_response(
                        b_slice[offset + state0],
                        b_slice[offset + state1],
                    )
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior exchange response failed: {err}"))
                    })?;
                correction_dq_buf[j] = dq0;
                correction_dq_buf[m + j] = dq1;
            }
            let dq0 = &correction_dq_buf[..m];
            let dq1 = &correction_dq_buf[m..2 * m];
            for local in 0..row_count {
                let out = &mut correction_responses[local * m..(local + 1) * m];
                let raw = &basis.correction_raw[local * m..(local + 1) * m];
                let u0 = coupling_u_rows_buf[local];
                let u1 = coupling_u_rows_buf[row_count + local];
                fill_two_weighted(out, raw, dq0, dq1, u0, u1, m);
            }
            for surface_idx in 0..config.interior_exchange.radiation_surfaces.len() {
                let out = &mut temperature_sensitivity[surface_idx * m..(surface_idx + 1) * m];
                let raw = &basis.temp_sens_raw[surface_idx * m..(surface_idx + 1) * m];
                let base = surface_idx * n_inputs;
                let coefficient0 = basis.temp_sens_u[base + input_col0];
                let coefficient1 = basis.temp_sens_u[base + input_col1];
                fill_two_weighted(out, raw, dq0, dq1, coefficient0, coefficient1, m);
            }
            for slot in 0..config.interior_exchange.window_surfaces.len() {
                let out = &mut window_zone_sensitivity[slot * m..(slot + 1) * m];
                let raw = &basis.window_sens_raw[slot * m..(slot + 1) * m];
                let base = slot * n_inputs;
                let coefficient0 = basis.window_sens_u[base + input_col0];
                let coefficient1 = basis.window_sens_u[base + input_col1];
                fill_two_weighted(out, raw, dq0, dq1, coefficient0, coefficient1, m);
            }
        } else if coupled && m_c == 1 {
            let state_idx = woodbury_scratch.coupling_state_indices()[0];
            let input_col = coupling_input_cols_buf[0];
            for (j, &col) in correction_columns.iter().enumerate() {
                let raw = b_slice[col * nrows + state_idx];
                let dq = woodbury_scratch
                    .solve_scalar_coupling_response(raw)
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior exchange response failed: {err}"))
                    })?;
                correction_dq_buf[j] = dq;
            }
            let dq_row = &correction_dq_buf[..m];
            for local in 0..row_count {
                let out = &mut correction_responses[local * m..(local + 1) * m];
                let raw = &basis.correction_raw[local * m..(local + 1) * m];
                let u = coupling_u_rows_buf[local];
                fill_one_weighted(out, raw, dq_row, u, m);
            }
            for surface_idx in 0..config.interior_exchange.radiation_surfaces.len() {
                let out = &mut temperature_sensitivity[surface_idx * m..(surface_idx + 1) * m];
                let raw = &basis.temp_sens_raw[surface_idx * m..(surface_idx + 1) * m];
                let coefficient = basis.temp_sens_u[surface_idx * n_inputs + input_col];
                fill_one_weighted(out, raw, dq_row, coefficient, m);
            }
            for slot in 0..config.interior_exchange.window_surfaces.len() {
                let out = &mut window_zone_sensitivity[slot * m..(slot + 1) * m];
                let raw = &basis.window_sens_raw[slot * m..(slot + 1) * m];
                let coefficient = basis.window_sens_u[slot * n_inputs + input_col];
                fill_one_weighted(out, raw, dq_row, coefficient, m);
            }
        } else if coupled && m_c > 0 {
            for (j, &col) in correction_columns.iter().enumerate() {
                for (raw_slot, &state_idx) in coupling_raw_states_buf[..m_c]
                    .iter_mut()
                    .zip(woodbury_scratch.coupling_state_indices().iter())
                {
                    *raw_slot = b_slice[col * nrows + state_idx];
                }
                woodbury_scratch
                    .solve_coupling_response_into(
                        &coupling_raw_states_buf[..m_c],
                        &mut coupling_dq_buf[..m_c],
                    )
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior exchange response failed: {err}"))
                    })?;
                for k in 0..m_c {
                    correction_dq_buf[k * m + j] = coupling_dq_buf[k];
                }
            }
            for local in 0..row_count {
                let out = &mut correction_responses[local * m..(local + 1) * m];
                out.copy_from_slice(&basis.correction_raw[local * m..(local + 1) * m]);
                for k in 0..m_c {
                    let u = coupling_u_rows_buf[k * row_count + local];
                    let dq_row = &correction_dq_buf[k * m..(k + 1) * m];
                    for (out_slot, &dq) in out.iter_mut().zip(dq_row.iter()) {
                        *out_slot += dq * u;
                    }
                }
            }
            for surface_idx in 0..config.interior_exchange.radiation_surfaces.len() {
                let out = &mut temperature_sensitivity[surface_idx * m..(surface_idx + 1) * m];
                out.copy_from_slice(&basis.temp_sens_raw[surface_idx * m..(surface_idx + 1) * m]);
                let coefficients =
                    &basis.temp_sens_u[surface_idx * n_inputs..(surface_idx + 1) * n_inputs];
                for k in 0..m_c {
                    let coefficient = coefficients[coupling_input_cols_buf[k]];
                    let dq_row = &correction_dq_buf[k * m..(k + 1) * m];
                    for (out_slot, &dq) in out.iter_mut().zip(dq_row.iter()) {
                        *out_slot += dq * coefficient;
                    }
                }
            }
            for slot in 0..config.interior_exchange.window_surfaces.len() {
                let out = &mut window_zone_sensitivity[slot * m..(slot + 1) * m];
                out.copy_from_slice(&basis.window_sens_raw[slot * m..(slot + 1) * m]);
                let coefficients = &basis.window_sens_u[slot * n_inputs..(slot + 1) * n_inputs];
                for k in 0..m_c {
                    let coefficient = coefficients[coupling_input_cols_buf[k]];
                    let dq_row = &correction_dq_buf[k * m..(k + 1) * m];
                    for (out_slot, &dq) in out.iter_mut().zip(dq_row.iter()) {
                        *out_slot += dq * coefficient;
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
                RowBlockLayout::RowMajor,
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
            ea_projection(
                &radiation_ea_weight[start..start + len],
                &temperature_sensitivity[start * m..(start + len) * m],
                len,
                fixpoint_rhs_buf,
                m,
            );
            fill_linear_grad(
                &radiation_linear_h_area[start..start + len],
                fixpoint_rhs_buf,
                &mut radiation_linear_grad[start * m..(start + len) * m],
                len,
                m,
            );
        }
        let n_tarp = config.interior_convection_surfaces.len();
        if coupled && m_c == 2 && woodbury_scratch.coupling_is_closed_two() {
            let states = woodbury_scratch.coupling_state_indices();
            let state0 = states[0];
            let state1 = states[1];
            let input_col0 = coupling_input_cols_buf[0];
            let input_col1 = coupling_input_cols_buf[1];
            for j in 0..n_tarp {
                let response_raw = model_response.d[j].as_slice();
                let (dq0, dq1) = woodbury_scratch
                    .solve_closed_two_coupling_response(response_raw[state0], response_raw[state1])
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior convection response failed: {err}"))
                    })?;
                let out =
                    &mut interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                if *doorway_operator_active {
                    for (local, slot) in out.iter_mut().enumerate() {
                        let mut value = basis.tarp_raw_rows[local * n_tarp + j];
                        value += dq0 * coupling_u_rows_buf[local];
                        value += dq1 * coupling_u_rows_buf[row_count + local];
                        *slot = value;
                    }
                } else {
                    for &local in zone_local_rows.iter() {
                        let mut value = basis.tarp_raw_rows[local * n_tarp + j];
                        value += dq0 * coupling_u_rows_buf[local];
                        value += dq1 * coupling_u_rows_buf[row_count + local];
                        out[local] = value;
                    }
                }
                for i in 0..n_tarp {
                    let base = i * n_inputs;
                    let mut value = -interior_convection_r_port_const[i * n_tarp + j]
                        + basis.r_port_raw[i * n_tarp + j];
                    value += dq0 * basis.r_port_u[base + input_col0];
                    value += dq1 * basis.r_port_u[base + input_col1];
                    interior_convection_r_port_buf[i * n_tarp + j] = value;
                }
            }
        } else if coupled && m_c == 1 {
            let state_idx = woodbury_scratch.coupling_state_indices()[0];
            let input_col = coupling_input_cols_buf[0];
            for j in 0..n_tarp {
                let response_raw = model_response.d[j].as_slice();
                let raw = response_raw[state_idx];
                let dq = woodbury_scratch
                    .solve_scalar_coupling_response(raw)
                    .map_err(|err| {
                        HaresError::Envelope(format!("interior convection response failed: {err}"))
                    })?;
                let out =
                    &mut interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                if *doorway_operator_active {
                    for (local, slot) in out.iter_mut().enumerate() {
                        *slot = basis.tarp_raw_rows[local * n_tarp + j]
                            + dq * coupling_u_rows_buf[local];
                    }
                } else {
                    for &local in zone_local_rows.iter() {
                        out[local] = basis.tarp_raw_rows[local * n_tarp + j]
                            + dq * coupling_u_rows_buf[local];
                    }
                }
                for i in 0..n_tarp {
                    let mut value = -interior_convection_r_port_const[i * n_tarp + j]
                        + basis.r_port_raw[i * n_tarp + j];
                    value += dq * basis.r_port_u[i * n_inputs + input_col];
                    interior_convection_r_port_buf[i * n_tarp + j] = value;
                }
            }
        } else if coupled && m_c > 0 {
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
                let out =
                    &mut interior_convection_coupled_responses[j * row_count..(j + 1) * row_count];
                if *doorway_operator_active {
                    for (local, slot) in out.iter_mut().enumerate() {
                        *slot = basis.tarp_raw_rows[local * n_tarp + j];
                    }
                    for k in 0..m_c {
                        let weight = coupling_dq_buf[k];
                        let u_row = &coupling_u_rows_buf[k * row_count..(k + 1) * row_count];
                        for (slot, &u) in out.iter_mut().zip(u_row.iter()) {
                            *slot += weight * u;
                        }
                    }
                } else {
                    for &local in zone_local_rows.iter() {
                        let mut value = basis.tarp_raw_rows[local * n_tarp + j];
                        for k in 0..m_c {
                            value +=
                                coupling_dq_buf[k] * coupling_u_rows_buf[k * row_count + local];
                        }
                        out[local] = value;
                    }
                }
                for i in 0..n_tarp {
                    let mut value = -interior_convection_r_port_const[i * n_tarp + j]
                        + basis.r_port_raw[i * n_tarp + j];
                    let port_u = &basis.r_port_u[i * n_inputs..(i + 1) * n_inputs];
                    for (k, &dq) in coupling_dq_buf[..m_c].iter().enumerate() {
                        value += dq * port_u[coupling_input_cols_buf[k]];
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
                RowBlockLayout::ColumnMajor,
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
