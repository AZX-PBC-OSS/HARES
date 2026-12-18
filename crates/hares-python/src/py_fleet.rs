//! Python bindings for fleet simulation.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use arrow::record_batch::RecordBatch;
use hares_fleet::{Coverage, Fleet, FleetReport, FleetResult};
use hares_input::ResStockVersion as IoResStockVersion;
use pyo3::Python;
use pyo3::exceptions::{PyIndexError, PyOverflowError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyAny, PyBytes, PyDict, PyList, PyType};
use pyo3_arrow::PyTable;
use tracing::warn;

use crate::conversions::naive_chrono_to_py_datetime;
use crate::py_config::{MAX_CHRONO_SECONDS, PyDwellingConfig, PyHealthPolicy};
use crate::py_control::PyControlSignal;
use crate::py_dwelling::HaresSimulationError;
use crate::py_enums::PyResStockVersion;
use crate::py_equipment::PyEquipmentDescriptor;
use crate::py_report::{PyFrequency, PySelection};
use crate::py_telemetry::PyTelemetry;
use crate::utils::check_unexpected_kwargs;
use crate::utils::price_signal_from_dict;
use crate::utils::validate_finite;
use hares_types::PriceSignal;

fn parse_resstock_version(s: &str) -> PyResult<IoResStockVersion> {
    let normalized: String = s
        .to_lowercase()
        .chars()
        .filter(|c| *c != '.' && *c != '_')
        .collect();
    match normalized.as_str() {
        "20241" | "v20241" => Ok(IoResStockVersion::V2024_1),
        "20242" | "v20242" => Ok(IoResStockVersion::V2024_2),
        "20251" | "v20251" => Ok(IoResStockVersion::V2025_1),
        _ => Err(PyValueError::new_err(format!(
            "invalid ResStockVersion variant: {}",
            s
        ))),
    }
}

fn extract_resstock_version(obj: Bound<'_, PyAny>) -> PyResult<Option<IoResStockVersion>> {
    if let Ok(v) = obj.extract::<PyResStockVersion>() {
        Ok(Some(IoResStockVersion::from(v)))
    } else if let Ok(s) = obj.extract::<String>() {
        Ok(Some(parse_resstock_version(&s)?))
    } else {
        Err(PyValueError::new_err(
            "resstock_version must be a ResStockVersion enum or string",
        ))
    }
}

/// The fleet's report request: the variable selection, the reporting
/// frequency the fold reduces onto, and the fleet's health policy, which
/// is applied to every home's run.
///
/// `FleetReport(selection, frequency, health_policy=HealthPolicy())`.
#[pyclass(name = "FleetReport", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyFleetReport(pub FleetReport);

#[pymethods]
impl PyFleetReport {
    #[new]
    #[pyo3(signature = (selection, frequency, health_policy=None))]
    pub fn new(
        selection: PySelection,
        frequency: PyFrequency,
        health_policy: Option<PyHealthPolicy>,
    ) -> Self {
        Self(FleetReport {
            selection: selection.0,
            frequency: frequency.0,
            health_policy: health_policy.map(|policy| policy.0).unwrap_or_default(),
        })
    }

    #[getter]
    pub fn selection(&self) -> PySelection {
        PySelection(self.0.selection.clone())
    }

    #[getter]
    pub fn frequency(&self) -> PyFrequency {
        PyFrequency(self.0.frequency)
    }

    #[getter]
    pub fn health_policy(&self) -> PyHealthPolicy {
        PyHealthPolicy(self.0.health_policy.clone())
    }

    pub fn __repr__(&self) -> String {
        format!(
            "FleetReport(selection={:?}, frequency={:?}, health_policy=...)",
            self.0.selection, self.0.frequency,
        )
    }
}

/// The fleet's coverage weights, by home status.
#[pyclass(name = "Coverage", from_py_object)]
#[derive(Debug, Clone, Copy)]
pub struct PyCoverage(pub Coverage);

#[pymethods]
impl PyCoverage {
    #[getter]
    pub fn weight_total(&self) -> f64 {
        self.0.weight_total
    }

    #[getter]
    pub fn weight_ok(&self) -> f64 {
        self.0.weight_ok
    }

    #[getter]
    pub fn weight_degraded(&self) -> f64 {
        self.0.weight_degraded
    }

    #[getter]
    pub fn weight_failed(&self) -> f64 {
        self.0.weight_failed
    }

    pub fn __repr__(&self) -> String {
        format!(
            "Coverage(weight_total={}, weight_ok={}, weight_degraded={}, weight_failed={})",
            self.0.weight_total, self.0.weight_ok, self.0.weight_degraded, self.0.weight_failed,
        )
    }
}

#[pyclass(name = "Fleet")]
pub struct PyFleet {
    fleet: Fleet,
}

#[pymethods]
impl PyFleet {
    #[classmethod]
    #[pyo3(signature = (configs, sample_weights=None, *, alignment=None))]
    pub fn from_buildings(
        _cls: &Bound<'_, PyType>,
        configs: Vec<PyDwellingConfig>,
        sample_weights: Option<Vec<f64>>,
        alignment: Option<PyAlignment>,
    ) -> PyResult<Self> {
        if configs.is_empty() {
            return Err(PyValueError::new_err(
                "from_buildings requires at least one dwelling config",
            ));
        }

        let dwelling_configs: Vec<_> = configs
            .iter()
            .map(|c| c.to_dwelling_config())
            .collect::<PyResult<Vec<_>>>()?;

        let fleet = Fleet::from_buildings(dwelling_configs).map_err(to_py_err)?;

        // `with_sample_weights` validates both the length and each weight
        // (rejecting NaN/infinite/negative), so the Python layer defers to it
        // rather than duplicating the checks.
        let fleet = if let Some(weights) = sample_weights {
            fleet.with_sample_weights(weights).map_err(to_py_err)?
        } else {
            fleet
        };
        let fleet = match alignment {
            Some(alignment) => fleet.with_alignment(alignment.0),
            None => fleet,
        };

        Ok(Self { fleet })
    }

    /// Build a fleet from ResStock metadata and the unpacked buildings
    /// directory. ``buildings_dir`` must hold one directory per building,
    /// ``bldg<id:07>``, containing that building's ``home.xml`` and
    /// ``in.schedules.csv``: the layout ``hares.data.resstock`` unpacks the
    /// dataset zips to. The fleet never unpacks a zip; a building whose
    /// directory or files are missing is an error naming the building and
    /// the fix. Each building's weather file is resolved from the FIPS code
    /// in its own HPXML (``WeatherStation/Name``) against ``weather_dir``;
    /// a building whose weather file cannot be resolved or read is an
    /// error, one error naming every failing building with its county.
    ///
    /// The release declares the weather-year rule: 2025.1 ships
    /// actual-meteorological-year (AMY 2018) CSV files and runs the
    /// weather file's own year; 2024.x ships typical (TMY3) EPW files and
    /// needs ``typical_year`` (the run's calendar year; there is no
    /// built-in year). Every home starts Jan 1 00:00 local standard time
    /// at its own site's standard offset.
    ///
    /// ``master_seed`` seeds each home's event-load streams (they derive
    /// from the seed and the home's building id); ``None``
    /// keeps the documented default seed of 0. The construction report
    /// names the seed the fleet runs under. The seed does not reach the
    /// DR compliance driver's draw, the EV driver's key material or a
    /// noisy TimeWindows source's keystream key: each keys on its own
    /// configured seed or identity, and the fleet path constructs none
    /// of them today. If the fleet path gains actor or noisy-source
    /// construction, the master seed must thread into their
    /// unspecified-seed derivations the same way.
    #[classmethod]
    #[pyo3(signature = (metadata_path, buildings_dir, weather_dir, filter=None, resstock_version=None, typical_year=None, duration_s=None, defaults_path=None, *, alignment=None, master_seed=None, **unexpected))]
    #[allow(clippy::too_many_arguments)]
    pub fn from_resstock(
        _cls: &Bound<'_, PyType>,
        metadata_path: String,
        buildings_dir: String,
        weather_dir: String,
        filter: Option<&Bound<'_, PyDict>>,
        resstock_version: Option<Bound<'_, PyAny>>,
        typical_year: Option<i32>,
        duration_s: Option<i64>,
        defaults_path: Option<String>,
        alignment: Option<PyAlignment>,
        master_seed: Option<u64>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        check_unexpected_kwargs("from_resstock", unexpected)?;
        let parsed_filter = filter
            .map(dict_to_filter)
            .transpose()?
            .filter(|criteria| !criteria.is_empty());

        let parsed_version = match resstock_version {
            Some(obj) => extract_resstock_version(obj)?,
            None => Some(IoResStockVersion::V2025_1),
        };

        let duration = match duration_s {
            Some(s) => {
                if s <= 0 {
                    return Err(PyValueError::new_err("duration_s must be positive"));
                }
                if s > MAX_CHRONO_SECONDS {
                    return Err(PyValueError::new_err(format!(
                        "duration_s too large for chrono Duration: {s}"
                    )));
                }
                Some(chrono::Duration::seconds(s))
            }
            None => None,
        };

        let defaults: std::path::PathBuf = match defaults_path.as_deref() {
            Some(path) => std::path::PathBuf::from(path),
            None => crate::py_inputs::packaged_defaults_dir(_cls.py()).map_err(to_py_err)?,
        };
        let fleet = Fleet::from_resstock(
            Path::new(&metadata_path),
            Path::new(&buildings_dir),
            Path::new(&weather_dir),
            parsed_version,
            typical_year,
            parsed_filter,
            duration,
            &defaults,
            master_seed,
        )
        .map_err(to_py_err)?;
        let fleet = match alignment {
            Some(alignment) => fleet.with_alignment(alignment.0),
            None => fleet,
        };

        Ok(Self { fleet })
    }

    /// Simulates the fleet through the streaming ordered fold: the homes
    /// run in consecutive chunks of the fleet's entry order, and each
    /// finished chunk's homes fold into the running aggregate one at a
    /// time in entry order before the next chunk starts. The global fold
    /// order is the entry order for every chunk size and thread count.
    #[pyo3(signature = (report, *, n_threads=None, chunk_size=64, raise_on_failure=None, progress=None))]
    pub fn simulate(
        &self,
        py: Python<'_>,
        report: &PyFleetReport,
        n_threads: Option<isize>,
        chunk_size: usize,
        raise_on_failure: Option<bool>,
        progress: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PyFleetResult> {
        let thread_count = normalize_thread_count(n_threads)?;
        let chunk = NonZeroUsize::new(chunk_size)
            .ok_or_else(|| PyValueError::new_err("chunk_size must be at least 1"))?;
        let raise_on_failure = raise_on_failure.unwrap_or(false);

        let result = if let Some(callback) = progress {
            // PyO3 `#[pymethods]` require `&self`, but `Fleet::set_progress` mutates
            // the fleet to install the callback. Cloning is the only way to attach
            // the progress callback without forcing `&mut self` on the Python API.
            let mut fleet_clone = self.fleet.clone();
            let callback: Py<PyAny> = callback.clone().unbind();
            fleet_clone.set_progress(move |done: usize, total: usize| {
                Python::attach(|py| {
                    if let Err(err) = callback.call1(py, (done, total)) {
                        warn!("progress callback error: {}", err);
                    }
                });
            });
            py.detach(|| fleet_clone.simulate(&report.0, thread_count, chunk))
        } else {
            py.detach(|| self.fleet.simulate(&report.0, thread_count, chunk))
        };

        let result = match result {
            Ok(result) => result,
            Err(err) => return Err(fleet_error_to_py_err(py, err)?),
        };

        if raise_on_failure {
            let failed: Vec<String> = result
                .homes
                .iter()
                .filter_map(|home| match &home.status {
                    hares_fleet::HomeStatus::Failed(reason) => {
                        Some(format!("home {}: {reason}", home.bldg_id))
                    }
                    _ => None,
                })
                .collect();
            if !failed.is_empty() {
                return Err(HaresSimulationError::new_err(format!(
                    "fleet simulation failed for {} home(s): {}",
                    failed.len(),
                    failed.join("; ")
                )));
            }
        }

        Ok(PyFleetResult { result })
    }

    fn __len__(&self) -> usize {
        self.fleet.len()
    }

    fn __repr__(&self) -> String {
        format!("Fleet(n_dwellings={})", self.fleet.len())
    }
}

/// One fleet result table: the aggregate, the covered weight behind it
/// or the homes table, as the run delivered it.
#[pyclass(frozen, name = "FleetTable")]
pub struct PyFleetTable {
    batch: RecordBatch,
}

#[pymethods]
impl PyFleetTable {
    /// The table as an Arrow stream: pyo3-arrow's `Table` class, whose
    /// repeatable `__arrow_c_stream__` any Arrow consumer (polars,
    /// pyarrow, pandas through pyarrow) imports with the table's buffers
    /// shared, no IPC serialize-and-parse round trip. The fleet's tables
    /// are one batch, so `rechunk` changes nothing: either way the stream
    /// carries the batch's own buffers.
    #[pyo3(signature = (rechunk = true))]
    pub fn arrow(&self, rechunk: bool) -> PyResult<PyTable> {
        let _ = rechunk;
        crate::conversions::batches_to_py_table(vec![self.batch.clone()])
    }

    /// The table as a polars `DataFrame`, read from the `arrow()` export's
    /// stream.
    #[pyo3(signature = (rechunk = true))]
    pub fn table<'py>(&self, py: Python<'py>, rechunk: bool) -> PyResult<Bound<'py, PyAny>> {
        let table = Py::new(py, self.arrow(rechunk)?)?;
        let polars = py.import("polars")?;
        let df = polars.getattr("DataFrame")?.call1((table,))?;
        Ok(df)
    }
}

/// The fleet's result: the aggregate, the covered weight behind it, the
/// homes table and the coverage weights.
#[pyclass(name = "FleetResult")]
pub struct PyFleetResult {
    pub(crate) result: FleetResult,
}

#[pymethods]
impl PyFleetResult {
    /// The weighted fleet timeseries as the run delivered it.
    #[getter]
    pub fn aggregate(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.result.aggregate.clone(),
        }
    }

    /// The weight behind each aggregate cell.
    #[getter]
    pub fn covered_weight(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.result.covered_weight.clone(),
        }
    }

    /// One row per home, in entry order, with the run metrics' columns
    /// when any home requested them.
    #[getter]
    pub fn homes(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.result.homes_table(),
        }
    }

    #[getter]
    pub fn coverage(&self) -> PyCoverage {
        PyCoverage(self.result.coverage)
    }

    #[getter]
    pub fn n_succeeded(&self) -> usize {
        self.result.n_succeeded
    }

    #[getter]
    pub fn n_failed(&self) -> usize {
        self.result
            .homes
            .iter()
            .filter(|home| matches!(home.status, hares_fleet::HomeStatus::Failed(_)))
            .count()
    }

    #[getter]
    pub fn peak_live_home_results(&self) -> usize {
        self.result.peak_live_home_results
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetResult(aggregate_rows={}, homes={}, n_succeeded={}, peak_live_home_results={})",
            self.result.aggregate.num_rows(),
            self.result.homes.len(),
            self.result.n_succeeded,
            self.result.peak_live_home_results,
        )
    }
}

fn dict_to_filter(d: &Bound<'_, PyDict>) -> PyResult<HashMap<String, String>> {
    let mut out = HashMap::with_capacity(d.len());
    for (key, value) in d.iter() {
        let key_str: String = key
            .extract()
            .map_err(|_| PyValueError::new_err("filter keys must be strings"))?;
        let value_str: String = value
            .extract()
            .map_err(|_| PyValueError::new_err("filter values must be strings"))?;
        out.insert(key_str, value_str);
    }
    Ok(out)
}

/// A Python dwelling index: negative values and arbitrary Python integers
/// outside `isize` are the caller's bad index ([`PyIndexError`]), never the
/// extractor's `OverflowError`.
fn extract_dwelling_index(index: &Bound<'_, PyAny>) -> PyResult<usize> {
    let py = index.py();
    let native = index.extract::<isize>().map_err(|err| {
        if err.is_instance_of::<PyOverflowError>(py) {
            PyIndexError::new_err("dwelling_index is outside the native integer range")
        } else {
            err
        }
    })?;
    usize::try_from(native)
        .map_err(|_| PyIndexError::new_err(format!("dwelling_index {native} is negative")))
}

/// The `snapshot_state` selection: `None` selects the whole fleet, a
/// sequence of non-negative indices selects those dwellings. An index past
/// the fleet's end is rejected by the fleet's own selection gate with the
/// same exception class as a negative index.
fn snapshot_selection(indices: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Vec<usize>>> {
    let Some(indices) = indices else {
        return Ok(None);
    };
    indices
        .extract::<Vec<Bound<'_, PyAny>>>()?
        .into_iter()
        .map(|index| extract_dwelling_index(&index))
        .collect::<PyResult<Vec<usize>>>()
        .map(Some)
}

fn normalize_thread_count(n_threads: Option<isize>) -> PyResult<usize> {
    match n_threads {
        None => Ok(0),
        Some(0) => Ok(0),
        Some(value) if value > 0 => usize::try_from(value)
            .map_err(|_| PyValueError::new_err("n_threads is out of range for this platform")),
        Some(_) => Err(PyValueError::new_err("n_threads must be >= 0")),
    }
}

fn to_py_err<E: std::fmt::Display>(err: E) -> PyErr {
    PyValueError::new_err(err.to_string())
}

/// The fleet error surface: `NoCoveredWeight` raises the simulation error
/// with the counts in its message and the full homes table as the
/// exception's `homes` attribute, read as `FleetResult.homes` is; every
/// other fleet error is a `ValueError` with its display.
fn fleet_error_to_py_err(py: Python<'_>, err: hares_fleet::fleet::FleetError) -> PyResult<PyErr> {
    match &err {
        hares_fleet::fleet::FleetError::NoCoveredWeight { homes, .. } => {
            let message = err.to_string();
            let table = crate::conversions::batches_to_py_table(vec![homes.clone()])?;
            let py_table = Py::new(py, table)?;
            let polars = py.import("polars")?;
            let df = polars.getattr("DataFrame")?.call1((py_table,))?;
            let py_err = HaresSimulationError::new_err(message);
            py_err.value(py).setattr("homes", df)?;
            Ok(py_err)
        }
        _ => Ok(to_py_err(err)),
    }
}

/// The conversion function the SteppableFleet binding uses for a
/// `FleetError`, so every mutating method classifies a fleet failure the
/// same way: `NoSuchHome` is the caller's bad index (`IndexError`); a
/// malformed frame, a frame that does not match this fleet, a bad
/// selection, or a dwelling that refused a clean rolled-back restore is
/// the caller's input (`ValueError`); a failed or corrupted dwelling, a
/// fleet poisoned by a failed restore, a failed telemetry snapshot, and a
/// step past the fleet's finished end are the simulation's failure
/// (`HaresSimulationError`).
fn steppable_error_to_py_err(err: hares_fleet::FleetError) -> PyErr {
    use hares_fleet::FleetError;

    match &err {
        FleetError::NoSuchHome { index, len } => {
            PyIndexError::new_err(format!("dwelling_index {index} out of range (len={len})"))
        }
        FleetError::Telemetry { .. }
        | FleetError::AlreadyFinished { .. }
        | FleetError::SnapshotFailedDwelling { .. }
        | FleetError::SnapshotCapture { .. }
        | FleetError::CorruptedFleet { .. } => HaresSimulationError::new_err(err.to_string()),
        FleetError::EmptySnapshotSelection
        | FleetError::DuplicateSnapshotSelection { .. }
        | FleetError::MalformedSnapshot { .. }
        | FleetError::SnapshotMismatch { .. }
        | FleetError::RestoreFailed { .. }
        | FleetError::InvalidGridVoltage { .. }
        | FleetError::InvalidGridFrequency { .. }
        | FleetError::EmptyObservationPlanDwellings
        | FleetError::UnresolvedObservationField { .. }
        | FleetError::ObservationPlanRejected { .. }
        | FleetError::PlanFleetMismatch { .. }
        | FleetError::BatchVoltageLength { .. }
        | FleetError::BatchActionLength { .. }
        | FleetError::BatchOutputLength { .. }
        | FleetError::BatchClampedActionLimit { .. }
        | FleetError::ActionRowRejected { .. }
        // Batch/construction-only variants: not returned by SteppableFleet
        // runtime methods, listed explicitly so any new FleetError variant
        // forces a deliberate Python classification at compile time.
        | FleetError::ResStock(_)
        | FleetError::EmptySteppableFleetConfig
        | FleetError::AllSteppableDwellingsFailed { .. }
        | FleetError::ThreadPoolBuild(_)
        | FleetError::NoCoveredWeight { .. }
        | FleetError::SampleWeightLengthMismatch { .. }
        | FleetError::InvalidSampleWeight { .. }
        | FleetError::InvalidAggregationWeight { .. }
        | FleetError::InvalidOutputVerbosity { .. }
        | FleetError::ReservedReportName { .. }
        | FleetError::UndeclaredKind { .. }
        | FleetError::UnmatchedSelection { .. }
        | FleetError::DuplicateDestination { .. }
        | FleetError::AlignmentRequired { .. }
        | FleetError::HeterogeneousTimeGrid { .. }
        | FleetError::TypicalYearRequired { .. }
        | FleetError::TypicalYearConflict { .. }
        | FleetError::ResStockWeatherUnresolved { .. } => PyValueError::new_err(err.to_string()),
    }
}

/// The fleet's declared time alignment: the calendar the homes'
/// reductions bucket onto and the rows the fleet's products align by.
/// `Alignment.instant("-07:00")` buckets every home on the offset's
/// period boundaries and labels the rows at the offset;
/// `Alignment.local_clock()` aligns the rows by the naive local period
/// start the homes share. A fleet with no declared alignment keeps the
/// homes' own local calendars and fails when the homes span more than
/// one UTC offset.
#[pyclass(name = "Alignment", from_py_object)]
#[derive(Debug, Clone, Copy)]
pub struct PyAlignment(pub hares_fleet::Alignment);

#[pymethods]
impl PyAlignment {
    #[classmethod]
    pub fn instant(_cls: &Bound<'_, PyType>, offset: &str) -> PyResult<Self> {
        let offset = offset.parse::<chrono::FixedOffset>().map_err(|err| {
            PyValueError::new_err(format!("invalid UTC offset {offset:?}: {err}"))
        })?;
        Ok(Self(hares_fleet::Alignment::Instant(offset)))
    }

    #[classmethod]
    pub fn local_clock(_cls: &Bound<'_, PyType>) -> Self {
        Self(hares_fleet::Alignment::LocalClock)
    }

    pub fn __repr__(&self) -> String {
        match self.0 {
            hares_fleet::Alignment::Instant(offset) => {
                format!("Alignment.instant({})", offset)
            }
            hares_fleet::Alignment::LocalClock => "Alignment.local_clock()".to_string(),
        }
    }
}

/// The owned copy of one dwelling's successful step: the scalars the
/// result dict carries and the per-zone temperature pairs. Built while
/// the fleet's locks are held, read while the GIL is held.
struct PyFleetStepData {
    timestamp: chrono::NaiveDateTime,
    net_electric_power_w: f64,
    hvac_heating_w: f64,
    hvac_cooling_w: f64,
    gas_power_w: f64,
    zone_temperatures_c: Vec<(hares_types::ZoneId, f64)>,
}

/// One dwelling's step copied out from the reused results under the
/// fleet's locks: the dicts are built from this owned snapshot, never
/// from a re-read of the buffer a concurrent `step` call could be
/// overwriting.
struct PyFleetStepEntry {
    bldg_id: i64,
    reactive_power_var: Result<f64, String>,
    result: Result<PyFleetStepData, String>,
}

#[pyclass(name = "SteppableFleet")]
pub struct PySteppableFleet {
    fleet: Mutex<hares_fleet::SteppableFleet>,
    /// The per-dwelling results the fleet's step loop writes in place:
    /// the buffer the loop reuses across steps, so the binding's
    /// steady state pays no zone-temperature allocation per
    /// dwelling-step. The fleet's roster is fixed at construction and
    /// every slot is fully overwritten before any read on the success
    /// path, so no mutation point can leak a stale result.
    step_results: Mutex<Vec<std::result::Result<hares_core::StepResult, hares_fleet::SimError>>>,
    poisoned: AtomicBool,
    build_errors: Vec<hares_fleet::DwellingBuildError>,
}

impl PySteppableFleet {
    /// The binding's one fleet hand-off: warn about every home that failed
    /// to build and keep the errors for `build_errors`.
    fn from_constructed(
        fleet: hares_fleet::SteppableFleet,
        build_errors: Vec<hares_fleet::DwellingBuildError>,
    ) -> Self {
        if !build_errors.is_empty() {
            warn!(
                "SteppableFleet initialized with {} build failure(s)",
                build_errors.len()
            );
            for err in &build_errors {
                warn!(
                    bldg_id = err.bldg_id,
                    error = err.message,
                    "dwelling failed during SteppableFleet init"
                );
            }
        }
        Self {
            fleet: Mutex::new(fleet),
            step_results: Mutex::new(Vec::new()),
            poisoned: AtomicBool::new(false),
            build_errors,
        }
    }

    fn acquire(&self) -> PyResult<std::sync::MutexGuard<'_, hares_fleet::SteppableFleet>> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err(
                "steppable fleet is in a fatal error state (internal state corruption); \
                 create a new SteppableFleet instance",
            ));
        }
        self.fleet.lock().map_err(|e| {
            self.poisoned.store(true, Ordering::SeqCst);
            PyRuntimeError::new_err(format!(
                "steppable fleet state is corrupted (internal panic: {}); \
                 create a new SteppableFleet instance",
                e
            ))
        })
    }
}

#[pymethods]
impl PySteppableFleet {
    #[classmethod]
    #[pyo3(signature = (configs, n_threads=0))]
    pub fn from_configs(
        _cls: &Bound<'_, PyType>,
        configs: Vec<PyDwellingConfig>,
        n_threads: isize,
    ) -> PyResult<Self> {
        let thread_count = normalize_thread_count(Some(n_threads))?;
        let dwelling_configs: Vec<_> = configs
            .iter()
            .map(|c| c.to_dwelling_config())
            .collect::<PyResult<Vec<_>>>()?;

        let (fleet, build_errors) =
            hares_fleet::SteppableFleet::from_configs(dwelling_configs, thread_count)
                .map_err(to_py_err)?;
        Ok(Self::from_constructed(fleet, build_errors))
    }

    /// Build one steppable fleet from a batch of HPXML documents.
    ///
    /// `hpxml_paths` holds one path (or `ParsedHpxml` handle) per home.
    /// `weather_paths` is one path or `ParsedWeather` broadcast over every
    /// home, or one entry per home. `schedule_paths` is absent (a schedule
    /// generated from the default profiles), one path or `ParsedSchedule`
    /// broadcast over every home, or one entry per home; a sequence entry
    /// may be `None` for a generated schedule on that home. `bldg_ids`
    /// defaults to each document's zero-based position. `overrides` is one
    /// dict (or `None`) per home. An already-parsed handle is used as
    /// parsed: the file it came from is never read again, so a handle whose
    /// source has moved or been removed still builds.
    ///
    /// Without a `config`, both `start_time` and `duration` are required and
    /// `dt_seconds` (default 900) sets the timestep; a `config` supplies the
    /// whole span verbatim and is mutually exclusive with those three
    /// keywords. `enable_zip_voltage` selects the defaults tree's
    /// voltage-dependent ZIP table (`True`) or constant active/reactive
    /// power across every class the tree resolves, custom rows included
    /// (`False`). Typed HVAC keeps its documented physical voltage terms
    /// outside the defaults table (fan/pump motor rows and the resistive
    /// `P = V^2/R` deep-sag share) either way: those are model physics, not
    /// defaults rows.
    #[classmethod]
    #[pyo3(signature = (
        hpxml_paths,
        weather_paths,
        *,
        start_time = None,
        duration = None,
        dt_seconds = None,
        config = None,
        enable_zip_voltage = true,
        n_threads = 0,
        schedule_paths = None,
        defaults = None,
        bldg_ids = None,
        overrides = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    pub fn from_hpxml_batch(
        _cls: &Bound<'_, PyType>,
        hpxml_paths: &Bound<'_, PyAny>,
        weather_paths: &Bound<'_, PyAny>,
        start_time: Option<&str>,
        duration: Option<crate::py_config::WholeSeconds>,
        dt_seconds: Option<f64>,
        config: Option<crate::py_config::PySimulationConfig>,
        enable_zip_voltage: bool,
        n_threads: isize,
        schedule_paths: Option<&Bound<'_, PyAny>>,
        defaults: Option<&Bound<'_, PyAny>>,
        bldg_ids: Option<&Bound<'_, PyAny>>,
        overrides: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let thread_count = normalize_thread_count(Some(n_threads))?;
        let inputs = crate::py_fleet_batch::resolve_batch_inputs(
            hpxml_paths,
            weather_paths,
            start_time,
            duration,
            dt_seconds,
            config,
            schedule_paths,
            defaults,
            bldg_ids,
            overrides,
        )?;
        let (fleet, build_errors) = crate::py_fleet_batch::build_fleet(
            _cls.py(),
            inputs,
            enable_zip_voltage,
            thread_count,
        )?;
        Ok(Self::from_constructed(fleet, build_errors))
    }

    pub fn step(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err(
                "steppable fleet is in a fatal error state (internal state corruption); \
                 create a new SteppableFleet instance",
            ));
        }
        enum StepOutcome {
            Mutex(String),
            Fleet(hares_fleet::FleetError),
        }
        let entries = py
            .detach(|| -> Result<Vec<PyFleetStepEntry>, StepOutcome> {
                let mut fleet = self.fleet.lock().map_err(|e| {
                    StepOutcome::Mutex(format!(
                        "steppable fleet state is corrupted (internal panic: {e}); \
                         create a new SteppableFleet instance"
                    ))
                })?;
                // The fleet's lock guards the step and the reads beside
                // it; the results' lock guards the reused buffer the
                // loop writes in place. This is the only site that takes
                // both, always in this order.
                let mut results = self.step_results.lock().map_err(|e| {
                    StepOutcome::Mutex(format!(
                        "steppable fleet results are corrupted (internal panic: {e}); \
                         create a new SteppableFleet instance"
                    ))
                })?;
                fleet.step_into(&mut results).map_err(StepOutcome::Fleet)?;
                // The building ids come from an infallible iterator over
                // the homes; every home in the fleet has one.
                let bldg_ids = fleet.bldg_ids();
                let reactive_power_var: Vec<Result<f64, String>> = (0..fleet.len())
                    .map(|idx| {
                        fleet
                            .telemetry(idx)
                            .map(|t| t.reactive_power_var)
                            .map_err(|err| err.to_string())
                    })
                    .collect();
                // The per-dwelling step data is copied out into owned
                // Rust values while both locks are held, and the dicts
                // are built from those copies under the GIL below. The
                // copies are the race fix, not an optimization trade:
                // `step` takes `&self` and the GIL is released across
                // the detach, so two Python threads can interleave, and
                // a thread that re-read the reused buffer after
                // releasing the locks would carry the other thread's
                // step results paired with its own telemetry reads. The
                // per-call copies are the binding layer's cost (the
                // dict construction allocates regardless); the engine's
                // internal step loop, the loop the allocation assertion
                // measures, never runs them.
                let entries: Vec<PyFleetStepEntry> = bldg_ids
                    .into_iter()
                    .zip(reactive_power_var)
                    .zip(results.iter())
                    .map(|((bldg_id, reactive_power_var), entry)| PyFleetStepEntry {
                        bldg_id,
                        reactive_power_var,
                        result: match entry {
                            Ok(step) => Ok(PyFleetStepData {
                                timestamp: step.timestamp,
                                net_electric_power_w: step.net_electric_power_w,
                                hvac_heating_w: step.hvac_heating_w,
                                hvac_cooling_w: step.hvac_cooling_w,
                                gas_power_w: step.gas_power_w,
                                zone_temperatures_c: step.zone_temperatures_c.clone(),
                            }),
                            Err(err) => Err(err.to_string()),
                        },
                    })
                    .collect();
                drop(results);
                Ok(entries)
            })
            .map_err(|outcome| match outcome {
                StepOutcome::Mutex(message) => {
                    // The fleet mutex is poisoned: mark the fleet as dead
                    // so subsequent calls fail fast.
                    self.poisoned.store(true, Ordering::SeqCst);
                    PyRuntimeError::new_err(message)
                }
                StepOutcome::Fleet(err) => steppable_error_to_py_err(err),
            })?;

        // The dicts are built from the owned copies the detached step
        // took under the fleet's locks: one step's data, whatever other
        // Python threads did to the fleet meanwhile.
        let out = PyList::empty(py);
        for entry in &entries {
            let item = PyDict::new(py);
            match (&entry.result, &entry.reactive_power_var) {
                (Ok(step), Ok(reactive_power_var)) => {
                    let result = PyDict::new(py);
                    result.set_item(
                        "timestamp",
                        naive_chrono_to_py_datetime(py, step.timestamp)?,
                    )?;
                    result.set_item("net_electric_power_w", step.net_electric_power_w)?;
                    result.set_item("hvac_heating_w", step.hvac_heating_w)?;
                    result.set_item("hvac_cooling_w", step.hvac_cooling_w)?;
                    result.set_item("gas_power_w", step.gas_power_w)?;
                    result.set_item("reactive_power_var", *reactive_power_var)?;
                    for (zone_id, temp_c) in &step.zone_temperatures_c {
                        let key = if zone_id.0 == 0 {
                            "Temperature - Indoor (C)".to_string()
                        } else {
                            format!("Temperature - Zone_{} (C)", zone_id.0)
                        };
                        result.set_item(key, *temp_c)?;
                    }
                    item.set_item("ok", true)?;
                    item.set_item("bldg_id", entry.bldg_id)?;
                    item.set_item("result", result)?;
                }
                (Ok(_), Err(message)) | (Err(message), _) => {
                    item.set_item("ok", false)?;
                    item.set_item("error", message)?;
                    item.set_item("bldg_id", entry.bldg_id)?;
                }
            }
            out.append(item)?;
        }

        Ok(out.unbind())
    }

    #[getter]
    pub fn build_errors(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        let list = PyList::empty(py);
        for err in &self.build_errors {
            let item = PyDict::new(py);
            item.set_item("bldg_id", err.bldg_id)?;
            item.set_item("error", &err.message)?;
            list.append(item)?;
        }
        Ok(list.unbind())
    }

    pub fn set_grid_voltage(
        &self,
        dwelling_index: &Bound<'_, PyAny>,
        voltage_pu: f64,
    ) -> PyResult<()> {
        let dwelling_index = extract_dwelling_index(dwelling_index)?;
        let mut fleet = self.acquire()?;
        fleet
            .set_grid_voltage(dwelling_index, voltage_pu)
            .map_err(steppable_error_to_py_err)
    }

    pub fn set_grid_voltage_all(&self, voltage_pu: f64) -> PyResult<()> {
        let mut fleet = self.acquire()?;
        fleet
            .set_grid_voltage_all(voltage_pu)
            .map_err(steppable_error_to_py_err)
    }

    pub fn set_frequency(
        &self,
        dwelling_index: &Bound<'_, PyAny>,
        frequency_hz: f64,
    ) -> PyResult<()> {
        let dwelling_index = extract_dwelling_index(dwelling_index)?;
        let mut fleet = self.acquire()?;
        fleet
            .set_frequency(dwelling_index, frequency_hz)
            .map_err(steppable_error_to_py_err)
    }

    pub fn set_frequency_all(&self, frequency_hz: f64) -> PyResult<()> {
        let mut fleet = self.acquire()?;
        fleet
            .set_frequency_all(frequency_hz)
            .map_err(steppable_error_to_py_err)
    }

    #[pyo3(signature = (electricity_price, export_price=None, ghg_intensity=None))]
    pub fn set_price_signal_all(
        &self,
        electricity_price: f64,
        export_price: Option<f64>,
        ghg_intensity: Option<f64>,
    ) -> PyResult<()> {
        // Loud on non-finite prices at the boundary (the same validators
        // the single dwelling's set_price_signal runs, `py_dwelling.rs`):
        // the fleet's price application is the dwelling federate's
        // exactly, so the same finiteness rejection lands here.
        validate_finite(electricity_price, "electricity_price")?;
        if let Some(v) = export_price {
            validate_finite(v, "export_price")?;
        }
        if let Some(v) = ghg_intensity {
            validate_finite(v, "ghg_intensity")?;
        }
        let mut fleet = self.acquire()?;
        // The per-field update: a call names the fields it carries, and
        // the fields it omits preserve each dwelling's stored value, the
        // dwelling dict setter's partial-update semantics exactly. An
        // import-price-only broadcast never clears an export price or a
        // GHG intensity the homes already hold.
        fleet
            .update_price_signal_all(PriceSignal {
                electricity_price: Some(electricity_price),
                export_price,
                ghg_intensity,
            })
            .map_err(steppable_error_to_py_err)?;
        Ok(())
    }

    pub fn update_price_signal_all(&self, signal: &Bound<'_, PyDict>) -> PyResult<()> {
        // The dict form of the per-field fleet-wide update: the named
        // fields apply to every dwelling, the absent fields preserve, the
        // same reader the dwelling's dict setter runs (`utils.rs`).
        let price = price_signal_from_dict(signal)?;
        let mut fleet = self.acquire()?;
        fleet
            .update_price_signal_all(price)
            .map_err(steppable_error_to_py_err)?;
        Ok(())
    }

    pub fn apply_control(
        &self,
        dwelling_index: &Bound<'_, PyAny>,
        name: String,
        signal: &PyControlSignal,
    ) -> PyResult<()> {
        let dwelling_index = extract_dwelling_index(dwelling_index)?;
        let mut fleet = self.acquire()?;
        fleet
            .apply_control(dwelling_index, &name, signal.signal.clone())
            .map_err(steppable_error_to_py_err)
    }

    /// Captures the selected dwellings' state as a `HARESFS\0` frame, or
    /// the whole fleet when `indices` is `None`. The selection accepts a
    /// `Sequence[int]` (a `tuple` or `list`); the indices are canonicalized
    /// into ascending order, so an unsorted selection restores the same
    /// dwellings either way. The encode runs with the GIL released and the
    /// fleet lock held; the lock is dropped before the Python `bytes`
    /// object is allocated, so no allocation runs under it.
    ///
    /// A full-fleet frame rewinds the fleet clock when restored; a subset
    /// frame restores in place only at the step at which it was captured.
    #[pyo3(signature = (indices=None))]
    pub fn snapshot_state<'py>(
        &self,
        py: Python<'py>,
        indices: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let selection = snapshot_selection(indices.as_ref())?;
        // The frame is built detached, under the fleet's lock; the guard
        // drops when the closure returns, before `PyBytes` allocates.
        let frame = py.detach(|| {
            let mut fleet = self.acquire()?;
            fleet
                .snapshot_state(selection.as_deref())
                .map_err(steppable_error_to_py_err)
        })?;
        PyBytes::new_with(py, frame.len(), |buffer| {
            buffer.copy_from_slice(&frame);
            Ok(())
        })
    }

    /// Restores a `HARESFS\0` frame over the selected dwellings. The
    /// snapshot is read zero-copy from the Python `bytes` object across the
    /// GIL-released restore. A full-fleet frame rewinds the fleet clock to
    /// the snapshot's step; a subset frame restores in place only at the
    /// step at which it was captured. A `seed` re-derives every restored
    /// dwelling's random streams for that seed, so equal seeds resume
    /// identical trajectories.
    ///
    /// Validation and ordinary restore failures are atomic: a snapshot this
    /// fleet cannot restore is rejected with the fleet unchanged. A panic or
    /// failed rollback instead poisons the fleet and fails later mutations.
    /// Every configured report must use a memory destination, as for a
    /// single-dwelling checkpoint restore.
    #[pyo3(signature = (state, seed=None))]
    pub fn restore_state(
        &self,
        py: Python<'_>,
        state: PyBackedBytes,
        seed: Option<u64>,
    ) -> PyResult<()> {
        py.detach(|| {
            let mut fleet = self.acquire()?;
            fleet
                .restore_state(&state, seed)
                .map_err(steppable_error_to_py_err)
        })
    }

    pub fn telemetry(&self, dwelling_index: usize) -> PyResult<PyTelemetry> {
        let fleet = self.acquire()?;
        fleet
            .telemetry(dwelling_index)
            .map(PyTelemetry::new)
            .map_err(steppable_error_to_py_err)
    }

    pub fn equipment_descriptors(
        &self,
        dwelling_index: usize,
    ) -> PyResult<Vec<PyEquipmentDescriptor>> {
        let fleet = self.acquire()?;
        fleet
            .equipment_descriptors(dwelling_index)
            .map(|descriptors| {
                descriptors
                    .into_iter()
                    .map(PyEquipmentDescriptor::new)
                    .collect()
            })
            .map_err(steppable_error_to_py_err)
    }

    pub fn is_finished(&self) -> PyResult<bool> {
        let fleet = self.acquire()?;
        Ok(fleet.is_finished())
    }

    pub fn time_res_s(&self) -> PyResult<f64> {
        let fleet = self.acquire()?;
        Ok(fleet.time_res_s())
    }

    pub fn total_steps(&self) -> PyResult<u64> {
        let fleet = self.acquire()?;
        Ok(fleet.total_steps())
    }

    pub fn current_step(&self) -> PyResult<u64> {
        let fleet = self.acquire()?;
        Ok(fleet.current_step())
    }

    fn __len__(&self) -> PyResult<usize> {
        let fleet = self.acquire()?;
        Ok(fleet.len())
    }

    fn __repr__(&self) -> PyResult<String> {
        let fleet = self.acquire()?;
        Ok(format!(
            "SteppableFleet(n_dwellings={}, current_step={}, total_steps={}, build_errors={})",
            fleet.len(),
            fleet.current_step(),
            fleet.total_steps(),
            self.build_errors.len(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use hares_core::{DwellingConfig, DwellingSettings};
    use hares_input::{DefaultsSource, Frequency, InputSource, Selection, WeatherInput};
    use hares_types::HaresError;
    use hares_types::panic_hook::PanicHookGuard;
    use pyo3::Python;
    use pyo3::exceptions::{PyIndexError, PyRuntimeError, PyValueError};
    use pyo3::pybacked::PyBackedBytes;
    use pyo3::types::PyTypeMethods;
    use pyo3::types::{PyAnyMethods, PyBytes, PyCapsule};
    use pyo3_arrow::PyTable;

    use super::normalize_thread_count;
    use super::steppable_error_to_py_err;
    use super::{PyFleetResult, PySteppableFleet};
    use crate::py_dwelling::HaresSimulationError;

    #[test]
    fn thread_normalization_matches_contract() {
        assert_eq!(normalize_thread_count(None).expect("none maps to zero"), 0);
        assert_eq!(
            normalize_thread_count(Some(0)).expect("zero passes through"),
            0
        );
        assert_eq!(normalize_thread_count(Some(2)).expect("positive maps"), 2);
        assert!(normalize_thread_count(Some(-1)).is_err());
    }

    /// Asserts `err` converts to the Python class `E` (a subclass is
    /// accepted, so the concrete exception family is what is pinned).
    fn assert_maps_to<E: pyo3::PyTypeInfo>(
        py: Python<'_>,
        err: hares_fleet::FleetError,
        label: &str,
    ) {
        let py_err = steppable_error_to_py_err(err);
        assert!(
            py_err
                .get_type(py)
                .is_subclass_of::<E>()
                .expect("subclass check"),
            "{label} maps to {}, got: {py_err:?}",
            std::any::type_name::<E>()
        );
    }

    /// The one conversion function the binding uses classifies every
    /// `FleetError` a Python caller can reach: the caller's bad index is an
    /// `IndexError`; a bad selection, a malformed or mismatched frame and a
    /// cleanly rolled-back restore are `ValueError`; a failed or corrupted
    /// dwelling, a poisoned fleet and a step past the end are
    /// `HaresSimulationError`.
    #[test]
    fn fleet_error_maps_to_python_exception() {
        Python::attach(|py| {
            assert_maps_to::<PyIndexError>(
                py,
                hares_fleet::FleetError::NoSuchHome { index: 3, len: 2 },
                "NoSuchHome",
            );

            for (err, label) in [
                (
                    hares_fleet::FleetError::EmptySnapshotSelection,
                    "EmptySnapshotSelection",
                ),
                (
                    hares_fleet::FleetError::DuplicateSnapshotSelection { index: 1 },
                    "DuplicateSnapshotSelection",
                ),
                (
                    hares_fleet::FleetError::MalformedSnapshot {
                        message: "short frame".to_string(),
                    },
                    "MalformedSnapshot",
                ),
                (
                    hares_fleet::FleetError::SnapshotMismatch {
                        message: "another fleet".to_string(),
                    },
                    "SnapshotMismatch",
                ),
                (
                    hares_fleet::FleetError::RestoreFailed {
                        index: 1,
                        bldg_id: 7,
                        source: HaresError::Simulation("corrupt payload".to_string()),
                    },
                    "RestoreFailed",
                ),
                (
                    hares_fleet::FleetError::InvalidGridVoltage {
                        index: 0,
                        message: "out of band".to_string(),
                    },
                    "InvalidGridVoltage",
                ),
                (
                    hares_fleet::FleetError::InvalidGridFrequency {
                        index: 0,
                        message: "out of band".to_string(),
                    },
                    "InvalidGridFrequency",
                ),
                (
                    hares_fleet::FleetError::EmptyObservationPlanDwellings,
                    "EmptyObservationPlanDwellings",
                ),
                (
                    hares_fleet::FleetError::UnresolvedObservationField {
                        field: "battery_soc".to_string(),
                    },
                    "UnresolvedObservationField",
                ),
                (
                    hares_fleet::FleetError::ObservationPlanRejected {
                        index: 1,
                        bldg_id: 7,
                        source: HaresError::Control(
                            "unknown telemetry field key `battery_socc`".to_string(),
                        ),
                    },
                    "ObservationPlanRejected",
                ),
                (
                    hares_fleet::FleetError::PlanFleetMismatch { plan: 2, fleet: 3 },
                    "PlanFleetMismatch",
                ),
                (
                    hares_fleet::FleetError::BatchVoltageLength {
                        expected: 2,
                        got: 3,
                    },
                    "BatchVoltageLength",
                ),
                (
                    hares_fleet::FleetError::BatchActionLength {
                        dwellings: 2,
                        width: 1,
                        got: 3,
                    },
                    "BatchActionLength",
                ),
                (
                    hares_fleet::FleetError::BatchOutputLength {
                        observation_index: 0,
                        dwellings: 2,
                        width: 1,
                        got: 3,
                    },
                    "BatchOutputLength",
                ),
                (
                    hares_fleet::FleetError::BatchClampedActionLimit {
                        index: 1,
                        bldg_id: 7,
                    },
                    "BatchClampedActionLimit",
                ),
                (
                    hares_fleet::FleetError::ActionRowRejected {
                        index: 1,
                        bldg_id: 7,
                        source: hares_core::ActionRowError::Dwelling {
                            source: HaresError::Equipment(
                                "equipment 'Thermostat' not found".to_string(),
                            ),
                        },
                    },
                    "ActionRowRejected",
                ),
            ] {
                assert_maps_to::<PyValueError>(py, err, label);
            }

            let telemetry = steppable_error_to_py_err(hares_fleet::FleetError::Telemetry {
                bldg_id: 7,
                source: Box::<dyn std::error::Error + Send + Sync>::from(
                    "the snapshot error".to_string(),
                ),
            });
            assert!(
                telemetry
                    .get_type(py)
                    .is_subclass_of::<HaresSimulationError>()
                    .expect("subclass check"),
                "Telemetry maps to HaresSimulationError, got: {telemetry:?}"
            );
            let message = telemetry.value(py).to_string();
            assert!(
                message.contains("7"),
                "the message names the building id: {message}"
            );
            assert!(
                message.contains("the snapshot error"),
                "the message names the snapshot error: {message}"
            );

            for (err, label) in [
                (
                    hares_fleet::FleetError::AlreadyFinished { total_steps: 4 },
                    "AlreadyFinished",
                ),
                (
                    hares_fleet::FleetError::SnapshotFailedDwelling {
                        index: 1,
                        bldg_id: 7,
                    },
                    "SnapshotFailedDwelling",
                ),
                (
                    hares_fleet::FleetError::SnapshotCapture {
                        index: 1,
                        bldg_id: 7,
                        message: "save failed".to_string(),
                    },
                    "SnapshotCapture",
                ),
                (
                    hares_fleet::FleetError::CorruptedFleet {
                        message: "latched".to_string(),
                    },
                    "CorruptedFleet",
                ),
            ] {
                assert_maps_to::<HaresSimulationError>(py, err, label);
            }
        });
    }

    /// The `fleet_same_offset_300s` manifest's homes and weights: one
    /// builder so the simulated fleet and the steppable fleet read the
    /// same fixture.
    fn same_offset_configs() -> (Vec<DwellingConfig>, Vec<f64>) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let manifest = frame_golden::GoldenManifest::load(
            &root.join("tests/fixtures/golden/fleet_same_offset_300s.toml"),
        )
        .expect("the manifest loads");
        let sim = manifest
            .simulation_config()
            .expect("the manifest's sim config");
        let configs: Vec<DwellingConfig> = manifest
            .home
            .iter()
            .map(|home| DwellingConfig {
                hpxml: InputSource::Path(frame_golden::manifest::repo_path(&root, &home.hpxml)),
                schedule: Some(InputSource::Path(frame_golden::manifest::repo_path(
                    &root,
                    &home.schedule,
                ))),
                weather: WeatherInput::Path(frame_golden::manifest::repo_path(
                    &root,
                    &home.weather,
                )),
                defaults: DefaultsSource::directory(root.join(&manifest.defaults)),
                settings: DwellingSettings::new(
                    sim.clone(),
                    Some(home.overrides.clone()),
                    home.bldg_id,
                    None,
                ),
            })
            .collect();
        let weights: Vec<f64> = manifest
            .home
            .iter()
            .map(|home| home.weight.expect("a fleet home carries a weight"))
            .collect();
        (configs, weights)
    }

    /// The `fleet_same_offset_300s` manifest's homes, run at `Hourly`:
    /// the fleet the capsule export's acceptance test reads.
    fn fleet_same_offset_homes_hourly() -> hares_fleet::FleetResult {
        let (configs, weights) = same_offset_configs();
        let fleet = hares_fleet::Fleet::from_buildings(configs)
            .expect("the fleet builds")
            .with_sample_weights(weights)
            .expect("the weights apply");
        let report = hares_fleet::FleetReport {
            selection: Selection::Verbosity(2),
            frequency: Frequency::Hourly,
            health_policy: hares_input::HealthPolicy::default(),
        };
        fleet
            .simulate(&report, 1, NonZeroUsize::new(64).expect("64"))
            .expect("the fleet runs")
    }

    /// A built `PySteppableFleet` over the manifest's homes, the real
    /// wrapper the poison test drives. Its fleet lock is poisoned by a
    /// panic on the calling thread, exactly as a panic under the lock in
    /// production would, with no test-only hatch on the binding.
    fn steppable_same_offset_fleet() -> PySteppableFleet {
        let (configs, _) = same_offset_configs();
        let (fleet, errors) = hares_fleet::SteppableFleet::from_configs(configs, 0)
            .expect("the steppable fleet builds");
        assert!(errors.is_empty(), "every manifest home builds");
        PySteppableFleet {
            fleet: Mutex::new(fleet),
            step_results: Mutex::new(Vec::new()),
            poisoned: AtomicBool::new(false),
            build_errors: Vec::new(),
        }
    }

    /// A poisoned fleet lock is the documented `RuntimeError` on both the
    /// snapshot and the restore path, before either reaches the fleet.
    #[test]
    fn poisoned_fleet_lock_raises_runtime_error() {
        let _guard = PanicHookGuard::new();

        fn poison(fleet: &PySteppableFleet) {
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _held = fleet.fleet.lock().expect("the fleet lock is fresh");
                panic!("poison the fleet lock");
            }));
            assert!(poisoned.is_err(), "the poisoning panic unwinds and poisons");
        }

        Python::attach(|py| {
            // Each method drives a freshly poisoned lock, so both reach the
            // mutex-poison branch rather than the latched-flag shortcut.
            let snapshot_fleet = steppable_same_offset_fleet();
            poison(&snapshot_fleet);
            let snapshot = snapshot_fleet
                .snapshot_state(py, None)
                .expect_err("a poisoned fleet refuses to snapshot");
            assert!(
                snapshot
                    .get_type(py)
                    .is_subclass_of::<PyRuntimeError>()
                    .expect("subclass check"),
                "snapshot_state on a poisoned lock is a RuntimeError, got: {snapshot:?}"
            );

            let restore_fleet = steppable_same_offset_fleet();
            poison(&restore_fleet);
            let state: PyBackedBytes = PyBytes::new(py, &[]).into();
            let restore = restore_fleet
                .restore_state(py, state, None)
                .expect_err("a poisoned fleet refuses to restore");
            assert!(
                restore
                    .get_type(py)
                    .is_subclass_of::<PyRuntimeError>()
                    .expect("subclass check"),
                "restore_state on a poisoned lock is a RuntimeError, got: {restore:?}"
            );
        });
    }

    /// The three fleet tables export through `__arrow_c_stream__` and
    /// equal, imported back through pyo3-arrow's `from_arrow_pycapsule`,
    /// the fleet result's batches, floats by bit pattern.
    #[test]
    fn fleet_tables_export_through_capsule() {
        let result = fleet_same_offset_homes_hourly();
        let aggregate = result.aggregate.clone();
        let covered_weight = result.covered_weight.clone();
        let homes = result.homes_table();

        Python::attach(|py| {
            let wrapper = pyo3::Py::new(py, PyFleetResult { result }).expect("the wrapper wraps");
            let bound = wrapper.bind(py);
            let tables = [
                ("aggregate", aggregate),
                ("covered_weight", covered_weight),
                ("homes", homes),
            ];
            for (name, batch) in tables {
                let table = match name {
                    "aggregate" => bound.borrow().aggregate(),
                    "covered_weight" => bound.borrow().covered_weight(),
                    _ => bound.borrow().homes(),
                };
                let py_table = table.arrow(true).expect("the table exports");
                let obj = pyo3::Py::new(py, py_table).expect("the table wraps");
                let capsule = obj
                    .bind(py)
                    .call_method1("__arrow_c_stream__", (py.None(),))
                    .expect("the table exposes __arrow_c_stream__");
                let capsule = capsule
                    .cast::<PyCapsule>()
                    .expect("the stream is a capsule");
                let imported = PyTable::from_arrow_pycapsule(capsule).expect("the capsule imports");
                crate::conversions::assert_batches_bitwise_equal(
                    name,
                    &[batch],
                    imported.batches(),
                );
            }
        });
    }
}
