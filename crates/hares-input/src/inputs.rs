//! Input sources and parsed-input handles: where a run's inputs come from
//! (a path, UTF-8 text, or bytes) and the parsed documents shared
//! immutably (`Arc`) across every dwelling built from them. One parse per
//! unique input: a handle parsed once is reused by reference, and the
//! blueprint build reads the shared handles, never the files again.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, NaiveDateTime};

use crate::defaults::{DefaultsStore, ZipLoad, normalize_equipment_key};
use crate::forcing::{ForcingKey, ForcingTable};
use crate::hpxml::Building;
use crate::input::{InputRecord, InputRecordSource};
use crate::schedule::ScheduleTimeSeries;
use crate::schedule_resolve::{DEFAULT_SCHEDULES_CSV, DefaultProfiles};
use crate::weather::{WeatherDstDates, WeatherFormat, WeatherMeta, WeatherTimeSeries};
use hares_physics::zip::{ZipOverride, validate_zip_load};
use hares_types::HaresError;
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// The document's record: where it came from and the SHA-256 of the bytes
/// the parse read. A path source reads the file's bytes (the parse read
/// the same file), a content source hashes its own.
fn input_record(source: &InputSource) -> Result<InputRecord, HaresError> {
    let bytes = source.read()?;
    Ok(InputRecord {
        source: match source {
            InputSource::Path(path) => InputRecordSource::Path(path.clone()),
            InputSource::Text(text) => InputRecordSource::Text(Arc::clone(text)),
            InputSource::Bytes(bytes) => InputRecordSource::Bytes(Arc::clone(bytes)),
        },
        sha256: sha2::Sha256::digest(&bytes).into(),
    })
}

// ── Sources ─────────────────────────────────────────────────────────────────

/// Where one input document comes from: a path, in-memory UTF-8 text, or
/// in-memory bytes. A path is read by the file's own reader (today's
/// behavior, byte for byte); content is parsed from memory.
///
/// The sources serialize: a dwelling's pickle carries its config (the
/// inputs and settings the dwelling rebuilds from), and the rebuild
/// parses the sources exactly as a fresh construction does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputSource {
    /// The document at this path.
    Path(PathBuf),
    /// In-memory UTF-8 text.
    Text(Arc<str>),
    /// In-memory bytes.
    Bytes(Arc<[u8]>),
}

impl InputSource {
    /// A path source.
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    /// The source's path, when the source is a path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path.as_path()),
            Self::Text(_) | Self::Bytes(_) => None,
        }
    }

    /// The source's display form: the path, or a marker for in-memory
    /// content. Error messages name the input through this.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::Path(path) => path.display().to_string(),
            Self::Text(_) => "<content text>".to_string(),
            Self::Bytes(_) => "<content bytes>".to_string(),
        }
    }

    /// The document's content: a path's bytes read from the file, content
    /// source's own bytes.
    pub fn read(&self) -> Result<Vec<u8>, HaresError> {
        match self {
            Self::Path(path) => std::fs::read(path).map_err(|err| {
                HaresError::Io(format!("'{}' could not be read: {err}", path.display()))
            }),
            Self::Text(text) => Ok(text.as_bytes().to_vec()),
            Self::Bytes(bytes) => Ok(bytes.to_vec()),
        }
    }

    /// The document's content as UTF-8 text: a path's bytes read and
    /// validated, content source's own text (a byte source must be UTF-8;
    /// every format this engine reads is a text format).
    pub fn read_text(&self) -> Result<String, HaresError> {
        match self {
            Self::Path(path) => std::fs::read_to_string(path).map_err(|err| {
                HaresError::Io(format!("'{}' could not be read: {err}", path.display()))
            }),
            Self::Text(text) => Ok(text.to_string()),
            Self::Bytes(bytes) => String::from_utf8(bytes.to_vec()).map_err(|err| {
                HaresError::Io(format!(
                    "the input is not valid UTF-8: {err}; every input format is text"
                ))
            }),
        }
    }

    /// The source's identity: a path source is its path; a content source
    /// is its content's digest, so the same content parsed twice is one
    /// parse and a reused allocation is never the same key.
    pub(crate) fn identity(&self) -> SourceIdentity {
        match self {
            Self::Path(path) => SourceIdentity::Path(path.clone()),
            Self::Text(text) => SourceIdentity::Content(content_digest(text.as_bytes())),
            Self::Bytes(bytes) => SourceIdentity::Content(content_digest(bytes)),
        }
    }
}

impl From<PathBuf> for InputSource {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&Path> for InputSource {
    fn from(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }
}

/// A source's identity for the many-home construction's parse cache: a
/// path source is its path, a content source its content's digest. The
/// digest, not the allocation's address: a dropped source and a different
/// source at a reused address must not share a cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SourceIdentity {
    Path(PathBuf),
    Content(u64),
}

/// The content's 64-bit digest: the key a content source identities by,
/// so equal contents share one parse and a reused allocation never does.
fn content_digest(content: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// The weather input: a path (the format detected from the file, today's
/// behavior) or in-memory content with the format given, because a
/// content source cannot be re-detected (the detection reads the path's
/// extension and header lines).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WeatherInput {
    /// The weather file at this path; the format detected as today.
    Path(PathBuf),
    /// In-memory UTF-8 text with the format it parses as.
    Text {
        content: Arc<str>,
        format: WeatherFormat,
    },
    /// In-memory bytes with the format they parse as.
    Bytes {
        content: Arc<[u8]>,
        format: WeatherFormat,
    },
}

impl WeatherInput {
    /// A path source.
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self::Path(path.into())
    }

    /// The source's path, when the source is a path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Path(path) => Some(path.as_path()),
            Self::Text { .. } | Self::Bytes { .. } => None,
        }
    }

    /// The input's content as UTF-8 text (a byte source must be UTF-8:
    /// every weather format is text).
    pub fn read_text(&self) -> Result<String, HaresError> {
        match self {
            Self::Path(path) => std::fs::read_to_string(path).map_err(|err| {
                HaresError::Io(format!("'{}' could not be read: {err}", path.display()))
            }),
            Self::Text { content, .. } => Ok(content.to_string()),
            Self::Bytes { content, .. } => String::from_utf8(content.to_vec()).map_err(|err| {
                HaresError::Io(format!("the weather input is not valid UTF-8: {err}"))
            }),
        }
    }

    pub(crate) fn identity(&self) -> (SourceIdentity, Option<WeatherFormat>) {
        match self {
            Self::Path(path) => (SourceIdentity::Path(path.clone()), None),
            Self::Text { content, format } => (
                SourceIdentity::Content(content_digest(content.as_bytes())),
                Some(*format),
            ),
            Self::Bytes { content, format } => (
                SourceIdentity::Content(content_digest(content)),
                Some(*format),
            ),
        }
    }
}

/// The defaults source: a base directory plus per-file replacements. Every
/// file the tree carries loads from the base directory except the ones
/// `files` names, which load from the given source instead. The base is
/// required: no caller falls back to a working-directory `defaults`, so
/// the numbers a run produces never depend on where it was started.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultsSource {
    /// The defaults directory tree: a missing, unreadable or incomplete
    /// tree is a construction error naming the path.
    pub base: PathBuf,
    /// Relative path -> replacement content, parsed instead of the base
    /// file. An unknown relative path is an error naming the known files.
    pub files: BTreeMap<String, InputSource>,
}

impl DefaultsSource {
    /// A defaults directory with no replacements.
    #[must_use]
    pub fn directory(path: impl Into<PathBuf>) -> Self {
        Self {
            base: path.into(),
            files: BTreeMap::new(),
        }
    }

    /// The source's identity for the many-home construction's parse cache:
    /// the base path and every replacement's path and content digest.
    pub(crate) fn identity(&self) -> DefaultsIdentity {
        DefaultsIdentity {
            base: self.base.clone(),
            files: self
                .files
                .iter()
                .map(|(path, source)| (path.clone(), source.identity()))
                .collect(),
        }
    }
}

/// A defaults source's identity for the parse cache.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DefaultsIdentity {
    base: PathBuf,
    files: Vec<(String, SourceIdentity)>,
}

// ── Parsed handles ──────────────────────────────────────────────────────────

/// One HPXML document, parsed once and shared by reference.
#[derive(Debug, Clone)]
pub struct ParsedHpxml {
    building: Arc<Building>,
    source: InputSource,
}

impl ParsedHpxml {
    /// Parse the document from a path or from memory.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the document cannot be read or parsed.
    pub fn parse(source: &InputSource) -> Result<Self, HaresError> {
        let building = match source {
            InputSource::Path(path) => crate::parse_hpxml(path)
                .map_err(|err| HaresError::Io(format!("HPXML parse failed: {err}")))?,
            InputSource::Text(text) => crate::hpxml::parse_hpxml_str(text)
                .map_err(|err| HaresError::Io(format!("HPXML parse failed: {err}")))?,
            InputSource::Bytes(bytes) => {
                let text = String::from_utf8(bytes.to_vec()).map_err(|err| {
                    HaresError::Io(format!("the HPXML input is not valid UTF-8: {err}"))
                })?;
                crate::hpxml::parse_hpxml_str(&text)
                    .map_err(|err| HaresError::Io(format!("HPXML parse failed: {err}")))?
            }
        };
        Ok(Self {
            building: Arc::new(building),
            source: source.clone(),
        })
    }

    /// A handle over an already-parsed building: the synthetic dwelling's
    /// constructor family, whose buildings are built in code, not parsed.
    #[must_use]
    pub fn from_building(building: Building) -> Self {
        Self {
            building: Arc::new(building),
            source: InputSource::Text(Arc::from("")),
        }
    }

    /// The parsed building, shared by reference.
    #[must_use]
    pub fn building(&self) -> Arc<Building> {
        Arc::clone(&self.building)
    }

    /// A handle over the same source with a replaced parsed building.
    #[must_use]
    pub fn with_building(&self, building: Building) -> Self {
        Self {
            building: Arc::new(building),
            source: self.source.clone(),
        }
    }

    /// Where the document came from: the identity the shared-parse cache
    /// keys on, and the provenance record's seed.
    #[must_use]
    pub fn record(&self) -> &InputSource {
        &self.source
    }
}

/// One weather file, parsed once and shared by reference; each target
/// step's resampled series is cached on the handle, so blueprints on a
/// retained grid share one copy, and so is the surface-independent
/// forcing: a [`ForcingTable`] is built on demand per time grid and cached
/// on the handle, with bounded strong retention. The handle is the
/// weather content's identity, so the tables live and die with it: a
/// dropped handle drops its tables, and a re-parse of a changed file is a
/// new handle with its own. The forcing cache is bounded and single-flight:
/// concurrent callers of one grid build it once, and only the most
/// recently used tables are retained strongly.
#[derive(Debug)]
pub struct ParsedWeather {
    series: Arc<WeatherTimeSeries>,
    /// The resolved series per time grid, first-hour rule, start and
    /// weather-year rule: the key holds all four (they choose the
    /// records the run's steps read), so blueprints on one grid share
    /// one copy. The four most recently used grids stay resident.
    resampled: Mutex<VecDeque<(ResampleKey, Arc<WeatherTimeSeries>)>>,
    forcing: ForcingCache,
    /// Full-year monthly mean dry-bulb temperatures (°C), computed on first
    /// demand and shared lock-free across every dwelling built from this
    /// handle.
    monthly_avg_dry_bulb_c: OnceLock<Option<[f64; 12]>>,
    source: WeatherInput,
    /// The weather input's record (the bytes read and their SHA-256) and
    /// the resolved format, computed once from the parse's own read. A
    /// handle built from an already-parsed series carries none, because
    /// no file was read to build it.
    provenance: Option<(InputRecord, WeatherFormat)>,
}

/// The resample cache's key: the step, the first-hour interpolation, the
/// run's start and the weather-year rule.
type ResampleKey = (
    u32,
    crate::weather::FirstHour,
    NaiveDateTime,
    crate::weather::WeatherYear,
);

/// The most recently used resampled series retained on one weather handle.
/// Period starts are caller-controlled keys, so retention must not grow
/// with the number of periods evaluated over the handle's lifetime.
const RESAMPLED_STRONG_CAPACITY: usize = 4;

impl ParsedWeather {
    /// Parse the weather file from a path or from memory.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the input cannot be read or parsed.
    pub fn parse(source: &WeatherInput) -> Result<Self, HaresError> {
        // The bytes are read once and both parsed and digested from
        // memory: the same read feeds the series and the provenance, so a
        // later records build re-reads nothing.
        let (series, provenance) = match source {
            WeatherInput::Path(path) => {
                crate::weather::weather_extension(path)
                    .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
                let text = std::fs::read_to_string(path).map_err(|source| {
                    HaresError::Io(format!(
                        "weather parse failed: {}",
                        crate::weather::WeatherError::Io {
                            path: path.display().to_string(),
                            source,
                        }
                    ))
                })?;
                let format = crate::weather::detect_weather_format_from_str(path, &text)
                    .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
                let series = parse_weather_str(&text, format)
                    .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
                let record = InputRecord {
                    source: InputRecordSource::Path(path.clone()),
                    sha256: sha2::Sha256::digest(text.as_bytes()).into(),
                };
                (series, Some((record, format)))
            }
            WeatherInput::Text { content, format } => {
                let series = parse_weather_str(content, *format)
                    .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
                let record = InputRecord {
                    source: InputRecordSource::Text(Arc::clone(content)),
                    sha256: sha2::Sha256::digest(content.as_bytes()).into(),
                };
                (series, Some((record, *format)))
            }
            WeatherInput::Bytes { content, format } => {
                let text = String::from_utf8(content.to_vec()).map_err(|err| {
                    HaresError::Io(format!("the weather input is not valid UTF-8: {err}"))
                })?;
                let series = parse_weather_str(&text, *format)
                    .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
                let record = InputRecord {
                    source: InputRecordSource::Bytes(Arc::clone(content)),
                    sha256: sha2::Sha256::digest(content).into(),
                };
                (series, Some((record, *format)))
            }
        };
        Ok(Self {
            series: Arc::new(series),
            resampled: Mutex::new(VecDeque::new()),
            forcing: ForcingCache::default(),
            monthly_avg_dry_bulb_c: OnceLock::new(),
            source: source.clone(),
            provenance,
        })
    }

    /// A handle over an already-parsed series: the synthetic dwelling's
    /// constructor family, whose weather is built in code, not parsed.
    #[must_use]
    pub fn from_series(series: WeatherTimeSeries) -> Self {
        Self {
            series: Arc::new(series),
            resampled: Mutex::new(VecDeque::new()),
            forcing: ForcingCache::default(),
            monthly_avg_dry_bulb_c: OnceLock::new(),
            source: WeatherInput::Path(PathBuf::new()),
            provenance: None,
        }
    }

    /// The input record (the bytes read and their SHA-256) and resolved
    /// format of the parse's own read, `None` for a handle built from an
    /// already-parsed series. `ParsedInputs::build_records` records from
    /// this rather than re-reading the file and re-sniffing its header.
    #[must_use]
    pub(crate) fn provenance(&self) -> Option<&(InputRecord, WeatherFormat)> {
        self.provenance.as_ref()
    }

    /// The parsed series at the file's own step, shared by reference.
    #[must_use]
    pub fn series(&self) -> Arc<WeatherTimeSeries> {
        Arc::clone(&self.series)
    }

    /// The file's header metadata (the site-location resolution reads it).
    #[must_use]
    pub fn meta(&self) -> &WeatherMeta {
        &self.series.meta
    }

    /// Full-year monthly mean dry-bulb temperatures (°C), computed at most once
    /// per weather handle and memoized for subsequent dwellings sharing this
    /// handle. Returns `None` when the underlying series does not cover all
    /// twelve calendar months.
    #[must_use]
    pub fn monthly_avg_dry_bulb_c(&self) -> Option<[f64; 12]> {
        *self
            .monthly_avg_dry_bulb_c
            .get_or_init(|| self.series.monthly_avg_dry_bulb_c())
    }

    /// The series resolved to the run's step, cached on the handle:
    /// blueprints on the same time grid, first-hour rule, start and
    /// weather-year rule share one copy while its grid is among the four
    /// most recently used. The rule, the start and the weather year join
    /// the key because they choose the records the run's steps read.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the resample fails.
    pub fn resampled(
        &self,
        step_secs: u32,
        first_hour: crate::weather::FirstHour,
        start: chrono::NaiveDateTime,
        weather_year: crate::weather::WeatherYear,
    ) -> Result<Arc<WeatherTimeSeries>, HaresError> {
        let key = (step_secs, first_hour, start, weather_year);
        let mut cached = self.resampled.lock().expect("resample cache");
        if let Some(index) = cached.iter().position(|(cached_key, _)| cached_key == &key) {
            let (_, series) = cached.remove(index).expect("the located cache entry");
            cached.push_back((key, Arc::clone(&series)));
            return Ok(series);
        }
        drop(cached);

        let series = if self.series.meta.source_step_secs == step_secs {
            // A request at the file's own step is the file's series: run the
            // same fail-closed validation the full resample runs, then share
            // the allocation instead of deep-cloning the series. The cache
            // avoids rebuilding actual-year addressing on repeated requests.
            self.series
                .resample_precheck(step_secs, weather_year)
                .map_err(|err| HaresError::Io(format!("weather resample failed: {err}")))?;
            Arc::clone(&self.series)
        } else {
            Arc::new(
                self.series
                    .resample(step_secs, first_hour, start, weather_year)
                    .map_err(|err| HaresError::Io(format!("weather resample failed: {err}")))?,
            )
        };
        let mut cached = self.resampled.lock().expect("resample cache");
        // A concurrent caller may have published the same key while this
        // resample ran. Keep one LRU entry per key in either case.
        cached.retain(|(cached_key, _)| cached_key != &key);
        cached.push_back((key, Arc::clone(&series)));
        while cached.len() > RESAMPLED_STRONG_CAPACITY {
            cached.pop_front();
        }
        Ok(series)
    }

    /// Where the file came from: the identity the shared-parse cache keys
    /// on, and the provenance record's seed.
    #[must_use]
    pub fn record(&self) -> &WeatherInput {
        &self.source
    }

    /// The surface-independent forcing table for one time grid, resolved
    /// once per grid key and cached on the handle: every dwelling built
    /// from this handle on that grid reads the same table through its own
    /// `Arc`. The key is the grid key alone, because this handle is the
    /// weather content's identity: a table belongs to the weather it was
    /// built from, and a table built from another handle's weather is that
    /// handle's, never shared through a process-global map. Concurrent
    /// callers of one key run `build` once and share its table. A dropped
    /// handle drops its cache and every table it retains, so the resident
    /// tables are bounded by the handle's lifetime and the cache's
    /// four-table strong-retention bound.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the table's build fails.
    pub fn forcing_table(
        &self,
        key: &ForcingKey,
        build: impl FnOnce() -> Result<ForcingTable, HaresError>,
    ) -> Result<Arc<ForcingTable>, HaresError> {
        self.forcing.get_or_build(key, build)
    }
}

/// How many forcing tables one [`ForcingCache`] retains strongly: the
/// recently used set, most recently used last. A table a dwelling still
/// holds stays alive through the dwelling's own `Arc` past this bound; the
/// bound caps what the handle itself pins.
const FORCING_STRONG_CAPACITY: usize = 4;

/// How many table publications one [`ForcingCache`] serves between sweeps
/// of its dead weak entries. The sweep is amortised: a stale key costs one
/// dead map entry until the next sweep, and the sweep never removes an
/// in-flight build.
const FORCING_WEAK_PRUNE_INTERVAL: usize = 64;

/// A key's forcing-cache entry: an in-flight build other callers wait on,
/// or a weak handle to the published table. The table is held strongly in
/// [`ForcingCacheState::recent`], so a ready entry whose weak has died is
/// a table no owner kept: the next caller rebuilds it.
#[derive(Debug, Clone)]
enum ForcingEntry {
    InFlight(Arc<InFlight>),
    Ready(Weak<ForcingTable>),
}

/// The bounded single-flight cache of forcing tables on one
/// [`ParsedWeather`] handle: one build per key however many concurrent
/// callers request it, and at most [`FORCING_STRONG_CAPACITY`] tables
/// retained strongly. The entries map keys to a weak reference (a ready
/// table) or an in-flight signal, and `recent` holds the strong
/// references, most recently used last, so a table no dwelling holds and
/// that has fallen out of `recent` is freed even though its key stays in
/// the map until the next sweep.
#[derive(Debug, Default)]
struct ForcingCache {
    state: Mutex<ForcingCacheState>,
}

#[derive(Debug, Default)]
struct ForcingCacheState {
    entries: HashMap<ForcingKey, ForcingEntry>,
    recent: VecDeque<(ForcingKey, Arc<ForcingTable>)>,
    inserts_since_prune: usize,
}

impl ForcingCache {
    /// The table for `key`, built by `build` exactly once while no caller
    /// can race a second build of the same key. `build` runs outside the
    /// cache lock. A build that returns `Err` caches nothing and wakes the
    /// waiters to retry; a build that panics removes its slot and wakes
    /// the waiters before the panic resumes, so no waiter hangs.
    fn get_or_build(
        &self,
        key: &ForcingKey,
        build: impl FnOnce() -> Result<ForcingTable, HaresError>,
    ) -> Result<Arc<ForcingTable>, HaresError> {
        loop {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(key).cloned() {
                Some(ForcingEntry::Ready(weak)) => match weak.upgrade() {
                    Some(table) => {
                        state.promote(key.clone(), Arc::clone(&table));
                        return Ok(table);
                    }
                    // The table died while its key stayed cached: claim the
                    // build for this key.
                    None => {
                        state.entries.remove(key);
                    }
                },
                Some(ForcingEntry::InFlight(in_flight)) => {
                    drop(state);
                    in_flight.wait();
                    continue;
                }
                None => {}
            }
            let in_flight = Arc::new(InFlight::new());
            state
                .entries
                .insert(key.clone(), ForcingEntry::InFlight(Arc::clone(&in_flight)));
            drop(state);
            return self.lead(key, in_flight, build);
        }
    }

    /// Performs the leader's build and publishes its outcome: the table is
    /// stored weakly for the waiters and strongly in `recent`, a failure
    /// removes the slot so a retry rebuilds, and a panic removes the slot
    /// before the panic resumes.
    fn lead(
        &self,
        key: &ForcingKey,
        in_flight: Arc<InFlight>,
        build: impl FnOnce() -> Result<ForcingTable, HaresError>,
    ) -> Result<Arc<ForcingTable>, HaresError> {
        let outcome = panic::catch_unwind(AssertUnwindSafe(build));
        match outcome {
            Ok(Ok(table)) => {
                crate::forcing::FORCING_COMPUTATIONS.fetch_add(1, Ordering::Relaxed);
                let table = Arc::new(table);
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .entries
                    .insert(key.clone(), ForcingEntry::Ready(Arc::downgrade(&table)));
                state.promote(key.clone(), Arc::clone(&table));
                state.inserts_since_prune += 1;
                if state.inserts_since_prune >= FORCING_WEAK_PRUNE_INTERVAL {
                    state.inserts_since_prune = 0;
                    state.prune_dead_ready();
                }
                drop(state);
                in_flight.finish();
                Ok(table)
            }
            Ok(Err(err)) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.entries.remove(key);
                drop(state);
                in_flight.finish();
                Err(err)
            }
            Err(payload) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.entries.remove(key);
                drop(state);
                in_flight.finish();
                panic::resume_unwind(payload);
            }
        }
    }
}

impl ForcingCacheState {
    /// Moves `key` to the most-recently-used position and drops the oldest
    /// strong reference when the retained set is full. `recent` holds at
    /// most one entry per key.
    fn promote(&mut self, key: ForcingKey, table: Arc<ForcingTable>) {
        self.recent.retain(|(existing, _)| existing != &key);
        self.recent.push_back((key, table));
        while self.recent.len() > FORCING_STRONG_CAPACITY {
            self.recent.pop_front();
        }
    }

    /// Removes ready entries whose table no owner kept. In-flight builds
    /// are never removed: a waiter still needs the slot's signal.
    fn prune_dead_ready(&mut self) {
        self.entries.retain(|_, entry| match entry {
            ForcingEntry::InFlight(_) => true,
            ForcingEntry::Ready(weak) => weak.strong_count() > 0,
        });
    }
}

/// Parse in-memory weather content as the given format.
fn parse_weather_str(
    content: &str,
    format: WeatherFormat,
) -> Result<WeatherTimeSeries, crate::weather::WeatherError> {
    match format {
        WeatherFormat::Epw => crate::epw::parse_epw_str(content),
        WeatherFormat::Psm3 => crate::psm3::parse_psm3_str(content),
        WeatherFormat::Tmy3 => crate::tmy3::parse_tmy3_str(content),
        WeatherFormat::ResStockCsv => {
            // Routine: every ResStock CSV parse takes this placeholder path and
            // the site-location resolution immediately supplies the real site,
            // so this is debug-level context, not a warning.
            tracing::debug!(
                "ResStock CSV parsed with default sea-level elevation and equator location; \
                 the site-location resolution supplies the site"
            );
            crate::resstock_csv::parse_resstock_csv_str(content, 0.0, 0.0, 0.0, 0.0)
        }
    }
}

/// One HPXML document's `Site` alone, read from a path as today or from
/// in-memory content: the elevation, the latitude, the longitude and the
/// `TimeZone/UTCOffset` the site-location resolution reads, with no
/// `Building` built. The fleet's alignment pre-pass reads a home's site
/// through this.
///
/// # Errors
///
/// [`HaresError`] when the document cannot be read or its site extracted.
pub fn read_site_input(source: &InputSource) -> Result<crate::hpxml::Site, HaresError> {
    crate::parse_counts::bump_site_read();
    let xml = source.read_text()?;
    crate::hpxml::building::read_site_str(&xml)
        .map_err(|err| HaresError::Io(format!("HPXML site read failed: {err}")))
}

/// The fleet's alignment pre-pass reads a home's weather metadata through
/// this.
pub fn read_weather_meta_input(input: &WeatherInput) -> Result<WeatherMeta, HaresError> {
    crate::parse_counts::bump_weather_meta_read();
    match input {
        WeatherInput::Path(path) => crate::read_weather_meta(path)
            .map_err(|err| HaresError::Io(format!("weather header read failed: {err}"))),
        WeatherInput::Text { content, format } => weather_meta_from_lines(content, *format),
        WeatherInput::Bytes { content, format } => {
            let text = String::from_utf8(content.to_vec()).map_err(|err| {
                HaresError::Io(format!("the weather input is not valid UTF-8: {err}"))
            })?;
            weather_meta_from_lines(&text, *format)
        }
    }
}

fn weather_meta_from_lines(
    content: &str,
    format: WeatherFormat,
) -> Result<WeatherMeta, HaresError> {
    let mut lines = content.lines();
    let first = lines
        .next()
        .ok_or_else(|| HaresError::Io("empty weather input".to_string()))?;
    match format {
        WeatherFormat::Epw => crate::epw::read_meta_str(first),
        WeatherFormat::Psm3 => {
            let values = lines.next().ok_or_else(|| {
                HaresError::Io("missing PSM3 field values header (line 2)".to_string())
            })?;
            crate::psm3::read_meta_str(first, values)
        }
        WeatherFormat::Tmy3 => crate::tmy3::read_meta_str(first),
        WeatherFormat::ResStockCsv => Ok(WeatherMeta {
            location: String::new(),
            latitude: 0.0,
            longitude: 0.0,
            timezone_offset_h: 0.0,
            elevation_m: 0.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: crate::weather::RecordLabel::IntervalEnd,
            stamp_convention: crate::weather::StampConvention::Standard,
            data_period: crate::weather::DataPeriod::complete_year(),
            has_embedded_location: false,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: crate::weather::PressureSource::ElevationDerived,
        }),
    }
    .map_err(|err| HaresError::Io(format!("weather header read failed: {err}")))
}

/// The fleet alignment pre-pass's shared site-metadata cache: one successful
/// physical read per unique site or weather header, however many homes request
/// it concurrently.
///
/// The read runs outside the cache's map lock, so distinct keys read
/// concurrently; a caller that arrives while its key's read is in flight
/// waits for that one read rather than starting a second. A failed read
/// caches nothing and wakes the waiters to retry, and a read that panics
/// removes the in-flight slot and wakes the waiters before the panic
/// resumes, so no waiter hangs.
///
/// The cache holds only the raw [`crate::hpxml::Site`] and [`WeatherMeta`]
/// headers, never a parsed document, and never increments the full-document
/// parse counters. It is scoped to one pre-pass and dropped before the homes run.
#[derive(Debug, Default)]
pub struct SiteMetaCache {
    sites: SingleFlight<SourceIdentity, crate::hpxml::Site>,
    weather: SingleFlight<WeatherCacheKey, WeatherMeta>,
}

impl SiteMetaCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The home's HPXML site, read once per unique source.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the source cannot be read or its site extracted.
    pub fn site(&self, source: &InputSource) -> Result<Arc<crate::hpxml::Site>, HaresError> {
        self.sites
            .get_or_try_init(source.identity(), || read_site_input(source))
    }

    /// The home's weather header, read once per unique input.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the input cannot be read or its header parsed.
    pub fn weather_meta(&self, input: &WeatherInput) -> Result<Arc<WeatherMeta>, HaresError> {
        self.weather
            .get_or_try_init(input.identity(), || read_weather_meta_input(input))
    }
}

/// A single-flight cache: one successful read per key, with concurrent callers
/// of the same key waiting for the one in-flight read and concurrent callers of
/// distinct keys reading independently. The read runs outside the map lock,
/// so a slow key never blocks another.
#[derive(Debug)]
struct SingleFlight<K, V> {
    entries: Mutex<HashMap<K, Entry<V>>>,
}

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

/// A key's cache entry: an in-flight read other callers wait on, or the
/// read's value.
#[derive(Debug)]
enum Entry<V> {
    InFlight(Arc<InFlight>),
    Ready(Arc<V>),
}

/// The in-flight read's completion signal: waiters block on `ready` until
/// the leader sets `done`, then re-check the map.
#[derive(Debug)]
struct InFlight {
    done: Mutex<bool>,
    ready: Condvar,
}

impl InFlight {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self
                .ready
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn finish(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        self.ready.notify_all();
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + std::hash::Hash + Clone,
{
    /// The value for `key`, read by `read` exactly once while no caller can
    /// race a second read of the same key. `read` runs outside the map lock.
    ///
    /// A read that returns `Err` caches nothing: its slot is removed and the
    /// waiters wake to retry. A read that panics removes its slot and wakes
    /// the waiters before the panic resumes, so no waiter hangs.
    fn get_or_try_init<E, F>(&self, key: K, read: F) -> Result<Arc<V>, E>
    where
        F: FnOnce() -> Result<V, E>,
    {
        loop {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match entries.get(&key) {
                Some(Entry::Ready(value)) => return Ok(Arc::clone(value)),
                Some(Entry::InFlight(in_flight)) => {
                    let in_flight = Arc::clone(in_flight);
                    drop(entries);
                    in_flight.wait();
                }
                None => {
                    let in_flight = Arc::new(InFlight::new());
                    entries.insert(key.clone(), Entry::InFlight(Arc::clone(&in_flight)));
                    drop(entries);
                    return self.lead(key, in_flight, read);
                }
            }
        }
    }

    /// Drops every ready value while keeping in-flight slots intact so
    /// concurrent callers arriving before publication still join the
    /// in-flight read. If eviction runs after publication and before a
    /// woken waiter re-checks the map, that waiter re-reads on its next
    /// loop iteration; any subsequent request for an evicted key reads
    /// again.
    fn evict_ready(&self) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, entry| matches!(entry, Entry::InFlight(_)));
    }

    /// Performs the leader's read and publishes its outcome: the value is
    /// stored for the waiters, a failure removes the slot so a retry
    /// re-reads, and a panic removes the slot before the panic resumes.
    fn lead<E, F>(&self, key: K, in_flight: Arc<InFlight>, read: F) -> Result<Arc<V>, E>
    where
        F: FnOnce() -> Result<V, E>,
    {
        let outcome = panic::catch_unwind(AssertUnwindSafe(read));
        match outcome {
            Ok(Ok(value)) => {
                let value = Arc::new(value);
                let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
                entries.insert(key, Entry::Ready(Arc::clone(&value)));
                drop(entries);
                in_flight.finish();
                Ok(value)
            }
            Ok(Err(err)) => {
                let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
                entries.remove(&key);
                drop(entries);
                in_flight.finish();
                Err(err)
            }
            Err(payload) => {
                let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
                entries.remove(&key);
                drop(entries);
                in_flight.finish();
                panic::resume_unwind(payload);
            }
        }
    }
}

/// One schedule: a parsed CSV or a generated schedule, parsed (generated)
/// once and shared by reference.
#[derive(Debug, Clone)]
pub struct ParsedSchedule {
    schedule: Arc<ScheduleTimeSeries>,
    source: Option<InputSource>,
    /// Whether this schedule was GENERATED from the default profiles (a
    /// config with no schedule source): the behavioral diversity layer's
    /// condition. A parsed CSV or a code-built series is never
    /// diversified.
    generated: bool,
    /// The profiles that produced a generated schedule, including any
    /// diversity transform already applied. Regenerating its span or coverage
    /// tail must reuse these rather than silently returning to the defaults.
    generated_profiles: Option<Arc<DefaultProfiles>>,
}

impl ParsedSchedule {
    /// Parse the schedule CSV from a path or from memory. `weather_meta`
    /// supplies the timezone fallback a schedule without a time column
    /// resolves against, the same value the config path passes.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the source cannot be read or parsed.
    pub fn parse(
        source: &InputSource,
        weather_meta: Option<&WeatherMeta>,
    ) -> Result<Self, HaresError> {
        let read = |contents: String, display: &str| {
            crate::schedule::parse_schedule_csv_str(&contents, &[], weather_meta, None).map_err(
                |err| {
                    HaresError::Io(format!(
                        "schedule file '{display}' could not be read: {err}"
                    ))
                },
            )
        };
        let schedule = match source {
            InputSource::Path(path) => {
                let text = std::fs::read_to_string(path).map_err(|err| {
                    HaresError::Io(format!(
                        "schedule file '{}' could not be read: {err}",
                        path.display()
                    ))
                })?;
                read(text, &path.display().to_string())?
            }
            InputSource::Text(_) | InputSource::Bytes(_) => read(source.read_text()?, "<content>")?,
        };
        Ok(Self {
            schedule: Arc::new(schedule),
            source: Some(source.clone()),
            generated: false,
            generated_profiles: None,
        })
    }

    /// The generated schedule: the default profiles' columns over the run's
    /// span, the schedule a config with no schedule source requests.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when a profile column cannot be generated.
    pub fn generate(
        start: DateTime<FixedOffset>,
        duration: ChronoDuration,
        interval: std::time::Duration,
        profiles: &DefaultProfiles,
    ) -> Result<Self, HaresError> {
        Self::generate_with_tail(
            start,
            duration,
            interval,
            profiles,
            ChronoDuration::hours(1),
        )
    }

    /// Generate a schedule with an explicit civil-time coverage tail. The
    /// ordinary `generate` entry point retains the one-hour fixed-date tail;
    /// this form covers a resolved IANA rule with a larger positive offset.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the interval, duration, tail, or a profile is
    /// invalid.
    pub fn generate_with_tail(
        start: DateTime<FixedOffset>,
        duration: ChronoDuration,
        interval: std::time::Duration,
        profiles: &DefaultProfiles,
        tail: ChronoDuration,
    ) -> Result<Self, HaresError> {
        let interval =
            ChronoDuration::seconds(i64::try_from(interval.as_secs()).map_err(|_| {
                HaresError::Io("the time resolution exceeds i64 seconds".to_string())
            })?);
        let schedule = crate::hpxml_schedule::generate_default_schedule_with_tail(
            start, duration, interval, profiles, tail,
        )?;
        Ok(Self {
            schedule: Arc::new(schedule),
            source: None,
            generated: true,
            generated_profiles: Some(Arc::new(profiles.clone())),
        })
    }

    /// A handle over an already-built series: the synthetic dwelling's
    /// constructor family, whose schedule is built in code, not parsed.
    #[must_use]
    pub fn from_series(schedule: ScheduleTimeSeries) -> Self {
        Self {
            schedule: Arc::new(schedule),
            source: None,
            generated: false,
            generated_profiles: None,
        }
    }

    /// Whether this schedule was generated from the default profiles (a
    /// config with no schedule source): the behavioral diversity layer's
    /// condition. A parsed CSV or a code-built series is never diversified.
    #[must_use]
    pub fn was_generated(&self) -> bool {
        self.generated
    }

    /// The parsed (generated) schedule, shared by reference.
    #[must_use]
    pub fn schedule(&self) -> Arc<ScheduleTimeSeries> {
        Arc::clone(&self.schedule)
    }

    /// The schedule's source file, or `None` for a generated schedule (it
    /// is a function of the HPXML and the profiles, not of a document).
    #[must_use]
    pub fn record(&self) -> Option<&InputSource> {
        self.source.as_ref()
    }
}

/// The defaults tree and the default schedule profiles, parsed once and
/// shared by reference.
#[derive(Debug, Clone)]
pub struct ParsedDefaults {
    store: Arc<DefaultsStore>,
    profiles: Arc<DefaultProfiles>,
    source: DefaultsSource,
    /// The schedule profiles file's bytes, as read (or replaced) at load:
    /// the handle's own copy, so [`Self::composed_digest`] never re-reads
    /// the base tree and a handle built from a deleted tree still records
    /// its inputs.
    profiles_bytes: Arc<[u8]>,
}

impl ParsedDefaults {
    /// The defaults files the load read, in load order: the relative
    /// paths of the store's input log (the input digest's material), the
    /// read list the input schema's `defaults_files` publishes.
    #[must_use]
    pub fn read_files(&self) -> Vec<String> {
        self.store
            .input_log()
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Load the defaults tree and the schedule profiles from a directory
    /// plus per-file replacements, parsed once.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the tree cannot be read or a replacement names
    /// an unknown file.
    pub fn parse(source: &DefaultsSource) -> Result<Self, HaresError> {
        Self::parse_ordered(source, None, false)
    }

    /// [`Self::parse`] with the profiles already parsed: the generated
    /// schedule's caller reads them once (before the store, so a profile
    /// the generator is missing is the error the config path reports).
    pub fn parse_with_profiles(
        source: &DefaultsSource,
        profiles: Option<DefaultProfiles>,
    ) -> Result<Self, HaresError> {
        let (profiles, profiles_bytes) = load_profiles_and_bytes(source, profiles)?;
        let store = Self::load_store(source)?;
        Ok(Self {
            store: Arc::new(store),
            profiles: Arc::new(profiles),
            source: source.clone(),
            profiles_bytes: Arc::from(profiles_bytes),
        })
    }

    /// The load order the config path reports: the profiles and the
    /// generation before the store when the schedule is generated (the
    /// generated schedule's errors precede the store's), the store before
    /// the profiles otherwise (a schedule source's construction never
    /// reads the profiles until the injection).
    fn parse_ordered(
        source: &DefaultsSource,
        profiles: Option<DefaultProfiles>,
        profiles_first: bool,
    ) -> Result<Self, HaresError> {
        let store;
        let loaded;
        if profiles_first {
            loaded = Some(load_profiles_and_bytes(source, profiles)?);
            store = Self::load_store(source)?;
        } else {
            store = Self::load_store(source)?;
            loaded = Some(load_profiles_and_bytes(source, profiles)?);
        }
        let (profiles, profiles_bytes) = loaded.expect("the profiles load in either order");
        Ok(Self {
            store: Arc::new(store),
            profiles: Arc::new(profiles),
            source: source.clone(),
            profiles_bytes: Arc::from(profiles_bytes),
        })
    }

    fn load_store(source: &DefaultsSource) -> Result<DefaultsStore, HaresError> {
        DefaultsStore::load_with_overrides(&source.base, &source.files).map_err(|err| {
            HaresError::Io(format!(
                "defaults load failed for '{}': {err}",
                source.base.display()
            ))
        })
    }

    /// The empty store and no profiles: the synthetic dwelling's inputs
    /// are fully explicit, so no defaults are consulted. The source
    /// records the empty base no file is read from.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            store: Arc::new(DefaultsStore::empty()),
            profiles: Arc::new(DefaultProfiles::default()),
            source: DefaultsSource::directory(PathBuf::new()),
            profiles_bytes: Arc::from(Vec::new()),
        }
    }

    /// A handle over an already-loaded store and profiles.
    #[must_use]
    pub fn from_parts(store: DefaultsStore, profiles: DefaultProfiles) -> Self {
        Self {
            store: Arc::new(store),
            profiles: Arc::new(profiles),
            source: DefaultsSource::directory(PathBuf::new()),
            profiles_bytes: Arc::from(Vec::new()),
        }
    }

    /// The loaded store, shared by reference.
    #[must_use]
    pub fn store(&self) -> Arc<DefaultsStore> {
        Arc::clone(&self.store)
    }

    /// The default schedule profiles, shared by reference.
    #[must_use]
    pub fn profiles(&self) -> Arc<DefaultProfiles> {
        Arc::clone(&self.profiles)
    }

    /// A handle over the same tree with one file replaced: the replaced
    /// file's group is re-parsed over the source handle's shared tables,
    /// every other table is the source's own `Arc`. The unknown relative
    /// path is an error naming the known files.
    ///
    /// # Errors
    ///
    /// [`HaresError`] naming the unknown path and the known files, or the
    /// replacement's own parse failure.
    pub fn with_file(&self, relative_path: &str, source: InputSource) -> Result<Self, HaresError> {
        let known = self.known_files()?;
        if !known.iter().any(|file| file == relative_path) {
            let mut sorted = known;
            sorted.sort();
            return Err(HaresError::Io(format!(
                "'{relative_path}' is not a file the defaults tree carries; the known \
                 files are: {}",
                sorted.join(", ")
            )));
        }
        self.replace_file(relative_path, source)
    }

    /// The tree with one file replaced, the caller having established that
    /// the file is one the handle carries. The replacement re-parses that
    /// file's own group over the shared tables: a single-table file (the ZIP
    /// table) needs nothing from the base tree, so a handle whose tree has
    /// been moved or deleted still takes it, while a directory-grouped file
    /// re-reads its siblings from the base.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the replacement's content fails to parse.
    fn replace_file(&self, relative_path: &str, source: InputSource) -> Result<Self, HaresError> {
        let mut files = self.source.files.clone();
        files.insert(relative_path.to_string(), source.clone());
        let base = self.source.base.clone();
        let content = source.read_text().map_err(|err| {
            HaresError::Io(format!(
                "'{}' could not be read: {err}",
                base.join(relative_path).display()
            ))
        })?;
        let store = self
            .store
            .with_replaced_group(&base, relative_path, &content)
            .map_err(|err| {
                HaresError::Io(format!(
                    "defaults load failed for '{}': {err}",
                    base.display()
                ))
            })?;
        // The default schedule profiles are the schedule side's table (the
        // store carries none): the profiles re-parse only when the
        // replacement names the profiles file, every other replacement
        // shares this handle's.
        let (profiles, profiles_bytes) = if relative_path == DEFAULT_SCHEDULES_CSV {
            let parsed = Arc::new(crate::parse_default_profiles_str(
                &content,
                &base.join(DEFAULT_SCHEDULES_CSV),
            )?);
            (parsed, Arc::from(content.into_bytes()))
        } else {
            (Arc::clone(&self.profiles), Arc::clone(&self.profiles_bytes))
        };
        Ok(Self {
            store: Arc::new(store),
            profiles,
            source: DefaultsSource {
                base: self.source.base.clone(),
                files,
            },
            profiles_bytes,
        })
    }

    /// Every ZIP equipment class this tree resolves: the canonical
    /// [`hares_physics::zip::ZIP_CLASS_NAMES`] plus every row the loaded
    /// store carries, including a custom row an earlier
    /// `zip_parameters.toml` replacement added. The keys are normalized the
    /// way [`Self::with_zip_overrides`] looks a class up.
    ///
    /// A caller that wants one row applied to every class (for example
    /// constant-power coefficients across the board) starts here and passes
    /// the resulting map to [`Self::with_zip_overrides`]; enumerating only
    /// the canonical names would leave a custom row voltage-dependent.
    #[must_use]
    pub fn effective_zip_classes(&self) -> BTreeSet<String> {
        self.effective_zip_rows().into_keys().collect()
    }

    /// The tree's effective ZIP table before any override: every canonical
    /// class plus every row the loaded store carries, the domain
    /// [`Self::with_zip_overrides`] merges onto.
    fn effective_zip_rows(&self) -> BTreeMap<String, ZipLoad> {
        let mut rows: BTreeMap<String, ZipLoad> = hares_physics::zip::ZIP_CLASS_NAMES
            .iter()
            .map(|&name| {
                let row = hares_physics::zip::zip_defaults_for_class(name)
                    .expect("ZIP_CLASS_NAMES contains only classes with canonical rows");
                (normalize_equipment_key(name), row)
            })
            .collect();
        rows.extend(
            self.store
                .zip_rows()
                .iter()
                .map(|(key, row)| (key.clone(), *row)),
        );
        rows
    }

    /// The tree with class-level ZIP rows overridden: each named class's
    /// effective row (the packaged row, or an earlier `zip_parameters.toml`
    /// replacement's) has the override's present fields merged onto it, the
    /// merged table is validated, serialized deterministically to TOML, and
    /// applied as the tree's `zip_parameters.toml` replacement, so the
    /// override travels the same provenance and replay path as any other
    /// defaults replacement.
    ///
    /// # Errors
    ///
    /// [`HaresError`] naming the unknown class and the valid class keys
    /// when a name resolves to no row, when a merged row fails
    /// [`hares_physics::zip::validate_zip_load`], or when the generated
    /// replacement cannot be loaded.
    pub fn with_zip_overrides(
        &self,
        overrides: &BTreeMap<String, ZipOverride>,
    ) -> Result<Self, HaresError> {
        if overrides.is_empty() {
            return Ok(self.clone());
        }
        let mut merged = self.effective_zip_rows();
        for (class_name, override_zip) in overrides {
            let key = normalize_equipment_key(class_name);
            let Some(base) = merged.get(&key).copied() else {
                let mut valid: Vec<&str> = merged.keys().map(String::as_str).collect();
                valid.sort_unstable();
                return Err(HaresError::Io(format!(
                    "'{class_name}' is not a ZIP equipment class the defaults tree \
                     carries; the known classes are: {}",
                    valid.join(", ")
                )));
            };
            let row = (*override_zip).apply_to(base);
            merged.insert(key, row);
        }
        // Validate the whole effective table, not only the rows named now:
        // an earlier replacement is part of the generated replacement too.
        for (key, row) in &merged {
            validate_zip_load(row).map_err(|err| {
                HaresError::Io(format!(
                    "ZIP class '{key}' in the merged defaults is invalid: {err}"
                ))
            })?;
        }
        let toml_text = toml::to_string(&merged).map_err(|err| {
            HaresError::Io(format!(
                "the ZIP override table could not be serialized: {err}"
            ))
        })?;
        // The generated replacement is the ZIP table itself: the handle
        // knows it carries that file, so the replacement does not enumerate
        // the base tree and a handle whose tree is gone still takes the
        // override.
        self.replace_file("zip_parameters.toml", InputSource::Text(toml_text.into()))
    }

    /// [`Self::with_zip_overrides`] for one class: the thin wrapper over the
    /// multi-class path so both share one validation and provenance route.
    ///
    /// # Errors
    ///
    /// As [`Self::with_zip_overrides`].
    pub fn with_zip_for_class(
        &self,
        class_name: &str,
        override_zip: ZipOverride,
    ) -> Result<Self, HaresError> {
        let overrides = BTreeMap::from([(class_name.to_string(), override_zip)]);
        self.with_zip_overrides(&overrides)
    }

    /// Every file the tree carries, relative to the base: the store's read
    /// set plus the schedule profiles file plus the replacements.
    fn known_files(&self) -> Result<Vec<String>, HaresError> {
        let mut files = Vec::new();
        collect_tree_files(&self.source.base, "", &mut files).map_err(|err| {
            HaresError::Io(format!(
                "the defaults tree '{}' could not be read: {err}",
                self.source.base.display()
            ))
        })?;
        for path in self.source.files.keys() {
            files.push(path.clone());
        }
        Ok(files)
    }

    /// Where the tree came from: the identity the shared-parse cache keys
    /// on, and the provenance record's seed.
    #[must_use]
    pub fn record(&self) -> &DefaultsSource {
        &self.source
    }

    /// The digest over every defaults file this handle's load read, in
    /// load order: the store's input log (the replaced files' entries
    /// carry the replacements' bytes) composed with the schedule profiles
    /// file's bytes, which the handle holds from its load. The one
    /// composition the provenance's defaults digest and a replay export's
    /// verification share. The `Result` is retained for the existing call
    /// sites; the held bytes make the computation infallible.
    pub fn composed_digest(&self) -> Result<[u8; 32], HaresError> {
        let mut log = self.store.input_log().to_vec();
        // The schedule profiles file: the bytes the profiles load read (the
        // base tree's file, or the replacement's content), held on the
        // handle so the digest never re-reads the tree.
        log.push((
            crate::schedule_resolve::DEFAULT_SCHEDULES_CSV.to_string(),
            self.profiles_bytes.to_vec(),
        ));
        Ok(crate::input::defaults_files_digest(&log))
    }
}

/// The schedule profiles and the bytes they were parsed from: the base
/// tree's file, or the replacement's content. The bytes are kept so a
/// handle's [`ParsedDefaults::composed_digest`] needs no file read.
fn load_profiles_and_bytes(
    source: &DefaultsSource,
    pre_parsed: Option<DefaultProfiles>,
) -> Result<(DefaultProfiles, Vec<u8>), HaresError> {
    match pre_parsed {
        Some(profiles) => {
            let bytes = read_profiles_bytes(source)?;
            Ok((profiles, bytes))
        }
        None => match source.files.get(DEFAULT_SCHEDULES_CSV) {
            Some(overrides) => {
                let content = overrides.read_text()?;
                let profiles = crate::parse_default_profiles_str(
                    &content,
                    &source.base.join(DEFAULT_SCHEDULES_CSV),
                )?;
                Ok((profiles, content.into_bytes()))
            }
            None => {
                let profiles = crate::load_default_profiles(&source.base)?;
                let bytes = read_profiles_bytes(source)?;
                Ok((profiles, bytes))
            }
        },
    }
}

/// The schedule profiles file's bytes: the replacement's content when the
/// source replaced it, the base tree's file otherwise.
fn read_profiles_bytes(source: &DefaultsSource) -> Result<Vec<u8>, HaresError> {
    match source.files.get(DEFAULT_SCHEDULES_CSV) {
        Some(overrides) => overrides.read(),
        None => {
            let profiles = source.base.join(DEFAULT_SCHEDULES_CSV);
            std::fs::read(&profiles).map_err(|err| {
                HaresError::Io(format!(
                    "the defaults schedule profiles '{}' could not be read for \
                     their input record: {err}",
                    profiles.display()
                ))
            })
        }
    }
}

/// Every file under `dir`, relative, recursive.
fn collect_tree_files(dir: &Path, relative: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        if path.is_dir() {
            collect_tree_files(&path, &rel, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// The weather cache's key: the input's identity and the format a content
/// input parses as.
type WeatherCacheKey = (SourceIdentity, Option<WeatherFormat>);
/// A schedule parse also depends on the weather's declared UTC offset when
/// its timestamps are naive or generated from annual row indices.
type ScheduleCacheKey = (SourceIdentity, u64);

/// The many-home construction's parse cache: one parse per unique input.
/// The weather and the defaults live for the cache's lifetime (a fleet's
/// homes share them); the HPXML and the schedule documents are the homes'
/// own, dropped by the caller's chunk scope through
/// [`ParsedInputsCache::evict_documents`], so a streaming construction
/// holds one chunk's documents at most. Every map is a single-flight
/// cache, so distinct keys parse concurrently while a second caller of a
/// key already being parsed waits for that one parse rather than starting
/// a duplicate.
#[derive(Debug, Default)]
pub struct ParsedInputsCache {
    weather: SingleFlight<WeatherCacheKey, ParsedWeather>,
    defaults: SingleFlight<DefaultsIdentity, ParsedDefaults>,
    hpxml: SingleFlight<SourceIdentity, ParsedHpxml>,
    schedules: SingleFlight<ScheduleCacheKey, ParsedSchedule>,
}

impl ParsedInputsCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop the ready HPXML and schedule documents (the per-home inputs);
    /// the weather and the defaults stay shared. The streaming
    /// construction calls this once per chunk, so the documents held are
    /// one chunk's. In-flight slots stay intact so concurrent callers
    /// arriving before publication still join them; a waiter waking after
    /// publication and a concurrent eviction re-reads on its next loop
    /// iteration.
    pub fn evict_documents(&self) {
        self.hpxml.evict_ready();
        self.schedules.evict_ready();
    }

    /// The weather handle for `weather`, parsed once per unique input.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the weather file fails to parse.
    pub fn parsed_weather(&self, weather: &WeatherInput) -> Result<Arc<ParsedWeather>, HaresError> {
        self.weather
            .get_or_try_init(weather.identity(), || ParsedWeather::parse(weather))
    }

    /// The defaults handle for `defaults`, loaded once per unique tree.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the defaults tree fails to load.
    pub fn parsed_defaults(
        &self,
        defaults: &DefaultsSource,
    ) -> Result<Arc<ParsedDefaults>, HaresError> {
        self.defaults
            .get_or_try_init(defaults.identity(), || ParsedDefaults::parse(defaults))
    }

    /// The HPXML handle for `hpxml`, parsed once per unique document.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the document fails to parse.
    pub fn parsed_hpxml(&self, hpxml: &InputSource) -> Result<Arc<ParsedHpxml>, HaresError> {
        self.hpxml
            .get_or_try_init(hpxml.identity(), || ParsedHpxml::parse(hpxml))
    }

    /// The schedule handle for the `schedule` source, parsed once per
    /// unique source and weather offset (a schedule's offset-less
    /// timestamps resolve against the weather's).
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the schedule fails to parse.
    pub fn parsed_schedule(
        &self,
        schedule: &InputSource,
        weather: &ParsedWeather,
    ) -> Result<Arc<ParsedSchedule>, HaresError> {
        let key = (
            schedule.identity(),
            weather.meta().timezone_offset_h.to_bits(),
        );
        self.schedules.get_or_try_init(key, || {
            ParsedSchedule::parse(schedule, Some(weather.meta()))
        })
    }

    /// The inputs one config's blueprint is built from: every unique
    /// input parsed once across the cache's lifetime, the rest shared by
    /// reference.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when an input fails to parse.
    pub fn parsed_inputs(
        &self,
        hpxml: &InputSource,
        schedule: Option<&InputSource>,
        weather: &WeatherInput,
        defaults: &DefaultsSource,
        generation: Option<ScheduleGeneration>,
    ) -> Result<ParsedInputs, HaresError> {
        let weather_handle = self.parsed_weather(weather)?;
        let defaults_handle = self.parsed_defaults(defaults)?;
        let hpxml_handle = self.parsed_hpxml(hpxml)?;
        let schedule_handle = match schedule {
            Some(source) => Some(self.parsed_schedule(source, &weather_handle)?),
            None => None,
        };
        ParsedInputs::from_handles(
            hpxml_handle,
            schedule_handle,
            weather_handle,
            defaults_handle,
            generation,
        )
    }
}

/// The four parsed-input handles one blueprint is built from: parsed once,
/// shared by every dwelling the blueprint builds. The parse resolves the
/// building's effective IECC climate zone (the HPXML's declared zone, else
/// the weather station's, the OS-HPXML default) once, with its warning; a
/// handle built from already-parsed parts carries the building's own zone
/// and no warning.
#[derive(Debug, Clone)]
pub struct ParsedInputs {
    pub hpxml: Arc<ParsedHpxml>,
    pub weather: Arc<ParsedWeather>,
    pub schedule: Arc<ParsedSchedule>,
    pub defaults: Arc<ParsedDefaults>,
    /// The building's effective IECC climate zone for the equipment
    /// resolution, resolved once at parse.
    pub effective_climate_zone: Option<String>,
    /// The zone resolution's warning (the derivation's record), `None`
    /// when the HPXML declared its own zone or the handles were built from
    /// already-parsed parts.
    pub climate_zone_warning: Option<hares_types::Warning>,
    /// Optional canonical multi-zone manifest overlay applied to the
    /// building. `None` keeps the legacy single-zone path untouched.
    pub zone_manifest: Option<Arc<crate::zone_manifest::ZoneManifest>>,
    /// The input records of the files the parse read, computed once per
    /// parse and shared with every consumer: the HPXML, the schedule when
    /// it is a file, the weather with its resolved format, and the
    /// defaults digest. `None` when the inputs were assembled from
    /// already-parsed parts whose files the parse did not read.
    records: Option<crate::input::InputRecords>,
}

/// The generated schedule's span: the run the schedule covers, the values
/// a config with no schedule source generates against.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleGeneration {
    pub start: DateTime<FixedOffset>,
    pub duration: ChronoDuration,
    pub interval: std::time::Duration,
}

impl ParsedInputs {
    /// Assemble the inputs from parsed handles: every handle used as is,
    /// so a handle parsed once shares its parse with every consumer. The
    /// schedule's absent handle generates from the defaults handle's
    /// profiles over `generation`'s span (the config path's rule), and the
    /// effective climate zone resolves once from the HPXML building and
    /// the weather header.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the schedule must be generated and no
    /// generation span is given.
    pub fn from_handles(
        hpxml: Arc<ParsedHpxml>,
        schedule: Option<Arc<ParsedSchedule>>,
        weather: Arc<ParsedWeather>,
        defaults: Arc<ParsedDefaults>,
        generation: Option<ScheduleGeneration>,
    ) -> Result<Self, HaresError> {
        let schedule = match schedule {
            Some(schedule) => schedule,
            None => {
                let generation = generation.ok_or_else(|| {
                    HaresError::Io(
                        "no schedule source and no generation span: a generated schedule \
                         needs the run's span"
                            .to_string(),
                    )
                })?;
                Arc::new(ParsedSchedule::generate(
                    generation.start,
                    generation.duration,
                    generation.interval,
                    &defaults.profiles(),
                )?)
            }
        };
        let (effective_climate_zone, climate_zone_warning) =
            crate::hpxml::climate_zone::climate_zone_resolution(
                &hpxml.building(),
                weather.meta().station_wmo.as_deref(),
            );
        Ok(Self {
            hpxml,
            weather,
            schedule,
            defaults,
            effective_climate_zone,
            climate_zone_warning,
            zone_manifest: None,
            records: None,
        })
    }

    /// Overlay a validated canonical multi-zone manifest on the parsed
    /// building and record it on these inputs. One application path serves
    /// the config, fleet, and Python constructors so every surface builds the
    /// same building from the same manifest.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] when the manifest is invalid for this
    /// building.
    pub fn with_zone_manifest(
        mut self,
        manifest: &crate::ZoneManifest,
    ) -> Result<Self, HaresError> {
        let mut building = (*self.hpxml.building()).clone();
        crate::apply_zone_manifest(&mut building, manifest)?;
        self.hpxml = Arc::new(self.hpxml.with_building(building));
        self.zone_manifest = Some(Arc::new(manifest.clone()));
        Ok(self)
    }

    /// Parse every input: the HPXML, the weather, the schedule (the CSV
    /// source, or the generated schedule over `generation`'s span when the
    /// source is absent) and the defaults tree.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when any input cannot be read or parsed.
    pub fn parse(
        hpxml: &InputSource,
        schedule: Option<&InputSource>,
        weather: &WeatherInput,
        defaults: &DefaultsSource,
        generation: Option<ScheduleGeneration>,
    ) -> Result<Self, HaresError> {
        // The parse order the config path reports: the HPXML, the weather,
        // the schedule (its generation's profiles before the store), the
        // defaults store, so the first broken input is the error.
        let hpxml = Arc::new(ParsedHpxml::parse(hpxml)?);
        let weather = Arc::new(ParsedWeather::parse(weather)?);
        let mut generated_schedule: Option<Arc<ParsedSchedule>> = None;
        let mut parsed_profiles: Option<DefaultProfiles> = None;
        let schedule = match schedule {
            Some(source) => Some(Arc::new(ParsedSchedule::parse(
                source,
                Some(weather.meta()),
            )?)),
            None => {
                // A generated schedule needs the default profiles: a
                // defaults source with no base directory has none, the
                // config's error naming the setting (the generated
                // schedule's file never comes from a working-directory
                // guess). The profiles load first and the generation
                // fails on the profile it is missing before the store
                // loads, the config path's order; the profiles and their
                // provenance bytes ride into the defaults handle.
                let generation = generation.ok_or_else(|| {
                    HaresError::Io(
                        "no schedule source and no generation span: a generated schedule \
                         needs the run's span"
                            .to_string(),
                    )
                })?;
                let defaults_base = &defaults.base;
                let profiles = match defaults.files.get(DEFAULT_SCHEDULES_CSV) {
                    Some(overrides) => {
                        let content = overrides.read_text()?;
                        crate::parse_default_profiles_str(
                            &content,
                            &defaults_base.join(DEFAULT_SCHEDULES_CSV),
                        )?
                    }
                    None => crate::load_default_profiles(defaults_base)?,
                };
                let schedule = ParsedSchedule::generate(
                    generation.start,
                    generation.duration,
                    generation.interval,
                    &profiles,
                )?;
                generated_schedule = Some(Arc::new(schedule));
                parsed_profiles = Some(profiles);
                None
            }
        };
        // The generated schedule's profiles were parsed before the
        // generation (the config path's order) and ride in; a schedule
        // source's store loads first, the profiles with it.
        let defaults_handle = match parsed_profiles {
            Some(profiles) => ParsedDefaults::parse_with_profiles(defaults, Some(profiles))?,
            None => ParsedDefaults::parse(defaults)?,
        };
        let defaults = Arc::new(defaults_handle);
        let mut inputs = Self::from_handles(
            hpxml,
            schedule.or(generated_schedule),
            weather,
            defaults,
            generation,
        )?;
        // The records ride the parse, computed once and shared: the
        // handles' sources digested, the defaults load's own log composed
        // with the schedule profiles file.
        inputs.records = Some(Self::build_records(&inputs)?);
        Ok(inputs)
    }

    /// The input records of the files the parse read: the HPXML, the
    /// schedule when it is a file, the weather with its resolved format,
    /// and the defaults digest. A `ZoneManifest` overlay is not recorded;
    /// replay rejects it through `ReplayBlocker::ZoneManifest`. The
    /// defaults digest runs over every
    /// defaults file the load read, in load order, then the schedule
    /// profiles file. Every run with a defaults directory reads that
    /// file: a generated schedule builds on it, and a file schedule's
    /// injection resolves the profiles the CSV lacks against it, so its
    /// edit moves numbers under either schedule source and the digest
    /// composes it for both.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when a path source's file cannot be read for its
    /// digest.
    fn build_records(inputs: &ParsedInputs) -> Result<crate::input::InputRecords, HaresError> {
        let hpxml = input_record(inputs.hpxml.record())?;
        // The weather handle carries the parse's own read and resolved
        // format, so no second filesystem read and no header re-sniff.
        let (weather, weather_format) = inputs.weather.provenance().cloned().ok_or_else(|| {
            HaresError::Io(
                "the weather handle carries no input record: it was built from an \
                 already-parsed series, not a parsed weather input"
                    .to_string(),
            )
        })?;
        let schedule = match inputs.schedule.record() {
            Some(source) => Some(input_record(source)?),
            None => None,
        };
        let defaults_files_sha256 = inputs.defaults.composed_digest()?;
        let defaults_replacements = inputs
            .defaults
            .record()
            .files
            .iter()
            .map(|(relative, replacement)| Ok((relative.clone(), input_record(replacement)?)))
            .collect::<Result<Vec<_>, HaresError>>()?;
        Ok(crate::input::InputRecords {
            hpxml,
            schedule,
            weather,
            weather_format,
            defaults_files_sha256,
            defaults_replacements,
        })
    }

    /// The input records of the files the parse read, `None` when the
    /// inputs were assembled from already-parsed parts.
    #[must_use]
    pub fn records(&self) -> Option<&crate::input::InputRecords> {
        self.records.as_ref()
    }

    /// [`Self::parse`]'s records for an assembly from sources: the
    /// handles' sources digested (the HPXML, the schedule when it is a
    /// file, the weather with its resolved format) and the defaults
    /// load's log composed with the schedule profiles file. A caller that
    /// assembled the handles from its own sources calls this once, the
    /// parse's one records computation; an assembly from pre-parsed parts
    /// records nothing.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when a path source's file cannot be read for its
    /// digest.
    pub fn compute_records(&mut self) -> Result<(), HaresError> {
        self.records = Some(Self::build_records(self)?);
        Ok(())
    }

    /// The synthetic assembly: every part already parsed, the effective
    /// zone the caller resolved, no warning, and no records (the parse
    /// read no file).
    #[must_use]
    pub fn from_parts_with_zone(
        hpxml: Arc<ParsedHpxml>,
        schedule: Arc<ParsedSchedule>,
        weather: Arc<ParsedWeather>,
        defaults: Arc<ParsedDefaults>,
        effective_climate_zone: Option<String>,
    ) -> Self {
        Self {
            hpxml,
            weather,
            schedule,
            defaults,
            effective_climate_zone,
            climate_zone_warning: None,
            zone_manifest: None,
            records: None,
        }
    }

    /// The generated schedule diversified under the dwelling's
    /// per-dwelling key: the behavioral diversity layer's application
    /// point. When this input set's schedule was GENERATED from the
    /// default profiles (no schedule CSV) and `enabled`, the profiles are
    /// redrawn under `dwelling_key`
    /// (`hares_types::diversity::ScheduleDiversityDraws::draw` over the
    /// caller's scenario-mixed key) and the schedule regenerates over the
    /// same span from the diversified profiles; the schedule's own source
    /// stays `None` (generated). A CSV schedule's or a code-built series'
    /// inputs return unchanged: the diversity layer never touches
    /// measured, upstream or hand-built schedules.
    ///
    /// The regenerated schedule is a pure function of (the profiles, the
    /// span, the key): the same key rebuilds the same schedule bitwise,
    /// two building ids under one master seed draw different behavior,
    /// and a declared scenario moves the draws through the key's own
    /// bytes.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the diversified generation fails (a profile
    /// the defaults lack, named the same way an undiversified run names
    /// it).
    pub fn diversify_generated_schedule(
        self,
        generation: ScheduleGeneration,
        dwelling_key: [u8; 32],
        enabled: bool,
    ) -> Result<Self, HaresError> {
        if !enabled || !self.schedule.was_generated() {
            return Ok(self);
        }
        let draws = hares_types::diversity::ScheduleDiversityDraws::draw(dwelling_key);
        let diversified =
            crate::schedule_diversity::diversify_profiles(&self.defaults.profiles(), &draws);
        self.with_generated_schedule(generation, &diversified, None)
    }

    /// The generated schedule regenerated over `generation`'s span from
    /// the defaults' profiles, with zero disk I/O: the per-period
    /// assembly that reuses one parse across periods whose spans differ.
    /// A schedule parsed from a source (a CSV, or a code-built series) is
    /// returned unchanged: only a generated schedule depends on the span.
    /// `records`, the effective climate zone and the warnings ride the
    /// struct update unchanged.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the regeneration fails (a profile the defaults
    /// lack, named the same way the parse names it).
    pub fn regenerate_generated_schedule(
        &self,
        generation: ScheduleGeneration,
    ) -> Result<Self, HaresError> {
        if !self.schedule.was_generated() {
            return Ok(self.clone());
        }
        let profiles = self
            .schedule
            .generated_profiles
            .clone()
            .unwrap_or_else(|| self.defaults.profiles());
        self.with_generated_schedule(generation, &profiles, None)
    }

    /// Regenerate a generated schedule with an explicit civil-time coverage
    /// tail, retaining the profiles (including diversity transforms) that
    /// produced the current schedule. Parsed schedules pass through unchanged.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the generation or tail is invalid.
    pub fn regenerate_generated_schedule_with_tail(
        &self,
        generation: ScheduleGeneration,
        tail: ChronoDuration,
    ) -> Result<Self, HaresError> {
        if !self.schedule.was_generated() {
            return Ok(self.clone());
        }
        let profiles = self
            .schedule
            .generated_profiles
            .clone()
            .unwrap_or_else(|| self.defaults.profiles());
        self.with_generated_schedule(generation, &profiles, Some(tail))
    }

    /// The inputs with the generated schedule rebuilt over `generation`'s
    /// span from `profiles`: the one place the schedule's span is
    /// re-derived, shared by the span regeneration and the diversity
    /// layer. Every other field is carried unchanged.
    fn with_generated_schedule(
        &self,
        generation: ScheduleGeneration,
        profiles: &DefaultProfiles,
        tail: Option<ChronoDuration>,
    ) -> Result<Self, HaresError> {
        let schedule = match tail {
            Some(tail) => ParsedSchedule::generate_with_tail(
                generation.start,
                generation.duration,
                generation.interval,
                profiles,
                tail,
            )?,
            None => ParsedSchedule::generate(
                generation.start,
                generation.duration,
                generation.interval,
                profiles,
            )?,
        };
        Ok(Self {
            schedule: Arc::new(schedule),
            ..self.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// The routine ResStock placeholder path is a debug line, not a warning:
    /// every ResStock parse takes it and the site-location resolution
    /// immediately supplies the real site, so warning on it would train
    /// operators to ignore warnings.
    #[test]
    fn resstock_parse_logs_the_placeholder_path_at_debug() {
        let csv = "\
            date_time,Dry Bulb Temperature [\u{b0}C],Relative Humidity [%],\
            Wind Speed [m/s],Wind Direction [Deg],\
            Global Horizontal Radiation [W/m2],\
            Direct Normal Radiation [W/m2],\
            Diffuse Horizontal Radiation [W/m2]\n\
            2005-01-01 01:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0\n\
            2005-01-01 02:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0";
        let input = WeatherInput::Text {
            content: csv.into(),
            format: WeatherFormat::ResStockCsv,
        };

        let warnings = crate::hpxml::test_support::captured_warnings(|| {
            ParsedWeather::parse(&input).expect("the ResStock CSV parses");
        });
        assert!(
            !warnings.contains("ResStock CSV parsed with default"),
            "the routine placeholder path must not warn: {warnings}"
        );

        let debug = crate::hpxml::test_support::captured_debug(|| {
            ParsedWeather::parse(&input).expect("the ResStock CSV parses");
        });
        assert!(
            debug.contains("ResStock CSV parsed with default"),
            "the routine placeholder path is reported at debug: {debug}"
        );
    }

    /// Header-only reads classify pressure exactly as their full parsers do,
    /// whether the fleet alignment pre-pass reads a path or in-memory content.
    #[test]
    fn weather_header_reads_preserve_pressure_provenance() {
        let cases = [
            (
                "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw",
                WeatherFormat::Epw,
                crate::PressureSource::Explicit,
            ),
            (
                "data/examples/703165TY.csv",
                WeatherFormat::Tmy3,
                crate::PressureSource::Explicit,
            ),
            (
                "tests/fixtures/weather/psm3_15min_2019.csv",
                WeatherFormat::Psm3,
                crate::PressureSource::Explicit,
            ),
            (
                "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv",
                WeatherFormat::ResStockCsv,
                crate::PressureSource::ElevationDerived,
            ),
        ];
        for (relative, format, expected) in cases {
            let path = repo_root().join(relative);
            let from_path = read_weather_meta_input(&WeatherInput::Path(path.clone()))
                .unwrap_or_else(|err| panic!("{relative} path header must parse: {err}"));
            assert_eq!(from_path.pressure_source, expected, "{relative} path");

            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("{relative} must be readable: {err}"));
            let from_text = read_weather_meta_input(&WeatherInput::Text {
                content: content.into(),
                format,
            })
            .unwrap_or_else(|err| panic!("{relative} text header must parse: {err}"));
            assert_eq!(from_text.pressure_source, expected, "{relative} text");
        }
    }

    #[test]
    fn schedule_from_series_preserves_timestamp_origin() {
        let csv = "timestamp,load\n\
                   2021-01-01T00:00:00-07:00,1.0\n\
                   2021-01-01T01:00:00-07:00,2.0\n";
        let parsed = ParsedSchedule::parse(&InputSource::Text(csv.into()), None)
            .expect("the explicit schedule parses");
        let series = (*parsed.schedule()).clone();
        assert_eq!(
            series.timestamp_origin,
            crate::ScheduleTimestampOrigin::ExplicitOffsetAware
        );

        let from_series = ParsedSchedule::from_series(series);
        assert_eq!(
            from_series.schedule().timestamp_origin,
            crate::ScheduleTimestampOrigin::ExplicitOffsetAware
        );
    }

    /// A content source's cache key is its content's digest: equal
    /// contents share one key (one parse through the cache), whatever
    /// allocation each source landed at.
    #[test]
    fn equal_content_sources_share_one_cache_key() {
        let document = std::fs::read_to_string(
            repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        )
        .expect("the document reads");
        let first = InputSource::Text(document.clone().into());
        let second = InputSource::Text(document.into());
        assert_eq!(
            first.identity(),
            second.identity(),
            "equal contents are one cache key"
        );

        let weather = WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));
        let schedule =
            InputSource::from_path(repo_root().join("data/examples/BEopt_example_schedule.csv"));
        let cache = ParsedInputsCache::new();
        let before = crate::parse_counts::parse_counts_thread();
        let first_inputs = cache
            .parsed_inputs(&first, Some(&schedule), &weather, &defaults, None)
            .expect("the first source parses");
        let second_inputs = cache
            .parsed_inputs(&second, Some(&schedule), &weather, &defaults, None)
            .expect("the second source parses");
        let after = crate::parse_counts::parse_counts_thread();
        assert!(
            Arc::ptr_eq(&first_inputs.hpxml, &second_inputs.hpxml),
            "equal contents share one parse"
        );
        assert_eq!(
            after.hpxml - before.hpxml,
            1,
            "equal contents parse once, not once per allocation"
        );
    }

    /// A dropped content source and a different source at a reused
    /// address are distinct cache keys: the key is the content's digest,
    /// never the allocation's address, so the second source cannot hit
    /// the first source's cache entry.
    #[test]
    fn a_dropped_source_and_a_reused_address_are_distinct_cache_keys() {
        let first = InputSource::Text("the first document".into());
        let first_identity = first.identity();
        drop(first);
        // The same byte length: the same allocation size class, the
        // address most likely reused.
        let second = InputSource::Text("the second docume".into());
        let second_identity = second.identity();
        assert_ne!(
            first_identity, second_identity,
            "a dropped source and a different source at a reused address \
             are distinct cache keys"
        );
    }

    /// Two different content sources through one cache parse twice: the
    /// second source's entry is never the first's, however the allocator
    /// reuses the first source's address after its drop.
    #[test]
    fn different_content_sources_parse_once_each_through_one_cache() {
        let fixture = repo_root().join("tests/fixtures/hpxml/ochre_samples");
        let first_text =
            std::fs::read_to_string(fixture.join("base.xml")).expect("the first document reads");
        let second_text = std::fs::read_to_string(fixture.join("base-pv.xml"))
            .expect("the second document reads");
        let weather = WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));

        let cache = ParsedInputsCache::new();
        let first_source = InputSource::Text(first_text.into());
        let schedule =
            InputSource::from_path(repo_root().join("data/examples/BEopt_example_schedule.csv"));
        let first_inputs = cache
            .parsed_inputs(&first_source, Some(&schedule), &weather, &defaults, None)
            .expect("the first source parses");
        drop(first_source);
        let second_source = InputSource::Text(second_text.into());
        let second_inputs = cache
            .parsed_inputs(&second_source, Some(&schedule), &weather, &defaults, None)
            .expect("the second source parses");

        assert!(
            !Arc::ptr_eq(&first_inputs.hpxml, &second_inputs.hpxml),
            "different contents are different parses"
        );
    }

    /// A naive schedule's timestamps derive from the weather offset, so
    /// equal schedule bytes used with different offsets are distinct cache
    /// entries rather than whichever home's parse happened to win.
    #[test]
    fn schedule_cache_keys_naive_timestamps_by_weather_offset() {
        let weather_text =
            std::fs::read_to_string(repo_root().join("tests/fixtures/weather/cz4a_january.epw"))
                .expect("the weather reads");
        let weather = |offset: i32| WeatherInput::Text {
            content: weather_text
                .replacen(",-7.0,", &format!(",{offset}.0,"), 1)
                .into(),
            format: WeatherFormat::Epw,
        };
        let hpxml =
            InputSource::Path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"));
        let schedule = InputSource::Text(
            "timestamp,load\n2023-01-01 00:00:00,1\n2023-01-01 01:00:00,2\n".into(),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));
        let cache = ParsedInputsCache::new();

        let first = cache
            .parsed_inputs(&hpxml, Some(&schedule), &weather(-7), &defaults, None)
            .expect("the UTC-7 inputs parse");
        let second = cache
            .parsed_inputs(&hpxml, Some(&schedule), &weather(-5), &defaults, None)
            .expect("the UTC-5 inputs parse");

        assert_eq!(
            first.schedule.schedule().timestamps[0]
                .offset()
                .local_minus_utc(),
            -7 * 3600
        );
        assert_eq!(
            second.schedule.schedule().timestamps[0]
                .offset()
                .local_minus_utc(),
            -5 * 3600,
            "the second weather's offset must not reuse the first weather's schedule"
        );
    }

    /// Eight concurrent callers of one key perform one read: the first is
    /// the leader and the rest wait for its value, so every caller shares
    /// the same allocation.
    #[test]
    fn single_flight_reads_once_for_concurrent_same_key() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let cache: Arc<SingleFlight<u32, u32>> = Arc::new(SingleFlight::default());
        let reads = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let reads = Arc::clone(&reads);
            let start = Arc::clone(&start);
            handles.push(thread::spawn(move || {
                start.wait();
                cache
                    .get_or_try_init(7, || {
                        reads.fetch_add(1, Ordering::SeqCst);
                        Ok::<u32, ()>(7)
                    })
                    .expect("the read succeeds")
            }));
        }
        let values: Vec<Arc<u32>> = handles
            .into_iter()
            .map(|handle| handle.join().expect("join"))
            .collect();
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "eight concurrent callers of one key perform one read"
        );
        for value in &values[1..] {
            assert!(
                Arc::ptr_eq(&values[0], value),
                "every caller shares the one read's value"
            );
        }
    }

    /// Distinct keys read concurrently: each read announces itself and then
    /// waits for the other, so the second read must start while the first
    /// is still in flight. A cache that held the map lock across the read
    /// would let only the first start, and the bounded receive fails rather
    /// than hanging.
    #[test]
    fn single_flight_distinct_keys_read_concurrently() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let cache: Arc<SingleFlight<u32, u32>> = Arc::new(SingleFlight::default());
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let mut handles = Vec::new();
        for key in [1u32, 2] {
            let cache = Arc::clone(&cache);
            let started_tx = started_tx.clone();
            let release_rx = Arc::clone(&release_rx);
            handles.push(thread::spawn(move || {
                cache
                    .get_or_try_init(key, || {
                        started_tx.send(key).expect("announce the read");
                        let release = release_rx.lock().expect("release lock");
                        release
                            .recv_timeout(Duration::from_secs(5))
                            .expect("both distinct keys read at once");
                        Ok::<u32, ()>(key)
                    })
                    .expect("the read succeeds")
            }));
        }

        let first = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first read starts");
        let second = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the second read starts while the first is in flight");
        assert_ne!(first, second, "two distinct keys read");
        release_tx.send(()).expect("release");
        release_tx.send(()).expect("release");
        for handle in handles {
            handle.join().expect("join");
        }
    }

    /// A failed read caches nothing: its slot is removed and the next call
    /// reads again, so a transient failure is never sticky.
    #[test]
    fn single_flight_does_not_cache_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache: SingleFlight<u32, u32> = SingleFlight::default();
        let reads = AtomicUsize::new(0);
        let first: Result<Arc<u32>, &str> = cache.get_or_try_init(1, || {
            reads.fetch_add(1, Ordering::SeqCst);
            Err("the read failed")
        });
        assert_eq!(first.expect_err("the first read fails"), "the read failed");
        let second = cache
            .get_or_try_init(1, || {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, &str>(42)
            })
            .expect("the retry reads again");
        assert_eq!(*second, 42);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "a failed read caches nothing: the retry reads again"
        );
    }

    /// A leader panic frees the in-flight slot: whether the follower is
    /// already waiting or arrives just after the cleanup, its retry reads
    /// the value instead of hanging on the dead leader's slot.
    #[test]
    fn single_flight_leader_panic_releases_the_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let cache: Arc<SingleFlight<u32, u32>> = Arc::new(SingleFlight::default());
        let reads = Arc::new(AtomicUsize::new(0));
        let (in_read_tx, in_read_rx) = mpsc::channel::<()>();
        let (panic_tx, panic_rx) = mpsc::channel::<()>();
        let (follower_started_tx, follower_started_rx) = mpsc::channel::<()>();
        let (follower_result_tx, follower_result_rx) = mpsc::channel();

        // Hold the leader's read open until the follower has started. The
        // follower's result is bounded so a leaked slot fails cleanly rather
        // than leaving the test blocked in join.
        let leader_cache = Arc::clone(&cache);
        let leader_reads = Arc::clone(&reads);
        let leader = thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                leader_cache.get_or_try_init(1, || {
                    leader_reads.fetch_add(1, Ordering::SeqCst);
                    in_read_tx.send(()).expect("announce the read");
                    panic_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("the follower starts");
                    panic!("injected leader panic");
                    #[allow(unreachable_code)]
                    Ok::<u32, ()>(0)
                })
            }))
        });

        in_read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the leader is in its read");
        let follower_cache = Arc::clone(&cache);
        let follower_reads = Arc::clone(&reads);
        let follower = thread::spawn(move || {
            follower_started_tx.send(()).expect("announce the follower");
            let result = follower_cache.get_or_try_init(1, || {
                follower_reads.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(99)
            });
            follower_result_tx
                .send(result)
                .expect("report the follower result");
        });

        follower_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the follower starts");
        panic_tx.send(()).expect("release the leader");

        assert!(
            leader.join().expect("the leader thread joins").is_err(),
            "the leader's read panics through to its caller"
        );
        let follower_value = follower_result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the follower does not hang on the panicked leader's slot")
            .expect("the follower retries and succeeds");
        follower.join().expect("the follower thread joins");
        assert_eq!(*follower_value, 99);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "the leader's panic cached nothing: the follower re-read"
        );
    }

    /// `evict_ready` drops the ready values so the next request reads
    /// again: the primitive `ParsedInputsCache::evict_documents` composes.
    #[test]
    fn single_flight_evict_ready_forces_a_reread() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache: SingleFlight<u32, u32> = SingleFlight::default();
        let reads = AtomicUsize::new(0);
        let first = cache
            .get_or_try_init(1, || {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(1)
            })
            .expect("the first read");
        cache.evict_ready();
        let second = cache
            .get_or_try_init(1, || {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, ()>(2)
            })
            .expect("the read after eviction");
        assert_eq!(*first, 1);
        assert_eq!(*second, 2);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "evict_ready forces the next request to read again"
        );
    }

    /// `evict_ready` never removes an in-flight read: a caller arriving
    /// after the eviction waits for the leader and shares its value rather
    /// than starting a duplicate read.
    #[test]
    fn single_flight_evict_ready_keeps_an_in_flight_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let cache: Arc<SingleFlight<u32, u32>> = Arc::new(SingleFlight::default());
        let reads = Arc::new(AtomicUsize::new(0));
        let (in_read_tx, in_read_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (duplicate_tx, duplicate_rx) = mpsc::channel::<()>();
        let leader_cache = Arc::clone(&cache);
        let leader_reads = Arc::clone(&reads);
        let leader = thread::spawn(move || {
            leader_cache
                .get_or_try_init(1, || {
                    leader_reads.fetch_add(1, Ordering::SeqCst);
                    in_read_tx.send(()).expect("announce the read");
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("the follower joins the in-flight read");
                    Ok::<u32, ()>(7)
                })
                .expect("the leader's read")
        });

        in_read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the leader is in its read");
        // The signal clone lets the test hold the leader open until the
        // follower has joined it; the assertions below observe only the
        // values and read count returned to the two callers.
        let in_flight = {
            let entries = cache.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match entries.get(&1) {
                Some(Entry::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's read is in flight"),
            }
        };
        cache.evict_ready();
        let owners_before_follower = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_reads = Arc::clone(&reads);
        let follower = thread::spawn(move || {
            follower_cache
                .get_or_try_init(1, || {
                    follower_reads.fetch_add(1, Ordering::SeqCst);
                    duplicate_tx.send(()).expect("announce a duplicate read");
                    Ok::<u32, ()>(8)
                })
                .expect("the follower's read")
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before_follower {
                break true;
            }
            if duplicate_rx.try_recv().is_ok() || Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };
        release_tx.send(()).expect("release the leader");
        let leader_value = leader.join().expect("the leader joins");
        let follower_value = follower.join().expect("the follower joins");

        assert!(
            follower_joined,
            "the follower must join the read retained across eviction, not start another"
        );
        assert!(Arc::ptr_eq(&leader_value, &follower_value));
        assert_eq!(*leader_value, 7);
        assert_eq!(*follower_value, 7);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    /// `evict_documents` drops the HPXML and schedule documents so the next
    /// request re-parses them, while the weather and defaults handles stay
    /// cached and shared.
    #[test]
    fn evict_documents_reparses_documents_and_keeps_shared_parses() {
        let hpxml =
            InputSource::Path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"));
        let schedule =
            InputSource::from_path(repo_root().join("data/examples/BEopt_example_schedule.csv"));
        let weather = WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));

        let cache = ParsedInputsCache::new();
        let first = cache
            .parsed_inputs(&hpxml, Some(&schedule), &weather, &defaults, None)
            .expect("the first parse");
        let before = crate::parse_counts::parse_counts_thread();
        let second = cache
            .parsed_inputs(&hpxml, Some(&schedule), &weather, &defaults, None)
            .expect("the cached parse");
        let after = crate::parse_counts::parse_counts_thread();
        assert_eq!(after, before, "a repeated request parses nothing");
        assert!(
            Arc::ptr_eq(&first.hpxml, &second.hpxml),
            "the repeated request shares the HPXML parse"
        );

        cache.evict_documents();
        let third = cache
            .parsed_inputs(&hpxml, Some(&schedule), &weather, &defaults, None)
            .expect("the re-parse");
        let after_evict = crate::parse_counts::parse_counts_thread();
        assert_eq!(
            after_evict.hpxml - after.hpxml,
            1,
            "evict_documents forces an HPXML re-parse"
        );
        assert_eq!(
            after_evict.schedule - after.schedule,
            1,
            "evict_documents forces a schedule re-parse"
        );
        assert_eq!(
            after_evict.weather - after.weather,
            0,
            "the weather stays cached across evict_documents"
        );
        assert_eq!(
            after_evict.defaults - after.defaults,
            0,
            "the defaults stay cached across evict_documents"
        );
        assert!(
            !Arc::ptr_eq(&first.hpxml, &third.hpxml),
            "the document is a fresh parse"
        );
        assert!(
            Arc::ptr_eq(&first.weather, &third.weather),
            "the weather handle is shared"
        );
        assert!(
            Arc::ptr_eq(&first.defaults, &third.defaults),
            "the defaults handle is shared"
        );
    }

    /// Reusing a weather grid promotes it, inactive grids beyond the
    /// retention bound are released, and dropping the weather handle
    /// releases every series the cache still owns.
    #[test]
    fn resampled_weather_cache_promotes_reuse_and_bounds_retention() {
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/weather.epw"),
        ))
        .expect("the weather parses");
        let series_for = |day: u32| {
            let start = NaiveDateTime::parse_from_str(
                &format!("2023-01-{day:02} 00:00:00"),
                "%Y-%m-%d %H:%M:%S",
            )
            .expect("the start parses");
            weather
                .resampled(
                    900,
                    crate::weather::FirstHour::Hour24,
                    start,
                    crate::weather::WeatherYear::Typical,
                )
                .expect("the weather resamples")
        };

        let first = series_for(1);
        let mut retained = vec![Arc::downgrade(&first)];
        for day in 2..=4 {
            retained.push(Arc::downgrade(&series_for(day)));
        }
        let reused = series_for(1);
        assert!(
            Arc::ptr_eq(&first, &reused),
            "a repeated grid shares its cached series"
        );
        drop(first);
        drop(reused);
        retained.push(Arc::downgrade(&series_for(5)));
        assert!(
            retained[0].strong_count() > 0,
            "the reused grid survives capacity eviction"
        );
        assert_eq!(
            retained[1].strong_count(),
            0,
            "the least recently used inactive grid is released"
        );
        assert_eq!(
            retained
                .iter()
                .filter(|series| series.strong_count() > 0)
                .count(),
            RESAMPLED_STRONG_CAPACITY,
            "only the retention bound remains live"
        );

        drop(weather);
        assert!(
            retained.iter().all(|series| series.strong_count() == 0),
            "dropping the weather handle releases every cached series"
        );
    }

    /// A request at the file's own step shares the source series by
    /// pointer instead of deep-cloning it, and an invalid request fails
    /// closed with the same error the full resample gives.
    #[test]
    fn resampled_same_step_shares_the_source_series_and_fails_closed() {
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/weather.epw"),
        ))
        .expect("the weather parses");
        let start = NaiveDateTime::parse_from_str("2023-01-01 00:00:00", "%Y-%m-%d %H:%M:%S")
            .expect("the start parses");
        let first_hour = crate::weather::FirstHour::Hour24;
        let typical = crate::weather::WeatherYear::Typical;

        // The file's own step: the handle's series, not a clone.
        let same_step = weather
            .resampled(3600, first_hour, start, typical)
            .expect("the same-step request resamples");
        assert!(
            Arc::ptr_eq(&weather.series(), &same_step),
            "a request at the file's own step shares the source series"
        );

        // A zero step fails closed with the full resample's own error.
        let direct = weather
            .series()
            .resample(0, first_hour, start, typical)
            .expect_err("a zero step is an error");
        let via_handle = weather
            .resampled(0, first_hour, start, typical)
            .expect_err("a zero step is an error");
        assert!(
            direct.to_string().contains("target_step_secs must be > 0")
                && via_handle
                    .to_string()
                    .contains("target_step_secs must be > 0"),
            "the handle's error carries the resample's own cause: {via_handle}"
        );

        // An actual-year request over a series with no dated records fails
        // closed on the same-step fast path too: a resampled series carries
        // no stamps.
        let resampled = weather
            .resampled(900, first_hour, start, typical)
            .expect("the weather resamples");
        let no_stamps = ParsedWeather::from_series((*resampled).clone());
        assert!(
            no_stamps.series().stamps.is_empty(),
            "a resampled series carries no stamps"
        );
        let err = no_stamps
            .resampled(900, first_hour, start, crate::weather::WeatherYear::Actual)
            .expect_err("an actual-year run over a series with no records is an error");
        assert!(
            err.to_string().contains("dated records"),
            "the error names the missing dated records: {err}"
        );
    }

    /// Path parsing retains the public parser's extension validation and
    /// error precedence: an unsupported path is rejected before any read.
    #[test]
    fn weather_parse_validates_the_extension_before_reading() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("missing.json");
        let expected = crate::parse_weather(&path)
            .expect_err("the public parser rejects the extension")
            .to_string();
        let err = ParsedWeather::parse(&WeatherInput::Path(path))
            .expect_err("the handle parser rejects the same extension")
            .to_string();
        assert_eq!(err, format!("io error: weather parse failed: {expected}"));
    }

    /// The weather parse records its own read: after the file is deleted,
    /// `compute_records` still records the weather's digest and format,
    /// because the handle carries them from the parse rather than
    /// re-reading the file or re-sniffing its header.
    #[test]
    fn compute_records_uses_the_weather_parse_read() {
        use sha2::Digest;

        let dir = tempfile::tempdir().expect("temp dir");
        let weather_path = dir.path().join("weather.csv");
        let bytes = std::fs::read(
            repo_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
        )
        .expect("the fixture reads");
        std::fs::write(&weather_path, &bytes).expect("the copy writes");

        let weather = Arc::new(
            ParsedWeather::parse(&WeatherInput::Path(weather_path.clone()))
                .expect("the weather parses"),
        );
        // The file is gone: only the parse's cached read can record it now.
        std::fs::remove_file(&weather_path).expect("the weather copy is removed");

        let hpxml = Arc::new(
            ParsedHpxml::parse(&InputSource::Path(
                repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml"),
            ))
            .expect("the hpxml parses"),
        );
        let schedule = Arc::new(
            ParsedSchedule::parse(
                &InputSource::Path(
                    repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/schedule.csv"),
                ),
                Some(weather.meta()),
            )
            .expect("the schedule parses"),
        );
        let defaults = Arc::new(
            ParsedDefaults::parse(&DefaultsSource::directory(
                repo_root().join("python/hares/defaults"),
            ))
            .expect("the defaults parse"),
        );
        let mut inputs = ParsedInputs::from_handles(hpxml, Some(schedule), weather, defaults, None)
            .expect("the handles assemble");
        inputs
            .compute_records()
            .expect("the records compute without the weather file");

        let records = inputs.records().expect("the records are recorded");
        let expected: [u8; 32] = sha2::Sha256::digest(&bytes).into();
        assert_eq!(
            records.weather.sha256, expected,
            "the weather digest is the parse's own read"
        );
        assert_eq!(
            records.weather_format,
            WeatherFormat::ResStockCsv,
            "the CSV format is the parse's own header detection"
        );
    }

    /// The production zero-location parse path resolves the same opaque sky
    /// cover and sky temperature as a direct parse with real site coordinates:
    /// the diffuse-fraction estimate is location-independent, so the shared
    /// parsed series is identical whatever site the caller later resolves.
    #[test]
    fn parsed_weather_zero_location_matches_explicit_coordinates() {
        let path = repo_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
        let content = std::fs::read_to_string(&path).expect("the fixture reads");
        let handle =
            ParsedWeather::parse(&WeatherInput::Path(path)).expect("the production path parses");
        let direct =
            crate::resstock_csv::parse_resstock_csv_str(&content, 1609.0, 39.7, -105.0, -7.0)
                .expect("the direct parse succeeds");

        let handle = handle.series();
        assert_eq!(handle.opaque_sky_cover.len(), direct.opaque_sky_cover.len());
        for (i, (from_handle, from_direct)) in handle
            .opaque_sky_cover
            .iter()
            .zip(&direct.opaque_sky_cover)
            .enumerate()
        {
            assert_eq!(
                from_handle.to_bits(),
                from_direct.to_bits(),
                "row {i}: the cover estimate does not depend on the site coordinates"
            );
        }
        for (i, (from_handle, from_direct)) in
            handle.sky_temp_c.iter().zip(&direct.sky_temp_c).enumerate()
        {
            assert_eq!(
                from_handle.to_bits(),
                from_direct.to_bits(),
                "row {i}: the sky temperature does not depend on the site coordinates"
            );
        }
    }

    /// A generated schedule regenerates over a new span in memory: the
    /// schedule covers the new span, every other handle (and the records,
    /// the effective climate zone and the warnings) is the same
    /// allocation, and no input is re-parsed.
    #[test]
    fn regenerate_generated_schedule_rebuilds_only_the_span() {
        let hpxml =
            InputSource::from_path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"));
        let weather = WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));
        let start =
            DateTime::parse_from_rfc3339("2019-01-15T10:00:00-07:00").expect("the start parses");
        let generation = |hours: i64| ScheduleGeneration {
            start,
            duration: ChronoDuration::hours(hours),
            interval: std::time::Duration::from_secs(900),
        };
        let first = ParsedInputs::parse(&hpxml, None, &weather, &defaults, Some(generation(6)))
            .expect("the generated schedule parses");
        assert!(first.schedule.was_generated());
        let first_steps = first.schedule.schedule().len();

        let before = crate::parse_counts::parse_counts_thread();
        let second = first
            .regenerate_generated_schedule(generation(3))
            .expect("the regeneration succeeds");
        let after = crate::parse_counts::parse_counts_thread();
        assert_eq!(after, before, "the regeneration parses no input");
        assert_eq!(
            first_steps - second.schedule.schedule().len(),
            12,
            "the schedule covers the new span (3 h fewer at 900 s)"
        );
        assert!(!Arc::ptr_eq(&first.schedule, &second.schedule));
        assert!(Arc::ptr_eq(&first.hpxml, &second.hpxml));
        assert!(Arc::ptr_eq(&first.weather, &second.weather));
        assert!(Arc::ptr_eq(&first.defaults, &second.defaults));
        assert_eq!(second.effective_climate_zone, first.effective_climate_zone);
        assert_eq!(second.climate_zone_warning, first.climate_zone_warning);
        assert!(
            second.records().is_some(),
            "the parse's records ride the regeneration"
        );
    }

    /// A CSV schedule is returned unchanged: only a generated schedule
    /// depends on the span, so the regeneration is a no-op for a parsed
    /// source.
    #[test]
    fn regenerate_generated_schedule_leaves_a_csv_schedule_unchanged() {
        let hpxml =
            InputSource::from_path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"));
        let schedule =
            InputSource::from_path(repo_root().join("data/examples/BEopt_example_schedule.csv"));
        let weather = WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        );
        let defaults = DefaultsSource::directory(repo_root().join("python/hares/defaults"));
        let inputs = ParsedInputs::parse(&hpxml, Some(&schedule), &weather, &defaults, None)
            .expect("the CSV schedule parses");
        assert!(!inputs.schedule.was_generated());

        let regenerated = inputs
            .regenerate_generated_schedule(ScheduleGeneration {
                start: DateTime::parse_from_rfc3339("2019-01-15T10:00:00-07:00")
                    .expect("the start parses"),
                duration: ChronoDuration::hours(3),
                interval: std::time::Duration::from_secs(900),
            })
            .expect("the regeneration is a no-op");
        assert!(Arc::ptr_eq(&inputs.schedule, &regenerated.schedule));
        assert!(Arc::ptr_eq(&inputs.hpxml, &regenerated.hpxml));
    }

    fn forcing_key_marker(marker: u32) -> ForcingKey {
        ForcingKey {
            time_res_secs: 900,
            local_start: NaiveDateTime::parse_from_str("2024-02-27 00:00:00", "%Y-%m-%d %H:%M:%S")
                .expect("the start parses"),
            first_hour_interpolation: crate::weather::FirstHour::default(),
            weather_year: crate::weather::WeatherYear::default(),
            utc_offset_secs: -7 * 3600,
            horizon_steps: 96,
            latitude_bits: f64::from(marker).to_bits(),
            longitude_bits: (-104.99f64).to_bits(),
            elevation_bits: 1609.3f64.to_bits(),
        }
    }

    fn tagged_forcing_table(marker: f64) -> ForcingTable {
        ForcingTable::from_rows(vec![crate::forcing::ForcingRow {
            humidity_ratio: marker,
            wet_bulb_c: marker,
            enthalpy_j_kg: marker,
            day_of_year: 1,
            weather_row_idx: 0,
            solar_altitude_deg: marker,
            solar_azimuth_deg: marker,
            mains_temp_c: marker,
            #[cfg(feature = "observe")]
            raw_day_of_year: 1,
            #[cfg(feature = "observe")]
            utc_day_of_year: 1,
        }])
    }

    /// A leader's build error wakes waiters that joined its in-flight slot,
    /// caches nothing, and lets the woken waiter rebuild successfully.
    #[test]
    fn forcing_cache_builder_error_wakes_waiters_and_allows_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let cache = Arc::new(ForcingCache::default());
        let key = forcing_key_marker(1);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (follower_tx, follower_rx) = mpsc::channel();

        let leader_cache = Arc::clone(&cache);
        let leader_attempts = Arc::clone(&attempts);
        let leader_key = key.clone();
        let leader = thread::spawn(move || {
            leader_cache.get_or_build(&leader_key, || {
                leader_attempts.fetch_add(1, Ordering::SeqCst);
                in_build_tx.send(()).expect("announce the build");
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release the leader");
                Err(HaresError::Io("injected build failure".to_string()))
            })
        });

        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the leader is in its build");
        let in_flight = {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(&key) {
                Some(ForcingEntry::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's build is in flight"),
            }
        };
        let owners_before = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_attempts = Arc::clone(&attempts);
        let follower_key = key.clone();
        let follower = thread::spawn(move || {
            let result = follower_cache.get_or_build(&follower_key, || {
                follower_attempts.fetch_add(1, Ordering::SeqCst);
                Ok(tagged_forcing_table(7.0))
            });
            follower_tx
                .send(result)
                .expect("report the follower result");
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };

        release_tx.send(()).expect("release the leader");

        let leader_result = leader.join().expect("the leader joins");
        let message = leader_result
            .expect_err("the leader's build error propagates to its caller")
            .to_string();
        assert!(
            message.contains("injected build failure"),
            "the error keeps its cause: {message}"
        );
        let follower_table = follower_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the follower wakes after the leader error")
            .expect("the retry succeeds after the failed build");
        follower.join().expect("the follower joins");

        assert!(
            follower_joined,
            "the follower must join the in-flight slot before the leader is released"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the failed build caches nothing: the retry runs a second attempt"
        );
        assert_eq!(
            follower_table.row(0).humidity_ratio.to_bits(),
            7.0f64.to_bits()
        );
    }

    /// A leader's build panic wakes waiters that joined its in-flight slot,
    /// removes the slot before resuming the panic, and lets the woken waiter
    /// rebuild successfully instead of hanging.
    #[test]
    fn forcing_cache_builder_panic_wakes_waiters_and_allows_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let cache = Arc::new(ForcingCache::default());
        let key = forcing_key_marker(2);
        let attempts = Arc::new(AtomicUsize::new(0));
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (follower_tx, follower_rx) = mpsc::channel();

        let leader_cache = Arc::clone(&cache);
        let leader_attempts = Arc::clone(&attempts);
        let leader_key = key.clone();
        let leader = thread::spawn(move || {
            panic::catch_unwind(AssertUnwindSafe(|| {
                leader_cache.get_or_build(&leader_key, || {
                    leader_attempts.fetch_add(1, Ordering::SeqCst);
                    in_build_tx.send(()).expect("announce the build");
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release the leader");
                    panic!("injected build panic");
                })
            }))
        });

        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the leader is in its build");
        let in_flight = {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.entries.get(&key) {
                Some(ForcingEntry::InFlight(in_flight)) => Arc::clone(in_flight),
                _ => panic!("the leader's build is in flight"),
            }
        };
        let owners_before = Arc::strong_count(&in_flight);

        let follower_cache = Arc::clone(&cache);
        let follower_attempts = Arc::clone(&attempts);
        let follower_key = key.clone();
        let follower = thread::spawn(move || {
            let result = follower_cache.get_or_build(&follower_key, || {
                follower_attempts.fetch_add(1, Ordering::SeqCst);
                Ok(tagged_forcing_table(11.0))
            });
            follower_tx
                .send(result)
                .expect("report the follower result");
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let follower_joined = loop {
            if Arc::strong_count(&in_flight) > owners_before {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::yield_now();
        };

        release_tx.send(()).expect("release the leader");

        assert!(
            leader.join().expect("the leader thread joins").is_err(),
            "the build panic propagates to its caller"
        );
        let follower_table = follower_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the follower wakes after the leader panic")
            .expect("the retry succeeds after the panicked build");
        follower.join().expect("the follower joins");

        assert!(
            follower_joined,
            "the follower must join the in-flight slot before the leader is released"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the panic cached nothing: the retry runs a second attempt"
        );
        assert_eq!(
            follower_table.row(0).humidity_ratio.to_bits(),
            11.0f64.to_bits()
        );
    }

    /// The amortised prune sweeps dead weak entries at the prune interval
    /// while preserving strongly retained recent tables, externally held
    /// tables, and in-flight slots.
    #[test]
    fn forcing_cache_prune_reclaims_dead_entries_and_keeps_live_and_in_flight() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let cache = Arc::new(ForcingCache::default());
        let held_key = forcing_key_marker(0);
        let held = cache
            .get_or_build(&held_key, || Ok(tagged_forcing_table(1.0)))
            .expect("the held table");

        let in_flight_key = forcing_key_marker(1);
        let (in_build_tx, in_build_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let in_flight_cache = Arc::clone(&cache);
        let in_flight_thread_key = in_flight_key.clone();
        let in_flight_thread = thread::spawn(move || {
            in_flight_cache.get_or_build(&in_flight_thread_key, || {
                in_build_tx.send(()).expect("announce the in-flight build");
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release the in-flight build");
                Ok(tagged_forcing_table(2.0))
            })
        });

        in_build_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the in-flight entry is installed");

        // Publish FORCING_WEAK_PRUNE_INTERVAL - 2 transient keys (total
        // publications = FORCING_WEAK_PRUNE_INTERVAL - 1), so prune has not
        // fired yet.
        for offset in 0..(FORCING_WEAK_PRUNE_INTERVAL - 2) {
            let key = forcing_key_marker(2 + offset as u32);
            drop(
                cache
                    .get_or_build(&key, || Ok(tagged_forcing_table(3.0)))
                    .expect("a transient table"),
            );
        }

        {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(
                state.entries.len(),
                FORCING_WEAK_PRUNE_INTERVAL,
                "before the prune interval, held + in-flight + transient entries all remain"
            );
        }

        // The next publication hits FORCING_WEAK_PRUNE_INTERVAL and triggers
        // prune_dead_ready.
        let trigger_key = forcing_key_marker(FORCING_WEAK_PRUNE_INTERVAL as u32);
        drop(
            cache
                .get_or_build(&trigger_key, || Ok(tagged_forcing_table(4.0)))
                .expect("the prune-triggering table"),
        );

        {
            let state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(
                state.entries.len(),
                FORCING_STRONG_CAPACITY + 2,
                "prune reclaims dead weak entries and retains recent + held + in-flight"
            );
            assert!(
                matches!(
                    state.entries.get(&in_flight_key),
                    Some(ForcingEntry::InFlight(_))
                ),
                "prune must never remove an in-flight slot"
            );
        }

        let again = cache
            .get_or_build(&held_key, || Ok(tagged_forcing_table(9.0)))
            .expect("the held table survives the prune");
        assert!(
            Arc::ptr_eq(&held, &again),
            "the externally held table is still served after the prune"
        );

        release_tx.send(()).expect("release the in-flight build");
        assert!(
            in_flight_thread
                .join()
                .expect("the in-flight thread joins")
                .is_ok(),
            "the in-flight build finishes cleanly"
        );
    }

    // ── with_zip_overrides / with_zip_for_class ──────────────────────────

    fn repo_defaults() -> ParsedDefaults {
        ParsedDefaults::parse(&DefaultsSource::directory(
            repo_root().join("python/hares/defaults"),
        ))
        .expect("the repo defaults load")
    }

    fn override_zip(pf: f64) -> ZipOverride {
        ZipOverride {
            pf: Some(pf),
            ..ZipOverride::default()
        }
    }

    /// A class override merges onto the effective row, leaves every other
    /// class at its packaged value, records the generated replacement for
    /// provenance and replay, and never writes the packaged file.
    #[test]
    fn with_zip_overrides_merges_onto_the_effective_row() {
        let defaults_dir = repo_root().join("python/hares/defaults");
        let packaged = std::fs::read(defaults_dir.join("zip_parameters.toml"))
            .expect("the packaged file reads");
        let source = repo_defaults();
        let overrides = BTreeMap::from([(
            "Indoor Lighting".to_string(),
            ZipOverride {
                zp: Some(0.5),
                ip: Some(0.5),
                pp: Some(0.0),
                pf: Some(0.9),
                ..ZipOverride::default()
            },
        )]);
        let replaced = source
            .with_zip_overrides(&overrides)
            .expect("the override applies");

        let row = replaced
            .store()
            .zip_params("Indoor Lighting")
            .copied()
            .expect("the overridden row resolves");
        assert_eq!((row.zp, row.ip, row.pp), (0.5, 0.5, 0.0));
        assert_eq!(row.pf, 0.9);
        // The absent reactive coefficients keep the class's packaged values.
        let base = source
            .store()
            .zip_params("Indoor Lighting")
            .copied()
            .expect("the packaged row resolves");
        assert_eq!((row.zq, row.iq, row.pq), (base.zq, base.iq, base.pq));

        // An unmentioned class keeps its packaged row.
        assert_eq!(
            replaced.store().zip_params("Refrigerator"),
            source.store().zip_params("Refrigerator")
        );

        // The generated replacement is recorded for provenance and replay.
        assert!(
            replaced.record().files.contains_key("zip_parameters.toml"),
            "the generated replacement is the handle's recorded source"
        );
        assert_ne!(
            source.composed_digest().expect("digest"),
            replaced.composed_digest().expect("digest"),
            "the override changes the defaults digest the run records"
        );

        // The packaged file on disk is untouched.
        assert_eq!(
            std::fs::read(defaults_dir.join("zip_parameters.toml")).expect("reads"),
            packaged,
            "the packaged zip_parameters.toml must never be written"
        );
    }

    /// The override merges onto an earlier `zip_parameters.toml`
    /// replacement (the effective row), not the packaged row.
    #[test]
    fn with_zip_overrides_merges_onto_an_earlier_replacement() {
        let source = repo_defaults();
        let custom = "[indoor_lighting]\nzp = 0.5\nip = 0.5\npp = 0.0\n\
                      zq = 0.46\niq = 0.51\npq = 0.03\npf = 1.0\n";
        let prior = source
            .with_file("zip_parameters.toml", InputSource::Text(custom.into()))
            .expect("the prior replacement loads");
        let replaced = prior
            .with_zip_overrides(&BTreeMap::from([(
                "indoor_lighting".to_string(),
                override_zip(0.8),
            )]))
            .expect("the override applies over the replacement");
        let row = replaced
            .store()
            .zip_params("Indoor Lighting")
            .copied()
            .expect("the merged row resolves");
        assert_eq!(row.zp, 0.5, "the earlier replacement is the merge base");
        assert_eq!(row.pf, 0.8, "the override's present field replaces it");
    }

    /// A partial replacement changes only the rows it names. A later class
    /// override merges another class onto its canonical row rather than
    /// mistaking its absence from the partial replacement for an unknown class.
    #[test]
    fn with_zip_overrides_merges_a_class_absent_from_an_earlier_replacement() {
        let source = repo_defaults();
        let custom = "[indoor_lighting]\nzp = 0.5\nip = 0.5\npp = 0.0\n\
                      zq = 0.46\niq = 0.51\npq = 0.03\npf = 1.0\n";
        let prior = source
            .with_file("zip_parameters.toml", InputSource::Text(custom.into()))
            .expect("the partial replacement loads");
        let replaced = prior
            .with_zip_for_class("Refrigerator", override_zip(0.9))
            .expect("a valid class omitted from the partial replacement remains overridable");

        let row = replaced
            .store()
            .zip_params("Refrigerator")
            .copied()
            .expect("the newly overridden class resolves");
        let canonical = hares_physics::zip::zip_defaults_for_class("Refrigerator")
            .expect("the canonical refrigerator row exists");
        assert_eq!(row.pf, 0.9);
        assert_eq!(
            (row.zp, row.ip, row.pp),
            (canonical.zp, canonical.ip, canonical.pp)
        );
        assert_eq!(
            replaced.store().zip_params("Indoor Lighting"),
            prior.store().zip_params("Indoor Lighting"),
            "the earlier replacement's own row survives"
        );
    }

    /// The generated replacement is valid as a whole, including an
    /// unmentioned class inherited from an earlier replacement.
    #[test]
    fn with_zip_overrides_rejects_an_invalid_row_from_an_earlier_replacement() {
        let source = repo_defaults();
        let custom = "[indoor_lighting]\nzp = 0.5\nip = 0.5\npp = 0.0\n\
                      zq = 0.46\niq = 0.51\npq = 0.03\npf = 1.0\n\
                      [refrigerator]\nzp = 0.0\nip = 0.0\npp = 0.9\n\
                      zq = 0.0\niq = 0.0\npq = 1.0\npf = 0.8\n";
        let prior = source
            .with_file("zip_parameters.toml", InputSource::Text(custom.into()))
            .expect("the earlier replacement parses");

        let err = match prior.with_zip_for_class("Indoor Lighting", override_zip(0.8)) {
            Ok(_) => panic!("an invalid inherited row must fail the merged table"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(message.contains("refrigerator"), "{message}");
        assert!(message.contains("zp + ip + pp"), "{message}");
    }

    #[test]
    fn with_zip_overrides_rejects_unknown_class_listing_valid_keys() {
        let source = repo_defaults();
        let err = source
            .with_zip_overrides(&BTreeMap::from([(
                "No Such Equipment".to_string(),
                override_zip(0.9),
            )]))
            .expect_err("an unknown class must fail closed");
        let message = err.to_string();
        assert!(message.contains("No Such Equipment"), "{message}");
        assert!(
            message.contains("indoor_lighting"),
            "the error must list the valid class keys: {message}"
        );
    }

    #[test]
    fn with_zip_overrides_rejects_a_merged_row_that_violates_the_sums() {
        let source = repo_defaults();
        let err = source
            .with_zip_overrides(&BTreeMap::from([(
                "Indoor Lighting".to_string(),
                ZipOverride {
                    zp: Some(0.5),
                    ..ZipOverride::default()
                },
            )]))
            .expect_err("a merged row with a bad real sum must fail closed");
        assert!(
            err.to_string().contains("zp + ip + pp"),
            "the error must name the violated sum: {err}"
        );
    }

    #[test]
    fn with_zip_overrides_serializes_deterministically() {
        let source = repo_defaults();
        let overrides = BTreeMap::from([("Indoor Lighting".to_string(), override_zip(0.9))]);
        let first = source.with_zip_overrides(&overrides).expect("first");
        let second = source.with_zip_overrides(&overrides).expect("second");
        let first_bytes = first
            .record()
            .files
            .get("zip_parameters.toml")
            .expect("replacement")
            .read()
            .expect("read");
        let second_bytes = second
            .record()
            .files
            .get("zip_parameters.toml")
            .expect("replacement")
            .read()
            .expect("read");
        assert_eq!(first_bytes, second_bytes, "byte-identical replacements");
        assert_eq!(
            first.composed_digest().expect("digest"),
            second.composed_digest().expect("digest")
        );
    }

    /// A handle owns its tree: once the tree it was loaded from is gone, the
    /// generated ZIP replacement still applies, and applies what the same
    /// override produces over the packaged tree.
    #[test]
    fn with_zip_overrides_applies_to_a_handle_whose_tree_is_gone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let tree = dir.path().join("defaults");
        copy_tree(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
            &tree,
        );
        let handle = ParsedDefaults::parse(&DefaultsSource::directory(tree.clone()))
            .expect("the copied tree loads");
        std::fs::remove_dir_all(&tree).expect("the source tree is removed");

        let overrides = BTreeMap::from([("Indoor Lighting".to_string(), override_zip(0.9))]);
        let replaced = handle
            .with_zip_overrides(&overrides)
            .expect("the generated replacement needs no base tree");
        let expected = repo_defaults()
            .with_zip_overrides(&overrides)
            .expect("the packaged tree takes the same override");

        for class in ["Indoor Lighting", "Refrigerator", "Air Conditioner"] {
            assert_eq!(
                replaced.store().zip_params(class),
                expected.store().zip_params(class),
                "class {class} resolves to the same row either way"
            );
        }
        let replacement = replaced
            .record()
            .files
            .get("zip_parameters.toml")
            .expect("the override is recorded as a replacement");
        assert_eq!(
            replacement.read_text().expect("the replacement reads"),
            expected
                .record()
                .files
                .get("zip_parameters.toml")
                .expect("the packaged tree records the same replacement")
                .read_text()
                .expect("the replacement reads"),
            "the generated replacement's provenance is byte-identical"
        );
    }

    /// Every file of `source` into `target`, recursively.
    fn copy_tree(source: &Path, target: &Path) {
        std::fs::create_dir_all(target).expect("create the copy's directory");
        for entry in std::fs::read_dir(source).expect("read the source directory") {
            let entry = entry.expect("read the directory entry");
            let path = entry.path();
            let destination = target.join(entry.file_name());
            if path.is_dir() {
                copy_tree(&path, &destination);
            } else {
                std::fs::copy(&path, &destination).expect("copy the file");
            }
        }
    }

    /// The caller-supplied replacement path is validated against the files
    /// the tree carries, so a mistyped path fails closed naming the known
    /// files rather than silently replacing nothing.
    #[test]
    fn with_file_rejects_a_path_the_tree_does_not_carry() {
        let err = repo_defaults()
            .with_file("not_a_defaults_file.toml", InputSource::Text("".into()))
            .expect_err("an unknown replacement path must fail closed");
        assert!(
            err.to_string()
                .contains("is not a file the defaults tree carries"),
            "the error names the contract: {err}"
        );
        assert!(
            err.to_string().contains("zip_parameters.toml"),
            "the error lists the known files: {err}"
        );
    }

    #[test]
    fn with_zip_for_class_matches_with_zip_overrides() {
        let source = repo_defaults();
        let via_class = source
            .with_zip_for_class("Indoor Lighting", override_zip(0.9))
            .expect("the single-class override applies");
        let via_map = source
            .with_zip_overrides(&BTreeMap::from([(
                "Indoor Lighting".to_string(),
                override_zip(0.9),
            )]))
            .expect("the map override applies");
        assert_eq!(
            via_class.store().zip_params("Indoor Lighting"),
            via_map.store().zip_params("Indoor Lighting")
        );
    }

    // ── effective_zip_classes ──────────────────────────────────────────────

    /// The tree's ZIP class domain is every canonical class plus every row
    /// the store carries, so a custom row a replacement added is part of the
    /// domain an all-class override must cover.
    #[test]
    fn effective_zip_classes_cover_canonical_and_custom_rows() {
        let with_custom = defaults_with_custom_microwave_row();
        let classes = with_custom.effective_zip_classes();
        for name in hares_physics::zip::ZIP_CLASS_NAMES {
            let key = normalize_equipment_key(name);
            assert!(
                classes.contains(&key),
                "the canonical class {name:?} ({key}) must be in the domain"
            );
        }
        assert!(
            classes.contains("microwave"),
            "the custom row the replacement added must be in the domain"
        );
        assert_eq!(
            classes.len(),
            hares_physics::zip::ZIP_CLASS_NAMES.len() + 1,
            "the domain is the canonical classes plus the one custom row"
        );
    }

    /// One constant-power row applied across the whole domain covers the
    /// custom row too, travels the standard generated-replacement provenance
    /// path, and re-loads as the same voltage-independent table.
    #[test]
    fn with_zip_overrides_across_effective_classes_covers_custom_rows() {
        let with_custom = defaults_with_custom_microwave_row();
        let overrides: BTreeMap<String, ZipOverride> = with_custom
            .effective_zip_classes()
            .into_iter()
            .map(|class| (class, constant_power_override()))
            .collect();
        let replaced = with_custom
            .with_zip_overrides(&overrides)
            .expect("the domain-wide override applies");

        let assert_constant = |defaults: &ParsedDefaults, class: &str| {
            let row = defaults
                .store()
                .zip_params(class)
                .copied()
                .unwrap_or_else(|| panic!("class {class} resolves"));
            assert_eq!(
                (row.zp, row.ip, row.pp, row.zq, row.iq, row.pq),
                (0.0, 0.0, 1.0, 0.0, 0.0, 1.0),
                "class {class} must be constant power after the override"
            );
        };
        assert_constant(&replaced, "microwave");
        assert_constant(&replaced, "refrigerator");

        let replacement = replaced
            .record()
            .files
            .get("zip_parameters.toml")
            .expect("the override is recorded as a generated replacement");
        assert!(
            replacement
                .read_text()
                .expect("the replacement reads")
                .contains("microwave"),
            "the generated replacement carries the custom row"
        );
        let reparsed =
            ParsedDefaults::parse(replaced.record()).expect("the generated replacement re-loads");
        assert_constant(&reparsed, "microwave");
        assert_constant(&reparsed, "indoor_lighting");
    }

    /// The packaged table plus one row for a class outside
    /// [`hares_physics::zip::ZIP_CLASS_NAMES`]: the custom equipment row an
    /// all-class override must reach.
    fn defaults_with_custom_microwave_row() -> ParsedDefaults {
        let packaged =
            std::fs::read_to_string(repo_root().join("python/hares/defaults/zip_parameters.toml"))
                .expect("the packaged zip table reads");
        let custom = format!(
            "{packaged}\n[microwave]\nzp = 0.5\nip = 0.5\npp = 0.0\n\
             zq = 0.5\niq = 0.5\npq = 0.0\npf = 0.9\n"
        );
        repo_defaults()
            .with_file("zip_parameters.toml", InputSource::Text(custom.into()))
            .expect("the replacement with the custom row loads")
    }

    fn constant_power_override() -> ZipOverride {
        ZipOverride {
            zp: Some(0.0),
            ip: Some(0.0),
            pp: Some(1.0),
            zq: Some(0.0),
            iq: Some(0.0),
            pq: Some(1.0),
            pf: None,
            v0: None,
        }
    }
}
