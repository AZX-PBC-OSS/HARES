//! Input sources and parsed-input handles: where a run's inputs come from
//! (a path, UTF-8 text, or bytes) and the parsed documents shared
//! immutably (`Arc`) across every dwelling built from them. One parse per
//! unique input: a handle parsed once is reused by reference, and the
//! blueprint build reads the shared handles, never the files again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, NaiveDateTime};

use crate::cache::{BoundedSingleFlightCache, CacheConfig, SingleFlightCache};
use crate::defaults::{DefaultsStore, ZipLoad, normalize_equipment_key};
use crate::external_weather::ExternalWeatherConfig;
use crate::forcing::{ForcingKey, ForcingTable, LazyForcingBlocks};
use crate::hpxml::Building;
use crate::input::{InputRecord, InputRecordSource};
use crate::schedule::ScheduleTimeSeries;
use crate::schedule_resolve::{DEFAULT_SCHEDULES_CSV, DefaultProfiles};
use crate::weather::{
    ResampledWeather, WeatherDstDates, WeatherFormat, WeatherMeta, WeatherTimeSeries,
};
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

fn input_source_estimated_bytes(source: &InputSource) -> usize {
    use crate::memory::{add, path_bytes, shared_string_bytes};
    match source {
        InputSource::Path(path) => add(std::mem::size_of::<InputSource>(), path_bytes(path)),
        InputSource::Text(text) => add(
            std::mem::size_of::<InputSource>(),
            shared_string_bytes(text),
        ),
        InputSource::Bytes(bytes) => add(std::mem::size_of::<InputSource>(), bytes.len()),
    }
}

fn weather_input_estimated_bytes(input: &WeatherInput) -> usize {
    use crate::memory::{add, path_bytes, shared_string_bytes};
    match input {
        WeatherInput::Path(path) => add(std::mem::size_of::<WeatherInput>(), path_bytes(path)),
        WeatherInput::Text { content, .. } => add(
            std::mem::size_of::<WeatherInput>(),
            shared_string_bytes(content),
        ),
        WeatherInput::Bytes { content, .. } => {
            add(std::mem::size_of::<WeatherInput>(), content.len())
        }
        WeatherInput::External(_config) => add(
            std::mem::size_of::<WeatherInput>(),
            std::mem::size_of::<ExternalWeatherConfig>(),
        ),
    }
}

fn defaults_source_estimated_bytes(source: &DefaultsSource) -> usize {
    use crate::memory::{add, path_bytes, string_bytes};
    let mut bytes = std::mem::size_of::<DefaultsSource>();
    bytes = add(bytes, path_bytes(&source.base));
    bytes = add(
        bytes,
        crate::memory::mul(
            source.files.len(),
            std::mem::size_of::<(String, InputSource)>(),
        ),
    );
    for (relative, replacement) in &source.files {
        bytes = add(bytes, string_bytes(relative));
        bytes = add(bytes, input_source_estimated_bytes(replacement));
    }
    bytes
}

fn weather_meta_estimated_bytes(meta: &WeatherMeta) -> usize {
    crate::memory::add(
        std::mem::size_of::<WeatherMeta>(),
        meta.estimated_heap_bytes(),
    )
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

/// The weather input: a path (the format detected from the file), in-memory
/// content with an explicit format, or a file-free external configuration.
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
    /// File-free external weather: per-tick values and a site climate
    /// summary, stepped with `WeatherTick` values rather than a weather file.
    External(ExternalWeatherConfig),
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
            Self::Text { .. } | Self::Bytes { .. } | Self::External(_) => None,
        }
    }

    /// Whether this input is the file-free external weather form.
    #[must_use]
    pub fn is_external(&self) -> bool {
        matches!(self, Self::External(_))
    }

    /// The external-weather configuration when this input is external.
    #[must_use]
    pub fn external_config(&self) -> Option<&ExternalWeatherConfig> {
        match self {
            Self::External(config) => Some(config),
            Self::Path(_) | Self::Text { .. } | Self::Bytes { .. } => None,
        }
    }

    /// The input's content as UTF-8 text (a byte source must be UTF-8:
    /// every weather format is text).
    ///
    /// # Errors
    ///
    /// [`HaresError::Io`] when a path cannot be read, bytes are not UTF-8, or
    /// the input is the file-free external weather form, which carries no
    /// document text.
    pub fn read_text(&self) -> Result<String, HaresError> {
        match self {
            Self::Path(path) => std::fs::read_to_string(path).map_err(|err| {
                HaresError::Io(format!("'{}' could not be read: {err}", path.display()))
            }),
            Self::Text { content, .. } => Ok(content.to_string()),
            Self::Bytes { content, .. } => String::from_utf8(content.to_vec()).map_err(|err| {
                HaresError::Io(format!("the weather input is not valid UTF-8: {err}"))
            }),
            Self::External(_) => Err(HaresError::Io(
                "external weather carries no weather document text: its values are \
                 supplied per step as WeatherTick"
                    .to_string(),
            )),
        }
    }

    pub(crate) fn identity(&self) -> WeatherCacheKey {
        match self {
            Self::Path(path) => WeatherCacheKey::File(SourceIdentity::Path(path.clone()), None),
            Self::Text { content, format } => WeatherCacheKey::File(
                SourceIdentity::Content(content_digest(content.as_bytes())),
                Some(*format),
            ),
            Self::Bytes { content, format } => WeatherCacheKey::File(
                SourceIdentity::Content(content_digest(content)),
                Some(*format),
            ),
            Self::External(config) => {
                let bytes = serde_json::to_vec(config).unwrap_or_default();
                WeatherCacheKey::External(content_digest(&bytes))
            }
        }
    }
}

/// The parse cache's weather identity: a document source's identity and
/// format, or the digest of an external weather configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum WeatherCacheKey {
    File(SourceIdentity, Option<WeatherFormat>),
    External(u64),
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

    /// A conservative estimate of every byte this parsed HPXML handle
    /// retains: the shared building (typed fields, collections, strings and
    /// raw XML tree) and its source content. Arithmetic saturates at
    /// `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        crate::memory::add(
            std::mem::size_of::<Self>(),
            crate::memory::add(
                self.building.estimated_memory_bytes(),
                input_source_estimated_bytes(&self.source),
            ),
        )
    }
}

/// One weather input, parsed once and shared by reference: either a weather
/// document (resampled grids and surface-independent forcing cached on the
/// handle, with bounded strong retention and single-flight builds) or the
/// file-free external weather configuration (per-step ticks supplied at
/// stepping time). The handle is the weather input's identity, so its caches
/// live and die with it: a dropped handle drops its caches, and a re-parse of
/// a changed file is a new handle with its own.
#[derive(Debug)]
pub struct ParsedWeather {
    kind: ParsedWeatherKind,
    source: WeatherInput,
    /// The weather input's record (the bytes read and their SHA-256) and
    /// the resolved format, computed once from the parse's own read. A
    /// handle built from an already-parsed series carries none, because
    /// no file was read to build it.
    provenance: Option<(InputRecord, WeatherFormat)>,
}

#[derive(Debug)]
enum ParsedWeatherKind {
    File(Box<FileWeather>),
    External(Box<ExternalParsedWeather>),
}

#[derive(Debug)]
struct FileWeather {
    series: Arc<WeatherTimeSeries>,
    /// The resolved grids per time grid, first-hour rule, start and
    /// weather-year rule: the key holds all four (they choose the
    /// records the run's steps read), so blueprints on one grid share
    /// one copy. The four most recently used grids stay resident.
    resampled_grids: BoundedSingleFlightCache<ResampleKey, ResampledWeather>,
    /// The explicit eager escape hatch's materialized series, bounded by
    /// capacity and a 64 MiB strong-retention budget. A grid over budget
    /// fails before insertion.
    resampled_eager: BoundedSingleFlightCache<ResampleKey, Arc<WeatherTimeSeries>>,
    forcing: ForcingCache,
    /// The lazy forcing grids for horizons whose eager table estimate exceeds
    /// the 32 MiB limit, shared across dwellings on the same grid.
    forcing_blocks: BoundedSingleFlightCache<ForcingKey, LazyForcingBlocks>,
    /// Full-year monthly mean dry-bulb temperatures (°C), computed on first
    /// demand and shared lock-free across every dwelling built from this
    /// handle.
    monthly_avg_dry_bulb_c: OnceLock<Option<[f64; 12]>>,
}

#[derive(Debug)]
struct ExternalParsedWeather {
    config: ExternalWeatherConfig,
    meta: WeatherMeta,
    monthly_avg_dry_bulb_c: OnceLock<[f64; 12]>,
}

impl FileWeather {
    fn new(series: Arc<WeatherTimeSeries>) -> Self {
        Self {
            series,
            resampled_grids: resampled_grid_cache(),
            resampled_eager: resampled_eager_cache(),
            forcing: ForcingCache::default(),
            forcing_blocks: forcing_blocks_cache(),
            monthly_avg_dry_bulb_c: OnceLock::new(),
        }
    }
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

fn resampled_grid_cache() -> BoundedSingleFlightCache<ResampleKey, ResampledWeather> {
    BoundedSingleFlightCache::new(
        CacheConfig {
            max_entries: RESAMPLED_STRONG_CAPACITY,
            max_bytes: None,
            prune_interval: 64,
        },
        |_| 0,
    )
}

fn eager_series_weight(series: &Arc<WeatherTimeSeries>) -> usize {
    series.estimated_memory_bytes().unwrap_or(usize::MAX)
}

fn resampled_eager_cache() -> BoundedSingleFlightCache<ResampleKey, Arc<WeatherTimeSeries>> {
    BoundedSingleFlightCache::new(
        CacheConfig {
            max_entries: RESAMPLED_STRONG_CAPACITY,
            max_bytes: Some(crate::weather::WEATHER_EAGER_LIMIT_BYTES),
            prune_interval: 64,
        },
        eager_series_weight,
    )
}

impl ParsedWeather {
    /// Parse the weather input: a weather document from a path or memory, or
    /// the file-free external weather configuration.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the input cannot be read or parsed, or an external
    /// configuration fails physical validation.
    pub fn parse(source: &WeatherInput) -> Result<Self, HaresError> {
        if let WeatherInput::External(config) = source {
            config
                .validate()
                .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
            let bytes: Arc<[u8]> = serde_json::to_vec(config)
                .map_err(|err| HaresError::Io(format!("external weather config: {err}")))?
                .into();
            let record = InputRecord {
                sha256: sha2::Sha256::digest(bytes.as_ref()).into(),
                source: InputRecordSource::Bytes(Arc::clone(&bytes)),
            };
            return Ok(Self {
                kind: ParsedWeatherKind::External(Box::new(ExternalParsedWeather {
                    config: config.clone(),
                    meta: config.weather_meta(),
                    monthly_avg_dry_bulb_c: OnceLock::new(),
                })),
                source: source.clone(),
                provenance: Some((record, WeatherFormat::External)),
            });
        }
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
            WeatherInput::External(_) => unreachable!("handled above"),
        };
        Ok(Self {
            kind: ParsedWeatherKind::File(Box::new(FileWeather::new(Arc::new(series)))),
            source: source.clone(),
            provenance,
        })
    }

    /// A handle over an already-parsed series: the synthetic dwelling's
    /// constructor family, whose weather is built in code, not parsed.
    #[must_use]
    pub fn from_series(series: WeatherTimeSeries) -> Self {
        Self {
            kind: ParsedWeatherKind::File(Box::new(FileWeather::new(Arc::new(series)))),
            source: WeatherInput::Path(PathBuf::new()),
            provenance: None,
        }
    }

    /// Whether this handle is the file-free external weather form.
    #[must_use]
    pub fn is_external(&self) -> bool {
        matches!(self.kind, ParsedWeatherKind::External(_))
    }

    /// The external weather configuration, when this handle is external.
    #[must_use]
    pub fn external_config(&self) -> Option<&ExternalWeatherConfig> {
        match &self.kind {
            ParsedWeatherKind::External(external) => Some(&external.config),
            ParsedWeatherKind::File(_) => None,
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

    /// The parsed series at the file's own step, shared by reference, or
    /// `None` for an external-weather handle, which carries no series.
    #[must_use]
    pub fn series(&self) -> Option<Arc<WeatherTimeSeries>> {
        match &self.kind {
            ParsedWeatherKind::File(file) => Some(Arc::clone(&file.series)),
            ParsedWeatherKind::External(_) => None,
        }
    }

    /// The weather metadata: the file header for a document, or the site's
    /// synthesized metadata for external weather.
    #[must_use]
    pub fn meta(&self) -> &WeatherMeta {
        match &self.kind {
            ParsedWeatherKind::File(file) => &file.series.meta,
            ParsedWeatherKind::External(external) => &external.meta,
        }
    }

    /// Monthly mean dry-bulb temperatures `[C]`, computed at most once per
    /// weather handle and memoized for subsequent dwellings sharing it. File
    /// weather returns `None` when the source series does not cover all twelve
    /// calendar months; external weather synthesizes the months from its
    /// annual climate summary.
    #[must_use]
    pub fn monthly_avg_dry_bulb_c(&self) -> Option<[f64; 12]> {
        match &self.kind {
            ParsedWeatherKind::File(file) => *file
                .monthly_avg_dry_bulb_c
                .get_or_init(|| file.series.monthly_avg_dry_bulb_c()),
            ParsedWeatherKind::External(external) => {
                Some(*external.monthly_avg_dry_bulb_c.get_or_init(|| {
                    external
                        .config
                        .climate
                        .monthly_avg_dry_bulb_c(external.config.site_location.latitude_deg)
                }))
            }
        }
    }

    fn file(&self) -> Result<&FileWeather, HaresError> {
        match &self.kind {
            ParsedWeatherKind::File(file) => Ok(file),
            ParsedWeatherKind::External(_) => Err(HaresError::Io(
                "external weather has no weather file grid: step an external-weather \
                 dwelling with WeatherTick values instead"
                    .to_string(),
            )),
        }
    }

    /// The resolved grid for one time grid, shared across every blueprint and
    /// dwelling built from this handle. Hourly-to-sub-hour layouts stay lazy;
    /// same-step and downsample layouts materialize.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the resample fails or the handle is external.
    pub fn resampled_grid(
        &self,
        step_secs: u32,
        first_hour: crate::weather::FirstHour,
        start: chrono::NaiveDateTime,
        weather_year: crate::weather::WeatherYear,
    ) -> Result<Arc<ResampledWeather>, HaresError> {
        let file = self.file()?;
        let key = (step_secs, first_hour, start, weather_year);
        file.resampled_grids.get_or_build(&key, || {
            ResampledWeather::resample(
                Arc::clone(&file.series),
                step_secs,
                first_hour,
                start,
                weather_year,
            )
            .map_err(|err| HaresError::Io(format!("weather resample failed: {err}")))
        })
    }

    /// The series resolved to the run's step, cached on the handle: this is
    /// the explicit eager escape hatch and enforces the 64 MiB eager limit.
    /// Blueprints should request [`Self::resampled_grid`] so hourly-to-sub-hour
    /// layouts stay lazy.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the resample fails, the eager grid exceeds the
    /// limit, or the handle is external.
    pub fn resampled(
        &self,
        step_secs: u32,
        first_hour: crate::weather::FirstHour,
        start: chrono::NaiveDateTime,
        weather_year: crate::weather::WeatherYear,
    ) -> Result<Arc<WeatherTimeSeries>, HaresError> {
        let file = self.file()?;
        let key = (step_secs, first_hour, start, weather_year);
        let holder = file.resampled_eager.get_or_build(&key, || {
            let grid = self.resampled_grid(step_secs, first_hour, start, weather_year)?;
            grid.materialize()
                .map_err(|err| HaresError::Io(format!("weather resample failed: {err}")))
        })?;
        Ok(Arc::clone(holder.as_ref()))
    }

    /// Where the input came from: the identity the shared-parse cache keys
    /// on, and the provenance record's seed.
    #[must_use]
    pub fn record(&self) -> &WeatherInput {
        &self.source
    }

    /// The surface-independent forcing table for one time grid, resolved
    /// once per grid key and cached on the handle: every dwelling built
    /// from this handle on that grid reads the same table through its own
    /// `Arc`.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the table's build fails or the handle is external.
    pub fn forcing_table(
        &self,
        key: &ForcingKey,
        build: impl FnOnce() -> Result<ForcingTable, HaresError>,
    ) -> Result<Arc<ForcingTable>, HaresError> {
        let file = self.file()?;
        file.forcing.get_or_build(key, build)
    }

    /// The bounded lazy forcing grid for one `key`, built once per key and
    /// shared across every dwelling built from this handle on that grid.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the grid cannot be constructed or the handle is
    /// external.
    pub fn forcing_blocks(
        &self,
        key: &ForcingKey,
        build: impl FnOnce() -> Result<LazyForcingBlocks, HaresError>,
    ) -> Result<Arc<LazyForcingBlocks>, HaresError> {
        let file = self.file()?;
        file.forcing_blocks.get_or_build(key, build)
    }

    /// A conservative estimate of every byte this parsed weather handle
    /// retains: the source series, cached resampled grids and forcing
    /// tables, metadata strings, and provenance. Arithmetic saturates at
    /// `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory_bytes_impl(false)
    }

    /// The handle and cache-container estimate without any cached weather
    /// series, resampled grids, or forcing values. Fleet accounting adds
    /// each cached value by `Arc` identity, including values blueprints and
    /// dwellings retain after cache eviction.
    #[doc(hidden)]
    #[must_use]
    pub fn estimated_memory_bytes_for_fleet(&self) -> usize {
        self.estimated_memory_bytes_impl(true)
    }

    /// The strongly retained resampled grids for pointer-deduplicated fleet
    /// accounting.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_resampled_grids(&self) -> Vec<Arc<ResampledWeather>> {
        match &self.kind {
            ParsedWeatherKind::File(file) => file.resampled_grids.retained_values(),
            ParsedWeatherKind::External(_) => Vec::new(),
        }
    }

    /// The strongly retained eager materialized series for
    /// pointer-deduplicated fleet accounting.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_eager_series(&self) -> Vec<Arc<WeatherTimeSeries>> {
        match &self.kind {
            ParsedWeatherKind::File(file) => file
                .resampled_eager
                .retained_values()
                .into_iter()
                .map(|series| Arc::clone(series.as_ref()))
                .collect(),
            ParsedWeatherKind::External(_) => Vec::new(),
        }
    }

    /// The strongly retained forcing tables for pointer-deduplicated fleet
    /// accounting. Their bytes are already included in this handle's estimate.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_forcing_tables(&self) -> Vec<Arc<ForcingTable>> {
        match &self.kind {
            ParsedWeatherKind::File(file) => file.forcing.cache.retained_values(),
            ParsedWeatherKind::External(_) => Vec::new(),
        }
    }

    /// The strongly retained lazy forcing grids for pointer-deduplicated fleet
    /// accounting. Their bytes are already included in this handle's estimate.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_forcing_blocks(&self) -> Vec<Arc<LazyForcingBlocks>> {
        match &self.kind {
            ParsedWeatherKind::File(file) => file.forcing_blocks.retained_values(),
            ParsedWeatherKind::External(_) => Vec::new(),
        }
    }

    fn estimated_memory_bytes_impl(&self, exclude_cached_values: bool) -> usize {
        use crate::memory::add;
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, weather_input_estimated_bytes(&self.source));
        if let Some((record, _)) = &self.provenance {
            bytes = add(
                bytes,
                if exclude_cached_values {
                    match &self.kind {
                        ParsedWeatherKind::File(_) => {
                            record.estimated_memory_bytes_excluding_shared_source()
                        }
                        // External weather's serialized provenance bytes are
                        // not present in its source configuration; charge
                        // them once through this handle.
                        ParsedWeatherKind::External(_) => record.estimated_memory_bytes(),
                    }
                } else {
                    record.estimated_memory_bytes()
                },
            );
        }
        match &self.kind {
            ParsedWeatherKind::File(file) => {
                bytes = add(bytes, std::mem::size_of::<FileWeather>());
                if !exclude_cached_values {
                    bytes = add(bytes, file.series.estimated_retained_memory_bytes());
                }
                bytes = if exclude_cached_values {
                    add(bytes, file.resampled_grids.retained_container_bytes())
                } else {
                    add(
                        bytes,
                        file.resampled_grids
                            .retained_bytes(ResampledWeather::estimated_memory_bytes),
                    )
                };
                bytes = if exclude_cached_values {
                    add(bytes, file.resampled_eager.retained_container_bytes())
                } else {
                    add(
                        bytes,
                        file.resampled_eager
                            .retained_bytes(|series| series.estimated_retained_memory_bytes()),
                    )
                };
                bytes = if exclude_cached_values {
                    add(bytes, file.forcing.cache.retained_container_bytes())
                } else {
                    add(bytes, file.forcing.estimated_retained_bytes())
                };
                bytes = if exclude_cached_values {
                    add(bytes, file.forcing_blocks.retained_container_bytes())
                } else {
                    add(
                        bytes,
                        file.forcing_blocks
                            .retained_bytes(LazyForcingBlocks::estimated_memory_bytes),
                    )
                };
            }
            ParsedWeatherKind::External(external) => {
                bytes = add(bytes, std::mem::size_of::<ExternalParsedWeather>());
                bytes = add(bytes, std::mem::size_of::<ExternalWeatherConfig>());
                bytes = add(bytes, weather_meta_estimated_bytes(&external.meta));
            }
        }
        bytes
    }
}

/// The lazy forcing grid cache: bounded by capacity and the shared 32 MiB
/// strong-retention budget. A lazy grid's weight is its four block slots of
/// at most 900 forcing rows.
fn forcing_blocks_cache() -> BoundedSingleFlightCache<ForcingKey, LazyForcingBlocks> {
    BoundedSingleFlightCache::new(
        CacheConfig {
            max_entries: 4,
            max_bytes: Some(crate::forcing::FORCING_EAGER_LIMIT_BYTES),
            prune_interval: 64,
        },
        |blocks: &LazyForcingBlocks| {
            blocks.max_retained_rows() * std::mem::size_of::<crate::forcing::ForcingRow>()
        },
    )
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

/// The bounded single-flight cache of forcing tables on one
/// [`ParsedWeather`] handle: one build per key however many concurrent
/// callers request it, and at most [`FORCING_STRONG_CAPACITY`] tables or
/// 32 MiB of table payload retained strongly. A table no dwelling holds
/// and that has fallen out of the retained set is freed even before its
/// dead weak entry is pruned.
#[derive(Debug)]
struct ForcingCache {
    cache: BoundedSingleFlightCache<ForcingKey, ForcingTable>,
}

impl Default for ForcingCache {
    fn default() -> Self {
        Self {
            cache: BoundedSingleFlightCache::new(
                CacheConfig {
                    max_entries: FORCING_STRONG_CAPACITY,
                    max_bytes: Some(crate::forcing::FORCING_EAGER_LIMIT_BYTES),
                    prune_interval: FORCING_WEAK_PRUNE_INTERVAL,
                },
                |table| table.size_bytes(),
            ),
        }
    }
}

impl ForcingCache {
    fn estimated_retained_bytes(&self) -> usize {
        self.cache
            .retained_bytes(ForcingTable::estimated_memory_bytes)
    }

    fn get_or_build(
        &self,
        key: &ForcingKey,
        build: impl FnOnce() -> Result<ForcingTable, HaresError>,
    ) -> Result<Arc<ForcingTable>, HaresError> {
        self.cache.get_or_build(key, || {
            let table = build()?;
            crate::forcing::FORCING_COMPUTATIONS.fetch_add(1, Ordering::Relaxed);
            Ok(table)
        })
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
        WeatherFormat::External => Err(crate::weather::WeatherError::Validation(
            "external weather cannot be parsed from document content".to_string(),
        )),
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
        WeatherInput::External(config) => {
            config
                .validate()
                .map_err(|err| HaresError::Io(format!("weather header read failed: {err}")))?;
            Ok(config.weather_meta())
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
            timezone_source: crate::WeatherTimezoneSource::Placeholder,
        }),
        WeatherFormat::External => Err(crate::weather::WeatherError::Validation(
            "external weather has no weather document text".to_string(),
        )),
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
#[derive(Debug)]
pub struct SiteMetaCache {
    sites: SingleFlightCache<SourceIdentity, crate::hpxml::Site>,
    weather: SingleFlightCache<WeatherCacheKey, WeatherMeta>,
}

impl Default for SiteMetaCache {
    fn default() -> Self {
        Self {
            sites: SingleFlightCache::strong(),
            weather: SingleFlightCache::strong(),
        }
    }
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
            .get_or_build(&source.identity(), || read_site_input(source))
    }

    /// The home's weather header, read once per unique input.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the input cannot be read or its header parsed.
    pub fn weather_meta(&self, input: &WeatherInput) -> Result<Arc<WeatherMeta>, HaresError> {
        // Validate before lookup: serde_json encodes a non-finite optional
        // float as null, so an invalid external config can share its key
        // with a cached valid twin and would otherwise skip validation.
        if let WeatherInput::External(config) = input {
            config
                .validate()
                .map_err(|err| HaresError::Io(format!("weather header read failed: {err}")))?;
        }
        self.weather
            .get_or_build(&input.identity(), || read_weather_meta_input(input))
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

    /// A conservative estimate of every byte this parsed schedule handle
    /// retains: the shared schedule series, its source content, and any
    /// generated profiles. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::add;
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.schedule.estimated_memory_bytes());
        if let Some(source) = &self.source {
            bytes = add(bytes, input_source_estimated_bytes(source));
        }
        if let Some(profiles) = &self.generated_profiles {
            bytes = add(bytes, profiles.estimated_memory_bytes());
        }
        bytes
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

    /// A conservative estimate of every byte this parsed defaults handle
    /// retains: the store, schedule profiles, source identity, and retained
    /// profile bytes. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::add;
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.store.estimated_memory_bytes());
        bytes = add(bytes, self.profiles.estimated_memory_bytes());
        bytes = add(bytes, defaults_source_estimated_bytes(&self.source));
        bytes = add(bytes, self.profiles_bytes.len());
        bytes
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
#[derive(Debug)]
pub struct ParsedInputsCache {
    weather: SingleFlightCache<WeatherCacheKey, ParsedWeather>,
    defaults: SingleFlightCache<DefaultsIdentity, ParsedDefaults>,
    hpxml: SingleFlightCache<SourceIdentity, ParsedHpxml>,
    schedules: SingleFlightCache<ScheduleCacheKey, ParsedSchedule>,
}

impl Default for ParsedInputsCache {
    fn default() -> Self {
        Self {
            weather: SingleFlightCache::strong(),
            defaults: SingleFlightCache::strong(),
            hpxml: SingleFlightCache::strong(),
            schedules: SingleFlightCache::strong(),
        }
    }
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

    /// Every weather handle currently retained by this construction cache.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_weather(&self) -> Vec<Arc<ParsedWeather>> {
        self.weather.retained_values()
    }

    /// Every defaults handle currently retained by this construction cache.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_defaults(&self) -> Vec<Arc<ParsedDefaults>> {
        self.defaults.retained_values()
    }

    /// Every HPXML handle currently retained by this construction cache.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_hpxml(&self) -> Vec<Arc<ParsedHpxml>> {
        self.hpxml.retained_values()
    }

    /// Every schedule handle currently retained by this construction cache.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_schedules(&self) -> Vec<Arc<ParsedSchedule>> {
        self.schedules.retained_values()
    }

    /// The handles published to this strong cache since `cursor` last
    /// advanced, so a resident build can reconcile each retained handle once
    /// instead of rescanning the whole cache after every failed wave.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_since(&self, cursor: &mut ParsedInputsCacheCursor) -> ParsedInputsDelta {
        ParsedInputsDelta {
            weather: self.weather.retained_values_since(&mut cursor.weather),
            defaults: self.defaults.retained_values_since(&mut cursor.defaults),
            hpxml: self.hpxml.retained_values_since(&mut cursor.hpxml),
            schedules: self.schedules.retained_values_since(&mut cursor.schedules),
        }
    }

    /// The weather handle for `weather`, parsed once per unique input.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the weather file fails to parse.
    pub fn parsed_weather(&self, weather: &WeatherInput) -> Result<Arc<ParsedWeather>, HaresError> {
        // Validate before lookup: serde_json encodes a non-finite optional
        // float as null, so an invalid external config can share its key
        // with a cached valid twin and would otherwise skip validation.
        if let WeatherInput::External(config) = weather {
            config
                .validate()
                .map_err(|err| HaresError::Io(format!("weather parse failed: {err}")))?;
        }
        self.weather
            .get_or_build(&weather.identity(), || ParsedWeather::parse(weather))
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
            .get_or_build(&defaults.identity(), || ParsedDefaults::parse(defaults))
    }

    /// The HPXML handle for `hpxml`, parsed once per unique document.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the document fails to parse.
    pub fn parsed_hpxml(&self, hpxml: &InputSource) -> Result<Arc<ParsedHpxml>, HaresError> {
        self.hpxml
            .get_or_build(&hpxml.identity(), || ParsedHpxml::parse(hpxml))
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
        self.schedules.get_or_build(&key, || {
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

/// A cursor into [`ParsedInputsCache`]'s strong publications: each accepted
/// delta advances its four publication generations.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ParsedInputsCacheCursor {
    weather: u64,
    defaults: u64,
    hpxml: u64,
    schedules: u64,
}

/// The newly retained handles a [`ParsedInputsCache`] published since a
/// [`ParsedInputsCacheCursor`] was last accepted.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ParsedInputsDelta {
    pub weather: Vec<Arc<ParsedWeather>>,
    pub defaults: Vec<Arc<ParsedDefaults>>,
    pub hpxml: Vec<Arc<ParsedHpxml>>,
    pub schedules: Vec<Arc<ParsedSchedule>>,
}

impl ParsedInputsDelta {
    /// Whether the cache published no handle since the cursor.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.weather.is_empty()
            && self.defaults.is_empty()
            && self.hpxml.is_empty()
            && self.schedules.is_empty()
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

    /// A conservative estimate of the shared memory owned by this parsed
    /// input set: every handle's retained parse, the zone manifest when
    /// present, resolved metadata and input records. Arithmetic saturates at
    /// `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, option_string_bytes, shared_string_bytes, string_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.hpxml.estimated_memory_bytes());
        bytes = add(bytes, self.weather.estimated_memory_bytes());
        bytes = add(bytes, self.schedule.estimated_memory_bytes());
        bytes = add(bytes, self.defaults.estimated_memory_bytes());
        bytes = add(bytes, option_string_bytes(&self.effective_climate_zone));
        if let Some(manifest) = &self.zone_manifest {
            bytes = add(bytes, manifest.estimated_memory_bytes());
        }
        if let Some(records) = &self.records {
            bytes = add(bytes, records.estimated_memory_bytes());
        }
        if let Some(warning) = &self.climate_zone_warning {
            bytes = add(bytes, std::mem::size_of::<hares_types::Warning>());
            bytes = add(bytes, string_bytes(&warning.message));
            bytes = add(bytes, shared_string_bytes(&warning.source));
        }
        bytes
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

    /// Header-only reads classify pressure and timezone provenance exactly as
    /// their full parsers do, whether the fleet alignment pre-pass reads a
    /// path or in-memory content.
    #[test]
    fn weather_header_reads_preserve_source_provenance() {
        let cases = [
            (
                "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw",
                WeatherFormat::Epw,
                crate::PressureSource::Explicit,
                crate::WeatherTimezoneSource::Explicit,
            ),
            (
                "data/examples/703165TY.csv",
                WeatherFormat::Tmy3,
                crate::PressureSource::Explicit,
                crate::WeatherTimezoneSource::Explicit,
            ),
            (
                "tests/fixtures/weather/psm3_15min_2019.csv",
                WeatherFormat::Psm3,
                crate::PressureSource::Explicit,
                crate::WeatherTimezoneSource::Explicit,
            ),
            (
                "tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv",
                WeatherFormat::ResStockCsv,
                crate::PressureSource::ElevationDerived,
                crate::WeatherTimezoneSource::Placeholder,
            ),
        ];
        for (relative, format, expected_pressure, expected_timezone) in cases {
            let path = repo_root().join(relative);
            let from_path = read_weather_meta_input(&WeatherInput::Path(path.clone()))
                .unwrap_or_else(|err| panic!("{relative} path header must parse: {err}"));
            assert_eq!(
                from_path.pressure_source, expected_pressure,
                "{relative} path"
            );
            assert_eq!(
                from_path.timezone_source, expected_timezone,
                "{relative} path"
            );

            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("{relative} must be readable: {err}"));
            let from_text = read_weather_meta_input(&WeatherInput::Text {
                content: content.into(),
                format,
            })
            .unwrap_or_else(|err| panic!("{relative} text header must parse: {err}"));
            assert_eq!(
                from_text.pressure_source, expected_pressure,
                "{relative} text"
            );
            assert_eq!(
                from_text.timezone_source, expected_timezone,
                "{relative} text"
            );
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

    /// A cached valid external config cannot let an invalid non-finite
    /// optional twin bypass validation through a colliding serde_json key:
    /// external configs are validated before the cache lookup.
    #[test]
    fn external_cache_validates_before_lookup_so_invalid_twin_is_rejected() {
        use crate::external_weather::{AnnualClimateSummary, WeatherTick};
        use crate::site_location::{FieldSource, SiteLocation};

        let site = SiteLocation {
            latitude_deg: 39.74,
            longitude_deg: -104.99,
            elevation_m: 1609.0,
            utc_offset_h: -7.0,
            latitude_source: FieldSource::CallerOverride,
            longitude_source: FieldSource::CallerOverride,
            elevation_source: FieldSource::CallerOverride,
            utc_offset_source: FieldSource::CallerOverride,
        };
        let tick = WeatherTick::new(1, 5.0, 0.5, 100.0, 50.0, 20.0, 1.0);
        let valid = ExternalWeatherConfig::new(site, AnnualClimateSummary::new(10.0, 12.0, 3.0))
            .with_initial_weather(tick);
        let invalid = valid
            .clone()
            .with_initial_weather(tick.with_pressure_kpa(f64::NAN));
        assert!(invalid.validate().is_err(), "NaN pressure is invalid");

        let cache = ParsedInputsCache::new();
        cache
            .parsed_weather(&WeatherInput::External(valid.clone()))
            .expect("the valid twin parses");
        assert!(
            cache
                .parsed_weather(&WeatherInput::External(invalid.clone()))
                .is_err(),
            "an invalid external config must be rejected even when its \
             serde_json encoding collides with a cached valid config"
        );

        let meta_cache = SiteMetaCache::new();
        meta_cache
            .weather_meta(&WeatherInput::External(valid))
            .expect("the valid twin header reads");
        assert!(
            meta_cache
                .weather_meta(&WeatherInput::External(invalid))
                .is_err(),
            "an invalid external config header must be rejected even when \
             its serde_json encoding collides with a cached valid config"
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
            repo_root().join("data/examples/USA_CO_Denver.epw"),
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
    /// The explicit eager escape hatch fails closed above 64 MiB without
    /// retaining the over-budget grid, while the internal lazy grid for the
    /// same key still resolves and shares.
    #[test]
    fn eager_resample_over_budget_fails_closed_and_leaves_the_lazy_grid() {
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.epw"),
        ))
        .expect("the weather parses");
        let start = NaiveDateTime::parse_from_str("2023-01-01 00:00:00", "%Y-%m-%d %H:%M:%S")
            .expect("the start parses");
        let first_hour = crate::weather::FirstHour::Hour24;
        let typical = crate::weather::WeatherYear::Typical;

        for _ in 0..2 {
            let err = weather
                .resampled(1, first_hour, start, typical)
                .expect_err("a full-year 1 s eager grid exceeds 64 MiB");
            assert!(
                err.to_string().contains("64 MiB"),
                "the error names the eager limit: {err}"
            );
        }
        let grid = weather
            .resampled_grid(1, first_hour, start, typical)
            .expect("the internal grid stays lazy");
        assert!(grid.is_hourly_blocks());
        assert_eq!(
            grid.len(),
            weather.series().expect("file weather").len() * 3600
        );
        assert!(
            grid.estimated_materialized_bytes()
                .is_some_and(|bytes| bytes > crate::weather::WEATHER_EAGER_LIMIT_BYTES),
            "the same grid's eager estimate exceeds the limit"
        );
        let again = weather
            .resampled_grid(1, first_hour, start, typical)
            .expect("the grid cache hits");
        assert!(Arc::ptr_eq(&grid, &again));
    }

    /// A request at the file's own step shares the source series by
    /// pointer instead of deep-cloning it, and an invalid request fails
    /// closed with the same error the full resample gives.
    #[test]
    fn resampled_same_step_shares_the_source_series_and_fails_closed() {
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.epw"),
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
            Arc::ptr_eq(&weather.series().expect("file weather"), &same_step),
            "a request at the file's own step shares the source series"
        );

        // A zero step fails closed with the full resample's own error.
        let direct = weather
            .series()
            .expect("file weather")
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
            no_stamps.series().expect("file weather").stamps.is_empty(),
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

        let handle = handle.series().expect("file weather");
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
            3,
            "the schedule covers the new span (3 h fewer in compact hourly rows)"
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

    #[test]
    fn weather_cache_estimates_count_conservative_retained_memory() {
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.epw"),
        ))
        .expect("the weather parses");
        let source = weather.series().expect("file weather carries a series");
        let start = DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00")
            .expect("a valid fixture start");

        let mut eager_series = (*source).clone();
        eager_series.dry_bulb_c.reserve(4096);
        let eager_series = Arc::new(eager_series);
        let eager = resampled_eager_cache();
        eager
            .get_or_build(
                &(
                    3600,
                    crate::weather::FirstHour::default(),
                    start.naive_local(),
                    crate::weather::WeatherYear::Typical,
                ),
                || Ok::<Arc<WeatherTimeSeries>, ()>(Arc::clone(&eager_series)),
            )
            .expect("the eager weather entry builds");
        assert!(
            eager.retained_bytes(|series| series.estimated_retained_memory_bytes())
                >= eager_series.estimated_retained_memory_bytes(),
            "the eager cache must charge owned weather-column capacity"
        );

        let row = crate::forcing::ForcingRow {
            humidity_ratio: 0.0,
            wet_bulb_c: 0.0,
            enthalpy_j_kg: 0.0,
            day_of_year: 1,
            weather_row_idx: 0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 0.0,
            mains_temp_c: 0.0,
            #[cfg(feature = "observe")]
            raw_day_of_year: 1,
            #[cfg(feature = "observe")]
            utc_day_of_year: 1,
        };
        let mut rows = Vec::with_capacity(4096);
        rows.push(row);
        let forcing = ForcingCache::default();
        let table = forcing
            .get_or_build(&forcing_key_marker(100), || {
                Ok::<ForcingTable, HaresError>(ForcingTable::from_rows(rows))
            })
            .expect("the forcing table builds");
        assert!(
            forcing.estimated_retained_bytes() >= table.estimated_memory_bytes(),
            "the forcing cache must charge owned row capacity"
        );

        let resampled = ResampledWeather::resample(
            Arc::clone(&source),
            900,
            crate::weather::FirstHour::default(),
            start.naive_local(),
            crate::weather::WeatherYear::Typical,
        )
        .expect("the lazy weather grid resolves");
        let blocks = LazyForcingBlocks::new(crate::forcing::ForcingGridSpec {
            weather: Arc::new(resampled),
            weather_meta: source.meta.clone(),
            addressing: crate::weather::WeatherAddressing::new(
                &source,
                crate::weather::WeatherYear::Typical,
            )
            .expect("the source weather addresses"),
            layout: crate::weather::RecordLayout::new(3600, 900)
                .expect("the sub-hourly layout is valid"),
            step_secs: 900,
            start_time: start,
            skip_feb29: false,
            feb29_midnights: Vec::new(),
            horizon_steps: 96,
            mains_t_annual_avg_c: 10.0,
            mains_dt_annual_range_c: 10.0,
            site_pressure_override_kpa: None,
        });
        let forcing_blocks = forcing_blocks_cache();
        let blocks = forcing_blocks
            .get_or_build(&forcing_key_marker(101), || {
                Ok::<LazyForcingBlocks, HaresError>(blocks)
            })
            .expect("the lazy forcing grid builds");
        assert!(
            forcing_blocks.retained_bytes(LazyForcingBlocks::estimated_memory_bytes)
                >= blocks.estimated_memory_bytes(),
            "the lazy forcing cache must charge its pinned weather and metadata"
        );
    }

    /// The forcing cache's strong retention is bounded by the 32 MiB total
    /// byte budget: two 17 MiB tables leave the newest retained, and a single
    /// over-budget table is returned without being pinned.
    #[test]
    fn forcing_cache_bounds_strong_retention_by_total_bytes() {
        let _counter_guard = crate::forcing::FORCING_TEST_EXCLUSIVITY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let weather = ParsedWeather::parse(&WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.epw"),
        ))
        .expect("the weather parses");
        let row = crate::forcing::ForcingRow {
            humidity_ratio: 0.0,
            wet_bulb_c: 0.0,
            enthalpy_j_kg: 0.0,
            day_of_year: 1,
            weather_row_idx: 0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 0.0,
            mains_temp_c: 0.0,
            #[cfg(feature = "observe")]
            raw_day_of_year: 1,
            #[cfg(feature = "observe")]
            utc_day_of_year: 1,
        };
        let row_bytes = std::mem::size_of::<crate::forcing::ForcingRow>();
        let half_budget_rows = (17 * 1024 * 1024) / row_bytes;
        let over_budget_rows = (34 * 1024 * 1024) / row_bytes;
        let before = crate::forcing::FORCING_TABLES_LIVE.load(Ordering::Relaxed);

        for marker in [101u32, 102] {
            let key = forcing_key_marker(marker);
            let table = weather
                .forcing_table(&key, || {
                    Ok(ForcingTable::from_rows(vec![row; half_budget_rows]))
                })
                .expect("the 17 MiB table builds");
            assert!(
                table.size_bytes() <= crate::forcing::FORCING_EAGER_LIMIT_BYTES,
                "one 17 MiB table fits the per-table limit"
            );
            drop(table);
        }
        assert_eq!(
            crate::forcing::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before,
            1,
            "the total byte budget retains only the newest 17 MiB table"
        );

        let over_key = forcing_key_marker(103);
        let over_table = weather
            .forcing_table(&over_key, || {
                Ok(ForcingTable::from_rows(vec![row; over_budget_rows]))
            })
            .expect("the over-budget table is returned to its caller");
        assert!(
            over_table.size_bytes() > crate::forcing::FORCING_EAGER_LIMIT_BYTES,
            "the fixture table is over 32 MiB"
        );
        drop(over_table);
        assert_eq!(
            crate::forcing::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before,
            1,
            "an over-budget table is never retained strongly"
        );
        drop(weather);
        assert_eq!(
            crate::forcing::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before,
            0,
            "dropping the handle releases every retained table"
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
    /// An external-weather handle exposes its configuration and synthesized
    /// site metadata, carries no file series or resample/forcing grid, and
    /// fails the file-only accessors with a typed I/O error.
    #[test]
    fn external_parsed_weather_accessor_contract() {
        use crate::external_weather::AnnualClimateSummary;
        use crate::site_location::{FieldSource, SiteLocation};
        use chrono::NaiveDate;

        let site = SiteLocation {
            latitude_deg: 39.74,
            longitude_deg: -104.99,
            elevation_m: 1609.0,
            utc_offset_h: -7.0,
            latitude_source: FieldSource::CallerOverride,
            longitude_source: FieldSource::CallerOverride,
            elevation_source: FieldSource::CallerOverride,
            utc_offset_source: FieldSource::CallerOverride,
        };
        let config = ExternalWeatherConfig::new(
            site,
            AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.4),
        );
        let input = WeatherInput::External(config.clone());
        let handle = ParsedWeather::parse(&input).expect("the external config parses");

        assert!(handle.is_external());
        assert_eq!(handle.external_config(), Some(&config));
        assert!(handle.series().is_none());

        let meta = handle.meta();
        assert_eq!(meta.latitude, site.latitude_deg);
        assert_eq!(meta.longitude, site.longitude_deg);
        assert_eq!(meta.elevation_m, site.elevation_m);
        assert_eq!(meta.timezone_offset_h, site.utc_offset_h);
        let header_meta =
            read_weather_meta_input(&input).expect("the external header read matches");
        assert_eq!(header_meta, *meta);

        let months = handle
            .monthly_avg_dry_bulb_c()
            .expect("external weather synthesizes all twelve months");
        assert_eq!(
            months,
            config.climate.monthly_avg_dry_bulb_c(site.latitude_deg)
        );

        let start = NaiveDate::from_ymd_opt(2024, 1, 1)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("valid time");
        let key = ForcingKey {
            time_res_secs: 3600,
            local_start: start,
            first_hour_interpolation: crate::weather::FirstHour::default(),
            weather_year: crate::weather::WeatherYear::Typical,
            utc_offset_secs: -7 * 3600,
            horizon_steps: 24,
            latitude_bits: site.latitude_deg.to_bits(),
            longitude_bits: site.longitude_deg.to_bits(),
            elevation_bits: site.elevation_m.to_bits(),
        };

        let err = handle
            .resampled_grid(
                3600,
                crate::weather::FirstHour::default(),
                start,
                crate::weather::WeatherYear::Typical,
            )
            .expect_err("external weather has no resample grid");
        assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
        let err = handle
            .resampled(
                3600,
                crate::weather::FirstHour::default(),
                start,
                crate::weather::WeatherYear::Typical,
            )
            .expect_err("external weather has no eager series");
        assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
        let err = handle
            .forcing_table(&key, || {
                Err(HaresError::InvalidState(
                    "the build must not run for external weather".to_string(),
                ))
            })
            .expect_err("external weather has no forcing table");
        assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
        let err = handle
            .forcing_blocks(&key, || {
                Err(HaresError::InvalidState(
                    "the build must not run for external weather".to_string(),
                ))
            })
            .expect_err("external weather has no forcing blocks");
        assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
        let err = input
            .read_text()
            .expect_err("external weather carries no document text");
        assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
    }
}

#[cfg(test)]
mod memory_estimator_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::{
        DefaultsSource, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedSchedule,
        ParsedWeather, WeatherInput,
    };

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn fleet_weather_estimate_retains_external_provenance_bytes() {
        use crate::external_weather::AnnualClimateSummary;
        use crate::site_location::{FieldSource, SiteLocation};

        let site = SiteLocation {
            latitude_deg: 39.74,
            longitude_deg: -104.99,
            elevation_m: 1609.0,
            utc_offset_h: -7.0,
            latitude_source: FieldSource::CallerOverride,
            longitude_source: FieldSource::CallerOverride,
            elevation_source: FieldSource::CallerOverride,
            utc_offset_source: FieldSource::CallerOverride,
        };
        let config =
            crate::ExternalWeatherConfig::new(site, AnnualClimateSummary::new(10.0, 12.0, 3.0));
        let weather =
            ParsedWeather::parse(&WeatherInput::External(config)).expect("external weather parses");

        // External weather has no cached series or grids to exclude. Its
        // serialized provenance bytes are unique to the handle, not shared
        // with the source configuration, so the fleet estimate retains them.
        assert_eq!(
            weather.estimated_memory_bytes_for_fleet(),
            weather.estimated_memory_bytes()
        );
    }

    #[test]
    fn shared_input_estimators_are_positive_and_monotonic() {
        let root = repo_root();
        let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
        let hpxml_source = InputSource::Path(home.join("building.xml"));
        let schedule_source = InputSource::Path(home.join("schedule.csv"));
        let weather_input = WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw"));
        let defaults_source = DefaultsSource::directory(root.join("python/hares/defaults"));

        let inputs = ParsedInputs::parse(
            &hpxml_source,
            Some(&schedule_source),
            &weather_input,
            &defaults_source,
            None,
        )
        .expect("the fixture inputs parse");
        let hpxml_bytes = inputs.hpxml.estimated_memory_bytes();
        let schedule_bytes = inputs.schedule.estimated_memory_bytes();
        let weather_bytes = inputs.weather.estimated_memory_bytes();
        let defaults_bytes = inputs.defaults.estimated_memory_bytes();
        assert!(hpxml_bytes > 0 && schedule_bytes > 0 && weather_bytes > 0 && defaults_bytes > 0);
        let total = inputs.estimated_memory_bytes();
        assert!(total >= hpxml_bytes + schedule_bytes + weather_bytes + defaults_bytes);
        assert!(total > inputs.hpxml.estimated_memory_bytes());

        // HPXML: adding a raw XML child grows the estimate.
        let parsed_hpxml = ParsedHpxml::parse(&hpxml_source).expect("HPXML parses");
        let building = (*parsed_hpxml.building()).clone();
        let base = ParsedHpxml::from_building(building.clone()).estimated_memory_bytes();
        let mut grown_building = building;
        grown_building
            .details_xml
            .children
            .push(crate::hpxml::building::XmlNode {
                name: "Extra".to_string(),
                attrs: std::collections::HashMap::new(),
                text: "x".repeat(64),
                children: Vec::new(),
            });
        let grown = ParsedHpxml::from_building(grown_building).estimated_memory_bytes();
        assert!(grown > base, "base={base} grown={grown}");

        // Schedule: adding a row grows the estimate.
        let small = ParsedSchedule::parse(
            &InputSource::Text(Arc::from(
                "Time,Load (kW)\n2021-01-01T00:00:00-07:00,1.0\n2021-01-01T00:15:00-07:00,2.0\n",
            )),
            None,
        )
        .expect("short schedule parses");
        let large = ParsedSchedule::parse(
            &InputSource::Text(Arc::from(
                "Time,Load (kW)\n2021-01-01T00:00:00-07:00,1.0\n2021-01-01T00:15:00-07:00,2.0\n2021-01-01T00:30:00-07:00,3.0\n2021-01-01T00:45:00-07:00,4.0\n",
            )),
            None,
        )
        .expect("long schedule parses");
        assert!(large.estimated_memory_bytes() > small.estimated_memory_bytes());

        // Defaults: the loaded tree is larger than the empty handle.
        assert!(ParsedDefaults::empty().estimated_memory_bytes() > 0);
        assert!(defaults_bytes > ParsedDefaults::empty().estimated_memory_bytes());

        // Weather: resolving a shared resampled grid grows the handle's estimate.
        let weather = ParsedWeather::parse(&weather_input).expect("weather parses");
        let before = weather.estimated_memory_bytes();
        let start = chrono::NaiveDate::from_ymd_opt(2021, 1, 1)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("time");
        weather
            .resampled_grid(
                900,
                crate::weather::FirstHour::default(),
                start,
                crate::weather::WeatherYear::Typical,
            )
            .expect("the shared grid resolves");
        assert!(weather.estimated_memory_bytes() > before);
    }
}
