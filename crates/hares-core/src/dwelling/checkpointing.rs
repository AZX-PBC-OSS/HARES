//! Checkpoint save, and validated restore that leaves the dwelling unchanged
//! when any part of the checkpoint is rejected.

use std::collections::{HashMap, HashSet};

use chrono_tz::Tz;
use hares_envelope::FluidSolver;
use hares_input::Destination;
use hares_output::MetricsCalculator;
use hares_types::{EnvironmentState, HaresError, ZoneId};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use super::Dwelling;
use crate::checkpoint::{
    ActorStateCheckpoint, CHECKPOINT_VERSION, DwellingCheckpoint, EquipmentStateCheckpoint,
    ReportSection,
};
use crate::health::WarmupOutcome;
use crate::rng::{EV_DRIVER_STREAM_COUNT, RNG_STREAM_EV_DRIVER_BASE};
use hares_tariff::{BillingPeriodSummary, TariffEvaluator, TariffSnapshot};

type Result<T> = std::result::Result<T, HaresError>;

impl Dwelling {
    /// Snapshot current simulation state to an in-memory checkpoint struct.
    pub fn save_checkpoint(&self) -> Result<DwellingCheckpoint> {
        if let Some(ended) = &self.terminal_error {
            return Err(HaresError::Simulation(format!(
                "the run ended part way through a step, so its state is not a \
                 resumable checkpoint: {ended}"
            )));
        }
        // humidity_ratios is a HashMap; sort by zone so serialized checkpoints
        // of identical state are byte-identical (restore is order-insensitive).
        let mut humidity_states: Vec<(ZoneId, f64)> = self
            .humidity_solver
            .humidity_ratios
            .iter()
            .map(|(zone, value)| (*zone, *value))
            .collect();
        humidity_states.sort_by_key(|&(zone, _)| zone);
        let fluid_states = self.fluid_solver.snapshot_payload();
        // A host equipment's nullable withdrawal is absent to every reader
        // (`get` returns `None`), but its private NaN marker cannot ride
        // JSON. Encode that absence by omitting the channel from the
        // actor-facing snapshot. The adapter's opaque blob still carries
        // the exact declared map, including its nullable withdrawal
        // markers. Built-in equipment keeps the established fail-closed
        // rejection of withdrawn telemetry.
        let host_names: HashSet<&str> = self
            .equipment
            .iter()
            .filter(|eq| eq.is_host_equipment())
            .map(|eq| eq.descriptor().name.as_str())
            .collect();
        let mut env_equipment_telemetry = self.latest_env.equipment_telemetry.clone();
        for (name, telemetry) in &mut env_equipment_telemetry {
            if !host_names.contains(name.as_str()) {
                continue;
            }
            let withdrawn: Vec<String> = telemetry
                .iter_all()
                .filter(|(_, value)| value.is_nan())
                .map(|(key, _)| key.to_string())
                .collect();
            for key in withdrawn {
                telemetry.unregister(&key);
            }
        }

        if self.consecutive_step_failures.len() != self.equipment.len() {
            return Err(HaresError::InvalidState(format!(
                "{} failure streaks for {} equipment: the streaks are index-aligned \
                 with the equipment",
                self.consecutive_step_failures.len(),
                self.equipment.len()
            )));
        }
        let mut equipment_states = Vec::with_capacity(self.equipment.len());
        for (eq, &consecutive_step_failures) in
            self.equipment.iter().zip(&self.consecutive_step_failures)
        {
            match eq.save_state() {
                Ok(blob) => {
                    let desc = eq.descriptor();
                    equipment_states.push(EquipmentStateCheckpoint {
                        name: desc.name.clone(),
                        equipment_id: desc.id.0,
                        consecutive_step_failures,
                        blob,
                    });
                }
                Err(e) => {
                    #[cfg(feature = "observe")]
                    tracing::error!(
                        equipment_name = %eq.descriptor().name,
                        equipment_type = %eq.descriptor().equipment_type,
                        equipment_id = %eq.descriptor().id,
                        error = %e,
                        bldg_id = self.bldg_id,
                        "checkpoint save_state failed for equipment",
                    );
                    return Err(e);
                }
            }
        }

        let checkpoint = DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: self.bldg_id,
            timestep_index: self.clock.current_step(),
            env_equipment_telemetry,
            env_equipment_core: self.latest_env.equipment_core.clone(),
            equipment_states,
            rng_state: self.rng.get_seed(),
            thermal: self.thermal_solver.snapshot_state(),
            humidity_states,
            fluid_states,
            rng_stream: self.rng.get_stream(),
            rng_word_pos: self.rng.get_word_pos(),
            actor_states: self
                .actors
                .iter()
                .map(|a| {
                    a.save_state().map(|blob| ActorStateCheckpoint {
                        name: a.name().to_string(),
                        schema_version: a.checkpoint_version(),
                        blob,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            prior_electrical_summary: self.prior_electrical_summary.clone(),
            next_ev_driver_stream: self.next_ev_driver_stream,
            tariff_state: match self.tariff_evaluator.as_ref() {
                Some(evaluator) => Some(evaluator.snapshot_state().to_blob()?),
                None => None,
            },
            billing_summaries: self
                .billing_summaries
                .iter()
                .map(BillingPeriodSummary::snapshot)
                .collect(),
            metrics: self
                .metrics_calculator
                .as_ref()
                .map(MetricsCalculator::snapshot),
            reports: self
                .recorders
                .iter()
                .zip(self.reports.iter())
                .map(|(recorder, spec)| ReportSection {
                    name: spec.name.clone(),
                    rows: recorder.rows_snapshot(),
                })
                .collect(),
            health: self.health.clone(),
            electrical: crate::checkpoint::ElectricalCheckpoint {
                net_active_w: self.electrical_solver.net_active_w(),
                net_reactive_var: self.electrical_solver.net_reactive_var(),
                island_unserved_w: self.island_unserved_w,
                island_excess_w: self.island_excess_w,
                switchover_unserved_energy_j: self.electrical_solver.switchover_unserved_energy_j(),
                buses: self
                    .roster
                    .bus_topology
                    .buses()
                    .iter()
                    .map(|&bus| crate::checkpoint::ElectricalBusCheckpoint {
                        bus_id: bus,
                        net_active_w: self.electrical_solver.bus_net_active_w(bus),
                        net_reactive_var: self.electrical_solver.bus_net_reactive_var(bus),
                        switchover_unserved_energy_j: self
                            .electrical_solver
                            .bus_switchover_unserved_energy_j(bus),
                        component_idx: self
                            .roster
                            .bus_topology
                            .live_component_of(bus, &self.latest_env.grid)
                            .and_then(|component| {
                                self.roster.bus_topology.component_index(component)
                            }),
                    })
                    .collect(),
                island_components: (0..self.roster.bus_topology.components().len())
                    .map(|i| {
                        let (unserved_w, excess_w) = self
                            .island_component_imbalance
                            .get(i)
                            .copied()
                            .unwrap_or((0.0, 0.0));
                        crate::checkpoint::ElectricalIslandCheckpoint {
                            island_unserved_w: unserved_w,
                            island_excess_w: excess_w,
                        }
                    })
                    .collect(),
                grid: crate::checkpoint::GridStateCheckpoint {
                    island_bus_voltage_pu: self.latest_env.grid.island_bus_voltage_pu,
                    main_energized_fraction: self.latest_env.grid.main_energized_fraction,
                    sub_buses: self.latest_env.grid.sub_buses.clone(),
                },
            },
            warnings: self.warnings.snapshot(),
        };
        checkpoint.validate_for_json()?;
        Ok(checkpoint)
    }

    /// Restore simulation state from a checkpoint.
    ///
    /// Every part of the checkpoint is validated against this dwelling
    /// before anything changes. Equipment and actor blobs can only be
    /// checked by decoding them, so they load first; if one fails, every
    /// equipment and actor is reloaded with the state it held before the
    /// call. On any error the dwelling is therefore left as it was.
    ///
    /// The restore replaces all of a run's state, so it also resumes a run
    /// that ended part way through a step (the failure budget): the
    /// half-stepped port contributions are dropped and stepping is allowed
    /// again once the restore has succeeded. The finished-run latch is
    /// part of that state: a restored dwelling's later `finish()`
    /// finalises the restored run and returns its own result, never a
    /// result recorded before the restore.
    pub fn load_checkpoint(&mut self, cp: DwellingCheckpoint) -> Result<()> {
        // The stage-rank scratch needs no invalidation here: the restore
        // validates the checkpoint's equipment against this dwelling's
        // live roster (`matched_equipment_states`) and never rebuilds the
        // roster, the buffer is not checkpoint state, and the next step's
        // equipment phase clears the buffer before its first push (the
        // field's doc carries the full proof). A restored step therefore
        // cannot read a rank from the pre-restore run.
        self.validate_building_state(&cp)?;
        self.validate_electrical_checkpoint(&cp)?;
        // The run-surface sections validate against this dwelling before
        // anything changes: a report the dwelling cannot resume, a
        // section without its live counterpart (or the reverse), a metrics
        // plan that resolves differently, or a summary in a foreign zone
        // is a typed error leaving the dwelling as it was. The tariff
        // snapshot decodes here too; the evaluator rebuild below reuses it.
        let (tariff_snapshot, evaluator_tz) = self.validate_run_sections(&cp)?;
        let equipment_states = self.matched_equipment_states(&cp)?;
        let equipment_blobs: Vec<&[u8]> = equipment_states
            .iter()
            .map(|state| state.blob.as_slice())
            .collect();
        let actor_blobs = self.matched_actor_blobs(&cp)?;
        // The tariff evaluator rebuilds from its decoded snapshot before
        // anything mutates, so a snapshot that fails to restore leaves the
        // dwelling as it was.
        let tariff_evaluator = tariff_snapshot
            .as_ref()
            .map(TariffEvaluator::from_snapshot)
            .transpose()?;
        // The closed periods' summaries resolve in the restored tariff's
        // zone before anything changes.
        let billing_summaries = cp
            .billing_summaries
            .iter()
            .map(|summary| BillingPeriodSummary::from_snapshot(summary.clone(), evaluator_tz))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let restore_step = match cp.timestep_index {
            0 => match cp.health.warmup {
                WarmupOutcome::Ran { .. } => {
                    // Warm-up replays the first day and resets its clock on
                    // every iteration. Its final environment, which the
                    // run-start checkpoint carries, is the replay day's last
                    // step, not production step 0.
                    super::steps_per_day_exact(self.clock.time_res.num_milliseconds())? - 1
                }
                WarmupOutcome::Disabled => 0,
            },
            step => step - 1,
        };
        let use_initial_environment_zones =
            cp.timestep_index == 0 && matches!(cp.health.warmup, WarmupOutcome::Disabled);
        let restore_env = self.environment_with_checkpoint_zones(
            &cp,
            restore_step,
            use_initial_environment_zones,
        )?;
        self.load_component_states(&equipment_blobs, &actor_blobs, |dwelling| {
            dwelling.check_ev_driver_cursor(cp.next_ev_driver_stream)
        })?;
        self.consecutive_step_failures = equipment_states
            .iter()
            .map(|state| state.consecutive_step_failures)
            .collect();

        self.latest_env = restore_env;
        // The environment grid view resolved at the checkpoint step is the
        // written run's: the update inside `environment_with_checkpoint_zones`
        // stamped the rebuild's override defaults, so a between-steps bus
        // read before the first post-restore step would otherwise differ from
        // the written run's. Frequency stays the restoring run's input; utility
        // voltage is reconciled below from the checkpoint's resolved view.
        self.latest_env.grid.island_bus_voltage_pu = cp.electrical.grid.island_bus_voltage_pu;
        self.latest_env.grid.main_energized_fraction = cp.electrical.grid.main_energized_fraction;
        self.latest_env.grid.sub_buses = cp.electrical.grid.sub_buses.clone();
        // `voltage_pu` is a run input, not checkpoint state, but the
        // between-steps outage view must agree with the checkpointed step:
        // `grid_outage()` and the next step's `prior_step_outage` capture
        // both read it. Restoring a mid-outage checkpoint after a caller's
        // `set_grid_voltage(0.0)` leaves it at 0.0 (the override is applied
        // by `environment_with_checkpoint_zones`); restoring a utility-up
        // checkpoint onto a dwelling that already applied an outage override
        // clears the stale outage so the next step re-enters it cleanly. The
        // declared service voltage is the non-outage fallback, never a
        // non-default donor override.
        if cp.electrical.grid.was_utility_outage() {
            self.latest_env.grid.voltage_pu = 0.0;
        } else if self.latest_env.grid.voltage_pu == 0.0 {
            let service_voltage_pu = self.sim_config.grid.voltage_pu;
            self.latest_env.grid.voltage_pu = if service_voltage_pu == 0.0 {
                1.0
            } else {
                service_voltage_pu
            };
        }
        self.apply_building_state(&cp)?;
        self.clock.current_step = cp.timestep_index;
        let mut restored_rng = ChaCha8Rng::from_seed(cp.rng_state);
        restored_rng.set_stream(cp.rng_stream);
        restored_rng.set_word_pos(cp.rng_word_pos);
        self.rng = restored_rng;
        self.prior_electrical_summary = cp.prior_electrical_summary;
        self.next_ev_driver_stream = cp.next_ev_driver_stream;
        // The tariff evaluator's state restores exactly: a resumed dwelling
        // with a tariff prices and bills the post-restore steps as the
        // continuous run would, open period and accruals included. A
        // checkpoint without a tariff leaves the dwelling without one. The
        // prior-segment path (`restore_building_state`) does not restore the
        // tariff: it resets the clock to step 0 and the segment attaches its
        // own tariff as assembly does.
        self.tariff_evaluator = tariff_evaluator;
        self.billing_summaries = billing_summaries;
        // The metrics accumulator's state restores exactly: the calculator
        // keeps its own plan and config, and the checkpoint's accumulators
        // replace its current state, so the resumed run's finish() is the
        // continuous run's. The whole metrics
        // section was validated before anything changed.
        if let (Some(calculator), Some(snapshot)) =
            (self.metrics_calculator.as_mut(), cp.metrics.as_ref())
        {
            calculator
                .apply_snapshot(snapshot)
                .map_err(|err| HaresError::InvalidState(format!("metrics restore: {err}")))?;
        }
        // The reports' row streams restore: every `Memory` report holds the
        // written run's rows, the dwelling's own rows past the checkpoint
        // step discarded with them, so the resumed run's frame is the
        // continuous run's.
        for (recorder, section) in self.recorders.iter_mut().zip(&cp.reports) {
            recorder.restore_rows(&section.rows).map_err(|err| {
                HaresError::Io(format!("report '{}' restore: {err}", section.name))
            })?;
        }
        self.health = cp.health;
        // The electrical domain's between-steps state continues the written
        // run's: the aggregate solver's last solve, its per-bus breakdown
        // (the per-bus telemetry and output columns), the switchover energy a
        // transfer step booked, and the island imbalance the step's
        // accounting derived from it (the observation's power fields, the
        // telemetry's totals and island fields, the Python env dict) are the
        // saved run's, not the rebuild's warm-up's. The per-component
        // imbalance is the one part derived from the rest rather than adopted
        // verbatim, so it is recomputed below in canonical component order.
        let bus_states: Vec<hares_envelope::BusElectricalState> = cp
            .electrical
            .buses
            .iter()
            .map(|bus| hares_envelope::BusElectricalState {
                bus_id: bus.bus_id,
                net_active_w: bus.net_active_w,
                net_reactive_var: bus.net_reactive_var,
                switchover_unserved_energy_j: bus.switchover_unserved_energy_j,
            })
            .collect();
        self.electrical_solver.restore_state(
            cp.electrical.net_active_w,
            cp.electrical.net_reactive_var,
            cp.electrical.switchover_unserved_energy_j,
            &bus_states,
        );
        // The per-component imbalance is derived from the solver's per-bus
        // state, so recompute it in canonical component order from the state
        // just restored rather than adopting the checkpoint's array order.
        // This keeps a checkpoint written under a different component ordering
        // from misattributing a component's values, and the aggregate fields
        // are the same derivation the save performed.
        super::step_pipeline::refresh_island_component_imbalance(self);
        self.warnings.restore(cp.warnings.clone());

        // Restore the checkpoint's actor-facing equipment snapshots directly:
        // the saved run's actors read these exact maps at save time, which can
        // differ from rebuilt equipment telemetry whenever an equipment's
        // committed state diverges from its latest step snapshot. Then filter
        // against the live roster and reserve capacity so any foreign keys
        // from a hand-edited checkpoint are dropped once here rather than on
        // every step.
        self.latest_env.equipment_telemetry = cp.env_equipment_telemetry;
        self.latest_env.equipment_core = cp.env_equipment_core;
        self.retain_live_equipment_snapshots();
        self.restored_from_checkpoint = true;
        self.step_failed.fill(false);
        // The restore replaces all of a run's state, the finished-run latch
        // included: without this, a finished dwelling that loads a mid-run
        // checkpoint stays finished forever, every step a typed error and
        // finish() handing back the pre-restore result.
        self.run_result = None;
        if self.terminal_error.take().is_some() {
            self.ports.zero();
        }
        self.record_replay_blocker(hares_types::ReplayBlocker::StateRestored);
        Ok(())
    }

    /// Restore building shell state from a prior-segment checkpoint.
    ///
    /// Transfers the thermal envelope, humidity and fluid solver state and
    /// the prior electrical summary, and resets the clock to the start of
    /// the segment. The RNG, equipment and actor states are not restored:
    /// the current equipment set was freshly built by
    /// `DwellingBlueprint::build()` and already initialized via
    /// `Equipment::init()`. The tariff evaluator's state is not restored
    /// either (the clock resets to step 0; the segment attaches its own
    /// tariff as assembly does). The checkpoint and recorder lifecycle
    /// constraints are validated before anything changes, so on error the
    /// dwelling is left as it was. The segment re-runs its steps from the
    /// start, so a finished or started run's recorded result, `Memory`
    /// recorders, and metrics accumulator are reset cleanly for the rerun
    /// (already-started or published file/callback recorders fail closed
    /// without mutating dwelling state): the segment's own `finish()`
    /// finalises the re-run.
    ///
    /// Refused on a run that ended part way through a step: its equipment
    /// is half-stepped and this restore keeps it (`load_checkpoint` resumes
    /// such a run).
    pub fn restore_building_state(&mut self, cp: &DwellingCheckpoint) -> Result<()> {
        // The stage-rank scratch needs no invalidation here: the equipment
        // set was freshly built by `DwellingBlueprint::build()` and is
        // untouched by this restore, the buffer is not checkpoint state,
        // and the next step's equipment phase clears it before its first
        // push (the field's doc carries the full proof).
        if let Some(ended) = &self.terminal_error {
            return Err(HaresError::Simulation(format!(
                "the run ended part way through a step and its equipment is half-stepped; \
                 restore the whole checkpoint with load_checkpoint: {ended}"
            )));
        }
        self.validate_building_state(cp)?;
        for (recorder, spec) in self.recorders.iter().zip(self.reports.iter()) {
            recorder.validate_reset_for_rerun().map_err(|err| {
                HaresError::Io(format!(
                    "restore_building_state: report '{}': {err}",
                    spec.name
                ))
            })?;
        }
        let fresh_metrics = if self.sim_config.metrics
            && (self.run_result.is_some() || self.clock.current_step() > 0)
        {
            self.build_metrics_calculator(&self.roster.union_schema, &self.roster.catalogue)?
        } else {
            None
        };
        // The segment's post-build callback can initialize equipment against
        // this snapshot before the first step. Recompute it at the segment's
        // start from the transferred zones, before mutating the dwelling, so
        // a failure still leaves the restore target unchanged.
        let env = self.environment_with_checkpoint_zones(cp, 0, false)?;
        self.apply_building_state(cp)?;
        self.latest_env = env;
        // The environment rebuild clears the resolved sub-bus entries. This
        // restore starts a new segment with its own roster, so its declared
        // buses begin by following the current main bus.
        self.sync_grid_sub_buses_with_topology();
        self.prior_electrical_summary = cp.prior_electrical_summary.clone();
        self.clock.current_step = 0;
        self.snapshot_equipment_state();
        for (recorder, spec) in self.recorders.iter_mut().zip(self.reports.iter()) {
            recorder.reset_for_rerun().map_err(|err| {
                HaresError::Io(format!(
                    "restore_building_state: report '{}': {err}",
                    spec.name
                ))
            })?;
        }
        if let Some(calculator) = fresh_metrics {
            self.metrics_calculator = Some(calculator);
        }
        self.run_result = None;
        self.record_replay_blocker(hares_types::ReplayBlocker::StateRestored);
        Ok(())
    }

    /// The environment at `step`, with its zones and scheduled-space air
    /// restored from the checkpoint. A full restore passes the preceding
    /// production step, or the environment step that preceded production
    /// for a run-start checkpoint, so equipment joining immediately
    /// afterwards sees the restored time and weather as well as the restored
    /// zones. Computed on a clone so a failure leaves the dwelling's snapshot
    /// unchanged. `use_initial_environment_zones` is true only for a full
    /// no-warm-up step-0 restore, whose published unconditioned-zone defaults
    /// predate the thermal solver's steady-state initialization.
    fn environment_with_checkpoint_zones(
        &mut self,
        cp: &DwellingCheckpoint,
        step: u64,
        use_initial_environment_zones: bool,
    ) -> Result<EnvironmentState> {
        let mut clock = self.clock.clone();
        clock.current_step = step;
        let mut env = self.latest_env.clone();

        // Dry-run the already-validated thermal restore on a clone to settle
        // the environment's zones without mutating the dwelling before the
        // restore's other failure points have passed. `apply_building_state`
        // performs the real restore after this computation succeeds.
        let mut restored_thermal = self.thermal_solver.clone();
        restored_thermal
            .restore_state(&cp.thermal)
            .map_err(|err| HaresError::Envelope(format!("restore thermal state failed: {err}")))?;
        let thermal_temperatures = restored_thermal.zone_temperatures_c();
        if use_initial_environment_zones {
            // A no-warm-up step-0 checkpoint predates the first solver step.
            // Its published unconditioned-zone defaults are not the thermal
            // solver's steady-state initialization, so recover those defaults
            // from assembly. The conditioned zone can be randomized from the
            // donor's seed, so its temperature still comes from the checkpoint.
            env.zones.clone_from(&self.initial_environment_zones);
            for (index, zone) in env.zones.iter_mut().enumerate() {
                if self.zone_is_conditioned.get(index).copied() == Some(true)
                    && let Some(&(_, temp_c)) =
                        thermal_temperatures.iter().find(|(id, _)| *id == zone.id)
                {
                    zone.temperature_c = temp_c;
                }
            }
        } else {
            for (zone_id, temp_c) in thermal_temperatures {
                if let Some(zone) = env.zones.iter_mut().find(|z| z.id == zone_id) {
                    zone.temperature_c = temp_c;
                }
            }
        }
        let checkpoint_zones: HashMap<ZoneId, f64> = cp.humidity_states.iter().copied().collect();
        for zone in &mut env.zones {
            zone.humidity_ratio = *checkpoint_zones.get(&zone.id).ok_or_else(|| {
                HaresError::Io(format!(
                    "checkpoint missing humidity state for zone {:?}",
                    zone.id
                ))
            })?;
        }

        // The checkpoint carries the fluid solver's last-known temperatures,
        // not the environment's last published domain update. Do not let an
        // already-stepped restore target leak its later fluid payload into
        // the resumed snapshot: the established fresh-target restore reads
        // the slot as absent and reports that degradation on the next step.
        env.domains.fluid.clear();
        self.environment
            .update_in_place_preserving_zones(&mut env, &clock)?;
        Ok(env)
    }

    /// The run-surface sections' validation, before anything changes: the
    /// reports' destinations and names, the row streams' fit, the metrics
    /// section's presence and fit, and the billing summaries' presence
    /// against the tariff section.
    ///
    /// Returns the decoded tariff snapshot (the evaluator rebuild reuses
    /// it) and the zone its bounds resolve in (the closed summaries'
    /// restore zone); the zone is unused when the checkpoint carries no
    /// tariff and no summaries.
    fn validate_run_sections(
        &self,
        cp: &DwellingCheckpoint,
    ) -> Result<(Option<TariffSnapshot>, Tz)> {
        // A file or callback destination report cannot resume: the written
        // run's rows stream into a partial file (or a caller's callback)
        // no checkpoint carries, so a resumed run's file would hold only
        // the post-resume rows. The refusal names the report.
        for spec in &self.reports {
            if !matches!(spec.destination, Destination::Memory) {
                return Err(HaresError::Io(format!(
                    "checkpoint restore: report '{}' writes to a file or callback \
                     destination, and a checkpoint carries no file state: restore \
                     into a dwelling whose reports are memory reports",
                    spec.name
                )));
            }
        }
        // The sections' names must match this dwelling's reports, in order.
        let checkpoint_names: Vec<&str> = cp.reports.iter().map(|s| s.name.as_str()).collect();
        let dwelling_names: Vec<&str> = self.reports.iter().map(|s| s.name.as_str()).collect();
        if checkpoint_names != dwelling_names {
            return Err(HaresError::Io(format!(
                "checkpoint restore: the reports changed between save and restore: \
                 the checkpoint carries sections for {checkpoint_names:?}, the dwelling \
                 configures {dwelling_names:?}"
            )));
        }
        // The row streams must fit this dwelling's recorders. The recorder
        // owns the complete check, including schema nullability, so this
        // pre-mutation gate cannot drift from the restore it fronts.
        for (section, recorder) in cp.reports.iter().zip(&self.recorders) {
            recorder.validate_rows(&section.rows).map_err(|err| {
                HaresError::Io(format!(
                    "checkpoint restore: report '{}': {err}",
                    section.name
                ))
            })?;
        }
        // The metrics section's presence must match the request, and its
        // plan, time resolution, rolling peak ring and end-use key sets
        // must fit this run's calculator. The calculator owns that whole
        // check, so this pre-mutation gate cannot drift from the restore
        // it fronts.
        match (&cp.metrics, &self.metrics_calculator) {
            (Some(snapshot), Some(calculator)) => {
                calculator.validate_snapshot(snapshot).map_err(|err| {
                    HaresError::InvalidState(format!("checkpoint restore: {err}"))
                })?;
            }
            (Some(_), None) => {
                return Err(HaresError::InvalidState(
                    "checkpoint restore: the checkpoint carries a metrics section but \
                     this run did not request metrics"
                        .to_string(),
                ));
            }
            (None, Some(_)) => {
                return Err(HaresError::InvalidState(
                    "checkpoint restore: this run requested metrics but the checkpoint \
                     carries no metrics section"
                        .to_string(),
                ));
            }
            (None, None) => {}
        }
        // The closed summaries' bounds resolve in the tariff's zone, so a
        // summaries section without a tariff section has no zone to
        // resolve in.
        if !cp.billing_summaries.is_empty() && cp.tariff_state.is_none() {
            return Err(HaresError::Io(
                "checkpoint restore: the checkpoint carries billing summaries without a \
                 tariff state: the summaries' bounds resolve in the tariff's zone"
                    .to_string(),
            ));
        }
        match &cp.tariff_state {
            Some(blob) => {
                let snapshot = TariffSnapshot::from_blob(blob)?;
                let tz: Tz = snapshot.timezone.parse().map_err(|_| {
                    HaresError::Tariff(format!(
                        "tariff snapshot: unknown time zone '{}'",
                        snapshot.timezone
                    ))
                })?;
                Ok((Some(snapshot), tz))
            }
            None => Ok((None, chrono_tz::Tz::UTC)),
        }
    }

    /// Checks the format version and the building physics part of `cp`
    /// (thermal snapshot, a finite non-negative humidity ratio for every
    /// zone, fluid payload) against this dwelling without changing it.
    fn validate_building_state(&self, cp: &DwellingCheckpoint) -> Result<()> {
        if cp.format_version != CHECKPOINT_VERSION {
            return Err(HaresError::Io(format!(
                "checkpoint version mismatch: file={}, expected={}",
                cp.format_version, CHECKPOINT_VERSION
            )));
        }
        self.thermal_solver
            .validate_snapshot(&cp.thermal)
            .map_err(|err| HaresError::Envelope(format!("restore thermal state failed: {err}")))?;
        for zone in &self.latest_env.zones {
            let Some(&(_, humidity)) = cp.humidity_states.iter().find(|(id, _)| *id == zone.id)
            else {
                return Err(HaresError::Io(format!(
                    "checkpoint missing humidity state for zone {:?}",
                    zone.id
                )));
            };
            if !(humidity.is_finite() && humidity >= 0.0) {
                return Err(HaresError::Io(format!(
                    "checkpoint humidity ratio {humidity} for zone {:?} is not a finite \
                     non-negative ratio",
                    zone.id
                )));
            }
        }
        FluidSolver::validate_payload(&cp.fluid_states)
            .map_err(|err| HaresError::Envelope(format!("restore fluid state failed: {err}")))
    }

    /// Validates the checkpoint's electrical section against this dwelling's
    /// topology and aggregate identities before anything mutates: the bus
    /// ids must be exactly the topology's buses (main first, then ascending
    /// non-main), every value finite, every `component_idx` in bounds of the
    /// saved component array, and the per-bus and per-component sums must
    /// reproduce the section's aggregate fields. Restore derives the current
    /// canonical breakdown from the per-bus state. A mismatch (a corrupted or
    /// foreign checkpoint) is a typed error leaving the dwelling unchanged.
    fn validate_electrical_checkpoint(&self, cp: &DwellingCheckpoint) -> Result<()> {
        let electrical = &cp.electrical;
        let topology = &self.roster.bus_topology;
        let expected_buses = topology.buses();
        let component_count = topology.components().len();

        if electrical.buses.len() != expected_buses.len() {
            return Err(HaresError::Io(format!(
                "checkpoint electrical bus count mismatch: checkpoint has {} buses, \
                 dwelling topology has {} buses",
                electrical.buses.len(),
                expected_buses.len()
            )));
        }
        if electrical.island_components.len() != component_count {
            return Err(HaresError::Io(format!(
                "checkpoint island component count mismatch: checkpoint has {}, \
                 dwelling topology has {component_count}",
                electrical.island_components.len()
            )));
        }

        let check_finite = |section: &str, value: f64| -> Result<()> {
            if !value.is_finite() {
                return Err(HaresError::Io(format!(
                    "checkpoint {section} has non-finite value {value}"
                )));
            }
            Ok(())
        };
        let check_fraction = |section: &str, value: f64| -> Result<()> {
            check_finite(section, value)?;
            if !(0.0..=1.0).contains(&value) {
                return Err(HaresError::Io(format!(
                    "checkpoint {section} has energization fraction {value} outside [0, 1]"
                )));
            }
            Ok(())
        };
        check_finite("electrical.net_active_w", electrical.net_active_w)?;
        check_finite("electrical.net_reactive_var", electrical.net_reactive_var)?;
        check_finite("electrical.island_unserved_w", electrical.island_unserved_w)?;
        check_finite("electrical.island_excess_w", electrical.island_excess_w)?;
        check_finite(
            "electrical.switchover_unserved_energy_j",
            electrical.switchover_unserved_energy_j,
        )?;

        for (i, (entry, &expected)) in electrical.buses.iter().zip(expected_buses).enumerate() {
            if entry.bus_id != expected {
                return Err(HaresError::Io(format!(
                    "checkpoint electrical bus {i} mismatch: checkpoint bus_id={}, dwelling \
                     topology bus_id={expected}",
                    entry.bus_id
                )));
            }
            if let Some(idx) = entry.component_idx
                && idx >= component_count
            {
                return Err(HaresError::Io(format!(
                    "checkpoint electrical bus {} component_idx {idx} is out of bounds for the \
                     {component_count} topology components",
                    entry.bus_id
                )));
            }
            check_finite(
                &format!("electrical.buses[{i}].net_active_w"),
                entry.net_active_w,
            )?;
            check_finite(
                &format!("electrical.buses[{i}].net_reactive_var"),
                entry.net_reactive_var,
            )?;
            check_finite(
                &format!("electrical.buses[{i}].switchover_unserved_energy_j"),
                entry.switchover_unserved_energy_j,
            )?;
        }
        for (i, component) in electrical.island_components.iter().enumerate() {
            check_finite(
                &format!("electrical.island_components[{i}].island_unserved_w"),
                component.island_unserved_w,
            )?;
            check_finite(
                &format!("electrical.island_components[{i}].island_excess_w"),
                component.island_excess_w,
            )?;
        }

        // The environment grid view must describe this topology: resolved
        // values finite, energization fractions in [0, 1], and the sub-bus
        // list exactly the declared non-main buses in ascending order. A
        // mismatch is a corrupted or foreign checkpoint, not a shape the
        // restore could reconcile.
        let grid = &electrical.grid;
        check_fraction(
            "electrical.grid.main_energized_fraction",
            grid.main_energized_fraction,
        )?;
        if let Some(voltage) = grid.island_bus_voltage_pu {
            check_finite("electrical.grid.island_bus_voltage_pu", voltage)?;
        }
        let expected_sub_buses: Vec<_> = expected_buses
            .iter()
            .copied()
            .filter(|bus| !bus.is_main())
            .collect();
        let checkpoint_sub_buses: Vec<_> = grid.sub_buses.iter().map(|sub| sub.bus_id).collect();
        if checkpoint_sub_buses != expected_sub_buses {
            return Err(HaresError::Io(format!(
                "checkpoint electrical grid sub-bus mismatch: checkpoint has \
                 {checkpoint_sub_buses:?}, dwelling topology has {expected_sub_buses:?}"
            )));
        }
        for (i, sub) in grid.sub_buses.iter().enumerate() {
            check_fraction(
                &format!("electrical.grid.sub_buses[{i}].energized_fraction"),
                sub.energized_fraction,
            )?;
            if let Some(voltage) = sub.island_bus_voltage_pu {
                check_finite(
                    &format!("electrical.grid.sub_buses[{i}].island_bus_voltage_pu"),
                    voltage,
                )?;
            }
        }

        // Aggregate sum identities: the per-bus and per-component breakdowns
        // must reproduce the section's aggregates. Floating-point association
        // differs between the per-bus sum and the solver's accumulation, so
        // the check is tolerant at the same scale the step's own electrical
        // consistency check uses.
        let close = |section: &str, sum: f64, aggregate: f64| -> Result<()> {
            let tolerance = 0.001_f64.max(1e-6 * aggregate.abs());
            if (sum - aggregate).abs() > tolerance {
                return Err(HaresError::Io(format!(
                    "checkpoint {section} aggregate mismatch: breakdown sums to {sum}, \
                     aggregate field is {aggregate}"
                )));
            }
            Ok(())
        };
        close(
            "electrical.net_active_w",
            electrical.buses.iter().map(|b| b.net_active_w).sum(),
            electrical.net_active_w,
        )?;
        close(
            "electrical.net_reactive_var",
            electrical.buses.iter().map(|b| b.net_reactive_var).sum(),
            electrical.net_reactive_var,
        )?;
        close(
            "electrical.switchover_unserved_energy_j",
            electrical
                .buses
                .iter()
                .map(|b| b.switchover_unserved_energy_j)
                .sum(),
            electrical.switchover_unserved_energy_j,
        )?;
        close(
            "electrical.island_unserved_w",
            electrical
                .island_components
                .iter()
                .map(|c| c.island_unserved_w)
                .sum(),
            electrical.island_unserved_w,
        )?;
        close(
            "electrical.island_excess_w",
            electrical
                .island_components
                .iter()
                .map(|c| c.island_excess_w)
                .sum(),
            electrical.island_excess_w,
        )?;
        Ok(())
    }

    /// Applies the building physics part of a checkpoint that
    /// [`Self::validate_building_state`] accepted. The caller's
    /// `environment_with_checkpoint_zones` has already settled the published
    /// zone temperatures; this restores the solvers and their humidity state.
    fn apply_building_state(&mut self, cp: &DwellingCheckpoint) -> Result<()> {
        self.thermal_solver
            .restore_state(&cp.thermal)
            .map_err(|err| HaresError::Envelope(format!("restore thermal state failed: {err}")))?;
        let checkpoint_zones: HashMap<ZoneId, f64> = cp.humidity_states.iter().copied().collect();
        for zone in &mut self.latest_env.zones {
            let humidity = *checkpoint_zones.get(&zone.id).ok_or_else(|| {
                HaresError::Io(format!(
                    "checkpoint missing humidity state for zone {:?}",
                    zone.id
                ))
            })?;
            self.humidity_solver
                .humidity_ratios
                .insert(zone.id, humidity);
            zone.humidity_ratio = humidity;
        }
        self.fluid_solver
            .restore_from_payload(&cp.fluid_states)
            .map_err(|err| HaresError::Envelope(format!("restore fluid state failed: {err}")))
    }

    /// The checkpoint's equipment blobs in this dwelling's equipment order.
    ///
    /// Equipment state restores are identity-keyed, not positional: each
    /// saved blob carries the equipment's name and id, and both must match
    /// the live equipment. A spec reorder between save and restore (or any
    /// other identity drift) fails here, naming both sides, instead of
    /// loading one equipment's state into another.
    fn matched_equipment_states<'cp>(
        &self,
        cp: &'cp DwellingCheckpoint,
    ) -> Result<Vec<&'cp EquipmentStateCheckpoint>> {
        if cp.equipment_states.len() != self.equipment.len() {
            return Err(HaresError::Io(format!(
                "checkpoint equipment count mismatch: checkpoint has {} equipment states, dwelling has {} equipment",
                cp.equipment_states.len(),
                self.equipment.len()
            )));
        }
        let by_name: HashMap<&str, &EquipmentStateCheckpoint> = cp
            .equipment_states
            .iter()
            .map(|state| (state.name.as_str(), state))
            .collect();
        self.equipment
            .iter()
            .map(|eq| {
                let desc = eq.descriptor();
                let Some(&state) = by_name.get(desc.name.as_str()) else {
                    return Err(HaresError::Io(format!(
                        "checkpoint missing equipment state for '{}': the dwelling \
                         and the checkpoint were built from different equipment sets",
                        desc.name
                    )));
                };
                if state.equipment_id != desc.id.0 {
                    return Err(HaresError::Io(format!(
                        "checkpoint equipment id mismatch for '{}': checkpoint id={}, \
                         dwelling id={}: the equipment set or its order changed between \
                         save and restore, and loading state positionally would hand one \
                         equipment another's state",
                        desc.name, state.equipment_id, desc.id.0
                    )));
                }
                Ok(state)
            })
            .collect()
    }

    /// The checkpoint's actor blobs in this dwelling's actor order.
    ///
    /// The saved schema version must equal the live actor's
    /// `checkpoint_version()`, so a blob written against a different
    /// snapshot schema is rejected with a version mismatch naming the actor
    /// rather than as a decode failure. An empty blob is the "no mutable
    /// state" convention, valid only for an actor whose own `save_state` is
    /// empty: for a stateful actor it can only be truncation or corruption,
    /// and loading it would silently discard the decision state.
    ///
    /// The actor-count check is symmetric and up front: the checkpoint must
    /// carry exactly one state per live actor before any blob is matched, so
    /// a roster change in either direction (a `Manual` EV's checkpoint into
    /// an `Auto` dwelling, or an `Auto` EV's checkpoint into a `Manual`
    /// dwelling) fails closed instead of matching a subset and silently
    /// dropping the unmatched state.
    fn matched_actor_blobs<'cp>(&self, cp: &'cp DwellingCheckpoint) -> Result<Vec<&'cp [u8]>> {
        if cp.actor_states.len() != self.actors.len() {
            return Err(HaresError::Io(format!(
                "checkpoint actor count mismatch: checkpoint has {} actor states, dwelling has {} actors",
                cp.actor_states.len(),
                self.actors.len()
            )));
        }
        let by_name: HashMap<&str, &ActorStateCheckpoint> = cp
            .actor_states
            .iter()
            .map(|state| (state.name.as_str(), state))
            .collect();
        let mut blobs = Vec::with_capacity(self.actors.len());
        for actor in &self.actors {
            let Some(state) = by_name.get(actor.name()) else {
                return Err(HaresError::Io(format!(
                    "checkpoint missing actor state for '{}': the dwelling and the \
                     checkpoint were built from different actor rosters",
                    actor.name()
                )));
            };
            let expected = actor.checkpoint_version();
            if state.schema_version != expected {
                return Err(HaresError::Io(format!(
                    "checkpoint actor schema version mismatch: actor='{}', blob={}, expected={}",
                    actor.name(),
                    state.schema_version,
                    expected
                )));
            }
            if state.blob.is_empty() {
                let saves_empty = actor
                    .save_state()
                    .map(|blob| blob.is_empty())
                    .map_err(|e| {
                        HaresError::Io(format!(
                            "checkpoint cannot verify empty state blob for actor '{}': {e}",
                            actor.name()
                        ))
                    })?;
                if !saves_empty {
                    return Err(HaresError::Io(format!(
                        "checkpoint actor state blob for '{}' is empty but the actor has persistent state: truncated or corrupted checkpoint",
                        actor.name()
                    )));
                }
            }
            blobs.push(state.blob.as_slice());
        }
        Ok(blobs)
    }

    /// Every restored built-in driver's stream must lie behind the restored
    /// cursor, or the next driver built would share it. Reads the drivers'
    /// streams as their loaded state holds them.
    fn check_ev_driver_cursor(&self, cursor: u64) -> Result<()> {
        let driver_streams =
            RNG_STREAM_EV_DRIVER_BASE..RNG_STREAM_EV_DRIVER_BASE + EV_DRIVER_STREAM_COUNT;
        let Some(driver) = self.actors.iter().find(|actor| {
            self.auto_registered_actor_names.contains(actor.name())
                && actor.rng_pair().is_some_and(|(_, stream)| {
                    driver_streams.contains(&stream) && stream - RNG_STREAM_EV_DRIVER_BASE >= cursor
                })
        }) else {
            return Ok(());
        };
        Err(HaresError::Io(format!(
            "checkpoint EV driver stream cursor {cursor} is not past the restored stream of \
             '{}': the next driver built would share that stream",
            driver.name()
        )))
    }

    /// Loads the equipment and actor blobs, then runs `check_loaded` on the
    /// loaded dwelling; if any load or the check fails, reloads every
    /// equipment and actor with the state it held before and returns the
    /// failure.
    fn load_component_states(
        &mut self,
        equipment_blobs: &[&[u8]],
        actor_blobs: &[&[u8]],
        check_loaded: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        let saved_equipment = self
            .equipment
            .iter()
            .map(|eq| eq.save_state())
            .collect::<Result<Vec<_>>>()?;
        let saved_actors = self
            .actors
            .iter()
            .map(|actor| actor.save_state())
            .collect::<Result<Vec<_>>>()?;
        let Err(err) = self
            .load_component_blobs(equipment_blobs, actor_blobs)
            .and_then(|()| check_loaded(self))
        else {
            return Ok(());
        };
        let saved_equipment: Vec<&[u8]> = saved_equipment.iter().map(Vec::as_slice).collect();
        let saved_actors: Vec<&[u8]> = saved_actors.iter().map(Vec::as_slice).collect();
        let rollback_errors = self.rollback_component_blobs(&saved_equipment, &saved_actors);
        if !rollback_errors.is_empty() {
            return Err(HaresError::InvalidState(format!(
                "checkpoint load failed ({err}), and reloading the previous equipment \
                 and actor state also failed ({})",
                rollback_errors.join("; ")
            )));
        }
        Err(err)
    }

    /// Rolls back every component even when an earlier rollback fails. The
    /// incoming load stops at its first rejection, but a rollback that stops
    /// there would strand every later component at its partially restored
    /// state. Each failure retains its component name for the combined error.
    fn rollback_component_blobs(&mut self, equipment: &[&[u8]], actors: &[&[u8]]) -> Vec<String> {
        let mut errors = Vec::new();
        for (eq, blob) in self.equipment.iter_mut().zip(equipment) {
            if let Err(err) = eq.load_state(blob) {
                errors.push(format!("equipment '{}': {err}", eq.descriptor().name));
            }
        }
        for (actor, blob) in self.actors.iter_mut().zip(actors) {
            if let Err(err) = actor.load_state(blob) {
                errors.push(format!("actor '{}': {err}", actor.name()));
            }
        }
        errors
    }

    fn load_component_blobs(&mut self, equipment: &[&[u8]], actors: &[&[u8]]) -> Result<()> {
        for (eq, blob) in self.equipment.iter_mut().zip(equipment) {
            eq.load_state(blob)?;
        }
        for (actor, blob) in self.actors.iter_mut().zip(actors) {
            actor.load_state(blob)?;
        }
        Ok(())
    }
}
