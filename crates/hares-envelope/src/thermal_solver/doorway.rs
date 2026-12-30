//! Doorway mixing operator integration for the thermal solver.
//!
//! The step-start doorway conductance is frozen once per step. The doorway
//! heat injections `f_e = h_e * (T_b - T_a)` enter the zone sensible input
//! columns and are solved exactly against the live fixed coupling operator
//! (full-column Woodbury) via the small `E x E` system
//!
//! ```text
//! (I - H * D * G) f = H * D * base
//! x_next = base + G f
//! ```
//!
//! where `base` is the fixed operator's affine step, `G` holds the fixed
//! operator's linear response to each doorway injection column, and `H`
//! holds the doorway conductances. Superposition of the fixed operator's
//! Green's function makes the combination simultaneous with zero
//! infiltration-versus-doorway splitting error.

use hares_types::{DomainUpdate, EnvironmentState, HaresError, InterzoneExchange, ZoneId};

use super::{DoorwayConnection, ThermalSolver};
use crate::interzone_mixing::{InterzoneMixingRecord, PivotedLu, brown_solvason_doorway_flow};

/// Memory layout of a row-block passed to `apply_doorway_operator_to_row_columns`:
/// either `rows.len() x n_cols` row-major or `n_cols x rows.len()` column-major.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::thermal_solver) enum RowBlockLayout {
    RowMajor,
    ColumnMajor,
}

impl ThermalSolver {
    /// Whether the solver models more than one zone or carries configured
    /// doorway connections, i.e. the coupled multi-zone paths are active.
    #[must_use]
    #[inline]
    pub fn is_multi_zone(&self) -> bool {
        self.config.multi_zone_active()
    }

    /// Whether `zone` participates in the legacy aggregate envelope sums:
    /// every modelled zone when no conditioned-zone filter was registered
    /// (direct [`Self::new`] callers), else only the registered conditioned
    /// zones.
    pub(super) fn is_legacy_aggregate_zone(&self, zone: ZoneId) -> bool {
        self.aggregate_conditioned_zones
            .as_ref()
            .is_none_or(|zones| zones.binary_search(&zone).is_ok())
    }

    /// Whether the most recent step has any configured doorway with a
    /// positive frozen sensible conductance.
    #[must_use]
    pub(super) fn doorway_mixing_active(&self) -> bool {
        self.last_mixing
            .iter()
            .any(|record| record.sensible_conductance_w_k > 0.0)
    }

    /// Invalidates the cached doorway Green's vectors and factorization.
    #[inline]
    pub(super) fn invalidate_doorway_operator(&mut self) {
        self.doorway_operator_valid = false;
        self.doorway_operator_active = false;
        if !self.doorway_connections.is_empty() {
            self.interior_exchange_state.invalidate_operator_cache();
            self.interior_convection_r_port_validated = false;
        }
    }

    /// Saves the doorway mixing state before a transactional prepare or
    /// integrate build.
    #[inline]
    pub(super) fn save_doorway_mixing(&mut self) {
        if self.doorway_mixing_save_buf.len() == self.last_mixing.len() {
            for (save, live) in self
                .doorway_mixing_save_buf
                .iter_mut()
                .zip(&self.last_mixing)
            {
                save.open_fraction = live.open_fraction;
                save.volume_flow_m3_s = live.volume_flow_m3_s;
                save.mass_flow_kg_s = live.mass_flow_kg_s;
                save.sensible_conductance_w_k = live.sensible_conductance_w_k;
            }
        } else {
            self.doorway_mixing_save_buf.clone_from(&self.last_mixing);
        }
    }

    /// Restores the saved doorway mixing state after a failed build.
    #[cold]
    #[inline(never)]
    pub(super) fn restore_doorway_mixing(&mut self) {
        if self.doorway_mixing_save_buf.len() == self.last_mixing.len() {
            for (live, save) in self
                .last_mixing
                .iter_mut()
                .zip(&self.doorway_mixing_save_buf)
            {
                live.open_fraction = save.open_fraction;
                live.volume_flow_m3_s = save.volume_flow_m3_s;
                live.mass_flow_kg_s = save.mass_flow_kg_s;
                live.sensible_conductance_w_k = save.sensible_conductance_w_k;
            }
        } else {
            self.last_mixing.clone_from(&self.doorway_mixing_save_buf);
        }
        self.invalidate_doorway_operator();
        self.invalidate_interior_convection_solve_cache();
    }

    /// Evaluates every configured doorway's Brown and Solvason flow at the
    /// current state temperatures and freezes its sensible conductance for
    /// the step. `Env` supplies pressure and the zone humidity ratios.
    pub(super) fn refresh_doorway_mixing(
        &mut self,
        env: &EnvironmentState,
    ) -> std::result::Result<(), HaresError> {
        if self.doorway_connections.is_empty() {
            self.invalidate_doorway_operator();
            return Ok(());
        }
        let pressure_pa = env.weather.pressure_pa();
        for index in 0..self.doorway_connections.len() {
            let fraction = self.config.doorways[index]
                .open_fraction
                .evaluate(env)
                .map_err(|err| {
                    HaresError::Envelope(format!(
                        "doorway '{}' open fraction: {err}",
                        self.doorway_connections[index].connection_id
                    ))
                })?;
            let connection = &self.doorway_connections[index];
            let zone_a = env
                .zones
                .iter()
                .find(|zone| zone.id == connection.zone_a)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "doorway '{}' zone_a {} is absent from the environment",
                        connection.connection_id, connection.zone_a.0
                    ))
                })?;
            let zone_b = env
                .zones
                .iter()
                .find(|zone| zone.id == connection.zone_b)
                .ok_or_else(|| {
                    HaresError::Envelope(format!(
                        "doorway '{}' zone_b {} is absent from the environment",
                        connection.connection_id, connection.zone_b.0
                    ))
                })?;
            let temp_a = self.x[connection.state_a];
            let temp_b = self.x[connection.state_b];
            evaluate_doorway_mixing_record(
                connection,
                fraction,
                temp_a,
                temp_b,
                pressure_pa,
                zone_a.humidity_ratio,
                zone_b.humidity_ratio,
                &mut self.last_mixing[index],
            )?;
        }
        self.invalidate_doorway_operator();
        self.invalidate_interior_convection_solve_cache();
        Ok(())
    }

    /// Evaluates every configured doorway's design-day sizing flow at the
    /// current state temperatures and freezes its sensible conductance for
    /// the step.
    ///
    /// The design day carries no humidity state and uses sea-level pressure;
    /// the sizing fraction is the assembly-resolved `sizing_open_fraction`,
    /// not the runtime schedule.
    pub(super) fn refresh_doorway_mixing_for_design_day(
        &mut self,
    ) -> std::result::Result<(), HaresError> {
        if self.doorway_connections.is_empty() {
            self.invalidate_doorway_operator();
            return Ok(());
        }
        let pressure_pa = hares_physics::constants::SEA_LEVEL_PRESSURE_PA;
        for index in 0..self.doorway_connections.len() {
            let fraction = self.config.doorways[index].sizing_open_fraction;
            let connection = &self.doorway_connections[index];
            let temp_a = self.x[connection.state_a];
            let temp_b = self.x[connection.state_b];
            evaluate_doorway_mixing_record(
                connection,
                fraction,
                temp_a,
                temp_b,
                pressure_pa,
                0.0,
                0.0,
                &mut self.last_mixing[index],
            )?;
        }
        self.invalidate_doorway_operator();
        self.invalidate_interior_convection_solve_cache();
        Ok(())
    }

    /// Linear response of the active fixed coupling operator to a raw state
    /// vector perturbation: identity when uncoupled and the full-column
    /// Woodbury response otherwise.
    pub(super) fn fixed_linear_response_into(
        &mut self,
        input: &nalgebra::DVector<f64>,
        out: &mut nalgebra::DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        if self.coupling_buf.is_empty() || self.coupling_is_inert {
            out.copy_from(input);
            return Ok(());
        }
        self.factor_woodbury_couplings(
            false,
            false,
            "doorway operator woodbury factorization failed",
        )?;
        let active = self.active_flow_model;
        let result = {
            let model = match active {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.column_coupling_response_into(input, out, &mut self.woodbury_scratch)
        };
        result.map_err(|err| {
            HaresError::Envelope(format!("doorway fixed-operator response failed: {err}"))
        })
    }

    /// Builds and factors the step's doorway Green's vectors and `E x E`
    /// coupling operator once per fixed operator state.
    pub(super) fn ensure_doorway_operator(&mut self) -> std::result::Result<(), HaresError> {
        if self.doorway_operator_valid {
            return Ok(());
        }
        let doorway_count = self.doorway_connections.len();
        let active = doorway_count > 0
            && self
                .last_mixing
                .iter()
                .any(|record| record.sensible_conductance_w_k > 0.0);
        if !active {
            self.doorway_operator_active = false;
            self.doorway_operator_valid = true;
            return Ok(());
        }
        let n_states = self.model.state_dim();
        if self.doorway_raw_buf.len() != n_states {
            self.doorway_raw_buf = nalgebra::DVector::zeros(n_states).into();
        }
        if self.doorway_response_buf.len() != n_states {
            self.doorway_response_buf = nalgebra::DVector::zeros(n_states).into();
        }
        let column_coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        if column_coupled {
            self.factor_woodbury_couplings(
                false,
                false,
                "doorway operator woodbury factorization failed",
            )?;
        }
        for edge in 0..doorway_count {
            let connection = &self.doorway_connections[edge];
            let col_a = connection.input_col_a;
            let col_b = connection.input_col_b;
            {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let b_eff = model.b_eff();
                for row in 0..n_states {
                    self.doorway_raw_buf[row] = b_eff[(row, col_a)] - b_eff[(row, col_b)];
                }
            }
            let raw = std::mem::take(&mut self.doorway_raw_buf);
            let mut response = std::mem::take(&mut self.doorway_response_buf);
            let result = self.fixed_linear_response_into(&raw, &mut response);
            self.doorway_raw_buf = raw;
            if let Err(err) = result {
                self.doorway_response_buf = response;
                return Err(err);
            }
            let offset = edge * n_states;
            self.doorway_g_buf[offset..offset + n_states].copy_from_slice(response.as_slice());
            self.doorway_response_buf = response;
        }
        for edge in 0..doorway_count {
            let h_edge = self.last_mixing[edge].sensible_conductance_w_k;
            let connection = &self.doorway_connections[edge];
            let state_a = connection.state_a;
            let state_b = connection.state_b;
            for other in 0..doorway_count {
                let offset = other * n_states;
                let g = &self.doorway_g_buf[offset..offset + n_states];
                let difference = g[state_b] - g[state_a];
                let identity = if edge == other { 1.0 } else { 0.0 };
                self.doorway_k_buf[edge * doorway_count + other] = identity - h_edge * difference;
            }
        }
        self.doorway_lu
            .factor(
                doorway_count,
                &self.doorway_k_buf[..doorway_count * doorway_count],
            )
            .map_err(|err| {
                HaresError::Envelope(format!("doorway coupling factorization: {err}"))
            })?;
        self.doorway_operator_active = true;
        self.doorway_operator_valid = true;
        Ok(())
    }

    /// Applies the doorway linear operator `L_d` to a base vector that has
    /// already passed through the fixed coupling operator: solves the `E x E`
    /// doorway system and adds `G f` in place.
    pub(super) fn apply_doorway_operator_to_base(
        &mut self,
        base: &mut nalgebra::DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.ensure_doorway_operator()?;
        if !self.doorway_operator_active {
            return Ok(());
        }
        let doorway_count = self.doorway_connections.len();
        let n_states = self.model.state_dim();
        for edge in 0..doorway_count {
            let h_edge = self.last_mixing[edge].sensible_conductance_w_k;
            let connection = &self.doorway_connections[edge];
            self.doorway_rhs_buf[edge] =
                h_edge * (base[connection.state_b] - base[connection.state_a]);
        }
        self.doorway_lu
            .solve(doorway_count, &mut self.doorway_rhs_buf[..doorway_count])
            .map_err(|err| HaresError::Envelope(format!("doorway coupling solve: {err}")))?;
        for edge in 0..doorway_count {
            let flow = self.doorway_rhs_buf[edge];
            if flow != 0.0 {
                let offset = edge * n_states;
                for row in 0..n_states {
                    base[row] += self.doorway_g_buf[offset + row] * flow;
                }
            }
        }
        Ok(())
    }

    /// Applies the doorway operator to a `rows.len() x n_cols` block of state
    /// vectors evaluated on `rows` (the interior-exchange needed-row basis),
    /// stored in `layout` order. `row_local` maps global state rows to
    /// positions in `rows`; it is only read for the doorway endpoint zone
    /// rows, which the basis includes.
    #[expect(
        clippy::too_many_arguments,
        reason = "the helper borrows the doorway fields separately to stay allocation-free"
    )]
    pub(super) fn apply_doorway_operator_to_row_columns(
        doorway_connections: &[DoorwayConnection],
        last_mixing: &[InterzoneMixingRecord],
        doorway_lu: &mut PivotedLu,
        doorway_rhs_buf: &mut [f64],
        doorway_g_buf: &[f64],
        n_states: usize,
        rows: &[usize],
        row_local: &[usize],
        data: &mut [f64],
        n_cols: usize,
        layout: RowBlockLayout,
    ) -> std::result::Result<(), HaresError> {
        let doorway_count = doorway_connections.len();
        if doorway_count == 0 {
            return Ok(());
        }
        let n_rows = rows.len();
        let index = |local: usize, col: usize| -> usize {
            match layout {
                RowBlockLayout::ColumnMajor => col * n_rows + local,
                RowBlockLayout::RowMajor => local * n_cols + col,
            }
        };
        for col in 0..n_cols {
            for edge in 0..doorway_count {
                let h_edge = last_mixing[edge].sensible_conductance_w_k;
                let connection = &doorway_connections[edge];
                let a = row_local[connection.state_a];
                let b = row_local[connection.state_b];
                debug_assert!(a != usize::MAX && b != usize::MAX);
                doorway_rhs_buf[edge] = h_edge * (data[index(b, col)] - data[index(a, col)]);
            }
            doorway_lu
                .solve(doorway_count, &mut doorway_rhs_buf[..doorway_count])
                .map_err(|err| HaresError::Envelope(format!("doorway coupling solve: {err}")))?;
            for (edge, &flow) in doorway_rhs_buf.iter().enumerate().take(doorway_count) {
                if flow != 0.0 {
                    let offset = edge * n_states;
                    for (local, &row) in rows.iter().enumerate() {
                        let g = doorway_g_buf[offset + row];
                        if g != 0.0 {
                            data[index(local, col)] += g * flow;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Applies the active doorway operator to the interior-exchange needed-row
    /// block of a state vector.
    pub(super) fn apply_doorway_operator_to_needed_rows(
        &mut self,
        values: &mut [f64],
    ) -> std::result::Result<(), HaresError> {
        self.ensure_doorway_operator()?;
        if !self.doorway_operator_active {
            return Ok(());
        }
        let n_states = self.model.state_dim();
        let Self {
            doorway_connections,
            last_mixing,
            doorway_lu,
            doorway_rhs_buf,
            doorway_g_buf,
            interior_exchange_state,
            ..
        } = self;
        Self::apply_doorway_operator_to_row_columns(
            doorway_connections,
            last_mixing,
            doorway_lu,
            doorway_rhs_buf,
            doorway_g_buf,
            n_states,
            interior_exchange_state.needed_rows(),
            interior_exchange_state.row_local_basis(),
            values,
            1,
            RowBlockLayout::RowMajor,
        )
    }

    /// Linear response of the combined fixed-plus-doorway operator to a raw
    /// state perturbation `input` (before the fixed coupling operator).
    pub(super) fn combined_linear_response_into(
        &mut self,
        input: &nalgebra::DVector<f64>,
        out: &mut nalgebra::DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.ensure_doorway_operator()?;
        self.fixed_linear_response_into(input, out)?;
        self.apply_doorway_operator_to_base(out)
    }

    /// Combined fixed plus doorway affine step from an uncoupled raw state
    /// `raw = N x + B u`.
    pub(super) fn combined_step_from_raw_into(
        &mut self,
        raw: &nalgebra::DVector<f64>,
        out: &mut nalgebra::DVector<f64>,
    ) -> std::result::Result<(), HaresError> {
        self.ensure_doorway_operator()?;
        if self.coupling_buf.is_empty() || self.coupling_is_inert {
            out.copy_from(raw);
        } else {
            self.factor_woodbury_couplings(
                false,
                false,
                "combined step woodbury factorization failed",
            )?;
            let result = {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                model.step_with_column_coupling_from_raw_into(raw, out, &mut self.woodbury_scratch)
            };
            result.map_err(|err| {
                HaresError::Envelope(format!("combined woodbury step failed: {err}"))
            })?;
        }
        self.apply_doorway_operator_to_base(out)
    }

    /// Computes the committed sensible heat flow from `from_zone` to
    /// `to_zone` at the post-step state: `h_mix * (T_from - T_to)`.
    pub(super) fn commit_doorway_sensible_flows(&mut self) {
        if self.doorway_connections.is_empty() {
            return;
        }
        for (index, connection) in self.doorway_connections.iter().enumerate() {
            let h_mix = self.last_mixing[index].sensible_conductance_w_k;
            let from_temp = self.x[connection.state_a];
            let to_temp = self.x[connection.state_b];
            self.doorway_sensible_w_buf[index] = h_mix * (from_temp - to_temp);
        }
    }

    /// Adds each committed doorway sensible exchange to its endpoint zones'
    /// per-zone inter-zone sensible gain: positive flow from `zone_a` to
    /// `zone_b` cools `zone_a` and heats `zone_b`.
    pub(super) fn apply_doorway_zone_gains(&mut self) {
        if self.doorway_connections.is_empty() {
            return;
        }
        for (connection, &flow) in self
            .doorway_connections
            .iter()
            .zip(&self.doorway_sensible_w_buf)
        {
            if let Ok(index) = self
                .component_gains
                .by_zone
                .binary_search_by_key(&connection.zone_a, |(z, _)| *z)
            {
                self.component_gains.by_zone[index].1.interzone_heat_gain_w -= flow;
            }
            if let Ok(index) = self
                .component_gains
                .by_zone
                .binary_search_by_key(&connection.zone_b, |(z, _)| *z)
            {
                self.component_gains.by_zone[index].1.interzone_heat_gain_w += flow;
            }
        }
    }

    /// Publishes the configured doorway exchange records onto `out`,
    /// reusing the retained vector and connection-id string allocations.
    pub(super) fn publish_interzone_exchanges(&self, out: &mut DomainUpdate) {
        let count = self.doorway_connections.len();
        out.interzone_exchanges.truncate(count);
        while out.interzone_exchanges.len() < count {
            out.interzone_exchanges.push(InterzoneExchange {
                connection_id: String::new(),
                from_zone: hares_types::ZoneId(0),
                to_zone: hares_types::ZoneId(0),
                open_fraction: 0.0,
                volume_flow_m3_s: 0.0,
                mass_flow_kg_s: 0.0,
                sensible_w: 0.0,
                moisture_mass_flow_kg_s: None,
            });
        }
        for (((record, connection), mixing), &sensible_w) in out
            .interzone_exchanges
            .iter_mut()
            .zip(&self.doorway_connections)
            .zip(&self.last_mixing)
            .zip(&self.doorway_sensible_w_buf)
        {
            record.connection_id.clone_from(&connection.connection_id);
            record.from_zone = connection.zone_a;
            record.to_zone = connection.zone_b;
            record.open_fraction = mixing.open_fraction;
            record.volume_flow_m3_s = mixing.volume_flow_m3_s;
            record.mass_flow_kg_s = mixing.mass_flow_kg_s;
            record.sensible_w = sensible_w;
            record.moisture_mass_flow_kg_s = None;
        }
    }

    /// The in-memory doorway mixing state of the most recent step, in
    /// configuration order.
    #[must_use]
    pub fn last_mixing(&self) -> &[InterzoneMixingRecord] {
        &self.last_mixing
    }
}

impl ThermalSolver {
    /// Capacitance-weighted affine balance terms for the combined
    /// fixed-plus-doorway operator: `(external_w, internal_w, affine_w)`.
    ///
    /// The combined step is `x_next = L_d(L_fixed(N x + B u) + h_fixed)`.
    /// Its external, internal, and affine vectors are therefore
    /// `L_d(L_fixed(B u))`, `L_d(L_fixed(N x)) - x`, and `L_d(h_fixed)`;
    /// summing the capacitance-weighted vectors over all nodes closes the
    /// stored-energy account to machine precision.
    pub(super) fn combined_balance_terms_w(
        &mut self,
        u: &nalgebra::DVector<f64>,
        x_prev: &nalgebra::DVector<f64>,
    ) -> std::result::Result<(f64, f64, f64), HaresError> {
        self.ensure_doorway_operator()?;
        let n_states = self.model.state_dim();
        if self.combined_balance_ext.len() != n_states {
            self.combined_balance_ext = nalgebra::DVector::zeros(n_states).into();
        }
        if self.combined_balance_int.len() != n_states {
            self.combined_balance_int = nalgebra::DVector::zeros(n_states).into();
        }
        if self.combined_balance_aff.len() != n_states {
            self.combined_balance_aff = nalgebra::DVector::zeros(n_states).into();
        }
        if self.combined_balance_tmp.len() != n_states {
            self.combined_balance_tmp = nalgebra::DVector::zeros(n_states).into();
        }
        if self.doorway_raw_buf.len() != n_states {
            self.doorway_raw_buf = nalgebra::DVector::zeros(n_states).into();
        }
        let column_coupled = !self.coupling_buf.is_empty() && !self.coupling_is_inert;
        if column_coupled {
            self.factor_woodbury_couplings(
                false,
                false,
                "combined balance woodbury factorization failed",
            )?;
        }
        let mut ext = std::mem::take(&mut self.combined_balance_ext);
        let mut internal = std::mem::take(&mut self.combined_balance_int);
        let mut affine = std::mem::take(&mut self.combined_balance_aff);
        let mut tmp = std::mem::take(&mut self.combined_balance_tmp);
        affine.fill(0.0);
        internal.copy_from(self.solve_scratch.n_x());
        {
            let model = match self.active_flow_model {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            model.b_eff().mul_to(u, &mut ext);
        }
        if column_coupled {
            let result: std::result::Result<(), HaresError> = {
                let model = match self.active_flow_model {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let mut zero = std::mem::take(&mut self.doorway_raw_buf);
                zero.fill(0.0);
                let step = model.step_with_column_coupling_from_raw_into(
                    &zero,
                    &mut affine,
                    &mut self.woodbury_scratch,
                );
                self.doorway_raw_buf = zero;
                step.map_err(|err| {
                    HaresError::Envelope(format!("combined balance affine step failed: {err}"))
                })?;
                model
                    .column_coupling_response_into(&ext, &mut tmp, &mut self.woodbury_scratch)
                    .map_err(|err| {
                        HaresError::Envelope(format!(
                            "combined balance external response failed: {err}"
                        ))
                    })?;
                ext.copy_from(&tmp);
                model
                    .column_coupling_response_into(&internal, &mut tmp, &mut self.woodbury_scratch)
                    .map_err(|err| {
                        HaresError::Envelope(format!(
                            "combined balance internal response failed: {err}"
                        ))
                    })?;
                internal.copy_from(&tmp);
                Ok(())
            };
            if let Err(err) = result {
                self.combined_balance_ext = ext;
                self.combined_balance_int = internal;
                self.combined_balance_aff = affine;
                self.combined_balance_tmp = tmp;
                return Err(err);
            }
        }
        // Apply the doorway linear operator to each base vector. The helper
        // only needs the doorway rhs scratch, not these four vectors.
        self.combined_balance_ext = ext;
        self.combined_balance_int = internal;
        self.combined_balance_aff = affine;
        self.combined_balance_tmp = tmp;
        let mut ext = std::mem::take(&mut self.combined_balance_ext);
        let mut internal = std::mem::take(&mut self.combined_balance_int);
        let mut affine = std::mem::take(&mut self.combined_balance_aff);
        let tmp = std::mem::take(&mut self.combined_balance_tmp);
        let apply = |this: &mut Self,
                     vector: &mut nalgebra::DVector<f64>|
         -> std::result::Result<(), HaresError> {
            this.apply_doorway_operator_to_base(vector)
        };
        let result = (|| -> std::result::Result<(), HaresError> {
            apply(self, &mut ext)?;
            apply(self, &mut internal)?;
            apply(self, &mut affine)?;
            Ok(())
        })();
        self.combined_balance_ext = ext;
        self.combined_balance_int = internal;
        self.combined_balance_aff = affine;
        self.combined_balance_tmp = tmp;
        result?;
        let external = &self.combined_balance_ext;
        let internal = &self.combined_balance_int;
        let affine = &self.combined_balance_aff;
        let mut external_w = 0.0_f64;
        let mut internal_w = 0.0_f64;
        let mut affine_w = 0.0_f64;
        for &(idx, c_j_k) in &self.balance_node_terms {
            external_w += c_j_k * external[idx] / self.dt_s;
            internal_w += c_j_k * (internal[idx] - x_prev[idx]) / self.dt_s;
            affine_w += c_j_k * affine[idx] / self.dt_s;
        }
        Ok((external_w, internal_w, affine_w))
    }
}

/// Evaluates one doorway's Brown and Solvason flow and stores it in the
/// record, naming the connection on failure.
#[expect(
    clippy::too_many_arguments,
    reason = "the doorway flow takes the connection, open fraction, both zone state temperatures, ambient pressure, and both humidity ratios as independent physical inputs"
)]
fn evaluate_doorway_mixing_record(
    connection: &super::DoorwayConnection,
    fraction: f64,
    temp_a: f64,
    temp_b: f64,
    pressure_pa: f64,
    humidity_a: f64,
    humidity_b: f64,
    record: &mut InterzoneMixingRecord,
) -> std::result::Result<(), HaresError> {
    let flow = brown_solvason_doorway_flow(
        connection.width_m,
        connection.height_m,
        connection.discharge_coefficient,
        fraction,
        temp_a,
        temp_b,
        pressure_pa,
        humidity_a,
        humidity_b,
    )
    .map_err(|err| {
        HaresError::Envelope(format!(
            "doorway '{}' buoyancy evaluation: {err}",
            connection.connection_id
        ))
    })?;
    record.open_fraction = fraction;
    record.volume_flow_m3_s = flow.volume_flow_m3_s;
    record.mass_flow_kg_s = flow.mass_flow_kg_s;
    record.sensible_conductance_w_k = flow.sensible_conductance_w_k;
    Ok(())
}

impl ThermalSolver {
    /// Clears every step-derived doorway flow state and invalidates the
    /// operator scratch, returning the solver to a construction-time doorway
    /// state while keeping the configured connections.
    pub(super) fn reset_doorway_mixing_state(&mut self) {
        for record in &mut self.last_mixing {
            record.open_fraction = 0.0;
            record.volume_flow_m3_s = 0.0;
            record.mass_flow_kg_s = 0.0;
            record.sensible_conductance_w_k = 0.0;
        }
        self.doorway_sensible_w_buf.fill(0.0);
        self.invalidate_doorway_operator();
    }
}
