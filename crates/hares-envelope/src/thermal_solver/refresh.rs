//! Prepared-step non-HVAC port refresh for the ideal-capacity solve.

use chrono::Datelike as _;
use hares_types::{EnvironmentState, HaresError, PortSlots};

use super::ThermalInputPhase;
use super::ThermalSolver;
use super::solar::resnet_is_winter;

impl ThermalSolver {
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
    /// thermostat cut-out and drops cooling for a full step.
    ///
    /// Returns `Ok(false)` when the solver is not in the prepared phase or the
    /// current non-HVAC port vector already matches the prepared one with no
    /// late delta to clear. Otherwise the prepared port share is updated and
    /// `Ok(true)` signals the caller to re-collect ideal capacities. On the
    /// floor-buoyancy path the pre-buoyancy background is updated in place and
    /// the projected `last_u` is left to the upcoming integrate, which rebuilds
    /// it from the step's full ports; the cached `N·x`, the airflow and
    /// environment captures, and the Woodbury factorization stay intact.
    pub fn refresh_prepared_port_inputs(
        &mut self,
        ports: &PortSlots,
        env: &EnvironmentState,
    ) -> std::result::Result<bool, HaresError> {
        if self.input_phase != ThermalInputPhase::Prepared {
            return Ok(false);
        }
        let had_late_delta = self
            .late_non_hvac_port_input_delta
            .iter()
            .any(|&delta| delta != 0.0);
        let no_current_port_gains = ports.thermal.iter().all(|thermal| {
            thermal.sensible_gain_w == 0.0
                && thermal.radiant_gain_w == 0.0
                && thermal.shortwave_gain_w == 0.0
        });
        if no_current_port_gains && self.non_hvac_port_input_w.iter().all(|&value| value == 0.0) {
            if !had_late_delta {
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
        let mut scratch_u = std::mem::take(&mut self.ideal_background_buf);
        scratch_u.fill(0.0);
        let shortwave_is_winter = resnet_is_winter(env.current_time.month());
        self.apply_port_inputs_and_non_hvac(
            &mut scratch_u,
            &mut new_non_hvac,
            ports,
            shortwave_is_winter,
        );
        self.ideal_background_buf = scratch_u;
        self.non_hvac_port_input_buf = new_non_hvac;

        let ports_changed = self
            .non_hvac_port_input_buf
            .iter()
            .zip(self.non_hvac_port_input_w.iter())
            .any(|(&new, &old)| new != old);
        let had_late_delta = self
            .late_non_hvac_port_input_delta
            .iter()
            .any(|&delta| delta != 0.0);
        if !ports_changed && !had_late_delta {
            return Ok(false);
        }
        if !ports_changed {
            self.late_non_hvac_port_input_delta.fill(0.0);
            self.shared_prefix_valid = false;
            return Ok(true);
        }

        if self.config.floor_buoyancy_surfaces.is_empty() {
            for i in 0..self.last_u.len() {
                self.last_u[i] += self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
            }
        } else {
            for i in 0..self.floor_buoyancy_pre_u.len() {
                self.floor_buoyancy_pre_u[i] +=
                    self.non_hvac_port_input_buf[i] - self.non_hvac_port_input_w[i];
            }
        }
        self.non_hvac_port_input_w
            .copy_from(&self.non_hvac_port_input_buf);
        self.late_non_hvac_port_input_delta.fill(0.0);
        self.shared_prefix_valid = false;
        Ok(true)
    }
}
