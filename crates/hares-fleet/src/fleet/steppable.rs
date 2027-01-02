//! The fleet's steppable runner: initialized dwellings advanced one
//! timestep at a time, in parallel.

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};

use hares_core::{Dwelling, DwellingConfig, DwellingSettings, DwellingTelemetry, StepResult};
use hares_input::{ParsedInputs, WeatherTick};
use hares_types::panic_hook::{self, PanicHookGuard, record_double_panic_prevented};
use hares_types::{ControlSignal, HaresError, PriceSignal};
use rayon::ThreadPoolBuilder;
use rayon::prelude::*;

use crate::memory::{
    DEFAULT_PER_DWELLING_CHARGE_BYTES, FleetMemoryAccount, FleetMemoryUsage, MemoryBudget,
    MemoryComponent, SharedInputAccounting, check_admission, max_admitted_homes,
    projected_recorder_bytes, refuse_memory_budget, results_remediation_detail,
};

use super::batch::{
    build_dwelling_isolated, build_from_inputs, build_isolated, build_prepared_dwelling_isolated,
};
use super::{DwellingBuildError, FleetError, Result, SimError, check_physics_profile_homogeneity};

/// The source of [`SteppableFleet`]'s process-unique identity: every
/// construction takes the next value, so a plan compiled over one fleet is
/// recognizable when it is offered to another.
static NEXT_FLEET_ID: AtomicU64 = AtomicU64::new(1);

/// The process-unique identity for a newly built fleet.
fn next_fleet_id() -> u64 {
    // Relaxed ordering: identity only needs each `fetch_add` to hand out a
    // distinct value, and the atomicity of the operation guarantees that
    // without ordering this counter against any other memory.
    NEXT_FLEET_ID.fetch_add(1, Ordering::Relaxed)
}

/// Options for the resident [`SteppableFleet`] constructors.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SteppableFleetOptions {
    /// Dedicated worker pool thread count; `0` builds serially and steps on
    /// the global Rayon pool.
    pub n_threads: usize,
    /// Optional caller-declared accounted-memory ceiling.
    pub memory_budget: Option<MemoryBudget>,
}

impl SteppableFleetOptions {
    /// Default options: zero dedicated threads and no memory budget.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the dedicated worker pool thread count.
    #[must_use]
    pub fn with_threads(mut self, n_threads: usize) -> Self {
        self.n_threads = n_threads;
        self
    }

    /// Sets the accounted-memory budget.
    #[must_use]
    pub fn with_memory_budget(mut self, budget: MemoryBudget) -> Self {
        self.memory_budget = Some(budget);
        self
    }
}

/// The weather supplied to one [`SteppableFleet`] step.
///
/// The argument is consumed by the step it is passed to: no tick is stored on
/// the fleet or pending for a later step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FleetWeather<'a> {
    /// No tick: file-backed dwellings read their weather file, and an active
    /// external-weather dwelling refuses the step because it requires a tick.
    None,
    /// One tick broadcast to every active premise; every active premise must
    /// share the tick's exact UTC epoch.
    Broadcast(WeatherTick),
    /// One tick per premise in fleet order, each matching its active
    /// premise's exact UTC epoch.
    PerPremise(&'a [WeatherTick]),
}

/// One home ready to build: its four parsed-input handles and the run's
/// settings, the input of [`SteppableFleet::from_parsed_inputs`]. A batch
/// constructor that parsed each input once owns these handles and hands
/// them over, so construction never re-reads the files they came from.
pub struct PreparedDwelling {
    /// The parsed-input handles the home's blueprint builds from.
    pub inputs: ParsedInputs,
    /// The run's settings: the span, the overrides, the building id.
    pub settings: DwellingSettings,
}

/// Fleet runner that owns initialized dwellings and advances one timestep at a time.
pub struct SteppableFleet {
    /// The fleet's process-unique identity, stamped on every observation
    /// plan compiled over it and unchanged by snapshot and restore.
    pub(super) fleet_id: u64,
    pub(super) dwellings: Vec<Dwelling>,
    pub(super) step_pool: Option<rayon::ThreadPool>,
    pub(super) time_res_s: f64,
    pub(super) total_steps: u64,
    pub(super) current_step: u64,
    /// The fatal-restore latch: `Some(cause)` once an atomic restore panicked
    /// or a rollback failed, after which every mutating, stepping, snapshot or
    /// restore call fails closed with [`FleetError::CorruptedFleet`]. Read-only
    /// diagnostics stay accessible. Set only by [`super::snapshot`].
    pub(super) fatal_restore_error: Option<String>,
    /// The caller-declared accounted-memory ceiling, when the fleet was
    /// built or restored under one; `None` keeps the unbudgeted path free of
    /// refusal and accounting work.
    pub(super) memory_budget: Option<MemoryBudget>,
}

impl std::fmt::Debug for SteppableFleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteppableFleet")
            .field("fleet_id", &self.fleet_id)
            .field("dwellings", &self.dwellings.len())
            .field("step_pool", &self.step_pool.as_ref().map(|_| "..."))
            .field("time_res_s", &self.time_res_s)
            .field("total_steps", &self.total_steps)
            .field("current_step", &self.current_step)
            .field("fatal_restore_error", &self.fatal_restore_error)
            .finish()
    }
}

impl SteppableFleet {
    /// Fails closed when a prior restore left the fleet corrupted.
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] naming the latched cause.
    pub(super) fn check_not_poisoned(&self) -> Result<()> {
        match &self.fatal_restore_error {
            Some(message) => Err(FleetError::CorruptedFleet {
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Builds and initializes a steppable fleet from dwelling configs.
    ///
    /// With more than one config and more than one worker, construction runs
    /// on the step pool. Construction outcomes are partitioned in input order
    /// before the serial timing-mismatch filter, so survivor and error order
    /// match the serial build either way.
    ///
    /// Returns partial success as `(fleet, errors)`. If every dwelling fails,
    /// returns `Err`. Mixed physics profiles are rejected with
    /// [`FleetError::HeterogeneousPhysicsProfiles`] before any home builds.
    ///
    /// # Errors
    ///
    /// [`FleetError::EmptySteppableFleetConfig`],
    /// [`FleetError::HeterogeneousPhysicsProfiles`],
    /// [`FleetError::ThreadPoolBuild`], and
    /// [`FleetError::AllSteppableDwellingsFailed`] as before; when the
    /// options carry a [`MemoryBudget`], also
    /// [`FleetError::MemoryBudgetExceeded`] for pre-I/O admission or a
    /// budgeted build wave refusal.
    pub fn from_configs(
        configs: Vec<DwellingConfig>,
        n_threads: usize,
    ) -> Result<(Self, Vec<DwellingBuildError>)> {
        Self::from_configs_with_options(
            configs,
            SteppableFleetOptions::new().with_threads(n_threads),
        )
    }

    /// [`Self::from_configs`] with explicit [`SteppableFleetOptions`].
    ///
    /// A budgeted construction admits the roster before any input is opened
    /// or worker pool built, builds in waves of `max(1, n_threads)` homes,
    /// and recomputes the deduplicated shared-input, full-run
    /// `Destination::Memory` recorder, and live-home accounting after every
    /// home; the first over-budget home in input order drops every built
    /// dwelling and the dedicated pool and refuses with
    /// [`FleetError::MemoryBudgetExceeded`]. An unbudgeted construction keeps
    /// the exact existing build strategy.
    ///
    /// # Errors
    ///
    /// As [`Self::from_configs`].
    pub fn from_configs_with_options(
        configs: Vec<DwellingConfig>,
        options: SteppableFleetOptions,
    ) -> Result<(Self, Vec<DwellingBuildError>)> {
        if configs.is_empty() {
            return Err(FleetError::EmptySteppableFleetConfig);
        }
        check_physics_profile_homogeneity(configs.iter().enumerate().map(|(index, config)| {
            (
                index,
                config.settings.bldg_id,
                config.settings.sim_config.physics_profile,
            )
        }))?;

        if let Some(budget) = options.memory_budget {
            let shared = SharedInputAccounting::default();
            admit_roster_before_io(
                budget,
                configs.len(),
                |index| configs[index].settings.bldg_id,
                &shared,
            )?;
        }

        let n_threads = options.n_threads;
        let step_pool = build_step_pool(n_threads)?;

        // The construction's shared parses: one parse per unique input
        // across the whole steppable fleet.
        let shared_parses = hares_input::ParsedInputsCache::new();

        Self::assemble_fleet(step_pool, options.memory_budget, |pool| {
            match options.memory_budget {
                None => Ok(map_homes(&configs, pool, |config| {
                    build_dwelling_isolated(config, &shared_parses)
                })),
                Some(budget) => {
                    let wave_size = n_threads.max(1);
                    let mut outcomes = Vec::with_capacity(configs.len());
                    let mut accounting = ResidentBuildAccounting::new();
                    for (wave_index, wave) in configs.chunks(wave_size).enumerate() {
                        let built = map_homes(wave, pool, |config| {
                            build_dwelling_isolated(config, &shared_parses)
                        });
                        accounting.reconcile_cache(
                            &shared_parses,
                            wave_index * wave_size,
                            wave[0].settings.bldg_id,
                            budget,
                        )?;
                        for (offset, outcome) in built.into_iter().enumerate() {
                            let index = wave_index * wave_size + offset;
                            if let Ok(dwelling) = &outcome {
                                accounting.admit_dwelling(dwelling, index, budget)?;
                            }
                            outcomes.push(outcome);
                        }
                    }
                    Ok(outcomes)
                }
            }
        })
    }

    /// Builds and initializes a steppable fleet from homes whose inputs are
    /// already parsed.
    ///
    /// The seam for a batch constructor that owns parsed handles (a document
    /// parsed once and shared across the batch) rather than re-readable
    /// sources: construction reads the handles, never the files they were
    /// parsed from, so a home whose source has been moved or deleted still
    /// builds and steps. Everything after the parse is the [`Self::from_configs`]
    /// path: the same blueprint build, panic isolation, input-order partition
    /// and timing filter.
    ///
    /// Returns partial success as `(fleet, errors)`. If every dwelling fails,
    /// returns `Err`. Mixed physics profiles are rejected with
    /// [`FleetError::HeterogeneousPhysicsProfiles`] before any home builds.
    pub fn from_parsed_inputs(
        homes: Vec<PreparedDwelling>,
        n_threads: usize,
    ) -> Result<(Self, Vec<DwellingBuildError>)> {
        Self::from_parsed_inputs_with_options(
            homes,
            SteppableFleetOptions::new().with_threads(n_threads),
        )
    }

    /// [`Self::from_parsed_inputs`] with explicit [`SteppableFleetOptions`].
    ///
    /// Budgeted admission uses the exact known parsed handles for pre-I/O
    /// admission, then builds in waves and enforces the shared, recorder, and
    /// live-home accounting after every home.
    ///
    /// # Errors
    ///
    /// As [`Self::from_parsed_inputs`] plus
    /// [`FleetError::MemoryBudgetExceeded`] when the budget refuses.
    pub fn from_parsed_inputs_with_options(
        homes: Vec<PreparedDwelling>,
        options: SteppableFleetOptions,
    ) -> Result<(Self, Vec<DwellingBuildError>)> {
        if homes.is_empty() {
            return Err(FleetError::EmptySteppableFleetConfig);
        }
        check_physics_profile_homogeneity(homes.iter().enumerate().map(|(index, home)| {
            (
                index,
                home.settings.bldg_id,
                home.settings.sim_config.physics_profile,
            )
        }))?;

        if let Some(budget) = options.memory_budget {
            let mut shared = SharedInputAccounting::default();
            for home in &homes {
                shared.add_prepared_inputs(&home.inputs);
            }
            admit_roster_before_io(
                budget,
                homes.len(),
                |index| homes[index].settings.bldg_id,
                &shared,
            )?;
        }

        let n_threads = options.n_threads;
        let step_pool = build_step_pool(n_threads)?;
        Self::assemble_fleet(step_pool, options.memory_budget, |pool| {
            match options.memory_budget {
                None => Ok(map_homes(&homes, pool, build_prepared_dwelling_isolated)),
                Some(budget) => {
                    let wave_size = n_threads.max(1);
                    let mut outcomes = Vec::with_capacity(homes.len());
                    let mut accounting = ResidentBuildAccounting::new();
                    accounting.admit_prepared_inputs(
                        homes.iter().map(|home| &home.inputs),
                        None,
                        0,
                        homes[0].settings.bldg_id,
                        budget,
                    )?;
                    for (wave_index, wave) in homes.chunks(wave_size).enumerate() {
                        let built = map_homes(wave, pool, build_prepared_dwelling_isolated);
                        for (offset, outcome) in built.into_iter().enumerate() {
                            let index = wave_index * wave_size + offset;
                            if let Ok(dwelling) = &outcome {
                                accounting.admit_dwelling(dwelling, index, budget)?;
                            }
                            outcomes.push(outcome);
                        }
                    }
                    Ok(outcomes)
                }
            }
        })
    }

    /// Builds and initializes a steppable fleet by preparing and constructing
    /// each entry in `items` on the step pool (when multi-home and
    /// multi-worker), isolating preparation errors, blueprint errors, and
    /// panics per home in deterministic `0..N` input order.
    ///
    /// Preparation of every entry runs first, then the successfully prepared
    /// homes' physics profiles are scanned for homogeneity, then those homes
    /// build. A mixed-profile fleet therefore fails deterministically with
    /// [`FleetError::HeterogeneousPhysicsProfiles`] naming the first differing
    /// prepared pair, ahead of any partial preparation or build failure.
    ///
    /// Returns partial success as `(fleet, errors)`. If every dwelling fails,
    /// returns `Err`.
    pub fn try_from_prepared<T, F>(
        items: &[T],
        n_threads: usize,
        bldg_id_of: impl Fn(&T) -> i64 + Send + Sync,
        prepare: F,
    ) -> Result<(Self, Vec<DwellingBuildError>)>
    where
        T: Sync,
        F: Fn(&T) -> std::result::Result<PreparedDwelling, HaresError> + Send + Sync,
    {
        Self::try_from_prepared_with_options(
            items,
            SteppableFleetOptions::new().with_threads(n_threads),
            bldg_id_of,
            prepare,
        )
    }

    /// [`Self::try_from_prepared`] with explicit [`SteppableFleetOptions`].
    ///
    /// The prepare-all, profile-homogeneity, then build ordering is
    /// preserved: a budgeted construction admits the roster before preparing,
    /// prepares every entry, checks profile homogeneity, then builds in waves
    /// of `max(1, n_threads)` homes and enforces the shared, recorder, and
    /// live-home accounting after every home.
    ///
    /// # Errors
    ///
    /// As [`Self::try_from_prepared`] plus
    /// [`FleetError::MemoryBudgetExceeded`] when the budget refuses.
    pub fn try_from_prepared_with_options<T, F>(
        items: &[T],
        options: SteppableFleetOptions,
        bldg_id_of: impl Fn(&T) -> i64 + Send + Sync,
        prepare: F,
    ) -> Result<(Self, Vec<DwellingBuildError>)>
    where
        T: Sync,
        F: Fn(&T) -> std::result::Result<PreparedDwelling, HaresError> + Send + Sync,
    {
        Self::try_from_prepared_with_options_and_shared_cache(
            items, options, bldg_id_of, prepare, None,
        )
    }

    /// [`Self::try_from_prepared_with_options`] with the shared parse cache
    /// the preparation and build closures use. Budgeted waves sample it so
    /// inputs retained by failed preparation or construction are admitted.
    #[doc(hidden)]
    pub fn try_from_prepared_with_options_and_shared_cache<T, F>(
        items: &[T],
        options: SteppableFleetOptions,
        bldg_id_of: impl Fn(&T) -> i64 + Send + Sync,
        prepare: F,
        shared_cache: Option<&hares_input::ParsedInputsCache>,
    ) -> Result<(Self, Vec<DwellingBuildError>)>
    where
        T: Sync,
        F: Fn(&T) -> std::result::Result<PreparedDwelling, HaresError> + Send + Sync,
    {
        if items.is_empty() {
            return Err(FleetError::EmptySteppableFleetConfig);
        }
        if let Some(budget) = options.memory_budget {
            let shared = SharedInputAccounting::default();
            admit_roster_before_io(
                budget,
                items.len(),
                |index| bldg_id_of(&items[index]),
                &shared,
            )?;
        }

        let n_threads = options.n_threads;
        let step_pool = build_step_pool(n_threads)?;
        Self::assemble_fleet(step_pool, options.memory_budget, |pool| {
            let prepared: Vec<(
                i64,
                std::result::Result<PreparedDwelling, DwellingBuildError>,
            )> = map_homes(items, pool, |item| {
                let bldg_id = bldg_id_of(item);
                (bldg_id, build_isolated(bldg_id, || prepare(item)))
            });
            check_physics_profile_homogeneity(prepared.iter().enumerate().filter_map(
                |(index, (bldg_id, result))| {
                    result
                        .as_ref()
                        .ok()
                        .map(|home| (index, *bldg_id, home.settings.sim_config.physics_profile))
                },
            ))?;
            match options.memory_budget {
                None => Ok(map_homes(
                    &prepared,
                    pool,
                    |(bldg_id, result)| match result {
                        Ok(home) => build_isolated(*bldg_id, || build_from_inputs(home)),
                        Err(err) => Err(err.clone()),
                    },
                )),
                Some(budget) => {
                    let wave_size = n_threads.max(1);
                    let mut outcomes = Vec::with_capacity(prepared.len());
                    let mut accounting = ResidentBuildAccounting::new();
                    accounting.admit_prepared_inputs(
                        prepared.iter().filter_map(|(_, outcome)| {
                            outcome.as_ref().ok().map(|home| &home.inputs)
                        }),
                        shared_cache,
                        0,
                        prepared[0].0,
                        budget,
                    )?;
                    for (wave_index, wave) in prepared.chunks(wave_size).enumerate() {
                        let built = map_homes(wave, pool, |(bldg_id, result)| match result {
                            Ok(home) => build_isolated(*bldg_id, || build_from_inputs(home)),
                            Err(err) => Err(err.clone()),
                        });
                        if let Some(cache) = shared_cache {
                            accounting.reconcile_cache(
                                cache,
                                wave_index * wave_size,
                                wave[0].0,
                                budget,
                            )?;
                        }
                        for (offset, outcome) in built.into_iter().enumerate() {
                            let index = wave_index * wave_size + offset;
                            if let Ok(dwelling) = &outcome {
                                accounting.admit_dwelling(dwelling, index, budget)?;
                            }
                            outcomes.push(outcome);
                        }
                    }
                    Ok(outcomes)
                }
            }
        })
    }

    /// The construction the constructors share: the panic-hook guard while
    /// the homes build, the builds partitioned in input order, and the timing
    /// filter that drops homes off the first home's grid.
    fn assemble_fleet(
        step_pool: Option<rayon::ThreadPool>,
        memory_budget: Option<MemoryBudget>,
        build: impl FnOnce(Option<&rayon::ThreadPool>) -> Result<Vec<BuildOutcome>>,
    ) -> Result<(Self, Vec<DwellingBuildError>)> {
        let _guard = PanicHookGuard::new();
        #[cfg(debug_assertions)]
        #[cfg(feature = "profiling")]
        {
            assert!(
                panic_hook::is_installed(),
                "custom panic hook must be installed before dwelling construction"
            );
        }

        let built = build(step_pool.as_ref())?;
        let mut dwellings = Vec::with_capacity(built.len());
        let mut build_errors = Vec::new();

        for build in built {
            match build {
                Ok(dwelling) => dwellings.push(dwelling),
                Err(err) => build_errors.push(err),
            }
        }

        if dwellings.is_empty() {
            return Err(FleetError::AllSteppableDwellingsFailed {
                count: build_errors.len(),
                causes: build_errors
                    .iter()
                    .map(|e| format!("dwelling {}: {}", e.bldg_id, e.message))
                    .collect(),
            });
        }

        let first = &dwellings[0].clock;
        let total_steps = first.total_steps();
        let time_res_s = first.time_res.num_milliseconds() as f64 / 1000.0;

        // Remove dwellings whose timing config doesn't match the first.
        let mut i = 1;
        while i < dwellings.len() {
            let other_steps = dwellings[i].clock.total_steps();
            let other_res = dwellings[i].clock.time_res.num_milliseconds() as f64 / 1000.0;
            let steps_match = other_steps == total_steps;
            let res_match = (other_res - time_res_s).abs() <= f64::EPSILON;
            if !steps_match || !res_match {
                let removed = dwellings.remove(i);
                let reason = if !steps_match && !res_match {
                    format!(
                        "total_steps={other_steps} and time_res={other_res}s differ from dwelling 0 ({total_steps}, {time_res_s}s)",
                    )
                } else if !steps_match {
                    format!(
                        "total_steps={other_steps} differs from dwelling 0 total_steps={total_steps}",
                    )
                } else {
                    format!("time_res={other_res}s differs from dwelling 0 time_res={time_res_s}s",)
                };
                build_errors.push(DwellingBuildError {
                    bldg_id: removed.bldg_id,
                    message: reason,
                });
            } else {
                i += 1;
            }
        }

        if dwellings.is_empty() {
            return Err(FleetError::AllSteppableDwellingsFailed {
                count: build_errors.len(),
                causes: build_errors
                    .iter()
                    .map(|e| format!("dwelling {}: {}", e.bldg_id, e.message))
                    .collect(),
            });
        }

        Ok((
            Self {
                fleet_id: next_fleet_id(),
                dwellings,
                step_pool,
                time_res_s,
                total_steps,
                current_step: 0,
                fatal_restore_error: None,
                memory_budget,
            },
            build_errors,
        ))
    }

    /// Advances all dwellings exactly one timestep in parallel, reading
    /// file-backed dwellings' weather files.
    ///
    /// This is [`Self::step_with_weather`] with [`FleetWeather::None`]: an
    /// active external-weather dwelling refuses the call before any premise
    /// steps because it requires a tick.
    ///
    /// A step past the fleet's configured end is one fleet-level error,
    /// [`FleetError::AlreadyFinished`] naming the finished step count: the
    /// fleet finished, no home failed, and no per-home results are
    /// returned.
    ///
    /// The per-dwelling results are built fresh per call (the by-value
    /// form, unchanged for every external caller); a caller that steps in
    /// a loop and holds its results buffer steps through the reused form
    /// ([`Self::step_into`]) instead.
    ///
    /// # Errors
    ///
    /// [`FleetError::AlreadyFinished`] when every configured step has
    /// already run, and the weather refusal causes of
    /// [`Self::step_with_weather`].
    pub fn step(&mut self) -> Result<Vec<std::result::Result<StepResult, SimError>>> {
        self.step_with_weather(FleetWeather::None)
    }

    /// Advances all dwellings exactly one timestep in parallel with the
    /// supplied weather argument.
    ///
    /// Every active premise validates the supplied weather
    /// before any dwelling mutates: [`FleetWeather::PerPremise`] must hold one
    /// tick per dwelling, every supplied tick must pass physical validation,
    /// every active external-weather dwelling must have a tick, and every
    /// active premise's tick must carry its exact UTC epoch. One invalid
    /// premise rejects the whole call with zero partial mutation and without
    /// latching `terminal_error` on any dwelling. Inactive dwellings (already
    /// failed by a panic or ended by a latched `terminal_error`) are skipped
    /// without blocking ticks for the active premises; a tick supplied for an
    /// inactive premise still undergoes physical validation.
    ///
    /// The per-dwelling results are built fresh per call (the by-value
    /// form, unchanged for every external caller); a caller that steps in
    /// a loop and holds its results buffer steps through the reused form
    /// ([`Self::step_into_with_weather`]) instead.
    ///
    /// # Errors
    ///
    /// [`FleetError::AlreadyFinished`] when every configured step has
    /// already run, [`FleetError::CorruptedFleet`] when a prior restore
    /// poisoned the fleet, [`FleetError::BatchWeatherLength`] when a
    /// per-premise slice does not hold one tick per dwelling,
    /// [`FleetError::InvalidWeather`] or
    /// [`FleetError::InvalidBroadcastWeather`] when a tick fails validation
    /// or an active external-weather dwelling has no tick,
    /// [`FleetError::WeatherTimestampMismatch`] when a tick's UTC epoch does
    /// not equal its active premise's current UTC epoch.
    pub fn step_with_weather(
        &mut self,
        weather: FleetWeather<'_>,
    ) -> Result<Vec<std::result::Result<StepResult, SimError>>> {
        let mut results = Vec::new();
        self.step_into_with_weather(weather, &mut results)?;
        Ok(results)
    }

    /// The reused-results form of [`Self::step_with_weather`], writing the
    /// per-dwelling results in place into `results`: the fleet's
    /// per-dwelling step loop steps through the caller's reused results, so
    /// a caller that holds the buffer across steps (the Python fleet
    /// binding) pays the zone-temperature allocation once, at the first
    /// step, and the loop's steady state allocates nothing for the results.
    /// `step()` keeps its by-value signature for every external caller.
    ///
    /// The reuse cannot carry a stale result across a mid-episode
    /// mutation: the fleet's roster is fixed at construction (the
    /// snapshot and restore surface replaces dwelling state in place and
    /// never changes the roster), the mutations the stepping path can hit
    /// mid-episode (`apply_control`, `set_grid_voltage`, a dwelling's
    /// panic failure) never read a slot's old content, and every slot is
    /// fully overwritten before any read on the success path while a
    /// failed step leaves the slot carrying the error instead.
    ///
    /// The weather argument is validated in full before `results` is
    /// resized or any dwelling mutates, so a refused call leaves the
    /// caller's buffer and every dwelling exactly as they were.
    ///
    /// `results` is resized to the dwelling count: entries beyond the
    /// count are dropped, missing entries are seeded fresh (their first
    /// fill pays the buffer), and entries already in place are reused.
    ///
    /// # Errors
    ///
    /// The same causes [`Self::step_with_weather`] carries.
    pub fn step_into_with_weather(
        &mut self,
        weather: FleetWeather<'_>,
        results: &mut Vec<std::result::Result<StepResult, SimError>>,
    ) -> Result<()> {
        self.check_not_poisoned()?;
        if self.is_finished() {
            return Err(FleetError::AlreadyFinished {
                total_steps: self.total_steps,
            });
        }
        self.preflight_weather(weather)?;
        self.step_into_preflighted(weather, results)
    }

    /// The by-value [`Self::step`]'s body, writing the step result in place:
    /// the reused-results form with [`FleetWeather::None`].
    ///
    /// # Errors
    ///
    /// The same causes [`Self::step_with_weather`] carries.
    pub fn step_into(
        &mut self,
        results: &mut Vec<std::result::Result<StepResult, SimError>>,
    ) -> Result<()> {
        self.step_into_with_weather(FleetWeather::None, results)
    }

    /// Validates the whole fleet's weather argument before any premise
    /// mutates: per-premise length, every supplied tick's physical bounds
    /// (inactive premises included), presence of a tick for every active
    /// external-weather dwelling, derived weather validity, and exact UTC
    /// epoch equality for every active premise.
    ///
    /// # Errors
    ///
    /// The weather refusal variants on [`Self::step_with_weather`].
    pub(super) fn preflight_weather(&self, weather: FleetWeather<'_>) -> Result<()> {
        match weather {
            FleetWeather::None => {
                for (index, dwelling) in self.dwellings.iter().enumerate() {
                    if is_dwelling_inactive(dwelling) {
                        continue;
                    }
                    if let Err(err) = dwelling.check_step_weather(None) {
                        return Err(FleetError::InvalidWeather {
                            index,
                            bldg_id: dwelling.bldg_id,
                            message: err.to_string(),
                        });
                    }
                }
                Ok(())
            }
            FleetWeather::Broadcast(tick) => {
                if let Err(err) = tick.validate() {
                    return Err(FleetError::InvalidBroadcastWeather {
                        message: err.to_string(),
                    });
                }
                for (index, dwelling) in self.dwellings.iter().enumerate() {
                    if is_dwelling_inactive(dwelling) {
                        continue;
                    }
                    let dwelling_unix_s = dwelling.current_timestamp_unix_s();
                    if tick.timestamp_unix_s != dwelling_unix_s {
                        return Err(FleetError::WeatherTimestampMismatch {
                            index,
                            bldg_id: dwelling.bldg_id,
                            tick_unix_s: tick.timestamp_unix_s,
                            dwelling_unix_s,
                        });
                    }
                    if let Err(err) = dwelling.check_step_weather(Some(tick)) {
                        return Err(FleetError::InvalidWeather {
                            index,
                            bldg_id: dwelling.bldg_id,
                            message: err.to_string(),
                        });
                    }
                }
                Ok(())
            }
            FleetWeather::PerPremise(ticks) => {
                let expected = self.dwellings.len();
                if ticks.len() != expected {
                    return Err(FleetError::BatchWeatherLength {
                        expected,
                        got: ticks.len(),
                    });
                }
                for (index, (dwelling, tick)) in self.dwellings.iter().zip(ticks).enumerate() {
                    if let Err(err) = tick.validate() {
                        return Err(FleetError::InvalidWeather {
                            index,
                            bldg_id: dwelling.bldg_id,
                            message: err.to_string(),
                        });
                    }
                }
                for (index, (dwelling, tick)) in self.dwellings.iter().zip(ticks).enumerate() {
                    if is_dwelling_inactive(dwelling) {
                        continue;
                    }
                    let dwelling_unix_s = dwelling.current_timestamp_unix_s();
                    if tick.timestamp_unix_s != dwelling_unix_s {
                        return Err(FleetError::WeatherTimestampMismatch {
                            index,
                            bldg_id: dwelling.bldg_id,
                            tick_unix_s: tick.timestamp_unix_s,
                            dwelling_unix_s,
                        });
                    }
                    if let Err(err) = dwelling.check_step_weather(Some(*tick)) {
                        return Err(FleetError::InvalidWeather {
                            index,
                            bldg_id: dwelling.bldg_id,
                            message: err.to_string(),
                        });
                    }
                }
                Ok(())
            }
        }
    }

    /// The step itself after [`Self::preflight_weather`] and the finished and
    /// poisoned checks have passed: resizes the results and runs every
    /// dwelling with its preflighted weather.
    pub(super) fn step_into_preflighted(
        &mut self,
        weather: FleetWeather<'_>,
        results: &mut Vec<std::result::Result<StepResult, SimError>>,
    ) -> Result<()> {
        // The results' shape follows the fleet's fixed dwelling count:
        // already-present entries keep their buffers (the reuse), the
        // missing tail is seeded fresh.
        if results.len() > self.dwellings.len() {
            results.truncate(self.dwellings.len());
        }
        results.resize_with(self.dwellings.len(), || Ok(StepResult::default()));

        // Invariant: no dwelling that was ALREADY failed before this step had
        // step() called on it.  Capture pre-step failed state so that dwellings
        // that become failed during this step (via a panic caught in
        // step_dwellings_parallel) are not asserted; they were not failed when
        // step() was called, and a Panic result is valid for them.
        #[cfg(debug_assertions)]
        let was_already_failed: Vec<bool> = self.dwellings.iter().map(|d| d.failed).collect();

        if let Some(pool) = &self.step_pool {
            pool.install(|| {
                step_dwellings_parallel_into(&mut self.dwellings, results, weather);
            });
        } else {
            step_dwellings_parallel_into(&mut self.dwellings, results, weather);
        }

        #[cfg(debug_assertions)]
        {
            for (i, (dwelling, result)) in self.dwellings.iter().zip(results.iter()).enumerate() {
                if was_already_failed[i] {
                    assert!(
                        matches!(result, Err(SimError::Skipped { .. })),
                        "invariant violation: dwelling {} was already marked failed before step but result was {:?}",
                        dwelling.bldg_id,
                        result
                    );
                }
            }
        }

        self.current_step = self.current_step.saturating_add(1);
        Ok(())
    }

    /// The exact UTC epoch second of one dwelling's current step start,
    /// independent of any civil daylight-saving display offset.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and length when the index
    /// is out of range.
    pub fn current_timestamp_unix_s(&self, dwelling_index: usize) -> Result<i64> {
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        Ok(dwelling.current_timestamp_unix_s())
    }

    /// The common exact UTC epoch second of the fleet's active
    /// (non-failed, non-ended) dwellings: the instant a
    /// [`FleetWeather::Broadcast`] tick must carry. An inactive dwelling whose
    /// clock stopped at an earlier step does not block the query, matching the
    /// broadcast preflight.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoActiveDwellings`] when every dwelling has ended or
    /// permanently failed, and [`FleetError::UnalignedPremiseTimestamps`]
    /// naming the first active dwelling whose instant differs from the first
    /// active dwelling's.
    pub fn aligned_current_timestamp_unix_s(&self) -> Result<i64> {
        let mut active = self
            .dwellings
            .iter()
            .enumerate()
            .filter(|(_, dwelling)| !is_dwelling_inactive(dwelling));
        let Some((_, first)) = active.next() else {
            return Err(FleetError::NoActiveDwellings);
        };
        let expected_unix_s = first.current_timestamp_unix_s();
        for (index, dwelling) in active {
            let timestamp_unix_s = dwelling.current_timestamp_unix_s();
            if timestamp_unix_s != expected_unix_s {
                return Err(FleetError::UnalignedPremiseTimestamps {
                    index,
                    bldg_id: dwelling.bldg_id,
                    expected_unix_s,
                    timestamp_unix_s,
                });
            }
        }
        Ok(expected_unix_s)
    }

    /// Applies a grid voltage override to one dwelling.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when the
    /// index is out of range; the dwelling's own validation error when the
    /// override is not exactly `0.0` or a finite value in `[0.5, 1.5]` pu.
    pub fn set_grid_voltage(&mut self, dwelling_index: usize, voltage_pu: f64) -> Result<()> {
        self.check_not_poisoned()?;
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get_mut(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        dwelling
            .set_grid_voltage(voltage_pu)
            .map_err(|err| FleetError::InvalidGridVoltage {
                index: dwelling_index,
                message: err.to_string(),
            })
    }

    /// Applies a shared grid voltage override to all dwellings.
    ///
    /// # Errors
    ///
    /// The dwelling validation error of the first home the override fails
    /// at (every home runs the same validation, so one name is enough).
    pub fn set_grid_voltage_all(&mut self, voltage_pu: f64) -> Result<()> {
        self.check_not_poisoned()?;
        for index in 0..self.dwellings.len() {
            self.set_grid_voltage(index, voltage_pu)?;
        }
        Ok(())
    }

    /// Applies one grid voltage override per dwelling, in entry order.
    ///
    /// Every value is validated before any dwelling is mutated, so a refused
    /// value leaves the whole fleet's grid state as it was: a partially
    /// applied per-home voltage vector would silently mis-energize the homes
    /// before it. Once each home has recorded its first external-input
    /// override, the apply allocates nothing, so a caller may offer a fresh
    /// vector every step.
    ///
    /// # Errors
    ///
    /// [`FleetError::BatchVoltageLength`] when the vector holds anything but
    /// one value per dwelling, [`FleetError::InvalidGridVoltage`] naming the
    /// first value that is not an accepted override, and
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet.
    pub fn set_grid_voltages(&mut self, voltages_pu: &[f64]) -> Result<()> {
        self.check_not_poisoned()?;
        let len = self.dwellings.len();
        if voltages_pu.len() != len {
            return Err(FleetError::BatchVoltageLength {
                expected: len,
                got: voltages_pu.len(),
            });
        }
        for (index, &voltage_pu) in voltages_pu.iter().enumerate() {
            if !hares_core::validate_grid_voltage_pu(voltage_pu) {
                return Err(invalid_grid_voltage(index, voltage_pu));
            }
        }
        for (index, &voltage_pu) in voltages_pu.iter().enumerate() {
            self.set_grid_voltage(index, voltage_pu)?;
        }
        Ok(())
    }

    /// Applies a grid-frequency override to one dwelling.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when the
    /// index is out of range; the dwelling's own validation error when the
    /// override is not a finite value in [40, 80] Hz.
    pub fn set_frequency(&mut self, dwelling_index: usize, frequency_hz: f64) -> Result<()> {
        self.check_not_poisoned()?;
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get_mut(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        dwelling
            .set_frequency(frequency_hz)
            .map_err(|err| FleetError::InvalidGridFrequency {
                index: dwelling_index,
                message: err.to_string(),
            })
    }

    /// Applies a shared grid-frequency override to all dwellings.
    ///
    /// # Errors
    ///
    /// The dwelling validation error of the first home the override fails
    /// at (every home runs the same validation, so one name is enough).
    pub fn set_frequency_all(&mut self, frequency_hz: f64) -> Result<()> {
        self.check_not_poisoned()?;
        for index in 0..self.dwellings.len() {
            self.set_frequency(index, frequency_hz)?;
        }
        Ok(())
    }

    /// Applies a price signal to every dwelling.
    ///
    /// The fleet's price boundary: every home receives the same signal,
    /// applied through the dwelling's own `set_price_signal`, so the
    /// fleet's price behavior is the dwelling federate's exactly (one
    /// boundary behavior; see docs/cosim.md).
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet.
    pub fn set_price_signal_all(&mut self, signal: PriceSignal) -> Result<()> {
        self.check_not_poisoned()?;
        for dwelling in &mut self.dwellings {
            dwelling.set_price_signal(signal.clone());
        }
        Ok(())
    }

    /// Applies a per-field price-signal update to every dwelling: a named
    /// field (`Some`) overwrites the stored one, an absent field (`None`)
    /// preserves it, each home through its own `update_price_signal`. The
    /// HELICS price topics' form: a topic carries one field, and its
    /// publication never clears the fields the other topics published.
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet.
    pub fn update_price_signal_all(&mut self, signal: PriceSignal) -> Result<()> {
        self.check_not_poisoned()?;
        for dwelling in &mut self.dwellings {
            dwelling.update_price_signal(signal.clone());
        }
        Ok(())
    }

    /// Queues a control signal for one dwelling by equipment name.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when the
    /// index is out of range.
    pub fn apply_control(
        &mut self,
        dwelling_index: usize,
        name: &str,
        signal: ControlSignal,
    ) -> Result<()> {
        self.check_not_poisoned()?;
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get_mut(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        dwelling.apply_control(name, signal);
        Ok(())
    }

    /// Returns each equipment's descriptor for one dwelling, in
    /// equipment order: the typed surface the per-DER folds group on.
    /// The descriptor's `equipment_type` and `end_use` are the engine's
    /// own kind of the equipment, never a name heuristic.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when
    /// the index is out of range.
    pub fn equipment_descriptors(
        &self,
        dwelling_index: usize,
    ) -> Result<Vec<hares_types::EquipmentDescriptor>> {
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        Ok(dwelling
            .equipment()
            .iter()
            .map(|eq| eq.descriptor().clone())
            .collect())
    }

    /// Returns telemetry for one dwelling.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when the
    /// index is out of range, and [`FleetError::Telemetry`] naming the
    /// home and the cause when the snapshot cannot be built: some
    /// snapshot-construction conditions are not step failures, so this is
    /// the only place the error would surface.
    pub fn telemetry(&self, dwelling_index: usize) -> Result<DwellingTelemetry> {
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        dwelling.telemetry().map_err(|err| FleetError::Telemetry {
            bldg_id: dwelling.bldg_id,
            source: Box::new(err),
        })
    }

    /// The dwelling-owned zone label and temperature-key cache for one
    /// dwelling, cloned as a shared handle. The Python step dictionaries read
    /// the same cache the dwelling's output columns use.
    ///
    /// # Errors
    ///
    /// [`FleetError::NoSuchHome`] naming the index and the length when the
    /// index is out of range.
    pub fn zone_labels(
        &self,
        dwelling_index: usize,
    ) -> Result<std::sync::Arc<hares_core::ZoneLabelCache>> {
        let len = self.dwellings.len();
        let dwelling = self
            .dwellings
            .get(dwelling_index)
            .ok_or(FleetError::NoSuchHome {
                index: dwelling_index,
                len,
            })?;
        Ok(dwelling.zone_labels())
    }

    /// The fleet's process-unique identity, stable across snapshot and
    /// restore: the stamp an observation plan carries.
    #[must_use]
    pub fn fleet_id(&self) -> u64 {
        self.fleet_id
    }

    /// Returns the building ids of every home, in entry order.
    #[must_use]
    pub fn bldg_ids(&self) -> Vec<i64> {
        self.dwellings.iter().map(|d| d.bldg_id).collect()
    }

    /// Returns building id for one dwelling index.
    #[must_use]
    pub fn bldg_id(&self, dwelling_index: usize) -> Option<i64> {
        self.dwellings.get(dwelling_index).map(|d| d.bldg_id)
    }

    /// Returns fleet dwelling count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.dwellings.len()
    }

    /// Returns true when the fleet has no dwellings.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dwellings.is_empty()
    }

    /// Returns true after all configured timesteps have been stepped.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.current_step >= self.total_steps
    }

    /// Returns timestep resolution in seconds.
    #[must_use]
    pub fn time_res_s(&self) -> f64 {
        self.time_res_s
    }

    /// Returns total simulation timesteps.
    #[must_use]
    pub fn total_steps(&self) -> u64 {
        self.total_steps
    }

    /// Returns current global step index (0-based).
    #[must_use]
    pub fn current_step(&self) -> u64 {
        self.current_step
    }

    /// The fleet's current accounted memory usage beside a fresh diagnostic
    /// process-memory reading.
    ///
    /// The resident fleet reports `live_home_count = homes`, its full-run
    /// `Destination::Memory` recorder projection in `result_bytes`, zero
    /// fold and checkpoint bytes outside active codec work, and the
    /// configured per-dwelling charge, budget, and reserve (the calibrated
    /// default charge and no budget for an unbudgeted fleet). The
    /// `process_memory` read happens here on demand and never participates in
    /// admission.
    #[must_use]
    pub fn memory_usage(&self) -> FleetMemoryUsage {
        self.resident_memory_account(0)
            .into_usage(self.memory_budget)
    }

    /// The internal accounted projection with an optional checkpoint
    /// transient; performs no process-memory read.
    pub(super) fn resident_memory_account(&self, checkpoint_bytes: u64) -> FleetMemoryAccount {
        let charge = self
            .memory_budget
            .map_or(DEFAULT_PER_DWELLING_CHARGE_BYTES, |budget| {
                budget.per_dwelling_bytes()
            });
        let mut shared = SharedInputAccounting::default();
        for dwelling in &self.dwellings {
            shared.add_dwelling(dwelling);
        }
        let homes = self.dwellings.len();
        let live_home_bytes = u64::try_from(homes)
            .unwrap_or(u64::MAX)
            .saturating_mul(charge);
        let mut result_bytes = 0u64;
        for dwelling in &self.dwellings {
            match projected_recorder_bytes(dwelling) {
                Some(home_result) => match result_bytes.checked_add(home_result) {
                    Some(total) => result_bytes = total,
                    None => {
                        result_bytes = u64::MAX;
                        break;
                    }
                },
                None => {
                    result_bytes = u64::MAX;
                    break;
                }
            }
        }
        FleetMemoryAccount {
            homes,
            live_home_count: homes,
            per_dwelling_charge_bytes: charge,
            shared_input_bytes: shared.bytes(),
            live_home_bytes,
            fold_bytes: 0,
            result_bytes,
            checkpoint_bytes,
            has_unestimated_shared: shared.has_unestimated(),
        }
    }
}

/// Admits a source-based roster before a binding performs shared input setup.
///
/// This is the cross-crate seam for Python's batch constructor, whose shared
/// defaults and generated schedule are prepared before individual homes.
#[doc(hidden)]
pub fn admit_roster_before_io_without_shared(
    budget: MemoryBudget,
    roster_len: usize,
    bldg_id_at: impl Fn(usize) -> i64,
) -> Result<()> {
    admit_roster_before_io(
        budget,
        roster_len,
        bldg_id_at,
        &SharedInputAccounting::default(),
    )
}

/// Pre-I/O admission: refuse an oversized roster after syntactic validation
/// and before parsing inputs or building the dedicated pool.
pub(super) fn admit_roster_before_io(
    budget: MemoryBudget,
    roster_len: usize,
    bldg_id_at: impl Fn(usize) -> i64,
    shared: &SharedInputAccounting,
) -> Result<()> {
    let shared_bytes = shared.bytes();
    if shared.has_unestimated() {
        return Err(refuse_memory_budget(
            budget,
            MemoryComponent::SharedInputs,
            0,
            u64::MAX,
            None,
            None,
            0,
            "shared input memory cannot be estimated: a shared owner's estimate saturated; \
             budgeted admission refuses unestimated shared inputs"
                .to_string(),
        ));
    }

    let charge = budget.per_dwelling_bytes();
    if shared_bytes.saturating_add(budget.fixed_reserve_bytes()) > budget.max_bytes() {
        return Err(refuse_memory_budget(
            budget,
            MemoryComponent::SharedInputs,
            shared_bytes,
            shared_bytes.saturating_add(charge),
            Some(0),
            Some(bldg_id_at(0)),
            0,
            format!(
                "known shared input estimate of {shared_bytes} B plus the fixed reserve exceeds \
                 the memory budget before any home is built"
            ),
        ));
    }

    let max_homes_u64 = max_admitted_homes(budget, shared_bytes);
    let roster_len_u64 = u64::try_from(roster_len).unwrap_or(u64::MAX);
    if roster_len_u64 <= max_homes_u64 {
        return Ok(());
    }
    let max_homes = usize::try_from(max_homes_u64).unwrap_or(usize::MAX);
    let index = max_homes;
    let accounted = shared_bytes.saturating_add(max_homes_u64.saturating_mul(charge));
    let attempted =
        shared_bytes.saturating_add(max_homes_u64.saturating_add(1).saturating_mul(charge));
    Err(refuse_memory_budget(
        budget,
        MemoryComponent::LiveHomes,
        accounted,
        attempted,
        Some(index),
        Some(bldg_id_at(index)),
        max_homes,
        format!(
            "roster of {roster_len} home(s) exceeds the {max_homes_u64} home(s) the budget admits \
             at {charge} B per home after {shared_bytes} B of known shared inputs"
        ),
    ))
}

/// Incremental resident build-wave accounting: deduplicated shared inputs,
/// full-run `Destination::Memory` recorder projection, and retained live-home
/// charge, checked in that order after each successfully built home.
struct ResidentBuildAccounting {
    shared: SharedInputAccounting,
    result_bytes: u64,
    live_home_count: usize,
    homes_admitted: usize,
    cache_cursor: hares_input::ParsedInputsCacheCursor,
}

impl ResidentBuildAccounting {
    fn new() -> Self {
        Self {
            shared: SharedInputAccounting::default(),
            result_bytes: 0,
            live_home_count: 0,
            homes_admitted: 0,
            cache_cursor: hares_input::ParsedInputsCacheCursor::default(),
        }
    }

    /// Checks the shared component after an increase from `before_bytes`.
    fn admit_shared_growth(
        &mut self,
        before_bytes: u64,
        index: usize,
        bldg_id: i64,
        budget: MemoryBudget,
        detail: &str,
    ) -> Result<()> {
        let live = (self.live_home_count as u64).saturating_mul(budget.per_dwelling_bytes());
        let accounted_before = before_bytes
            .saturating_add(live)
            .saturating_add(self.result_bytes);
        let attempted = self
            .shared
            .bytes()
            .saturating_add(live)
            .saturating_add(self.result_bytes);
        check_admission(
            budget,
            MemoryComponent::SharedInputs,
            accounted_before,
            attempted,
            self.shared.has_unestimated(),
            Some(index),
            Some(bldg_id),
            self.homes_admitted,
            detail.to_string(),
        )
    }

    /// Charges every prepared home's resident inputs pointer-deduplicated,
    /// plus every handle a supplied strong cache retained even when a
    /// preparation failed or a zone-manifest overlay replaced the HPXML
    /// handle, before the first dwelling build.
    fn admit_prepared_inputs<'a>(
        &mut self,
        prepared: impl Iterator<Item = &'a ParsedInputs>,
        cache: Option<&hares_input::ParsedInputsCache>,
        index: usize,
        bldg_id: i64,
        budget: MemoryBudget,
    ) -> Result<()> {
        let before = self.shared.bytes();
        for inputs in prepared {
            self.shared.add_prepared_inputs(inputs);
        }
        if let Some(cache) = cache {
            let delta = cache.retained_since(&mut self.cache_cursor);
            self.shared.add_retained_inputs(&delta);
        }
        self.admit_shared_growth(
            before,
            index,
            bldg_id,
            budget,
            "the prepared inputs already resident before the first build exceed the memory budget",
        )
    }

    /// Reconciles the parsed handles the shared cache newly retained during a
    /// wave, including handles cached by a home whose later manifest or
    /// blueprint build failed. The publication cursor visits each retained
    /// handle once, so reconciliation stays linear across failed waves.
    fn reconcile_cache(
        &mut self,
        cache: &hares_input::ParsedInputsCache,
        index: usize,
        bldg_id: i64,
        budget: MemoryBudget,
    ) -> Result<()> {
        let delta = cache.retained_since(&mut self.cache_cursor);
        if delta.is_empty() {
            return Ok(());
        }
        let before = self.shared.bytes();
        self.shared.add_retained_inputs(&delta);
        self.admit_shared_growth(
            before,
            index,
            bldg_id,
            budget,
            "shared inputs cached by the completed build wave raise the accounted projection \
             above the memory budget",
        )
    }

    fn admit_dwelling(
        &mut self,
        dwelling: &Dwelling,
        index: usize,
        budget: MemoryBudget,
    ) -> Result<()> {
        let charge = budget.per_dwelling_bytes();
        let before_live = (self.live_home_count as u64).saturating_mul(charge);
        let before_shared = self.shared.bytes();
        let before_result = self.result_bytes;
        let accounted_before = before_shared
            .saturating_add(before_live)
            .saturating_add(before_result);

        self.shared.add_dwelling(dwelling);
        let new_shared = self.shared.bytes();
        let unestimated_shared = self.shared.has_unestimated();
        let shared_attempted = new_shared
            .saturating_add(before_live)
            .saturating_add(before_result);
        check_admission(
            budget,
            MemoryComponent::SharedInputs,
            accounted_before,
            shared_attempted,
            unestimated_shared,
            Some(index),
            Some(dwelling.bldg_id),
            self.homes_admitted,
            if unestimated_shared {
                "a shared input owner's estimate saturated; budgeted admission refuses \
                 unestimated shared inputs"
                    .to_string()
            } else {
                format!(
                    "shared inputs after building home {index} raise the accounted projection \
                     above the memory budget"
                )
            },
        )?;

        let (new_result, unestimated_result) = match projected_recorder_bytes(dwelling) {
            Some(home_result) => match before_result.checked_add(home_result) {
                Some(total) => (total, false),
                None => (u64::MAX, true),
            },
            None => (u64::MAX, true),
        };
        let result_attempted = new_shared
            .saturating_add(before_live)
            .saturating_add(new_result);
        check_admission(
            budget,
            MemoryComponent::Results,
            accounted_before,
            if unestimated_result {
                u64::MAX
            } else {
                result_attempted
            },
            unestimated_result,
            Some(index),
            Some(dwelling.bldg_id),
            self.homes_admitted,
            results_remediation_detail(dwelling),
        )?;

        let new_live_count = self.live_home_count.saturating_add(1);
        let (new_live_bytes, unestimated_live) = match (new_live_count as u64).checked_mul(charge) {
            Some(bytes) => (bytes, false),
            None => (u64::MAX, true),
        };
        let live_attempted = new_shared
            .saturating_add(new_live_bytes)
            .saturating_add(new_result);
        check_admission(
            budget,
            MemoryComponent::LiveHomes,
            accounted_before,
            if unestimated_live {
                u64::MAX
            } else {
                live_attempted
            },
            unestimated_live,
            Some(index),
            Some(dwelling.bldg_id),
            self.homes_admitted,
            format!(
                "retaining home {index} at the {charge} B per-dwelling charge exceeds the \
                 memory budget"
            ),
        )?;

        self.result_bytes = new_result;
        self.live_home_count = new_live_count;
        self.homes_admitted = self.homes_admitted.saturating_add(1);
        Ok(())
    }
}

/// One home's build outcome, the fleet constructors' shared partition unit.
type BuildOutcome = std::result::Result<Dwelling, DwellingBuildError>;

/// The construction's worker pool: `None` for a serial construction.
fn build_step_pool(n_threads: usize) -> Result<Option<rayon::ThreadPool>> {
    if n_threads == 0 {
        return Ok(None);
    }
    let builder = ThreadPoolBuilder::new().num_threads(n_threads);
    #[cfg(test)]
    let builder = builder
        .start_handler(|_| adjust_dedicated_pool_worker_count(1))
        .exit_handler(|_| adjust_dedicated_pool_worker_count(-1));
    builder
        .build()
        .map(Some)
        .map_err(|err| FleetError::ThreadPoolBuild(err.to_string()))
}

/// Per-home work in input order: on the step pool when the batch is
/// multi-home and the pool carries more than one worker, serially otherwise.
/// `par_iter`'s indexed collect preserves input order, so the result matches
/// the serial loop's order whatever the thread count.
fn map_homes<T, U, F>(homes: &[T], step_pool: Option<&rayon::ThreadPool>, build: F) -> Vec<U>
where
    T: Sync,
    U: Send,
    F: Fn(&T) -> U + Send + Sync,
{
    match step_pool {
        Some(pool) if homes.len() > 1 && pool.current_num_threads() > 1 => {
            pool.install(|| homes.par_iter().map(build).collect())
        }
        _ => homes.iter().map(build).collect(),
    }
}

/// The refusal a per-home voltage vector's value outside the engine's
/// override band produces, shared by every batch entry point that validates
/// one.
pub(super) fn invalid_grid_voltage(index: usize, voltage_pu: f64) -> FleetError {
    FleetError::InvalidGridVoltage {
        index,
        message: format!(
            "{voltage_pu} pu is not an accepted grid voltage override: pass exactly 0.0 for an \
             outage or a finite per-unit value in the band the engine accepts"
        ),
    }
}

/// Dedicated-pool workers currently alive in the test process. The lifecycle
/// handlers let resource tests wait on actual worker exit rather than sampling
/// `/proc` while Rayon starts or stops threads asynchronously.
#[cfg(test)]
static DEDICATED_POOL_WORKER_COUNT: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
#[cfg(test)]
static DEDICATED_POOL_WORKER_CHANGED: std::sync::Condvar = std::sync::Condvar::new();

#[cfg(test)]
fn adjust_dedicated_pool_worker_count(delta: isize) {
    let mut count = DEDICATED_POOL_WORKER_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if delta > 0 {
        *count += 1;
    } else {
        *count -= 1;
    }
    DEDICATED_POOL_WORKER_CHANGED.notify_all();
}

/// Waits until every dedicated pool worker has exited, with a bounded failure
/// instead of a timing-based assertion.
#[cfg(test)]
pub(super) fn wait_for_dedicated_pool_workers(expected: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut count = DEDICATED_POOL_WORKER_COUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while *count != expected {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "dedicated pool worker count did not reach {expected} within 5s; current={count}"
        );
        let (next, _) = DEDICATED_POOL_WORKER_CHANGED
            .wait_timeout(count, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        count = next;
    }
}

/// The test-only site accumulator for the fleet's per-dwelling step
/// handoff: each per-dwelling closure brackets exactly the step call
/// with `thread_allocations()` reads and adds the difference here, so
/// the witness can attribute the handoff's allocations to the loop's
/// own site (the counting allocator's counts are per thread, and the
/// loop's closures may run on any worker).
#[cfg(test)]
static FLEET_STEP_HANDOFF_SITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The stepping tests' exclusivity lock: the coverage build runs the
/// suite in one process on many threads, and the handoff site's
/// accumulator is process-global (the loop's closures run on any rayon
/// worker, so it cannot be thread-local). Every test that steps a fleet
/// holds this guard across its body, so the differential witness's
/// windows count only their own fleet's steps.
#[cfg(test)]
pub(super) static FLEET_STEP_EXCLUSIVITY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Resets the handoff site's accumulator. Test-only.
#[cfg(test)]
pub(super) fn reset_fleet_step_handoff_site() {
    FLEET_STEP_HANDOFF_SITE.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Reads the handoff site's accumulator. Test-only.
#[cfg(test)]
pub(super) fn fleet_step_handoff_site() -> u64 {
    FLEET_STEP_HANDOFF_SITE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a dwelling no longer participates in fleet weather preflight,
/// timestamp alignment, batch input application, or stepping: permanently
/// failed after a panic, or ended by a latched `terminal_error` (a non-panic
/// run-ending failure).
///
/// The two states stay distinct in [`step_dwellings_parallel_into`]: a
/// panicked dwelling returns [`SimError::Skipped`], while an ended one
/// short-circuits inside `Dwelling::step_into_with_weather` with
/// [`SimError::Engine`].
pub(super) fn is_dwelling_inactive(dwelling: &Dwelling) -> bool {
    dwelling.failed || dwelling.has_terminal_error()
}

/// The fleet's per-dwelling step loop, writing each dwelling's step
/// result in place into its slot of `results`: the slots are the
/// caller's persistent per-dwelling results, so a caller that holds the
/// buffer across steps (the Python fleet binding) pays the
/// zone-temperature allocation once, at the first step, and the loop's
/// steady state allocates nothing for the result. The by-value
/// [`SteppableFleet::step`] hands the same loop a fresh buffer per call,
/// so its per-call allocations are unchanged.
///
/// Every field of a slot's result is overwritten on the success path
/// (the `run_timestep_into` contract), and a slot that does not step
/// successfully carries the error instead, so no mutation point can
/// leak a stale result: the slots are write-only within a step and
/// re-derived before every read. `weather` was preflighted for the whole
/// fleet before any dwelling stepped, so the per-dwelling tick lookup is
/// a plain slice index or copy with no allocation.
fn step_dwellings_parallel_into(
    dwellings: &mut [Dwelling],
    results: &mut [std::result::Result<StepResult, SimError>],
    weather: FleetWeather<'_>,
) {
    debug_assert_eq!(dwellings.len(), results.len());
    if let FleetWeather::PerPremise(ticks) = weather {
        debug_assert_eq!(dwellings.len(), ticks.len());
    }
    let _guard = PanicHookGuard::new();
    #[cfg(debug_assertions)]
    #[cfg(feature = "profiling")]
    {
        assert!(
            panic_hook::is_installed(),
            "custom panic hook must be installed before dwelling stepping"
        );
    }

    dwellings
        .par_iter_mut()
        .zip(results.par_iter_mut())
        .enumerate()
        .for_each(|(index, (dwelling, slot))| {
            if dwelling.failed {
                *slot = Err(SimError::Skipped {
                    bldg_id: dwelling.bldg_id,
                    message: "dwelling permanently failed after prior panic".to_string(),
                });
                return;
            }
            let tick = match weather {
                FleetWeather::None => None,
                FleetWeather::Broadcast(tick) => Some(tick),
                FleetWeather::PerPremise(ticks) => Some(ticks[index]),
            };
            #[cfg(test)]
            let site_before = hares_types::alloc_count::thread_allocations();
            let stepped = panic::catch_unwind(AssertUnwindSafe(|| {
                // The step writes the slot's Ok variant in place: the
                // reused result the loop steps through. A slot holding
                // Err from an earlier failed step has no buffer to
                // reuse; the slot is re-seeded fresh and the new
                // buffer's first fill is that recovery's own cost.
                match slot {
                    Ok(step_result) => dwelling.step_into_with_weather(tick, step_result),
                    Err(_) => {
                        *slot = Ok(StepResult::default());
                        match slot {
                            Ok(step_result) => dwelling.step_into_with_weather(tick, step_result),
                            Err(_) => unreachable!("the slot was just re-seeded as Ok"),
                        }
                    }
                }
            }));
            #[cfg(test)]
            if let (Some(before), Some(after)) =
                (site_before, hares_types::alloc_count::thread_allocations())
            {
                FLEET_STEP_HANDOFF_SITE.fetch_add(
                    after.wrapping_sub(before),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            match stepped {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    *slot = Err(SimError::Engine {
                        bldg_id: dwelling.bldg_id,
                        message: err.to_string(),
                    });
                }
                Err(payload) => {
                    dwelling.failed = true;
                    let handler_result = panic::catch_unwind(AssertUnwindSafe(|| {
                        Err::<(), SimError>(SimError::Panic {
                            bldg_id: dwelling.bldg_id,
                            message: panic_hook::panic_payload_to_string(payload),
                        })
                    }));
                    let panic_result = match handler_result {
                        Ok(result) => result,
                        Err(_) => {
                            record_double_panic_prevented();
                            tracing::error!(
                                bldg_id = dwelling.bldg_id,
                                "CRITICAL: error handling panicked \
                                 (double-panic prevented) in fleet::step_dwellings_parallel"
                            );
                            Err(SimError::Panic {
                                bldg_id: dwelling.bldg_id,
                                message: "panic handling failed (double-panic prevented)".into(),
                            })
                        }
                    };
                    if let Err(err) = panic_result {
                        *slot = Err(err);
                    }
                }
            }
        });
}
