//! Fleet-level parallel dwelling simulation: the report and error types
//! shared by the fleet's runners, the cached worker pool, and the submodules
//! for batch simulation, stepping, observation planning, time-grid alignment
//! and ResStock discovery.

use hares_core::{ActionRowError, RunResult};
use hares_types::HaresError;
use rayon::ThreadPoolBuilder;

use crate::memory::MemoryComponent;
use thiserror::Error;

mod batch;
mod observation;
mod resstock;
mod shard;
mod sim_budget;
mod sink;
mod snapshot;
mod step_batch;
mod steppable;
mod time_grid;

#[cfg(test)]
mod tests;

pub use batch::{Fleet, FleetSimulateOptions};
pub use observation::{BatchObservationPlan, FleetObservationPlan};
pub use shard::{
    FleetMergeOptions, FleetMergedResult, FleetShardPlan, FleetShardSpec, FragmentPath,
};
pub use sink::{FleetHomeRecord, FleetResultSink, FleetRunSummary};
pub use snapshot::FleetSnapshot;
pub use step_batch::{BatchOutput, BatchStepScratch, FleetBatchFailure};
pub use steppable::{
    FleetWeather, PreparedDwelling, SteppableFleet, SteppableFleetOptions,
    admit_roster_before_io_without_shared,
};

/// The report name the fleet appends to every home's config; a home
/// whose own config already carries it is a construction error.
pub const FLEET_REPORT_NAME: &str = "fleet";

/// Rejects a fleet that mixes physics profiles, naming the first conflicting
/// pair.
///
/// `homes` yields each successfully prepared home's `(index, bldg_id,
/// physics_profile)` in input order. The first entry establishes the fleet's
/// profile and the first later entry carrying a different profile forms the
/// reported pair, so the outcome is deterministic across thread counts and
/// ahead of partial per-home preparation failures.
fn check_physics_profile_homogeneity<I>(homes: I) -> Result<()>
where
    I: IntoIterator<Item = (usize, i64, hares_input::PhysicsProfile)>,
{
    let mut first: Option<(usize, i64, hares_input::PhysicsProfile)> = None;
    for (index, bldg_id, profile) in homes {
        match first {
            None => first = Some((index, bldg_id, profile)),
            Some((first_index, first_bldg_id, first_profile)) if profile != first_profile => {
                return Err(FleetError::HeterogeneousPhysicsProfiles {
                    first_index,
                    first_bldg_id,
                    first_profile,
                    second_index: index,
                    second_bldg_id: bldg_id,
                    second_profile: profile,
                });
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Result type for fleet construction operations.
pub type Result<T> = std::result::Result<T, FleetError>;

/// The outcome class of one home's run, decided by [`home_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeStatus {
    /// The run finished clean: no warning, no health event, the warm-up
    /// converged or disabled.
    Ok,
    /// The run finished but carried a degradation: the reason names the
    /// first warning and each non-zero health field. A degraded home is
    /// never a fleet success.
    Degraded(String),
    /// The run did not finish: the error or panic.
    Failed(String),
}

/// The one classification of a home's run. A clean run is
/// [`HomeStatus::Ok`]; a run that finished but carries a warning, a
/// non-zero health counter or an unconverged warm-up is
/// [`HomeStatus::Degraded`], its reason naming the first warning and each
/// non-zero health field; a run error or panic, a `HealthPolicyViolation`
/// under the fleet's health policy included, is [`HomeStatus::Failed`]
/// with the error.
pub fn home_status(run: &std::result::Result<RunResult, HaresError>) -> HomeStatus {
    let result = match run {
        Ok(result) => result,
        Err(err) => return HomeStatus::Failed(err.to_string()),
    };
    let mut events: Vec<String> = Vec::new();
    if let Some(warning) = result.warnings.first() {
        events.push(format!("warning: {warning}"));
    }
    // The run health's one degradation enumeration: every counter and the
    // warm-up outcome, classified from the same list a report fold reads.
    events.extend(result.health.degradation_events());
    if events.is_empty() {
        HomeStatus::Ok
    } else {
        HomeStatus::Degraded(events.join("; "))
    }
}

/// The fleet's construction report: what a ResStock fleet build parsed and
/// built, and how many homes' weather files resolved.
///
/// The counts describe one [`Fleet::from_resstock`] build: every metadata
/// row is a parsed building, the dwellings that survived the filter are the
/// built ones, and the weather counts classify the built dwellings by
/// whether their weather file resolved to a readable file. A fleet built by
/// any other constructor carries no report, because no metadata parse or
/// weather resolution happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FleetBuildReport {
    /// Metadata rows parsed into buildings, before any filter.
    pub buildings_parsed: usize,
    /// Dwellings built from the parsed buildings (post-filter entries).
    pub dwellings_built: usize,
    /// Built dwellings whose weather file resolved to a readable file.
    pub weather_resolved: usize,
    /// Built dwellings whose weather file did not resolve (no FIPS, no
    /// file, or an unreadable file).
    pub weather_failed: usize,
    /// The master random seed every home's stochastic streams derive
    /// from: the caller's, or the documented default of 0 when the
    /// caller passed none.
    pub master_seed: u64,
}

/// Error captured when building an individual dwelling for [`SteppableFleet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DwellingBuildError {
    pub bldg_id: i64,
    pub message: String,
}

/// Errors returned while building a [`Fleet`].
///
/// The enum is `#[non_exhaustive]`: downstream exhaustive `match` expressions
/// over its variants must carry a wildcard arm and will need review when a
/// new variant is added.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FleetError {
    #[error("resstock metadata parse failed: {0}")]
    ResStock(String),
    #[error("a steppable fleet requires at least one dwelling config")]
    EmptySteppableFleetConfig,
    #[error(
        "all dwellings failed to initialize ({} failure(s)): {}",
        count,
        causes.join("; ")
    )]
    AllSteppableDwellingsFailed { count: usize, causes: Vec<String> },
    #[error("failed to build local rayon thread pool: {0}")]
    ThreadPoolBuild(String),
    #[error(
        "the fleet's ok weight is zero: {ok} ok home(s), {degraded} degraded, {failed} failed; \
         every home's status and reason is in the homes table"
    )]
    NoCoveredWeight {
        ok: usize,
        degraded: usize,
        failed: usize,
        homes: arrow::record_batch::RecordBatch,
    },
    #[error("sample_weights length ({provided}) must match fleet size ({expected})")]
    SampleWeightLengthMismatch { expected: usize, provided: usize },
    #[error(
        "dwelling {bldg_id} has invalid sample_weight {value} (must be finite and non-negative)"
    )]
    InvalidSampleWeight { bldg_id: i64, value: f64 },
    #[error(
        "dwelling at index {index} has invalid sample_weight {value} (must be finite and non-negative)"
    )]
    InvalidAggregationWeight { index: usize, value: f64 },
    #[error("verbosity {value} exceeds the maximum of {max}")]
    InvalidOutputVerbosity { value: u8, max: u8 },
    #[error(
        "dwelling {bldg_id} declares a report named '{FLEET_REPORT_NAME}': the name is \
         reserved for the report the fleet appends; rename the home's own report"
    )]
    ReservedReportName { bldg_id: i64 },
    #[error(
        "the schema field '{name}' carries no declared-kind tag: a report schema field \
         without the declared `kind` metadata is a contract violation (the fleet folds \
         every variable by its declared kind; no rule is guessed from the column name)"
    )]
    UndeclaredKind { name: String },
    #[error(
        "no home declares {names:?}: a selection name must be declared by at least one \
         home's catalogue (a home that does not declare a name folds no value for it)"
    )]
    UnmatchedSelection { names: Vec<String> },
    #[error(
        "homes {first} and {second} write file destinations to the same path ({path}): \
         every home's file destination must resolve to its own path"
    )]
    DuplicateDestination {
        first: i64,
        second: i64,
        path: String,
    },
    #[error(
        "fleet already finished: all {total_steps} configured steps have run; \
         stepping past the configured end is an error, not a failure per home"
    )]
    AlreadyFinished { total_steps: u64 },
    #[error("dwelling_index {index} out of range (len={len})")]
    NoSuchHome { index: usize, len: usize },
    #[error("dwelling at index {index} refused the grid voltage override: {message}")]
    InvalidGridVoltage { index: usize, message: String },
    #[error("dwelling at index {index} refused the grid frequency override: {message}")]
    InvalidGridFrequency { index: usize, message: String },
    #[error("dwelling {bldg_id} telemetry snapshot failed: {source}")]
    Telemetry {
        bldg_id: i64,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error(
        "the fleet's homes span more than one UTC offset ({offsets_s:?} s) and declare no \
         alignment: declare one with `with_alignment` (an `Instant` offset the homes \
         reduce and label on, or `LocalClock`)"
    )]
    AlignmentRequired { offsets_s: Vec<i32> },
    #[error(
        "home or fleet reference {bldg_id} fails the fleet's time-grid check: the runs \
         must share duration and resolution, and by the fleet's alignment a shared \
         naive local start (or, under an `Instant` alignment, start instants on the \
         declared offset's step grid whose fleet-wide common window across all \
         resolved homes covers at least one whole reference period; common-window \
         failures name the fleet's first resolved reference home)"
    )]
    HeterogeneousTimeGrid { bldg_id: i64 },
    #[error(
        "dwellings at index {first_index} (bldg_id {first_bldg_id}, physics profile \
         '{first_profile}') and index {second_index} (bldg_id {second_bldg_id}, physics \
         profile '{second_profile}') declare different physics profiles: one fleet aggregates \
         one physics profile; build separate fleets for each profile"
    )]
    HeterogeneousPhysicsProfiles {
        first_index: usize,
        first_bldg_id: i64,
        first_profile: hares_input::PhysicsProfile,
        second_index: usize,
        second_bldg_id: i64,
        second_profile: hares_input::PhysicsProfile,
    },
    #[error(
        "ResStock {version} ships typical (TMY3) weather: pass the run's calendar year \
         as `typical_year`; there is no built-in year"
    )]
    TypicalYearRequired { version: String },
    #[error(
        "ResStock {version} ships actual-year (AMY) weather and reads every file's own \
         year: `typical_year` must be None, got {year}"
    )]
    TypicalYearConflict { version: String, year: i32 },
    #[error(
        "the ResStock fleet's weather failed for {count} building(s); every building was \
         resolved before this error: {details}"
    )]
    ResStockWeatherUnresolved { count: usize, details: String },
    #[error(
        "the snapshot selection is empty: select at least one dwelling, or pass no \
         selection for the full fleet"
    )]
    EmptySnapshotSelection,
    #[error("the snapshot selection repeats dwelling index {index}")]
    DuplicateSnapshotSelection { index: usize },
    #[error("the snapshot frame is malformed: {message}")]
    MalformedSnapshot { message: String },
    #[error("the snapshot does not match this fleet: {message}")]
    SnapshotMismatch { message: String },
    #[error(
        "dwelling {bldg_id} at index {index} has permanently failed: its state is not \
         resumable, so it can neither be snapshotted nor restored"
    )]
    SnapshotFailedDwelling { index: usize, bldg_id: i64 },
    #[error("dwelling {bldg_id} at index {index} failed to snapshot: {message}")]
    SnapshotCapture {
        index: usize,
        bldg_id: i64,
        message: String,
    },
    #[error(
        "cannot compile a fleet observation plan over zero dwellings: the plan resolves its \
         fields against the fleet's homes"
    )]
    EmptyObservationPlanDwellings,
    #[error(
        "observation field `{field}` resolves on no dwelling of the fleet: at least one home must \
         carry the field, or the plan would fill it with a placeholder on every row"
    )]
    UnresolvedObservationField { field: String },
    #[error("dwelling {bldg_id} at index {index} refused the observation field list: {source}")]
    ObservationPlanRejected {
        index: usize,
        bldg_id: i64,
        #[source]
        source: HaresError,
    },
    #[error(
        "the observation plan belongs to fleet {plan}, not fleet {fleet}: a plan fills only the \
         roster it was compiled over"
    )]
    PlanFleetMismatch { plan: u64, fleet: u64 },
    #[error("the thermal epoch slice holds {got} entries for {expected} dwelling plans")]
    ObservationThermalEpochLength { expected: usize, got: usize },
    #[error(
        "dwelling {bldg_id} at index {index} requires thermal epoch {required_epoch}, but its \
         thermal topology is at epoch {current_epoch}; rebuild the fleet observation plan after \
         the envelope patch"
    )]
    ObservationThermalEpochMismatch {
        index: usize,
        bldg_id: i64,
        required_epoch: u64,
        current_epoch: u64,
    },
    #[error(
        "batch grid voltages hold {got} values for {expected} dwellings: one per-unit voltage \
         per dwelling"
    )]
    BatchVoltageLength { expected: usize, got: usize },
    #[error(
        "batch action rows hold {got} values for {dwellings} dwellings of {width} columns: one \
         row per dwelling"
    )]
    BatchActionLength {
        dwellings: usize,
        width: usize,
        got: usize,
    },
    #[error(
        "observation output {observation_index} holds {got} slots for {dwellings} dwellings of \
         {width} fields: the output holds one row per dwelling"
    )]
    BatchOutputLength {
        observation_index: usize,
        dwellings: usize,
        width: usize,
        got: usize,
    },
    #[error(
        "dwelling {bldg_id} at index {index} configures health_policy.max_clamped_actions: a \
         batch action row's clamp count lands through that policy, which can end the run \
         part-way through the batch, so the fleet refuses a batch action row"
    )]
    BatchClampedActionLimit { index: usize, bldg_id: i64 },
    #[error(
        "per-premise weather holds {got} ticks for {expected} dwellings: one WeatherTick per \
         premise"
    )]
    BatchWeatherLength { expected: usize, got: usize },
    #[error("broadcast weather tick rejected: {message}")]
    InvalidBroadcastWeather { message: String },
    #[error("dwelling {bldg_id} at index {index} refused its weather tick: {message}")]
    InvalidWeather {
        index: usize,
        bldg_id: i64,
        message: String,
    },
    #[error(
        "dwelling {bldg_id} at index {index} stands at UTC epoch {dwelling_unix_s}, not the \
         weather tick's {tick_unix_s}"
    )]
    WeatherTimestampMismatch {
        index: usize,
        bldg_id: i64,
        tick_unix_s: i64,
        dwelling_unix_s: i64,
    },
    #[error(
        "dwelling {bldg_id} at index {index} stands at UTC epoch {timestamp_unix_s}, not the \
         fleet's common UTC epoch {expected_unix_s}"
    )]
    UnalignedPremiseTimestamps {
        index: usize,
        bldg_id: i64,
        expected_unix_s: i64,
        timestamp_unix_s: i64,
    },
    #[error("the fleet has no active dwellings: every premise has ended or permanently failed")]
    NoActiveDwellings,
    #[error(
        "dwelling {bldg_id} at index {index} uses ExternalWeatherConfig: batch Fleet simulation \
         runs a file-backed horizon and cannot supply per-step WeatherTick values; build a \
         SteppableFleet and step it with per-step weather instead"
    )]
    ExternalWeatherUnsupported { index: usize, bldg_id: i64 },
    #[error("dwelling {bldg_id} at index {index} refused the action row: {source}")]
    ActionRowRejected {
        index: usize,
        bldg_id: i64,
        #[source]
        source: ActionRowError,
    },
    #[error("restoring dwelling {bldg_id} at index {index} failed: {source}")]
    RestoreFailed {
        index: usize,
        bldg_id: i64,
        #[source]
        source: HaresError,
    },
    #[error("the fleet is corrupted by a failed restore and refuses further mutation: {message}")]
    CorruptedFleet { message: String },
    #[error("invalid shard plan: {message}")]
    InvalidShardPlan { message: String },
    #[error("malformed shard fragment: {message}")]
    MalformedShardFragment { message: String },
    #[error("the shard fragments do not cover the fleet plan: {message}")]
    ShardCoverage { message: String },
    #[error(
        "the fleet's ok weight is zero: {ok} ok home(s), {degraded} degraded, {failed} failed; \
         no aggregate is delivered to the sink"
    )]
    NoCoveredWeightStream {
        ok: usize,
        degraded: usize,
        failed: usize,
    },
    #[error(
        "fleet simulation failed for {} home(s): {}",
        failures.len(),
        failures.join("; ")
    )]
    FleetRunFailures { failures: Vec<String> },
    #[error("fleet sink {operation} failed: {source}")]
    FleetSink {
        operation: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error(
        "fleet memory budget exceeded ({component}): budget {budget_bytes} B, accounted \
         {accounted_bytes} B, attempted {attempted_bytes} B, fixed reserve \
         {fixed_reserve_bytes} B, homes admitted {homes_admitted} \
         (home_index={home_index:?}, bldg_id={bldg_id:?}): {detail}"
    )]
    MemoryBudgetExceeded {
        component: MemoryComponent,
        budget_bytes: u64,
        /// Current accounted projection, excluding the fixed reserve.
        accounted_bytes: u64,
        /// Proposed accounted projection, excluding the fixed reserve; an
        /// unestimable shared-input projection reports the sentinel `u64::MAX`.
        attempted_bytes: u64,
        fixed_reserve_bytes: u64,
        home_index: Option<usize>,
        bldg_id: Option<i64>,
        homes_admitted: usize,
        detail: String,
    },
}

/// Errors returned by [`Fleet::simulate`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SimError {
    #[error("failed to build local rayon thread pool: {0}")]
    ThreadPoolBuild(String),
    #[error("dwelling {bldg_id} failed: {message}")]
    Failed { bldg_id: i64, message: String },
    #[error("dwelling {bldg_id} engine error: {message}")]
    Engine { bldg_id: i64, message: String },
    #[error("dwelling {bldg_id} panicked: {message}")]
    Panic { bldg_id: i64, message: String },
    #[error("dwelling {bldg_id} skipped due to prior failure: {message}")]
    Skipped { bldg_id: i64, message: String },
}

/// The process-global pool cache, keyed by thread count: a pool's
/// threads are built once per distinct count and reused across every
/// later call that asks for the same count. The fleet's `simulate`
/// rebuilt a pool per call, paying the worker threads' spawn on every
/// batch run; the cache pays it once. The pools live for the process's
/// life (a handful of distinct counts at most), their threads parked
/// while idle.
static FLEET_POOLS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<usize, std::sync::Arc<rayon::ThreadPool>>>,
> = std::sync::OnceLock::new();

/// Returns the process's pool for `n_threads` worker threads, built on
/// the first request for the count and shared after. The pool is
/// shared read-only: `install` schedules work on it from any thread.
///
/// # Errors
///
/// [`FleetError::ThreadPoolBuild`] when the pool cannot be built.
fn cached_fleet_pool(n_threads: usize) -> Result<std::sync::Arc<rayon::ThreadPool>> {
    let cache = FLEET_POOLS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut pools = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(pool) = pools.get(&n_threads) {
        return Ok(std::sync::Arc::clone(pool));
    }
    let pool = std::sync::Arc::new(
        ThreadPoolBuilder::new()
            .num_threads(n_threads)
            .build()
            .map_err(|err| FleetError::ThreadPoolBuild(err.to_string()))?,
    );
    pools.insert(n_threads, std::sync::Arc::clone(&pool));
    Ok(pool)
}
