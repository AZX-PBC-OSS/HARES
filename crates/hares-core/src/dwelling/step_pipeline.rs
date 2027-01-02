//! The step pipeline: the nine legs of `run_timestep`, each one owned
//! method, and the phase clock whose transitions pin their order.
//!
//! The legs run in code order and nothing runs between them. The
//! profiling transitions between legs are part of the contract: their
//! order and presence are pinned here, at the leg boundaries, and the
//! interior transitions (the scheduler's plan entries, the second
//! `control` span, the `state_snapshot` and `accounting` entries) stay
//! inside the leg whose work they span. Recording stays in
//! `recording.rs` and `hares-output`; the pipeline owns orchestration
//! only.

use std::time::Duration as StdDuration;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_envelope::AirflowControl;
use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;

use super::*;
#[cfg(feature = "observe")]
use crate::observer::{
    DispatchCapture, EquipmentObservation, EquipmentPhaseCapture, PhaseSnapshots, PortsCapture,
    StepSnapshot,
};

/// One indoor HVAC unit's Step 1c state, captured before the committing
/// Step 2a `update_control` so the pipeline can detect an actor override
/// that changes the unit's call or ideal target and reconcile the window
/// state. Reused across steps (refilled in place), never checkpointed.
#[derive(Clone, Debug)]
pub(super) struct HvacInterlockSnapshot {
    /// The equipment-vector index of the unit.
    pub(super) idx: usize,
    /// The pure Step 1c call preview (updated to the latest reconciled call).
    pub(super) direct_call: bool,
    /// Whether Step 2a's single committing `update_control` returned an active
    /// operating mode (neither `Off` nor `Standby`).
    pub(super) committed_mode_active: bool,
    /// The unit's ideal-capacity target at the last reconciled pass.
    pub(super) ideal_target: Option<(hares_types::ZoneId, f64)>,
    /// The unit's dual-bound comfort band at the last reconciled pass, when
    /// its comfort band is non-degenerate and both bounds are solver-driven.
    pub(super) ideal_band_targets: Option<(hares_types::ZoneId, f64, f64)>,
    /// The unit's per-zone ideal targets at the last reconciled pass, for
    /// multi-target equipment whose legacy scalar target and band stay
    /// `None`. The buffer is reused across steps: cleared and refilled in
    /// place, never dropped and reallocated in the steady state.
    pub(super) ideal_targets: Vec<hares_equipment::IdealTarget>,
}

/// Where the PV-time actor re-evaluation runs relative to thermal delivery.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PvReevalPhase {
    /// Legacy pipeline: runs before `leg_thermal_equipment`, so indoor-HVAC
    /// control changes must reconcile the window interlock and ideal capacities
    /// before thermal delivery.
    BeforeThermalDelivery,
    /// Coordinated pipeline: `coordinated_ordinary_loads` has already stepped
    /// thermal equipment against the Step 2c window state, so PV-time dispatch
    /// governs storage/sources this step and cannot retroactively alter thermal
    /// delivery.
    AfterThermalDelivery,
}

/// Which late-arrival policy the pre-thermal port refresh uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PreThermalRefreshMode {
    /// Legacy pipeline: retain the previous step's late delta, which carries
    /// the thermal-stage non-HVAC gains (duct and water-heater jacket losses).
    LegacyRetainLateDelta,
    /// Coordinated pipeline and direct refresh: clear the stale late delta,
    /// including deferred source and storage gains that are not thermal-stage
    /// loads.
    CoordinatedClearLateDelta,
}

/// How an interlock ideal-capacity reconciliation pass records observed
/// dispatch signals.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InterlockDispatchCapture {
    /// Inside `leg_dispatch_and_derived`, while `dispatch_capture_buf` is open.
    PostDispatch,
    /// After `post_dispatch` has closed (e.g., PV-time actor re-evaluation).
    Standalone,
}

/// Reads the first ventilation fan's read-only preview flow for this step.
/// The exposed duct baseline follows the first ventilation fan's preview; the
/// solver applies each fan's declared zone flow independently.
fn preview_ventilation_flow(
    equipment_models: &[Box<dyn hares_equipment::Equipment>],
    env: &hares_types::EnvironmentState,
) -> Result<Option<f64>> {
    for equipment in equipment_models {
        if let Some(flow) = equipment.preview_effective_ventilation_flow_m3_s(env) {
            return Ok(Some(flow?));
        }
    }
    Ok(None)
}

/// Pushes a live duct airflow context to every equipment model before
/// ideal-capacity evaluation. The equipment hook is a no-op for equipment
/// that does not model ducts. Zero allocation: the context is `Copy` and the
/// loop reuses the equipment slice.
fn deliver_duct_step_context(
    equipment_models: &mut [Box<dyn hares_equipment::Equipment>],
    context: hares_physics::duct_model::DuctStepContext,
) {
    for equipment in equipment_models {
        equipment.set_duct_step_context(context);
    }
}

/// Prepares the thermal solver's inputs and pushes the freshly prepared live
/// duct airflow context to every equipment model before ideal-capacity
/// evaluation. A ventilation fan's read-only preview aligns only the exposed
/// duct baseline with this step's control and environment, leaving the legacy
/// envelope inputs unchanged; the solver captures the indoor zone's fan-off
/// infiltration and directional mechanical baseline.
/// Zero allocation: the context is `Copy` and the loops reuse the equipment
/// slice.
fn prepare_thermal_inputs_and_sync_ducts(
    thermal_solver: &mut hares_envelope::ThermalSolver,
    ports: &hares_types::PortSlots,
    env: &hares_types::EnvironmentState,
    equipment_models: &mut [Box<dyn hares_equipment::Equipment>],
    control: AirflowControl,
) -> Result<()> {
    let duct_flow_m3_s = preview_ventilation_flow(equipment_models, env)?;
    thermal_solver.prepare_inputs_with_control_and_duct_flow_deferring_projection(
        ports,
        env,
        control,
        duct_flow_m3_s,
    )?;
    deliver_duct_step_context(
        equipment_models,
        thermal_solver.last_prepared_duct_step_context(),
    );
    Ok(())
}

/// Whether a post-solver actor request addresses an indoor HVAC unit through
/// the same name or end-use routing the dispatcher will apply. Takes the
/// equipment vector and the indoor-HVAC roster flags directly so the Step 1f
/// drain can call it while the scheduler plan still holds its borrow of the
/// dwelling's scheduler field.
fn request_targets_indoor_hvac(
    equipment: &[Box<dyn Equipment>],
    is_indoor_hvac: &[bool],
    request: &DispatchRequest,
) -> bool {
    equipment.iter().enumerate().any(|(idx, eq)| {
        if !is_indoor_hvac.get(idx).copied().unwrap_or(false) {
            return false;
        }
        match &request.target {
            DispatchTarget::ByName(name) => eq.descriptor().name.as_str() == name.as_ref(),
            DispatchTarget::ByEndUse(end_use) => dispatcher::addressed_by_end_use(
                eq.as_ref(),
                end_use,
                dispatcher::EndUseReach::of(&request.signal),
            ),
        }
    })
}

/// The heater paired with a cooling compressor that delivered its step, if
/// any. A non-paired equipment is a dense-index miss, so the non-overlapping
/// fast path leaves the heater without any companion suppression.
fn paired_heater_for_cooler(d: &Dwelling, cooler_idx: usize) -> Option<usize> {
    d.roster
        .paired_hp_heater_for_cooler
        .get(cooler_idx)
        .copied()
        .flatten()
}

/// Forwards a paired cooling compressor's delivered runtime fraction to its
/// heater's transient companion interlock input. Unpaired equipment returns
/// before reading the cooler's runtime fraction.
fn forward_companion_compressor_rtf(d: &mut Dwelling, cooler_idx: usize) {
    let Some(heater_idx) = paired_heater_for_cooler(d, cooler_idx) else {
        return;
    };
    let delivered_rtf = d.equipment[cooler_idx].last_compressor_rtf();
    d.equipment[heater_idx].set_companion_compressor_rtf(delivered_rtf);
}

/// Clears a paired heater's transient companion input after its cooler's step
/// failed or rolled back, so a rolled-back cooler never suppresses crankcase
/// heating.
fn clear_companion_compressor_rtf(d: &mut Dwelling, cooler_idx: usize) {
    let Some(heater_idx) = paired_heater_for_cooler(d, cooler_idx) else {
        return;
    };
    d.equipment[heater_idx].set_companion_compressor_rtf(0.0);
}

/// The phases of `run_timestep`, named only by the step's phase clock.
/// Declaration order is the spans' code order in `run_timestep`.
#[cfg(feature = "profiling")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfilePhase {
    Environment,
    Control,
    IdealCapacity,
    Actors,
    Dispatch,
    Equipment,
    Envelope,
    Invariants,
    StateSnapshot,
    Output,
    Accounting,
}

#[cfg(feature = "profiling")]
/// One phase clock per step: `Instant::now()` is read once at entry and once
/// at each phase boundary, and each reading closes the open span into its
/// phase and opens the next, so the phases partition the step exactly with
/// no residual. A step that returns early (a failed invariant) records
/// nothing for that step; an unhealthy actor is logged and the step
/// continues.
#[cfg(feature = "profiling")]
struct PhaseClock {
    started: Instant,
    open: Instant,
    phase: ProfilePhase,
    /// The actor slot whose `Actors` span is currently open, with whether
    /// the interest filter called its `decide()` so far. `None` when the
    /// open span is not an `Actors` span. The flag is what keeps the
    /// per-actor totals summing to the `actors` phase exactly: the closed
    /// span is one `Instant` difference routed to both the phase and the
    /// slot.
    open_actor: Option<(usize, bool)>,
}

#[cfg(feature = "profiling")]
impl PhaseClock {
    pub(super) fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            open: now,
            phase: ProfilePhase::Environment,
            open_actor: None,
        }
    }

    /// Closes the open span into its phase and opens `next`.
    pub(super) fn enter(&mut self, profiling: &mut DwellingProfilingSummary, next: ProfilePhase) {
        let now = Instant::now();
        profiling.add_span(self.phase, now - self.open);
        self.open = now;
        self.phase = next;
    }

    /// Scheduler-loop variant of [`Self::enter`]: closes the open span into
    /// its phase, routing an `Actors` span to its actor's slot in
    /// `timings`, then opens `next`. `actor_slot` is `Some` only for an
    /// `ActorDecide` entry, whose span is the actor's scheduler-entry time
    /// (interest filter, `decide()` and health check included: the whole
    /// span the phase clock attributes to `actors`).
    pub(super) fn enter_plan_entry(
        &mut self,
        profiling: &mut DwellingProfilingSummary,
        timings: &mut ActorTimings,
        next: ProfilePhase,
        actor_slot: Option<usize>,
    ) {
        let now = Instant::now();
        let span = now - self.open;
        profiling.add_span(self.phase, span);
        self.route_closed_actor_span(timings, span);
        self.open = now;
        self.phase = next;
        self.open_actor = actor_slot.map(|slot| (slot, false));
    }

    /// Records that the open `Actors` span's filter called `decide()`. Must
    /// run inside the plan entry whose span is open.
    pub(super) fn mark_open_actor_called(&mut self) {
        if let Some((_, called)) = &mut self.open_actor {
            *called = true;
        }
    }

    /// Closes the final span at return and accumulates `step_total` (entry
    /// to return) over the run. The open phase here is always `accounting`
    /// (the last `enter` before return opens it and nothing intervenes), so
    /// no actor span is routed.
    pub(super) fn finish(&mut self, profiling: &mut DwellingProfilingSummary) {
        let now = Instant::now();
        profiling.add_span(self.phase, now - self.open);
        profiling.step_total += now - self.started;
    }

    /// Routes a just-closed span to its actor's slot when it is an `Actors`
    /// span. The same `Instant` difference already went to the phase, so
    /// the per-actor totals sum to the `actors` phase exactly.
    fn route_closed_actor_span(&self, timings: &mut ActorTimings, span: StdDuration) {
        if self.phase == ProfilePhase::Actors
            && let Some((slot, called)) = self.open_actor
        {
            timings.record(slot, span, called);
        }
    }
}

#[cfg(feature = "profiling")]
impl Default for PhaseClock {
    /// The clock's default is its started state: the pipeline's
    /// construction is the step's first `Instant::now()` reading, so the
    /// derived pipeline default starts the clock.
    fn default() -> Self {
        Self::start()
    }
}
/// Which observer capture list an equipment step records into: the
/// non-thermal phases (Independent and Electrical) share one, the thermal
/// phase owns the other, matching the step snapshot's phase captures.
#[cfg(feature = "observe")]
#[derive(Clone, Copy)]
enum ObserverBucket {
    Nonthermal,
    Thermal,
}

/// The coordinated site pipeline's monotonic execution phases. The numeric
/// order is the required order: ordinary loads before storage before sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SiteExecutionPhase {
    OrdinaryLoads = 0,
    Storage = 1,
    Sources = 2,
}

/// The step's orchestration state: the phase clock and the per-step
/// locals the legs hand forward, dropped with the step (an errored step
/// drops the observer slot exactly as the monolithic step body did).
/// The default is the step's construction: the clock starts (its
/// `Default` is [`PhaseClock::start`]), the counters zero, the buffers
/// empty, the interval unset until the environment leg reads it.
#[derive(Default)]
pub(super) struct StepPipeline {
    #[cfg(feature = "profiling")]
    phase_clock: PhaseClock,
    #[cfg(feature = "profiling")]
    alloc_before: Option<u64>,
    #[cfg(debug_assertions)]
    rng_consumed_this_step: bool,
    #[cfg(feature = "observe")]
    obs_slot: Option<StepSnapshot>,
    #[cfg(feature = "observe")]
    obs_phases: PhaseSnapshots,
    #[cfg(feature = "observe")]
    observing: bool,
    #[cfg(feature = "observe")]
    dispatch_capture_buf: DispatchCapture,
    #[cfg(feature = "observe")]
    scheduled_phases: Vec<String>,
    #[cfg(feature = "observe")]
    actor_skips: usize,
    #[cfg(feature = "observe")]
    actor_calls: usize,
    #[cfg(feature = "observe")]
    actor_error_count: usize,
    #[cfg(feature = "observe")]
    thermal_obs: Vec<EquipmentObservation>,
    #[cfg(feature = "observe")]
    thermal_phase_ports: PortsCapture,
    #[cfg(feature = "observe")]
    nonthermal_obs: Vec<EquipmentObservation>,
    #[cfg(feature = "observe")]
    nonthermal_phase_ports: PortsCapture,
    #[cfg(feature = "observe")]
    thermal_obs_used: usize,
    #[cfg(feature = "observe")]
    nonthermal_obs_used: usize,
    /// The step's interval, read once in the environment leg and handed
    /// to the equipment steps and the solvers.
    dt: StdDuration,
    /// Whether the scheduled actor pass left the ideal-capacity solve for the
    /// pre-thermal refresh. When true the refresh cannot skip its capacity
    /// pass just because the prepared port background is unchanged.
    ideal_capacity_solve_deferred: bool,
    /// Whether Step 1f's solver-feedback dispatch addressed an indoor HVAC
    /// unit on a call-previewing step. An arrived request can hold off a
    /// call the Step 1c preview confirmed, so Step 2a must re-evaluate that
    /// preview instead of trusting the pre-solver answer.
    solver_feedback_touched_indoor_hvac: bool,
}

impl StepPipeline {
    /// The step's nine legs, in code order, with the phase transitions
    /// pinned between them. The pipeline is the step's phase clock: its
    /// construction starts the clock (the `environment` phase opens
    /// there), each transition closes the open span into its phase, and
    /// the final `finish` closes the last span and `step_total`.
    pub(super) fn run(
        &mut self,
        d: &mut Dwelling,
        record_output: bool,
        weather: Option<hares_input::ResolvedWeatherTick>,
        out: &mut StepResult,
    ) -> Result<()> {
        self.leg_environment_and_control(d, weather)?;
        // End of the `environment` phase: entry through Step 1a' (environment
        // update, queued control dispatch).
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Control);

        self.leg_scheduled_actors(d)?;
        // The `dispatch` phase opens here: the ActorDecide buffer drain, the
        // post-loop actor health checks and Steps 2 and 2b all queue or apply
        // control signals. The plan variant routes the final plan entry's
        // span (an `Actors` span when the plan ends with one) to its slot.
        #[cfg(feature = "profiling")]
        self.phase_clock.enter_plan_entry(
            &mut d.profiling,
            &mut d.actor_timings,
            ProfilePhase::Dispatch,
            None,
        );

        self.leg_dispatch_and_derived(d)?;
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Equipment);

        // The site coordinator chooses one of two mutually exclusive
        // equipment pipelines. The coordinated branch runs whenever the run
        // declares a site export limit or the roster carries a DC-coupled
        // hybrid battery, sub-buses, a bypass battery (`has_bypass_battery`),
        // or immediate island transfer (`has_immediate_transfer`); the legacy
        // branch is the exact prior sequence and must stay bit-identical for
        // every other run.
        if d.uses_coordinated_equipment_pipeline() {
            self.leg_coordinated_equipment(d)?;
        } else {
            self.leg_independent_equipment(d)?;
            self.leg_electrical_equipment(d)?;
            self.leg_thermal_equipment(d)?;
        }
        // End of the `equipment` phase (Steps 3 and 3c).
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Envelope);

        self.leg_envelope_and_custom_solvers(d)?;
        // End of the `envelope` phase (Step 4 and its diagnostic capture);
        // the always-on invariant checks and check_step_invariants follow.
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Invariants);

        self.leg_invariants_and_state_snapshot(d, out)?;
        // End of the `state_snapshot` phase (observer push, diagnostic
        // accumulation, end-of-step equipment snapshot, step result).
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Output);

        if let Err(err) = self.leg_output_and_accounting(d, record_output, out) {
            // The state snapshot staged new diagnostics, but the step did
            // not complete. Do not publish them as the last completed step.
            d.step_diagnostics_valid = false;
            return Err(err);
        }
        // Closes the `accounting` phase (billing, electrical summary, clock
        // advance) and records `step_total` from entry to return.
        #[cfg(feature = "profiling")]
        self.phase_clock.finish(&mut d.profiling);

        Ok(())
    }
    /// The step's environment and control preparation: the dwelling RNG's
    /// advance, the observability and restore checks, the environment
    /// update with the price pipeline's precedence rule and the island
    /// formation, the step-start humidity invariant, the observer's
    /// environment capture, and the step's first dispatch pass (Step 1a',
    /// the externally queued signals) under a fresh cross-pass ledger.
    #[allow(clippy::too_many_lines)]
    fn leg_environment_and_control(
        &mut self,
        d: &mut Dwelling,
        weather: Option<hares_input::ResolvedWeatherTick>,
    ) -> Result<()> {
        // The step's port- and step-derived diagnostics are stale from here
        // until `leg_invariants_and_state_snapshot` commits the new step, so
        // the observation vocabulary's gated channels fail closed to NaN for
        // any read during the step.
        d.step_diagnostics_valid = false;
        // Advance the dwelling RNG on every timestep so checkpoint captures
        // reflect simulation progress.  The value is intentionally discarded;
        // stochastic components use independent sub-RNGs derived from the
        // dwelling RNG's seed via stream partitioning.
        #[cfg(debug_assertions)]
        let rng_word_pos_before = d.rng.get_word_pos();
        let _ = advance_dwelling_rng(&mut d.rng);

        #[cfg(debug_assertions)]
        {
            self.rng_consumed_this_step = d.rng.get_word_pos() > rng_word_pos_before;
        }

        #[cfg(debug_assertions)]
        if !self.rng_consumed_this_step {
            debug_assert!(false, "dwelling RNG consumed no bits this step");
        }

        // After the first step, every equipment instance must have a core
        // output entry in the environment: actors observe equipment through
        // these id-keyed entries, and a missing entry means the equipment
        // is unobservable (the no-observation sentinel) for the rest of
        // the run. Known causes this check guards against: an identity
        // refresh that failed to seed a newly entered equipment's entry,
        // and a checkpoint restore that skipped the post-restore
        // snapshot. A tolerated equipment-step failure is NOT a cause:
        // the last committed entry is retained, not dropped.
        // Unconditional in every build profile, over the ids pre-resolved
        // at refresh (no per-equipment hash lookups on the step path).
        if d.clock.current_step() > 0 {
            for (idx, &id) in d.roster.equipment_ids.iter().enumerate() {
                if !d.latest_env.equipment_core.contains_key(&id) {
                    let name = d
                        .equipment
                        .get(idx)
                        .map(|eq| eq.descriptor().name.clone())
                        .unwrap_or_default();
                    return Err(HaresError::InvalidState(format!(
                        "equipment_core missing entry for equipment '{name}' (id={id:?}) \
                         at start of step {}: every active equipment must be \
                         observable; check the identity-refresh seeding and \
                         the checkpoint-restore snapshot (tolerated step \
                         failures retain the last committed entry)",
                        d.clock.current_step(),
                    )));
                }
            }
        }

        // First step after checkpoint restore: double-check that
        // equipment_core is not accidentally empty when we expect
        // restored state. The latch reset runs in every build profile.
        if d.restored_from_checkpoint && !d.equipment.is_empty() {
            if d.latest_env.equipment_core.is_empty() {
                return Err(HaresError::InvalidState(format!(
                    "equipment_core is empty on first post-restore step {}; \
                     load_checkpoint must populate env_equipment_core",
                    d.clock.current_step(),
                )));
            }
            d.restored_from_checkpoint = false;
        }

        #[cfg(feature = "profiling")]
        {
            self.alloc_before = thread_allocations();
        }

        #[cfg(feature = "observe")]
        // The recycled slot: when the observer's ring is full, the push
        // at the end of the step would evict its oldest snapshot; the
        // take does that eviction now and hands the slot over, so the
        // step's capture writes reuse the slot's buffers in place (the
        // telemetry maps' reuse is the row's own). The taken slot's
        // scalars are rewritten at the push; a step that errors before
        // it drops the slot and leaves the ring one slot short until the
        // next push (the failed run is over; nothing reads it).
        {
            self.obs_slot = d.observer_buf.as_mut().map(|buf| buf.take_slot());
        }
        #[cfg(feature = "observe")]
        {
            self.obs_phases = self
                .obs_slot
                .as_mut()
                .map(|slot| std::mem::take(&mut slot.phases))
                .unwrap_or_default();
        }

        // Step 1: update environment at current clock state. The live zone
        // state stays in `latest_env.zones` in place: the update reads it for
        // the scheduled-space air and never copies it out and back.
        // The grid voltage the previous step resolved with: the update below
        // overwrites it with this step's. The island's formation condition
        // reads it beside the equipment state (which is likewise
        // end-of-previous-step state), so island formation takes effect with
        // the documented one-step lag: an outage's first step is a dead-bus
        // step, and the island forms on the step after. The capture is a
        // local over the environment, not checkpoint state: a checkpoint
        // carries no grid input (the same external rule as the voltage), so
        // a resumed run's step reads the grid it is restored into.
        // `load_checkpoint` reconciles `latest_env.grid.voltage_pu` with the
        // checkpointed step's resolved outage state, so this capture
        // continues that step rather than the resuming dwelling's default
        // before the next step re-resolves from the run input.
        let prior_step_outage = d.latest_env.grid.grid_outage();
        d.environment
            .update_in_place_preserving_zones_with_weather(&mut d.latest_env, &d.clock, weather)?;

        // The price pipeline's precedence rule (docs/PHYSICS_DECISIONS.md):
        // an explicitly applied price signal (the setter, the fleet's
        // `set_price_signal_all`, the HELICS price topics) is the
        // operator's hand and wins for the one step it was applied on; the
        // attached tariff evaluator is the background feed and governs
        // every step no explicit price was applied on. The marker is
        // consumed here every step, so an application overrides exactly
        // the step it landed on and the tariff resumes on the next.
        let explicit_price_applied = std::mem::take(&mut d.price_signal_applied);
        match d.tariff_evaluator.as_ref() {
            Some(evaluator) if !explicit_price_applied => {
                // The tariff feeds the import and export prices only. The
                // environment's price signal was reset by the update just
                // above, so the intensity's unchanged value is the stored
                // signal's, never the view's (which would clear it every
                // tariff step).
                d.latest_env.price_signal = PriceSignal {
                    electricity_price: Some(evaluator.current_price()),
                    export_price: Some(evaluator.current_export_price()),
                    ghg_intensity: d.price_signal.ghg_intensity,
                };
            }
            // An explicit price this step, or no tariff attached: the
            // stored signal is the price.
            Some(_) | None => d.latest_env.price_signal = d.price_signal.clone(),
        }

        // Populate electrical summary from prior step's solver results.
        d.latest_env.electrical = d.prior_electrical_summary.clone();

        // Resolve bus energization for this step. During a utility outage
        // (voltage_pu == 0.0), an island-capable source (battery with usable
        // charge, generator, discharging V2G EV) holds the buses it backs at
        // nominal voltage so loads keep running; otherwise those buses are
        // dead and every load force-offs at the control level (see
        // `GridState::bus_energized`). The formation condition reads the
        // previous step's outage (the capture above) and the source
        // availability from the equipment state, both end-of-previous-step
        // state, beside the step's own utility voltage. The two lagged terms
        // give an outage's first step the dead bus and formation the step
        // after; the step's own voltage collapses a formed island on the
        // restoration step itself. A source that declares an immediate
        // transfer skips the lag: it energizes its backed buses for
        // `1 - switchover_ms / dt` of the outage's first step instead.
        //
        // Each bus's backing source is frozen in the roster topology, so a
        // sub-bus backed by its own source islands only that component while
        // the main bus stays dead, and a whole-home source islands every
        // bus together. A bus that shares the main bus's component follows
        // the main bus rather than forming its own island.
        let utility_out = d.latest_env.grid.voltage_pu == 0.0;
        let island_formed = prior_step_outage && utility_out;
        let transfer_step = utility_out && !prior_step_outage;
        let dt_ms = d.latest_env.time_step_secs() * 1000.0;

        // The main bus: islanded on formation, or energized for the transfer
        // fraction on the outage's first step when an available main source
        // transfers immediately. The most energized available source wins.
        let mut main_energized = false;
        let mut main_fraction: f64 = 0.0;
        for &idx in d.roster.bus_topology.main_sources() {
            if !d.equipment[idx].island_source_available() {
                continue;
            }
            if island_formed {
                main_energized = true;
                main_fraction = 1.0;
                break;
            }
            if transfer_step {
                let transfer = d.equipment[idx].island_transfer();
                if transfer.is_immediate() {
                    main_energized = true;
                    main_fraction =
                        main_fraction.max(transfer.first_step_energized_fraction(dt_ms)?);
                }
            }
        }
        if utility_out {
            d.latest_env.grid.main_energized_fraction =
                if main_energized { main_fraction } else { 0.0 };
        }
        d.latest_env.grid.island_bus_voltage_pu =
            main_energized.then_some(ISLAND_BUS_NOMINAL_VOLTAGE_PU);
        d.latest_env.grid.sub_buses.clear();
        if d.roster.bus_topology.has_sub_buses() {
            // Top-down so a bypass UPS's input bus is resolved before the
            // output bus it feeds.
            for &bus in d.roster.bus_topology.buses_top_down() {
                if bus.is_main() {
                    continue;
                }
                // A bypass UPS output bus is energized by a pass-through from
                // a live input bus, or by its own island source on input
                // loss. Every other bus is energized only by its backing
                // source. A bus following the main bus stays coupled; an
                // isolated bus reads its own island voltage.
                let input = d.roster.bus_topology.bypass_input(bus);
                let input_live = input.is_some_and(|b| d.latest_env.grid.bus_energized(b));
                let input_fraction =
                    input.map_or(0.0, |b| d.latest_env.grid.bus_energized_fraction(b));
                let source = d.roster.bus_topology.backing_source(bus);
                let source_live =
                    source.is_some_and(|idx| d.equipment[idx].island_source_available());
                // The backing source's first-step transfer fraction, when it
                // transfers immediately and is available this step.
                let source_fraction = match source {
                    Some(idx) if source_live => {
                        let transfer = d.equipment[idx].island_transfer();
                        transfer
                            .is_immediate()
                            .then(|| transfer.first_step_energized_fraction(dt_ms))
                            .transpose()?
                    }
                    _ => None,
                };
                let (energized, fraction) = if island_formed {
                    let energized = input_live || source_live;
                    let fraction = if !energized {
                        0.0
                    } else if input_live {
                        input_fraction
                    } else {
                        1.0
                    };
                    (energized, fraction)
                } else if transfer_step {
                    if input_live {
                        (true, input_fraction)
                    } else if let Some(fraction) = source_fraction {
                        (true, fraction)
                    } else {
                        (false, 0.0)
                    }
                } else {
                    (false, 1.0)
                };
                // A bypass bus is isolated whenever its input is dead (the
                // switch opens) or its input is itself an isolated non-main
                // sub-bus (the pass-through inherits the upstream island, so
                // the downstream bus is coupled to that island rather than to
                // MAIN); a plain bus follows the frozen component rule. The
                // top-down walk resolves the input bus first, so its
                // `isolated_from_main` is already written. An isolated bus
                // reads its own island voltage.
                let input_isolated = input.is_some_and(|b| {
                    d.latest_env
                        .grid
                        .sub_bus(b)
                        .is_some_and(|s| s.isolated_from_main)
                });
                let isolated = utility_out
                    && match input {
                        Some(_) => !input_live || input_isolated,
                        None => !d.roster.bus_topology.follows_main(bus),
                    };
                // Insert by bus id, not by the depth order this loop walks:
                // `sub_buses` is contractually ascending by bus id (its
                // lookups binary-search it), while a bypass chain's depth
                // order can descend in id. The depth walk still resolves an
                // input bus before its output bus.
                d.latest_env.grid.set_sub_bus(hares_types::SubBusGridState {
                    bus_id: bus,
                    island_bus_voltage_pu: energized.then_some(ISLAND_BUS_NOMINAL_VOLTAGE_PU),
                    energized_fraction: fraction,
                    isolated_from_main: isolated,
                });
            }
        }

        // Step-start humidity invariant: confirm that the humidity ratio in
        // `latest_env.zones` matches the humidity solver's committed state.
        // Both are updated together at the end of each timestep by
        // `apply_humidity_update_to_zones` → `humidity_solver.resolve`, and
        // Step 1's environment update preserves the live zone state
        // byte-for-byte in place. A mismatch here indicates a zone was added
        // after solver construction without seeding its initial humidity ratio.
        #[cfg(debug_assertions)]
        for zone in &d.latest_env.zones {
            if d.is_warming_up {
                continue;
            }
            let solver_hr = d.humidity_solver.humidity_ratio(zone.id);
            if zone.humidity_ratio.is_nan() && solver_hr.is_nan() {
                continue;
            }
            debug_assert!(
                (zone.humidity_ratio - solver_hr).abs() < f64::EPSILON,
                "zone {} humidity ratio {:.6e} diverged from solver committed {:.6e} at start of step",
                zone.id.0,
                zone.humidity_ratio,
                solver_hr,
            );
        }

        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            // The recycled slot's own environment capture refilled in
            // place (a fresh capture only before the slot first
            // carries one): the three Vecs reuse their capacities.
            #[cfg(test)]
            let env_before = thread_allocations();
            match self.obs_phases.post_environment.as_mut() {
                Some(capture) => observer_capture::capture_environment_into(
                    capture,
                    &d.latest_env,
                    d.environment.weather_meta().wf_allows_leap_years,
                    d.environment.raw_mains_temp_f,
                    d.environment.obs_raw_day_of_year,
                    d.environment.obs_civil_day_of_year,
                    d.environment.obs_utc_day_of_year,
                ),
                None => {
                    self.obs_phases.post_environment = Some(observer_capture::capture_environment(
                        &d.latest_env,
                        d.environment.weather_meta().wf_allows_leap_years,
                        d.environment.raw_mains_temp_f,
                        d.environment.obs_raw_day_of_year,
                        d.environment.obs_civil_day_of_year,
                        d.environment.obs_utc_day_of_year,
                    ));
                }
            }
            #[cfg(test)]
            d.observe_allocations
                .record(env_before, ObserveAllocSite::EnvironmentCapture);
        }

        #[cfg(feature = "observe")]
        {
            self.observing = d.observer_buf.is_some();
        }

        self.dt = chrono_to_std_duration(d.clock.time_res)?;

        // Begin a new dispatch window: clear the cross-pass priority ledger so
        // that lower-priority signals queued late in the step cannot overwrite
        // higher-priority signals applied in an earlier pass.
        d.control_dispatcher.begin_step();
        d.dr_non_addressable_signals = 0;

        // Step 1a': dispatch any externally queued control signals (e.g. from
        // `apply_control_validated`) before thermal equipment `prepare_control`
        // runs. Without this, setpoint/mode overrides queued for the current
        // step would be serviced at Step 2, after the solver had prepared its
        // targets from the previous step's controls. Dispatching first lets
        // setpoint and mode overrides take effect on the same step.
        #[cfg(feature = "observe")]
        // The dispatch capture's buffers, taken from the recycled slot's
        // post-dispatch capture (its Vecs retained) or fresh: the signals
        // Vec clears once per step and every self.observing pass appends into
        // it, so the capture the snapshot carries holds every pass's
        // signals in dispatch order over the pre-pass's own conflict
        // list, exactly the merged content the per-pass-fresh-and-extend
        // shape produced, without the fresh Vecs per pass.
        {
            self.dispatch_capture_buf = self.obs_phases.post_dispatch.take().unwrap_or_default();
        }
        #[cfg(feature = "observe")]
        {
            self.dispatch_capture_buf.signals.clear();
        }
        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            #[cfg(test)]
            let dc_before = thread_allocations();
            d.dispatch_pass_observed_into(
                &mut self.dispatch_capture_buf.signals,
                Some(&mut self.dispatch_capture_buf.same_tier_conflicts),
            )?;
            #[cfg(test)]
            d.observe_allocations
                .record(dc_before, ObserveAllocSite::DispatchCaptureBuf);
        } else {
            d.dispatch_pass()?;
        }
        #[cfg(not(feature = "observe"))]
        d.dispatch_pass()?;

        Ok(())
    }
    /// The scheduled actor decisions: the occupancy gains' deposit, the
    /// thermal equipment's pre-actor `prepare_control`, the thermal
    /// solver's input preparation, and the scheduler plan's phase-ordered
    /// execution (the solver-feedback entry, then every actor's decide
    /// behind its interest filter).
    #[allow(clippy::too_many_lines)]
    fn leg_scheduled_actors(&mut self, d: &mut Dwelling) -> Result<()> {
        // Step 1b: deposit deterministic internal gains (occupancy, plug loads)
        // BEFORE prepare_inputs so the ideal solver sees them when computing
        // required HVAC capacity.
        d.apply_occupancy_gains()?;

        d.step_failed.fill(false);

        // Step 1c: thermal equipment prepare_control() resolves the current-step
        // schedule setpoints and ideal targets for the solver and actors. HVAC
        // implementations do not commit control here; their sole committing
        // update_control() runs in Step 2a after control dispatch. The default
        // hook preserves legacy non-HVAC and custom-equipment behavior. Must run
        // BEFORE solver feedback actor collects targets.
        for &idx in &d.roster.equipment_execution_order {
            if d.equipment[idx].descriptor().stage == ExecutionStage::Thermal {
                d.equipment[idx].prepare_control(&d.latest_env);
                super::check_pending_host_error(d.equipment[idx].as_mut(), &mut d.terminal_error)?;
            }
        }

        // Step 1c interlock snapshot: the pure Step 1c call preview and ideal
        // target of every indoor HVAC unit, before the committing Step 2a
        // update_control. The pipeline compares the Step 2a committed state
        // against this to trigger a rare actor-override reconciliation.
        let mut snapshot_used = 0usize;
        let mut interlock_targets = std::mem::take(&mut d.hvac_interlock_target_scratch);
        let nv_closes = d.thermal_solver.natural_ventilation_closes_on_hvac();
        // No natural-ventilation consumer means no reason to resolve the new
        // HVAC previews: on the ordinary fixed-window roster they would add
        // coil-curve and defrost work to every step without being read. Keep
        // the opt-out policy's delivery telemetry alive, but skip the work
        // only when no natural-ventilation policy exists at all.
        let nv_configured = !d.thermal_solver.config().natural_ventilation.is_empty();
        let preview_calls = nv_closes || (cfg!(feature = "observe") && nv_configured);
        let preview_control = AirflowControl {
            close_windows_for_hvac: false,
            hvac_delivery_call: false,
            actual_dehumidifier_active: None,
        };
        // On StarMesh the call preview only needs this step's open-window duct
        // context, so the solver computes it without running a full prepare.
        // ScriptF advances its checkpointed interior longwave warm starts on
        // every prepare, so it keeps the full open prepare as the exact
        // fallback below.
        let lightweight_preview_duct_flow =
            if preview_calls && d.thermal_solver.can_drop_open_preview_prepare() {
                let duct_flow_m3_s = preview_ventilation_flow(&d.equipment, &d.latest_env)?;
                let context = d.thermal_solver.preview_duct_step_context(
                    &d.ports,
                    &d.latest_env,
                    duct_flow_m3_s,
                )?;
                deliver_duct_step_context(&mut d.equipment, context);
                Some(duct_flow_m3_s)
            } else {
                None
            };
        if preview_calls && lightweight_preview_duct_flow.is_none() {
            // Dynamic-duct previews need this step's open-window airflow, not
            // the previous step's context. Prepare before the call decision;
            // a calling unit is re-prepared below with its windows closed.
            prepare_thermal_inputs_and_sync_ducts(
                &mut d.thermal_solver,
                &d.ports,
                &d.latest_env,
                &mut d.equipment,
                preview_control,
            )?;
        }
        let mut direct_call_1c = false;
        if preview_calls {
            for &idx in &d.roster.equipment_execution_order {
                if d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false) {
                    // Sequential members are ideal-capacity driven. Their
                    // window closure comes from the solver's scaled delivery
                    // evaluation, not an ordinary direct-call preview that
                    // bypasses the scaled request's 1 W delivery threshold.
                    let direct_call = d.roster.sequential_hvac.group_of(idx).is_none()
                        && d.equipment[idx].preview_hvac_call(&d.latest_env);
                    direct_call_1c |= direct_call;
                    let ideal_target = d.equipment[idx].ideal_target();
                    let ideal_band_targets = d.equipment[idx].ideal_band_targets();
                    let multi_target = d.equipment[idx].has_multiple_ideal_targets();
                    interlock_targets.clear();
                    if multi_target {
                        d.equipment[idx].ideal_targets(&mut interlock_targets);
                    }
                    if snapshot_used < d.hvac_interlock_snapshot.len() {
                        let snap = &mut d.hvac_interlock_snapshot[snapshot_used];
                        snap.idx = idx;
                        snap.direct_call = direct_call;
                        snap.committed_mode_active = false;
                        snap.ideal_target = ideal_target;
                        snap.ideal_band_targets = ideal_band_targets;
                        snap.ideal_targets.clear();
                        if multi_target {
                            snap.ideal_targets.extend_from_slice(&interlock_targets);
                        }
                    } else {
                        let ideal_targets = if multi_target {
                            interlock_targets.clone()
                        } else {
                            Vec::new()
                        };
                        d.hvac_interlock_snapshot.push(HvacInterlockSnapshot {
                            idx,
                            direct_call,
                            committed_mode_active: false,
                            ideal_target,
                            ideal_band_targets,
                            ideal_targets,
                        });
                    }
                    snapshot_used += 1;
                }
            }
        }
        d.hvac_interlock_snapshot.truncate(snapshot_used);
        d.hvac_interlock_target_scratch = interlock_targets;

        // Step 1d: build current-step inputs with all non-HVAC gains already on
        // ports. The predictive interlock bit closes operable windows when an
        // indoor HVAC unit is already calling, so the ideal-capacity solve is
        // sized against the closed-window airflow. The delivery-call bit feeds
        // the observe telemetry only and never the physics.
        let close_windows = nv_closes && direct_call_1c;
        d.step_close_windows_for_hvac = close_windows;
        d.step_hvac_delivery_call = direct_call_1c;
        let commit_control = AirflowControl {
            close_windows_for_hvac: close_windows,
            hvac_delivery_call: direct_call_1c,
            actual_dehumidifier_active: None,
        };
        if let Some(duct_flow_m3_s) = lightweight_preview_duct_flow {
            // The single committing prepare owns every piece of solver state
            // for this step; the lightweight preview only delivered the
            // context the call decision read. Both calling and idle steps
            // deliver the committing prepare's final context.
            d.thermal_solver
                .prepare_inputs_with_control_and_duct_flow_deferring_projection(
                    &d.ports,
                    &d.latest_env,
                    commit_control,
                    duct_flow_m3_s,
                )?;
            deliver_duct_step_context(
                &mut d.equipment,
                d.thermal_solver.last_prepared_duct_step_context(),
            );
        } else if !preview_calls || direct_call_1c {
            prepare_thermal_inputs_and_sync_ducts(
                &mut d.thermal_solver,
                &d.ports,
                &d.latest_env,
                &mut d.equipment,
                commit_control,
            )?;
        }

        // Steps 1e to 1f: phase-ordered actor execution driven by the scheduler's
        // plan (explicit phase registration, within-phase priority ordering),
        // rebuilt below only when a registration changed.
        #[cfg(feature = "observe")]
        {
            self.scheduled_phases = Vec::new();
        }
        #[cfg(feature = "observe")]
        {
            self.actor_skips = 0;
        }
        #[cfg(feature = "observe")]
        {
            self.actor_calls = 0;
        }
        #[cfg(feature = "observe")]
        {
            self.actor_error_count = 0;
        }
        #[cfg(debug_assertions)]
        {
            // The step's executed-actor set, the dwelling's persistent
            // debug scratch: cleared per step, so a debug build's
            // steady state allocates nothing for it either.
            d.executed_actors_scratch.clear();
        }

        d.actor_dispatch_buf.clear();
        for entry in d.scheduler.build() {
            // The scheduler loop interleaves `ideal_capacity` and `actors`
            // spans in plan order: each entry closes the previous span and
            // opens its own phase. An `ActorDecide` entry's span (the
            // interest filter, `decide()` and the health check) is routed
            // to that actor's slot in `actor_timings` when it closes, so
            // the per-actor totals sum to the `actors` phase exactly.
            #[cfg(feature = "profiling")]
            match entry.phase {
                ExecutionPhase::SolverFeedback => self.phase_clock.enter_plan_entry(
                    &mut d.profiling,
                    &mut d.actor_timings,
                    ProfilePhase::IdealCapacity,
                    None,
                ),
                ExecutionPhase::ActorDecide => self.phase_clock.enter_plan_entry(
                    &mut d.profiling,
                    &mut d.actor_timings,
                    ProfilePhase::Actors,
                    Some(
                        entry
                            .slot
                            .expect("ActorDecide plan entries must carry a slot")
                            .0,
                    ),
                ),
            }
            match entry.phase {
                ExecutionPhase::SolverFeedback => {
                    // The phase label feeds only the self.observing path's
                    // debug line (compiled out in release): a step whose
                    // observer is never enabled pays nothing for it.
                    #[cfg(feature = "observe")]
                    if self.observing {
                        self.scheduled_phases.push("SolverFeedback".to_string());
                    }

                    // Step 1e: collect ideal targets and solve capacities.
                    // When the predictive interlock already closed the windows
                    // the early solve runs before dispatch so the Step 1f
                    // solver-feedback decision can drive the Step 2a preview
                    // re-evaluation; otherwise the solve is deferred to the
                    // pre-thermal refresh so it runs once against the current
                    // non-HVAC ports. The refresh also owns the open-window
                    // delivery latch, so it can close the windows and re-solve
                    // before thermal delivery.
                    let interlock_consumes_solve = nv_closes && close_windows;
                    if interlock_consumes_solve {
                        d.solver_feedback_actor
                            .collect_and_solve(&d.equipment, &mut d.thermal_solver)?;
                    }
                    self.ideal_capacity_solve_deferred = !interlock_consumes_solve;
                    // Step 1f: decide and queue solver feedback signals. The
                    // open-window delivery latch lives in the pre-thermal
                    // refresh, after the deferred solve has read the current
                    // non-HVAC ports.
                    d.solver_feedback_actor
                        .decide(&d.latest_env, &mut d.actor_dispatch_buf);
                    for req in d.actor_dispatch_buf.drain(..) {
                        // The same indoor-HVAC tracking gate Step 2a's
                        // dispatch leg recomputes: outside it, no window
                        // interlock depends on the call previews.
                        self.solver_feedback_touched_indoor_hvac |= preview_calls
                            && request_targets_indoor_hvac(
                                &d.equipment,
                                &d.roster.is_indoor_hvac,
                                &req,
                            );
                        d.control_dispatcher.queue(req);
                    }
                }
                ExecutionPhase::ActorDecide => {
                    let idx = entry
                        .slot
                        .expect("ActorDecide plan entries must carry a slot")
                        .0;

                    let interests = d.actors[idx].interests();
                    let filter = InterestFilterState {
                        prev_zone_temps: &d.prev_zone_temps,
                        prior_zone_temps: &d.prior_zone_temps,
                        prev_price_signal: &d.prev_price_signal,
                        prev_equipment_modes: &d.prev_equipment_modes,
                        equipment_id_by_name: &d.equipment_id_by_name,
                        equipment: &d.equipment,
                    };
                    let should_call = interests.is_empty()
                        || interests.iter().any(|interest| {
                            Dwelling::interest_triggered(interest, &d.latest_env, &filter)
                        });

                    #[cfg(feature = "observe")]
                    if should_call {
                        self.actor_calls += 1;
                    } else {
                        self.actor_skips += 1;
                    }

                    if should_call {
                        // The actor label feeds only the self.observing
                        // path's debug line (compiled out in release):
                        // a step whose observer is never enabled pays
                        // nothing for it.
                        #[cfg(feature = "observe")]
                        if self.observing {
                            self.scheduled_phases
                                .push(format!("ActorDecide({})", entry.name));
                        }
                        #[cfg(debug_assertions)]
                        {
                            d.executed_actors_scratch.insert(idx);
                        }

                        // The open `Actors` span (this entry's whole
                        // scheduler time, closed at the next phase
                        // boundary) counts a `decide()` call. No extra
                        // `Instant` read: the span's difference is the
                        // phase clock's own.
                        #[cfg(feature = "profiling")]
                        self.phase_clock.mark_open_actor_called();

                        let emitted_from = d.actor_dispatch_buf.len();
                        d.actors[idx].decide(&d.latest_env, &mut d.actor_dispatch_buf);
                        crate::actor::check_declared_signals(
                            d.actors[idx].as_ref(),
                            &d.actor_dispatch_buf[emitted_from..],
                        )?;

                        if !d.actors[idx].healthy() {
                            #[cfg(feature = "observe")]
                            {
                                self.actor_error_count += 1;
                            }
                            tracing::error!(
                                actor = %d.actors[idx].name(),
                                "actor is unhealthy after decide() — dispatch output may be compromised"
                            );
                        }
                    }
                }
            }
        }

        Ok(())
    }
    /// Dispatch and derived control: the decide buffer's drain, the
    /// every-step actor and post-decide health checks, Step 2's dispatch
    /// pass, Step 2b's derived-signal cascade, and Step 2a's thermal
    /// re-`update_control` under the reopened `control` span.
    #[allow(clippy::too_many_lines)]
    fn leg_dispatch_and_derived(&mut self, d: &mut Dwelling) -> Result<()> {
        // Solver-feedback requests were drained in Step 1f. What remains is
        // actor output, whose indoor-HVAC targets can invalidate the earlier
        // ideal-only closure without changing a mode or target.
        let track_indoor_hvac_controls = d.thermal_solver.natural_ventilation_closes_on_hvac()
            || (cfg!(feature = "observe")
                && !d.thermal_solver.config().natural_ventilation.is_empty());
        let mut actor_touched_indoor_hvac = track_indoor_hvac_controls
            && d.actor_dispatch_buf.iter().any(|request| {
                request_targets_indoor_hvac(&d.equipment, &d.roster.is_indoor_hvac, request)
            });

        // Drain dispatch from all ActorDecide entries.
        for req in d.actor_dispatch_buf.drain(..) {
            d.control_dispatcher.queue(req);
        }

        #[cfg(debug_assertions)]
        {
            for (i, actor) in d.actors.iter().enumerate() {
                let interests = actor.interests();
                let is_every_step = interests.is_empty()
                    || interests
                        .iter()
                        .any(|i| matches!(i, ActorInterest::EveryStep));
                let registered = d
                    .scheduler
                    .plan()
                    .iter()
                    .any(|e| e.slot == Some(crate::scheduler::ActorSlot(i)));
                if registered && is_every_step {
                    debug_assert!(
                        d.executed_actors_scratch.contains(&i),
                        "EveryStep actor '{}' (index {}) was not called during ActorDecide phase",
                        actor.name(),
                        i,
                    );
                }
            }
        }

        // Actor health after the decide phase: an unhealthy actor indicates a
        // swallowed error (Python exception or invalid return type) at the
        // decide() call site: input-triggerable enforcement, so it fails the
        // step in every build profile (the decide site's unconditional
        // tracing::error! already logged it).
        for (i, actor) in d.actors.iter().enumerate() {
            if !actor.healthy() {
                let cause = actor.health_detail().unwrap_or("no cause reported");
                return Err(HaresError::Dwelling(format!(
                    "actor '{}' (index {}) is unhealthy after the ActorDecide phase: \
                     {cause}; dispatch output may be compromised",
                    actor.name(),
                    i
                )));
            }
        }

        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            tracing::debug!(
                phase_count = self.scheduled_phases.len(),
                phases = ?self.scheduled_phases,
                "scheduler phases executed"
            );
        }

        // Step 2: dispatch all actor-generated control signals. The priority
        // ledger from the pre-thermal-FSM pass is preserved so that a
        // lower-priority actor signal cannot overwrite a higher-priority
        // external signal already applied.
        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            // The post-decide pass's conflicts record to the scan's own
            // scratch (`None`): the merged capture keeps the pre-pass's,
            // exactly as the old merge did. The pass appends into the
            // same signals buffer, and the merged capture moves into the
            // phase only after the derived-signal loop below has
            // appended too.
            #[cfg(test)]
            let dc_before = thread_allocations();
            d.dispatch_pass_observed_into(&mut self.dispatch_capture_buf.signals, None)?;
            #[cfg(test)]
            d.observe_allocations
                .record(dc_before, ObserveAllocSite::DispatchCaptureBuf);
        } else {
            d.dispatch_pass()?;
        }
        #[cfg(not(feature = "observe"))]
        d.dispatch_pass()?;

        // Step 2b: collect and dispatch derived control signals from equipment
        // that translate one signal into others (e.g. ProtocolBridge converting
        // a ProtocolNative payload into standard ControlSignal variants).
        //
        // This runs AFTER the actor dispatch pass (Step 2) and BEFORE thermal
        // re-update (Step 2a) so that translated setpoints, mode overrides, and
        // power targets take effect on the CURRENT timestep.
        //
        // A bounded loop (max 3 iterations) handles cascades: a derived signal
        // dispatched to a second ProtocolBridge could produce further derived
        // signals. In practice one iteration suffices because bridges emit
        // standard signals, not ProtocolNative.
        const MAX_DERIVED_ITERATIONS: u32 = 3;
        let mut protocol_native_checked = false;
        for _iteration in 0..MAX_DERIVED_ITERATIONS {
            let mut derived: Vec<DispatchRequest> = Vec::new();
            for eq in d.equipment.iter_mut() {
                for (target_name, signal) in eq.drain_command_signals() {
                    derived.push(DispatchRequest {
                        target: DispatchTarget::ByName(target_name.into()),
                        signal,
                        // Protocol-bridge-translated signals are equipment-internal
                        // commands that should take precedence over schedule-tier
                        // operations but not override grid-level DR signals.
                        priority: PriorityTier::UserOverride,
                    });
                }
            }
            if derived.is_empty() {
                break;
            }
            if !protocol_native_checked {
                protocol_native_checked = true;
                let capabilities: Vec<ControlCapabilities> = d
                    .equipment
                    .iter()
                    .map(|e| e.descriptor().control_capabilities)
                    .collect();
                d.invariant_checker
                    .check_protocol_native_registration(&capabilities)?;
            }
            for req in derived {
                actor_touched_indoor_hvac |= track_indoor_hvac_controls
                    && request_targets_indoor_hvac(&d.equipment, &d.roster.is_indoor_hvac, &req);
                d.control_dispatcher.queue(req);
            }
            #[cfg(feature = "observe")]
            if d.observer_buf.is_some() {
                d.dispatch_pass_observed_into(&mut self.dispatch_capture_buf.signals, None)?;
            } else {
                d.dispatch_pass()?;
            }
            #[cfg(not(feature = "observe"))]
            d.dispatch_pass()?;
        }

        // End of the `dispatch` phase (Steps 2 and 2b); Step 2a re-runs
        // `update_control`, the second span of the `control` phase.
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Control);

        // Step 2a: re-run update_control for thermal equipment after control
        // dispatch so ThermalSetpoint / ModeOverride / DR signals take effect
        // on the current timestep, not one step later. This is the step's sole
        // committing control call. The committed indoor-HVAC call and ideal
        // target are compared against the Step 1c snapshot to trigger the
        // conditional reconciliation below.
        let direct_call_1c = d.hvac_interlock_snapshot.iter().any(|s| s.direct_call);
        let mut direct_call_2a = false;
        let mut any_ideal_target_changed = false;
        let mut interlock_targets = std::mem::take(&mut d.hvac_interlock_target_scratch);
        for &idx in &d.roster.equipment_execution_order {
            if d.equipment[idx].descriptor().stage == ExecutionStage::Thermal {
                let mode = d.equipment[idx].update_control(&d.latest_env);
                super::check_pending_host_error(d.equipment[idx].as_mut(), &mut d.terminal_error)?;
                if d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false)
                    && let Some(snap) = d.hvac_interlock_snapshot.iter_mut().find(|s| s.idx == idx)
                {
                    let mode_active = mode != OperatingMode::Off && mode != OperatingMode::Standby;
                    // An unchanged ordinary call already has the Step 1c
                    // preview. Re-evaluate only a newly active unit, an
                    // actor-touched step, or a step whose arrived
                    // solver-feedback request can hold the confirmed call
                    // off, where committed suppression can change the
                    // answer.
                    let call_already_confirmed = !actor_touched_indoor_hvac
                        && !self.solver_feedback_touched_indoor_hvac
                        && snap.direct_call;
                    let unit_direct_call = d.roster.sequential_hvac.group_of(idx).is_none()
                        && mode_active
                        && (call_already_confirmed
                            || d.equipment[idx].preview_hvac_call(&d.latest_env));
                    if unit_direct_call {
                        direct_call_2a = true;
                    }
                    let target_2a = d.equipment[idx].ideal_target();
                    let band_2a = d.equipment[idx].ideal_band_targets();
                    let multi_target = d.equipment[idx].has_multiple_ideal_targets();
                    interlock_targets.clear();
                    if multi_target {
                        d.equipment[idx].ideal_targets(&mut interlock_targets);
                    }
                    if snap.ideal_target != target_2a
                        || snap.ideal_band_targets != band_2a
                        || (multi_target
                            && snap.ideal_targets.as_slice() != interlock_targets.as_slice())
                    {
                        any_ideal_target_changed = true;
                    }
                    snap.committed_mode_active = mode_active;
                    snap.direct_call = unit_direct_call;
                    snap.ideal_target = target_2a;
                    snap.ideal_band_targets = band_2a;
                    snap.ideal_targets.clear();
                    if multi_target {
                        snap.ideal_targets.extend_from_slice(&interlock_targets);
                    }
                }
            }
        }
        d.hvac_interlock_target_scratch = interlock_targets;

        // Step 2c: conditional actor-override reconciliation. An actor
        // (Step 2/2b) can force an indoor HVAC unit on or off, or shift its
        // ideal target, after the Step 1d/1e window decision. A changed
        // committed call or target, or an actor touch that can invalidate an
        // ideal-only closure, re-resolves the window state and ideal solve
        // under the corrected state without a second `update_control`.
        let nv_closes = d.thermal_solver.natural_ventilation_closes_on_hvac();
        if nv_closes
            && (direct_call_2a != direct_call_1c
                || any_ideal_target_changed
                || actor_touched_indoor_hvac)
        {
            self.reconcile_indoor_hvac_interlock(
                d,
                direct_call_2a,
                any_ideal_target_changed,
                actor_touched_indoor_hvac,
                InterlockDispatchCapture::PostDispatch,
            )?;
        }

        // The dispatch capture moves into the phase here: every pass this
        // step took (including any Step 2c reconciliation) has appended, so
        // the capture is the merged one.
        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            self.obs_phases.post_dispatch = Some(std::mem::take(&mut self.dispatch_capture_buf));
        }

        Ok(())
    }

    /// Refresh the thermal solver's prepared non-HVAC port background to the
    /// exact current ports after non-HVAC equipment has stepped, apply the
    /// caller's late-delta policy, and re-solve and re-dispatch ideal
    /// capacities when the initial solve was deferred or the background changed.
    /// The deferred path also owns the open-window delivery latch, closing the
    /// windows and re-solving once when the refreshed solve can deliver.
    ///
    /// The legacy pipeline calls this at the start of the thermal leg with
    /// `LegacyRetainLateDelta`, retaining the previous step's thermal-stage
    /// non-HVAC late estimate. The coordinated pipeline calls it once before
    /// the first thermal entry in its ordinary-loads pass (or at the end of
    /// that pass when no thermal entry ran) with `CoordinatedClearLateDelta`,
    /// clearing deferred source and storage late gains. Sequential HVAC groups
    /// then solve live against the refreshed background.
    // Keep the refresh bookkeeping out of the inlined step body.
    #[inline(never)]
    fn refresh_pre_thermal_ports_and_ideal_capacities(
        &mut self,
        d: &mut Dwelling,
        mode: PreThermalRefreshMode,
    ) -> Result<()> {
        let changed = match mode {
            PreThermalRefreshMode::LegacyRetainLateDelta => d
                .thermal_solver
                .refresh_prepared_port_inputs_retaining_late_delta(&d.ports, &d.latest_env)?,
            PreThermalRefreshMode::CoordinatedClearLateDelta => d
                .thermal_solver
                .refresh_prepared_port_inputs(&d.ports, &d.latest_env)?,
        };
        let nv_closes = d.thermal_solver.natural_ventilation_closes_on_hvac();
        if !changed && nv_closes && !self.ideal_capacity_solve_deferred {
            return Ok(());
        }
        d.solver_feedback_actor
            .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
        // One-way open-window delivery latch: when the refreshed solve
        // produces natural-ventilation flow and an ideal unit will deliver,
        // close the windows once and re-solve. The latch never re-opens on
        // the same step if the closed solve drops to zero, which would
        // oscillate.
        if (changed || self.ideal_capacity_solve_deferred)
            && nv_closes
            && !d.step_close_windows_for_hvac
            && d.thermal_solver.last_prepared_natural_vent_flow_m3_s() > 0.0
            && d.solver_feedback_actor.any_indoor_hvac_will_deliver(
                &d.equipment,
                &d.latest_env,
                &d.roster.is_indoor_hvac,
            )
        {
            d.step_close_windows_for_hvac = true;
            d.step_hvac_delivery_call = true;
            prepare_thermal_inputs_and_sync_ducts(
                &mut d.thermal_solver,
                &d.ports,
                &d.latest_env,
                &mut d.equipment,
                AirflowControl {
                    close_windows_for_hvac: true,
                    hvac_delivery_call: true,
                    actual_dehumidifier_active: None,
                },
            )?;
            d.solver_feedback_actor
                .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
        }
        d.actor_dispatch_buf.clear();
        d.solver_feedback_actor
            .decide_ideal_capacities_only(&mut d.actor_dispatch_buf);
        if !d.actor_dispatch_buf.is_empty() {
            #[cfg(feature = "observe")]
            if d.observer_buf.is_some() {
                for req in d.actor_dispatch_buf.drain(..) {
                    d.control_dispatcher.queue(req);
                }
                let signals = &mut self
                    .obs_phases
                    .post_dispatch
                    .as_mut()
                    .expect("the observed dispatch phase is captured before thermal equipment")
                    .signals;
                d.dispatch_ideal_reconciliation_pass_observed_into(signals)?;
            } else {
                d.dispatch_ideal_reconciliation_batch()?;
            }
            #[cfg(not(feature = "observe"))]
            d.dispatch_ideal_reconciliation_batch()?;
            for &idx in &d.roster.equipment_execution_order {
                if d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false) {
                    d.equipment[idx].refresh_ideal_capacity_staging(&d.latest_env);
                }
            }
        }
        Ok(())
    }

    /// Reconcile operable-window interlock and ideal-capacity sizing after
    /// actor controls change an indoor HVAC unit (Step 2c or PV-time actor
    /// re-evaluation), without calling `update_control` a second time.
    ///
    /// Returns `true` when ideal capacities were re-dispatched and staging
    /// refreshed.
    fn reconcile_indoor_hvac_interlock(
        &mut self,
        d: &mut Dwelling,
        direct_call_now: bool,
        any_ideal_target_changed: bool,
        actor_touched_indoor_hvac: bool,
        capture: InterlockDispatchCapture,
    ) -> Result<bool> {
        let close_windows = d.step_close_windows_for_hvac;
        // The last prepare's window state: the Step 1d/1e (or Step 2c)
        // decision. The reconciliation re-prepares only when the final state
        // differs.
        let mut prepared_close = close_windows;
        let mut final_close = direct_call_now;
        let mut need_redispatch = false;
        if !final_close && close_windows {
            // An actor forced the only calling unit off: evaluate the open
            // solve to see whether an ideal-only unit still delivers.
            prepare_thermal_inputs_and_sync_ducts(
                &mut d.thermal_solver,
                &d.ports,
                &d.latest_env,
                &mut d.equipment,
                AirflowControl {
                    close_windows_for_hvac: false,
                    hvac_delivery_call: false,
                    actual_dehumidifier_active: None,
                },
            )?;
            prepared_close = false;
            d.solver_feedback_actor
                .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
            need_redispatch = true;
            if d.solver_feedback_actor.any_indoor_hvac_will_deliver(
                &d.equipment,
                &d.latest_env,
                &d.roster.is_indoor_hvac,
            ) {
                final_close = true;
            }
        }
        if !final_close && !close_windows && actor_touched_indoor_hvac && !any_ideal_target_changed
        {
            // An actor can enable ideal-only delivery without changing the
            // target, for example by restoring a nonzero load fraction in
            // the thermostat's deadband. Re-read the open solve under the
            // committed control before deciding to leave the windows open.
            d.solver_feedback_actor
                .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
            need_redispatch = true;
            if d.solver_feedback_actor.any_indoor_hvac_will_deliver(
                &d.equipment,
                &d.latest_env,
                &d.roster.is_indoor_hvac,
            ) {
                final_close = true;
            }
        }
        if final_close != prepared_close || any_ideal_target_changed {
            // The final state or the ideal target changed: size the ideal
            // solve against the corrected window state.
            prepare_thermal_inputs_and_sync_ducts(
                &mut d.thermal_solver,
                &d.ports,
                &d.latest_env,
                &mut d.equipment,
                AirflowControl {
                    close_windows_for_hvac: final_close,
                    hvac_delivery_call: final_close,
                    actual_dehumidifier_active: None,
                },
            )?;
            d.solver_feedback_actor
                .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
            need_redispatch = true;
            // A target change can create ideal-only delivery while the
            // committed thermostat remains in its deadband. As in Step
            // 1e, latch that delivery closed and re-solve once; never
            // dispatch the positive open-window request unchanged.
            if !final_close
                && any_ideal_target_changed
                && d.solver_feedback_actor.any_indoor_hvac_will_deliver(
                    &d.equipment,
                    &d.latest_env,
                    &d.roster.is_indoor_hvac,
                )
            {
                final_close = true;
                prepare_thermal_inputs_and_sync_ducts(
                    &mut d.thermal_solver,
                    &d.ports,
                    &d.latest_env,
                    &mut d.equipment,
                    AirflowControl {
                        close_windows_for_hvac: true,
                        hvac_delivery_call: true,
                        actual_dehumidifier_active: None,
                    },
                )?;
                d.solver_feedback_actor
                    .collect_ideal_capacities_only(&d.equipment, &mut d.thermal_solver)?;
            }
        }
        if need_redispatch {
            // Read the delivery decision before draining the pending
            // capacities: the final window state and ideal solve decide
            // whether any indoor unit actually delivers this step.
            let final_ideal_delivery = d.solver_feedback_actor.any_indoor_hvac_will_deliver(
                &d.equipment,
                &d.latest_env,
                &d.roster.is_indoor_hvac,
            );
            d.step_hvac_delivery_call = final_close || final_ideal_delivery;
            d.actor_dispatch_buf.clear();
            d.solver_feedback_actor
                .decide_ideal_capacities_only(&mut d.actor_dispatch_buf);
            for req in d.actor_dispatch_buf.drain(..) {
                d.control_dispatcher.queue(req);
            }
            #[cfg(feature = "observe")]
            if capture == InterlockDispatchCapture::PostDispatch && d.observer_buf.is_some() {
                d.dispatch_ideal_reconciliation_pass_observed_into(
                    &mut self.dispatch_capture_buf.signals,
                )?;
            } else {
                d.dispatch_ideal_reconciliation_pass()?;
            }
            #[cfg(not(feature = "observe"))]
            {
                let _ = capture;
                d.dispatch_ideal_reconciliation_pass()?;
            }
            for &idx in &d.roster.equipment_execution_order {
                if d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false) {
                    d.equipment[idx].refresh_ideal_capacity_staging(&d.latest_env);
                }
            }
        }
        d.step_close_windows_for_hvac = final_close;
        Ok(need_redispatch)
    }
    /// Steps one equipment with the observer-capture and rollback contract
    /// every pipeline phase shares: the pre-step port capture, the optional
    /// `update_control` (the thermal phase already ran it in the
    /// scheduled-actor leg), the rollback snapshot, the step with its
    /// validation, the stage-rank push, and the post-step observation.
    /// `bucket` selects the observer list (the non-thermal phases versus the
    /// thermal phase).
    fn step_equipment_observed(
        &mut self,
        d: &mut Dwelling,
        idx: usize,
        call_update_control: bool,
        #[cfg(feature = "observe")] bucket: ObserverBucket,
    ) -> Result<()> {
        #[cfg(feature = "observe")]
        #[cfg(test)]
        let pp_before = thread_allocations();
        #[cfg(feature = "observe")]
        let pre_ports = if self.observing {
            // The recycled path writes the pre-step capture straight into
            // the recycled observation's own port Vecs (the capture must
            // precede the step); a fresh observation (a roster growth)
            // builds its own capture to move in.
            let (obs, used) = self.observer_lists_mut(bucket);
            if *used < obs.len() {
                observer_capture::capture_ports_into(
                    &mut obs[*used].pre_step_ports,
                    &d.port_snapshot_buf,
                );
                None
            } else {
                Some(observer_capture::capture_ports(&d.port_snapshot_buf))
            }
        } else {
            None
        };
        #[cfg(feature = "observe")]
        #[cfg(test)]
        d.observe_allocations
            .record(pp_before, ObserveAllocSite::EquipmentPrePorts);

        if call_update_control {
            let _ = d.equipment[idx].update_control(&d.latest_env);
            super::check_pending_host_error(d.equipment[idx].as_mut(), &mut d.terminal_error)?;
        }
        if d.step_validation_enabled {
            match d.roster.equipment_step_caches[idx].port_scope() {
                Some(scope) => d.rollback_ports.copy_scope_from(&d.ports, scope),
                None => d.rollback_ports.copy_into(&d.ports),
            }
        }
        // Snapshot the shared electrical bus so the post-step delta is
        // exactly this equipment's contribution (ElectricalAccumulator is
        // Copy). The premise totals fold in every sub-bus, so an equipment
        // on a sub-bus contributes to the snapshot too.
        let pre_electrical = d.ports.electrical_totals();
        let pre_state_energy_j = d.equipment[idx].stored_energy_j();
        if let Err(err) = d.equipment[idx].step(&d.latest_env, self.dt, &mut d.ports) {
            // A failed or rolled-back cooler must never suppress its paired
            // heater's crankcase draw on the next step.
            clear_companion_compressor_rtf(d, idx);
            // A bypass rating breach or prohibited discharge command is a
            // fail-closed UPS contract violation, not a recoverable equipment
            // failure. Preserve its typed cause instead of tolerating it or
            // letting a later invariant mask it.
            let bypass_control_rejection =
                d.equipment[idx].bypass_mode() && matches!(&err, HaresError::Control(_));
            if bypass_control_rejection
                || matches!(
                    &err,
                    HaresError::InvariantViolation { check_name, .. }
                        if check_name.starts_with("pass_through_limit")
                )
            {
                return Err(err);
            }
            if matches!(err, HaresError::HostEquipment { .. }) {
                // A host equipment's failure is fail-closed: roll back the
                // partial port writes, latch the run's end, and return
                // immediately, bypassing the built-in step-failure budget.
                d.record_host_equipment_failure(idx, &err, pre_state_energy_j);
                return Err(err);
            }
            d.record_equipment_step_failure(idx, err, pre_state_energy_j)?;
        } else {
            if d.step_validation_enabled {
                if let Err(err) = d.validate_equipment_contract(idx) {
                    clear_companion_compressor_rtf(d, idx);
                    return Err(d.classify_step_validation_error(idx, err, pre_state_energy_j));
                }
                if let Err(err) = validate_port_core_electrical_consistency(
                    d.equipment[idx].descriptor(),
                    d.equipment[idx].core_output(),
                    pre_electrical,
                    &d.ports.electrical_totals(),
                ) {
                    clear_companion_compressor_rtf(d, idx);
                    return Err(d.classify_step_validation_error(idx, err, pre_state_energy_j));
                }
                if let Err(err) = d.verify_equipment_thermal_consistency(idx) {
                    clear_companion_compressor_rtf(d, idx);
                    return Err(d.classify_step_validation_error(idx, err, pre_state_energy_j));
                }
                if let Err(err) = d.verify_per_zone_thermal_consistency(idx) {
                    clear_companion_compressor_rtf(d, idx);
                    return Err(d.classify_step_validation_error(idx, err, pre_state_energy_j));
                }
            }
            forward_companion_compressor_rtf(d, idx);
            d.record_equipment_step_success(idx);
            let stage = d.equipment[idx].descriptor().stage;
            d.stepped_stage_ranks.push(stage_rank(stage));
        }

        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                stage = ?d.equipment[idx].descriptor().stage,
                equipment = %d.equipment[idx].descriptor().name,
                "equipment step executed"
            );
            if self.observing {
                let contribution = observer_capture::diff_ports(&d.port_snapshot_buf, &d.ports);
                let (obs, used) = self.observer_lists_mut(bucket);
                if *used < obs.len() {
                    observer_capture::capture_single_equipment_into(
                        &mut obs[*used],
                        d.equipment[idx].as_ref(),
                        contribution,
                        None,
                    );
                } else {
                    obs.push(observer_capture::capture_single_equipment(
                        d.equipment[idx].as_ref(),
                        contribution,
                        pre_ports.expect("a fresh observation carries its pre-step capture"),
                    ));
                }
                *used += 1;
                #[cfg(test)]
                let ps_before = thread_allocations();
                d.port_snapshot_buf.copy_into(&d.ports);
                #[cfg(test)]
                d.observe_allocations
                    .record(ps_before, ObserveAllocSite::PortSnapshotBuf);
            }
        }

        Ok(())
    }

    #[cfg(feature = "observe")]
    fn observer_lists_mut(
        &mut self,
        bucket: ObserverBucket,
    ) -> (&mut Vec<EquipmentObservation>, &mut usize) {
        match bucket {
            ObserverBucket::Nonthermal => (&mut self.nonthermal_obs, &mut self.nonthermal_obs_used),
            ObserverBucket::Thermal => (&mut self.thermal_obs, &mut self.thermal_obs_used),
        }
    }

    /// The shared equipment-phase setup: seed the observer capture lists
    /// from the recycled slot, take the pre-step port snapshot, and clear
    /// the stage-rank scratch. Both equipment branches (legacy and
    /// coordinated) begin here so they share one observer/rollback
    /// contract.
    fn begin_equipment_phase(&mut self, d: &mut Dwelling) {
        #[cfg(feature = "observe")]
        // The per-equipment observation lists, seeded from the recycled
        // slot's own phase captures: each element's telemetry map and
        // buffers are reused in place (the row's clone_from site) while
        // the equipment count matches, and a roster change falls back to
        // fresh captures beyond the recycled elements. The used counters
        // track this step's processed equipment per list; the stale tail
        // (a roster shrink) truncates before the phase capture. The
        // phase captures' own port snapshots are kept beside the lists:
        // their Vecs are the recycled buffers the assembly refills.
        {
            let (thermal_obs_recycled, thermal_phase_ports_recycled): (
                Vec<EquipmentObservation>,
                PortsCapture,
            ) = match self.obs_phases.post_thermal_equipment.take() {
                Some(capture) => (capture.equipment, capture.ports),
                None => (Vec::new(), PortsCapture::default()),
            };
            self.thermal_obs = thermal_obs_recycled;
            self.thermal_phase_ports = thermal_phase_ports_recycled;
        }
        #[cfg(feature = "observe")]
        {
            let (nonthermal_obs_recycled, nonthermal_phase_ports_recycled): (
                Vec<EquipmentObservation>,
                PortsCapture,
            ) = match self.obs_phases.post_nonthermal_equipment.take() {
                Some(capture) => (capture.equipment, capture.ports),
                None => (Vec::new(), PortsCapture::default()),
            };
            self.nonthermal_obs = nonthermal_obs_recycled;
            self.nonthermal_phase_ports = nonthermal_phase_ports_recycled;
            self.thermal_obs_used = 0;
            self.nonthermal_obs_used = 0;
        }
        #[cfg(feature = "observe")]
        // The pre-step port snapshot: the persistent buffer's in-place
        // fill. The first observed step allocates the buffer's Vecs;
        // every step after reuses them, and the re-writes after each
        // equipment's step keep the buffer current for the next
        // equipment's diff (the fresh `PortSlots` clone per step and the
        // fresh clone after every equipment are gone).
        if self.observing {
            #[cfg(test)]
            let ps_before = thread_allocations();
            d.port_snapshot_buf.copy_into(&d.ports);
            #[cfg(test)]
            d.observe_allocations
                .record(ps_before, ObserveAllocSite::PortSnapshotBuf);
        }

        // Runtime stage-rank tracking: records the actual step execution
        // sequence so the invariant checker validates real loop ordering,
        // not just the static sort of equipment_execution_order.
        //
        // The scratch persists across steps (the dwelling's
        // `stepped_stage_ranks` field) and is re-derived from scratch
        // every step: this clear is the only place that empties it and
        // the equipment step sites are the only places that fill it, so the
        // legacy branch's stage-ordering check reads this step's ranks and
        // nothing else. That is also why no equipment-
        // or state-mutation point needs to clear it: a stale rank cannot
        // cross a step boundary, a roster change (`install_roster_caches`
        // never reads or restores the buffer; the next step clears it
        // before the first push), or a checkpoint restore (the restore
        // never rebuilds the roster and the buffer is not checkpoint
        // state). The field's doc carries the full invalidation proof.
        #[cfg(test)]
        let stage_rank_alloc_before = thread_allocations();
        d.stepped_stage_ranks.clear();
        d.sequential_member_done.clear();
        d.sequential_member_done.resize(d.equipment.len(), false);
        d.sequential_group_done.clear();
        d.sequential_group_done
            .resize(d.roster.sequential_hvac.groups.len(), false);
        #[cfg(test)]
        d.record_snapshot_allocations(stage_rank_alloc_before, SnapshotAllocSite::StageRankScratch);
    }

    /// The independent equipment leg: Phase 1's Independent-stage steps
    /// (PV, generators) and the PV-BMS re-evaluation pass that re-dispatches
    /// on same-step generation.
    #[allow(clippy::too_many_lines)]
    fn leg_independent_equipment(&mut self, d: &mut Dwelling) -> Result<()> {
        // Step 3: unified equipment step in stage_rank order
        // (Independent → Electrical → Thermal).
        //
        // Independent equipment (PV, generators) steps first, depositing
        // generation data to ports. BMS actors re-evaluate based on actual
        // PV generation. Electrical equipment (battery, EV) steps next
        // with the revised signals. Thermal equipment (HVAC, water heaters,
        // ventilation) steps last, committing heating/cooling power with
        // full visibility of same-step PV generation and storage dispatch.
        //
        // This replaces the prior two-pass structure (Step 3a thermal-first,
        // Step 3b non-thermal-second) that reversed the stage_rank dependency
        // chain and caused a one-step lag for PV-informed HVAC dispatch.
        //
        // The PV-BMS re-evaluation pass is gated behind a timestep threshold
        // (default: ≥ 5 minutes) because 1-minute timesteps have <1%/s PV
        // ramp rates where the one-step PV lag has negligible impact.
        self.begin_equipment_phase(d);

        // Phase 1: Independent-stage equipment (PV, generators).
        for _oi in 0..d.roster.equipment_execution_order.len() {
            let idx = d.roster.equipment_execution_order[_oi];
            if d.equipment[idx].descriptor().stage != ExecutionStage::Independent {
                continue;
            }
            self.step_equipment_observed(
                d,
                idx,
                true,
                #[cfg(feature = "observe")]
                ObserverBucket::Nonthermal,
            )?;
        }

        // PV-BMS re-evaluation: after Independent-stage equipment has
        // deposited generation data to ports, re-evaluate BMS actors
        // with actual (not prior-step) PV generation so that battery
        // charge power setpoints reflect same-step PV availability.
        {
            let time_step_secs = d.latest_env.time_step_secs();
            if time_step_secs >= PV_RE_EVAL_MIN_STEP_SECS {
                // The actors' pv argument is W (SI), the port's generation
                // read with no conversion.
                let pv_w = -d.ports.electrical_totals().generation_power_w;
                self.reeval_bms_actors(d, pv_w, PvReevalPhase::BeforeThermalDelivery)?;
            }
        }

        Ok(())
    }

    /// Re-evaluates every actor's `adjust_for_pv` hook on the given same-step
    /// PV observation and dispatches any queued control. The legacy branch
    /// calls it behind the `PV_RE_EVAL_MIN_STEP_SECS` gate before thermal
    /// equipment steps, reconciling the window interlock and ideal-capacity
    /// sizing if any indoor HVAC unit was targeted (without a second
    /// `update_control`); the coordinated branch calls it unconditionally after
    /// `coordinated_ordinary_loads` has already stepped thermal equipment.
    fn reeval_bms_actors(
        &mut self,
        d: &mut Dwelling,
        pv_w: f64,
        phase: PvReevalPhase,
    ) -> Result<()> {
        d.actor_dispatch_buf.clear();
        for actor in &mut d.actors {
            let emitted_from = d.actor_dispatch_buf.len();
            actor.adjust_for_pv(pv_w, &d.latest_env, &mut d.actor_dispatch_buf);
            crate::actor::check_declared_signals(
                actor.as_ref(),
                &d.actor_dispatch_buf[emitted_from..],
            )?;
        }
        if !d.actor_dispatch_buf.is_empty() {
            let pv_touched_indoor_hvac = phase == PvReevalPhase::BeforeThermalDelivery
                && d.thermal_solver.natural_ventilation_closes_on_hvac()
                && d.actor_dispatch_buf.iter().any(|request| {
                    request_targets_indoor_hvac(&d.equipment, &d.roster.is_indoor_hvac, request)
                });
            for req in d.actor_dispatch_buf.drain(..) {
                d.control_dispatcher.queue(req);
            }
            d.dispatch_pass()?;
            if pv_touched_indoor_hvac {
                let mut direct_call_pv = false;
                let mut any_ideal_target_changed = false;
                let mut interlock_targets = std::mem::take(&mut d.hvac_interlock_target_scratch);
                for snap in &mut d.hvac_interlock_snapshot {
                    let idx = snap.idx;
                    let unit_direct_call = d.roster.sequential_hvac.group_of(idx).is_none()
                        && snap.committed_mode_active
                        && d.equipment[idx].preview_hvac_call(&d.latest_env);
                    if unit_direct_call {
                        direct_call_pv = true;
                    }
                    let target_pv = d.equipment[idx].ideal_target();
                    let band_pv = d.equipment[idx].ideal_band_targets();
                    let multi_target = d.equipment[idx].has_multiple_ideal_targets();
                    interlock_targets.clear();
                    if multi_target {
                        d.equipment[idx].ideal_targets(&mut interlock_targets);
                    }
                    if snap.ideal_target != target_pv
                        || snap.ideal_band_targets != band_pv
                        || (multi_target
                            && snap.ideal_targets.as_slice() != interlock_targets.as_slice())
                    {
                        any_ideal_target_changed = true;
                    }
                    snap.direct_call = unit_direct_call;
                    snap.ideal_target = target_pv;
                    snap.ideal_band_targets = band_pv;
                    snap.ideal_targets.clear();
                    if multi_target {
                        snap.ideal_targets.extend_from_slice(&interlock_targets);
                    }
                }
                d.hvac_interlock_target_scratch = interlock_targets;
                let redispatched = self.reconcile_indoor_hvac_interlock(
                    d,
                    direct_call_pv,
                    any_ideal_target_changed,
                    true,
                    InterlockDispatchCapture::Standalone,
                )?;
                if !redispatched {
                    for &idx in &d.roster.equipment_execution_order {
                        if d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false) {
                            d.equipment[idx].refresh_ideal_capacity_staging(&d.latest_env);
                        }
                    }
                }
            }
        }
        Ok(())
    }
    /// The electrical equipment leg: Phase 2's Electrical-stage steps
    /// (battery, EV) with the revised signals.
    fn leg_electrical_equipment(&mut self, d: &mut Dwelling) -> Result<()> {
        // Phase 2: Electrical-stage equipment (Battery, EV).
        for _oi in 0..d.roster.equipment_execution_order.len() {
            let idx = d.roster.equipment_execution_order[_oi];
            if d.equipment[idx].descriptor().stage != ExecutionStage::Electrical {
                continue;
            }
            self.step_equipment_observed(
                d,
                idx,
                true,
                #[cfg(feature = "observe")]
                ObserverBucket::Nonthermal,
            )?;
        }

        Ok(())
    }
    /// The thermal equipment leg: Phase 3's Thermal-stage steps (HVAC,
    /// water heaters, ventilation), the observer captures' merge, the
    /// stage-ordering and telemetry invariant checks, the health and
    /// warning drains, the clamp census, and Step 3c's ventilation
    /// propagation into the thermal solver's config.
    #[allow(clippy::too_many_lines)]
    fn leg_thermal_equipment(&mut self, d: &mut Dwelling) -> Result<()> {
        // Phase 3: Thermal-stage equipment (HVAC, water heaters, ventilation).
        // update_control() already ran in Step 2a after control dispatch, so
        // only .step() is called here. Thermal equipment commits heating/cooling
        // power to ports with full visibility of same-step PV generation and
        // storage dispatch from Phases 1–2.
        self.refresh_pre_thermal_ports_and_ideal_capacities(
            d,
            PreThermalRefreshMode::LegacyRetainLateDelta,
        )?;
        for _oi in 0..d.roster.equipment_execution_order.len() {
            let idx = d.roster.equipment_execution_order[_oi];
            if d.equipment[idx].descriptor().stage != ExecutionStage::Thermal {
                continue;
            }
            if d.sequential_member_done[idx] {
                continue;
            }
            if self.run_sequential_groups_for(d, idx)? {
                continue;
            }
            self.step_equipment_observed(
                d,
                idx,
                false,
                #[cfg(feature = "observe")]
                ObserverBucket::Thermal,
            )?;
        }

        #[cfg(feature = "observe")]
        self.capture_equipment_phases(d);

        // Stage-ordering invariant: verify that equipment step execution order
        // respects stage_rank ordering (non-decreasing ranks). The slice is
        // this step's own ranks only: the persistent scratch was cleared
        // before the phase's first push and nothing else writes it.
        d.invariant_checker
            .check_equipment_step_order(&d.stepped_stage_ranks)?;

        self.finish_equipment_leg(d)
    }

    /// Runs the sequential group legs the equipment index belongs to, each at
    /// most once per step. Returns whether the index is a plan member (so the
    /// caller skips the unit's individual step).
    ///
    /// A single-axis unit belongs to one group. A unit serving both axes (the
    /// ideal fallback) can belong to two and triggers its groups from its single
    /// position in the execution order; the group guard keeps each leg from
    /// re-running when the other members are encountered.
    fn run_sequential_groups_for(&mut self, d: &mut Dwelling, idx: usize) -> Result<bool> {
        // Copy the group indices before taking `d` mutably: the plan slice
        // borrows `d.roster`. A unit serves at most two axes.
        let mut groups = [usize::MAX; 2];
        let mut count = 0;
        for membership in d.roster.sequential_hvac.memberships(idx) {
            groups[count] = membership.group;
            count += 1;
        }
        if count == 0 {
            return Ok(false);
        }
        for &group_index in &groups[..count] {
            if d.sequential_group_done[group_index] {
                continue;
            }
            d.sequential_group_done[group_index] = true;
            self.sequential_group_leg(d, group_index)?;
        }
        Ok(true)
    }

    /// The sequential-allocation leg for one `(zone, axis)` group.
    ///
    /// Uses the actor's joint result for multi-zone groups and the legacy
    /// shared-prefix scalar solve otherwise, steps the real members in
    /// sequence order, then injects the availability-gated virtual residual
    /// for the unserved share. Each member is armed with its sequential share
    /// of the remaining real load, stepped without a second `update_control`
    /// (Step 2a stays the sole committing control pass), and its actual signed
    /// delivery is read back off the zone's thermal slot so a capacity-limited
    /// or locked-out member cascades its shortfall to the next.
    ///
    /// A member already stepped this step is skipped (a both-axis unit is
    /// stepped once by whichever of its groups is active). A both-axis
    /// unit whose committed target points at another planned axis is left for
    /// that axis's leg rather than stepped here with a zero request.
    fn sequential_group_leg(&mut self, d: &mut Dwelling, group_index: usize) -> Result<()> {
        let zone = d.roster.sequential_hvac.groups[group_index].zone;
        let axis_category = d.roster.sequential_hvac.groups[group_index].axis_category;
        let residual_share = d.roster.sequential_hvac.groups[group_index].residual_share;
        let real_load_scale = d.roster.sequential_hvac.groups[group_index].real_load_scale;
        let member_count = d.roster.sequential_hvac.groups[group_index].members.len();
        let axis_sign = match axis_category {
            ThermalCategory::HvacHeating => 1.0,
            ThermalCategory::HvacCooling => -1.0,
            _ => 0.0,
        };
        let Some(zone_slot) = d.ports.thermal.iter().position(|acc| acc.zone == zone) else {
            return Err(HaresError::InvariantViolation {
                check_name: "sequential_hvac_zone_slot".to_string(),
                value: zone.0 as f64,
                tolerance: 0.0,
            });
        };

        let mut last_target: Option<f64> = None;
        let mut q_req = 0.0;
        let mut residual_q_req: Option<f64> = None;
        let mut delivered = 0.0;
        for m in 0..member_count {
            let idx = d.roster.sequential_hvac.groups[group_index].members[m];
            if d.sequential_member_done[idx] {
                continue;
            }
            let share = d.roster.sequential_hvac.share_in(idx, group_index);
            // Axis membership is not the unit's axis capability: the other
            // axis may have taken the single-full-fraction fast path. Read
            // the equipment contract so a planned axis cannot consume a call
            // that belongs to the bypassed axis.
            let dual_axis =
                d.equipment[idx].thermostat_axes() == Some(hares_types::ThermostatAxes::Both);
            let other_axis_is_planned = d.roster.sequential_hvac.memberships(idx).len() > 1;
            let target =
                if let Some((_, heating_c, cooling_c)) = d.equipment[idx].ideal_band_targets() {
                    match axis_category {
                        ThermalCategory::HvacHeating => Some(heating_c),
                        ThermalCategory::HvacCooling => Some(cooling_c),
                        _ => d.equipment[idx]
                            .ideal_target()
                            .map(|(_, target_c)| target_c),
                    }
                } else {
                    d.equipment[idx]
                        .ideal_target()
                        .map(|(_, target_c)| target_c)
                };
            let request = match target {
                Some(target_c) => {
                    if last_target != Some(target_c) {
                        q_req = d.solver_feedback_actor.capacity_for_sequential_target(
                            &mut d.thermal_solver,
                            zone,
                            target_c,
                        )?;
                        last_target = Some(target_c);
                    }
                    // The residual is sized once per group, on the first
                    // axis-active real claim, so a staged-setpoint re-solve
                    // does not change the virtual share. This stays outside
                    // the solve cache: a zero-share lead may share the active
                    // member's target and must not consume its residual.
                    if residual_q_req.is_none() && share > 0.0 && q_req * axis_sign > 0.0 {
                        residual_q_req = Some(q_req);
                    }
                    // A both-axis unit is active only on the axis its target
                    // points at; another planned axis owns it. When that axis
                    // took the single-system fast path, however, this leg must
                    // still step the unit with the full solve: no later group
                    // will run, and the bypassed axis has no residual.
                    if dual_axis && q_req * axis_sign <= 0.0 {
                        if other_axis_is_planned {
                            continue;
                        }
                        q_req
                    } else {
                        let remaining = real_load_scale * q_req - delivered;
                        if remaining * axis_sign > 0.0 {
                            share * remaining
                        } else {
                            0.0
                        }
                    }
                }
                None => 0.0,
            };
            let degraded = d.thermal_solver.zone_capacity_degraded(zone);
            d.equipment[idx].apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request,
                degraded,
            })?;
            d.equipment[idx].refresh_ideal_capacity_staging(&d.latest_env);
            let before = d.ports.thermal[zone_slot].sensible_for_category(axis_category);
            self.step_equipment_observed(
                d,
                idx,
                false,
                #[cfg(feature = "observe")]
                ObserverBucket::Thermal,
            )?;
            let after = d.ports.thermal[zone_slot].sensible_for_category(axis_category);
            delivered += after - before;
            d.sequential_member_done[idx] = true;
        }

        // The virtual residual covers the unserved `(1 - F)` share. It runs
        // only when the real systems actually delivered this step (so a
        // deadband, a forced-off override, an outage, or an unavailable period
        // suppresses it together with the real delivery) and at least one
        // member sits on an energized, non-islanded bus (an islanded real unit
        // is capped at `F * Q`, and the grid-connected virtual share is
        // suppressed). Injecting after the real members keeps the zone balance
        // order-independent while keying the gate on real delivery rather than
        // a thermostat preview that a latched cycling call can miss.
        let residual_q_req = residual_q_req.unwrap_or(0.0);
        if residual_share > 0.0 && delivered * axis_sign > 0.0 && residual_q_req * axis_sign > 0.0 {
            let residual_active = (0..member_count).any(|m| {
                let idx = d.roster.sequential_hvac.groups[group_index].members[m];
                let bus = d.equipment[idx].electrical_bus_id();
                d.latest_env.grid.bus_energized(bus) && !d.latest_env.grid.bus_islanded(bus)
            });
            if residual_active {
                let q_residual = residual_share * residual_q_req;
                let (q_residual_sens_w, q_residual_latent_w) =
                    if axis_category == ThermalCategory::HvacCooling && q_residual < 0.0 {
                        let Some(zone_state) =
                            d.latest_env.zones.iter().find(|state| state.id == zone)
                        else {
                            return Err(HaresError::InvariantViolation {
                                check_name: "sequential_hvac_zone_state".to_string(),
                                value: zone.0 as f64,
                                tolerance: 0.0,
                            });
                        };
                        sequential_hvac::residual_ideal_cooling_delivery(
                            q_residual,
                            zone_state.temperature_c,
                            zone_state.humidity_ratio,
                            d.latest_env.weather.pressure_pa(),
                        )
                    } else {
                        (q_residual, 0.0)
                    };
                d.ports.thermal[zone_slot].add(
                    q_residual_sens_w,
                    0.0,
                    q_residual_latent_w,
                    ThermalCategory::ResidualIdealHvac,
                );
                if q_residual_latent_w != 0.0
                    && let Some(hum_slot) = d.ports.humidity.iter_mut().find(|acc| acc.zone == zone)
                {
                    hum_slot.add_paired(
                        q_residual_latent_w / LATENT_HEAT_VAPORISATION_0C_J_KG,
                        q_residual_latent_w,
                    );
                }
                // The residual is a phase-level virtual contribution, not
                // part of the next real equipment's step. Advance the
                // observer's diff baseline just as that equipment's own
                // post-step capture would, so the next observation starts
                // after this injection.
                #[cfg(feature = "observe")]
                if self.observing {
                    d.port_snapshot_buf.copy_into(&d.ports);
                }
            }
        }
        Ok(())
    }

    /// Publish both captures at the legacy pipeline's final equipment
    /// boundary, nonthermal first and thermal second.
    #[cfg(feature = "observe")]
    fn capture_equipment_phases(&mut self, d: &mut Dwelling) {
        self.capture_nonthermal_equipment_phase(d);
        self.capture_thermal_equipment_phase(d);
    }

    #[cfg(feature = "observe")]
    fn capture_nonthermal_equipment_phase(&mut self, d: &mut Dwelling) {
        if !self.observing {
            return;
        }
        self.nonthermal_obs.truncate(self.nonthermal_obs_used);
        #[cfg(test)]
        let phase_before = thread_allocations();
        observer_capture::capture_ports_into(&mut self.nonthermal_phase_ports, &d.ports);
        self.obs_phases.post_nonthermal_equipment = Some(EquipmentPhaseCapture {
            equipment: std::mem::take(&mut self.nonthermal_obs),
            ports: std::mem::take(&mut self.nonthermal_phase_ports),
        });
        #[cfg(test)]
        d.observe_allocations
            .record(phase_before, ObserveAllocSite::PhaseCaptures);
    }

    #[cfg(feature = "observe")]
    fn capture_thermal_equipment_phase(&mut self, d: &mut Dwelling) {
        if !self.observing {
            return;
        }
        self.thermal_obs.truncate(self.thermal_obs_used);
        #[cfg(test)]
        let phase_before = thread_allocations();
        observer_capture::capture_ports_into(&mut self.thermal_phase_ports, &d.ports);
        self.obs_phases.post_thermal_equipment = Some(EquipmentPhaseCapture {
            equipment: std::mem::take(&mut self.thermal_obs),
            ports: std::mem::take(&mut self.thermal_phase_ports),
        });
        #[cfg(test)]
        d.observe_allocations
            .record(phase_before, ObserveAllocSite::PhaseCaptures);
    }

    /// The shared equipment-phase finish: the always-on telemetry latches,
    /// the health and warning drains, the clamp census, and the ventilation
    /// propagation into the thermal solver. Runs after either equipment
    /// branch (legacy and coordinated) so both enforce the same post-step
    /// contract.
    #[allow(clippy::too_many_lines)]
    fn finish_equipment_leg(&mut self, d: &mut Dwelling) -> Result<()> {
        // Non-finite telemetry enforcement (always on): equipment
        // writes are rejected at the Telemetry boundary in every build, and
        // the first rejection is latched; ANY latched map (failed-and-
        // rolled-back equipment included: the port rollback does not undo
        // the telemetry map, and the corruption that failed the step is
        // exactly what produced the write) turns the step into a run
        // failure naming the equipment and the key.
        for eq in &d.equipment {
            if let Some((key, value)) = eq.telemetry().non_finite_latch() {
                return Err(HaresError::NanDetected {
                    step_index: d.clock.current_step(),
                    zone_id: None,
                    value_name: format!(
                        "telemetry key '{key}' on equipment '{}' (rejected value {value})",
                        eq.descriptor().name
                    ),
                });
            }
        }

        // Unknown telemetry keys (always on): a `set` on a key the
        // equipment never registered is a wiring fault. The first one is
        // latched by the telemetry map, and ANY latch (failed-and-rolled-
        // back equipment included, mirroring the non-finite check above)
        // turns the step into a run failure naming the equipment and the
        // key.
        for eq in &d.equipment {
            if let Some(key) = eq.telemetry().unknown_key_latch() {
                return Err(HaresError::Equipment(format!(
                    "telemetry key '{key}' was never registered on equipment \
                     '{}' (register telemetry keys via insert() at init)",
                    eq.descriptor().name
                )));
            }
        }

        // Actor telemetry latches (always on): an actor's telemetry is
        // built and sealed from its declarations, so a non-finite write or
        // an undeclared key (set or insert) is a wiring fault; ANY latch
        // fails the step with InvariantViolation naming the actor and the
        // key.
        for actor in &d.actors {
            let Some(tel) = actor.telemetry() else {
                continue;
            };
            if let Some((key, value)) = tel.non_finite_latch() {
                return Err(HaresError::InvariantViolation {
                    check_name: format!(
                        "actor_telemetry: non-finite value {value} rejected for key '{key}' \
                         on actor '{}'",
                        actor.name()
                    ),
                    value: *value,
                    tolerance: 0.0,
                });
            }
            if let Some(key) = tel.unknown_key_latch() {
                return Err(HaresError::InvariantViolation {
                    check_name: format!(
                        "actor_telemetry: key '{key}' is not declared on actor '{}' \
                         (declare it in output_variables)",
                        actor.name()
                    ),
                    value: 0.0,
                    tolerance: 0.0,
                });
            }
        }

        // Health counters: once per timestep, after the equipment step
        // loops complete, drain each equipment's health counters into the
        // run total. Failed-and-rolled-back equipment are skipped for the
        // counters: take-and-discard would lose nothing (their counts
        // surface on the equipment's next successful step, take semantics
        // reset per take), and their step already failed the port contract.
        let mut step_fluid_payload_absences: u64 = 0;
        let mut step_cross_tier_deadband_events: u64 = 0;
        let mut step_ideal_capacity_unsolved_steps: u64 = 0;
        // The equipment whose curve-index clamps drained this step, with
        // each one's count: the policy is evaluated per source, so a limit
        // set on the counter fails the run naming the equipment.
        let mut curve_clamp_sources: Vec<(String, u64)> = Vec::new();
        for (idx, eq) in d.equipment.iter_mut().enumerate() {
            if !d.step_failed[idx] {
                let counts = eq.take_health_counts();
                if counts.curve_index_clamps > 0 {
                    curve_clamp_sources
                        .push((eq.descriptor().name.clone(), counts.curve_index_clamps));
                }
                step_fluid_payload_absences += counts.fluid_payload_absences;
                step_cross_tier_deadband_events += counts.cross_tier_deadband_events;
                step_ideal_capacity_unsolved_steps += counts.ideal_capacity_unsolved_steps;
            }
            // Warnings raised this step drain beside the health counts,
            // from failed-and-rolled-back equipment too (warnings only, no
            // health counts): their warnings would otherwise sit undrained
            // until the equipment's next successful step, stamped with the
            // later step, or be lost entirely if the equipment never
            // succeeds. The drain happens in the step the warnings fired
            // in, so the stamp the dwelling adds is the step they belong
            // to.
            eq.drain_warnings(&mut d.warning_scratch);
            for mut warning in d.warning_scratch.drain(..) {
                warning.step_index = Some(d.clock.current_step);
                d.warnings.push_warning(warning);
            }
        }
        for (source, added) in curve_clamp_sources {
            d.health.curve_index_clamps += added;
            d.escalate_on_limit(
                HealthEvent::CurveIndexClamp,
                d.health.curve_index_clamps,
                &source,
            )?;
        }
        d.health.fluid_payload_absences += step_fluid_payload_absences;
        // The cross-tier deadband collisions: the run's first raised the
        // equipment's warning beside this drain; the count totals every
        // collision the run hit, with no policy limit (the event escalates
        // nothing: the warning is the signal).
        d.health.cross_tier_deadband_events += step_cross_tier_deadband_events;
        d.health.ideal_capacity_unsolved_steps += step_ideal_capacity_unsolved_steps;

        // The clamp census: once per timestep, after the physics and
        // equipment steps complete, drain the recording thread's per-step
        // tally into the run totals, the same take-and-reset the
        // equipment health counts above use. Diagnostics only: no policy
        // limit and no warning ride the census; the counts surface
        // through the dwelling's `clamp_census` accessor, never through
        // the health totals the frames serialize.
        #[cfg(feature = "observe")]
        {
            let step_clamps = hares_types::clamp_census::take();
            if !step_clamps.is_empty() {
                d.clamp_census.merge(&step_clamps);
            }
        }

        // Step 3c: propagate per-timestep ventilation recovery effectiveness
        // and forced flow from equipment to the thermal solver config.  The
        // Ventilation equipment computes effective sensible/latent
        // effectiveness accounting for bypass and defrost derating, and its
        // effective forced flow (the rated flow times the schedule
        // fraction); the thermal solver's infiltration module must see
        // these dynamic values (not the static rated ones) to correctly
        // compute the ventilation sensible/latent load and its flow.
        //
        // EnergyPlus Engineering Reference, "Heat Exchangers" chapter:
        // per-timestep effectiveness application with bypass suspending heat
        // transfer (effectiveness = 0).  Using stale rated values during bypass
        // underestimates the ventilation load by a factor equal to
        // 1 / (1 - rated_eff), e.g. 4× for a 75% effective HRV. The forced
        // flow is the same one-source rule: a fan scheduled to 12 of 24
        // hours moves air 12 hours, and its envelope load follows.
        for eq in &d.equipment {
            if let Some((eff_s, eff_l)) = eq.effective_ventilation_effectiveness() {
                d.thermal_solver
                    .set_ventilation_recovery(eff_s, eff_l)
                    .map_err(|err| {
                        HaresError::Envelope(format!(
                            "ventilation recovery from '{}' rejected: {err}",
                            eq.descriptor().name
                        ))
                    })?;
                #[cfg(feature = "observe")]
                tracing::debug!(
                    equipment = %eq.descriptor().name,
                    mode = ?eq.core_output().state.operating_mode,
                    eff_s,
                    eff_l,
                    "ventilation effectiveness propagated to thermal solver config"
                );
            }
            if let Some(flow_m3_s) = eq.effective_ventilation_flow_m3_s() {
                let primary_zone = d.thermal_solver.config().indoor_zone_id;
                let target_zone = eq.descriptor().zone;
                if let Some(zone) = target_zone.filter(|zone| *zone != primary_zone) {
                    d.thermal_solver
                        .set_ventilation_flow_for_zone(zone, flow_m3_s)
                        .map_err(|err| {
                            HaresError::Envelope(format!(
                                "ventilation flow from '{}' rejected: {err}",
                                eq.descriptor().name
                            ))
                        })?;
                } else {
                    d.thermal_solver
                        .set_ventilation_flow(flow_m3_s)
                        .map_err(|err| {
                            HaresError::Envelope(format!(
                                "ventilation flow from '{}' rejected: {err}",
                                eq.descriptor().name
                            ))
                        })?;
                }
                #[cfg(feature = "observe")]
                tracing::debug!(
                    equipment = %eq.descriptor().name,
                    mode = ?eq.core_output().state.operating_mode,
                    flow_m3_s,
                    target_zone = ?target_zone,
                    "ventilation flow propagated to thermal solver config"
                );
            }
        }

        Ok(())
    }
    /// The coordinated site pipeline's equipment leg: the loop-free,
    /// load-first dispatch that keeps the whole premise's net export inside
    /// the declared `site_export_limit_w` in one pass.
    ///
    /// The phases run in code order and the `site_execution_phases` scratch
    /// records that order for the runtime check. Phase 1 prepares each PV
    /// leg's harvest once and caches its deliverable AC availability; Phase 2
    /// commits the ordinary loads (thermal HVAC and water heating, scheduled
    /// independent loads) so the storage and sources that follow see the real
    /// load; Phase 3 re-runs the BMS actors on the prepared PV total,
    /// bypassing the legacy 300 s gate; Phase 4 steps the storage devices
    /// against the site's remaining export room after reserving the
    /// not-yet-committed PV; Phase 5 steps the sources (standalone PV first,
    /// then generators) against the exact remaining budget.
    #[allow(clippy::too_many_lines)]
    fn leg_coordinated_equipment(&mut self, d: &mut Dwelling) -> Result<()> {
        self.begin_equipment_phase(d);
        d.site_execution_phases.clear();

        let prepared_pv_w = self.coordinated_prepare_pv(d)?;
        Self::snapshot_site_storage(d);
        self.coordinated_ordinary_loads(d)?;
        #[cfg(feature = "observe")]
        self.capture_thermal_equipment_phase(d);
        // The BMS actors see the prepared total, so a hybrid's control is
        // re-evaluated on the same step's solar with no 300 s gate. The
        // total is passed directly rather than written into the environment's
        // electrical summary, which is the documented prior-step summary the
        // actors and the public API read. Only the re-evaluation observes the
        // just-committed ordinary load; restore the prior-step summary before
        // returning so the public environment remains internally consistent.
        let prior_base_load_w = d.latest_env.electrical.base_load_w;
        d.latest_env.electrical.base_load_w = d.ports.electrical_totals().load_power_w;
        let reeval_result =
            self.reeval_bms_actors(d, prepared_pv_w, PvReevalPhase::AfterThermalDelivery);
        d.latest_env.electrical.base_load_w = prior_base_load_w;
        reeval_result?;
        self.coordinated_storage(d)?;
        self.coordinated_sources(d)?;

        #[cfg(feature = "observe")]
        self.capture_nonthermal_equipment_phase(d);

        // Prepared-PV consumption audit: every PV leg the prepare phase
        // advanced must have been consumed by its source step. A leftover
        // means soiling advanced without the generation reaching the bus.
        for idx in 0..d.equipment.len() {
            if d.equipment[idx].prepared_pv_availability_w().is_some() {
                return Err(HaresError::InvariantViolation {
                    check_name: "site_prepared_pv_unconsumed".to_string(),
                    value: 0.0,
                    tolerance: 0.0,
                });
            }
        }

        d.invariant_checker
            .check_site_execution_order(&d.site_execution_phases)?;

        self.finish_equipment_leg(d)
    }

    /// Phase 1: advances each PV-bearing equipment's harvest once and caches
    /// its deliverable AC availability, returning the prepared total for the
    /// BMS re-evaluation. It is deliberately not written into the
    /// environment's electrical summary, which stays the prior step's
    /// delivered values.
    fn coordinated_prepare_pv(&mut self, d: &mut Dwelling) -> Result<f64> {
        d.site_pv_indices.clear();
        d.site_pv_availabilities_w.clear();
        let mut v_ac = 0.0;
        let mut v_dc = 0.0;
        for idx in 0..d.equipment.len() {
            let is_pv = d.equipment[idx].descriptor().end_use == EndUse::PV;
            let hybrid = d.equipment[idx].has_integrated_dc_pv();
            if !is_pv && !hybrid {
                continue;
            }
            d.equipment[idx].prepare_site_pv(&d.latest_env, self.dt)?;
            let availability = Self::prepared_pv_availability_for_step(d, idx);
            if is_pv {
                v_ac += availability;
                d.site_pv_indices.push(idx);
                d.site_pv_availabilities_w.push(availability);
            } else {
                v_dc += Self::prepared_pv_harvest_ac_for_step(d, idx);
            }
        }
        Ok(v_ac + v_dc)
    }

    /// Phase 2: steps every equipment that is not a PV source, a generator or
    /// a storage device. The within-phase order is the legacy stage-rank
    /// order, so only the phase grouping changes.
    fn coordinated_ordinary_loads(&mut self, d: &mut Dwelling) -> Result<()> {
        let z = d.electrical_solver.effective_load_scale(&d.latest_env.grid);
        let prepared_ac_pv_w = d.site_pv_availabilities_w.iter().sum::<f64>();
        let prepared_dc_pv_w: f64 = (0..d.equipment.len())
            .filter(|&idx| d.equipment[idx].has_integrated_dc_pv())
            .map(|idx| Self::prepared_shared_dc_pv_for_step(d, idx))
            .sum();
        let mut refreshed_before_thermal = false;
        for _oi in 0..d.roster.equipment_execution_order.len() {
            let idx = d.roster.equipment_execution_order[_oi];
            if Self::is_deferred_site_equipment(d, idx) {
                continue;
            }
            if !refreshed_before_thermal
                && d.equipment[idx].descriptor().stage == ExecutionStage::Thermal
            {
                self.refresh_pre_thermal_ports_and_ideal_capacities(
                    d,
                    PreThermalRefreshMode::CoordinatedClearLateDelta,
                )?;
                refreshed_before_thermal = true;
            }
            if d.sequential_member_done[idx] {
                continue;
            }
            if d.roster.sequential_hvac.group_of(idx).is_some() {
                d.site_execution_phases
                    .push(SiteExecutionPhase::OrdinaryLoads as u8);
                self.run_sequential_groups_for(d, idx)?;
                continue;
            }
            if d.equipment[idx].descriptor().end_use == EndUse::EV {
                // A charging EV belongs to the ordinary loads the BMS sees.
                // Supply the same prepared-PV-aware local net as storage so
                // islanded charging can use this step's solar surplus, and
                // clear any allowance left by an earlier discharge command.
                let local_net_w = if d.latest_env.grid.grid_outage() && d.roster.has_sub_buses {
                    let component = Self::equipment_island_component(d, idx);
                    let prepared_ac = Self::prepared_ac_pv_in_component(d, component);
                    let prepared_dc = Self::prepared_shared_dc_pv_in_component(
                        d,
                        component,
                        d.roster.bus_topology.bottom_up(),
                    );
                    Self::island_component_net_w(d, component) - prepared_ac - prepared_dc
                } else {
                    Self::site_local_net_w(d, z) - prepared_ac_pv_w - prepared_dc_pv_w
                };
                d.equipment[idx].set_site_export_allowances(EquipmentSiteExportAllowances {
                    local_net_w: Some(local_net_w),
                    ..Default::default()
                })?;
            }
            let is_thermal = d.equipment[idx].descriptor().stage == ExecutionStage::Thermal;
            d.site_execution_phases
                .push(SiteExecutionPhase::OrdinaryLoads as u8);
            self.step_equipment_observed(
                d,
                idx,
                !is_thermal,
                #[cfg(feature = "observe")]
                if is_thermal {
                    ObserverBucket::Thermal
                } else {
                    ObserverBucket::Nonthermal
                },
            )?;
        }
        if !refreshed_before_thermal {
            self.refresh_pre_thermal_ports_and_ideal_capacities(
                d,
                PreThermalRefreshMode::CoordinatedClearLateDelta,
            )?;
        }
        Ok(())
    }

    /// Snapshot once per coordinated step which roster entries belong to the
    /// storage phase (hybrids, batteries, and EVs currently carrying an active
    /// discharge leg). Reusing this exact snapshot across Phase 2 and Phase 4
    /// guarantees that a mid-step `Actor::adjust_for_pv` command mutating an
    /// EV's setpoint cannot step the vehicle twice or zero times.
    fn snapshot_site_storage(d: &mut Dwelling) {
        d.site_deferred_storage.clear();
        d.site_deferred_storage.resize(d.equipment.len(), false);
        for idx in 0..d.equipment.len() {
            let eq = d.equipment[idx].as_ref();
            d.site_deferred_storage[idx] = eq.has_integrated_dc_pv()
                || eq.descriptor().end_use == EndUse::BATTERY
                || (eq.descriptor().end_use == EndUse::EV && eq.has_active_discharge_leg());
        }
    }

    /// Whether an equipment is deferred out of the ordinary-loads phase into
    /// its own storage or source phase, reading the per-step storage snapshot.
    fn is_deferred_site_equipment(d: &Dwelling, idx: usize) -> bool {
        d.site_deferred_storage[idx]
            || d.equipment[idx].descriptor().end_use == EndUse::PV
            || d.equipment[idx].descriptor().end_use == EndUse::GENERATOR
    }

    /// The ZIP-adjusted local net at the current ports: the premise load at
    /// each bus's metered scale minus on-site generation (positive =
    /// import). The one home of the coordinator's `load * z + generation`
    /// reads, so the storage and source devices balance the same metered
    /// net. On a single-bus dwelling this is exactly
    /// `load * zip_scale + generation` (0-ULP); a sub-bus is scaled at its
    /// own voltage.
    fn site_local_net_w(d: &Dwelling, zip_scale: f64) -> f64 {
        let grid = &d.latest_env.grid;
        let mut net_w =
            d.ports.electrical.load_power_w * zip_scale + d.ports.electrical.generation_power_w;
        for sub in &d.ports.electrical_sub_buses {
            net_w += sub.electrical.load_power_w
                * d.electrical_solver.bus_load_scale(grid, sub.bus_id)
                + sub.electrical.generation_power_w;
        }
        net_w
    }

    /// The ZIP-adjusted gross load an inline bypass UPS carries on its
    /// transitively backed buses, plus the raw load and the interrupted
    /// switchover load. Ordinary loads have committed before storage steps,
    /// so this is the same metered load the electrical solver will resolve.
    /// During an outage only buses coupled into the UPS's live component
    /// count, so an isolated non-bypass child island is excluded while a
    /// nested bypass chain stays included; while utility is up the whole
    /// precomputed subtree passes through.
    fn bypass_downstream_load(d: &Dwelling, idx: usize) -> Option<BypassDownstreamLoad> {
        let equipment = d.equipment[idx].as_ref();
        if !equipment.bypass_mode() {
            return None;
        }
        let grid = &d.latest_env.grid;
        let outage_component = grid
            .grid_outage()
            .then(|| Self::equipment_island_component(d, idx));
        let mut raw_w = 0.0;
        let mut adjusted_w = 0.0;
        let mut unserved_w = 0.0;
        for &bus in d.roster.bus_topology.bypass_downstream_buses(idx) {
            if let Some(component) = outage_component
                && Self::live_component_of(d, bus) != Some(component)
            {
                continue;
            }
            let Some(acc) = d.ports.electrical_on_bus(bus) else {
                continue;
            };
            raw_w += acc.load_power_w;
            adjusted_w += acc.load_power_w * d.electrical_solver.bus_load_scale(grid, bus);
            unserved_w += acc.switchover_unserved_w;
        }
        Some(BypassDownstreamLoad {
            raw_w,
            adjusted_w,
            unserved_w,
        })
    }

    /// The island component an equipment dispatches into this step. An
    /// explicitly scoped source uses its output component; every other
    /// device uses the live component of its configured electrical bus.
    fn equipment_island_component(d: &Dwelling, idx: usize) -> BusId {
        let topology = &d.roster.bus_topology;
        let bus = topology
            .output_bus(idx)
            .unwrap_or_else(|| d.equipment[idx].electrical_bus_id());
        Self::live_component_of(d, bus)
            .expect("roster topology contains every equipment electrical bus")
    }

    /// The live component of `bus` under the current grid state.
    fn live_component_of(d: &Dwelling, bus: BusId) -> Option<BusId> {
        d.roster
            .bus_topology
            .live_component_of(bus, &d.latest_env.grid)
    }

    fn equipment_bus_availability(d: &Dwelling, idx: usize) -> hares_types::BusAvailability {
        let bus = d
            .roster
            .bus_topology
            .output_bus(idx)
            .unwrap_or_else(|| d.equipment[idx].electrical_bus_id());
        hares_types::BusAvailability::of(&d.latest_env.grid, bus)
    }

    /// Prepared PV is stored at full-step capability so source headroom can
    /// be resolved once. Dispatch, BMS, and export budgeting read the same
    /// capability at this step's actual bus availability.
    fn prepared_pv_availability_for_step(d: &Dwelling, idx: usize) -> f64 {
        Self::equipment_bus_availability(d, idx)
            .served(d.equipment[idx].prepared_pv_availability_w().unwrap_or(0.0))
    }

    fn prepared_shared_dc_pv_for_step(d: &Dwelling, idx: usize) -> f64 {
        Self::equipment_bus_availability(d, idx)
            .served(d.equipment[idx].prepared_pv_shared_ac_w().unwrap_or(0.0))
    }

    fn prepared_pv_harvest_ac_for_step(d: &Dwelling, idx: usize) -> f64 {
        Self::equipment_bus_availability(d, idx)
            .served(d.equipment[idx].prepared_pv_harvest_ac_w().unwrap_or(0.0))
    }

    /// The current net of one live island component. Dead buses contribute
    /// nothing, so one component cannot serve or absorb another's load.
    fn island_component_net_w(d: &Dwelling, component: BusId) -> f64 {
        let grid = &d.latest_env.grid;
        let topology = &d.roster.bus_topology;
        let mut net_w = 0.0;
        for &bus in topology.buses() {
            if topology.live_component_of(bus, grid) == Some(component) && grid.bus_energized(bus) {
                net_w += d.electrical_solver.bus_net_w(&d.ports, grid, bus);
            }
        }
        net_w
    }

    /// The local net a device balances: all coupled buses while utility is
    /// up, but only its own connected component during an outage. The
    /// single-bus path retains the legacy arithmetic exactly.
    fn equipment_local_net_w(d: &Dwelling, idx: usize, zip_scale: f64) -> f64 {
        if d.latest_env.grid.grid_outage() && d.roster.has_sub_buses {
            Self::island_component_net_w(d, Self::equipment_island_component(d, idx))
        } else {
            Self::site_local_net_w(d, zip_scale)
        }
    }

    /// The dispatchable island discharge the devices that step after `idx`
    /// in `component` can still deliver this step (W). A downstream inline
    /// bypass UPS uses it to bound its outage recharge: the upstream source
    /// steps later in the bottom-up order, so its capability is the supply
    /// the pre-source component net does not yet contain.
    fn upstream_island_capability_w(
        d: &Dwelling,
        idx: usize,
        component: BusId,
        dt: std::time::Duration,
    ) -> f64 {
        let order = d.roster.bus_topology.bottom_up();
        let start = order
            .iter()
            .position(|&other| other == idx)
            .map_or(order.len(), |pos| pos + 1);
        order[start..]
            .iter()
            .copied()
            .filter(|&other| Self::equipment_island_component(d, other) == component)
            .filter_map(|other| {
                let capability_w =
                    d.equipment[other].available_island_discharge_w(&d.latest_env, dt)?;
                Some(Self::equipment_bus_availability(d, other).served(capability_w))
            })
            .sum()
    }

    /// Prepared standalone PV in one island component.
    fn prepared_ac_pv_in_component(d: &Dwelling, component: BusId) -> f64 {
        d.site_pv_indices
            .iter()
            .enumerate()
            .filter(|&(_, &idx)| Self::equipment_island_component(d, idx) == component)
            .map(|(slot, _)| d.site_pv_availabilities_w[slot])
            .sum()
    }

    /// Prepared, not-yet-committed hybrid PV shared with other storage in
    /// one component. `remaining` is the bottom-up storage suffix whose
    /// devices have not stepped yet.
    fn prepared_shared_dc_pv_in_component(
        d: &Dwelling,
        component: BusId,
        remaining: &[usize],
    ) -> f64 {
        remaining
            .iter()
            .copied()
            .filter(|&idx| {
                d.equipment[idx].has_integrated_dc_pv()
                    && Self::equipment_island_component(d, idx) == component
            })
            .map(|idx| Self::prepared_shared_dc_pv_for_step(d, idx))
            .sum()
    }

    /// Phase 4: steps the storage devices (AC batteries, DC-coupled hybrid
    /// batteries, EVs) with a per-device export allowance that reserves the
    /// not-yet-committed PV, so a battery discharges only into the room left
    /// after the sun.
    fn coordinated_storage(&mut self, d: &mut Dwelling) -> Result<()> {
        let grid_outage = d.latest_env.grid.grid_outage();
        let e_w = if grid_outage {
            0.0
        } else {
            d.sim_config
                .grid
                .site_export_limit_w
                .unwrap_or(f64::INFINITY)
        };
        // The not-yet-committed PV availability, reserved before any storage
        // export so the battery yields to the sun: the standalone PV and
        // every hybrid's own array. `plan_step` lets a storage device serve
        // the local load unbounded by the export cap, so capping the export
        // legs is what keeps the site net at or above `-E`. The battery room
        // is shared (the first battery-capable device consumes it) so two
        // storage devices cannot each export the whole site limit, and it
        // reserves every hybrid's PV so a battery discharge never curtails a
        // hybrid array.
        let v_ac_rem = d.site_pv_availabilities_w.iter().sum::<f64>();
        let mut v_dc_rem: f64 = (0..d.equipment.len())
            .filter(|&idx| d.equipment[idx].has_integrated_dc_pv())
            .map(|idx| Self::prepared_pv_availability_for_step(d, idx))
            .sum();
        let mut v_dc_shared_rem: f64 = (0..d.equipment.len())
            .filter(|&idx| d.equipment[idx].has_integrated_dc_pv())
            .map(|idx| Self::prepared_shared_dc_pv_for_step(d, idx))
            .sum();
        let z = d.electrical_solver.effective_load_scale(&d.latest_env.grid);
        let mut pv_room = (e_w - v_ac_rem).max(0.0);
        let mut batt_room = (e_w - v_ac_rem - v_dc_rem).max(0.0);
        // Bottom-up by bus depth on a multi-bus dwelling so a downstream
        // storage device's standby, loss, and recharge land in the port net
        // before the upstream source that serves it steps; a single-bus
        // dwelling keeps the legacy stage-rank order exactly.
        let storage_count = if d.roster.has_sub_buses {
            d.roster.bus_topology.bottom_up().len()
        } else {
            d.roster.equipment_execution_order.len()
        };
        for _oi in 0..storage_count {
            let idx = if d.roster.has_sub_buses {
                d.roster.bus_topology.bottom_up()[_oi]
            } else {
                d.roster.equipment_execution_order[_oi]
            };
            if !d.site_deferred_storage[idx] {
                continue;
            }
            let hybrid = d.equipment[idx].has_integrated_dc_pv();
            // Balance the metered load against PV that has not committed yet:
            // every standalone array and the remaining load-following hybrids.
            // Explicit hybrid intents share nothing before their own plan commits.
            // The current hybrid's own array is excluded because its planner
            // resolves that harvest directly. Earlier hybrids' delivered AC is
            // already in the port net, while their DC-to-pack transfer is not
            // available to this device and is not subtracted again.
            let v_dc_this = if hybrid {
                Self::prepared_pv_availability_for_step(d, idx)
            } else {
                0.0
            };
            let v_dc_shared_this = if hybrid {
                Self::prepared_shared_dc_pv_for_step(d, idx)
            } else {
                0.0
            };
            let local_net_w = if grid_outage && d.roster.has_sub_buses {
                let component = Self::equipment_island_component(d, idx);
                let prepared_ac = Self::prepared_ac_pv_in_component(d, component);
                let prepared_dc = Self::prepared_shared_dc_pv_in_component(
                    d,
                    component,
                    &d.roster.bus_topology.bottom_up()[_oi..],
                );
                Self::island_component_net_w(d, component)
                    - prepared_ac
                    - (prepared_dc - v_dc_shared_this)
            } else {
                Self::site_local_net_w(d, z) - v_ac_rem - (v_dc_shared_rem - v_dc_shared_this)
            };
            // A downstream inline bypass UPS recharges from the upstream
            // island. The component net above does not yet contain the
            // upstream source's discharge (it steps later in the bottom-up
            // order), so bound the recharge by the upstream sources'
            // available capability instead of the pre-source net.
            let upstream_island_surplus_w = if grid_outage && d.equipment[idx].bypass_mode() {
                let component = Self::equipment_island_component(d, idx);
                let capability_w = Self::upstream_island_capability_w(d, idx, component, self.dt);
                Some((capability_w - local_net_w).max(0.0))
            } else {
                None
            };
            let bypass_downstream = Self::bypass_downstream_load(d, idx);
            let allowances = if hybrid {
                // Solar priority: the hybrid's DC PV exports first, and the
                // battery-discharge export takes the reserved remainder.
                let max_dc_pv_export_w = v_dc_this.min(pv_room);
                pv_room = (pv_room - max_dc_pv_export_w).max(0.0);
                EquipmentSiteExportAllowances {
                    max_ac_export_w: f64::INFINITY,
                    max_dc_pv_export_w,
                    max_batt_discharge_export_w: batt_room,
                    local_net_w: Some(local_net_w),
                    bypass_downstream,
                    upstream_island_surplus_w,
                }
            } else {
                EquipmentSiteExportAllowances {
                    // An outage has no PCC export to cap. Intentional
                    // discharge beyond the component's load remains visible
                    // as island excess rather than being suppressed by the
                    // grid-export budget.
                    max_ac_export_w: if grid_outage && d.roster.has_sub_buses {
                        f64::INFINITY
                    } else {
                        batt_room
                    },
                    max_dc_pv_export_w: f64::INFINITY,
                    max_batt_discharge_export_w: f64::INFINITY,
                    local_net_w: Some(local_net_w),
                    bypass_downstream,
                    upstream_island_surplus_w,
                }
            };
            // A finite room is consumed by the first battery-capable device.
            // With no declared site limit there is no room to consume: later
            // storage must remain uncapped as well.
            if e_w.is_finite() {
                batt_room = 0.0;
            }
            d.equipment[idx].set_site_export_allowances(allowances)?;
            d.site_execution_phases
                .push(SiteExecutionPhase::Storage as u8);
            self.step_equipment_observed(
                d,
                idx,
                true,
                #[cfg(feature = "observe")]
                ObserverBucket::Nonthermal,
            )?;
            if hybrid {
                v_dc_rem = (v_dc_rem - v_dc_this).max(0.0);
                v_dc_shared_rem = (v_dc_shared_rem - v_dc_shared_this).max(0.0);
            }
        }
        Ok(())
    }

    /// Phase 5: steps the sources against the exact remaining export budget.
    /// The standalone PV units share the budget in proportion to their
    /// prepared availability, then the generators take the recomputed
    /// remainder in roster order.
    fn coordinated_sources(&mut self, d: &mut Dwelling) -> Result<()> {
        let grid_outage = d.latest_env.grid.grid_outage();
        let e_w = if grid_outage {
            0.0
        } else {
            d.sim_config
                .grid
                .site_export_limit_w
                .unwrap_or(f64::INFINITY)
        };
        let z = d.electrical_solver.effective_load_scale(&d.latest_env.grid);
        let sum_a: f64 = d.site_pv_availabilities_w.iter().sum();
        let source_net_w = if grid_outage && d.roster.has_sub_buses {
            // The main bus's live component is always MAIN.
            Self::island_component_net_w(d, BusId::MAIN)
        } else {
            Self::site_local_net_w(d, z)
        };
        let b_gen = (source_net_w + e_w).max(0.0);
        let curtail = sum_a > b_gen;
        for i in 0..d.site_pv_indices.len() {
            let idx = d.site_pv_indices[i];
            let a_k = d.site_pv_availabilities_w[i];
            let budget_w = if curtail && sum_a > 0.0 {
                b_gen * (a_k / sum_a)
            } else {
                a_k
            };
            d.equipment[idx].set_site_export_allowances(EquipmentSiteExportAllowances {
                max_ac_export_w: budget_w,
                max_dc_pv_export_w: f64::INFINITY,
                max_batt_discharge_export_w: f64::INFINITY,
                local_net_w: None,
                bypass_downstream: None,
                upstream_island_surplus_w: None,
            })?;
            d.site_execution_phases
                .push(SiteExecutionPhase::Sources as u8);
            self.step_equipment_observed(
                d,
                idx,
                true,
                #[cfg(feature = "observe")]
                ObserverBucket::Nonthermal,
            )?;
        }
        for _oi in 0..d.roster.equipment_execution_order.len() {
            let idx = d.roster.equipment_execution_order[_oi];
            if d.equipment[idx].descriptor().end_use != EndUse::GENERATOR {
                continue;
            }
            // The generator's self-consumption target reads the same
            // ZIP-adjusted local net its total-output cap is derived from.
            let local_net_w = Self::equipment_local_net_w(d, idx, z);
            let b_rem = (local_net_w + e_w).max(0.0);
            d.equipment[idx].set_site_export_allowances(EquipmentSiteExportAllowances {
                max_ac_export_w: b_rem,
                max_dc_pv_export_w: f64::INFINITY,
                max_batt_discharge_export_w: f64::INFINITY,
                local_net_w: Some(local_net_w),
                bypass_downstream: None,
                upstream_island_surplus_w: None,
            })?;
            d.site_execution_phases
                .push(SiteExecutionPhase::Sources as u8);
            self.step_equipment_observed(
                d,
                idx,
                true,
                #[cfg(feature = "observe")]
                ObserverBucket::Nonthermal,
            )?;
        }
        Ok(())
    }

    /// The envelope and custom solvers leg: Step 4's thermal integrate
    /// and zone apply, the humidity, electrical and fluid solves, the
    /// custom domain solvers, the BMS PV-staleness diagnostic, and the
    /// observers' solver captures.
    #[allow(clippy::too_many_lines)]
    fn leg_envelope_and_custom_solvers(&mut self, d: &mut Dwelling) -> Result<()> {
        // Step 4: envelope/domain resolution. The airflow control carries the
        // step's resolved interlock bit so the integrate build's airflow and
        // the delivered capacity share one window state; the integrate build's
        // actual-port fail-safe also closes the windows when a fan delivered
        // despite the predictive bit.
        let actual_dehumidifier_active = d.equipment.iter().enumerate().any(|(idx, eq)| {
            d.roster.is_indoor_hvac.get(idx).copied().unwrap_or(false)
                && eq.descriptor().end_use == EndUse::DEHUMIDIFIER
                && !d.step_failed.get(idx).copied().unwrap_or(true)
                && eq.core_output().state.operating_mode.is_some_and(|mode| {
                    mode != OperatingMode::Off && mode != OperatingMode::Standby
                })
        });
        let airflow_control = AirflowControl {
            close_windows_for_hvac: d.step_close_windows_for_hvac,
            hvac_delivery_call: d.step_hvac_delivery_call,
            actual_dehumidifier_active: Some(actual_dehumidifier_active),
        };
        d.thermal_solver.integrate_with_control(
            &d.ports,
            &d.latest_env,
            &mut d.thermal_update_buf,
            airflow_control,
        )?;

        // Apply zone temps and capture observer data while we still have the borrow.
        apply_thermal_update_to_zones(&mut d.latest_env, &d.thermal_update_buf);

        // Write the thermal domain's slot so humidity/electrical solvers see
        // the updated state. Zone temperatures are already applied above; the
        // slot write copies the full DomainUpdate in place for solvers that
        // read it (humidity).
        #[cfg(test)]
        let thermal_alloc_before = thread_allocations();
        d.latest_env.domains.thermal.set_from(&d.thermal_update_buf);
        #[cfg(test)]
        d.record_snapshot_allocations(thermal_alloc_before, SnapshotAllocSite::ThermalSetFrom);

        // Capture the pre-resolve (committed) humidity ratios so the
        // always-on moisture balance check can diff this step's solver
        // output against them (recorded in every build profile).
        d.prev_humidity_ratios.clear();
        d.prev_humidity_ratios.extend(
            d.humidity_solver
                .humidity_ratios
                .iter()
                .map(|(&z, &w)| (z, w)),
        );

        d.humidity_solver
            .resolve(&d.ports, &d.latest_env, self.dt, &mut d.humidity_update_buf)?;
        d.electrical_solver.resolve(
            &d.ports,
            &d.latest_env,
            self.dt,
            &mut d.electrical_update_buf,
        )?;
        d.fluid_solver
            .resolve(&d.ports, &d.latest_env, self.dt, &mut d.fluid_update_buf)?;

        #[cfg(test)]
        let humidity_alpha_before = thread_allocations();
        apply_humidity_update_to_zones(
            &mut d.latest_env,
            &d.humidity_update_buf,
            &mut d.humidity_alpha_key_scratch,
            &mut d.humidity_alpha_caches,
        );
        #[cfg(test)]
        d.record_snapshot_allocations(
            humidity_alpha_before,
            SnapshotAllocSite::HumidityAlphaRebuild,
        );

        // BMS PV staleness diagnostic: after the electrical solver runs at
        // Step 4 and the timestep is >= 5 min, compare the PV generation used
        // in the BMS decision (bms_pv_stale_kw) against the actual PV
        // generation from the current step (bms_pv_actual_kw). If the
        // re-evaluation pass ran, both telemetry fields are populated and
        // the difference is the stale-data error from the one-step ordering.
        // Compiled to nothing when DEBUG is off (every release build with
        // `release_max_level_info`): the loop and its two telemetry-key
        // hashes then cost no step time. The coordinated pipeline re-evaluates
        // unconditionally, so its runs read the diagnostic on every step, not
        // only the 300 s gate.
        let coordinated = d.uses_coordinated_equipment_pipeline();
        if tracing::enabled!(tracing::Level::DEBUG)
            && (d.latest_env.time_step_secs() >= PV_RE_EVAL_MIN_STEP_SECS || coordinated)
        {
            for actor in &d.actors {
                let Some(tel) = actor.telemetry() else {
                    continue;
                };
                let stale = tel.get("bms_pv_stale_kw").unwrap_or(0.0);
                let actual = tel.get("bms_pv_actual_kw").unwrap_or(0.0);
                let diff = (actual - stale).abs();
                // Emit diagnostic when the stale-data error exceeds a
                // configurable fraction of the larger PV value (default 5%).
                let max_pv = stale.max(actual).max(0.01); // avoid div-by-zero
                if diff > 0.05 * max_pv {
                    tracing::debug!(
                        actor = actor.name(),
                        bms_pv_stale_kw = stale,
                        bms_pv_actual_kw = actual,
                        diff_kw = diff,
                        pct = diff / max_pv * 100.0,
                        "BMS PV staleness: step-ordering data gap exceeds 5% of PV",
                    );
                }
            }
        }

        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            let zip_scale = d.electrical_solver.effective_load_scale(&d.latest_env.grid);
            let totals = d.ports.electrical_totals();
            let port_load_raw_w = totals.load_power_w;
            // Each bus's load at its own voltage scale, so the residual is
            // the same ZIP-adjusted comparison the solver and the invariant
            // checker make (identical to the single-bus product on one bus).
            let mut port_load_adj_w = d.ports.electrical.load_power_w * zip_scale;
            for sub in &d.ports.electrical_sub_buses {
                port_load_adj_w += sub.electrical.load_power_w
                    * d.electrical_solver
                        .bus_load_scale(&d.latest_env.grid, sub.bus_id);
            }
            let port_net_w = port_load_adj_w + totals.generation_power_w;
            let residual = (d.electrical_solver.net_active_w() - port_net_w).abs();
            // The thermal-update buffer's capture clone, deferred to the
            // capture site (the census's A2): the buffer's content is
            // unchanged between the zone apply above and here (the
            // humidity, electrical and fluid solves write their own
            // buffers), so the deferred clone carries the same values,
            // and a step whose observer is never enabled pays nothing.
            // The recycled slot's own solver capture refilled in place
            // (a fresh capture only before the slot first carries one):
            // the four domain updates go through their in-place
            // clone_from and the envelope gains through copy_in_place,
            // so the fill allocates nothing.
            #[cfg(test)]
            let solver_before = thread_allocations();
            match self.obs_phases.post_solvers.as_mut() {
                Some(capture) => {
                    observer_capture::capture_solvers_into(
                        capture,
                        &d.thermal_update_buf,
                        &d.humidity_update_buf,
                        &d.electrical_update_buf,
                        &d.fluid_update_buf,
                        &d.thermal_solver,
                        observer_capture::PortBalance {
                            zip_load_scale: zip_scale,
                            port_load_raw_w,
                            port_load_adjusted_w: port_load_adj_w,
                            residual_w: residual,
                        },
                    );
                }
                None => {
                    self.obs_phases.post_solvers = Some(observer_capture::capture_solvers(
                        &d.thermal_update_buf,
                        &d.humidity_update_buf,
                        &d.electrical_update_buf,
                        &d.fluid_update_buf,
                        &d.thermal_solver,
                        observer_capture::PortBalance {
                            zip_load_scale: zip_scale,
                            port_load_raw_w,
                            port_load_adjusted_w: port_load_adj_w,
                            residual_w: residual,
                        },
                    ));
                }
            }
            #[cfg(test)]
            d.observe_allocations
                .record(solver_before, ObserveAllocSite::SolverCapture);
        }

        #[cfg(test)]
        let humidity_alloc_before = thread_allocations();
        d.latest_env
            .domains
            .humidity
            .set_from(&d.humidity_update_buf);
        #[cfg(test)]
        d.record_snapshot_allocations(humidity_alloc_before, SnapshotAllocSite::HumiditySetFrom);
        #[cfg(test)]
        let electrical_alloc_before = thread_allocations();
        d.latest_env
            .domains
            .electrical
            .set_from(&d.electrical_update_buf);
        #[cfg(test)]
        d.record_snapshot_allocations(
            electrical_alloc_before,
            SnapshotAllocSite::ElectricalSetFrom,
        );
        #[cfg(test)]
        let fluid_alloc_before = thread_allocations();
        d.latest_env.domains.fluid.set_from(&d.fluid_update_buf);
        #[cfg(test)]
        d.record_snapshot_allocations(fluid_alloc_before, SnapshotAllocSite::FluidSetFrom);

        #[cfg(test)]
        let mut custom_alloc_delta = 0u64;
        for (i, solver) in d.custom_domain_solvers.iter_mut().enumerate() {
            solver.resolve(
                &d.ports,
                &d.latest_env,
                self.dt,
                &mut d.custom_update_bufs[i],
            )?;
            #[cfg(test)]
            let alloc_before = thread_allocations();
            d.latest_env
                .domains
                .set_custom(d.custom_solver_slots[i], &d.custom_update_bufs[i]);
            #[cfg(test)]
            {
                if let (Some(before), Some(after)) = (alloc_before, thread_allocations()) {
                    custom_alloc_delta += after.saturating_sub(before);
                }
            }
        }
        #[cfg(test)]
        {
            d.snapshot_allocations.custom_set_from += custom_alloc_delta;
        }

        #[cfg(feature = "observe")]
        if d.observer_buf.is_some() {
            let capture = observer_capture::capture_custom_solvers(&d.custom_domain_solvers);
            debug_assert_eq!(
                capture.solvers.len(),
                d.custom_domain_solvers.len(),
                "custom solver capture count mismatch"
            );
            self.obs_phases.post_custom_solvers = Some(capture);
        }

        Ok(())
    }
    /// The invariants and state snapshot leg: the always-on electrical
    /// and zone-temperature invariant checks, `check_step_invariants`,
    /// the observer's step snapshot push and diagnostic accumulation, the
    /// equipment-mode interest baseline, and the end-of-step equipment
    /// snapshot that fills the step result.
    #[allow(clippy::too_many_lines)]
    fn leg_invariants_and_state_snapshot(
        &mut self,
        d: &mut Dwelling,
        out: &mut StepResult,
    ) -> Result<()> {
        // Always-on invariant checks — unconditional in all build configurations.
        // These catch unrecoverable data corruption (NaN/Inf) in the two domains
        // where silent propagation would corrupt output records and downstream
        // metrics. O(n_zones + O(1)) per step — cheap enough to run every timestep.

        // Electrical finiteness: NaN or Inf in the electrical solver output is
        // unrecoverable data corruption. The check mirrors the one inside the
        // the always-on check_step_invariants() so that plain release builds
        // still catch it.
        {
            let net_w = d.electrical_solver.net_active_w();
            if !net_w.is_finite() {
                tracing::error!(
                    electrical_net_w = net_w,
                    "electrical solver output is non-finite — quarantining dwelling"
                );
                return Err(HaresError::InvariantViolation {
                    check_name: "electrical_net_finite".to_string(),
                    value: net_w,
                    tolerance: 0.0,
                });
            }
            let net_var = d.electrical_solver.net_reactive_var();
            if !net_var.is_finite() {
                tracing::error!(
                    electrical_net_var = net_var,
                    "electrical solver reactive output is non-finite — quarantining dwelling"
                );
                return Err(HaresError::InvariantViolation {
                    check_name: "electrical_net_finite".to_string(),
                    value: net_var,
                    tolerance: 0.0,
                });
            }

            // Site export limit (always on whenever the run declares one):
            // the coordinated pipeline caps the sources to hold the net at or
            // above `-limit`; this check proves the cap held in one pass. An
            // outage has no export contract to enforce, so it is exempt.
            if let Some(limit_w) = d.sim_config.grid.site_export_limit_w
                && !d.latest_env.grid.grid_outage()
            {
                d.invariant_checker.check_site_export_limit(
                    net_w,
                    d.ports.electrical_totals().load_power_w,
                    d.ports.electrical_totals().generation_power_w,
                    limit_w,
                )?;
            }

            // Islanded-imbalance accounting (honest accounting, not fake
            // physics): while any bus is islanded there is no service
            // connection, so any residual net flow inside a live island is a
            // power-balance violation inside that island: positive = load
            // the island sources failed to cover (would-be phantom import),
            // negative = surplus generation the island could not absorb
            // (would-be phantom export). The totals sum distinct live island
            // components, so a dead main bus never contaminates a live
            // sub-bus island and two disjoint live islands never cancel. Both
            // are 0.0 during normal (grid-connected) operation. See
            // docs/outage-behavior.md.
            refresh_island_component_imbalance(d);
            if d.latest_env.grid.any_bus_islanded()
                && d.island_unserved_w > ISLAND_UNSERVED_WARN_THRESHOLD_W
            {
                // Per-run warn-once: the first occurrence records the
                // scenario warning in the run's warning log (every
                // build) and logs at warn level; unserved load recurs
                // every islanded step, so later occurrences log at
                // debug level. The gate is the dwelling's own, so the
                // next run (a dwelling rebuilt from its blueprint)
                // warns again.
                if !d.island_unserved_warned {
                    d.island_unserved_warned = true;
                    tracing::warn!(
                        step = d.clock.current_step(),
                        island_unserved_w = d.island_unserved_w,
                        "islanded operation: on-site sources are not covering the load \
                             (unserved load; subsequent occurrences logged at debug level)"
                    );
                    d.warnings.push_from(
                        "island",
                        format!(
                            "islanded operation: on-site sources are not covering the load \
                                 (unserved load {} W; subsequent occurrences logged at debug \
                                 level)",
                            d.island_unserved_w
                        ),
                    );
                } else {
                    tracing::debug!(
                        step = d.clock.current_step(),
                        island_unserved_w = d.island_unserved_w,
                        "islanded operation: unserved load"
                    );
                }
            }
        }

        // Zone temperature NaN: silently propagating a NaN zone temperature
        // corrupts output recording, equipment control, and downstream metrics
        // for the remainder of the simulation. EVERY zone is checked,
        // warm-up included: there is no warm-up tolerance, because the run
        // must fail loudly instead of propagating a corrupted initial state;
        // and every non-finite zone is logged before quarantining.
        {
            let mut any_nan = false;
            for zone in &d.latest_env.zones {
                if !zone.temperature_c.is_finite() {
                    any_nan = true;
                    tracing::error!(
                        zone_id = %zone.id,
                        temperature_c = zone.temperature_c,
                        "zone temperature is NaN; quarantining dwelling"
                    );
                }
            }
            if any_nan {
                return Err(HaresError::InvariantViolation {
                    check_name: "zone_temperature_nan".to_string(),
                    value: f64::NAN,
                    tolerance: 0.0,
                });
            }
        }

        // Humidity solver telemetry finiteness: checked after zone_temperature_nan
        // so a NaN zone temperature reports its primary root cause first while any
        // non-finite humidity alpha still fails closed at the step boundary.
        if let Some((key, value)) = d
            .latest_env
            .equipment_telemetry
            .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .and_then(hares_types::Telemetry::non_finite_latch)
        {
            return Err(HaresError::NanDetected {
                step_index: d.clock.current_step(),
                zone_id: None,
                value_name: format!(
                    "telemetry key '{key}' on '{}' (rejected value {value})",
                    hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY
                ),
            });
        }

        d.check_step_invariants(self.dt)?;

        // End of the `invariants` phase; the per-step telemetry snapshot
        // (`state_snapshot` phase) follows.
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::StateSnapshot);
        #[cfg(test)]
        let state_snapshot_alloc_before = thread_allocations();

        // Push observer step snapshot after invariant checks so moisture invariant
        // capture data (populated in check_step_invariants) is available for the snapshot.
        #[cfg(feature = "observe")]
        if let Some(buf) = &mut d.observer_buf {
            // The recycled slot's own zone-update capture refilled in
            // place (a fresh capture only before the slot first carries
            // one): the two Vecs reuse their capacities.
            #[cfg(test)]
            let zone_before = thread_allocations();
            match self.obs_phases.post_zone_update.as_mut() {
                Some(capture) => observer_capture::capture_zone_update_into(capture, &d.latest_env),
                None => {
                    self.obs_phases.post_zone_update =
                        Some(observer_capture::capture_zone_update(&d.latest_env));
                }
            }
            #[cfg(test)]
            d.observe_allocations
                .record(zone_before, ObserveAllocSite::ZoneUpdateCapture);
            #[cfg(all(feature = "observe", debug_assertions))]
            let moisture_invariant = if d.invariant_moisture_capture.is_empty() {
                None
            } else {
                Some(MoistureInvariantCapture {
                    zones: std::mem::take(&mut d.invariant_moisture_capture),
                })
            };
            #[cfg(not(all(feature = "observe", debug_assertions)))]
            let moisture_invariant: Option<MoistureInvariantCapture> = None;
            // The recycled slot's scalars are rewritten here; its phase
            // captures were taken at the step start and (for the
            // equipment phases) written in place, so the slot carries
            // this step's data with its old buffers.
            let mut slot = self
                .obs_slot
                .take()
                .expect("the step's slot was taken at the step start");
            slot.step_index = d.clock.current_step();
            slot.timestamp = d.latest_env.current_time;
            slot.phases = std::mem::take(&mut self.obs_phases);
            slot.actor_skips = self.actor_skips;
            slot.actor_calls = self.actor_calls;
            slot.actor_error_count = self.actor_error_count;
            slot.moisture_invariant = moisture_invariant;
            slot.time_sin = {
                let fhour = d.latest_env.current_time.hour() as f64
                    + d.latest_env.current_time.minute() as f64 / 60.0
                    + d.latest_env.current_time.second() as f64 / 3600.0;
                libm::sin(2.0 * std::f64::consts::PI * fhour / 24.0)
            };
            slot.time_cos = {
                let fhour = d.latest_env.current_time.hour() as f64
                    + d.latest_env.current_time.minute() as f64 / 60.0
                    + d.latest_env.current_time.second() as f64 / 3600.0;
                libm::cos(2.0 * std::f64::consts::PI * fhour / 24.0)
            };
            // The actor telemetry keys: each actor's frozen key list is
            // cached as an Arc at the actor's first observed push (the
            // key set is sealed at the telemetry's construction; an
            // unsealed telemetry never caches) and cloned as an Arc per
            // step, collected into the recycled slot's own Vec (cleared:
            // the capacity stays).
            #[cfg(test)]
            let atk_before = thread_allocations();
            slot.actor_telemetry_keys.clear();
            if d.actor_key_cache.len() != d.actors.len() {
                d.actor_key_cache.clear();
                d.actor_key_cache.resize(d.actors.len(), None);
            }
            for (i, actor) in d.actors.iter().enumerate() {
                let Some(tel) = actor.telemetry() else {
                    continue;
                };
                if let Some(cached) = &d.actor_key_cache[i] {
                    slot.actor_telemetry_keys.push(Arc::clone(cached));
                    continue;
                }
                let mut keys: Vec<String> = tel.keys().map(str::to_string).collect();
                keys.sort();
                let entry = Arc::new((actor.name().to_string(), keys));
                if tel.is_sealed() {
                    d.actor_key_cache[i] = Some(Arc::clone(&entry));
                }
                slot.actor_telemetry_keys.push(entry);
            }
            #[cfg(test)]
            d.observe_allocations
                .record(atk_before, ObserveAllocSite::ActorTelemetryKeys);
            buf.push(slot);
        }

        // Record per-step diagnostic data for post-hoc checks (unmet hours,
        // short-cycling, freezing, simultaneous heating/cooling).  Runs when
        // the observer is active so check data is available for end-of-run
        // analysis.
        #[cfg(feature = "observe")]
        if let Some(accum) = &mut d.diagnostic_accum {
            accum.record_from_state(&d.latest_env.zones, &d.equipment);
        }

        // Equipment-mode interest baseline: capture the snapshot generation
        // the actors just observed — the map as it stands BEFORE this step's
        // end-of-step population overwrites it — so the next step's
        // `EquipmentModeChange` comparison sees two distinct generations
        // (current = this step's snapshot, prev = the one before). The
        // previous shape captured AFTER the population, storing the new
        // snapshot itself: the comparison then read the map against a copy
        // of itself and the interest never fired on any real transition —
        // a registered interest whose trigger never fires is the "silence
        // is not a decision" failure in its purest form. The zone-temperature
        // interests keep the same one-generation-behind contract via the
        // `prior_zone_temps`/`prev_zone_temps` shift register below;
        // equipment modes need only the single previous generation, so a
        // pre-population capture is the whole mechanism. Mid-run adds still
        // fire on first observation: the identity refresh seeds the joining
        // equipment's `equipment_core` entry between steps, after this
        // capture, so the joining step's comparison reads `Some(mode)`
        // against a `prev` that lacks the id.
        d.prev_equipment_modes.clear();
        d.prev_equipment_modes.extend(
            d.latest_env
                .equipment_core
                .iter()
                .map(|(&id, co)| (id, co.state.operating_mode)),
        );

        // Snapshot end-of-timestep equipment state into latest_env so that the
        // NEXT step's actors see the freshest committed state for every
        // equipment that stepped this timestep. Snapshot runs AFTER all
        // equipment phases (Independent + Electrical + Thermal in Step 3) so
        // nothing is one step stale.
        //
        // Snapshot hygiene is enforced at the boundaries that can change it,
        // never here: `install_roster_caches` filters both maps to the live
        // roster on every equipment-set change, and `load_checkpoint` filters
        // the restored maps against the live roster. The per-step
        // retain/reserve that repeated that work every step is gone, so a
        // foreign key reaching this point means some path mutated the
        // equipment set outside the roster funnel; these debug assertions are
        // the guard that keeps such a path from silently feeding stale state
        // to actors. Compiled out in release, where the roster funnel is the
        // only mutation path.
        debug_assert!(
            d.latest_env
                .equipment_core
                .keys()
                .all(|id| d.roster.equipment_ids.contains(id)),
            "equipment_core carries a key outside the live roster"
        );
        debug_assert!(
            d.latest_env
                .equipment_telemetry
                .keys()
                .all(|name| is_live_telemetry_name(&d.equipment_id_by_name, name)),
            "equipment_telemetry carries a key outside the live roster"
        );
        #[cfg(test)]
        let equipment_alloc_before = thread_allocations();
        for idx in 0..d.equipment.len() {
            if d.step_failed[idx] {
                continue;
            }
            d.snapshot_equipment_entry(idx);
        }
        #[cfg(test)]
        d.record_snapshot_allocations(equipment_alloc_before, SnapshotAllocSite::SnapshotEquipment);

        for (i, entry) in d.roster.zone_temp_scratch.iter_mut().enumerate() {
            entry.1 = if let Some(env_idx) = d.roster.recording.zones.zone_env_indices[i] {
                d.latest_env.zones[env_idx].temperature_c
            } else {
                // Zone not found in environment -- should not happen in a correctly
                // built dwelling. Use previous value (initialized to 0.0 at
                // construction, updated each step when the zone is present).
                entry.1
            };
        }

        // HVAC thermal delivery: use component_gains which includes both equipment
        // port contributions and ideal HVAC loads from the thermal solver.
        // Sign convention (EnvelopeComponentGains): positive = heat into zone.
        // cooling_w is negative when cooling (heat removed); .abs() converts to
        // delivered-energy magnitude for the StepResult/public API.
        let gains = d.thermal_solver.component_gains();
        let hvac_heating_w = gains.hvac_heating_w;
        let hvac_cooling_w = gains.hvac_cooling_w.abs();
        // The warm-up load criterion's per-zone daily peaks: the step's
        // total sensible HVAC delivery to each zone (the convective
        // air-side share plus the long-wave radiant share) from the thermal
        // port accumulators, which still hold the step's equipment
        // contributions (ports.zero() runs after record_step). The vectors
        // are reused: `clear` keeps their capacity, so a steady-state step
        // allocates nothing here.
        #[cfg(test)]
        if d.is_warming_up {
            super::warmup::warmup_test_hooks::inject_radiant_hvac(&mut d.ports);
        }
        d.step_hvac_heating_by_zone.clear();
        d.step_hvac_heating_by_zone
            .extend(d.ports.thermal.iter().map(|thermal| {
                (
                    thermal.zone,
                    super::warmup::warmup_hvac_delivery_w(thermal, ThermalCategory::HvacHeating),
                )
            }));
        d.step_hvac_cooling_by_zone.clear();
        d.step_hvac_cooling_by_zone
            .extend(d.ports.thermal.iter().map(|thermal| {
                (
                    thermal.zone,
                    super::warmup::warmup_hvac_delivery_w(thermal, ThermalCategory::HvacCooling)
                        .abs(),
                )
            }));
        if hvac_heating_w < 0.0 {
            tracing::warn!(
                hvac_heating_w = hvac_heating_w,
                "negative HVAC heating delivered — sign error in equipment \
                 port contributions or thermal solver gain inversion"
            );
        }

        let gas_power_w = total_combustion_fuel_w(&d.ports);
        // The completed step's diagnostics are now valid: the fuel flow is
        // captured directly from the live ports (before `ports.zero()` in
        // the output leg) and the component gains were read above. Both
        // gate the observation vocabulary's step-derived channels until the
        // next step starts or a restore clears them.
        d.step_gas_power_w = gas_power_w;
        d.step_diagnostics_valid = true;

        // The step result written in place: the zone temperatures copy
        // through `clone_from`, which reuses the buffer's allocation
        // once it holds the zone count, so a reused result allocates
        // nothing here after the first step.
        out.timestamp = d.latest_env.current_time.naive_local();
        out.net_electric_power_w = d.electrical_solver.net_active_w();
        out.zone_temperatures_c
            .clone_from(&d.roster.zone_temp_scratch);
        out.hvac_heating_w = hvac_heating_w;
        out.hvac_cooling_w = hvac_cooling_w;
        out.gas_power_w = gas_power_w;
        #[cfg(test)]
        d.record_snapshot_allocations(
            state_snapshot_alloc_before,
            SnapshotAllocSite::StateSnapshotPhase,
        );

        Ok(())
    }
    /// The output and accounting leg: Step 5's output recording (whose
    /// callback error latches the run's end), the hot-path allocation
    /// accounting, the billing step and electrical summary capture, the
    /// interest-filter shift registers, the consistency checks,
    /// `ports.zero`, and the clock's advance.
    #[allow(clippy::too_many_lines)]
    fn leg_output_and_accounting(
        &mut self,
        d: &mut Dwelling,
        record_output: bool,
        out: &mut StepResult,
    ) -> Result<()> {
        // Step 5: record outputs to disk (when enabled) and accumulate step results.
        if record_output && let Err(err) = d.record_step(out) {
            // A callback error ends the run the way the failure budget
            // does: latched, so every later step returns it without
            // stepping anything.
            if matches!(err, HaresError::Callback { .. }) {
                d.terminal_error = Some(err.clone());
            }
            return Err(err);
        }
        // End of the `output` phase (Step 5).
        #[cfg(feature = "profiling")]
        self.phase_clock
            .enter(&mut d.profiling, ProfilePhase::Accounting);
        #[cfg(feature = "profiling")]
        {
            let alloc_after = thread_allocations();
            if let (Some(before), Some(after)) = (self.alloc_before, alloc_after) {
                // The counter only ever grows, so the delta is the step's
                // allocation count. Without the counting allocator both
                // reads are `None` and no field is touched. A violating
                // step is counted and reported, never asserted: steps
                // allocate today.
                let delta = after.saturating_sub(before);
                d.profiling.hot_path_allocations =
                    Some(d.profiling.hot_path_allocations.unwrap_or(0) + delta);
                d.profiling.hot_path_alloc_violations =
                    Some(d.profiling.hot_path_alloc_violations.unwrap_or(0) + u64::from(delta > 0));
            }
        }

        // Post-solver: accumulate billing state from metered power.
        // The per-end-use signed flows are summed once: they feed both the
        // electrical summary captured below and, for the EV end use, the
        // tariff's EV sub-meter. A configured `ev_tou_period_name` bills
        // the EV's import at its own rate, so the evaluator needs the EV's
        // share of this step's net flow.
        let mut battery_w = 0.0;
        // The battery's electrical-port net, distinct from the attributed
        // AC flow above: the base-load subtraction removes exactly the
        // battery contribution the port classified as load, while
        // `battery_power_w` reports the grid-facing flow. For a hybrid the
        // two differ by its DC PV legs.
        let mut battery_port_w = 0.0;
        let mut ev_w = 0.0;
        let mut pv_w = 0.0;
        for (idx, eq) in d.equipment.iter().enumerate() {
            let end_use = &eq.descriptor().end_use;
            let Some(co) = d.delivered_output(idx) else {
                continue;
            };
            if *end_use == EndUse::BATTERY {
                // A hybrid battery's grid-facing AC flow excludes its DC PV
                // legs, so a solar-charging pack does not read as
                // discharging; the port net stays the quantity the base load
                // subtracts.
                let port_w = co.flows.electric_w.map_or(0.0, |e| e.signed_w());
                battery_port_w += port_w;
                battery_w += eq.power_attribution().map_or(port_w, |a| a.primary_ac_w);
                if let Some(pv_ac_w) = eq.pv_generation_ac_w() {
                    pv_w -= pv_ac_w;
                }
            } else if *end_use == EndUse::EV {
                ev_w += co.flows.electric_w.map_or(0.0, |e| e.signed_w());
            } else if *end_use == EndUse::PV {
                pv_w += co.flows.electric_w.map_or(0.0, |e| e.signed_w());
            }
        }
        if let Some(ref mut evaluator) = d.tariff_evaluator {
            let net_w = d.electrical_solver.net_active_w();
            let dt_secs = d.latest_env.time_step_secs();
            let tz = evaluator.simulation_start().timezone();
            // The evaluator's contract: step() receives the step's end
            // time, so the period closes on the fold of the step its
            // boundary ends, and the boundary step books to the period it
            // opens.
            let step_end =
                d.latest_env.current_time + Duration::milliseconds((dt_secs * 1000.0) as i64);
            let current_tz = step_end.with_timezone(&tz);
            if let Some(summary) = evaluator.step(net_w, ev_w, dt_secs, current_tz)? {
                d.billing_summaries.push(summary);
            }
        }

        // Capture electrical summary for next step's EnvironmentState in W
        // (SI), the control layer's working unit.
        let net_grid = d.electrical_solver.net_active_w();
        // The electrical summary observation is checked once here, where it
        // is built (the consumers' per-decide PV re-checks were deleted):
        // non-finite is covered by the solver's unconditional screens above,
        // and a negative PV observation (PV equipment drawing power) is an
        // invariant violation.
        if !(-pv_w).is_finite() || (-pv_w) < 0.0 {
            return Err(HaresError::InvariantViolation {
                check_name: "electrical_summary_pv_observation".to_string(),
                value: -pv_w,
                tolerance: 0.0,
            });
        }
        d.prior_electrical_summary = ElectricalSummary {
            pv_generation_w: -pv_w,
            actual_pv_w: -pv_w,
            // Charge-only subtraction for battery and EV alike: discharge
            // power lands in generation_power_w, never in load_power_w, so
            // subtracting a negative (discharging) value here would inflate
            // the non-dispatchable base load. The battery subtracts its port
            // net, not its attributed AC flow, so a hybrid's DC PV legs
            // never leak into the base load an EV's solar tracking reads.
            base_load_w: d.ports.electrical_totals().load_power_w
                - battery_port_w.max(0.0)
                - ev_w.max(0.0),
            net_grid_w: net_grid,
            battery_power_w: battery_w,
            ev_power_w: ev_w,
        };

        // Update previous-step state for interest filtering on the next step.
        // Shift-register: prior ← prev (swap, zero alloc), then prev ← current
        // step's zones (clear + re-insert, zero alloc — reuses existing capacity).
        std::mem::swap(&mut d.prior_zone_temps, &mut d.prev_zone_temps);
        d.prev_zone_temps.clear();
        for zone in &d.latest_env.zones {
            d.prev_zone_temps.insert(zone.id, zone.temperature_c);
        }
        d.prev_price_signal = d.latest_env.price_signal.clone();

        // ORDERING: ports.zero() must come AFTER check_step_invariants() (called above)
        // because the electrical balance check reads d.ports.electrical.load_power_w
        // and generation_power_w to compute the ZIP-adjusted port net.
        // Physics check raised from run_timestep in every build profile: the
        // per-equipment electric sum against the solver total. Both sides see
        // only what each equipment delivered this step.
        {
            let total = d.electrical_solver.net_active_w();
            let sum_equip: f64 = (0..d.equipment.len())
                .filter_map(|idx| d.delivered_output(idx))
                .map(|co| co.flows.electric_w.map_or(0.0, |e| e.net_consumption_w()))
                .sum();
            // The electrical solver scales each bus's load by its own
            // voltage-dependent ZIP factor, so its total is the ZIP-adjusted
            // net while the per-equipment outputs are nominal. Apply the same
            // factor to each bus's load portion before the like-for-like
            // comparison (the identity at the constant-power default,
            // `z == 1.0`).
            let mut sum_equip_zip = sum_equip;
            for &bus in d.roster.bus_topology.buses() {
                let Some(acc) = d.ports.electrical_on_bus(bus) else {
                    continue;
                };
                let bus_scale = d.electrical_solver.bus_load_scale(&d.latest_env.grid, bus);
                sum_equip_zip += acc.load_power_w * (bus_scale - 1.0);
            }
            DwellingTelemetry::verify_consistency(d.clock.current_step(), sum_equip_zip, total)?;
        }
        d.ports.zero();
        let _ = d.clock.next();

        // Invariant: the dwelling RNG must have been consumed during this
        // timestep.  A zero-delta means run_timestep never called
        // advance_dwelling_rng, which would make checkpoint captures
        // reflect a dead RNG state. Debug-build logic check (the advance
        // call above is unconditional and cannot skip).
        #[cfg(debug_assertions)]
        debug_assert!(
            self.rng_consumed_this_step,
            "dwelling RNG was not consumed during timestep"
        );

        // Observe the dwelling RNG state for per-step auditability.
        #[cfg(feature = "observe")]
        tracing::debug!(
            rng_stream = d.rng.get_stream(),
            rng_word_pos = d.rng.get_word_pos(),
            "dwelling RNG state at end of timestep"
        );

        Ok(())
    }
}

/// The island imbalance (W) summed over the distinct live island
/// components: `(unserved, excess)`. A component with no energized bus
/// contributes nothing, so a dead main bus never contaminates a live
/// sub-bus island, and two disjoint live islands (one short, one long)
/// never cancel. A single-bus island is one component, so the result is the
/// pre-sub-bus `net.max(0.0)` / `(-net).max(0.0)` pair on bits.
///
/// `out` is filled in place, one entry per topology component in
/// [`BusTopology::components`] slot order (a component with no energized bus
/// keeps `(0.0, 0.0)`), so the per-component output columns and the
/// checkpoint read the same breakdown the aggregate sums.
fn island_component_imbalance(
    grid: &hares_types::GridState,
    topology: &super::bus_topology::BusTopology,
    solver: &hares_envelope::ElectricalSolver,
    out: &mut Vec<(f64, f64)>,
) -> (f64, f64) {
    let components = topology.components();
    out.clear();
    out.resize(components.len(), (0.0, 0.0));
    // Accumulate each live bus's net into its component's slot first, then
    // split once per component so two buses of one island never cancel into
    // a false unserved/excess pair.
    for &bus in topology.buses() {
        if !grid.bus_energized(bus) {
            continue;
        }
        let Some(component) = topology.live_component_of(bus, grid) else {
            continue;
        };
        let Some(slot) = topology.component_index(component) else {
            continue;
        };
        out[slot].0 += solver.bus_net_active_w(bus);
    }
    let mut unserved_w = 0.0;
    let mut excess_w = 0.0;
    for entry in out.iter_mut() {
        let net_w = entry.0;
        let unserved = net_w.max(0.0);
        let excess = (-net_w).max(0.0);
        *entry = (unserved, excess);
        unserved_w += unserved;
        excess_w += excess;
    }
    (unserved_w, excess_w)
}

/// The island imbalance a restore installs from a staged grid and solver:
/// the aggregate `(unserved, excess)` pair, with `out` filled in place with
/// the per-component breakdown. A non-islanded grid contributes zeros and a
/// zeroed per-component vector, exactly as the step-time refresh leaves it.
/// Phase 1 of a restore calls this so Phase 2 only moves the result.
pub(super) fn island_imbalance_snapshot(
    grid: &hares_types::GridState,
    topology: &super::bus_topology::BusTopology,
    solver: &hares_envelope::ElectricalSolver,
    out: &mut Vec<(f64, f64)>,
) -> (f64, f64) {
    if grid.any_bus_islanded() {
        island_component_imbalance(grid, topology, solver, out)
    } else {
        out.clear();
        out.resize(topology.components().len(), (0.0, 0.0));
        (0.0, 0.0)
    }
}

/// Refreshes the aggregate and per-component island imbalance from the
/// solver's retained per-bus state. The step calls this after the solve;
/// a roster change calls it after dropping departed buses so a checkpoint
/// taken before the next step still describes the current topology.
pub(super) fn refresh_island_component_imbalance(d: &mut Dwelling) {
    let mut component_imbalance = std::mem::take(&mut d.island_component_imbalance);
    let (unserved_w, excess_w) = island_imbalance_snapshot(
        &d.latest_env.grid,
        &d.roster.bus_topology,
        &d.electrical_solver,
        &mut component_imbalance,
    );
    d.island_unserved_w = unserved_w;
    d.island_excess_w = excess_w;
    d.island_component_imbalance = component_imbalance;
}
