//! The warm-up convergence runner: EnergyPlus's warm-up criteria over the
//! first day's replay, the outcome writes on every return path, production-state
//! restoration, and the public entry's replay blocker.

use hares_tariff::{BillingPeriodSummary, TariffEvaluator, TariffSnapshot};
use hares_types::{HaresError, HealthEvent, ZoneId};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use super::{Dwelling, Result, StepResult, steps_per_day_exact};
use crate::health::{WarmupOutcome, WarmupResiduals};

/// The dwelling's warm-up convergence runner.
///
/// The runner owns the convergence loop, production-state capture and
/// restoration, and the outcome writes: the
/// per-day records, the EnergyPlus comparison, the mid-warm-up failure
/// paths (a step error, a non-finite residual), the convergence return,
/// the non-convergence warning and policy violation, and the
/// `RunHealth::warmup` outcome on every return path once warm-up runs.
/// The outcome and residual types are the health module's own
/// ([`WarmupOutcome`], [`WarmupResiduals`]); the runner invents no second
/// representation.
pub(super) struct WarmupRunner;

/// The production random, actor decision, and tariff state that warm-up
/// replays must not consume. Equipment stochastic sources are rewound through
/// their existing reset hook; equipment thermal state and the prior step's
/// electrical summary are warm-up's product and are not restored.
pub(super) struct ProductionState {
    rng_seed: [u8; 32],
    rng_stream: u64,
    rng_word_pos: u128,
    actor_states: Vec<Vec<u8>>,
    price_signal_applied: bool,
    tariff_state: Option<TariffSnapshot>,
    billing_summaries: Vec<BillingPeriodSummary>,
}

impl WarmupRunner {
    /// Capture production's current state before warm-up draws from any
    /// random stream or advances any actor's decision state.
    pub(super) fn capture_production_state(dwelling: &Dwelling) -> Result<ProductionState> {
        let actor_states = dwelling
            .actors
            .iter()
            .map(|actor| actor.save_state())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| {
                HaresError::Dwelling(format!("the pre-warm-up actor snapshot failed: {err}"))
            })?;
        Ok(ProductionState {
            rng_seed: dwelling.rng.get_seed(),
            rng_stream: dwelling.rng.get_stream(),
            rng_word_pos: dwelling.rng.get_word_pos(),
            actor_states,
            price_signal_applied: dwelling.price_signal_applied,
            tariff_state: dwelling
                .tariff_evaluator
                .as_ref()
                .map(TariffEvaluator::snapshot_state),
            billing_summaries: dwelling.billing_summaries.clone(),
        })
    }

    /// Restore production's pre-warm-up random, actor decision, pending-price,
    /// and tariff state: replay days never change the production sequence or
    /// bill. Every actor, equipment stream, and the dwelling RNG is restored even
    /// when one actor's `load_state` fails: a short-circuiting `?` would strand
    /// later actors, the equipment, and the RNG holding warm-up's draws.
    pub(super) fn restore_production_state(
        dwelling: &mut Dwelling,
        state: ProductionState,
    ) -> Result<()> {
        let mut failures: Vec<String> = Vec::new();
        for (actor, state) in dwelling.actors.iter_mut().zip(&state.actor_states) {
            if let Err(err) = actor.load_state(state) {
                failures.push(format!(
                    "the post-warm-up restore of actor '{}' failed: {err}",
                    actor.name()
                ));
            }
        }
        for eq in &mut dwelling.equipment {
            eq.reset_stochastic_state();
            if let Some(err) = eq.take_pending_error() {
                // A host equipment's non-`Result` reset cannot return its
                // failure; the pending error is surfaced here and latched so
                // the run cannot proceed with an unwound stochastic source.
                failures.push(format!(
                    "the post-warm-up reset of equipment '{}' failed: {err}",
                    eq.descriptor().name
                ));
                if dwelling.terminal_error.is_none() {
                    dwelling.terminal_error = Some(err);
                }
            }
        }
        // Production restarts at step 0, so interest filters must see the
        // same empty history as a fresh run rather than warm-up's last days.
        dwelling.prev_zone_temps.clear();
        dwelling.prior_zone_temps.clear();
        dwelling.prev_equipment_modes.clear();
        dwelling.prev_price_signal = Default::default();
        // An explicit price is a one-production-step input. Warm-up must not
        // consume its precedence over the attached tariff.
        dwelling.price_signal_applied = state.price_signal_applied;
        let mut restored_rng = ChaCha8Rng::from_seed(state.rng_seed);
        restored_rng.set_stream(state.rng_stream);
        restored_rng.set_word_pos(state.rng_word_pos);
        dwelling.rng = restored_rng;
        // Warm-up's accounting is replay work, not production consumption.
        // Restore the tariff cursor, open-period accruals, and closed periods
        // so the first production step prices and bills from the state the
        // caller had before warm-up.
        if let Some(snapshot) = &state.tariff_state {
            match TariffEvaluator::from_snapshot(snapshot) {
                Ok(evaluator) => dwelling.tariff_evaluator = Some(evaluator),
                Err(err) => failures.push(format!(
                    "the post-warm-up restore of the tariff evaluator failed: {err}"
                )),
            }
        }
        dwelling.billing_summaries = state.billing_summaries;
        // The replay's last step is not production's initial step. Both the
        // build and public warm-up entries return through this restore, so
        // invalidate the transient diagnostics here before either rewinds
        // the production clock to step 0.
        dwelling.step_diagnostics_valid = false;
        dwelling.step_gas_power_w = 0.0;
        dwelling.dr_non_addressable_signals = 0;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(HaresError::Dwelling(failures.join("; ")))
        }
    }

    /// The public entry's body: refuse a run that has already committed a
    /// production step or whose clock cannot replay before changing anything,
    /// capture production's stochastic state, record the
    /// state-restored replay blocker (a warm-up replay is not a production
    /// step the checkpoint's audit may count), run the convergence loop, then
    /// restore that state and rewind the production clock on both the success
    /// and failure paths.
    pub(super) fn run_converged(
        dwelling: &mut Dwelling,
        warmup: &hares_input::WarmupConfig,
    ) -> Result<u32> {
        if dwelling.is_external_weather() {
            return Err(HaresError::Simulation(
                "external-weather dwelling cannot run a warm-up replay: no repeatable weather \
                 series exists; configure warmup = \"disabled\""
                    .to_string(),
            ));
        }
        if dwelling.clock.current_step() != 0 {
            return Err(HaresError::Simulation(format!(
                "warm-up must run before production stepping; the dwelling has already \
                 committed {} production step(s), whose thermal and run state a replay cannot \
                 reconstruct",
                dwelling.clock.current_step()
            )));
        }
        Self::ensure_clock_can_replay(dwelling)?;
        let production_state = Self::capture_production_state(dwelling)?;
        dwelling.record_replay_blocker(hares_types::ReplayBlocker::StateRestored);
        let run_result = Self::run_silent(dwelling, warmup);
        // Warm-up replays the first day; its steps are not production steps.
        // The build installs a fresh production clock after `run_silent`, and
        // the public entry owes its caller the same full configured horizon.
        // A non-latching warm-up error must not strand the caller's dwelling
        // mid-replay, so restore and rewind on every path.
        let restore_result = Self::restore_production_state(dwelling, production_state);
        dwelling.clock.current_step = 0;
        match (run_result, restore_result) {
            (Ok(days), Ok(())) => Ok(days),
            (Ok(_), Err(restore_err)) => Err(restore_err),
            (Err(primary_err), Ok(())) => Err(primary_err),
            (Err(primary_err), Err(restore_err)) => {
                // The typed primary error is what the caller acts on; the
                // secondary restore failure must not be swallowed, so it is
                // logged and recorded as a warning beside it.
                tracing::error!(
                    primary_error = %primary_err,
                    restore_error = %restore_err,
                    "warm-up failed and the post-warm-up restore also failed; \
                     returning the warm-up failure"
                );
                dwelling.warnings.push_from(
                    "warmup",
                    format!(
                        "the post-warm-up restore failed after warm-up also failed: \
                         warm-up error: {primary_err}; restore error: {restore_err}"
                    ),
                );
                Err(primary_err)
            }
        }
    }

    /// The replay's step count, or the refusal a too-short clock earns
    /// before warm-up changes any state.
    fn ensure_clock_can_replay(dwelling: &Dwelling) -> Result<u64> {
        let steps_per_day = steps_per_day_exact(dwelling.clock.time_res.num_milliseconds())?;

        // The replay advances the dwelling's clock one full day of steps
        // from step 0 every iteration. A clock whose horizon cannot hold
        // that day (a skipped Feb 29 can shorten a sub-day production
        // horizon's step count below one day's steps) would make
        // `Dwelling::run_timestep_inner` reject a step once
        // `current_step >= total_steps` with
        // `Simulation("simulation already reached configured end")`, failing
        // the replay after it has already mutated warm-up state: refuse
        // before any state changes instead. The build's own warm-up runs on
        // an assembly clock widened to the replay's mapped end, so this only
        // refuses a post-build call on a dwelling too short to replay.
        if dwelling.clock.total_steps() < steps_per_day {
            return Err(HaresError::Simulation(format!(
                "the dwelling's clock holds {} steps but warm-up's replay needs a \
                 full day's {steps_per_day}: run warm-up while building the dwelling \
                 so the assembly clock spans the replay",
                dwelling.clock.total_steps()
            )));
        }
        Ok(steps_per_day)
    }

    /// The convergence loop's body, the record nothing path: the build's
    /// own warm-up runs through here (a caller's
    /// [`Dwelling::run_warmup_converged`] records the state-restored replay
    /// blocker first, the build's own warm-up records nothing).
    pub(super) fn run_silent(
        dwelling: &mut Dwelling,
        warmup: &hares_input::WarmupConfig,
    ) -> Result<u32> {
        if dwelling.is_external_weather() {
            return Err(HaresError::Simulation(
                "external-weather dwelling cannot run a warm-up replay: no repeatable weather \
                 series exists; configure warmup = \"disabled\""
                    .to_string(),
            ));
        }
        let steps_per_day = Self::ensure_clock_can_replay(dwelling)?;

        dwelling.is_warming_up = true;

        // Previous day's per-zone daily max/min temperatures and daily peak
        // HVAC delivery: the residual baseline. EnergyPlus keeps one record
        // per zone (`MaxTempZone`, `MinTempZone`, `MaxHeatLoadZone`,
        // `MaxCoolLoadZone` and their `PrevDay` pairs,
        // `HeatBalanceManager.cc:3237-3247`, `:2888-2890`).
        let mut prev_day: Option<WarmupDayRecord> = None;
        // Residuals of the final day (recorded on health at the return paths)
        // and the zones whose final-day comparison failed any of the four
        // checks (named in the non-convergence warning).
        let mut final_residuals: Option<WarmupResiduals> = None;
        let mut failing_zones: Vec<ZoneId> = Vec::new();

        // One step result for the whole warm-up: the loop drops each
        // step's result unread (the convergence reads the dwelling's own
        // per-step fields below, never the step result), and every field
        // is overwritten per step, so the loop's steady state allocates
        // nothing for it (the `simulate_inner` loop's shape).
        let mut step_result = StepResult::default();

        for day in 1..=warmup.max_days {
            // Record the day: per-zone daily extremes and daily peak HVAC
            // delivery, accumulated per step below.
            let mut record = WarmupDayRecord::new(&dwelling.latest_env.zones);

            // Reset clock to start of first day for weather replay.
            // Thermal state carries forward from previous iteration:
            // initial conditions for each warmup day are the final
            // conditions from the previous warmup day.
            dwelling.clock.current_step = 0;

            for _ in 0..steps_per_day {
                if let Err(err) = dwelling.run_timestep_into(false, &mut step_result) {
                    // The run failed mid-warm-up: exit warm-up mode and
                    // record the outcome honestly (stopped during
                    // `day`, not converged) before propagating.
                    dwelling.is_warming_up = false;
                    dwelling.health.warmup = WarmupOutcome::Ran {
                        days_run: day,
                        converged: false,
                        residuals: final_residuals.clone(),
                    };
                    return Err(err);
                }
                for (i, zone) in dwelling.latest_env.zones.iter().enumerate() {
                    record.max_t[i] = record.max_t[i].max(zone.temperature_c);
                    record.min_t[i] = record.min_t[i].min(zone.temperature_c);
                }
                for &(zone, heating_w) in &dwelling.step_hvac_heating_by_zone {
                    if let Some(i) = record.zone_index(zone) {
                        record.peak_heating_w[i] = record.peak_heating_w[i].max(heating_w);
                    }
                }
                for &(zone, cooling_w) in &dwelling.step_hvac_cooling_by_zone {
                    if let Some(i) = record.zone_index(zone) {
                        record.peak_cooling_w[i] = record.peak_cooling_w[i].max(cooling_w);
                    }
                }
            }

            // The test hook: a recorded day quantity overwritten with a
            // non-finite value after the day's record completes, while the
            // zone's own state stays finite, so the next day's comparison
            // meets the NaN residual.
            #[cfg(test)]
            warmup_test_hooks::overwrite_recorded_day(day, &mut record);

            if let Some(prev) = &prev_day {
                let comparison = compare_warmup_days(
                    prev,
                    &record,
                    dwelling.latest_env.zones.iter().map(|z| z.id),
                    day,
                    warmup,
                );
                let comparison = match comparison {
                    Ok(comparison) => comparison,
                    // The comparison itself failed (a non-finite residual):
                    // record the outcome honestly before the failure
                    // propagates, the way the mid-day failure path does.
                    Err(err) => {
                        dwelling.is_warming_up = false;
                        dwelling.health.warmup = WarmupOutcome::Ran {
                            days_run: day,
                            converged: false,
                            residuals: final_residuals.clone(),
                        };
                        return Err(err);
                    }
                };
                let DayComparison {
                    converged,
                    residuals,
                    failing,
                } = comparison;
                final_residuals = Some(residuals);
                failing_zones = failing;
                // EnergyPlus's per-day trace: the four residuals of every
                // zone.
                if tracing::enabled!(tracing::Level::DEBUG) {
                    for (i, zone) in dwelling.latest_env.zones.iter().enumerate() {
                        tracing::debug!(
                            day,
                            zone = %zone.id,
                            max_temperature_c = (record.max_t[i] - prev.max_t[i]).abs(),
                            min_temperature_c = (record.min_t[i] - prev.min_t[i]).abs(),
                            heating_load = warmup_load_residual(
                                record.peak_heating_w[i],
                                prev.peak_heating_w[i],
                            ),
                            cooling_load = warmup_load_residual(
                                record.peak_cooling_w[i],
                                prev.peak_cooling_w[i],
                            ),
                            converged,
                            "warm-up day comparison"
                        );
                    }
                }

                if converged && day >= warmup.min_days {
                    tracing::info!(days = day, "warm-up converged by the EnergyPlus criteria");
                    dwelling.is_warming_up = false;
                    dwelling.health.warmup = WarmupOutcome::Ran {
                        days_run: day,
                        converged: true,
                        residuals: final_residuals.clone(),
                    };
                    return Ok(day);
                }
            }

            prev_day = Some(record);
        }

        dwelling.is_warming_up = false;

        // Honest warning surface: the run proceeded without a converged
        // initial state, so the non-convergence is counted in health AND
        // pushed as a run warning naming the zones whose checks failed
        // (the worst-residual zone when none individually fails).
        dwelling.health.warmup = WarmupOutcome::Ran {
            days_run: warmup.max_days,
            converged: false,
            residuals: final_residuals.clone(),
        };
        let warned_zones = if failing_zones.is_empty() {
            final_residuals
                .as_ref()
                .map(|r| vec![r.worst_zone])
                .unwrap_or_default()
        } else {
            failing_zones
        };
        dwelling.warnings.push_from(
            "warmup",
            format!(
                "warm-up failed to converge within {} days by the EnergyPlus criteria \
                 (temperature tolerance {} delta C, loads tolerance {}); proceeding with \
                 current thermal state; zones failing a check: {warned_zones:?}",
                warmup.max_days, warmup.temperature_tolerance_c, warmup.loads_tolerance
            ),
        );
        tracing::warn!(
            days = warmup.max_days,
            "warm-up failed to converge within {} days by the EnergyPlus criteria; \
             proceeding with current thermal state",
            warmup.max_days
        );
        // The policy's warm-up requirement is checked when warm-up ends:
        // a non-converged warm-up fails the run (counted first, as above),
        // with the step index None (warm-up is not a step of the run).
        if dwelling.sim_config.health_policy.require_warmup_convergence {
            return Err(
                dwelling.latch_health_violation(HaresError::HealthPolicyViolation {
                    event: HealthEvent::WarmupNotConverged,
                    step_index: None,
                    origin: "warmup".to_string(),
                    count: 1,
                    limit: 0,
                }),
            );
        }
        Ok(warmup.max_days)
    }
}

/// EnergyPlus's `MinLoad` for the warm-up convergence check: both days'
/// daily peak loads are floored here before the relative comparison, so a
/// low-load day cannot produce a huge percentage difference
/// (`HeatBalanceManager.cc:3320`).
const WARMUP_MIN_LOAD_W: f64 = 100.0;

/// The peak load at or below which the load check passes without a
/// comparison: "make sure load big enough to divide"
/// (`HeatBalanceManager.cc:3350`, `:3366`).
const WARMUP_LOAD_FLOOR_W: f64 = 1e-4;

/// One warm-up day's per-zone record: the daily maximum and minimum zone
/// air temperature and the daily peak HVAC heating and cooling delivered
/// to the zone, the per-zone values behind the run's
/// `HVAC Heating Delivered - {zone} (W)` and `HVAC Cooling Delivered -
/// {zone} (W)` columns. Indexed with `latest_env.zones`; `zone_ids` is
/// captured alongside for the per-zone lookup by id.
pub(crate) struct WarmupDayRecord {
    max_t: Vec<f64>,
    min_t: Vec<f64>,
    peak_heating_w: Vec<f64>,
    peak_cooling_w: Vec<f64>,
    zone_ids: Vec<ZoneId>,
}

impl WarmupDayRecord {
    fn new(zones: &[hares_types::ZoneState]) -> Self {
        Self {
            max_t: vec![f64::NEG_INFINITY; zones.len()],
            min_t: vec![f64::INFINITY; zones.len()],
            peak_heating_w: vec![0.0; zones.len()],
            peak_cooling_w: vec![0.0; zones.len()],
            zone_ids: zones.iter().map(|z| z.id).collect(),
        }
    }

    fn zone_index(&self, zone: ZoneId) -> Option<usize> {
        self.zone_ids.iter().position(|&z| z == zone)
    }
}

/// EnergyPlus's load residual for one zone's daily peak: when today's peak
/// exceeds the 1e-4 W floor-of-record threshold, both days' peaks are
/// floored at 100 W and the relative change is the residual; at or below
/// it, the check passes and the residual is 0.0
/// (`HeatBalanceManager.cc:3350-3364`, `:3366-3380`).
fn warmup_load_residual(today_w: f64, yesterday_w: f64) -> f64 {
    if today_w > WARMUP_LOAD_FLOOR_W {
        let today = today_w.max(WARMUP_MIN_LOAD_W).abs();
        let yesterday = yesterday_w.max(WARMUP_MIN_LOAD_W).abs();
        (today - yesterday).abs() / today
    } else {
        0.0
    }
}

/// One day's four zone checks: whether every zone's checks pass, the
/// recorded residuals of the worst zone (largest daily-max temperature
/// residual, its own loads beside it), and the zones failing a check.
struct DayComparison {
    converged: bool,
    residuals: WarmupResiduals,
    failing: Vec<ZoneId>,
}

/// Compares two warm-up days' records by the EnergyPlus criteria, every
/// zone (`HeatBalanceManager.cc:3330-3380`): the daily maximum and minimum
/// temperature change against the temperature tolerance and the daily peak
/// heating and cooling delivered against the loads tolerance with the
/// 100 W floor. A non-finite residual is not a comparison result: the
/// comparison fails the run with `NanDetected` naming the zone and the
/// warm-up day.
fn compare_warmup_days(
    prev: &WarmupDayRecord,
    today: &WarmupDayRecord,
    zone_ids: impl Iterator<Item = ZoneId>,
    day: u32,
    warmup: &hares_input::WarmupConfig,
) -> Result<DayComparison> {
    let mut converged = true;
    let mut failing = Vec::new();
    let mut worst_index = 0usize;
    let mut worst_max_t = f64::MIN;
    let mut residuals_of_worst: Option<WarmupResiduals> = None;

    for (i, zone_id) in zone_ids.enumerate() {
        let d_max = (today.max_t[i] - prev.max_t[i]).abs();
        let d_min = (today.min_t[i] - prev.min_t[i]).abs();
        let heating = warmup_load_residual(today.peak_heating_w[i], prev.peak_heating_w[i]);
        let cooling = warmup_load_residual(today.peak_cooling_w[i], prev.peak_cooling_w[i]);
        if !d_max.is_finite() || !d_min.is_finite() {
            return Err(HaresError::NanDetected {
                step_index: u64::from(day),
                zone_id: Some(zone_id),
                value_name: format!(
                    "warm-up day {day} daily temperature extreme against the previous day"
                ),
            });
        }
        if !heating.is_finite() || !cooling.is_finite() {
            return Err(HaresError::NanDetected {
                step_index: u64::from(day),
                zone_id: Some(zone_id),
                value_name: format!("warm-up day {day} daily peak HVAC delivery"),
            });
        }
        let zone_converged = d_max <= warmup.temperature_tolerance_c
            && d_min <= warmup.temperature_tolerance_c
            && heating <= warmup.loads_tolerance
            && cooling <= warmup.loads_tolerance;
        if !zone_converged {
            converged = false;
            failing.push(zone_id);
        }
        if d_max > worst_max_t {
            worst_max_t = d_max;
            worst_index = i;
            residuals_of_worst = Some(WarmupResiduals {
                worst_zone: zone_id,
                max_temperature_c: d_max,
                min_temperature_c: d_min,
                heating_load: heating,
                cooling_load: cooling,
            });
        }
    }

    let residuals = residuals_of_worst.unwrap_or_else(|| {
        // No zones: nothing to compare; the record names zone 0 with zero
        // residuals so the outcome still carries the type's invariants.
        WarmupResiduals {
            worst_zone: today
                .zone_ids
                .first()
                .copied()
                .unwrap_or(ZoneId(u16::try_from(worst_index).unwrap_or(u16::MAX))),
            max_temperature_c: 0.0,
            min_temperature_c: 0.0,
            heating_load: 0.0,
            cooling_load: 0.0,
        }
    });
    Ok(DayComparison {
        converged,
        residuals,
        failing,
    })
}

/// The warm-up tests' injection hook: a recorded day quantity overwritten
/// with NaN while the zone's own state stays finite, so the day-over-day
/// comparison (not the per-step NaN check) meets the non-finite residual.
/// The state is thread-local: a dwelling's warm-up runs on its building
/// thread, and two tests' warm-ups must never share an arming.
#[cfg(test)]
pub(crate) mod warmup_test_hooks {
    use std::cell::Cell;

    thread_local! {
        static NAN_MAX_DAY: Cell<u32> = const { Cell::new(0) };
        static NAN_MAX_ZONE: Cell<u32> = const { Cell::new(u32::MAX) };
    }

    /// Arms the hook: on warm-up day `day`, the named zone's recorded daily
    /// maximum temperature becomes NaN.
    pub(crate) fn arm_nan_daily_max(day: u32, zone: u16) {
        NAN_MAX_DAY.with(|cell| cell.set(day));
        NAN_MAX_ZONE.with(|cell| cell.set(u32::from(zone)));
    }

    /// The hook itself, called at the day record's completion.
    pub(crate) fn overwrite_recorded_day(record_day: u32, record: &mut super::WarmupDayRecord) {
        let armed = NAN_MAX_DAY.with(Cell::get);
        if armed != 0 && armed == record_day {
            let zone = NAN_MAX_ZONE.with(Cell::get);
            if let Some(i) = record.zone_ids.iter().position(|z| u32::from(z.0) == zone) {
                record.max_t[i] = f64::NAN;
            }
            NAN_MAX_DAY.with(|cell| cell.set(0));
        }
    }
}
