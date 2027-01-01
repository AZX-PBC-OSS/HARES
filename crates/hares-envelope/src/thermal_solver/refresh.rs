//! Prepared-step non-HVAC port refresh for the ideal-capacity solve.

use chrono::Datelike as _;
use hares_types::{EnvironmentState, HaresError, PortSlots};

use super::ThermalInputPhase;
use super::ports::non_hvac_sensible_radiant;
use super::solar::resnet_is_winter;
use super::{ThermalSolver, sync_cached_kiva_ground_temperatures};

fn non_hvac_source_bits(thermal: &hares_types::ThermalAccumulator) -> (u64, u64, u64) {
    let (sensible, radiant) = non_hvac_sensible_radiant(thermal);
    (
        sensible.to_bits(),
        radiant.to_bits(),
        thermal.shortwave_gain_w.to_bits(),
    )
}

#[derive(Clone, Copy)]
enum LateDeltaMode {
    Clear,
    Retain,
}

impl ThermalSolver {
    pub(super) fn record_prepared_non_hvac_ports(&mut self, ports: &PortSlots) {
        self.prepared_non_hvac_port_sources.clear();
        for thermal in &ports.thermal {
            let (sensible, radiant, shortwave) = non_hvac_source_bits(thermal);
            self.prepared_non_hvac_port_sources
                .push((thermal.zone, sensible, radiant, shortwave));
        }
    }

    /// Refresh the prepared step's non-HVAC port background to the exact
    /// current ports and clear the previous step's late-arrival delta.
    ///
    /// The dwelling pipeline calls this after `ExecutionStage::Independent`
    /// and `ExecutionStage::Electrical` equipment have deposited their
    /// current-step gains and before thermal equipment solves ideal
    /// capacities. The prepare build happened before those equipment stepped,
    /// so without this refresh the ideal solve would predict their gains from
    /// the previous step's `late_non_hvac_port_input_delta`; when a transient
    /// load turns off, that stale subtraction overcools the zone past the
    /// thermostat cut-out and drops cooling for a full step. Clearing the late
    /// delta suits the coordinated pipeline, whose deferred source and storage
    /// gains are not thermal-stage loads.
    ///
    /// Returns `Ok(false)` when the solver is not in the prepared phase or the
    /// current non-HVAC port vector already matches the prepared one with no
    /// late delta to clear. Otherwise the prepared port share is updated and
    /// `Ok(true)` signals the caller to re-collect ideal capacities. On the
    /// interior-convection path the pre-projection background is updated and the
    /// projected `last_u` is left to the upcoming integrate, which rebuilds it
    /// from the step's full ports; the cached `N*x`, the airflow and
    /// environment captures, and the Woodbury factorization stay intact.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Envelope`] when a coupled Kiva driver cannot be
    /// re-solved from the updated background's referenced inputs. The committed
    /// prepared background, recorded port sources, late delta, and solve
    /// prefix are left unchanged so the caller can reject the ports and retry.
    pub fn refresh_prepared_port_inputs(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
    ) -> Result<bool, HaresError> {
        self.refresh_prepared_port_inputs_with_late_delta(ports, env, LateDeltaMode::Clear)
    }

    /// Refresh the prepared step's non-HVAC port background while retaining
    /// the previous step's late-arrival delta.
    ///
    /// The legacy pipeline calls this at the start of its thermal leg. After
    /// the refresh establishes the current pre-thermal baseline, the retained
    /// late delta carries the previous step's thermal-stage non-HVAC gains
    /// (duct losses and water-heater jacket losses) into the ideal-capacity
    /// solve instead of dropping them. Because the retained delta is
    /// intentional, an unchanged port background returns `Ok(false)` without
    /// clearing it or triggering a redundant ideal solve; a changed background
    /// updates the prepared share and returns `Ok(true)`, exactly as the
    /// clearing refresh does. Direct solver callers and the coordinated
    /// pipeline use [`Self::refresh_prepared_port_inputs`].
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Envelope`] under the same coupled Kiva driver
    /// solve failure as [`Self::refresh_prepared_port_inputs`], with
    /// the same unchanged-state guarantee.
    pub fn refresh_prepared_port_inputs_retaining_late_delta(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
    ) -> Result<bool, HaresError> {
        self.refresh_prepared_port_inputs_with_late_delta(ports, env, LateDeltaMode::Retain)
    }

    // Keep the port-refresh traversal out of the step-pipeline callers.
    #[inline(never)]
    fn refresh_prepared_port_inputs_with_late_delta(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
        mode: LateDeltaMode,
    ) -> Result<bool, HaresError> {
        if self.input_phase != ThermalInputPhase::Prepared {
            return Ok(false);
        }
        let clears_late_delta = matches!(mode, LateDeltaMode::Clear);
        let had_late_delta = self
            .late_non_hvac_port_input_delta
            .iter()
            .any(|&delta| delta != 0.0);
        if self.prepared_non_hvac_port_sources.len() == ports.thermal.len()
            && self
                .prepared_non_hvac_port_sources
                .iter()
                .zip(&ports.thermal)
                .all(|(&(zone, sensible, radiant, shortwave), thermal)| {
                    let current = non_hvac_source_bits(thermal);
                    thermal.zone == zone
                        && current.0 == sensible
                        && current.1 == radiant
                        && current.2 == shortwave
                })
        {
            if !clears_late_delta || !had_late_delta {
                return Ok(false);
            }
            self.late_non_hvac_port_input_delta.fill(0.0);
            self.shared_prefix_valid = false;
            return Ok(true);
        }
        let no_current_port_gains = ports.thermal.iter().all(|thermal| {
            thermal.sensible_gain_w == 0.0
                && thermal.radiant_gain_w == 0.0
                && thermal.shortwave_gain_w == 0.0
        });
        if no_current_port_gains && self.non_hvac_port_input_w.iter().all(|&value| value == 0.0) {
            if !clears_late_delta || !had_late_delta {
                return Ok(false);
            }
            self.late_non_hvac_port_input_delta.fill(0.0);
            self.shared_prefix_valid = false;
            return Ok(true);
        }
        // Recompute the current non-HVAC port-only vector through the same
        // traversal `build_input_vector` owns. The full-vector target is a
        // throwaway: the shared helper requires it to keep the port injection
        // arithmetic and distribution weights identical to the prepare build.
        let mut new_non_hvac = std::mem::take(&mut self.non_hvac_port_input_buf);
        new_non_hvac.fill(0.0);
        let shortwave_is_winter = resnet_is_winter(env.current_time.month());
        let only_non_hvac_categories = ports.thermal.iter().all(|thermal| {
            let (sensible, radiant, _) = non_hvac_source_bits(thermal);
            sensible == thermal.sensible_gain_w.to_bits()
                && radiant == thermal.radiant_gain_w.to_bits()
        });
        if only_non_hvac_categories {
            self.apply_port_convective_inputs(&mut new_non_hvac, ports);
            self.apply_port_radiant_inputs(&mut new_non_hvac, ports);
            let _ = self.apply_port_shortwave_inputs(&mut new_non_hvac, ports, shortwave_is_winter);
        } else {
            let mut scratch_u = std::mem::take(&mut self.ideal_background_buf);
            scratch_u.fill(0.0);
            self.apply_port_inputs_and_non_hvac(
                &mut scratch_u,
                &mut new_non_hvac,
                ports,
                shortwave_is_winter,
            );
            self.ideal_background_buf = scratch_u;
        }
        self.non_hvac_port_input_buf = new_non_hvac;

        let ports_changed = self
            .non_hvac_port_input_buf
            .iter()
            .zip(self.non_hvac_port_input_w.iter())
            .any(|(&new, &old)| new != old);
        if !ports_changed {
            self.record_prepared_non_hvac_ports(ports);
            if !clears_late_delta || !had_late_delta {
                return Ok(false);
            }
            self.late_non_hvac_port_input_delta.fill(0.0);
            self.shared_prefix_valid = false;
            return Ok(true);
        }

        let changes_coupled_refresh = {
            let background = if !self.config.has_nonlinear_interior_exchange() {
                &self.last_u
            } else {
                &self.interior_convection_pre_u
            };
            self.ground_system.port_delta_changes_coupled_refresh(
                &self.non_hvac_port_input_buf,
                &self.non_hvac_port_input_w,
                background,
            )
        };
        if changes_coupled_refresh {
            // Stage the port-updated background in the preallocated scratch
            // and re-solve the coupled Kiva driver columns before committing,
            // so a rejected referenced input leaves the committed background
            // and recorded sources untouched.
            if !self.config.has_nonlinear_interior_exchange() {
                self.ideal_background_buf.copy_from(&self.last_u);
            } else {
                self.ideal_background_buf
                    .copy_from(&self.interior_convection_pre_u);
            }
            for i in 0..self.ideal_background_buf.len() {
                self.ideal_background_buf[i] +=
                    self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
            }
            self.ground_system.refresh_coupled_driver_columns(
                &self.x,
                &mut self.ideal_background_buf,
                &mut self.kiva_temperatures_buf,
            )?;
            if !self.config.has_nonlinear_interior_exchange() {
                self.last_u.copy_from(&self.ideal_background_buf);
            } else {
                self.interior_convection_pre_u
                    .copy_from(&self.ideal_background_buf);
            }
        } else if !self.config.has_nonlinear_interior_exchange() {
            for i in 0..self.last_u.len() {
                self.last_u[i] += self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
            }
        } else {
            for i in 0..self.interior_convection_pre_u.len() {
                self.interior_convection_pre_u[i] +=
                    self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
            }
        }
        if !self.config.has_nonlinear_interior_exchange() {
            sync_cached_kiva_ground_temperatures(
                &self.wiring,
                &mut self.cached_ground_temps_c,
                self.last_u.as_slice(),
            );
        } else {
            sync_cached_kiva_ground_temperatures(
                &self.wiring,
                &mut self.cached_ground_temps_c,
                self.interior_convection_pre_u.as_slice(),
            );
        }
        self.non_hvac_port_input_w
            .copy_from(&self.non_hvac_port_input_buf);
        if clears_late_delta {
            self.late_non_hvac_port_input_delta.fill(0.0);
        }
        self.record_prepared_non_hvac_ports(ports);
        self.shared_prefix_valid = false;
        Ok(true)
    }
}
