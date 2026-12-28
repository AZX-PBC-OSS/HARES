//! The fleet's batch step: one fleet step whose per-home observations land
//! in caller-owned output buffers, with every input checked before a single
//! dwelling mutates.
//!
//! A batch step is atomic where it can be and isolated where it must be. The
//! inputs a step needs (its action rows, its per-home grid voltages, its
//! output buffers) are validated in one serial first phase, so a refused
//! input leaves every dwelling, the step counter and every buffer exactly as
//! the caller left them. Once the inputs are proven, the fleet applies them
//! in home order, steps once through
//! [`SteppableFleet::step_into_with_weather`], and then
//! fills every output's rows in parallel. An ordinary observation error
//! NaN-fills only that failed output's row and records a failure for that
//! output, whereas a step failure fills every output's row with NaN and an
//! observation panic marks the home failed and NaN-fills that output and all
//! subsequent outputs, while its healthy siblings complete normally: one
//! home's failure never turns into a batch that looks like it succeeded, and
//! never into a row carrying the previous step's values.

use std::panic::{self, AssertUnwindSafe};
use std::sync::{Mutex, PoisonError};

use hares_core::{ActionPlan, ActionTargetCache, Dwelling, PreparedActionRow, StepResult};
use hares_types::panic_hook::{self, PanicHookGuard};
use rayon::prelude::*;

use super::steppable::is_dwelling_inactive;
use super::{
    BatchObservationPlan, FleetError, FleetObservationPlan, FleetWeather, Result, SimError,
    SteppableFleet,
};

/// One output buffer offered to a [`SteppableFleet`] batch step: an
/// observation layout and the rows that hold its values.
///
/// The buffer holds one row per dwelling of the fleet the plan was compiled
/// over, `dwellings * n_fields` slots in row-major order, and nothing else.
/// Several outputs may be offered in one step (a meter boundary and a
/// detailed diagnostic plan, say), each filled from the same post-step
/// state.
pub struct BatchOutput<'a> {
    /// The observation layout the buffer's rows hold.
    pub plan: &'a FleetObservationPlan,
    /// The row-major output slots, one row per dwelling.
    pub out: &'a mut [f64],
}

/// One home's failure in a batch step: why its row is not a trustworthy
/// observation of the step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetBatchFailure {
    /// The failed home's fleet index.
    pub dwelling_index: usize,
    /// The failed home's building id.
    pub bldg_id: i64,
    /// The failure's message, the underlying cause's own text.
    pub error: String,
    /// Whether the home was skipped because an earlier failure permanently
    /// ended its run, rather than failing this step.
    pub skipped: bool,
    /// `None` when the home's step failed; `Some(index)` when the observation
    /// written into output `index` failed, whose row the step filled with NaN.
    pub observation_index: Option<usize>,
}

/// The buffers the [`SteppableFleet`] batch-stepping methods fill, held across
/// a stepping loop so a caller pays each per-dwelling buffer once instead of
/// every step: the per-home step results, the per-home prepared action row
/// and its clamp count, and the last step's failures.
///
/// The scratch owns no durable fleet state: every buffer and resolved
/// target list is re-derived from the fleet and the caller's inputs whenever
/// its key changes, so the same scratch serves any fleet of the same roster
/// size. Every per-home buffer is keyed by the dwelling index the fleet is
/// stepped in, never by a position the caller supplies; each per-dwelling
/// [`ActionTargetCache`] keys on `(action_plan_id, dwelling_id, roster_epoch)`
/// (beside the scratch's `(fleet_id, action_plan_id)` key), so a fleet change,
/// plan change, dwelling replacement, or mid-run roster change never reuses
/// stale group membership.
#[derive(Debug, Default)]
pub struct BatchStepScratch {
    step_results: Vec<std::result::Result<StepResult, SimError>>,
    prepared_rows: Vec<PreparedActionRow>,
    clamped_actions: Vec<u64>,
    failures: Vec<FleetBatchFailure>,
    /// The `(fleet_id, action_plan_id)` identity the resolved action-target
    /// caches were expanded under. A fleet or plan change invalidates every
    /// per-dwelling cache even when two fleets share equal local roster
    /// epochs, while a per-dwelling roster mutation invalidates that home's
    /// cache through its own `roster_epoch`.
    action_cache_key: Option<(u64, u64)>,
    action_target_caches: Vec<ActionTargetCache>,
}

impl BatchStepScratch {
    /// The failures of the most recent batch step, in dwelling order and then
    /// output order.
    ///
    /// A step whose inputs were refused returns `Err` and records no failure.
    /// After an `Ok` return, an empty list names a step in which every home
    /// both stepped and observed.
    #[must_use]
    pub fn failures(&self) -> &[FleetBatchFailure] {
        &self.failures
    }

    /// The per-home step results of the most recent completed batch step, in
    /// dwelling order.
    ///
    /// A call refused in its pre-checks returns `Err` before stepping and
    /// leaves this slice describing the previous completed step. An `Ok`
    /// entry is the home's [`StepResult`]; an `Err` entry is the home's
    /// [`SimError`], the same classification [`BatchStepScratch::failures`]
    /// reports alongside it.
    #[must_use]
    pub fn step_results(&self) -> &[std::result::Result<StepResult, SimError>] {
        &self.step_results
    }
}

impl SteppableFleet {
    /// Steps the fleet once and writes every dwelling's observation row into
    /// each of `outputs`.
    ///
    /// `voltages_pu` holds one per-unit grid voltage per dwelling. `actions`
    /// holds the plan and a row-major matrix of one row per dwelling
    /// (`dwellings * plan.n_columns()` values), applied through the plan's own
    /// Phase-1 validation and apply semantics with the scratch's cached
    /// resolved targets ([`ActionPlan::validate_row_cached`] and
    /// [`ActionPlan::apply_row_cached`]). Both are optional; a step with
    /// neither still steps and observes.
    ///
    /// Everything is checked before anything changes: the fleet is not
    /// finished, every output plan belongs to this fleet, every buffer and
    /// row-matrix length is the roster's, every voltage is an accepted
    /// override, and every home's action row validates. A pre-check refusal
    /// leaves every dwelling, [`SteppableFleet::current_step`] and every
    /// output buffer untouched.
    ///
    /// A validated step then applies the inputs, steps once, and observes.
    /// Homes are isolated from each other: an ordinary observation error
    /// NaN-fills only that failed output's row, whereas a step failure
    /// NaN-fills every output's row and an observation panic marks the home
    /// failed and NaN-fills that output and all subsequent outputs. Every
    /// failure is reported through [`BatchStepScratch::failures`], while the
    /// remaining homes complete normally.
    ///
    /// This entry point supplies no weather tick: a fleet with an active
    /// external-weather dwelling is refused in its Phase-1 weather preflight,
    /// the same missing-tick refusal as [`SteppableFleet::step_with_weather`]
    /// with [`FleetWeather::None`]. Use
    /// [`Self::step_batch_into_with_weather`] to supply ticks.
    ///
    /// # Errors
    ///
    /// [`FleetError::AlreadyFinished`] when every configured step has run,
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet, [`FleetError::PlanFleetMismatch`] when an output plan was
    /// compiled over another fleet, the buffer and row-length variants when a
    /// length is not the roster's, [`FleetError::InvalidGridVoltage`] naming
    /// the first refused voltage, [`FleetError::BatchClampedActionLimit`] when
    /// a home's health policy counts clamped actions, and
    /// [`FleetError::ActionRowRejected`] naming the first home whose row is
    /// refused.
    pub fn step_batch_into(
        &mut self,
        outputs: &mut [BatchOutput<'_>],
        voltages_pu: Option<&[f64]>,
        actions: Option<(&ActionPlan, &[f64])>,
        scratch: &mut BatchStepScratch,
    ) -> Result<()> {
        self.step_batch_into_with_weather(
            FleetWeather::None,
            outputs,
            voltages_pu,
            actions,
            scratch,
        )
    }

    /// Steps the fleet once with the supplied weather argument and writes
    /// every dwelling's observation row into each of `outputs`.
    ///
    /// This is [`Self::step_batch_into`] with the one-shot weather argument
    /// of [`SteppableFleet::step_into_with_weather`]. The weather preflight
    /// runs in Phase 1 with the other input checks, before any voltage or
    /// action row applies and before any step-result buffer is resized or
    /// any dwelling mutates: a refused weather argument leaves every
    /// dwelling, [`SteppableFleet::current_step`], every output buffer and
    /// every already-applied input exactly as the caller left them, and
    /// latches no `terminal_error`. A tick supplied for an inactive premise
    /// (failed by a panic or ended by a `terminal_error`) still undergoes
    /// physical validation while its timestamp check is skipped, matching
    /// [`SteppableFleet::step_into_with_weather`].
    ///
    /// # Errors
    ///
    /// The causes [`Self::step_batch_into`] carries, plus the weather
    /// refusal causes of [`SteppableFleet::step_with_weather`].
    pub fn step_batch_into_with_weather(
        &mut self,
        weather: FleetWeather<'_>,
        outputs: &mut [BatchOutput<'_>],
        voltages_pu: Option<&[f64]>,
        actions: Option<(&ActionPlan, &[f64])>,
        scratch: &mut BatchStepScratch,
    ) -> Result<()> {
        // The failure list belongs to this call alone: a refused call
        // reports none, so the accessor always describes the last step.
        scratch.failures.clear();

        // Phase 1: every input, checked in full before anything changes.
        self.check_not_poisoned()?;
        if self.is_finished() {
            return Err(FleetError::AlreadyFinished {
                total_steps: self.total_steps,
            });
        }
        self.preflight_weather(weather)?;
        let n_dwellings = self.dwellings.len();

        for (observation_index, output) in outputs.iter().enumerate() {
            output.plan.check_fleet(self)?;
            let width = output.plan.batch().n_fields();
            if n_dwellings.checked_mul(width) != Some(output.out.len()) {
                return Err(FleetError::BatchOutputLength {
                    observation_index,
                    dwellings: n_dwellings,
                    width,
                    got: output.out.len(),
                });
            }
        }

        if let Some(voltages_pu) = voltages_pu {
            if voltages_pu.len() != n_dwellings {
                return Err(FleetError::BatchVoltageLength {
                    expected: n_dwellings,
                    got: voltages_pu.len(),
                });
            }
            for (index, &voltage_pu) in voltages_pu.iter().enumerate() {
                if !hares_core::validate_grid_voltage_pu(voltage_pu) {
                    return Err(super::steppable::invalid_grid_voltage(index, voltage_pu));
                }
            }
        }

        if let Some((plan, rows)) = actions {
            let width = plan.n_columns();
            if n_dwellings.checked_mul(width) != Some(rows.len()) {
                return Err(FleetError::BatchActionLength {
                    dwellings: n_dwellings,
                    width,
                    got: rows.len(),
                });
            }
            // A clamp count lands through the run's health policy, which can
            // end a run part-way through a row; a batch that cannot report
            // that atomically refuses the fleet instead.
            for (index, dwelling) in self.dwellings.iter().enumerate() {
                if dwelling
                    .sim_config()
                    .health_policy
                    .max_clamped_actions
                    .is_some()
                {
                    return Err(FleetError::BatchClampedActionLimit {
                        index,
                        bldg_id: dwelling.bldg_id,
                    });
                }
            }
            // A plan with no columns names no control: there is no row to
            // validate and nothing to queue, so the step records no
            // external-input override on the homes.
            if width > 0 {
                // One prepared row and target cache per home: the clamp and
                // expansion belong to the home the caller wrote for, so no
                // home ever applies its neighbour's values.
                prepare_scratch_rows(scratch, n_dwellings);
                let cache_key = (self.fleet_id, plan.action_plan_id());
                if scratch.action_cache_key != Some(cache_key) {
                    scratch.action_cache_key = Some(cache_key);
                    for cache in &mut scratch.action_target_caches {
                        cache.invalidate();
                    }
                }
                scratch
                    .action_target_caches
                    .resize_with(n_dwellings, ActionTargetCache::default);
                for (index, dwelling) in self.dwellings.iter().enumerate() {
                    let row = &rows[index * width..(index + 1) * width];
                    scratch.clamped_actions[index] = plan
                        .validate_row_cached(
                            dwelling,
                            row,
                            &mut scratch.prepared_rows[index],
                            &mut scratch.action_target_caches[index],
                        )
                        .map_err(|source| FleetError::ActionRowRejected {
                            index,
                            bldg_id: dwelling.bldg_id,
                            source,
                        })?;
                }
            }
        }

        // Phase 2: apply, in home order, skipping a home an earlier failure
        // already ended.
        if let Some(voltages_pu) = voltages_pu {
            for (index, &voltage_pu) in voltages_pu.iter().enumerate() {
                if is_dwelling_inactive(&self.dwellings[index]) {
                    continue;
                }
                self.set_grid_voltage(index, voltage_pu)?;
            }
        }
        if let Some((plan, _)) = actions
            && plan.n_columns() > 0
        {
            for (index, dwelling) in self.dwellings.iter_mut().enumerate() {
                if is_dwelling_inactive(dwelling) {
                    continue;
                }
                plan.apply_row_cached(
                    dwelling,
                    &scratch.prepared_rows[index],
                    scratch.clamped_actions[index],
                    &mut scratch.action_target_caches[index],
                )
                .map_err(|source| FleetError::ActionRowRejected {
                    index,
                    bldg_id: dwelling.bldg_id,
                    source,
                })?;
            }
        }

        // Phase 3: the fleet's own step with the preflighted weather.
        self.step_into_preflighted(weather, &mut scratch.step_results)?;

        // Phase 4: the step's failures, then every output's rows. The
        // failure list is taken out of the scratch so the parallel
        // observation pass can append to it without borrowing the result
        // buffers it reads; it goes back at the end with its capacity.
        for (index, (dwelling, result)) in
            self.dwellings.iter().zip(&scratch.step_results).enumerate()
        {
            if let Err(error) = result {
                scratch.failures.push(FleetBatchFailure {
                    dwelling_index: index,
                    bldg_id: dwelling.bldg_id,
                    error: error.to_string(),
                    skipped: matches!(error, SimError::Skipped { .. }),
                    observation_index: None,
                });
            }
        }

        let step_pool = self.step_pool.as_ref();
        let dwellings = &mut self.dwellings;
        let step_results = &scratch.step_results;
        let collected = Mutex::new(std::mem::take(&mut scratch.failures));
        let _guard = PanicHookGuard::new();
        for (observation_index, output) in outputs.iter_mut().enumerate() {
            let plan = output.plan.batch();
            let width = plan.n_fields();
            if width == 0 {
                // A zero-field plan fills nothing, and Rayon refuses a
                // zero-width chunk.
                continue;
            }
            let rows = &mut *output.out;
            if let Some(pool) = step_pool {
                pool.install(|| {
                    observe_output(
                        &mut *dwellings,
                        step_results,
                        plan,
                        observation_index,
                        rows,
                        &collected,
                    );
                });
            } else {
                observe_output(
                    &mut *dwellings,
                    step_results,
                    plan,
                    observation_index,
                    rows,
                    &collected,
                );
            }
        }
        let mut failures = collected
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        // The parallel pass appends in completion order; the caller reads one
        // deterministic order, home by home and output by output.
        failures
            .sort_unstable_by_key(|failure| (failure.dwelling_index, failure.observation_index));
        scratch.failures = failures;

        Ok(())
    }
}

/// Sizes the per-home action scratch to `n_dwellings`: the first call
/// allocates, every later call reuses the buffers in place.
fn prepare_scratch_rows(scratch: &mut BatchStepScratch, n_dwellings: usize) {
    scratch
        .prepared_rows
        .resize_with(n_dwellings, PreparedActionRow::new);
    scratch.clamped_actions.resize(n_dwellings, 0);
}

/// Fills every dwelling's row of one output from the step that just ran.
///
/// A home that has permanently failed, or whose step failed, has no
/// post-step state worth reading, so its row is NaN rather than the previous
/// step's values. A home whose observation fails or panics has its row
/// NaN-filled and is reported; a panic also marks the home permanently
/// failed, so every later output and step treats its rows the same way.
fn observe_output(
    dwellings: &mut [Dwelling],
    step_results: &[std::result::Result<StepResult, SimError>],
    plan: &BatchObservationPlan,
    observation_index: usize,
    rows: &mut [f64],
    failures: &Mutex<Vec<FleetBatchFailure>>,
) {
    let width = plan.n_fields();
    let dwelling_plans = plan.dwelling_plans();
    debug_assert_eq!(dwellings.len(), step_results.len());
    debug_assert_eq!(dwellings.len(), dwelling_plans.len());
    debug_assert_eq!(rows.len(), dwellings.len() * width);

    dwellings
        .par_iter_mut()
        .zip(step_results.par_iter())
        .zip(rows.par_chunks_exact_mut(width))
        .enumerate()
        .for_each(|(index, ((dwelling, step_result), row))| {
            // A home that failed this step, or an earlier step or output,
            // has no post-step state worth reading: its row is NaN.
            if step_result.is_err() || dwelling.failed {
                row.fill(f64::NAN);
                return;
            }
            let observed = panic::catch_unwind(AssertUnwindSafe(|| {
                dwelling.observe_into(&dwelling_plans[index], row)
            }));
            let error = match observed {
                Ok(Ok(())) => return,
                Ok(Err(source)) => source.to_string(),
                Err(payload) => {
                    dwelling.failed = true;
                    panic_hook::panic_payload_to_string(payload)
                }
            };
            row.fill(f64::NAN);
            let failure = FleetBatchFailure {
                dwelling_index: index,
                bldg_id: dwelling.bldg_id,
                error,
                skipped: false,
                observation_index: Some(observation_index),
            };
            failures
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(failure);
        });
}
