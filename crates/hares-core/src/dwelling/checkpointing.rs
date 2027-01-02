//! Checkpoint save, and validated restore that leaves the dwelling unchanged
//! when any part of the checkpoint is rejected.

use std::collections::{HashMap, HashSet, VecDeque};

use chrono_tz::Tz;
use hares_control::{DispatchRequest, PRIORITY_TIER_COUNT};
use hares_envelope::{ElectricalSolver, FluidSolver, ThermalSolver};
use hares_equipment::{ComponentRollback, EquipmentRollback};
use hares_input::{Destination, WeatherTick};
use hares_output::{MetricsCalculator, StreamingRecorder};
use hares_types::{
    BusId, CoreOutput, ElectricalService, ElectricalSummary, EnvironmentState, EquipmentId,
    GridState, HaresError, OperatingMode, PortSlots, PriceSignal, ReplayBlocker, Telemetry, ZoneId,
};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use super::Dwelling;
use crate::checkpoint::{
    ActorStateCheckpoint, CHECKPOINT_VERSION, DwellingCheckpoint, EquipmentStateCheckpoint,
    FleetDwellingRuntimeState, ReportSection,
};
use crate::health::{RunHealth, WarmupOutcome};
use crate::rng::{EV_DRIVER_STREAM_COUNT, RNG_STREAM_EV_DRIVER_BASE};
use crate::telemetry::ObservationWarnOnce;
use hares_tariff::{BillingPeriodSummary, TariffEvaluator, TariffSnapshot};

use super::warnings::WarningLogSnapshot;

/// The runtime sidecar's values staged for an infallible install: the
/// collections a [`FleetDwellingRuntimeState`] decodes into are rebuilt in
/// Phase 1, so Phase 2 only moves and swaps them.
struct PreparedRuntimeState {
    grid_voltage_override_pu: Option<f64>,
    grid_frequency_override_hz: Option<f64>,
    grid_override: Option<GridState>,
    price_signal: PriceSignal,
    price_signal_applied: bool,
    pending_by_tier: [VecDeque<DispatchRequest>; PRIORITY_TIER_COUNT],
    prev_zone_temps: HashMap<ZoneId, f64>,
    prior_zone_temps: HashMap<ZoneId, f64>,
    prev_price_signal: PriceSignal,
    prev_equipment_modes: HashMap<EquipmentId, Option<OperatingMode>>,
    warned_discarded_state: bool,
    island_unserved_warned: bool,
    warned_empty_backed_buses: Vec<BusId>,
    observation_warn_once: ObservationWarnOnce,
    replay_blockers: Vec<ReplayBlocker>,
}

/// The pre-extended live port buffers staged in Phase 1 for a restore whose
/// loaded equipment declares new thermal, humidity, or fluid ports. Phase 2
/// installs them by move so the restore commit stays allocation-free.
struct PreparedPortExtension {
    ports: PortSlots,
    rollback_ports: PortSlots,
    #[cfg(feature = "observe")]
    port_snapshot_buf: PortSlots,
}

/// The weather source a restored environment evaluates at the staged step.
enum StagedEnvironmentWeather {
    /// The assembly-time baseline: external weather evaluates its
    /// assembly-only initial tick or documented baseline, and a file-backed
    /// source reads step 0.
    Initial,
    /// The declared source weather for the staged step (the weather file).
    Declared,
    /// A validated historical tick recorded for the staged step.
    Tick(WeatherTick),
}

/// A dwelling restore prepared but not yet committed: every fallible step
/// has run against staged copies, so only infallible moves, swaps and
/// assignments remain in [`Dwelling::commit_prepared_restore`].
///
/// The one live mutation Phase 1 makes is loading the checkpoint's
/// equipment and actor blobs (their opaque state can only be checked by
/// decoding it), which the prepared restore carries the pre-call backups
/// for: [`Dwelling::rollback_prepared_restore`] reloads them and the saved
/// RNG, leaving the dwelling exactly as it was. Every other staged value
/// (the environment, the thermal and fluid solvers, the restored electrical
/// solver and service, the island imbalance, the metrics calculator and
/// recorders, the tariff and billing state, the roster-filtered telemetry snapshots,
/// and the runtime sidecar) is built off to the side, so an error in any of
/// them leaves the live dwelling untouched.
#[must_use = "a prepared restore must be committed or rolled back"]
pub struct PreparedDwellingRestore {
    env: EnvironmentState,
    thermal_solver: ThermalSolver,
    fluid_solver: FluidSolver,
    humidity_ratios: HashMap<ZoneId, f64>,
    clock_step: u64,
    last_external_weather: Option<WeatherTick>,
    weather_tick_override: bool,
    rng: ChaCha8Rng,
    prior_electrical_summary: ElectricalSummary,
    next_ev_driver_stream: u64,
    tariff_evaluator: Option<TariffEvaluator>,
    billing_summaries: Vec<BillingPeriodSummary>,
    metrics_calculator: Option<MetricsCalculator>,
    recorders: Vec<StreamingRecorder>,
    consecutive_step_failures: Vec<u32>,
    electrical_solver: ElectricalSolver,
    electrical_service: ElectricalService,
    island_unserved_w: f64,
    island_excess_w: f64,
    island_component_imbalance: Vec<(f64, f64)>,
    health: RunHealth,
    warnings: WarningLogSnapshot,
    occupancy_multiplier: f64,
    env_equipment_telemetry: HashMap<String, Telemetry>,
    env_equipment_core: HashMap<EquipmentId, CoreOutput>,
    runtime: PreparedRuntimeState,
    saved_equipment: Vec<EquipmentRollback>,
    saved_actors: Vec<Vec<u8>>,
    saved_rng: ChaCha8Rng,
    /// Changed live DER or HVAC controller metadata captured from the
    /// loaded equipment after Phase 1 succeeded, applied to
    /// `resolved.equipment` by the Phase-2 commit with no allocation or
    /// equipment call. Empty when the restore leaves every equipment's live
    /// metadata unchanged.
    resolved_equipment_live: Vec<(usize, crate::resolved::ResolvedEquipmentLive)>,
    /// The pre-extended live port buffers when the loaded equipment declares
    /// port slots the pre-restore layout lacked; `None` when the layout is
    /// already complete.
    port_extension: Option<PreparedPortExtension>,
    /// Rebuilt per-equipment step scopes and validation metadata when the
    /// restore changes the scope inputs or port layout; `None` when the live
    /// caches already match the restored equipment and layout and stay in
    /// place. A staged replacement is installed in Phase 2 by move so the
    /// commit allocates nothing.
    equipment_step_caches: Option<Vec<super::step_scope::EquipmentStepCache>>,
}

type Result<T> = std::result::Result<T, HaresError>;

impl Dwelling {
    /// Refuses checkpoint save/load/prepare/restore for an experimental
    /// ScriptF dwelling: ScriptF is a residual-attribution construction with
    /// no persisted profile identity, so it must never serialize or restore a
    /// checkpoint. Checked before every checkpoint validation, serialization,
    /// or mutation path. It does not guard
    /// [`Self::save_runtime_state_checked`], which only calls
    /// [`Self::ensure_checkpointable`], so an experimental ScriptF dwelling can
    /// still serialize its runtime sidecar while every checkpoint consumer
    /// refuses it.
    fn ensure_checkpointable_physics(&self) -> Result<()> {
        if self.resolved.physics.profile
            == crate::resolved::ResolvedPhysicsProfile::ExperimentalScriptF
        {
            return Err(HaresError::InvalidState(format!(
                "bldg_id {} uses experimental ScriptF interior longwave, which is not \
                 checkpointable: ScriptF is experiment-only and has no persisted physics \
                 profile; rebuild without the experimental ScriptF method to save or restore \
                 a checkpoint",
                self.bldg_id
            )));
        }
        Ok(())
    }

    /// Refuses a checkpoint export once a failure has latched the run's
    /// terminal error, naming the latched cause.
    fn ensure_checkpointable(&self) -> Result<()> {
        if let Some(ended) = &self.terminal_error {
            return Err(HaresError::Simulation(format!(
                "the run ended part way through a step, so its state is not a \
                 resumable checkpoint: {ended}"
            )));
        }
        Ok(())
    }

    /// Snapshot current simulation state to an in-memory checkpoint struct.
    pub fn save_checkpoint(&self) -> Result<DwellingCheckpoint> {
        self.ensure_checkpointable_physics()?;
        self.ensure_checkpointable()?;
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
            physics_profile: self.sim_config.physics_profile,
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
                service: self.electrical_service.into(),
            },
            warnings: self.warnings.snapshot(),
            occupancy_multiplier: self.occupancy_multiplier,
            last_external_weather: self.last_external_weather,
            weather_tick_override: self.weather_tick_override,
        };
        checkpoint.validate_for_json()?;
        Ok(checkpoint)
    }

    /// Restore simulation state from a checkpoint.
    ///
    /// Every part of the checkpoint is validated against this dwelling
    /// before anything changes, and the restore runs as a two-phase
    /// prepare/commit (see [`Self::prepare_checkpoint_restore`]) so every
    /// fallible step finishes before dwelling-level state commits; component
    /// blobs load during Phase 1 under their pre-call backups for rollback.
    ///
    /// The restore replaces all of a run's state, so it also resumes a run
    /// that ended part way through a step (the failure budget): the
    /// half-stepped port contributions are dropped and stepping is allowed
    /// again once the restore has succeeded. The finished-run latch is
    /// part of that state: a restored dwelling's later `finish()`
    /// finalises the restored run and returns its own result, never a
    /// result recorded before the restore.
    ///
    /// This single-dwelling path keeps the restoring run's own runtime
    /// sidecar inputs (its grid overrides, stored price signal, queued
    /// controls and interest shift registers), so it restores exactly the
    /// checkpointed physics and clock without adopting another home's
    /// external inputs. Its between-steps public views keep the established
    /// single-dwelling shape: the grid recomposed from the live overrides
    /// and reconciled with the checkpointed outage, and the price and
    /// electrical views cleared.
    pub fn load_checkpoint(&mut self, cp: DwellingCheckpoint) -> Result<()> {
        self.ensure_checkpointable_physics()?;
        // The stage-rank scratch needs no invalidation here: the restore
        // validates the checkpoint's equipment against this dwelling's
        // live roster (`matched_equipment_states`) and never rebuilds the
        // roster, the buffer is not checkpoint state, and the next step's
        // equipment phase clears the buffer before its first push (the
        // field's doc carries the full proof). A restored step therefore
        // cannot read a rank from the pre-restore run.
        let mut runtime = self.save_runtime_state();
        // Single-dwelling semantics: the between-steps view is recomputed
        // through the restoring dwelling's live grid overrides and reconciled
        // with the checkpointed outage, and the price and electrical views
        // stay cleared, rather than adopting a foreign snapshot's published
        // views.
        runtime.published_grid = self.legacy_boundary_grid(&cp);
        runtime.published_price_signal = PriceSignal::default();
        runtime.published_electrical = ElectricalSummary::default();
        let prepared = self.prepare_checkpoint_restore(&cp, &runtime, None)?;
        self.commit_prepared_restore(prepared);
        Ok(())
    }

    /// The single-dwelling restore's between-steps grid view: the live grid
    /// overrides composed onto the declared service, reconciled with the
    /// checkpointed step's resolved outage state.
    ///
    /// `voltage_pu` is a run input, not checkpoint state, but the
    /// between-steps outage view must agree with the checkpointed step:
    /// `grid_outage()` and the next step's `prior_step_outage` capture both
    /// read it. Restoring a mid-outage checkpoint after a caller's
    /// `set_grid_voltage(0.0)` keeps it at 0.0 (the override is the composed
    /// voltage); restoring a utility-up checkpoint onto a dwelling that
    /// already applied an outage override clears the stale outage so the next
    /// step re-enters it cleanly. The declared service voltage is the
    /// non-outage fallback, never a non-default donor override.
    fn legacy_boundary_grid(&self, cp: &DwellingCheckpoint) -> GridState {
        let mut grid = self.override_composed_grid();
        grid.island_bus_voltage_pu = cp.electrical.grid.island_bus_voltage_pu;
        grid.main_energized_fraction = cp.electrical.grid.main_energized_fraction;
        grid.sub_buses = cp.electrical.grid.sub_buses.clone();
        if cp.electrical.grid.was_utility_outage() {
            grid.voltage_pu = 0.0;
        } else if grid.voltage_pu == 0.0 {
            let service_voltage_pu = self.sim_config.grid.voltage_pu;
            grid.voltage_pu = if service_voltage_pu == 0.0 {
                1.0
            } else {
                service_voltage_pu
            };
        }
        grid
    }

    /// Captures this dwelling's snapshot-time runtime sidecar state: the
    /// fields a counterfactual twin must carry that the checkpoint schema
    /// deliberately does not (see [`FleetDwellingRuntimeState`]).
    ///
    /// The maps are sorted so two captures of identical state serialize
    /// byte-identically.
    #[must_use]
    pub fn save_runtime_state(&self) -> FleetDwellingRuntimeState {
        let mut prev_zone_temps: Vec<(ZoneId, f64)> =
            self.prev_zone_temps.iter().map(|(z, t)| (*z, *t)).collect();
        prev_zone_temps.sort_by_key(|&(zone, _)| zone);
        let mut prior_zone_temps: Vec<(ZoneId, f64)> = self
            .prior_zone_temps
            .iter()
            .map(|(z, t)| (*z, *t))
            .collect();
        prior_zone_temps.sort_by_key(|&(zone, _)| zone);
        let mut prev_equipment_modes: Vec<(EquipmentId, Option<hares_types::OperatingMode>)> = self
            .prev_equipment_modes
            .iter()
            .map(|(id, m)| (*id, *m))
            .collect();
        prev_equipment_modes.sort_by_key(|&(id, _)| id);
        FleetDwellingRuntimeState {
            grid_voltage_override_pu: self.grid_voltage_override_pu,
            grid_frequency_override_hz: self.grid_frequency_override_hz,
            price_signal: self.price_signal.clone(),
            price_signal_applied: self.price_signal_applied,
            published_grid: self.latest_env.grid.clone(),
            published_price_signal: self.latest_env.price_signal.clone(),
            published_electrical: self.latest_env.electrical.clone(),
            pending_dispatch: self.control_dispatcher.pending_requests(),
            prev_zone_temps,
            prior_zone_temps,
            prev_price_signal: self.prev_price_signal.clone(),
            prev_equipment_modes,
            warned_discarded_state: self.warned_discarded_state,
            island_unserved_warned: self.island_unserved_warned,
            warned_empty_backed_buses: self.warned_empty_backed_buses.clone(),
            observation_warn_once: self.observation_warn_once.clone(),
            replay_blockers: self.replay_blockers.clone(),
        }
    }

    /// Checked runtime sidecar capture for process-level checkpoint pairing:
    /// refuses a dwelling with a latched terminal error with the same error
    /// [`Self::save_checkpoint`] reports, while [`Self::save_runtime_state`]
    /// stays infallible for its internal callers.
    pub fn save_runtime_state_checked(&self) -> Result<FleetDwellingRuntimeState> {
        self.ensure_checkpointable()?;
        Ok(self.save_runtime_state())
    }

    /// Phase 1 of an atomic restore: validates the checkpoint and the
    /// runtime sidecar, stages every restored value, and loads the
    /// checkpoint's equipment and actor blobs into the live dwelling (the
    /// one live mutation, backed by the pre-call blobs the prepared restore
    /// carries).
    ///
    /// The staged values are the restored environment (computed on a clone
    /// of the live environment manager, so the manager itself is untouched),
    /// the thermal and fluid solvers, the restored electrical solver and its
    /// derived island imbalance, the humidity ratios, the metrics calculator
    /// and the recorders, the tariff and billing state, the roster-filtered
    /// equipment snapshots, the rebuilt runtime sidecar, and the run
    /// bookkeeping. The thermal solver is restored exactly once with the
    /// staged checkpoint environment; the environment's zone temperatures are
    /// read from the checkpointed state vector through the solver wiring. The
    /// between-steps public views (the grid, price and electrical summary)
    /// are the sidecar's published ones.
    ///
    /// `seed` re-derives every random stream from the given master seed
    /// after the checkpoint's component state loads: `Some(s)` makes the
    /// restored run deterministic from `s` (a fresh episode), `None`
    /// continues the checkpointed streams. A reseed that fails is rolled
    /// back immediately, so an error leaves the dwelling as it was.
    ///
    /// # Errors
    ///
    /// Any validation, decode, stage, component-load or reseed failure.
    /// The dwelling is unchanged unless the error is
    /// [`HaresError::DwellingCorrupted`], which reports that its own
    /// component-state rollback also failed and latches the dwelling into a
    /// fail-closed terminal state so later stepping, checkpointing and
    /// restores refuse it.
    pub fn prepare_checkpoint_restore(
        &mut self,
        cp: &DwellingCheckpoint,
        runtime: &FleetDwellingRuntimeState,
        seed: Option<u64>,
    ) -> Result<PreparedDwellingRestore> {
        self.ensure_checkpointable_physics()?;
        if let Some(err @ HaresError::DwellingCorrupted(_)) = &self.terminal_error {
            return Err(err.clone());
        }
        self.validate_checkpoint_version_and_profile(cp)?;
        runtime.validate()?;
        cp.validate_for_json()?;
        self.validate_building_state(cp)?;
        self.validate_last_external_weather(cp)?;
        self.validate_electrical_checkpoint(cp)?;
        // The checkpoint's electrical service is decoded and validated before
        // any live state changes, so a malformed service leaves the dwelling,
        // its resolved model and every installed equipment untouched.
        let electrical_service = cp.electrical.service.to_service()?;
        self.validate_published_grid_matches_checkpoint(cp, &runtime.published_grid)?;
        // The run-surface sections validate against this dwelling before
        // anything changes: a report the dwelling cannot resume, a
        // section without its live counterpart (or the reverse), a metrics
        // plan that resolves differently, or a summary in a foreign zone
        // is a typed error leaving the dwelling as it was. The tariff
        // snapshot decodes here too; the evaluator rebuild below reuses it.
        let (tariff_snapshot, evaluator_tz) = self.validate_run_sections(cp)?;
        let equipment_states = self.matched_equipment_states(cp)?;
        let equipment_blobs: Vec<&[u8]> = equipment_states
            .iter()
            .map(|state| state.blob.as_slice())
            .collect();
        let actor_blobs = self.matched_actor_blobs(cp)?;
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
        let restore_step = self.checkpoint_restored_step(cp)?;
        let use_initial_environment_zones =
            cp.timestep_index == 0 && matches!(cp.health.warmup, WarmupOutcome::Disabled);
        let staged_weather = if use_initial_environment_zones {
            StagedEnvironmentWeather::Initial
        } else if let Some(tick) = cp.last_external_weather {
            StagedEnvironmentWeather::Tick(tick)
        } else {
            StagedEnvironmentWeather::Declared
        };
        // The occupancy multiplier's validation ran in `validate_for_json`;
        // canonicalize signed zero so a hand-built checkpoint cannot seed
        // `-0.0` into the restored dwelling.
        let occupancy_multiplier = hares_types::canonicalize_signed_zero(cp.occupancy_multiplier);
        let thermal_temperatures = self.checkpoint_thermal_temperatures(cp);
        let mut env = self.staged_environment(
            cp,
            &thermal_temperatures,
            restore_step,
            use_initial_environment_zones,
            staged_weather,
        )?;
        // The restored thermal solver is built once with the staged
        // checkpoint environment so an immediate ideal-capacity solve uses
        // the checkpoint's site pressure and solved window-zone humidity.
        let thermal_solver = self.restored_thermal_solver(cp, &env)?;
        // The between-steps public views are the source's published grid,
        // price and electrical summary, not the override-composed grid and
        // cleared price and summary the environment update stamps: the
        // overrides and stored price govern the next step, and a caller
        // reading the environment before that step must see exactly what the
        // source published at the snapshot boundary. The single-dwelling
        // `load_checkpoint` path stages its own reconciled view here instead.
        env.grid = runtime.published_grid.clone();
        env.price_signal = runtime.published_price_signal.clone();
        env.electrical = runtime.published_electrical.clone();
        // The fluid solver restores on a clone: `restore_from_payload` is
        // fallible, and it validates the payload again rather than trusting
        // the building-state check, so the staged clone is known good.
        let mut fluid_solver = self.fluid_solver.clone();
        fluid_solver
            .restore_from_payload(&cp.fluid_states)
            .map_err(|err| HaresError::Envelope(format!("restore fluid state failed: {err}")))?;
        // The metrics calculator and the recorders stage validated
        // replacements, so a refused section leaves the live instances
        // untouched. `validate_run_sections` pins the calculator's presence
        // to the section's, so the lookup on the `Some` arm cannot miss.
        let metrics_calculator = match cp.metrics.as_ref() {
            Some(snapshot) => Some(
                self.metrics_calculator
                    .as_ref()
                    .expect(
                        "validate_run_sections pins the metrics calculator to the section's \
                         presence",
                    )
                    .restored(snapshot)
                    .map_err(|err| HaresError::InvalidState(format!("metrics restore: {err}")))?,
            ),
            None => None,
        };
        let recorders = self
            .recorders
            .iter()
            .zip(&cp.reports)
            .map(|(recorder, section)| {
                recorder.restored(&section.rows).map_err(|err| {
                    HaresError::Io(format!("report '{}' restore: {err}", section.name))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // The staged environment has already resolved and validated the
        // checkpoint's humidity against the live zones. Insert the restored
        // ratios into a clone of the live map (rather than the raw checkpoint
        // entries) so foreign zone ids cannot leak into the restore and any
        // live zone the checkpoint omitted keeps its value.
        let mut humidity_ratios = self.humidity_solver.humidity_ratios.clone();
        for zone in &env.zones {
            humidity_ratios.insert(zone.id, zone.humidity_ratio);
        }
        let consecutive_step_failures = equipment_states
            .iter()
            .map(|state| state.consecutive_step_failures)
            .collect();
        // The electrical solver restores on a clone: `restore_state` is
        // infallible, and Phase 2 installs the clone with a move. The
        // per-component island imbalance is derived from the restored
        // clone and the staged grid here, in canonical component order,
        // rather than adopted from the checkpoint's array order.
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
        let mut electrical_solver = self.electrical_solver.clone();
        electrical_solver.restore_state(
            cp.electrical.net_active_w,
            cp.electrical.net_reactive_var,
            cp.electrical.switchover_unserved_energy_j,
            &bus_states,
        );
        let mut island_component_imbalance = Vec::new();
        let (island_unserved_w, island_excess_w) = super::step_pipeline::island_imbalance_snapshot(
            &env.grid,
            &self.roster.bus_topology,
            &electrical_solver,
            &mut island_component_imbalance,
        );
        // The actor-facing equipment snapshots are filtered and reserved
        // here, against the live roster, so any foreign keys a hand-edited
        // checkpoint carries are dropped once rather than on every step.
        let mut env_equipment_telemetry = cp.env_equipment_telemetry.clone();
        let mut env_equipment_core = cp.env_equipment_core.clone();
        super::roster::retain_live_snapshots(
            &mut env_equipment_core,
            &mut env_equipment_telemetry,
            &self.roster.equipment_ids,
            &self.equipment_id_by_name,
            self.equipment.len(),
        );
        // The runtime sidecar's collections are rebuilt here, so Phase 2
        // only moves them. A restored sticky tick override keeps its
        // associated ExternalInput blocker even on the single-dwelling
        // restore path whose target sidecar carries none.
        let prepared_runtime = self.prepare_runtime_state(runtime, cp.weather_tick_override);
        let saved_rng = self.rng.clone();
        // The component blobs are the one live mutation Phase 1 makes; the
        // pre-call backups are captured via `save_rollback_state` so rollback
        // restores live published outputs verbatim even when a component's
        // persisted checkpoint normalizes or zeroes restore-instant flows.
        let saved_equipment = self
            .equipment
            .iter()
            .map(|eq| eq.save_rollback_state())
            .collect::<Result<Vec<_>>>()?;
        let saved_actors = self
            .actors
            .iter()
            .map(|actor| actor.save_state())
            .collect::<Result<Vec<_>>>()?;
        self.load_component_states(
            &equipment_blobs,
            &actor_blobs,
            &saved_equipment,
            &saved_actors,
            |dwelling| {
                dwelling.check_ev_driver_cursor(cp.next_ev_driver_stream)?;
                // Validate the checkpoint's service against the restored
                // component state. Warnings are discarded: the checkpoint's
                // saved warning log is authoritative, so a resumed run's
                // warnings match the continuous run's.
                for equipment in &dwelling.equipment {
                    let _staged = equipment
                        .validate_electrical_service(electrical_service)
                        .map_err(|err| {
                            super::wrap_electrical_service_error(
                                equipment.descriptor().name.as_str(),
                                err,
                            )
                        })?;
                }
                Ok(())
            },
        )?;
        // A reseed re-derives the restored streams from the given seed; a
        // failure rolls the component state and the RNG back to the pre-call
        // values so the caller sees the dwelling unchanged.
        let restored_rng = {
            let mut rng = ChaCha8Rng::from_seed(cp.rng_state);
            rng.set_stream(cp.rng_stream);
            rng.set_word_pos(cp.rng_word_pos);
            rng
        };
        if let Some(seed) = seed
            && let Err(err) = self.reseed(seed)
        {
            let actors: Vec<&[u8]> = saved_actors.iter().map(Vec::as_slice).collect();
            let rollback_errors = self.rollback_component_blobs(&saved_equipment, &actors);
            if !rollback_errors.is_empty() {
                return Err(self.latch_corrupted(format!(
                    "reseed failed ({err}), and reloading the previous equipment and \
                     actor state also failed ({})",
                    rollback_errors.join("; ")
                )));
            }
            self.rng = saved_rng;
            return Err(err);
        }
        let rng = if seed.is_some() {
            self.rng.clone()
        } else {
            restored_rng
        };
        // The loaded equipment blobs carry their live DER ratings and
        // grid-code controllers; capture any changed entries once here so
        // Phase 2 only assigns them into the resolved model and steady-state
        // restores allocate nothing.
        debug_assert_eq!(
            self.resolved.equipment.len(),
            self.equipment.len(),
            "resolved equipment list is aligned with the live roster"
        );
        let resolved_equipment_live = self
            .equipment
            .iter()
            .zip(&self.resolved.equipment)
            .enumerate()
            .filter_map(|(idx, (eq, current))| {
                let captured = crate::resolved::ResolvedEquipmentLive::capture(eq.as_ref());
                captured.differs_from(current).then_some((idx, captured))
            })
            .collect();
        // The loaded equipment may declare thermal or humidity ports its
        // pre-restore config did not (a restored sealed or dynamic-duct
        // unit). Plan the append-only extension, stage the extended buffer
        // clones, and rebuild the restored fluid solver's loop wiring now
        // while a failure can still roll the component state back, so the
        // Phase-2 commit installs everything by move without allocating.
        let planned_ports = match self.plan_ports_from_live_equipment() {
            Ok((extension, live_fluid_loop_types)) => {
                if extension.is_empty() {
                    Ok(None)
                } else {
                    let mut ports = self.ports.clone();
                    extension.apply_to(&mut ports);
                    let mut rollback_ports = self.rollback_ports.clone();
                    extension.apply_to(&mut rollback_ports);
                    #[cfg(feature = "observe")]
                    let port_snapshot_buf = {
                        let mut snapshot = self.port_snapshot_buf.clone();
                        extension.apply_to(&mut snapshot);
                        snapshot
                    };
                    fluid_solver.install_loop_types(live_fluid_loop_types);
                    Ok(Some(PreparedPortExtension {
                        ports,
                        rollback_ports,
                        #[cfg(feature = "observe")]
                        port_snapshot_buf,
                    }))
                }
            }
            Err(err) => Err(err),
        };
        let port_extension = match planned_ports {
            Ok(planned) => planned,
            Err(err) => {
                let actors: Vec<&[u8]> = saved_actors.iter().map(Vec::as_slice).collect();
                let rollback_errors = self.rollback_component_blobs(&saved_equipment, &actors);
                self.rng = saved_rng;
                if !rollback_errors.is_empty() {
                    return Err(self.latch_corrupted(format!(
                        "checkpoint port planning failed ({err}), and reloading the previous \
                         equipment and actor state also failed ({})",
                        rollback_errors.join("; ")
                    )));
                }
                return Err(err);
            }
        };
        // The restored equipment may change its scope inputs, and may newly
        // declare ports whose slots already existed in the live layout
        // (leaving `port_extension` empty), so the live caches are reusable
        // only when there is no extension, the cache count is aligned, and
        // every cache's exact input snapshot matches the restored equipment.
        // Otherwise rebuild them here in Phase 1 against the prospective
        // layout for Phase 2 to install by move; an unchanged restore leaves
        // the roster's caches untouched and anchored to the live layout.
        let caches_match_live_equipment = port_extension.is_none()
            && self.roster.equipment_step_caches.len() == self.equipment.len()
            && self
                .roster
                .equipment_step_caches
                .iter()
                .zip(&self.equipment)
                .all(|(cache, eq)| cache.matches_equipment(eq.as_ref()));
        let equipment_step_caches = if caches_match_live_equipment {
            None
        } else {
            let layout = match &port_extension {
                Some(extension) => &extension.ports,
                None => &self.ports,
            };
            Some(super::step_scope::build_equipment_step_caches(
                self.equipment.iter().map(|eq| eq.as_ref()),
                layout,
            ))
        };
        Ok(PreparedDwellingRestore {
            env,
            thermal_solver,
            fluid_solver,
            humidity_ratios,
            clock_step: cp.timestep_index,
            last_external_weather: cp.last_external_weather,
            weather_tick_override: cp.weather_tick_override,
            rng,
            prior_electrical_summary: cp.prior_electrical_summary.clone(),
            next_ev_driver_stream: cp.next_ev_driver_stream,
            tariff_evaluator,
            billing_summaries,
            metrics_calculator,
            recorders,
            consecutive_step_failures,
            electrical_solver,
            electrical_service,
            island_unserved_w,
            island_excess_w,
            island_component_imbalance,
            health: cp.health.clone(),
            warnings: cp.warnings.clone(),
            occupancy_multiplier,
            env_equipment_telemetry,
            env_equipment_core,
            runtime: prepared_runtime,
            saved_equipment,
            saved_actors,
            saved_rng,
            resolved_equipment_live,
            port_extension,
            equipment_step_caches,
        })
    }

    /// Phase 2 of an atomic restore: installs the staged state. Every core
    /// allocation and derivation happened in Phase 1, so core dwelling fields
    /// are installed by move, swap, or direct assignment before
    /// `apply_electrical_service` pushes the restored service to installed
    /// equipment (where host/custom equipment setters can still allocate or
    /// panic).
    pub fn commit_prepared_restore(&mut self, prepared: PreparedDwellingRestore) {
        let PreparedDwellingRestore {
            env,
            thermal_solver,
            fluid_solver,
            mut humidity_ratios,
            clock_step,
            last_external_weather,
            weather_tick_override,
            rng,
            prior_electrical_summary,
            next_ev_driver_stream,
            tariff_evaluator,
            billing_summaries,
            metrics_calculator,
            recorders,
            consecutive_step_failures,
            electrical_solver,
            electrical_service,
            island_unserved_w,
            island_excess_w,
            island_component_imbalance,
            health,
            warnings,
            occupancy_multiplier,
            env_equipment_telemetry,
            env_equipment_core,
            runtime,
            saved_equipment: _,
            saved_actors: _,
            saved_rng: _,
            resolved_equipment_live,
            port_extension,
            equipment_step_caches,
        } = prepared;
        self.consecutive_step_failures = consecutive_step_failures;
        self.latest_env = env;
        self.thermal_solver = thermal_solver;
        self.fluid_solver = fluid_solver;
        std::mem::swap(
            &mut self.humidity_solver.humidity_ratios,
            &mut humidity_ratios,
        );
        self.clock.current_step = clock_step;
        self.last_external_weather = last_external_weather;
        self.weather_tick_override = weather_tick_override;
        self.rng = rng;
        self.prior_electrical_summary = prior_electrical_summary;
        self.next_ev_driver_stream = next_ev_driver_stream;
        self.tariff_evaluator = tariff_evaluator;
        self.billing_summaries = billing_summaries;
        self.metrics_calculator = metrics_calculator;
        self.recorders = recorders;
        self.health = health;
        // The electrical domain's between-steps state continues the written
        // run's: the aggregate solver's last solve, its per-bus breakdown
        // (the per-bus telemetry and output columns), the switchover energy a
        // transfer step booked, and the island imbalance the step's
        // accounting derived from it (the observation's power fields, the
        // telemetry's totals and island fields, the Python env dict) are the
        // saved run's, not the rebuild's warm-up's. The solver and the
        // imbalance were staged in Phase 1.
        self.electrical_solver = electrical_solver;
        self.apply_electrical_service(electrical_service);
        self.island_unserved_w = island_unserved_w;
        self.island_excess_w = island_excess_w;
        self.island_component_imbalance = island_component_imbalance;
        self.warnings.restore(warnings);
        self.occupancy_multiplier = occupancy_multiplier;
        // The checkpoint's actor-facing equipment snapshots are restored
        // directly (the saved run's actors read these exact maps at save
        // time, which can differ from rebuilt equipment telemetry whenever an
        // equipment's committed state diverges from its latest step
        // snapshot); they were filtered and reserved against the live roster
        // in Phase 1.
        self.latest_env.equipment_telemetry = env_equipment_telemetry;
        self.latest_env.equipment_core = env_equipment_core;
        self.restored_from_checkpoint = true;
        // A restored run's port- and step-derived diagnostics are not the
        // rebuilt run's: clear the validity guard so the observation
        // vocabulary's gated channels report NaN until the next completed
        // step, never a plausible stale value from the replaced run.
        self.step_diagnostics_valid = false;
        self.dr_non_addressable_signals = 0;
        self.step_failed.fill(false);
        // The restore replaces all of a run's state, the finished-run latch
        // included: without this, a finished dwelling that loads a mid-run
        // checkpoint stays finished forever, every step a typed error and
        // finish() handing back the pre-restore result.
        self.run_result = None;
        // The runtime sidecar restores exactly, the restore itself recorded
        // as a replay blocker (composed in Phase 1): the snapshot's blockers
        // plus this one, the same set a single-dwelling restore carries.
        self.install_prepared_runtime(runtime);
        // Install the pre-extended port-slot layout for restored sealed or
        // dynamic-duct units whose equipment declarations now require
        // thermal or humidity accumulators the pre-restore layout lacked.
        if let Some(port_extension) = port_extension {
            self.ports = port_extension.ports;
            self.rollback_ports = port_extension.rollback_ports;
            #[cfg(feature = "observe")]
            {
                self.port_snapshot_buf = port_extension.port_snapshot_buf;
            }
        }
        if let Some(equipment_step_caches) = equipment_step_caches {
            self.roster.equipment_step_caches = equipment_step_caches;
        }
        // Clear partial ports only after installing the staged layout so an
        // extension cannot reintroduce values from the failed attempt.
        if self.terminal_error.take().is_some() {
            self.ports.zero();
        }
        // Assign any live DER or HVAC controller metadata that changed in
        // Phase 1; the resolved model's parameters and the rest of its
        // equipment entries stay untouched, and the loop moves and assigns
        // only.
        for (idx, live) in resolved_equipment_live {
            live.apply(&mut self.resolved.equipment[idx]);
        }
    }

    /// Rolls a prepared restore back: reloads the pre-call equipment and
    /// actor blobs and the pre-call RNG, the only live state Phase 1
    /// touched. The staged values are dropped, so the dwelling is left
    /// exactly as it was before [`Self::prepare_checkpoint_restore`].
    ///
    /// # Errors
    ///
    /// [`HaresError::DwellingCorrupted`] when reloading the saved blobs fails
    /// (a component that cannot reload its own saved state); the dwelling
    /// latches its fail-closed terminal state and the caller treats it as
    /// poisoned.
    pub fn rollback_prepared_restore(&mut self, prepared: PreparedDwellingRestore) -> Result<()> {
        let actors: Vec<&[u8]> = prepared.saved_actors.iter().map(Vec::as_slice).collect();
        let rollback_errors = self.rollback_component_blobs(&prepared.saved_equipment, &actors);
        if !rollback_errors.is_empty() {
            return Err(self.latch_corrupted(format!(
                "reloading the previous equipment and actor state failed ({})",
                rollback_errors.join("; ")
            )));
        }
        self.rng = prepared.saved_rng;
        Ok(())
    }

    /// Stages the runtime sidecar for an infallible install: composes the
    /// grid override, buckets the pending dispatch, rebuilds the shift
    /// registers' maps, and composes the replay blockers (the snapshot's
    /// plus `StateRestored`). Phase 2 installs the result with moves.
    fn prepare_runtime_state(
        &self,
        runtime: &FleetDwellingRuntimeState,
        weather_tick_override: bool,
    ) -> PreparedRuntimeState {
        let mut replay_blockers = runtime.replay_blockers.clone();
        if weather_tick_override && !replay_blockers.contains(&ReplayBlocker::ExternalInput) {
            replay_blockers.push(ReplayBlocker::ExternalInput);
        }
        if !replay_blockers.contains(&ReplayBlocker::StateRestored) {
            replay_blockers.push(ReplayBlocker::StateRestored);
        }
        PreparedRuntimeState {
            grid_voltage_override_pu: runtime.grid_voltage_override_pu,
            grid_frequency_override_hz: runtime.grid_frequency_override_hz,
            grid_override: self.override_grid_state(
                runtime.grid_voltage_override_pu,
                runtime.grid_frequency_override_hz,
            ),
            price_signal: runtime.price_signal.clone(),
            price_signal_applied: runtime.price_signal_applied,
            pending_by_tier: super::dispatcher::ControlDispatcher::bucket_pending(
                runtime.pending_dispatch.clone(),
            ),
            prev_zone_temps: runtime.prev_zone_temps.iter().copied().collect(),
            prior_zone_temps: runtime.prior_zone_temps.iter().copied().collect(),
            prev_price_signal: runtime.prev_price_signal.clone(),
            prev_equipment_modes: runtime.prev_equipment_modes.iter().copied().collect(),
            warned_discarded_state: runtime.warned_discarded_state,
            island_unserved_warned: runtime.island_unserved_warned,
            warned_empty_backed_buses: runtime.warned_empty_backed_buses.clone(),
            observation_warn_once: runtime.observation_warn_once.clone(),
            replay_blockers,
        }
    }

    /// Installs the staged runtime sidecar with moves and assignments: the
    /// grid override, stored price and marker, pending queues, shift
    /// registers, warn-once latches and replay blockers.
    fn install_prepared_runtime(&mut self, runtime: PreparedRuntimeState) {
        self.grid_voltage_override_pu = runtime.grid_voltage_override_pu;
        self.grid_frequency_override_hz = runtime.grid_frequency_override_hz;
        match runtime.grid_override {
            Some(grid) => self.environment.set_grid_override(grid),
            None => self.environment.clear_grid_override(),
        }
        self.price_signal = runtime.price_signal;
        self.price_signal_applied = runtime.price_signal_applied;
        self.control_dispatcher
            .install_pending_by_tier(runtime.pending_by_tier);
        self.prev_zone_temps = runtime.prev_zone_temps;
        self.prior_zone_temps = runtime.prior_zone_temps;
        self.prev_price_signal = runtime.prev_price_signal;
        self.prev_equipment_modes = runtime.prev_equipment_modes;
        self.warned_discarded_state = runtime.warned_discarded_state;
        self.island_unserved_warned = runtime.island_unserved_warned;
        self.warned_empty_backed_buses = runtime.warned_empty_backed_buses;
        self.observation_warn_once = runtime.observation_warn_once;
        self.replay_blockers = runtime.replay_blockers;
    }

    /// Restore building shell state from a prior-segment checkpoint.
    ///
    /// Transfers the thermal envelope, humidity and fluid solver state and
    /// the prior electrical summary, and resets the clock to the start of
    /// the segment. The RNG, equipment and actor states are not restored:
    /// the target keeps its current equipment set and accumulated
    /// equipment/RNG history. A freshly built target has already initialized
    /// that equipment through `Equipment::init()`; a started or finished
    /// target does not have that history reset. The checkpoint's electrical
    /// service is validated but the restoring dwelling's live service is
    /// kept, since the new segment keeps its current roster. The tariff
    /// evaluator's state is not restored either (the clock resets to step 0;
    /// the segment attaches its own tariff as assembly does). The recorded
    /// historical weather tick and sticky tick-override flag are cleared and
    /// the environment resets to the step-0 baseline. The checkpoint
    /// and recorder lifecycle constraints are validated before anything
    /// changes, so on error the dwelling is left as it was. The segment
    /// re-runs its steps
    /// from the start, so a finished or started run's recorded result, `Memory`
    /// recorders, and metrics accumulator are reset cleanly for the rerun
    /// (already-started or published file/callback recorders fail closed
    /// without mutating dwelling state): the segment's own `finish()`
    /// finalises the re-run.
    ///
    /// A started or finished target rerunning its segment installs its
    /// current declared/construction ventilation roster (including live
    /// equipment declarations installed by roster changes), not the prior
    /// run's last-step dynamic ventilation flows.
    ///
    /// Refused on a run that ended part way through a step: its equipment
    /// is half-stepped and this restore keeps it (`load_checkpoint` resumes
    /// such a run).
    pub fn restore_building_state(&mut self, cp: &DwellingCheckpoint) -> Result<()> {
        self.ensure_checkpointable_physics()?;
        // The stage-rank scratch needs no invalidation here: the equipment
        // set is untouched by this restore, the buffer is not checkpoint state,
        // and the next step's equipment phase clears it before its first
        // push (the field's doc carries the full proof).
        if let Some(ended) = &self.terminal_error {
            return Err(HaresError::Simulation(format!(
                "the run ended part way through a step and its equipment is half-stepped; \
                 restore the whole checkpoint with load_checkpoint: {ended}"
            )));
        }
        self.validate_checkpoint_version_and_profile(cp)?;
        cp.validate_for_json()?;
        self.validate_building_state(cp)?;
        // A later segment has its own start epoch. The donor's historical
        // tick is discarded, so its resume-time clock and source checks do
        // not apply here; validate_for_json still checks its physical fields.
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
            let equipment: Vec<&dyn hares_equipment::Equipment> = self
                .equipment
                .iter()
                .map(|equipment| equipment.as_ref())
                .collect();
            self.build_metrics_calculator(
                &equipment,
                &self.roster.union_schema,
                &self.roster.catalogue,
            )?
        } else {
            None
        };
        // The segment's post-build callback can initialize equipment against
        // this snapshot before the first step. Recompute it at the segment's
        // start from the transferred zones, before mutating the dwelling, so
        // a failure still leaves the restore target unchanged. The thermal
        // solver restores once with the staged checkpoint environment so an
        // immediate ideal-capacity solve sees the checkpoint pressure and
        // solved window-zone humidity.
        let thermal_temperatures = self.checkpoint_thermal_temperatures(cp);
        let mut env = self.staged_environment(
            cp,
            &thermal_temperatures,
            0,
            false,
            StagedEnvironmentWeather::Initial,
        )?;
        // The prior segment re-runs from step 0 under its own declared
        // inputs, so its between-steps grid is the live override composed
        // onto the declared service (the environment update stamped the
        // declared service alone). The price view stays cleared, as the
        // environment update left it.
        env.grid = self.override_composed_grid();
        let mut thermal_solver = self.restored_thermal_solver(cp, &env)?;
        thermal_solver
            .apply_ventilation_roster_ref(&self.declared_ventilation_roster)
            .map_err(|err| {
                HaresError::Envelope(format!("restore fresh ventilation roster failed: {err}"))
            })?;
        self.apply_building_state(cp)?;
        self.thermal_solver = thermal_solver;
        self.latest_env = env;
        // The environment rebuild clears the resolved sub-bus entries. This
        // restore starts a new segment with its own roster, so its declared
        // buses begin by following the current main bus.
        self.sync_grid_sub_buses_with_topology();
        self.prior_electrical_summary = cp.prior_electrical_summary.clone();
        self.clock.current_step = 0;
        // The segment re-runs from step 0 under its own declared inputs, so
        // no historical tick or tick-override provenance carries into the new
        // baseline.
        self.last_external_weather = None;
        self.weather_tick_override = false;
        // The segment re-runs from step 0, so the replaced run's port- and
        // step-derived diagnostics are invalid until its own first completed
        // step; clear the guard beside the clock reset.
        self.step_diagnostics_valid = false;
        self.dr_non_addressable_signals = 0;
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

    /// Zone temperatures represented by the checkpointed thermal state vector.
    /// The snapshot has already been validated by
    /// [`Self::validate_building_state`], so this is the same reading the
    /// restored solver exposes and lets the staged environment be built before
    /// the one thermal restore.
    fn checkpoint_thermal_temperatures(&self, cp: &DwellingCheckpoint) -> Vec<(ZoneId, f64)> {
        self.thermal_solver
            .zone_temperatures_from_state(&cp.thermal.x)
    }

    /// Restores the thermal solver from `cp` on a clone, leaving the live
    /// solver untouched: the checkpoint's thermal snapshot has already been
    /// validated by [`Self::validate_building_state`], so this is the one
    /// restore call a restore makes, and a failure leaves the dwelling's
    /// solver as it was. The staged checkpoint environment supplies the
    /// pressure and solved zone humidity the dynamic window film reads.
    fn restored_thermal_solver(
        &self,
        cp: &DwellingCheckpoint,
        env: &EnvironmentState,
    ) -> Result<ThermalSolver> {
        let mut restored = self.thermal_solver.clone();
        restored
            .restore_state_with_environment(&cp.thermal, env)
            .map_err(|err| HaresError::Envelope(format!("restore thermal state failed: {err}")))?;
        Ok(restored)
    }

    /// The environment at `step`, with its zones and scheduled-space air
    /// restored from the checkpoint, computed on a clone of the live
    /// environment manager so a failure leaves the manager untouched. A full
    /// restore passes the preceding production step, or the environment step
    /// that preceded production for a run-start checkpoint, so equipment
    /// joining immediately afterwards sees the restored time and weather as
    /// well as the restored zones.
    ///
    /// The grid, price and electrical views are the caller's to install
    /// after this returns: the update stamps the live manager's declared
    /// grid and cleared price and electrical summary, which a full restore
    /// replaces with the source's published views and a prior-segment
    /// restore replaces with its own override-composed grid.
    /// `thermal_temperatures` are the checkpointed thermal state's zone
    /// temperatures; `use_initial_environment_zones`
    /// is true only for a full no-warm-up step-0 restore, whose published
    /// unconditioned-zone defaults predate the thermal solver's steady-state
    /// initialization.
    fn staged_environment(
        &self,
        cp: &DwellingCheckpoint,
        thermal_temperatures: &[(ZoneId, f64)],
        step: u64,
        use_initial_environment_zones: bool,
        weather: StagedEnvironmentWeather,
    ) -> Result<EnvironmentState> {
        let mut environment = self.environment.clone();
        let mut clock = self.clock.clone();
        clock.current_step = step;
        let mut env = self.latest_env.clone();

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
            for &(zone_id, temp_c) in thermal_temperatures {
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
        match weather {
            StagedEnvironmentWeather::Initial => {
                environment.update_initial_in_place_preserving_zones(&mut env, &clock)?
            }
            StagedEnvironmentWeather::Declared => {
                environment.update_in_place_preserving_zones_with_weather(&mut env, &clock, None)?
            }
            StagedEnvironmentWeather::Tick(tick) => {
                let resolved = environment.resolve_weather_tick(&tick).map_err(|err| {
                    HaresError::Io(format!("checkpoint last_external_weather invalid: {err}"))
                })?;
                environment.update_in_place_preserving_zones_with_weather(
                    &mut env,
                    &clock,
                    Some(resolved),
                )?
            }
        }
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
                let interval_seconds =
                    super::conversions::duration_to_u32_secs(self.clock.time_res)?;
                let expected_total_steps = usize::try_from(
                    self.clock.duration.num_seconds() / i64::from(interval_seconds),
                )
                .map_err(|_| {
                    HaresError::Tariff(
                        "the dwelling's tariff horizon does not fit this platform".to_string(),
                    )
                })?;
                if snapshot.interval_seconds != interval_seconds {
                    return Err(HaresError::Tariff(format!(
                        "tariff snapshot interval_seconds {} does not match the dwelling's \
                         {interval_seconds}",
                        snapshot.interval_seconds
                    )));
                }
                if snapshot.total_steps != expected_total_steps {
                    return Err(HaresError::Tariff(format!(
                        "tariff snapshot total_steps {} does not match the dwelling's \
                         {expected_total_steps}",
                        snapshot.total_steps
                    )));
                }
                // The evaluator stops advancing its cursor on the final
                // step, while the dwelling clock reaches total_steps.
                let expected_step_index = cp
                    .timestep_index
                    .min(expected_total_steps.saturating_sub(1) as u64);
                if snapshot.step_index as u64 != expected_step_index {
                    return Err(HaresError::Tariff(format!(
                        "tariff snapshot step_index {} does not match the dwelling \
                         checkpoint's {expected_step_index}",
                        snapshot.step_index
                    )));
                }
                let tz: Tz = snapshot.timezone.parse().map_err(|_| {
                    HaresError::Tariff(format!(
                        "tariff snapshot: unknown time zone '{}'",
                        snapshot.timezone
                    ))
                })?;
                let simulation_start = snapshot.simulation_start.resolve(tz)?;
                let expected_start = self.clock.start_time.with_timezone(&tz);
                if simulation_start != expected_start {
                    return Err(HaresError::Tariff(format!(
                        "tariff snapshot simulation_start {simulation_start} does not match \
                         the dwelling's {expected_start}"
                    )));
                }
                Ok((Some(snapshot), tz))
            }
            None => Ok((None, chrono_tz::Tz::UTC)),
        }
    }

    /// The environment step a checkpoint's restored `latest_env` describes:
    /// the preceding production step, or the warm-up replay's last day step
    /// for a run-start checkpoint after warm-up.
    fn checkpoint_restored_step(&self, cp: &DwellingCheckpoint) -> Result<u64> {
        match cp.timestep_index {
            0 => match cp.health.warmup {
                WarmupOutcome::Ran { .. } => {
                    // Warm-up replays the first day and resets its clock on
                    // every iteration. Its final environment, which the
                    // run-start checkpoint carries, is the replay day's last
                    // step, not production step 0.
                    Ok(super::steps_per_day_exact(self.clock.time_res.num_milliseconds())? - 1)
                }
                WarmupOutcome::Disabled => Ok(0),
            },
            step => Ok(step - 1),
        }
    }

    /// Validates the checkpoint's recorded historical tick against this
    /// dwelling before anything changes: a recorded tick satisfies the parser
    /// bounds, resolves through this site's elevation and sky model, and
    /// carries exactly the restored environment step's UTC epoch; a missing
    /// tick is refused for a non-run-start external-weather restore. A
    /// recorded tick is accepted for file-backed override history and
    /// cross-source restore alike, while a run-start checkpoint with warm-up
    /// disabled predates any committed step and must carry no tick. The
    /// checkpoint's sticky `weather_tick_override` is independent of this
    /// presence rule: it stays true after a following file-driven step
    /// clears `last_external_weather`, and restore installs it verbatim.
    fn validate_last_external_weather(&self, cp: &DwellingCheckpoint) -> Result<()> {
        let restore_step = self.checkpoint_restored_step(cp)?;
        let run_start_without_warmup =
            cp.timestep_index == 0 && matches!(cp.health.warmup, WarmupOutcome::Disabled);
        match &cp.last_external_weather {
            Some(tick) => {
                if run_start_without_warmup {
                    return Err(HaresError::Io(
                        "checkpoint carries last_external_weather for a run-start checkpoint \
                         with warm-up disabled: no step has committed yet"
                            .to_string(),
                    ));
                }
                let mut clock = self.clock.clone();
                clock.current_step = restore_step;
                let expected = clock.current_time().timestamp();
                if tick.timestamp_unix_s != expected {
                    return Err(HaresError::Io(format!(
                        "checkpoint last_external_weather timestamp {} does not match the \
                         restored step {restore_step} UTC epoch {expected}",
                        tick.timestamp_unix_s
                    )));
                }
                self.environment.resolve_weather_tick(tick).map_err(|err| {
                    HaresError::Io(format!("checkpoint last_external_weather invalid: {err}"))
                })?;
            }
            None => {
                if self.environment.is_external_weather() && !run_start_without_warmup {
                    return Err(HaresError::Io(format!(
                        "checkpoint for an external-weather dwelling is missing \
                         last_external_weather for restored step {restore_step}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Checks the format version and profile before any payload or thermal
    /// validation, so a foreign checkpoint always gets the actionable
    /// compatibility error rather than a nested state error.
    fn validate_checkpoint_version_and_profile(&self, cp: &DwellingCheckpoint) -> Result<()> {
        if cp.format_version != CHECKPOINT_VERSION {
            return Err(HaresError::Io(format!(
                "checkpoint version mismatch: file={}, expected={}",
                cp.format_version, CHECKPOINT_VERSION
            )));
        }
        let configured_profile = self.sim_config.physics_profile;
        if cp.physics_profile != configured_profile {
            return Err(HaresError::InvalidState(format!(
                "checkpoint physics profile mismatch for bldg_id {}: checkpoint profile '{}' \
                 does not match configured dwelling profile '{}'; restore the checkpoint into a \
                 dwelling configured with '{}' or save a new checkpoint with profile '{}'",
                cp.bldg_id,
                cp.physics_profile,
                configured_profile,
                cp.physics_profile,
                configured_profile
            )));
        }
        Ok(())
    }

    /// Checks the format version and the building physics part of `cp`
    /// (thermal snapshot, a finite non-negative humidity ratio for every
    /// zone, fluid payload) against this dwelling without changing it.
    fn validate_building_state(&self, cp: &DwellingCheckpoint) -> Result<()> {
        self.validate_checkpoint_version_and_profile(cp)?;
        self.thermal_solver
            .validate_snapshot(&cp.thermal)
            .map_err(|err| HaresError::Envelope(format!("restore thermal state failed: {err}")))?;
        for zone in &self.latest_env.zones {
            let mut matches = cp.humidity_states.iter().filter(|(id, _)| *id == zone.id);
            let Some(&(_, humidity)) = matches.next() else {
                return Err(HaresError::Io(format!(
                    "checkpoint missing humidity state for zone {:?}",
                    zone.id
                )));
            };
            if matches.next().is_some() {
                return Err(HaresError::Io(format!(
                    "checkpoint has duplicate humidity states for zone {:?}",
                    zone.id
                )));
            }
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

    /// Validates the checkpoint's electrical section before anything mutates:
    /// the service record must satisfy [`ElectricalService::validate`], and the
    /// bus ids must be exactly this dwelling's buses (main first, then ascending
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

        electrical
            .service
            .to_service()
            .map_err(|err| HaresError::Io(format!("checkpoint electrical.service: {err}")))?;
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

    /// Checks that the runtime sidecar's published grid is the same resolved
    /// view the checkpoint carries. The checkpoint has already been checked
    /// against the live topology, so this also rejects foreign, missing,
    /// duplicate or unsorted sub-buses before the sidecar becomes the public
    /// between-steps environment.
    fn validate_published_grid_matches_checkpoint(
        &self,
        cp: &DwellingCheckpoint,
        grid: &GridState,
    ) -> Result<()> {
        let expected = &cp.electrical.grid;
        let mismatch = || {
            HaresError::Io(
                "runtime state published grid disagrees with the checkpoint's electrical grid"
                    .to_string(),
            )
        };
        if grid.island_bus_voltage_pu != expected.island_bus_voltage_pu
            || grid.main_energized_fraction != expected.main_energized_fraction
            || grid.sub_buses.len() != expected.sub_buses.len()
        {
            return Err(mismatch());
        }
        for (actual, expected) in grid.sub_buses.iter().zip(&expected.sub_buses) {
            if actual.bus_id != expected.bus_id
                || actual.island_bus_voltage_pu != expected.island_bus_voltage_pu
                || actual.energized_fraction != expected.energized_fraction
                || actual.isolated_from_main != expected.isolated_from_main
            {
                return Err(mismatch());
            }
        }
        Ok(())
    }

    /// Applies the building physics part of a checkpoint that
    /// [`Self::validate_building_state`] accepted: the humidity solver's
    /// ratios and the fluid solver's payload. The thermal solver and the
    /// published environment are the caller's to stage, so a two-phase
    /// restore moves the already-restored thermal solver in separately and
    /// a prior-segment restore assigns it directly.
    fn apply_building_state(&mut self, cp: &DwellingCheckpoint) -> Result<()> {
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
    /// loaded dwelling; if any load or the check fails, reloads
    /// `saved_equipment`/`saved_actors` (the state the components held
    /// before) and returns the failure. The caller supplies the backups so
    /// it can reuse them for a later explicit rollback rather than saving
    /// twice.
    fn load_component_states(
        &mut self,
        equipment_blobs: &[&[u8]],
        actor_blobs: &[&[u8]],
        saved_equipment: &[EquipmentRollback],
        saved_actors: &[Vec<u8>],
        check_loaded: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        let Err(err) = self
            .load_component_blobs(equipment_blobs, actor_blobs)
            .and_then(|()| check_loaded(self))
        else {
            return Ok(());
        };
        let saved_actors: Vec<&[u8]> = saved_actors.iter().map(Vec::as_slice).collect();
        let rollback_errors = self.rollback_component_blobs(saved_equipment, &saved_actors);
        if !rollback_errors.is_empty() {
            return Err(self.latch_corrupted(format!(
                "checkpoint load failed ({err}), and reloading the previous equipment \
                 and actor state also failed ({})",
                rollback_errors.join("; ")
            )));
        }
        Err(err)
    }

    /// Latches the dwelling's terminal error and permanent failure flag after
    /// a failed component rollback leaves live component state inconsistent,
    /// returning the original [`HaresError::DwellingCorrupted`] error so
    /// every later step, checkpoint save, finish, or restore fails closed.
    pub(crate) fn latch_corrupted(&mut self, message: String) -> HaresError {
        let err = HaresError::DwellingCorrupted(message);
        self.terminal_error = Some(err.clone());
        self.failed = true;
        self.run_result = None;
        err
    }

    /// Rolls back every component even when an earlier rollback fails. The
    /// incoming load stops at its first rejection, but a rollback that stops
    /// there would strand every later component at its partially restored
    /// state. Each failure retains its component name for the combined error.
    ///
    /// A [`ComponentRollback::RestoredWithHookError`] means a host adapter's
    /// user hook raised during rollback, but the adapter restored its detached
    /// pre-restore snapshot so live component state remains intact and must
    /// not poison the dwelling.
    fn rollback_component_blobs(
        &mut self,
        equipment: &[EquipmentRollback],
        actors: &[&[u8]],
    ) -> Vec<String> {
        let mut errors = Vec::new();
        for (eq, backup) in self.equipment.iter_mut().zip(equipment) {
            match eq.rollback_state(backup) {
                ComponentRollback::Restored | ComponentRollback::RestoredWithHookError(_) => {}
                ComponentRollback::Corrupted(err) => {
                    errors.push(format!("equipment '{}': {err}", eq.descriptor().name));
                }
            }
        }
        // The sequential-allocation mode is transient and `load_state` /
        // `rollback_state` clears it; re-apply the roster-frozen plan so a
        // rolled-back restore leaves the next step's ideal-capacity contract
        // intact.
        self.apply_sequential_allocation_mode();
        for (actor, blob) in self.actors.iter_mut().zip(actors) {
            if let Err(err) = actor.load_state(blob) {
                errors.push(format!("actor '{}': {err}", actor.name()));
            }
        }
        errors
    }

    fn load_component_blobs(&mut self, equipment: &[&[u8]], actors: &[&[u8]]) -> Result<()> {
        for (eq, blob) in self.equipment.iter_mut().zip(equipment) {
            eq.load_state(blob).map_err(|err| {
                let descriptor = eq.descriptor();
                let prefix = format!("equipment '{}' (id {}): ", descriptor.name, descriptor.id.0);
                match err {
                    HaresError::Equipment(message) => {
                        HaresError::Equipment(format!("{prefix}{message}"))
                    }
                    HaresError::Control(message) => {
                        HaresError::Control(format!("{prefix}{message}"))
                    }
                    HaresError::InvalidState(message) => {
                        HaresError::InvalidState(format!("{prefix}{message}"))
                    }
                    HaresError::ThermostatBand {
                        field,
                        value_c,
                        class,
                    } => HaresError::ThermostatBand {
                        field: format!("{prefix}{field}"),
                        value_c,
                        class,
                    },
                    other => other,
                }
            })?;
        }
        // The sequential-allocation mode is transient and `load_state` clears
        // it; re-apply the roster-frozen plan so a restored sequential group
        // keeps its timestep-invariant ideal-capacity contract.
        self.apply_sequential_allocation_mode();
        for (actor, blob) in self.actors.iter_mut().zip(actors) {
            actor.load_state(blob)?;
        }
        Ok(())
    }
}
