//! Simultaneous multi-zone ideal-HVAC capacity back-solve.
//!
//! The coupled multi-zone solve reuses the step's fixed coupling operator
//! factorization (full-column Woodbury) and the doorway Green's operator to
//! form the exact `K x K` zone-temperature sensitivity matrix `S`. All active
//! targets are then solved together with a preallocated pivoted general
//! solver, so conductive partitions and doorway mixing are accounted for
//! exactly in one step.

use hares_types::ZoneId;

use super::ThermalSolver;
use super::{ActiveModelToken, ThermalInputPhase, ThermalSolverError};

/// The target axis of one ideal-HVAC capacity request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IdealCapacityTarget {
    /// Exact bidirectional hold at the temperature.
    Fixed(f64),
    /// One-sided lower bound: active only when the coupled temperature falls
    /// below the bound (`q > 0`), inactive when the zone floats above it.
    Heating(f64),
    /// One-sided upper bound: active only when the coupled temperature rises
    /// above the bound (`q < 0`), inactive when the zone floats below it.
    Cooling(f64),
    /// Two-sided comfort band (`heating_c < cooling_c`).
    Band { heating_c: f64, cooling_c: f64 },
}

/// One ideal-HVAC request for a zone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdealCapacityRequest {
    /// Zone whose temperature is controlled.
    pub zone: ZoneId,
    /// Target axis and temperature bound(s).
    pub target: IdealCapacityTarget,
}

impl IdealCapacityRequest {
    /// Requests an exact bidirectional hold at `target_c`.
    #[must_use]
    pub fn fixed(zone: ZoneId, target_c: f64) -> Self {
        Self {
            zone,
            target: IdealCapacityTarget::Fixed(target_c),
        }
    }

    /// Requests a one-sided heating lower bound at `target_c`.
    #[must_use]
    pub fn heating(zone: ZoneId, target_c: f64) -> Self {
        Self {
            zone,
            target: IdealCapacityTarget::Heating(target_c),
        }
    }

    /// Requests a one-sided cooling upper bound at `target_c`.
    #[must_use]
    pub fn cooling(zone: ZoneId, target_c: f64) -> Self {
        Self {
            zone,
            target: IdealCapacityTarget::Cooling(target_c),
        }
    }

    /// Requests a two-sided comfort band.
    #[must_use]
    pub fn band(zone: ZoneId, heating_c: f64, cooling_c: f64) -> Self {
        Self {
            zone,
            target: IdealCapacityTarget::Band {
                heating_c,
                cooling_c,
            },
        }
    }
}

pub(super) const TARGET_KIND_HEATING: u8 = 0;
pub(super) const TARGET_KIND_FIXED: u8 = 1;
pub(super) const TARGET_KIND_BAND: u8 = 2;
pub(super) const TARGET_KIND_COOLING: u8 = 3;

fn decompose_target(target: IdealCapacityTarget) -> (u8, f64, f64) {
    match target {
        IdealCapacityTarget::Fixed(value) => (TARGET_KIND_FIXED, value, value),
        IdealCapacityTarget::Heating(value) => (TARGET_KIND_HEATING, value, value),
        IdealCapacityTarget::Cooling(value) => (TARGET_KIND_COOLING, value, value),
        IdealCapacityTarget::Band {
            heating_c,
            cooling_c,
        } => (TARGET_KIND_BAND, heating_c, cooling_c),
    }
}

fn stored_target(kind: u8, heating_c: f64, cooling_c: f64) -> IdealCapacityTarget {
    match kind {
        TARGET_KIND_FIXED => IdealCapacityTarget::Fixed(heating_c),
        TARGET_KIND_HEATING => IdealCapacityTarget::Heating(heating_c),
        TARGET_KIND_COOLING => IdealCapacityTarget::Cooling(cooling_c),
        _ => IdealCapacityTarget::Band {
            heating_c,
            cooling_c,
        },
    }
}

enum MergeError {
    Conflict,
    InvalidBand { heating_c: f64, cooling_c: f64 },
}

fn merge_ideal_target(
    existing: IdealCapacityTarget,
    incoming: IdealCapacityTarget,
) -> Result<IdealCapacityTarget, MergeError> {
    use IdealCapacityTarget::{Band, Cooling, Fixed, Heating};
    match (existing, incoming) {
        (Fixed(a), Fixed(b)) if a.to_bits() == b.to_bits() => Ok(Fixed(a)),
        (Fixed(_), _) | (_, Fixed(_)) => Err(MergeError::Conflict),
        (Heating(a), Heating(b)) if a.to_bits() == b.to_bits() => Ok(Heating(a)),
        (Heating(_), Heating(_)) => Err(MergeError::Conflict),
        (Cooling(a), Cooling(b)) if a.to_bits() == b.to_bits() => Ok(Cooling(a)),
        (Cooling(_), Cooling(_)) => Err(MergeError::Conflict),
        (Heating(heating_c), Cooling(cooling_c)) | (Cooling(cooling_c), Heating(heating_c)) => {
            if heating_c < cooling_c {
                Ok(Band {
                    heating_c,
                    cooling_c,
                })
            } else if heating_c == cooling_c {
                Ok(Fixed(heating_c))
            } else {
                Err(MergeError::InvalidBand {
                    heating_c,
                    cooling_c,
                })
            }
        }
        (
            Band {
                heating_c: h1,
                cooling_c: c1,
            },
            Band {
                heating_c: h2,
                cooling_c: c2,
            },
        ) if h1.to_bits() == h2.to_bits() && c1.to_bits() == c2.to_bits() => Ok(Band {
            heating_c: h1,
            cooling_c: c1,
        }),
        (
            Band {
                heating_c,
                cooling_c,
            },
            Heating(h),
        )
        | (
            Heating(h),
            Band {
                heating_c,
                cooling_c,
            },
        ) if heating_c.to_bits() == h.to_bits() => Ok(Band {
            heating_c,
            cooling_c,
        }),
        (
            Band {
                heating_c,
                cooling_c,
            },
            Cooling(c),
        )
        | (
            Cooling(c),
            Band {
                heating_c,
                cooling_c,
            },
        ) if cooling_c.to_bits() == c.to_bits() => Ok(Band {
            heating_c,
            cooling_c,
        }),
        _ => Err(MergeError::Conflict),
    }
}

fn validate_ideal_target(
    zone: ZoneId,
    target: IdealCapacityTarget,
) -> Result<(), ThermalSolverError> {
    match target {
        IdealCapacityTarget::Fixed(value)
        | IdealCapacityTarget::Heating(value)
        | IdealCapacityTarget::Cooling(value) => {
            if !value.is_finite() {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "zone {:?} has a non-finite ideal-capacity target ({value})",
                        zone
                    ),
                });
            }
            Ok(())
        }
        IdealCapacityTarget::Band {
            heating_c,
            cooling_c,
        } => {
            if !heating_c.is_finite() || !cooling_c.is_finite() {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "zone {:?} has a non-finite ideal-capacity band ({heating_c}, {cooling_c})",
                        zone
                    ),
                });
            }
            if cooling_c <= heating_c {
                return Err(ThermalSolverError::InvalidIdealCapacityBand {
                    zone,
                    heating_c,
                    cooling_c,
                });
            }
            Ok(())
        }
    }
}

impl ThermalSolver {
    /// Solves all active ideal-HVAC requests jointly and writes one
    /// `(zone, capacity_w)` result per unique requested zone in first-seen
    /// request order.
    ///
    /// Identical duplicate requests on one zone are deduplicated. Complementary
    /// `Heating` and `Cooling` requests merge into a `Band` (or a `Fixed`
    /// target when their bounds are equal), and a single bound equal to an
    /// existing band bound deduplicates. Other conflicting targets fail closed
    /// with [`ThermalSolverError::ConflictingIdealCapacityTargets`]. One-sided
    /// targets deliver only their permitted direction and float otherwise. A
    /// comfort band resolves to its heating bound when heating is required,
    /// its cooling bound when cooling is required, and zero capacity when the
    /// coupled free response already sits inside the band. A singular or
    /// ill-conditioned sensitivity system fails closed with
    /// [`ThermalSolverError::IdealCapacitySolveFailed`].
    ///
    /// # Errors
    ///
    /// Fails closed on conflicting or non-finite targets, an inverted comfort
    /// band, an unregistered zone, a failed coupling factorization, or a
    /// singular/ill-conditioned sensitivity matrix.
    pub fn solve_ideal_capacities_for_targets(
        &mut self,
        requests: &[IdealCapacityRequest],
        out: &mut Vec<(ZoneId, f64)>,
    ) -> Result<(), ThermalSolverError> {
        out.clear();
        if requests.is_empty() {
            return Ok(());
        }
        self.ideal_request_zones.clear();
        self.ideal_order.clear();
        self.ideal_active_order.clear();
        self.ideal_base_temps.clear();
        self.ideal_final_temps.clear();
        self.ideal_capacities.clear();
        self.ideal_neutral_buf.clear();
        self.ideal_targets.clear();
        self.ideal_heat_bounds.clear();
        self.ideal_cool_bounds.clear();
        self.ideal_target_kind.clear();
        self.ideal_active.clear();

        for request in requests {
            validate_ideal_target(request.zone, request.target)?;
            if let Some(pos) = self
                .ideal_request_zones
                .iter()
                .position(|zone| *zone == request.zone)
            {
                let existing = stored_target(
                    self.ideal_target_kind[pos],
                    self.ideal_heat_bounds[pos],
                    self.ideal_cool_bounds[pos],
                );
                let merged = match merge_ideal_target(existing, request.target) {
                    Ok(merged) => merged,
                    Err(MergeError::Conflict) => {
                        return Err(ThermalSolverError::ConflictingIdealCapacityTargets {
                            zone: request.zone,
                            first: existing,
                            second: request.target,
                        });
                    }
                    Err(MergeError::InvalidBand {
                        heating_c,
                        cooling_c,
                    }) => {
                        return Err(ThermalSolverError::InvalidIdealCapacityBand {
                            zone: request.zone,
                            heating_c,
                            cooling_c,
                        });
                    }
                };
                let (kind, heating_c, cooling_c) = decompose_target(merged);
                self.ideal_target_kind[pos] = kind;
                self.ideal_targets[pos] = heating_c;
                self.ideal_heat_bounds[pos] = heating_c;
                self.ideal_cool_bounds[pos] = cooling_c;
                continue;
            }
            let Some(zone_index) = self
                .zone_solve_indices
                .iter()
                .position(|(zone, _, _)| *zone == request.zone)
            else {
                return Err(ThermalSolverError::IdealCapacityZoneNotRegistered {
                    zone: request.zone,
                });
            };
            let (kind, heating_c, cooling_c) = decompose_target(request.target);
            self.ideal_request_zones.push(request.zone);
            self.ideal_order.push(zone_index);
            self.ideal_target_kind.push(kind);
            self.ideal_targets.push(heating_c);
            self.ideal_heat_bounds.push(heating_c);
            self.ideal_cool_bounds.push(cooling_c);
            self.ideal_active.push(false);
            self.ideal_base_temps.push(0.0);
            self.ideal_final_temps.push(0.0);
            self.ideal_capacities.push(0.0);
            self.ideal_neutral_buf.push(0.0);
        }
        let request_count = self.ideal_request_zones.len();
        if request_count == 1 && !self.is_multi_zone() && !self.doorway_mixing_active() {
            // A legacy single-zone target with no doorway mixing delegates to
            // the untouched scalar solve bit-for-bit, including its comfort-band
            // two-call resolution. Multi-zone targets always use the typed
            // fail-closed solve, even when only one zone is requested.
            let zone = self.ideal_request_zones[0];
            let capacity = match self.ideal_target_kind[0] {
                TARGET_KIND_BAND => {
                    let q_heat =
                        self.solve_ideal_capacity_for_target(zone, self.ideal_heat_bounds[0]);
                    if q_heat > 0.0 {
                        q_heat
                    } else {
                        let q_cool =
                            self.solve_ideal_capacity_for_target(zone, self.ideal_cool_bounds[0]);
                        if q_cool < 0.0 { q_cool } else { 0.0 }
                    }
                }
                TARGET_KIND_HEATING => {
                    let q_heat =
                        self.solve_ideal_capacity_for_target(zone, self.ideal_heat_bounds[0]);
                    if q_heat > 0.0 { q_heat } else { 0.0 }
                }
                TARGET_KIND_COOLING => {
                    let q_cool =
                        self.solve_ideal_capacity_for_target(zone, self.ideal_cool_bounds[0]);
                    if q_cool < 0.0 { q_cool } else { 0.0 }
                }
                _ => self.solve_ideal_capacity_for_target(zone, self.ideal_heat_bounds[0]),
            };
            out.push((zone, capacity));
            return Ok(());
        }
        self.solve_joint_capacities(request_count, out)
    }

    fn joint_background_prefix(&mut self) -> Result<(), ThermalSolverError> {
        let mut late_delta_applied = false;
        {
            let base_background = if !self.config.has_nonlinear_interior_exchange() {
                &self.last_u
            } else {
                &self.interior_convection_pre_u
            };
            self.ideal_background_buf.copy_from(base_background);
            if self.input_phase == ThermalInputPhase::Prepared {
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
        }
        if late_delta_applied && self.ground_system.has_cross_surface_sources() {
            let result = self.ground_system.refresh_coupled_driver_columns(
                &self.x,
                &mut self.ideal_background_buf,
                &mut self.kiva_temperatures_buf,
            );
            if let Err(err) = result {
                self.invalidate_solve_prefix();
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!("coupled ground driver refresh failed: {err}"),
                });
            }
        }
        if !self.shared_prefix_valid {
            let token = ActiveModelToken(self.active_flow_model);
            let active = self.active_flow_model;
            let reused_n_x = self.n_x_valid && self.n_x_model == token;
            {
                let model = match active {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                if reused_n_x {
                    model.fill_shared_prefix_from_nx(
                        &self.ideal_background_buf,
                        &mut self.solve_scratch,
                    );
                } else {
                    model.fill_shared_prefix(
                        &self.x,
                        &self.ideal_background_buf,
                        &mut self.solve_scratch,
                    );
                }
            }
            if !reused_n_x {
                self.n_x_valid = true;
                self.n_x_model = token;
            }
            self.shared_prefix_valid = true;
        }
        Ok(())
    }

    fn solve_joint_capacities(
        &mut self,
        request_count: usize,
        out: &mut Vec<(ZoneId, f64)>,
    ) -> Result<(), ThermalSolverError> {
        self.joint_background_prefix()?;
        let n_states = self.model.state_dim();
        let input_dim = self.model.input_dim();
        let zone_count = self.zone_solve_indices.len();
        let matrix_len = zone_count.saturating_mul(zone_count);
        self.ideal_gain_lu.ensure_capacity(zone_count);
        if self.ideal_gain_matrix.len() < matrix_len {
            self.ideal_gain_matrix.resize(matrix_len, 0.0);
        }
        if self.ideal_system_matrix.len() < matrix_len {
            self.ideal_system_matrix.resize(matrix_len, 0.0);
        }
        if self.ideal_rhs_buf.len() < request_count {
            self.ideal_rhs_buf.resize(request_count, 0.0);
        }
        if self.ideal_base_state.len() != n_states {
            self.ideal_base_state = nalgebra::DVector::zeros(n_states).into();
        }
        if self.ideal_raw_buf.len() != n_states {
            self.ideal_raw_buf = nalgebra::DVector::zeros(n_states).into();
        }
        if self.ideal_response_buf.len() != n_states {
            self.ideal_response_buf = nalgebra::DVector::zeros(n_states).into();
        }
        if self.config.has_nonlinear_interior_exchange()
            && self.ideal_convection_trial_u.len() != input_dim
        {
            self.ideal_convection_trial_u = nalgebra::DVector::zeros(input_dim).into();
        }

        // Raw uncoupled next state with every requested zone input column
        // zeroed; the requested zone column values are the unknowns.
        let mut raw = std::mem::take(&mut self.ideal_raw_buf);
        raw.copy_from(self.solve_scratch.rhs());
        for pos in 0..request_count {
            let zone_idx = self.ideal_order[pos];
            let (_, input_col, _) = self.zone_solve_indices[zone_idx];
            let value = self.ideal_background_buf[input_col];
            let active = self.active_flow_model;
            let model = match active {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let b_eff = model.b_eff();
            for row in 0..n_states {
                raw[row] -= b_eff[(row, input_col)] * value;
            }
        }
        let mut base_state = std::mem::take(&mut self.ideal_base_state);
        let step_result = self.combined_step_from_raw_into(&raw, &mut base_state);
        self.ideal_raw_buf = raw;
        if let Err(err) = step_result {
            self.ideal_base_state = base_state;
            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!("base combined step failed: {err}"),
            });
        }
        self.ideal_base_state = base_state;

        // Base zone outputs and neutral (zero-HVAC) total column values.
        for pos in 0..request_count {
            let zone_idx = self.ideal_order[pos];
            let (_, input_col, output_idx) = self.zone_solve_indices[zone_idx];
            let active = self.active_flow_model;
            let model = match active {
                Some(idx) => &self.config.ventilation.flow_models[idx].model,
                None => &self.model,
            };
            let c_row = model.c().row(output_idx);
            let mut value = (c_row * &*self.ideal_base_state)[0];
            for col in 0..input_dim {
                let d = model.d()[(output_idx, col)];
                if d == 0.0 {
                    continue;
                }
                let requested_col = self
                    .ideal_order
                    .iter()
                    .any(|&zone_idx| self.zone_solve_indices[zone_idx].1 == col);
                if !requested_col {
                    value += d * self.ideal_background_buf[col];
                }
            }
            self.ideal_base_temps[pos] = value;
            // The solve returns the total zone-column value. Its neutral
            // value is only the non-HVAC background, not any HVAC delivery
            // already present after an integrated step.
            let non_port_w = self
                .non_port_zone_input_w
                .iter()
                .find(|(zone, _)| *zone == self.ideal_request_zones[pos])
                .map_or(0.0, |(_, watts)| *watts);
            let non_hvac_w = self
                .non_hvac_port_input_w
                .get(input_col)
                .copied()
                .unwrap_or(0.0)
                + self
                    .late_non_hvac_port_input_delta
                    .get(input_col)
                    .copied()
                    .unwrap_or(0.0);
            self.ideal_neutral_buf[pos] = non_port_w + non_hvac_w;
        }

        let convection_surface_count = self.config.interior_convection_surfaces.len();
        // Zero-extra-work all-inactive shortcut: with no fixed request, no
        // nonlinear interior exchange, exactly-zero neutral buffers (bitwise),
        // and every base temperature already inside its one-sided or band
        // inactive region, the full active set starts empty, the first
        // system solve returns the neutral buffers unchanged, and the success
        // loop publishes zero for every request. Return that same result
        // before paying for sensitivity responses or the active-set loop.
        let all_inactive = !self.config.has_nonlinear_interior_exchange()
            && (0..request_count).all(|pos| self.ideal_neutral_buf[pos].to_bits() == 0)
            && (0..request_count).all(|pos| {
                let base_temp = self.ideal_base_temps[pos];
                match self.ideal_target_kind[pos] {
                    TARGET_KIND_HEATING => base_temp >= self.ideal_heat_bounds[pos],
                    TARGET_KIND_COOLING => base_temp <= self.ideal_cool_bounds[pos],
                    TARGET_KIND_BAND => {
                        base_temp >= self.ideal_heat_bounds[pos]
                            && base_temp <= self.ideal_cool_bounds[pos]
                    }
                    _ => false,
                }
            });
        if all_inactive {
            #[cfg(any(test, feature = "profiling"))]
            {
                self.ideal_capacity_counters.joint_early_returns += 1;
            }
            for pos in 0..request_count {
                let zone = self.ideal_request_zones[pos];
                self.last_good_capacity_w.insert(zone, 0.0);
                self.ideal_capacity_failure_counts.remove(&zone);
                out.push((zone, 0.0));
            }
            return Ok(());
        }

        // Exact K x K sensitivity matrix through the combined operator.
        for col_pos in 0..request_count {
            let zone_idx = self.ideal_order[col_pos];
            let (_, input_col, _) = self.zone_solve_indices[zone_idx];
            let mut raw_perturbation = std::mem::take(&mut self.ideal_raw_buf);
            {
                let active = self.active_flow_model;
                let model = match active {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let b_eff = model.b_eff();
                for row in 0..n_states {
                    raw_perturbation[row] = b_eff[(row, input_col)];
                }
            }
            let mut response = std::mem::take(&mut self.ideal_response_buf);
            let response_result =
                self.combined_linear_response_into(&raw_perturbation, &mut response);
            self.ideal_raw_buf = raw_perturbation;
            if let Err(err) = response_result {
                self.ideal_response_buf = response;
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!("sensitivity response failed: {err}"),
                });
            }
            #[cfg(any(test, feature = "profiling"))]
            {
                self.ideal_capacity_counters.joint_sensitivity_responses += 1;
            }
            for row_pos in 0..request_count {
                let row_zone_idx = self.ideal_order[row_pos];
                let (_, _, output_idx) = self.zone_solve_indices[row_zone_idx];
                let active = self.active_flow_model;
                let model = match active {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let sensitivity = (model.c().row(output_idx) * &*response)[0]
                    + model.d()[(output_idx, input_col)];
                if !sensitivity.is_finite() {
                    self.ideal_response_buf = response;
                    return Err(ThermalSolverError::IdealCapacitySolveFailed {
                        detail: format!(
                            "non-finite sensitivity for zone {:?} from input column {input_col}",
                            self.ideal_request_zones[row_pos]
                        ),
                    });
                }
                self.ideal_gain_matrix[row_pos * request_count + col_pos] = sensitivity;
            }
            self.ideal_response_buf = response;
            if self.config.interior_exchange.is_active() {
                self.store_multi_zone_response_rows(col_pos);
            }
        }

        if convection_surface_count > 0 {
            self.compute_ideal_convection_coefficients(request_count, convection_surface_count)?;
            self.ideal_convection_flux.fill(0.0);
        }
        if self.config.interior_exchange.is_active() {
            return self.solve_joint_exact_capacities(request_count, out);
        }

        for pos in 0..request_count {
            let kind = self.ideal_target_kind[pos];
            self.ideal_active[pos] = kind == TARGET_KIND_FIXED;
            self.ideal_targets[pos] = if kind == TARGET_KIND_COOLING {
                self.ideal_cool_bounds[pos]
            } else {
                self.ideal_heat_bounds[pos]
            };
        }

        let max_iterations =
            2 * request_count + 4 + if convection_surface_count > 0 { 36 } else { 0 };
        for iteration in 0..=max_iterations {
            self.solve_active_band_system(request_count)?;
            self.evaluate_joint_final_temps(request_count);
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
            let floor_changed = if convection_surface_count > 0 {
                self.compute_ideal_convection_fluxes(request_count, convection_surface_count)?
            } else {
                false
            };
            if !band_changed && !floor_changed {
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
            if iteration == max_iterations {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "coupled ideal-capacity active-set did not converge in \
                         {max_iterations} iterations"
                    ),
                });
            }
        }
        Err(ThermalSolverError::IdealCapacitySolveFailed {
            detail: "coupled ideal-capacity active-set terminated unexpectedly".to_string(),
        })
    }

    fn solve_active_band_system(&mut self, request_count: usize) -> Result<(), ThermalSolverError> {
        self.ideal_active_order.clear();
        for pos in 0..request_count {
            if self.ideal_active[pos] {
                self.ideal_active_order.push(pos);
            }
        }
        for pos in 0..request_count {
            self.ideal_capacities[pos] = self.ideal_neutral_buf[pos];
        }
        let active_count = self.ideal_active_order.len();
        if active_count == 0 {
            return Ok(());
        }
        let matrix_len = active_count * active_count;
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
            let convection_surface_count = self.config.interior_convection_surfaces.len();
            if convection_surface_count > 0 {
                for surface in 0..convection_surface_count {
                    rhs -= self.ideal_convection_coeff
                        [row_pos * convection_surface_count + surface]
                        * self.ideal_convection_flux[surface];
                }
            }
            self.ideal_rhs_buf[p] = rhs;
        }
        self.ideal_gain_lu
            .factor(active_count, &self.ideal_system_matrix[..matrix_len])
            .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!(
                    "sensitivity matrix factorization failed for zones {:?}: {err}",
                    self.ideal_active_order
                        .iter()
                        .map(|&pos| self.ideal_request_zones[pos])
                        .collect::<Vec<_>>()
                ),
            })?;
        self.ideal_gain_lu
            .solve(active_count, &mut self.ideal_rhs_buf[..active_count])
            .map_err(|err| ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!(
                    "sensitivity matrix solve failed for zones {:?}: {err}",
                    self.ideal_active_order
                        .iter()
                        .map(|&pos| self.ideal_request_zones[pos])
                        .collect::<Vec<_>>()
                ),
            })?;
        for p in 0..active_count {
            let pos = self.ideal_active_order[p];
            let value = self.ideal_rhs_buf[p];
            if !value.is_finite() {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!(
                        "non-finite solved capacity for zone {:?}",
                        self.ideal_request_zones[pos]
                    ),
                });
            }
            self.ideal_capacities[pos] = value;
        }
        Ok(())
    }

    fn evaluate_joint_final_temps(&mut self, request_count: usize) {
        let convection_surface_count = self.config.interior_convection_surfaces.len();
        for row_pos in 0..request_count {
            let mut value = self.ideal_base_temps[row_pos];
            for col_pos in 0..request_count {
                value += self.ideal_gain_matrix[row_pos * request_count + col_pos]
                    * self.ideal_capacities[col_pos];
            }
            for surface in 0..convection_surface_count {
                value += self.ideal_convection_coeff[row_pos * convection_surface_count + surface]
                    * self.ideal_convection_flux[surface];
            }
            self.ideal_final_temps[row_pos] = value;
        }
    }

    fn compute_ideal_convection_coefficients(
        &mut self,
        request_count: usize,
        convection_surface_count: usize,
    ) -> Result<(), ThermalSolverError> {
        let n_states = self.model.state_dim();
        for surface_index in 0..convection_surface_count {
            let (zone_input_col, surface_input_col) = {
                let surface = &self.config.interior_convection_surfaces[surface_index];
                (surface.zone_input_col, surface.surface_input_col)
            };
            let mut raw = std::mem::take(&mut self.ideal_raw_buf);
            {
                let active = self.active_flow_model;
                let model = match active {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let b_eff = model.b_eff();
                for row in 0..n_states {
                    raw[row] = b_eff[(row, zone_input_col)] - b_eff[(row, surface_input_col)];
                }
            }
            let mut response = std::mem::take(&mut self.ideal_response_buf);
            let result = self.combined_linear_response_into(&raw, &mut response);
            self.ideal_raw_buf = raw;
            if let Err(err) = result {
                self.ideal_response_buf = response;
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!("interior-convection transfer response failed: {err}"),
                });
            }
            for row_pos in 0..request_count {
                let row_zone_idx = self.ideal_order[row_pos];
                let (_, _, output_idx) = self.zone_solve_indices[row_zone_idx];
                let active = self.active_flow_model;
                let model = match active {
                    Some(idx) => &self.config.ventilation.flow_models[idx].model,
                    None => &self.model,
                };
                let coeff = (model.c().row(output_idx) * &*response)[0]
                    + model.d()[(output_idx, zone_input_col)]
                    - model.d()[(output_idx, surface_input_col)];
                self.ideal_convection_coeff[row_pos * convection_surface_count + surface_index] =
                    coeff;
            }
            self.ideal_response_buf = response;
        }
        Ok(())
    }

    fn compute_ideal_convection_fluxes(
        &mut self,
        request_count: usize,
        convection_surface_count: usize,
    ) -> Result<bool, ThermalSolverError> {
        let mut trial = std::mem::take(&mut self.ideal_convection_trial_u);
        trial.copy_from(&self.ideal_background_buf);
        for pos in 0..request_count {
            let zone_idx = self.ideal_order[pos];
            let (_, input_col, _) = self.zone_solve_indices[zone_idx];
            trial[input_col] = self.ideal_capacities[pos];
        }
        let result = self.interior_convection_fluxes(&trial);
        self.ideal_convection_trial_u = trial;
        if let Err(err) = result {
            return Err(ThermalSolverError::IdealCapacitySolveFailed {
                detail: format!("interior-convection projection failed: {err}"),
            });
        }
        let mut changed = false;
        for surface in 0..convection_surface_count {
            let next = self.interior_convection_flux_buf[surface];
            if !next.is_finite() {
                return Err(ThermalSolverError::IdealCapacitySolveFailed {
                    detail: format!("interior-convection flux {next} is non-finite"),
                });
            }
            if (next - self.ideal_convection_flux[surface]).abs() > 1e-9 {
                changed = true;
            }
            self.ideal_convection_flux_next[surface] = next;
        }
        self.ideal_convection_flux[..convection_surface_count]
            .copy_from_slice(&self.ideal_convection_flux_next[..convection_surface_count]);
        Ok(changed)
    }
}

impl ThermalSolver {
    /// Routes the legacy single-target entry point through the coupled joint
    /// solve whenever doorway mixing is active; without active doorway mixing
    /// the scalar path is untouched bit-for-bit.
    pub(super) fn solve_ideal_capacity_doorway_coupled(
        &mut self,
        zone: ZoneId,
        target_c: f64,
    ) -> Result<f64, ThermalSolverError> {
        let request = [IdealCapacityRequest::fixed(zone, target_c)];
        let mut out = std::mem::take(&mut self.ideal_single_out_buf);
        let result = self.solve_ideal_capacities_for_targets(&request, &mut out);
        let capacity = result.map(|()| out.first().map_or(0.0, |(_, capacity)| *capacity));
        self.ideal_single_out_buf = out;
        capacity
    }
}
