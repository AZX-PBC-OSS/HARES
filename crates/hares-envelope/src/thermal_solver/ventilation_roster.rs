//! Staged installation of a validated live ventilation roster update.

use std::collections::HashMap;

use hares_types::ZoneId;

use super::config::Result;
use super::input_cache::AirflowCache;
use super::{ThermalSolver, VentilationRosterUpdate};

/// A validated ventilation roster update whose replacement buffers are
/// allocated during preparation, so [`ThermalSolver::commit_ventilation_roster`]
/// installs it infallibly and without allocating. Commit it to the same solver
/// that prepared it, without intervening solver mutation.
#[must_use = "a prepared ventilation roster must be committed"]
#[derive(Debug)]
pub struct PreparedVentilationRoster {
    balanced: bool,
    direction: hares_physics::duct_model::MechanicalVentilationDirection,
    sensible_recovery_efficiency: f64,
    latent_recovery_efficiency: f64,
    primary_flow_m3_s: f64,
    zone_flow_m3_s: HashMap<ZoneId, f64>,
    airflow_cache: AirflowCache,
}

impl ThermalSolver {
    /// Validates a ventilation roster update and stages every container the
    /// commit installs, without mutating this solver.
    ///
    /// # Errors
    ///
    /// The same flow, zone-wiring, direct-coupling, and recovery errors
    /// [`Self::validate_ventilation_roster`] returns.
    pub fn prepare_ventilation_roster(
        &self,
        update: &VentilationRosterUpdate,
    ) -> Result<PreparedVentilationRoster> {
        self.validate_ventilation_roster(update)?;
        let zone_flow_capacity = self
            .config
            .ventilation
            .zone_flow_m3_s
            .capacity()
            .max(update.zone_flows_m3_s.len());
        let mut zone_flow_m3_s = HashMap::with_capacity(zone_flow_capacity);
        zone_flow_m3_s.extend(
            update
                .zone_flows_m3_s
                .iter()
                .map(|(&zone, &flow)| (zone, flow)),
        );
        let airflow_cache = AirflowCache::with_capacities(
            self.zone_temps_buf.len(),
            zone_flow_m3_s.len(),
            self.config.ventilation.zone_flow_schedule_cols.len(),
        );
        Ok(PreparedVentilationRoster {
            balanced: update.balanced,
            direction: update.direction,
            sensible_recovery_efficiency: update.sensible_recovery_efficiency,
            latent_recovery_efficiency: update.latent_recovery_efficiency,
            primary_flow_m3_s: update.primary_flow_m3_s,
            zone_flow_m3_s,
            airflow_cache,
        })
    }

    /// Installs a roster staged by [`Self::prepare_ventilation_roster`] on this
    /// solver by assignments and swaps only, reproducing the field updates and
    /// cache invalidations of [`Self::apply_ventilation_roster_ref`].
    pub fn commit_ventilation_roster(&mut self, prepared: PreparedVentilationRoster) {
        let PreparedVentilationRoster {
            balanced,
            direction,
            sensible_recovery_efficiency,
            latent_recovery_efficiency,
            primary_flow_m3_s,
            mut zone_flow_m3_s,
            airflow_cache,
        } = prepared;
        self.config.ventilation.balanced = balanced;
        self.config.ventilation.mechanical_direction = direction;
        self.config.ventilation.sensible_recovery_efficiency = sensible_recovery_efficiency;
        self.config.ventilation.latent_recovery_efficiency = latent_recovery_efficiency;
        self.config.ventilation_flow_m3_s = primary_flow_m3_s;
        std::mem::swap(
            &mut self.config.ventilation.zone_flow_m3_s,
            &mut zone_flow_m3_s,
        );
        self.airflow_cache = airflow_cache;
        self.last_prepared_air_density_kg_m3 = None;
        self.infiltration_buf.clear();
        self.coupling_buf.clear();
        self.coupling_is_inert = false;
        self.coupling_inputs_reusable = false;
        self.invalidate_woodbury_factorization();
        self.invalidate_shared_prefix();
        self.invalidate_doorway_operator();
        self.airflow_cache.invalidate();
    }
}
