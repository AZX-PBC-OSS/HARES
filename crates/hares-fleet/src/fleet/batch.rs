//! Batch fleet construction and simulation: the fleet's selection
//! restriction, panic-isolated dwelling construction, and the ordered
//! streaming fold over the homes.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::dwelling::SiteOffsetResolution;
use hares_core::{
    Dwelling, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings, RunResult,
    SimulationEngine, WarmupOutcome,
};
use hares_input::{
    DefaultsSource, InputSource, PhysicsProfile, ResStockBuilding, ResStockVersion,
    SampleWeightClass, Selection, SimulationConfig, WeatherInput, classify_sample_weight,
    parse_resstock_metadata,
};
use hares_types::HaresError;
use hares_types::panic_hook::{self, PanicHookGuard, record_double_panic_prevented};
use rayon::prelude::*;

use crate::fold::{
    Alignment, Coverage, FleetFold, FleetReport, FleetResult, FoldRows, HomeClosureTelemetry,
    HomeFoldAlignment, HomeFoldState, HomeResult, ReducerFeed, fields_retained_bytes,
    home_result_row_heap_bytes, homes_batch, reduced_table_retained_bytes, run_health_heap_bytes,
    run_metrics_heap_bytes,
};
use crate::memory::{MemoryBudget, MemoryComponent, max_admitted_homes, refuse_memory_budget};

use super::resstock::{
    matches_filter, path_is_readable_weather_file, resolve_weather_path_for_building,
    resstock_sim_config, resstock_weather_year, validate_fleet_building_zone,
};
use super::shard::{
    FleetMergeOptions, FleetMergedResult, FleetShardPlan, FleetShardSpec, FragmentPath,
};
use super::sim_budget::{SharedInputObserver, SimulationBudget};
use super::sink::{
    ArrowIpcFleetSink, FleetHomeRecord, FleetResultSink, FleetRunSummary, FragmentManifestMetadata,
};
use super::time_grid::{
    check_time_grid, decide_fold_rows, describe_time_grid, home_fold_alignment,
    resolved_offsets_sorted,
};
use super::{
    DwellingBuildError, FLEET_REPORT_NAME, FleetBuildReport, FleetError, HomeStatus, Result,
    cached_fleet_pool, check_physics_profile_homogeneity, home_status,
};

const DEFAULT_RESSTOCK_VERSION: ResStockVersion = ResStockVersion::V2025_1;

type ProgressCallback = Arc<dyn Fn(usize, usize) + Send + Sync + 'static>;

/// One pre-pass entry's outcome: its site-offset resolution, or the panic
/// payload its worker caught. The lowest-index panic resumes.
type PrePassOutcome = std::result::Result<SiteOffsetResolution, Box<dyn std::any::Any + Send>>;

#[derive(Debug, Clone)]
pub(super) struct FleetEntry {
    pub(super) config: DwellingConfig,
    pub(super) sample_weight: f64,
}

/// Options for [`Fleet::simulate_with_options`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FleetSimulateOptions {
    /// Worker thread count; nonzero values reuse the process-global cached pool
    /// for that count, while `0` uses the global Rayon pool.
    pub n_threads: usize,
    /// Requested homes per streaming chunk; the budgeted path clamps it to
    /// the maximum homes the memory budget admits.
    pub chunk_size: NonZeroUsize,
    /// Optional caller-declared accounted-memory ceiling; `None` keeps the
    /// unbudgeted streaming path with no new refusal or accounting.
    pub memory_budget: Option<MemoryBudget>,
    /// The global home index of the fleet's first entry; `None` is zero.
    pub home_index_offset: Option<usize>,
    /// Whether failed homes make the run return [`FleetError::FleetRunFailures`].
    pub raise_on_failure: bool,
}

impl Default for FleetSimulateOptions {
    fn default() -> Self {
        Self {
            n_threads: 0,
            chunk_size: NonZeroUsize::new(64).expect("the default chunk size is non-zero"),
            memory_budget: None,
            home_index_offset: None,
            raise_on_failure: false,
        }
    }
}

impl FleetSimulateOptions {
    /// Default options: the global Rayon pool, chunk size 64, no budget.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the worker thread count, reusing the cached pool for nonzero values.
    #[must_use]
    pub fn with_threads(mut self, n_threads: usize) -> Self {
        self.n_threads = n_threads;
        self
    }

    /// Sets the requested streaming chunk size.
    #[must_use]
    pub fn with_chunk_size(mut self, chunk_size: NonZeroUsize) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    /// Sets the accounted-memory budget.
    #[must_use]
    pub fn with_memory_budget(mut self, budget: MemoryBudget) -> Self {
        self.memory_budget = Some(budget);
        self
    }

    /// Sets the global home index of the fleet's first entry.
    #[must_use]
    pub fn with_home_index_offset(mut self, offset: usize) -> Self {
        self.home_index_offset = Some(offset);
        self
    }

    /// Sets whether failed homes make the run return [`FleetError::FleetRunFailures`].
    #[must_use]
    pub fn with_raise_on_failure(mut self, raise: bool) -> Self {
        self.raise_on_failure = raise;
        self
    }
}

/// Fleet runner for parallel dwelling simulation.
#[derive(Clone)]
pub struct Fleet {
    pub(super) entries: Vec<FleetEntry>,
    progress: Option<ProgressCallback>,
    /// The declared time alignment; `None` keeps the homes' own local
    /// calendars and requires a single site offset across the homes.
    alignment: Option<Alignment>,
    /// The construction report, recorded when the fleet was built from
    /// ResStock metadata.
    build_report: Option<FleetBuildReport>,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet")
            .field("entries", &self.entries)
            .field("progress", &self.progress.as_ref().map(|_| "..."))
            .field("alignment", &self.alignment)
            .field("build_report", &self.build_report)
            .finish()
    }
}

impl Fleet {
    /// Constructs a fleet from explicit dwelling configs.
    ///
    /// # Errors
    ///
    /// [`FleetError::HeterogeneousPhysicsProfiles`] when the configs mix
    /// physics profiles,
    /// [`FleetError::ReservedReportName`] when a home's config already
    /// carries a report named `fleet`, and
    /// [`FleetError::DuplicateDestination`] when two homes' file
    /// destinations resolve to the same path.
    pub fn from_buildings(configs: Vec<DwellingConfig>) -> Result<Self> {
        check_home_configs(&configs)?;
        let entries = configs
            .into_iter()
            .map(|config| FleetEntry {
                config,
                sample_weight: 1.0,
            })
            .collect();
        Ok(Self {
            entries,
            progress: None,
            alignment: None,
            build_report: None,
        })
    }

    /// Constructs a fleet from ResStock metadata and local data directories.
    ///
    /// # Layout policy: the unpacked buildings directory is required
    ///
    /// `buildings_dir` must hold one directory per building, named
    /// `bldg<bldg_id:07>`, containing that building's `home.xml` and
    /// `in.schedules.csv`: the layout `hares.data.resstock` unpacks every
    /// dataset zip to, and the committed `tests/fixtures/resstock/<version>`
    /// buildings carry. The engine never reads HPXML or schedules out of the
    /// dataset's zip archives, so the fleet does not unpack either; a
    /// building whose directory or files are missing (as when the dataset
    /// root with its zip archives is passed) is a typed error naming the
    /// building, the missing element and the fix. The layout resolution
    /// covers every metadata row: a `filter` narrows the fleet, not the
    /// parse, so a filtered fleet still requires every metadata building
    /// to be unpacked.
    ///
    /// # The declared weather year and start: nothing hardcoded
    ///
    /// Each building's weather file is resolved from the FIPS code in its
    /// own HPXML (`WeatherStation/Name`) against `weather_dir`, and every
    /// building is resolved before any error is raised: a building whose
    /// weather file cannot be resolved or read is a fleet construction
    /// error, one error naming every failing building with its county.
    ///
    /// The release declares the weather-year rule (`hares_input::WeatherYear`):
    /// 2025.1 ships actual-meteorological-year (AMY 2018) CSV files and declares
    /// `Actual`; 2024.x ships typical (TMY3) EPW files and declares
    /// `Typical`. Every home starts Jan 1 00:00 local standard time at its
    /// own site's standard offset (the resolution the built dwelling runs:
    /// the HPXML `Site`, the weather file's header and the config's
    /// override through `resolve_site_location`). The start's year
    /// is the weather file's own year for an actual-year release (the
    /// calendar year whose hours the file's records cover, read from the
    /// file's dated stamps at construction) and `typical_year` for a
    /// typical-year release: there is no built-in year, so a typical-year
    /// release without the argument is a construction error naming
    /// `typical_year`, raised before any file is read.
    ///
    /// `resstock_version` defaults to the latest known schema when `None`.
    /// `duration` overrides the default 24-hour simulation duration;
    /// when `None`, the default of 24 hours is used for backward compatibility.
    /// `defaults_path` becomes every dwelling's
    /// [`DwellingConfig::defaults`], with the same meaning: the path is
    /// required, and a missing or unreadable defaults tree is a
    /// construction error naming it.
    ///
    /// `master_seed` is the fleet's master random seed: `Some(seed)` seeds
    /// every home's stochastic streams (each home's own streams derive
    /// from the seed and its building id), `None` keeps the documented
    /// default seed of 0. The build report names the seed the fleet runs
    /// under, so a run record is never silent about it.
    ///
    /// `physics_profile` is the physics profile every built home runs; `None`
    /// resolves to [`PhysicsProfile::default()`] (Accurate).
    // The flat keyword-shaped argument list is the point: it mirrors the
    // Python `Fleet.from_resstock` keyword surface name for name.
    #[allow(clippy::too_many_arguments)]
    pub fn from_resstock(
        metadata_path: &Path,
        buildings_dir: &Path,
        weather_dir: &Path,
        resstock_version: Option<ResStockVersion>,
        typical_year: Option<i32>,
        filter: Option<HashMap<String, String>>,
        duration: Option<chrono::Duration>,
        defaults_path: &Path,
        master_seed: Option<u64>,
        physics_profile: Option<PhysicsProfile>,
    ) -> Result<Self> {
        let version = resstock_version.unwrap_or(DEFAULT_RESSTOCK_VERSION);
        // The caller's seed, or the documented default when unspecified.
        // Every home's stochastic streams derive from it and the home's
        // own building id.
        let resolved_master_seed = master_seed.unwrap_or(0);
        let physics_profile = physics_profile.unwrap_or_default();
        // The release's declared weather-year rule, and the start's year
        // when the release is a typical-year one. Both are decided before
        // any file is read.
        let weather_year = resstock_weather_year(version);
        let typical_start_year = match (weather_year, typical_year) {
            (hares_input::WeatherYear::Typical, None) => {
                return Err(FleetError::TypicalYearRequired {
                    version: version.to_string(),
                });
            }
            (hares_input::WeatherYear::Actual, Some(year)) => {
                return Err(FleetError::TypicalYearConflict {
                    version: version.to_string(),
                    year,
                });
            }
            (hares_input::WeatherYear::Actual, None) => None,
            (hares_input::WeatherYear::Typical, Some(year)) => Some(year),
        };

        let buildings = parse_resstock_metadata(metadata_path, version, buildings_dir)
            .map_err(|err| FleetError::ResStock(err.to_string()))?;

        let buildings_parsed = buildings.len();
        let run_duration = duration.unwrap_or_else(|| Duration::hours(24));
        let duration_hours = run_duration.num_seconds() as f64 / 3600.0;

        tracing::info!(
            duration_hours,
            "ResStock fleet simulation duration: {:.1} hours",
            duration_hours,
        );

        let filtered: Vec<ResStockBuilding> = buildings
            .into_iter()
            .filter(|building| matches_filter(&building.characteristics, filter.as_ref()))
            .collect();

        // Every building's weather is resolved before the error is raised,
        // so the one error names every failing building with its county.
        let mut failures: Vec<String> = Vec::new();
        let mut entries = Vec::with_capacity(filtered.len());
        for building in filtered {
            let county = building
                .weather_fips
                .clone()
                .unwrap_or_else(|| "unread".to_string());
            let weather_path =
                match resolve_weather_path_for_building(&building, weather_dir, version) {
                    Some(path) if path_is_readable_weather_file(&path) => path,
                    Some(path) => {
                        failures.push(format!(
                            "bldg{:07} (county {county}): the weather file {} is not found or not \
                         readable",
                            building.bldg_id,
                            path.display()
                        ));
                        continue;
                    }
                    None => {
                        failures.push(format!(
                        "bldg{:07} (county {county}): the HPXML carries no weather station FIPS \
                         code; the weather file cannot be resolved",
                        building.bldg_id
                    ));
                        continue;
                    }
                };

            // The start's year: the weather file's own year for an
            // actual-year release, read from the file's dated stamps
            // (B-1c); the caller's `typical_year` for a typical-year one.
            let start_year = match weather_year {
                hares_input::WeatherYear::Actual => {
                    match hares_input::parse_weather_with_location(
                        &weather_path,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                    ) {
                        Ok(series) => match series.file_year() {
                            Some(year) => year,
                            None => {
                                failures.push(format!(
                                    "bldg{:07} (county {county}): the weather file carries no \
                                     dated records; the actual-year start needs them",
                                    building.bldg_id
                                ));
                                continue;
                            }
                        },
                        Err(err) => {
                            failures.push(format!(
                                "bldg{:07} (county {county}): the weather file cannot be read: \
                                 {err}",
                                building.bldg_id
                            ));
                            continue;
                        }
                    }
                }
                hares_input::WeatherYear::Typical => typical_start_year
                    .expect("checked above: a typical-year release requires the year"),
            };

            // The site's standard offset, the same resolution the built
            // dwelling runs.
            let offset = match hares_core::dwelling::site_offset_from_inputs(
                &InputSource::Path(building.hpxml_path.clone()),
                &WeatherInput::Path(weather_path.clone()),
                &hares_input::SiteLocationOverride::default(),
            ) {
                Ok(offset) => offset,
                Err(err) => {
                    failures.push(format!(
                        "bldg{:07} (county {county}): the site's standard offset cannot be \
                         resolved: {err}",
                        building.bldg_id
                    ));
                    continue;
                }
            };
            let start_time = offset
                .with_ymd_and_hms(start_year, 1, 1, 0, 0, 0)
                .single()
                .expect("Jan 1 midnight is a valid local start");
            tracing::debug!(
                bldg_id = building.bldg_id,
                county = county.as_str(),
                offset_s = offset.local_minus_utc(),
                %start_time,
                "ResStock home start and site offset resolved"
            );

            validate_fleet_building_zone(&building.hpxml_path, &weather_path, building.bldg_id);
            entries.push(FleetEntry {
                config: DwellingConfig {
                    hpxml: InputSource::Path(building.hpxml_path),
                    schedule: Some(InputSource::Path(building.schedule_path)),
                    weather: WeatherInput::Path(weather_path),
                    defaults: DefaultsSource::directory(defaults_path),
                    settings: DwellingSettings::new(
                        resstock_sim_config(
                            run_duration,
                            start_time,
                            weather_year,
                            resolved_master_seed,
                            physics_profile,
                        ),
                        None,
                        building.bldg_id,
                        Some(
                            hares_input::HpxmlDataPatches::from_resstock_characteristics(
                                &building.characteristics,
                            ),
                        ),
                    ),
                    zone_manifest: None,
                },
                sample_weight: building.sample_weight,
            });
        }

        if !failures.is_empty() {
            return Err(FleetError::ResStockWeatherUnresolved {
                count: failures.len(),
                details: failures.join("; "),
            });
        }

        tracing::info!(
            total = entries.len(),
            resolved = entries.len(),
            unresolved = 0,
            "ResStock fleet: every building's weather file resolved and read"
        );

        let report = FleetBuildReport {
            buildings_parsed,
            dwellings_built: entries.len(),
            weather_resolved: entries.len(),
            weather_failed: 0,
            master_seed: resolved_master_seed,
        };
        Ok(Self {
            entries,
            progress: None,
            alignment: None,
            build_report: Some(report),
        })
    }

    /// Declares the fleet's time alignment: `Instant(offset)` buckets
    /// every home's reduction on the offset's period boundaries, aligns
    /// the rows by the period's start instant and labels them at the
    /// offset, so homes at different site offsets reduce onto the same
    /// reference periods; `LocalClock` aligns the rows by the naive local
    /// period start the homes share. Under `Instant` at a non-`RunPeriod`
    /// frequency, every resolved home's start must fall on the declared
    /// offset's step grid and the fleet-wide common window across all
    /// resolved homes must contain at least one whole reference period;
    /// common-window failures name the fleet's first resolved reference
    /// home. `RunPeriod` requires every home to match the reference home's
    /// whole run window. A fleet with no declared alignment keeps the
    /// homes' own local calendars and fails when the homes span more than
    /// one UTC offset.
    #[must_use]
    pub fn with_alignment(mut self, alignment: Alignment) -> Self {
        self.alignment = Some(alignment);
        self
    }

    /// The fleet's construction report: what a ResStock build parsed and
    /// built, and how many homes' weather files resolved. `None` when the
    /// fleet was built by a constructor that parses no metadata and
    /// resolves no weather files.
    #[must_use]
    pub fn build_report(&self) -> Option<&FleetBuildReport> {
        self.build_report.as_ref()
    }

    /// The homes' dwelling configs, in entry order, cloned: exactly what
    /// `simulate` builds and runs, the ResStock constructor's configs
    /// included. A read-only view for tools that report a home's resolved
    /// model of the config the fleet runs; the fleet itself is unchanged.
    #[must_use]
    pub fn home_configs(&self) -> Vec<DwellingConfig> {
        self.entries
            .iter()
            .map(|entry| entry.config.clone())
            .collect()
    }

    /// The fleet's building identities, in fleet order: the order
    /// [`simulate`](Self::simulate) folds its homes in, so a caller can
    /// label the homes table's rows without re-reading the metadata.
    #[must_use]
    pub fn bldg_ids(&self) -> Vec<i64> {
        self.entries
            .iter()
            .map(|entry| entry.config.settings.bldg_id)
            .collect()
    }

    /// Installs a fleet progress callback.
    ///
    /// The callback is called as `(completed, total)` from worker threads.
    ///
    /// Python bindings should reacquire the GIL inside this callback (for example,
    /// using `Python::with_gil`) before touching Python objects like `tqdm`.
    #[must_use]
    pub fn with_progress(mut self, cb: impl Fn(usize, usize) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(cb));
        self
    }

    /// Sets a fleet progress callback without consuming self.
    pub fn set_progress(&mut self, cb: impl Fn(usize, usize) + Send + Sync + 'static) {
        self.progress = Some(Arc::new(cb));
    }

    /// Patches sample weights for all fleet entries.
    ///
    /// Each weight is validated with the same rule the ResStock ingestion path
    /// uses ([`hares_input::classify_sample_weight`]): a NaN, infinite, or negative
    /// weight is rejected because it would silently corrupt fleet-level weighted
    /// aggregation, and a zero weight is accepted with a warning (it contributes
    /// nothing but the dwelling may still be useful for standalone simulation).
    ///
    /// # Errors
    ///
    /// Returns [`FleetError::SampleWeightLengthMismatch`] if `weights.len()`
    /// does not match the number of entries, or
    /// [`FleetError::InvalidSampleWeight`] if any weight is non-finite or
    /// negative.
    pub fn with_sample_weights(mut self, weights: Vec<f64>) -> Result<Self> {
        if weights.len() != self.entries.len() {
            return Err(FleetError::SampleWeightLengthMismatch {
                expected: self.entries.len(),
                provided: weights.len(),
            });
        }
        for (entry, weight) in self.entries.iter_mut().zip(weights) {
            match classify_sample_weight(weight) {
                SampleWeightClass::Invalid => {
                    tracing::error!(
                        bldg_id = entry.config.settings.bldg_id,
                        sample_weight = weight,
                        "dwelling has invalid sample_weight (NaN, infinite, or negative)"
                    );
                    return Err(FleetError::InvalidSampleWeight {
                        bldg_id: entry.config.settings.bldg_id,
                        value: weight,
                    });
                }
                SampleWeightClass::Zero => {
                    tracing::warn!(
                        bldg_id = entry.config.settings.bldg_id,
                        "dwelling has zero sample_weight"
                    );
                }
                SampleWeightClass::Positive => {}
            }
            entry.sample_weight = weight;
        }
        Ok(self)
    }

    /// Returns the number of dwellings in the fleet.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true if the fleet has no dwellings.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Simulates the fleet through the streaming ordered fold: the homes
    /// run in consecutive chunks of the fleet's entry order on the fleet's
    /// pool, and each finished chunk's homes fold into the running
    /// [`FleetResult`] one at a time in entry order before the next chunk
    /// starts. The global fold order is the entry order for every chunk
    /// size and thread count, and at most one chunk's home results are
    /// alive at once.
    ///
    /// The fleet appends one report to every home, named `fleet`: the
    /// report's selection restricted to the home's catalogue, at the
    /// `Timestep` frequency, to a callback destination. The callback feeds
    /// each batch into a period reducer the fleet owns and drops the
    /// batch, so a home's result in the fold is its reduced period table,
    /// never its frame.
    ///
    /// When `n_threads > 0`, the run installs the cached pool built for
    /// that thread count (the pool's threads are process-global and reused
    /// across calls; `cached_fleet_pool` builds or returns it). When
    /// `n_threads == 0`, the global Rayon pool is used.
    ///
    /// # Errors
    ///
    /// [`FleetError::ThreadPoolBuild`] when the local pool cannot be
    /// built, [`FleetError::UnmatchedSelection`] when a selection name
    /// matches no home's catalogue, [`FleetError::InvalidAggregationWeight`]
    /// for a weight that is not finite and non-negative,
    /// [`FleetError::NoCoveredWeight`] when the fleet's ok weight is
    /// zero (every home failed, degraded, or carried no positive
    /// weight), [`FleetError::AlignmentRequired`] when the
    /// homes span more than one UTC offset and the fleet declares no
    /// alignment, [`FleetError::HeterogeneousTimeGrid`] when the runs do not
    /// share the declared alignment's time grid (the offending home for a
    /// duration/resolution, start, step-grid or `RunPeriod` mismatch; the
    /// fleet's first resolved reference home for an `Instant` non-`RunPeriod`
    /// fleet-wide common-window failure or checked intersection overflow),
    /// the last two raised in the pre-pass before any home runs, and
    /// [`FleetError::ExternalWeatherUnsupported`] naming the first premise
    /// configured with `WeatherInput::External`: this batch entry point
    /// runs file-backed horizons and cannot supply the per-step
    /// `WeatherTick` values an external-weather premise requires, so the
    /// refusal happens before any home or worker runs.
    pub fn simulate(
        &self,
        report: &FleetReport,
        n_threads: usize,
        chunk_size: NonZeroUsize,
    ) -> Result<FleetResult> {
        self.simulate_with_options(
            report,
            FleetSimulateOptions::new()
                .with_threads(n_threads)
                .with_chunk_size(chunk_size),
        )
    }

    /// [`Self::simulate`] with explicit [`FleetSimulateOptions`].
    ///
    /// With `memory_budget = None` this is the existing streaming run with
    /// no new refusal or accounting. With a budget, the effective chunk size
    /// is clamped to the maximum homes the budget admits at its per-dwelling
    /// charge; before each chunk the running projection (shared inputs, the
    /// chunk's live charge, retained results and fold cells) is checked,
    /// after the chunk's outcomes exist their actual tables and fields are
    /// checked, every `FleetFold` mutation is checked for cell and enum
    /// count-vector growth before it happens, and the final Arrow table
    /// growth is checked before the fold closes. A refusal returns no
    /// `FleetResult`, emits one structured `tracing::warn!` carrying the
    /// refusal fields, and leaves pool and fleet state unchanged.
    ///
    /// With `raise_on_failure = true` and non-zero covered weight, failed
    /// homes return [`FleetError::FleetRunFailures`] instead of a result;
    /// degraded homes are not failures. `home_index_offset` names the global
    /// index of the fleet's first entry.
    ///
    /// # Errors
    ///
    /// As [`Self::simulate`] plus [`FleetError::MemoryBudgetExceeded`] for a
    /// budgeted refusal, [`FleetError::FleetRunFailures`] when
    /// `raise_on_failure` sees a failed home, and
    /// [`FleetError::InvalidShardPlan`] when a home index overflows.
    pub fn simulate_with_options(
        &self,
        report: &FleetReport,
        options: FleetSimulateOptions,
    ) -> Result<FleetResult> {
        self.check_file_backed_weather()?;
        let pool = if options.n_threads == 0 {
            None
        } else {
            Some(cached_fleet_pool(options.n_threads)?)
        };
        let outcome =
            self.simulate_into(report, &options, RunKind::Legacy, false, pool.as_deref())?;
        Ok(outcome
            .legacy_result
            .expect("the legacy run carries its FleetResult"))
    }

    /// Slices the fleet's entries to `spec.home_range()`, preserving the
    /// declared alignment and progress callback and clearing the full-fleet
    /// ResStock construction report rather than misattributing it to the
    /// shard.
    ///
    /// # Errors
    ///
    /// [`FleetError::InvalidShardPlan`] when the range is reversed or extends
    /// past the fleet's entries.
    pub fn shard(&self, spec: &FleetShardSpec) -> Result<Self> {
        let range = spec.home_range();
        if range.start > range.end || range.end > self.entries.len() {
            return Err(FleetError::InvalidShardPlan {
                message: format!(
                    "shard {} range {:?} is outside the fleet's {} home(s)",
                    spec.shard_index(),
                    range,
                    self.entries.len()
                ),
            });
        }
        Ok(Self {
            entries: self.entries[range.clone()].to_vec(),
            progress: self.progress.clone(),
            alignment: self.alignment,
            build_report: None,
        })
    }

    /// Runs the fleet into a streaming [`FleetResultSink`]: each home's
    /// outcome calls `on_home` once in global home-index order (including
    /// degraded and failed homes), the fold closes into the shard-local
    /// aggregate and covered weight delivered once to `on_aggregate`, and
    /// `finish` completes the sink.
    ///
    /// When the fleet's ok weight is zero, the run returns
    /// [`FleetError::NoCoveredWeightStream`] before `raise_on_failure`,
    /// skipping `on_aggregate` and `finish`. Otherwise `raise_on_failure`
    /// returns [`FleetError::FleetRunFailures`] before `on_aggregate` and
    /// `finish`.
    ///
    /// # Errors
    ///
    /// As [`Self::simulate`] plus [`FleetError::NoCoveredWeightStream`],
    /// [`FleetError::FleetRunFailures`], [`FleetError::FleetSink`] from the
    /// sink, and [`FleetError::MemoryBudgetExceeded`] for a budgeted refusal.
    pub fn simulate_to_sink(
        &self,
        report: &FleetReport,
        options: FleetSimulateOptions,
        sink: &mut dyn FleetResultSink,
    ) -> Result<FleetRunSummary> {
        self.check_file_backed_weather()?;
        let pool = if options.n_threads == 0 {
            None
        } else {
            Some(cached_fleet_pool(options.n_threads)?)
        };
        let outcome = self.simulate_into(
            report,
            &options,
            RunKind::Stream { sink },
            false,
            pool.as_deref(),
        )?;
        sink.finish()?;
        let result_bytes = sink.accounted_bytes();
        Ok(FleetRunSummary::new(
            outcome.homes,
            outcome.coverage,
            outcome.ok_count,
            outcome.degraded_count,
            outcome.failed_count,
            outcome.effective_chunk_size,
            outcome.peak_live_home_results,
            options.memory_budget,
            result_bytes,
        ))
    }

    /// Runs the fleet and publishes one canonical Arrow IPC fragment in a
    /// newly created `directory` (failing closed when it already exists).
    /// This is the built-in Arrow IPC fragment producer; callers that stream
    /// to their own destination implement [`FleetResultSink`] directly and
    /// call [`Self::simulate_to_sink`].
    ///
    /// `Some(spec)` requires a pre-sliced fleet (`self.len() ==
    /// spec.home_range().len()`) and a `home_index_offset` of `None` or
    /// `Some(spec.home_range().start)`; no ambiguous auto-slicing happens
    /// here. Every run publishes a fragment at zero local weight when
    /// `raise_on_failure` is false; `raise_on_failure` with failed homes
    /// returns [`FleetError::FleetRunFailures`] before publication. Multi-shard
    /// producers defer unmatched-selection validation to the coordinator and
    /// record their match results in the manifest; unsharded and
    /// single-shard runs enforce it locally.
    ///
    /// # Errors
    ///
    /// As [`Self::simulate`] plus [`FleetError::InvalidShardPlan`],
    /// [`FleetError::FleetRunFailures`], [`FleetError::FleetSink`], and
    /// [`FleetError::MemoryBudgetExceeded`].
    pub fn simulate_to_fragment(
        &self,
        report: &FleetReport,
        directory: &Path,
        shard: Option<FleetShardSpec>,
        options: FleetSimulateOptions,
    ) -> Result<FleetRunSummary> {
        let mut effective_options = options;
        if let Some(spec) = &shard {
            if self.len() != spec.home_range().len() {
                return Err(FleetError::InvalidShardPlan {
                    message: format!(
                        "shard {} covers {} home(s) ({:?}) but the fleet holds {}: pass a \
                         pre-sliced fleet with the shard's home count",
                        spec.shard_index(),
                        spec.home_range().len(),
                        spec.home_range(),
                        self.len()
                    ),
                });
            }
            if let Some(offset) = effective_options.home_index_offset
                && offset != spec.home_range().start
            {
                return Err(FleetError::InvalidShardPlan {
                    message: format!(
                        "shard {} starts at global home {} but home_index_offset is {offset}: \
                         omit the offset or pass the shard's start",
                        spec.shard_index(),
                        spec.home_range().start
                    ),
                });
            }
            if effective_options.home_index_offset.is_none() {
                effective_options.home_index_offset = Some(spec.home_range().start);
            }
        }
        self.check_file_backed_weather()?;
        let pool = if effective_options.n_threads == 0 {
            None
        } else {
            Some(cached_fleet_pool(effective_options.n_threads)?)
        };
        let (shard_index, shard_count, first_home, home_count) = match &shard {
            Some(spec) => (
                spec.shard_index(),
                spec.shard_count(),
                spec.home_range().start,
                spec.home_range().len(),
            ),
            None => (
                0,
                1,
                effective_options.home_index_offset.unwrap_or(0),
                self.len(),
            ),
        };
        let defer_unmatched = shard_count > 1;
        let mut sink = ArrowIpcFleetSink::create(directory, shard)?;
        let outcome = self.simulate_into(
            report,
            &effective_options,
            RunKind::Fragment { sink: &mut sink },
            defer_unmatched,
            pool.as_deref(),
        )?;
        sink.configure_manifest(FragmentManifestMetadata {
            report: report.clone(),
            chunk_size: outcome.effective_chunk_size,
            declared_alignment: self.alignment,
            fold_rows: outcome.metadata.fold_rows,
            time_grid: outcome.metadata.time_grid,
            resolved_offsets_s: outcome.metadata.resolved_offsets_s,
            selection_matched_names: outcome.metadata.selection_matched_names,
            selection_pattern_matched: outcome.metadata.selection_pattern_matched,
            shard_index,
            shard_count,
            first_home,
            home_count,
        })?;
        sink.finish()?;
        let result_bytes = sink.accounted_bytes();
        Ok(FleetRunSummary::new(
            outcome.homes,
            outcome.coverage,
            outcome.ok_count,
            outcome.degraded_count,
            outcome.failed_count,
            outcome.effective_chunk_size,
            outcome.peak_live_home_results,
            effective_options.memory_budget,
            result_bytes,
        ))
    }

    /// Convenience coordinator merge: builds the balanced contiguous plan
    /// over this fleet's homes and the fragment count, then delegates to
    /// [`FleetShardPlan::merge_shards`]. No dwelling config is built or run;
    /// coordinators that already own a plan call the plan directly.
    ///
    /// # Errors
    ///
    /// As [`FleetShardPlan::merge_shards`] plus
    /// [`FleetError::InvalidShardPlan`] when zero fragments are supplied or
    /// more fragments than homes.
    pub fn merge_shards(
        &self,
        report: &FleetReport,
        fragments: &[FragmentPath],
        options: FleetMergeOptions,
    ) -> Result<FleetMergedResult> {
        let plan = FleetShardPlan::contiguous(self.len(), fragments.len())?;
        plan.merge_shards(report, fragments, options)
    }

    /// Refuses a fleet carrying any `WeatherInput::External` premise before
    /// the simulation starts: `Fleet::simulate` drives file-backed horizons
    /// only, and per-step external weather belongs to `SteppableFleet`.
    fn check_file_backed_weather(&self) -> Result<()> {
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.config.weather.is_external() {
                return Err(FleetError::ExternalWeatherUnsupported {
                    index,
                    bldg_id: entry.config.settings.bldg_id,
                });
            }
        }
        Ok(())
    }

    /// The shared streaming run behind every batch entry point: the legacy
    /// `FleetResult` collector, a custom sink, and the fragment producer all
    /// use one prepass, ordered chunk loop, budget enforcement and fold.
    fn simulate_into(
        &self,
        report: &FleetReport,
        options: &FleetSimulateOptions,
        mut kind: RunKind<'_>,
        defer_unmatched: bool,
        pool: Option<&rayon::ThreadPool>,
    ) -> Result<CoreOutcome> {
        let _guard = PanicHookGuard::new();
        #[cfg(debug_assertions)]
        #[cfg(feature = "profiling")]
        {
            assert!(
                panic_hook::is_installed(),
                "custom panic hook must be installed before fleet simulation"
            );
        }

        let total = self.entries.len();
        let home_index_offset = options.home_index_offset.unwrap_or(0);
        if total > 0 && home_index_offset.checked_add(total - 1).is_none() {
            return Err(FleetError::InvalidShardPlan {
                message: format!(
                    "home_index_offset {home_index_offset} plus {total} home(s) overflows the \
                     home index"
                ),
            });
        }
        let chunk_size = options.chunk_size;
        let memory_budget = options.memory_budget;
        let is_legacy = matches!(kind, RunKind::Legacy);
        let completed = AtomicUsize::new(0);
        let progress = self.progress.clone();

        let resolve_offsets = || {
            let meta_cache = hares_input::SiteMetaCache::new();
            self.resolve_site_offsets(|entry| {
                hares_core::dwelling::site_offset_cached_with_diagnostics(
                    &meta_cache,
                    &entry.config.hpxml,
                    &entry.config.weather,
                    &entry.config.settings.sim_config.site_location,
                )
            })
        };
        let home_offsets = match pool {
            Some(pool) => pool.install(resolve_offsets),
            None => resolve_offsets(),
        };
        let fold_rows = decide_fold_rows(&home_offsets, self.alignment)?;
        match fold_rows {
            FoldRows::Instant(offset) => tracing::debug!(
                alignment = "instant",
                offset_s = offset.local_minus_utc(),
                "the fleet's rows align by the period's start instant, labelled \
                 in that instant's wall clock at the offset"
            ),
            FoldRows::LocalClock => tracing::debug!(
                alignment = "local_clock",
                "the fleet's rows align by the naive local period start, labelled \
                 by the homes' local wall clock"
            ),
        }
        check_time_grid(
            &self.entries,
            &home_offsets,
            self.alignment,
            report.frequency,
        )?;
        let resolved_offsets_s = resolved_offsets_sorted(&home_offsets);
        let time_grid = describe_time_grid(&self.entries, &home_offsets, self.alignment)?;

        let mut effective_chunk_size = chunk_size;
        if let Some(budget) = memory_budget {
            let max_homes_u64 = max_admitted_homes(budget, 0);
            if max_homes_u64 == 0 {
                let charge = budget.per_dwelling_bytes();
                return Err(refuse_memory_budget(
                    budget,
                    MemoryComponent::LiveHomes,
                    0,
                    charge,
                    Some(home_index_offset),
                    self.entries
                        .first()
                        .map(|entry| entry.config.settings.bldg_id),
                    0,
                    format!(
                        "the memory budget admits no live home at the {charge} B per-dwelling \
                         charge after its {} B fixed reserve",
                        budget.fixed_reserve_bytes()
                    ),
                ));
            }
            let max_homes = usize::try_from(max_homes_u64).unwrap_or(usize::MAX);
            effective_chunk_size =
                NonZeroUsize::new(chunk_size.get().min(max_homes)).expect("min is non-zero");
        }
        let mut simulation_budget = memory_budget.map(SimulationBudget::new);

        let mut matcher = SelectionMatcher::new(&report.selection);
        let home_alignments: Vec<HomeFoldAlignment> = self
            .entries
            .iter()
            .zip(&home_offsets)
            .map(|(entry, offset)| {
                home_fold_alignment(&entry.config, report.frequency, self.alignment, *offset)
            })
            .collect();

        let mut fold = FleetFold::new(fold_rows);
        if is_legacy && let Some(simulation_budget) = &mut simulation_budget {
            let row_bytes = u64::try_from(total).unwrap_or(u64::MAX).saturating_mul(
                u64::try_from(std::mem::size_of::<HomeResult>()).unwrap_or(u64::MAX),
            );
            let flag_bytes = u64::try_from(total).unwrap_or(u64::MAX);
            simulation_budget.add_result_bytes(row_bytes.saturating_add(flag_bytes));
        }
        let mut homes: Vec<HomeResult> = Vec::new();
        let mut folded_flags: Vec<bool> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        if is_legacy && simulation_budget.is_none() {
            homes.reserve_exact(total);
            folded_flags.reserve_exact(total);
        }
        let mut peak_live = 0usize;
        let mut chunk_start = 0usize;
        let mut coverage = Coverage::default();
        let mut ok_count = 0usize;
        let mut degraded_count = 0usize;
        let mut failed_count = 0usize;

        let shared_parses = hares_input::ParsedInputsCache::new();

        for chunk in self.entries.chunks(effective_chunk_size.get()) {
            if let (Some(simulation_budget), Some(sink_bytes)) =
                (&mut simulation_budget, current_sink_accounted(&kind))
            {
                simulation_budget.set_sink_bytes(sink_bytes);
            }
            let shared_observer = simulation_budget.as_ref().map(SimulationBudget::shared);
            let restrictions = matcher.restrictions(chunk, &shared_parses, shared_observer);
            let is_last_chunk = chunk_start + chunk.len() >= total;
            if is_last_chunk
                && !defer_unmatched
                && let Some(names) = matcher.unmatched()
            {
                return Err(FleetError::UnmatchedSelection { names });
            }
            if let Some(simulation_budget) = &simulation_budget {
                simulation_budget.check_pre_chunk(
                    chunk.len(),
                    home_index_offset.saturating_add(chunk_start),
                    chunk[0].config.settings.bldg_id,
                    chunk_start,
                )?;
            }
            if is_legacy && simulation_budget.is_some() && chunk_start == 0 {
                homes.reserve_exact(total);
                folded_flags.reserve_exact(total);
            }

            let run_chunk = || {
                chunk
                    .par_iter()
                    .zip(restrictions)
                    .zip(&home_alignments[chunk_start..chunk_start + chunk.len()])
                    .map(|((entry, restriction), alignment)| {
                        run_home(
                            entry,
                            report,
                            &restriction,
                            alignment,
                            &shared_parses,
                            shared_observer,
                            &ProgressTracker {
                                callback: progress.as_ref(),
                                completed: &completed,
                                total,
                            },
                        )
                    })
                    .collect::<Vec<HomeRun>>()
            };
            let mut outcomes: Vec<HomeRun> = match pool {
                Some(pool) => pool.install(run_chunk),
                None => run_chunk(),
            };
            shared_parses.evict_documents();

            let (outcomes_vec_bytes, mut pending_outcomes_bytes) = if simulation_budget.is_some() {
                let vec_bytes = u64::try_from(outcomes.capacity())
                    .unwrap_or(u64::MAX)
                    .saturating_mul(
                        u64::try_from(std::mem::size_of::<HomeRun>()).unwrap_or(u64::MAX),
                    );
                let owned = outcomes.iter().fold(0u64, |total, outcome| {
                    total.saturating_add(outcome.retained_bytes())
                });
                (vec_bytes, owned)
            } else {
                (0, 0)
            };
            if let Some(simulation_budget) = &mut simulation_budget {
                simulation_budget.check_after_outcomes(
                    outcomes_vec_bytes.saturating_add(pending_outcomes_bytes),
                    home_index_offset.saturating_add(chunk_start),
                    chunk[0].config.settings.bldg_id,
                    chunk_start,
                )?;
            }

            peak_live = peak_live.max(outcomes.len());
            for (offset, outcome) in outcomes.drain(..).enumerate() {
                let index = chunk_start + offset;
                let home_index = home_index_offset
                    .checked_add(index)
                    .expect("the offset range was checked above");
                let outcome_owned_bytes = if simulation_budget.is_some() {
                    outcome.retained_bytes()
                } else {
                    0
                };
                let folds = outcome.status == HomeStatus::Ok && !outcome.table.is_empty();
                if folds {
                    let projected_growth = match &simulation_budget {
                        Some(simulation_budget) => {
                            let growth = fold.projected_growth_bytes(
                                home_index,
                                outcome.weight,
                                &outcome.fields,
                                &outcome.table,
                            )?;
                            simulation_budget.check_fold_growth(
                                outcomes_vec_bytes.saturating_add(pending_outcomes_bytes),
                                growth,
                                home_index,
                                outcome.bldg_id,
                                index,
                            )?;
                            Some(growth)
                        }
                        None => None,
                    };
                    fold.fold_home(home_index, outcome.weight, &outcome.fields, &outcome.table)?;
                    if let (Some(simulation_budget), Some(growth)) =
                        (&mut simulation_budget, projected_growth)
                    {
                        simulation_budget.add_fold_bytes(growth);
                    }
                }
                coverage.weight_total += outcome.weight;
                match &outcome.status {
                    HomeStatus::Ok => {
                        coverage.weight_ok += outcome.weight;
                        ok_count += 1;
                    }
                    HomeStatus::Degraded(_) => {
                        coverage.weight_degraded += outcome.weight;
                        degraded_count += 1;
                    }
                    HomeStatus::Failed(_) => {
                        coverage.weight_failed += outcome.weight;
                        failed_count += 1;
                    }
                }
                match &mut kind {
                    RunKind::Legacy => {}
                    RunKind::Stream { sink } | RunKind::Fragment { sink } => {
                        sink.on_home(FleetHomeRecord {
                            home_index,
                            bldg_id: outcome.bldg_id,
                            weight: outcome.weight,
                            status: &outcome.status,
                            steps: outcome.steps,
                            entered_fold: folds,
                            metrics: outcome.metrics.as_ref(),
                            closure: outcome.closure,
                            health: outcome.health.as_ref(),
                            fields: &outcome.fields,
                            table: &outcome.table,
                        })?;
                    }
                }
                if options.raise_on_failure
                    && let HomeStatus::Failed(reason) = &outcome.status
                {
                    let line_len = 5 + decimal_len_i64(outcome.bldg_id) + 2 + reason.len();
                    let vector_growth = if failures.len() == failures.capacity() {
                        u64::try_from(std::mem::size_of::<String>()).unwrap_or(u64::MAX)
                    } else {
                        0
                    };
                    let growth = u64::try_from(line_len)
                        .unwrap_or(u64::MAX)
                        .saturating_add(vector_growth);
                    if let Some(simulation_budget) = &simulation_budget {
                        simulation_budget.check_failure_string_growth(
                            outcomes_vec_bytes.saturating_add(pending_outcomes_bytes),
                            growth,
                            home_index,
                            outcome.bldg_id,
                            index,
                        )?;
                    }
                    if failures.len() == failures.capacity() {
                        failures.reserve_exact(1);
                    }
                    let mut line = String::with_capacity(line_len);
                    let _ = write!(&mut line, "home {}: {reason}", outcome.bldg_id);
                    failures.push(line);
                    if let Some(simulation_budget) = &mut simulation_budget {
                        simulation_budget.add_result_bytes(growth);
                    }
                }
                if is_legacy {
                    let status = outcome.status;
                    let old_capacity = homes.capacity();
                    homes.push(HomeResult {
                        bldg_id: outcome.bldg_id,
                        weight: outcome.weight,
                        reason: match &status {
                            HomeStatus::Ok => None,
                            HomeStatus::Degraded(reason) | HomeStatus::Failed(reason) => {
                                Some(reason.clone())
                            }
                        },
                        status,
                        steps: outcome.steps,
                        periods_folded: 0,
                        metrics: outcome.metrics,
                        closure: outcome.closure,
                        health: outcome.health,
                    });
                    if let Some(simulation_budget) = &mut simulation_budget {
                        let grown_bytes =
                            u64::try_from(homes.capacity().saturating_sub(old_capacity))
                                .unwrap_or(u64::MAX)
                                .saturating_mul(
                                    u64::try_from(std::mem::size_of::<HomeResult>())
                                        .unwrap_or(u64::MAX),
                                );
                        simulation_budget.add_result_bytes(grown_bytes);
                        if let Some(home) = homes.last() {
                            simulation_budget.add_result_bytes(home_result_row_heap_bytes(home));
                        }
                    }
                    folded_flags.push(folds);
                }
                pending_outcomes_bytes = pending_outcomes_bytes.saturating_sub(outcome_owned_bytes);
            }
            chunk_start += chunk.len();
        }

        // The in-loop check runs after probing the last chunk. An empty
        // streaming roster has no last chunk, but its whole-fleet selection
        // is still unmatched; keep the legacy empty-fleet result unchanged.
        if total == 0
            && !is_legacy
            && !defer_unmatched
            && let Some(names) = matcher.unmatched()
        {
            return Err(FleetError::UnmatchedSelection { names });
        }

        // The last home is also a chunk boundary. Read the sink before any
        // zero-weight or failure-raising early return so final retention
        // cannot bypass the budget.
        if let (Some(simulation_budget), Some(sink_bytes)) =
            (&mut simulation_budget, current_sink_accounted(&kind))
        {
            simulation_budget.check_sink_bytes(sink_bytes, total)?;
        }

        let metadata = RunMetadata {
            fold_rows,
            resolved_offsets_s,
            time_grid,
            selection_matched_names: matcher.matched_names(),
            selection_pattern_matched: matcher.pattern_matched(),
        };

        if coverage.weight_ok == 0.0 {
            match &mut kind {
                RunKind::Legacy => {
                    if let Some(simulation_budget) = &simulation_budget {
                        simulation_budget.check_no_covered_weight(
                            crate::fold::projected_homes_batch_bytes(&homes),
                            total,
                        )?;
                    }
                    return Err(FleetError::NoCoveredWeight {
                        ok: ok_count,
                        degraded: degraded_count,
                        failed: failed_count,
                        homes: homes_batch(&homes),
                    });
                }
                RunKind::Stream { .. } => {
                    return Err(FleetError::NoCoveredWeightStream {
                        ok: ok_count,
                        degraded: degraded_count,
                        failed: failed_count,
                    });
                }
                RunKind::Fragment { .. } => {}
            }
        }

        if options.raise_on_failure && !failures.is_empty() {
            return Err(FleetError::FleetRunFailures { failures });
        }

        let effective_chunk_size = effective_chunk_size.get();
        match &mut kind {
            RunKind::Legacy => {
                if let Some(simulation_budget) = &simulation_budget {
                    let finish_growth = fold.projected_finish_tables_bytes();
                    simulation_budget.check_finish(finish_growth, total)?;
                }
                let (aggregate, covered_weight, periods) = fold.finish();
                for (home, folds) in homes.iter_mut().zip(folded_flags) {
                    if folds {
                        home.periods_folded = periods;
                    }
                }
                let n_succeeded = ok_count;
                Ok(CoreOutcome {
                    homes: total,
                    coverage,
                    ok_count,
                    degraded_count,
                    failed_count,
                    effective_chunk_size,
                    peak_live_home_results: peak_live,
                    metadata,
                    legacy_result: Some(FleetResult {
                        aggregate,
                        covered_weight,
                        homes,
                        coverage,
                        n_succeeded,
                        peak_live_home_results: peak_live,
                        memory_budget,
                    }),
                })
            }
            RunKind::Stream { sink } => {
                if let Some(simulation_budget) = &simulation_budget {
                    let finish_growth = fold.projected_finish_tables_bytes();
                    simulation_budget.check_finish(finish_growth, total)?;
                }
                let (aggregate, covered_weight, _) = fold.finish();
                sink.on_aggregate(&aggregate, &covered_weight)?;
                if let Some(simulation_budget) = &mut simulation_budget {
                    simulation_budget.check_sink_bytes(sink.accounted_bytes(), total)?;
                }
                Ok(CoreOutcome {
                    homes: total,
                    coverage,
                    ok_count,
                    degraded_count,
                    failed_count,
                    effective_chunk_size,
                    peak_live_home_results: peak_live,
                    metadata,
                    legacy_result: None,
                })
            }
            RunKind::Fragment { sink } => {
                let zero_weight = coverage.weight_ok == 0.0;
                if let Some(simulation_budget) = &simulation_budget {
                    let finish_growth = if zero_weight {
                        fold.projected_empty_finish_tables_bytes()
                    } else {
                        fold.projected_finish_tables_bytes()
                    };
                    simulation_budget.check_finish(finish_growth, total)?;
                }
                let (aggregate, covered_weight) = if zero_weight {
                    fold.finish_empty_schema()
                } else {
                    let (aggregate, covered_weight, _) = fold.finish();
                    (aggregate, covered_weight)
                };
                sink.on_aggregate(&aggregate, &covered_weight)?;
                if let Some(simulation_budget) = &mut simulation_budget {
                    simulation_budget.check_sink_bytes(sink.accounted_bytes(), total)?;
                }
                Ok(CoreOutcome {
                    homes: total,
                    coverage,
                    ok_count,
                    degraded_count,
                    failed_count,
                    effective_chunk_size,
                    peak_live_home_results: peak_live,
                    metadata,
                    legacy_result: None,
                })
            }
        }
    }

    /// The alignment pre-pass: resolves every home's site offset on the
    /// pool's workers and emits the site-location diagnostics serially in
    /// entry order.
    ///
    /// Each entry's resolution runs under `catch_unwind`, and the collected
    /// resolutions keep the entry order, so the diagnostics are emitted in
    /// `0..N` order for every thread count and the lowest-index panic is
    /// resumed after the entries before it have emitted, exactly as a serial
    /// pre-pass would have unwound. `resolve` is the production resolution;
    /// the generic parameter lets the ordering and panic contract be tested
    /// with a controlled resolver.
    pub(super) fn resolve_site_offsets<R>(&self, resolve: R) -> Vec<Option<FixedOffset>>
    where
        R: Fn(&FleetEntry) -> SiteOffsetResolution + Sync,
    {
        let resolutions: Vec<PrePassOutcome> = self
            .entries
            .par_iter()
            .map(|entry| panic::catch_unwind(AssertUnwindSafe(|| resolve(entry))))
            .collect();
        let mut home_offsets = Vec::with_capacity(self.entries.len());
        for (entry, resolution) in self.entries.iter().zip(resolutions) {
            let resolution = match resolution {
                Ok(resolution) => resolution,
                Err(payload) => panic::resume_unwind(payload),
            };
            hares_input::emit_site_diagnostics(&resolution.diagnostics);
            match resolution.offset {
                Ok(offset) => home_offsets.push(Some(offset)),
                Err(err) => {
                    tracing::debug!(
                        bldg_id = entry.config.settings.bldg_id,
                        error = %err,
                        "the fleet's site-offset pre-pass could not resolve the home; \
                         its run fails for the same cause"
                    );
                    home_offsets.push(None);
                }
            }
        }
        home_offsets
    }
}

/// Where the core run's outcomes go: the legacy `FleetResult` collector,
/// a custom sink, or the Arrow IPC fragment producer.
enum RunKind<'a> {
    Legacy,
    Stream { sink: &'a mut dyn FleetResultSink },
    Fragment { sink: &'a mut dyn FleetResultSink },
}

/// The manifest-relevant facts the core run resolves.
struct RunMetadata {
    fold_rows: FoldRows,
    resolved_offsets_s: Vec<i32>,
    time_grid: Option<super::time_grid::TimeGridSpec>,
    selection_matched_names: Vec<String>,
    selection_pattern_matched: bool,
}

/// The core run's outcome shared by the legacy result and the summaries.
struct CoreOutcome {
    homes: usize,
    coverage: Coverage,
    ok_count: usize,
    degraded_count: usize,
    failed_count: usize,
    effective_chunk_size: usize,
    peak_live_home_results: usize,
    metadata: RunMetadata,
    legacy_result: Option<FleetResult>,
}

fn current_sink_accounted(kind: &RunKind<'_>) -> Option<u64> {
    match kind {
        RunKind::Legacy => None,
        RunKind::Stream { sink } | RunKind::Fragment { sink } => Some(sink.accounted_bytes()),
    }
}

pub(super) fn decimal_len_i64(value: i64) -> usize {
    let mut magnitude = value.unsigned_abs();
    let mut digits = 1usize;
    while magnitude >= 10 {
        magnitude /= 10;
        digits += 1;
    }
    digits + usize::from(value < 0)
}

/// The restricted form of the fleet's selection for one home.
enum Restricted {
    /// The home's restricted selection holds no variable: the home gets
    /// no `fleet` report, folds no value and enters no cell's covered
    /// weight.
    NotApplicable,
    /// The restricted selection, as the report's own column list.
    Names(Vec<String>),
    /// A verbosity selection: the run resolves the home's own tier.
    Verbosity(u8),
}

/// The fleet selection's per-home restriction and the unmatched-name
/// bookkeeping. A `Named` name that no home declares, or a `Pattern` that
/// matches nothing in any home, is the unmatched check's error; a variable
/// a home does not declare is not applicable to it.
struct SelectionMatcher {
    selection: Selection,
    /// Per `Named` name, whether any home declared it.
    named_matched: Vec<bool>,
    /// Whether a `Pattern` matched any home's catalogue.
    pattern_matched: bool,
}

impl SelectionMatcher {
    fn new(selection: &Selection) -> Self {
        let named_matched = match selection {
            Selection::Named(names) => vec![false; names.len()],
            _ => Vec::new(),
        };
        Self {
            selection: selection.clone(),
            named_matched,
            pattern_matched: false,
        }
    }

    /// The per-home restrictions for one chunk. A `Verbosity` selection
    /// restricts to itself (the run resolves the home's own tier); a
    /// `Named` or `Pattern` selection probes the home's catalogue, which
    /// exists only once the home's inputs are parsed.
    fn restrictions(
        &mut self,
        chunk: &[FleetEntry],
        shared_parses: &hares_input::ParsedInputsCache,
        shared_observer: Option<&SharedInputObserver>,
    ) -> Vec<Restricted> {
        match &self.selection {
            Selection::Verbosity(verbosity) => chunk
                .iter()
                .map(|_| Restricted::Verbosity(*verbosity))
                .collect(),
            // The diagnostics block rides the home's own run; the fleet's
            // fold reads the report the selection resolves to.
            Selection::Diagnostics => chunk
                .iter()
                .map(|_| Restricted::Names(Vec::new()))
                .collect(),
            Selection::Named(_) | Selection::Pattern(_) => chunk
                .iter()
                .map(|entry| self.restrict_entry(entry, shared_parses, shared_observer))
                .collect(),
        }
    }

    /// Probes one home's catalogue: builds the home's inputs, restricts
    /// the selection to it, and drops the home. A home whose inputs fail
    /// to parse declares nothing; its run fails for the same cause.
    fn restrict_entry(
        &mut self,
        entry: &FleetEntry,
        shared_parses: &hares_input::ParsedInputsCache,
        shared_observer: Option<&SharedInputObserver>,
    ) -> Restricted {
        let dwelling = match build_dwelling_with_shared_observer(
            &entry.config,
            shared_parses,
            shared_observer,
        ) {
            Ok(dwelling) => dwelling,
            Err(_) => return Restricted::NotApplicable,
        };
        let catalogue = dwelling.catalogue();
        match &self.selection {
            Selection::Named(names) => {
                let mut kept = Vec::new();
                for (position, name) in names.iter().enumerate() {
                    if catalogue.is_available(name) {
                        self.named_matched[position] = true;
                        kept.push(name.clone());
                    }
                }
                restricted_from_names(kept)
            }
            Selection::Pattern(pattern) => {
                let matched = hares_output::resolve_selection(
                    &Selection::Pattern(pattern.clone()),
                    &catalogue,
                )
                .unwrap_or_default();
                if matched.is_empty() {
                    Restricted::NotApplicable
                } else {
                    self.pattern_matched = true;
                    Restricted::Names(matched)
                }
            }
            // Handled by `restrictions`.
            Selection::Verbosity(_) | Selection::Diagnostics => Restricted::NotApplicable,
        }
    }

    /// The requested `Named` selection names that matched at least one
    /// home, sorted and unique.
    fn matched_names(&self) -> Vec<String> {
        match &self.selection {
            Selection::Named(names) => {
                let mut matched: Vec<String> = names
                    .iter()
                    .zip(&self.named_matched)
                    .filter(|(_, matched)| **matched)
                    .map(|(name, _)| name.clone())
                    .collect();
                matched.sort();
                matched.dedup();
                matched
            }
            Selection::Verbosity(_) | Selection::Pattern(_) | Selection::Diagnostics => Vec::new(),
        }
    }

    /// Whether a `Pattern` selection matched at least one home.
    fn pattern_matched(&self) -> bool {
        self.pattern_matched
    }

    /// The selection names that matched no home's catalogue, after the
    /// last home has been built.
    fn unmatched(&self) -> Option<Vec<String>> {
        match &self.selection {
            Selection::Named(names) => {
                let unmatched: Vec<String> = names
                    .iter()
                    .zip(&self.named_matched)
                    .filter(|(_, matched)| !**matched)
                    .map(|(name, _)| name.clone())
                    .collect();
                (!unmatched.is_empty()).then_some(unmatched)
            }
            Selection::Pattern(pattern) => (!self.pattern_matched).then(|| vec![pattern.clone()]),
            Selection::Verbosity(_) | Selection::Diagnostics => None,
        }
    }
}

fn restricted_from_names(kept: Vec<String>) -> Restricted {
    if kept.is_empty() {
        Restricted::NotApplicable
    } else {
        Restricted::Names(kept)
    }
}

/// The fleet report's `ReportSpec` for one home: the restricted selection
/// at the `Timestep` frequency, to a callback destination. `None` when the
/// home's restricted selection holds no variable.
fn fleet_report_spec(restriction: &Restricted) -> Option<hares_input::ReportSpec> {
    let selection = match restriction {
        Restricted::NotApplicable => return None,
        Restricted::Names(names) => Selection::Named(names.clone()),
        Restricted::Verbosity(verbosity) => Selection::Verbosity(*verbosity),
    };
    Some(hares_input::ReportSpec {
        name: FLEET_REPORT_NAME.to_string(),
        selection,
        frequency: hares_input::Frequency::Timestep,
        destination: hares_input::Destination::Callback,
    })
}

/// The config's step count: the run's duration tiled by its step. The
/// config's validation rejects a zero duration and one that is not a
/// multiple of the step.
fn configured_steps(config: &SimulationConfig) -> u64 {
    let step = config.time_res.num_seconds();
    if step > 0 {
        u64::try_from(config.duration.num_seconds() / step).unwrap_or(0)
    } else {
        0
    }
}

/// The fleet's construction-time config checks: one physics profile
/// across the homes, a home whose config already carries a report named
/// `fleet`, and two homes whose file destinations resolve to the same path.
fn check_home_configs(configs: &[DwellingConfig]) -> Result<()> {
    check_physics_profile_homogeneity(configs.iter().enumerate().map(|(index, config)| {
        (
            index,
            config.settings.bldg_id,
            config.settings.sim_config.physics_profile,
        )
    }))?;
    let mut seen: HashMap<String, i64> = HashMap::new();
    for config in configs {
        for spec in &config.settings.sim_config.reports {
            if spec.name == FLEET_REPORT_NAME {
                return Err(FleetError::ReservedReportName {
                    bldg_id: config.settings.bldg_id,
                });
            }
            if let Some(path) = spec.destination.path() {
                let key = path.to_string_lossy().to_string();
                match seen.get(&key).copied() {
                    Some(first) if first != config.settings.bldg_id => {
                        return Err(FleetError::DuplicateDestination {
                            first,
                            second: config.settings.bldg_id,
                            path: key,
                        });
                    }
                    _ => {
                        seen.insert(key, config.settings.bldg_id);
                    }
                }
            }
        }
    }
    Ok(())
}

/// One home's completed run: the identity, status and metrics the homes
/// table reads, and the reduced period table the fold consumes.
struct HomeRun {
    bldg_id: i64,
    weight: f64,
    status: HomeStatus,
    steps: u64,
    metrics: Option<hares_core::RunMetrics>,
    /// The run's energy-closure telemetry, from the run result's health.
    closure: Option<HomeClosureTelemetry>,
    /// The run's own health counters, from the run result.
    health: Option<hares_core::RunHealth>,
    /// The home's reduced period table, keyed by the period start's
    /// instant (the epoch key), the `Time` column excluded.
    table: BTreeMap<i64, Vec<Option<f64>>>,
    /// The folded variables' fields, from the home's report schema.
    fields: Vec<arrow::datatypes::Field>,
}

impl HomeRun {
    /// The owned heap retained by this in-flight outcome beyond its inline
    /// `HomeRun` slot: its reduced table, field list, status string, and
    /// nested metric and health allocations.
    fn retained_bytes(&self) -> u64 {
        let mut bytes = reduced_table_retained_bytes(&self.table)
            .saturating_add(fields_retained_bytes(&self.fields, self.fields.capacity()));
        match &self.status {
            HomeStatus::Ok => {}
            HomeStatus::Degraded(reason) | HomeStatus::Failed(reason) => {
                bytes = bytes.saturating_add(u64::try_from(reason.capacity()).unwrap_or(u64::MAX));
            }
        }
        if let Some(metrics) = &self.metrics {
            bytes = bytes.saturating_add(run_metrics_heap_bytes(metrics));
        }
        if let Some(health) = &self.health {
            bytes = bytes.saturating_add(run_health_heap_bytes(health));
        }
        bytes
    }
}

/// Runs one home: its own reports plus the fleet's appended `fleet`
/// report, whose batches the home's period reducer reduces and drops. A
/// construction failure, a run error or a panic is that home's `Failed`
/// status; every other home's run completes and is classified by
/// [`home_status`] (`Ok`, or `Degraded` with its reason). The progress
/// callback fires once per completed home, whatever the outcome.
/// The fleet's progress reporting for one simulation: the callback, the
/// completed counter and the total, one struct so the per-home runner
/// takes one progress argument.
struct ProgressTracker<'a> {
    callback: Option<&'a ProgressCallback>,
    completed: &'a AtomicUsize,
    total: usize,
}

impl ProgressTracker<'_> {
    fn record_one(&self) {
        if let Some(cb) = self.callback {
            let done = self.completed.fetch_add(1, Ordering::Relaxed) + 1;
            cb(done, self.total);
        }
    }

    fn is_installed(&self) -> bool {
        self.callback.is_some()
    }
}

fn run_home(
    entry: &FleetEntry,
    report: &FleetReport,
    restriction: &Restricted,
    fold_alignment: &HomeFoldAlignment,
    shared_parses: &hares_input::ParsedInputsCache,
    shared_observer: Option<&SharedInputObserver>,
    progress: &ProgressTracker<'_>,
) -> HomeRun {
    let caught = panic::catch_unwind(AssertUnwindSafe(|| {
        run_home_inner(
            entry,
            report,
            restriction,
            fold_alignment,
            shared_parses,
            shared_observer,
            progress,
        )
    }));
    match caught {
        Ok(run) => run,
        Err(payload) => {
            // Guard against double-panic: the message construction
            // allocates, and the progress callback's completion counter
            // is a relaxed add.
            if progress.is_installed() {
                progress.completed.fetch_add(1, Ordering::Relaxed);
            }
            let handler = panic::catch_unwind(AssertUnwindSafe(|| HomeRun {
                bldg_id: entry.config.settings.bldg_id,
                weight: entry.sample_weight,
                status: HomeStatus::Failed(format!(
                    "panicked: {}",
                    panic_hook::panic_payload_to_string(payload)
                )),
                steps: 0,
                metrics: None,
                closure: None,
                health: None,
                table: BTreeMap::new(),
                fields: Vec::new(),
            }));
            match handler {
                Ok(run) => run,
                Err(_) => {
                    record_double_panic_prevented();
                    tracing::error!(
                        bldg_id = entry.config.settings.bldg_id,
                        "CRITICAL: error handling panicked \
                         (double-panic prevented) in fleet::run_home"
                    );
                    HomeRun {
                        bldg_id: entry.config.settings.bldg_id,
                        weight: entry.sample_weight,
                        status: HomeStatus::Failed(
                            "panic handling failed (double-panic prevented)".into(),
                        ),
                        steps: 0,
                        metrics: None,
                        closure: None,
                        health: None,
                        table: BTreeMap::new(),
                        fields: Vec::new(),
                    }
                }
            }
        }
    }
}

fn run_home_inner(
    entry: &FleetEntry,
    report: &FleetReport,
    restriction: &Restricted,
    fold_alignment: &HomeFoldAlignment,
    shared_parses: &hares_input::ParsedInputsCache,
    shared_observer: Option<&SharedInputObserver>,
    progress: &ProgressTracker<'_>,
) -> HomeRun {
    let run = run_home_body(
        entry,
        report,
        restriction,
        fold_alignment,
        shared_parses,
        shared_observer,
    );
    progress.record_one();
    run
}

/// One config's build for [`SteppableFleet::from_configs`]: the dwelling
/// through the shared parses, isolated by [`build_isolated`].
pub(super) fn build_dwelling_isolated(
    config: &DwellingConfig,
    shared_parses: &hares_input::ParsedInputsCache,
) -> std::result::Result<Dwelling, DwellingBuildError> {
    build_isolated(config.settings.bldg_id, || {
        build_dwelling(config, shared_parses)
    })
}

/// One prepared home's build for [`SteppableFleet::from_parsed_inputs`]: the
/// handles the caller already parsed, isolated by [`build_isolated`].
pub(super) fn build_prepared_dwelling_isolated(
    home: &super::steppable::PreparedDwelling,
) -> std::result::Result<Dwelling, DwellingBuildError> {
    build_isolated(home.settings.bldg_id, || build_from_inputs(home))
}

/// One home's construction, isolated so a panic in it becomes that home's
/// [`DwellingBuildError`] rather than unwinding the build. The double-panic
/// mapping names the home and logs when the error handler itself panics, so a
/// construction failure never masquerades as a fleet-wide abort.
pub(super) fn build_isolated<T, F>(
    bldg_id: i64,
    build: F,
) -> std::result::Result<T, DwellingBuildError>
where
    F: FnOnce() -> std::result::Result<T, HaresError>,
{
    let build_result = panic::catch_unwind(AssertUnwindSafe(build));
    match build_result {
        Ok(Ok(dwelling)) => Ok(dwelling),
        Ok(Err(err)) => Err(DwellingBuildError {
            bldg_id,
            message: err.to_string(),
        }),
        Err(payload) => {
            let handler_result = panic::catch_unwind(AssertUnwindSafe(|| DwellingBuildError {
                bldg_id,
                message: panic_hook::panic_payload_to_string(payload),
            }));
            match handler_result {
                Ok(err) => Err(err),
                Err(_) => {
                    record_double_panic_prevented();
                    tracing::error!(
                        bldg_id,
                        "CRITICAL: error handling panicked \
                         (double-panic prevented) in fleet::build_isolated"
                    );
                    Err(DwellingBuildError {
                        bldg_id,
                        message: "panic handling failed (double-panic prevented)".into(),
                    })
                }
            }
        }
    }
}

/// The many-home construction's one build: the config's blueprint through
/// the shared parses, one parse per unique input, and the dwelling built
/// from the frozen blueprint.
fn build_dwelling(
    config: &DwellingConfig,
    shared_parses: &hares_input::ParsedInputsCache,
) -> std::result::Result<Dwelling, HaresError> {
    build_dwelling_with_shared_observer(config, shared_parses, None)
}

/// Builds one home while recording each persistent input immediately after
/// its cache admission, so a later parse or build failure cannot hide retained
/// weather or defaults from the streaming budget.
fn build_dwelling_with_shared_observer(
    config: &DwellingConfig,
    shared_parses: &hares_input::ParsedInputsCache,
    shared_observer: Option<&SharedInputObserver>,
) -> std::result::Result<Dwelling, HaresError> {
    let generation = config.settings.schedule_generation()?;
    if let Some(observer) = shared_observer {
        let weather = shared_parses.parsed_weather(&config.weather)?;
        observer.record_weather(&weather);
        let defaults = shared_parses.parsed_defaults(&config.defaults)?;
        observer.record_defaults(&defaults);
    }
    let inputs = shared_parses.parsed_inputs(
        &config.hpxml,
        config.schedule.as_ref(),
        &config.weather,
        &config.defaults,
        Some(generation),
    )?;
    let inputs = match &config.zone_manifest {
        Some(source) => {
            let manifest = hares_input::parse_zone_manifest(source, "the zone manifest")?;
            inputs.with_zone_manifest(&manifest)?
        }
        None => inputs,
    };
    let inputs_for_observer = shared_observer.map(|_| inputs.clone());
    let result = build_blueprint(inputs, &config.settings);
    if let (Some(observer), Some(inputs)) = (shared_observer, inputs_for_observer) {
        observer.record_inputs(&inputs);
    }
    result
}

/// The dwelling one parsed home builds: the frozen blueprint from the shared
/// handles, then the dwelling built from it.
pub(super) fn build_from_inputs(
    home: &super::steppable::PreparedDwelling,
) -> std::result::Result<Dwelling, HaresError> {
    build_blueprint(home.inputs.clone(), &home.settings)
}

fn build_blueprint(
    inputs: hares_input::ParsedInputs,
    settings: &DwellingSettings,
) -> std::result::Result<Dwelling, HaresError> {
    let builder = DwellingBlueprintBuilder::new(inputs, settings.clone())?;
    builder.freeze()?.build()
}

fn run_home_body(
    entry: &FleetEntry,
    report: &FleetReport,
    restriction: &Restricted,
    fold_alignment: &HomeFoldAlignment,
    shared_parses: &hares_input::ParsedInputsCache,
    shared_observer: Option<&SharedInputObserver>,
) -> HomeRun {
    let failed = |message: String| HomeRun {
        bldg_id: entry.config.settings.bldg_id,
        weight: entry.sample_weight,
        status: HomeStatus::Failed(message),
        steps: 0,
        metrics: None,
        closure: None,
        health: None,
        table: BTreeMap::new(),
        fields: Vec::new(),
    };

    let mut config = entry.config.clone();
    // The fleet's health policy is applied to every home's run.
    config.settings.sim_config.health_policy = report.health_policy.clone();
    if let Some(spec) = fleet_report_spec(restriction) {
        config.settings.sim_config.reports.push(spec);
    }
    let steps = configured_steps(&config.settings.sim_config);

    let mut dwelling =
        match build_dwelling_with_shared_observer(&config, shared_parses, shared_observer) {
            Ok(dwelling) => dwelling,
            Err(err) => return failed(err.to_string()),
        };
    let has_fleet_report = config
        .settings
        .sim_config
        .reports
        .iter()
        .any(|spec| spec.name == FLEET_REPORT_NAME);
    let state = Arc::new(Mutex::new(HomeFoldState::new(fold_alignment)));
    if has_fleet_report
        && let Err(err) =
            dwelling.attach_callback(FLEET_REPORT_NAME, Box::new(ReducerFeed::new(state.clone())))
    {
        return failed(err.to_string());
    }

    let engine = SimulationEngine::new();
    // The one classification: a run error, a panic turned error and a
    // health-policy violation are all `Failed` with the error; a run
    // that finished carries its warnings and health into the status.
    let run: std::result::Result<RunResult, HaresError> = engine
        .run_dwelling(&mut dwelling, &config.settings.sim_config)
        .map(Arc::unwrap_or_clone);
    let status = home_status(&run);
    let result = match run {
        Ok(result) => result,
        Err(err) => return failed(err.to_string()),
    };
    let (table, fields) = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .finish();
    HomeRun {
        bldg_id: entry.config.settings.bldg_id,
        weight: entry.sample_weight,
        status,
        steps,
        metrics: result.metrics,
        closure: Some(HomeClosureTelemetry {
            residual_wh: result.health.energy_closure.system.residual_wh,
            gross_wh: result.health.energy_closure.system.tolerance_gross_wh,
            warmup_days_run: match &result.health.warmup {
                WarmupOutcome::Disabled => None,
                WarmupOutcome::Ran { days_run, .. } => Some(*days_run),
            },
        }),
        health: Some(result.health),
        table,
        fields,
    }
}
