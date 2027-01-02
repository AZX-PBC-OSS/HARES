//! Python bindings for fleet simulation.

use std::collections::HashMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use arrow::record_batch::RecordBatch;
use hares_fleet::{
    BatchOutput, BatchStepScratch, Coverage, Fleet, FleetBatchFailure, FleetMemoryUsage,
    FleetMergeOptions, FleetMergedResult, FleetReport, FleetResult, FleetRunSummary,
    FleetShardPlan, FleetShardSpec, FleetSimulateOptions, FragmentPath, MemoryBudget,
    SteppableFleetOptions,
};
use hares_input::ResStockVersion as IoResStockVersion;
use pyo3::Python;
use pyo3::exceptions::{PyIndexError, PyOverflowError, PyRuntimeError, PyValueError};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyAny, PyBool, PyBytes, PyDict, PyInt, PyList, PyRange, PyType};
use pyo3_arrow::PyTable;
use tracing::warn;

use crate::buffer::{F64Buffer, buffers_overlap};
use crate::conversions::naive_chrono_to_py_datetime;
use crate::py_action_plan::PyActionPlan;
use crate::py_config::{MAX_CHRONO_SECONDS, PyDwellingConfig, PyHealthPolicy};
use crate::py_control::PyControlSignal;
use crate::py_dwelling::HaresSimulationError;
use crate::py_enums::PyResStockVersion;
use crate::py_equipment::PyEquipmentDescriptor;
use crate::py_metrics::PyZoneMetrics;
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

/// A fleet's accounted memory usage and optional diagnostic process reading.
#[pyclass(frozen, name = "FleetMemoryUsage")]
#[derive(Debug, Clone, Copy)]
pub struct PyFleetMemoryUsage(pub FleetMemoryUsage);

#[pymethods]
impl PyFleetMemoryUsage {
    #[getter]
    fn homes(&self) -> usize {
        self.0.homes
    }

    #[getter]
    fn live_home_count(&self) -> usize {
        self.0.live_home_count
    }

    #[getter]
    fn per_dwelling_charge_bytes(&self) -> u64 {
        self.0.per_dwelling_charge_bytes
    }

    #[getter]
    fn shared_input_bytes(&self) -> u64 {
        self.0.shared_input_bytes
    }

    #[getter]
    fn live_home_bytes(&self) -> u64 {
        self.0.live_home_bytes
    }

    #[getter]
    fn fold_bytes(&self) -> u64 {
        self.0.fold_bytes
    }

    #[getter]
    fn result_bytes(&self) -> u64 {
        self.0.result_bytes
    }

    #[getter]
    fn checkpoint_bytes(&self) -> u64 {
        self.0.checkpoint_bytes
    }

    #[getter]
    fn accounted_bytes(&self) -> u64 {
        self.0.accounted_bytes
    }

    #[getter]
    fn fixed_reserve_bytes(&self) -> u64 {
        self.0.fixed_reserve_bytes
    }

    #[getter]
    fn budget_bytes(&self) -> Option<u64> {
        self.0.budget_bytes
    }

    #[getter]
    fn has_unestimated_shared(&self) -> bool {
        self.0.has_unestimated_shared
    }

    #[getter]
    fn process_memory(&self) -> crate::py_memory::PyProcessMemory {
        crate::py_memory::PyProcessMemory::from_inner(self.0.process_memory)
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetMemoryUsage(homes={}, accounted_bytes={}, budget_bytes={:?}, \
             fixed_reserve_bytes={}, has_unestimated_shared={})",
            self.0.homes,
            self.0.accounted_bytes,
            self.0.budget_bytes,
            self.0.fixed_reserve_bytes,
            self.0.has_unestimated_shared,
        )
    }
}

/// One shard's identity and contiguous slice of a fleet's homes.
#[pyclass(frozen, name = "FleetShardSpec")]
#[derive(Debug, Clone)]
pub struct PyFleetShardSpec(pub FleetShardSpec);

#[pymethods]
impl PyFleetShardSpec {
    /// The shard's zero-based position in the plan.
    #[getter]
    pub fn shard_index(&self) -> usize {
        self.0.shard_index()
    }

    /// The number of shards in the plan.
    #[getter]
    pub fn shard_count(&self) -> usize {
        self.0.shard_count()
    }

    /// The shard's half-open range of global home indices.
    #[getter]
    pub fn home_range<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyRange>> {
        let start = isize::try_from(self.0.home_range().start)
            .map_err(|_| PyValueError::new_err("home_range start is out of range"))?;
        let stop = isize::try_from(self.0.home_range().end)
            .map_err(|_| PyValueError::new_err("home_range stop is out of range"))?;
        PyRange::new(py, start, stop)
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetShardSpec(shard_index={}, shard_count={}, home_range={:?})",
            self.0.shard_index(),
            self.0.shard_count(),
            self.0.home_range()
        )
    }
}

/// A balanced contiguous partition of a fleet's homes across shards.
#[pyclass(frozen, name = "FleetShardPlan")]
#[derive(Debug, Clone)]
pub struct PyFleetShardPlan(pub FleetShardPlan);

#[pymethods]
impl PyFleetShardPlan {
    /// Builds a balanced contiguous plan over `home_count` homes.
    #[classmethod]
    #[pyo3(signature = (home_count, shard_count))]
    pub fn contiguous(
        _cls: &Bound<'_, PyType>,
        home_count: &Bound<'_, PyAny>,
        shard_count: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let home_count = extract_nonneg_usize(home_count, "home_count")?;
        let shard_count = extract_nonneg_usize(shard_count, "shard_count")?;
        FleetShardPlan::contiguous(home_count, shard_count)
            .map(Self)
            .map_err(|err| PyValueError::new_err(err.to_string()))
    }

    /// The number of homes the plan covers.
    #[getter]
    pub fn home_count(&self) -> usize {
        self.0.home_count()
    }

    /// The number of shards in the plan.
    #[getter]
    pub fn shard_count(&self) -> usize {
        self.0.shard_count()
    }

    /// Every shard specification in shard order.
    #[getter]
    pub fn ranges(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        let list = PyList::empty(py);
        for spec in self.0.ranges() {
            list.append(Py::new(py, PyFleetShardSpec(spec.clone()))?)?;
        }
        Ok(list.unbind())
    }

    /// The shard containing `home_index`, or `None` past the last home.
    #[pyo3(signature = (home_index))]
    pub fn shard_of(&self, home_index: &Bound<'_, PyAny>) -> PyResult<Option<PyFleetShardSpec>> {
        let index = extract_nonneg_usize(home_index, "home_index")?;
        Ok(self.0.shard_of(index).cloned().map(PyFleetShardSpec))
    }

    /// Deterministically merge the listed fragment directories into the
    /// table-level aggregate, covered-weight and homes tables.
    #[pyo3(signature = (report, fragments, *, memory_budget_bytes=None, fixed_reserve_bytes = 0, raise_on_failure=None))]
    pub fn merge_shards(
        &self,
        py: Python<'_>,
        report: &PyFleetReport,
        fragments: Vec<PathBuf>,
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
        raise_on_failure: Option<bool>,
    ) -> PyResult<PyFleetMergedResult> {
        let options =
            parse_merge_options(memory_budget_bytes, fixed_reserve_bytes, raise_on_failure)?;
        let fragments: Vec<FragmentPath> = fragments.into_iter().map(FragmentPath).collect();
        let result = py.detach(|| self.0.merge_shards(&report.0, &fragments, options));
        match result {
            Ok(result) => Ok(PyFleetMergedResult(result)),
            Err(err) => Err(fleet_error_to_py_err(py, err)?),
        }
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetShardPlan(home_count={}, shard_count={})",
            self.0.home_count(),
            self.0.shard_count()
        )
    }
}

/// The summary of one `simulate_to_fragment` run.
#[pyclass(frozen, name = "FleetRunSummary")]
#[derive(Debug, Clone)]
pub struct PyFleetRunSummary(pub FleetRunSummary);

#[pymethods]
impl PyFleetRunSummary {
    #[getter]
    pub fn homes(&self) -> usize {
        self.0.homes
    }

    #[getter]
    pub fn coverage(&self) -> PyCoverage {
        PyCoverage(self.0.coverage)
    }

    #[getter]
    pub fn n_succeeded(&self) -> usize {
        self.0.n_succeeded
    }

    #[getter]
    pub fn n_degraded(&self) -> usize {
        self.0.n_degraded
    }

    #[getter]
    pub fn n_failed(&self) -> usize {
        self.0.n_failed
    }

    #[getter]
    pub fn effective_chunk_size(&self) -> usize {
        self.0.effective_chunk_size
    }

    #[getter]
    pub fn peak_live_home_results(&self) -> usize {
        self.0.peak_live_home_results
    }

    #[getter]
    pub fn memory_usage(&self) -> PyFleetMemoryUsage {
        PyFleetMemoryUsage(self.0.memory_usage)
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetRunSummary(homes={}, n_succeeded={}, n_degraded={}, n_failed={}, \
             effective_chunk_size={})",
            self.0.homes,
            self.0.n_succeeded,
            self.0.n_degraded,
            self.0.n_failed,
            self.0.effective_chunk_size
        )
    }
}

/// The table-level outcome of a deterministic coordinator merge.
#[pyclass(frozen, name = "FleetMergedResult")]
#[derive(Debug, Clone)]
pub struct PyFleetMergedResult(pub FleetMergedResult);

#[pymethods]
impl PyFleetMergedResult {
    /// The weighted fleet timeseries recomputed from the fragments.
    #[getter]
    pub fn aggregate(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.0.aggregate.clone(),
        }
    }

    /// The weight behind each aggregate cell.
    #[getter]
    pub fn covered_weight(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.0.covered_weight.clone(),
        }
    }

    /// One row per home in global home-index order, matching the legacy homes table.
    #[getter]
    pub fn homes(&self) -> PyFleetTable {
        PyFleetTable {
            batch: self.0.homes.clone(),
        }
    }

    #[getter]
    pub fn coverage(&self) -> PyCoverage {
        PyCoverage(self.0.coverage)
    }

    #[getter]
    pub fn n_succeeded(&self) -> usize {
        self.0.n_succeeded
    }

    #[getter]
    pub fn n_degraded(&self) -> usize {
        self.0.n_degraded
    }

    #[getter]
    pub fn n_failed(&self) -> usize {
        self.0.n_failed
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetMergedResult(aggregate_rows={}, homes={}, n_succeeded={}, n_degraded={}, \
             n_failed={})",
            self.0.aggregate.num_rows(),
            self.0.homes.num_rows(),
            self.0.n_succeeded,
            self.0.n_degraded,
            self.0.n_failed,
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
    /// ``physics_profile`` names the physics fidelity profile every built
    /// home runs: ``"accurate"`` (the default exact interior exchange) or
    /// the explicitly provisional ``"fast"`` opt-in, whose committed measured
    /// validation envelope records legitimate cases above the pre-registered
    /// ceilings with no BESTEST, A3, EnergyPlus-parity, or performance claim.
    /// Every home in one fleet shares the one profile; another value is a
    /// ``ValueError`` naming both accepted labels.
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
    #[pyo3(signature = (metadata_path, buildings_dir, weather_dir, filter=None, resstock_version=None, typical_year=None, duration_s=None, defaults_path=None, *, alignment=None, master_seed=None, physics_profile = hares_input::PhysicsProfile::DEFAULT_LABEL, **unexpected))]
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
        physics_profile: &str,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        check_unexpected_kwargs("from_resstock", unexpected)?;
        let physics_profile = crate::py_config::physics_profile_from_str(physics_profile)?;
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
            Some(physics_profile),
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
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (report, *, n_threads=None, chunk_size=64, raise_on_failure=None, progress=None, memory_budget_bytes=None, per_dwelling_bytes=None, fixed_reserve_bytes = 0))]
    pub fn simulate(
        &self,
        py: Python<'_>,
        report: &PyFleetReport,
        n_threads: Option<isize>,
        chunk_size: usize,
        raise_on_failure: Option<bool>,
        progress: Option<&Bound<'_, PyAny>>,
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        per_dwelling_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
    ) -> PyResult<PyFleetResult> {
        let thread_count = normalize_thread_count(n_threads)?;
        let chunk = NonZeroUsize::new(chunk_size)
            .ok_or_else(|| PyValueError::new_err("chunk_size must be at least 1"))?;
        let memory_budget = parse_memory_budget_kwargs(
            memory_budget_bytes,
            per_dwelling_bytes,
            fixed_reserve_bytes,
        )?;
        let raise_on_failure = raise_on_failure.unwrap_or(false);
        let mut options = FleetSimulateOptions::new()
            .with_threads(thread_count)
            .with_chunk_size(chunk)
            .with_raise_on_failure(raise_on_failure);
        if let Some(budget) = memory_budget {
            options = options.with_memory_budget(budget);
        }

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
            py.detach(|| fleet_clone.simulate_with_options(&report.0, options))
        } else {
            py.detach(|| self.fleet.simulate_with_options(&report.0, options))
        };

        let result = match result {
            Ok(result) => result,
            Err(err) => return Err(fleet_error_to_py_err(py, err)?),
        };

        Ok(PyFleetResult { result })
    }

    /// Slice the fleet to a shard specification, preserving alignment and
    /// progress and clearing the full-fleet construction report.
    pub fn shard(&self, spec: &Bound<'_, PyAny>) -> PyResult<Self> {
        let spec = spec
            .extract::<PyRef<'_, PyFleetShardSpec>>()
            .map_err(|_| PyValueError::new_err("spec must be a FleetShardSpec"))?;
        let fleet = self
            .fleet
            .shard(&spec.0)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self { fleet })
    }

    /// Convenience coordinator merge: builds the balanced contiguous plan
    /// over this fleet's home count and the fragment count, then delegates to
    /// ``FleetShardPlan.merge_shards``. No dwelling config is built or run.
    #[pyo3(signature = (report, fragments, *, memory_budget_bytes=None, fixed_reserve_bytes = 0, raise_on_failure=None))]
    pub fn merge_shards(
        &self,
        py: Python<'_>,
        report: &PyFleetReport,
        fragments: Vec<PathBuf>,
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
        raise_on_failure: Option<bool>,
    ) -> PyResult<PyFleetMergedResult> {
        let options =
            parse_merge_options(memory_budget_bytes, fixed_reserve_bytes, raise_on_failure)?;
        let fragments: Vec<FragmentPath> = fragments.into_iter().map(FragmentPath).collect();
        let result = py.detach(|| self.fleet.merge_shards(&report.0, &fragments, options));
        match result {
            Ok(result) => Ok(PyFleetMergedResult(result)),
            Err(err) => Err(fleet_error_to_py_err(py, err)?),
        }
    }

    /// Simulate the fleet into one canonical Arrow IPC fragment directory.
    ///
    /// ``shard_index`` and ``shard_count`` are provided together to slice the
    /// full fleet into that shard; ``shard`` runs directly on a pre-sliced
    /// worker. Combining the two forms or supplying only one of
    /// ``shard_index``/``shard_count`` raises ``ValueError`` before any Rust
    /// work.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (report, directory, *, n_threads=None, chunk_size=64, raise_on_failure=None, progress=None, shard_index=None, shard_count=None, shard=None, home_index_offset=None, memory_budget_bytes=None, per_dwelling_bytes=None, fixed_reserve_bytes = 0))]
    pub fn simulate_to_fragment(
        &self,
        py: Python<'_>,
        report: &PyFleetReport,
        directory: PathBuf,
        n_threads: Option<isize>,
        chunk_size: usize,
        raise_on_failure: Option<bool>,
        progress: Option<&Bound<'_, PyAny>>,
        shard_index: Option<&Bound<'_, PyAny>>,
        shard_count: Option<&Bound<'_, PyAny>>,
        shard: Option<&Bound<'_, PyAny>>,
        home_index_offset: Option<&Bound<'_, PyAny>>,
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        per_dwelling_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
    ) -> PyResult<PyFleetRunSummary> {
        let thread_count = normalize_thread_count(n_threads)?;
        let chunk = NonZeroUsize::new(chunk_size)
            .ok_or_else(|| PyValueError::new_err("chunk_size must be at least 1"))?;
        let memory_budget = parse_memory_budget_kwargs(
            memory_budget_bytes,
            per_dwelling_bytes,
            fixed_reserve_bytes,
        )?;
        let shard_index = optional_nonneg_usize(shard_index, "shard_index")?;
        let shard_count = optional_nonneg_usize(shard_count, "shard_count")?;
        let home_index_offset = optional_nonneg_usize(home_index_offset, "home_index_offset")?;
        let shard_arg = match shard {
            None => None,
            Some(obj) if obj.is_none() => None,
            Some(obj) => Some(
                obj.extract::<PyRef<'_, PyFleetShardSpec>>()
                    .map_err(|_| PyValueError::new_err("shard must be a FleetShardSpec"))?
                    .0
                    .clone(),
            ),
        };
        match (shard_index, shard_count) {
            (Some(_), None) | (None, Some(_)) => {
                return Err(PyValueError::new_err(
                    "shard_index and shard_count must be provided together",
                ));
            }
            (Some(_), Some(_)) if shard_arg.is_some() => {
                return Err(PyValueError::new_err(
                    "shard cannot be combined with shard_index/shard_count",
                ));
            }
            _ => {}
        }
        let mut convenience_fleet: Option<Fleet> = None;
        let mut shard_spec = shard_arg;
        if let (Some(index), Some(count)) = (shard_index, shard_count) {
            if count == 0 {
                return Err(PyValueError::new_err("shard_count must be at least 1"));
            }
            if index >= count {
                return Err(PyValueError::new_err(format!(
                    "shard_index {index} is out of range for shard_count {count}"
                )));
            }
            let plan = FleetShardPlan::contiguous(self.fleet.len(), count)
                .map_err(|err| PyValueError::new_err(err.to_string()))?;
            let spec = plan
                .ranges()
                .get(index)
                .cloned()
                .ok_or_else(|| PyValueError::new_err("shard_index is out of range"))?;
            let sliced = self
                .fleet
                .shard(&spec)
                .map_err(|err| PyValueError::new_err(err.to_string()))?;
            convenience_fleet = Some(sliced);
            shard_spec = Some(spec);
        }
        let raise_on_failure = raise_on_failure.unwrap_or(false);
        let mut options = FleetSimulateOptions::new()
            .with_threads(thread_count)
            .with_chunk_size(chunk)
            .with_raise_on_failure(raise_on_failure);
        if let Some(offset) = home_index_offset {
            options = options.with_home_index_offset(offset);
        }
        if let Some(budget) = memory_budget {
            options = options.with_memory_budget(budget);
        }

        let base_fleet = convenience_fleet.as_ref().unwrap_or(&self.fleet);
        let progress_fleet = if let Some(callback) = progress {
            let mut fleet_clone = base_fleet.clone();
            let callback: Py<PyAny> = callback.clone().unbind();
            fleet_clone.set_progress(move |done: usize, total: usize| {
                Python::attach(|py| {
                    if let Err(err) = callback.call1(py, (done, total)) {
                        warn!("progress callback error: {}", err);
                    }
                });
            });
            Some(fleet_clone)
        } else {
            None
        };
        let fleet_for_run = progress_fleet.as_ref().unwrap_or(base_fleet);
        let result = py.detach(|| {
            fleet_for_run.simulate_to_fragment(
                &report.0,
                Path::new(&directory),
                shard_spec,
                options,
            )
        });
        match result {
            Ok(summary) => Ok(PyFleetRunSummary(summary)),
            Err(err) => Err(fleet_error_to_py_err(py, err)?),
        }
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

    /// The finished result's accounted memory usage beside a fresh diagnostic
    /// process-memory reading, evaluated on demand.
    #[getter]
    pub fn memory_usage(&self) -> PyFleetMemoryUsage {
        PyFleetMemoryUsage(self.result.memory_usage())
    }

    /// The per-zone metrics of every home that requested metrics, as a nested
    /// mapping keyed by building id then canonical zone key. Homes without a
    /// metrics request are absent; a single-zone run's home maps to an empty
    /// zone map. The homes, aggregate, and covered-weight tables are
    /// unchanged. Duplicate building ids with metrics are rejected because
    /// one nested mapping entry cannot represent both homes.
    #[getter]
    pub fn zone_metrics(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let outer = PyDict::new(py);
        for home in &self.result.homes {
            let Some(metrics) = &home.metrics else {
                continue;
            };
            if outer.contains(home.bldg_id)? {
                return Err(PyValueError::new_err(format!(
                    "FleetResult.zone_metrics cannot represent duplicate building id {}; \
                     use unique building ids when reading per-zone metrics",
                    home.bldg_id
                )));
            }
            let inner = PyDict::new(py);
            for (zone_key, zone_metrics) in &metrics.zone_metrics {
                inner.set_item(
                    zone_key,
                    Py::new(
                        py,
                        PyZoneMetrics {
                            inner: zone_metrics.clone(),
                        },
                    )?,
                )?;
            }
            outer.set_item(home.bldg_id, inner)?;
        }
        Ok(outer.unbind())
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

/// Extract a non-negative Python integer positional/keyword argument as a
/// platform `usize`, rejecting `bool`, non-integers, negatives and overflow
/// as `ValueError`.
fn extract_nonneg_usize(value: &Bound<'_, PyAny>, name: &str) -> PyResult<usize> {
    let parsed = extract_budget_u64(value, name)?;
    usize::try_from(parsed)
        .map_err(|_| PyValueError::new_err(format!("{name} is out of range for this platform")))
}

fn optional_nonneg_usize(value: Option<&Bound<'_, PyAny>>, name: &str) -> PyResult<Option<usize>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    extract_nonneg_usize(value, name).map(Some)
}

fn unsigned_u64_range_error(name: &str) -> PyErr {
    PyValueError::new_err(format!(
        "{name} must fit in an unsigned 64-bit integer (0..=18446744073709551615)"
    ))
}

/// Extract a non-negative Python integer budget keyword as `u64`, rejecting
/// `bool`, non-integers, and overflow or negative values as `ValueError`.
fn extract_budget_u64(value: &Bound<'_, PyAny>, name: &str) -> PyResult<u64> {
    if value.is_instance_of::<PyBool>() {
        return Err(PyValueError::new_err(format!(
            "{name} must be an integer, not bool"
        )));
    }
    if !value.is_instance_of::<PyInt>() {
        let type_name = value
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        return Err(PyValueError::new_err(format!(
            "{name} must be an integer, got {type_name}"
        )));
    }
    let py = value.py();
    let parsed = match value.extract::<i128>() {
        Ok(parsed) => parsed,
        Err(err) if err.is_instance_of::<PyOverflowError>(py) => {
            return Err(unsigned_u64_range_error(name));
        }
        Err(_) => return Err(unsigned_u64_range_error(name)),
    };
    u64::try_from(parsed).map_err(|_| unsigned_u64_range_error(name))
}

/// Extract an optional Python integer budget keyword as `u64`: `None` and
/// omission are absent, while any other invalid value is a `ValueError`.
fn optional_budget_u64(value: Option<&Bound<'_, PyAny>>, name: &str) -> PyResult<Option<u64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    extract_budget_u64(value, name).map(Some)
}

/// The `fixed_reserve_bytes` keyword extractor: its default is the literal
/// `0`, so an explicit `None` is rejected as a non-integer rather than being
/// confused with an omitted argument.
fn extract_fixed_reserve(value: &Bound<'_, PyAny>) -> PyResult<u64> {
    extract_budget_u64(value, "fixed_reserve_bytes")
}

/// Parse the resident constructors' keyword-only memory-budget arguments into
/// the Rust budget, with every invalid value raising `ValueError` before any
/// Rust work starts.
fn parse_memory_budget_kwargs(
    memory_budget_bytes: Option<&Bound<'_, PyAny>>,
    per_dwelling_bytes: Option<&Bound<'_, PyAny>>,
    fixed_reserve_bytes: u64,
) -> PyResult<Option<MemoryBudget>> {
    let max = optional_budget_u64(memory_budget_bytes, "memory_budget_bytes")?;
    let charge = optional_budget_u64(per_dwelling_bytes, "per_dwelling_bytes")?;
    let reserve = fixed_reserve_bytes;
    let Some(max) = max else {
        if charge.is_some() {
            return Err(PyValueError::new_err(
                "per_dwelling_bytes requires memory_budget_bytes",
            ));
        }
        if reserve != 0 {
            return Err(PyValueError::new_err(
                "fixed_reserve_bytes requires memory_budget_bytes",
            ));
        }
        return Ok(None);
    };
    if max == 0 {
        return Err(PyValueError::new_err(
            "memory_budget_bytes must be greater than zero",
        ));
    }
    let max = NonZeroU64::new(max).expect("checked nonzero");
    let budget = match charge {
        Some(0) => {
            return Err(PyValueError::new_err(
                "per_dwelling_bytes must be greater than zero",
            ));
        }
        Some(charge) => {
            MemoryBudget::new_with_charge(max, NonZeroU64::new(charge).expect("checked nonzero"))
        }
        None => MemoryBudget::new(max),
    };
    Ok(Some(budget.with_fixed_reserve(reserve)))
}

fn parse_merge_options(
    memory_budget_bytes: Option<&Bound<'_, PyAny>>,
    fixed_reserve_bytes: u64,
    raise_on_failure: Option<bool>,
) -> PyResult<FleetMergeOptions> {
    let memory_budget = parse_memory_budget_kwargs(memory_budget_bytes, None, fixed_reserve_bytes)?;
    let mut options =
        FleetMergeOptions::new().with_raise_on_failure(raise_on_failure.unwrap_or(false));
    if let Some(budget) = memory_budget {
        options = options.with_memory_budget(budget);
    }
    Ok(options)
}

fn to_py_err<E: std::fmt::Display>(err: E) -> PyErr {
    PyValueError::new_err(err.to_string())
}

/// Map a `MemoryBudgetExceeded` error to `HaresSimulationError` carrying the
/// structured refusal attributes on both fleet error mappers.
fn memory_budget_exceeded_error(py: Python<'_>, err: hares_fleet::FleetError) -> PyErr {
    use hares_fleet::FleetError;
    let message = err.to_string();
    let FleetError::MemoryBudgetExceeded {
        component,
        budget_bytes,
        accounted_bytes,
        attempted_bytes,
        fixed_reserve_bytes,
        home_index,
        bldg_id,
        homes_admitted,
        ..
    } = err
    else {
        return HaresSimulationError::new_err(message);
    };
    let py_err = HaresSimulationError::new_err(message);
    let value = py_err.value(py);
    let _ = value.setattr("component", component.as_str());
    let _ = value.setattr("budget_bytes", budget_bytes);
    let _ = value.setattr("accounted_bytes", accounted_bytes);
    let _ = value.setattr("attempted_bytes", attempted_bytes);
    let _ = value.setattr("fixed_reserve_bytes", fixed_reserve_bytes);
    let _ = value.setattr("home_index", home_index);
    let _ = value.setattr("bldg_id", bldg_id);
    let _ = value.setattr("homes_admitted", homes_admitted);
    py_err
}

fn memory_budget_exceeded_to_py_err(err: hares_fleet::FleetError) -> PyErr {
    Python::attach(|py| memory_budget_exceeded_error(py, err))
}

/// Map `NoCoveredWeightStream` to `HaresSimulationError` carrying the actual
/// status counts as `ok`, `degraded` and `failed` attributes.
fn no_covered_weight_stream_error(py: Python<'_>, err: hares_fleet::FleetError) -> PyErr {
    use hares_fleet::FleetError;
    let message = err.to_string();
    if let FleetError::NoCoveredWeightStream {
        ok,
        degraded,
        failed,
    } = err
    {
        let py_err = HaresSimulationError::new_err(message);
        let value = py_err.value(py);
        let _ = value.setattr("ok", ok);
        let _ = value.setattr("degraded", degraded);
        let _ = value.setattr("failed", failed);
        py_err
    } else {
        HaresSimulationError::new_err(message)
    }
}

fn no_covered_weight_stream_to_py_err(err: hares_fleet::FleetError) -> PyErr {
    Python::attach(|py| no_covered_weight_stream_error(py, err))
}

/// Map `FleetRunFailures` to `HaresSimulationError` carrying the ordered
/// failure strings as its `failures` attribute.
fn fleet_run_failures_error(py: Python<'_>, err: hares_fleet::FleetError) -> PyErr {
    use hares_fleet::FleetError;
    let message = err.to_string();
    if let FleetError::FleetRunFailures { failures } = err {
        let py_err = HaresSimulationError::new_err(message);
        let value = py_err.value(py);
        let _ = value.setattr("failures", failures);
        py_err
    } else {
        HaresSimulationError::new_err(message)
    }
}

fn fleet_run_failures_to_py_err(err: hares_fleet::FleetError) -> PyErr {
    Python::attach(|py| fleet_run_failures_error(py, err))
}

/// The fleet error surface: `NoCoveredWeight` raises the simulation error
/// with the counts in its message and the full homes table as the
/// exception's `homes` attribute, read as `FleetResult.homes` is;
/// `MemoryBudgetExceeded` raises `HaresSimulationError` carrying the
/// structured refusal attributes; every other fleet error is a `ValueError`
/// with its display.
fn fleet_error_to_py_err(py: Python<'_>, err: hares_fleet::fleet::FleetError) -> PyResult<PyErr> {
    use hares_fleet::fleet::FleetError;
    if matches!(&err, FleetError::MemoryBudgetExceeded { .. }) {
        return Ok(memory_budget_exceeded_error(py, err));
    }
    if matches!(&err, FleetError::NoCoveredWeightStream { .. }) {
        return Ok(no_covered_weight_stream_error(py, err));
    }
    if matches!(&err, FleetError::FleetRunFailures { .. }) {
        return Ok(fleet_run_failures_error(py, err));
    }
    match &err {
        FleetError::NoCoveredWeight { homes, .. } => {
            let message = err.to_string();
            let table = crate::conversions::batches_to_py_table(vec![homes.clone()])?;
            let py_table = Py::new(py, table)?;
            let polars = py.import("polars")?;
            let df = polars.getattr("DataFrame")?.call1((py_table,))?;
            let py_err = HaresSimulationError::new_err(message);
            py_err.value(py).setattr("homes", df)?;
            Ok(py_err)
        }
        FleetError::FleetSink { .. } => Ok(HaresSimulationError::new_err(err.to_string())),
        _ => Ok(to_py_err(err)),
    }
}

/// The conversion function the SteppableFleet binding uses for a
/// `FleetError`, so every mutating method classifies a fleet failure the
/// same way: `NoSuchHome` is the caller's bad index (`IndexError`); a
/// malformed frame, a frame that does not match this fleet, a bad
/// selection, or a dwelling that refused a clean rolled-back restore is
/// the caller's input (`ValueError`); a failed or corrupted dwelling, a
/// fleet poisoned by a failed restore, a failed telemetry snapshot, a step
/// past the fleet's finished end, and a memory-budget refusal (carrying its
/// structured refusal attributes) are the simulation's failure
/// (`HaresSimulationError`).
pub(crate) fn steppable_error_to_py_err(err: hares_fleet::FleetError) -> PyErr {
    use hares_fleet::FleetError;

    if matches!(&err, FleetError::MemoryBudgetExceeded { .. }) {
        return memory_budget_exceeded_to_py_err(err);
    }
    if matches!(&err, FleetError::NoCoveredWeightStream { .. }) {
        return no_covered_weight_stream_to_py_err(err);
    }
    if matches!(&err, FleetError::FleetRunFailures { .. }) {
        return fleet_run_failures_to_py_err(err);
    }
    match &err {
        FleetError::NoSuchHome { index, len } => {
            PyIndexError::new_err(format!("dwelling_index {index} out of range (len={len})"))
        }
        FleetError::FleetSink { .. }
        | FleetError::Telemetry { .. }
        | FleetError::AlreadyFinished { .. }
        | FleetError::SnapshotFailedDwelling { .. }
        | FleetError::SnapshotCapture { .. }
        | FleetError::CorruptedFleet { .. }
        | FleetError::NoActiveDwellings => HaresSimulationError::new_err(err.to_string()),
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
        | FleetError::ObservationThermalEpochLength { .. }
        | FleetError::ObservationThermalEpochMismatch { .. }
        | FleetError::BatchVoltageLength { .. }
        | FleetError::BatchActionLength { .. }
        | FleetError::BatchOutputLength { .. }
        | FleetError::BatchClampedActionLimit { .. }
        | FleetError::ActionRowRejected { .. }
        | FleetError::BatchWeatherLength { .. }
        | FleetError::InvalidBroadcastWeather { .. }
        | FleetError::InvalidWeather { .. }
        | FleetError::WeatherTimestampMismatch { .. }
        | FleetError::UnalignedPremiseTimestamps { .. }
        | FleetError::ExternalWeatherUnsupported { .. }
        // Batch/construction-only variants: not returned by SteppableFleet
        // runtime methods on the common path, classified as caller input.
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
        | FleetError::HeterogeneousPhysicsProfiles { .. }
        | FleetError::TypicalYearRequired { .. }
        | FleetError::TypicalYearConflict { .. }
        | FleetError::ResStockWeatherUnresolved { .. }
        | FleetError::InvalidShardPlan { .. }
        | FleetError::MalformedShardFragment { .. }
        | FleetError::ShardCoverage { .. } => PyValueError::new_err(err.to_string()),
        // The type is `#[non_exhaustive]`; a future variant not yet classified
        // falls back to caller input until a deliberate Python mapping is
        // added, preserving the construction/mutation input split above.
        _ => PyValueError::new_err(err.to_string()),
    }
}

/// The fleet's declared time alignment: the calendar the homes'
/// reductions bucket onto and the rows the fleet's products align by.
/// `Alignment.instant("-07:00")` buckets every home on the offset's
/// period boundaries and labels the rows at the offset; at non-`RunPeriod`
/// frequencies all resolved homes must share at least one whole reference
/// period in their fleet-wide common window. `Alignment.local_clock()`
/// aligns the rows by the naive local period start the homes share. A
/// fleet with no declared alignment keeps the homes' own local calendars
/// and fails when the homes span more than one UTC offset.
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

/// The frozen fleet-wide observation layout: one ordered field list
/// resolved against every home, the handle a batch step fills its output
/// buffers from.
#[pyclass(name = "FleetObservationPlan", frozen)]
pub struct PyFleetObservationPlan {
    pub(crate) plan: Arc<hares_fleet::FleetObservationPlan>,
}

#[pymethods]
impl PyFleetObservationPlan {
    /// The number of dwellings the plan resolves against.
    #[getter]
    pub fn n_dwellings(&self) -> usize {
        self.plan.batch().n_dwellings()
    }

    /// The number of fields each observed row fills.
    #[getter]
    pub fn n_fields(&self) -> usize {
        self.plan.batch().n_fields()
    }

    /// The plan's field names, in plan order.
    #[getter]
    pub fn fields(&self) -> Vec<String> {
        self.plan.batch().fields().to_vec()
    }

    /// The fields' unit symbols, in plan order.
    #[getter]
    pub fn field_units(&self) -> Vec<String> {
        self.plan
            .batch()
            .field_units()
            .iter()
            .map(|unit| unit.symbol().to_string())
            .collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "FleetObservationPlan(n_dwellings={}, n_fields={})",
            self.n_dwellings(),
            self.n_fields()
        )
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
    zone_labels: Arc<hares_core::ZoneLabelCache>,
    result: Result<PyFleetStepData, String>,
}

/// The failure of a detached steppable call: either a poisoned internal
/// lock (which poisons the binding for later calls) or a fleet error.
enum SteppableCallError {
    Mutex(String),
    Fleet(hares_fleet::FleetError),
}

#[pyclass(name = "SteppableFleet")]
pub struct PySteppableFleet {
    fleet: Mutex<hares_fleet::SteppableFleet>,
    /// The fleet's reusable stepping scratch: the per-dwelling results both
    /// `step` and `step_into_buffers` write in place, the per-home prepared
    /// action rows, and the last step's failures. The fleet's roster is fixed
    /// at construction and every slot is fully overwritten before any read on
    /// the success path, so no mutation point can leak a stale result.
    scratch: Mutex<BatchStepScratch>,
    /// The fleet's reusable weather-tick scratch for `WeatherBatch` steps:
    /// each step copies the validated buffer channels here with the GIL
    /// held, then the detached step borrows this buffer, so no raw buffer
    /// pointer outlives the copy and steady-state batch stepping allocates
    /// no per-step tick storage.
    weather_ticks: Mutex<Vec<hares_input::WeatherTick>>,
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
            scratch: Mutex::new(hares_fleet::BatchStepScratch::default()),
            weather_ticks: Mutex::new(Vec::new()),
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

    /// Locks the fleet inside a detached Rust call without touching Python,
    /// so a refusal maps to a Python exception only after the guard drops and
    /// the GIL is held again.
    fn lock_fleet_call(
        &self,
    ) -> std::result::Result<
        std::sync::MutexGuard<'_, hares_fleet::SteppableFleet>,
        SteppableCallError,
    > {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(SteppableCallError::Mutex(
                "steppable fleet is in a fatal error state (internal state corruption); \
                 create a new SteppableFleet instance"
                    .to_string(),
            ));
        }
        self.fleet.lock().map_err(|e| {
            SteppableCallError::Mutex(format!(
                "steppable fleet state is corrupted (internal panic: {e}); \
                 create a new SteppableFleet instance"
            ))
        })
    }

    /// Locks the fleet and then its scratch under the binding's fixed lock
    /// order `fleet -> scratch`, so concurrent steppers cannot wedge.
    fn lock_step_state(
        &self,
    ) -> std::result::Result<
        (
            std::sync::MutexGuard<'_, hares_fleet::SteppableFleet>,
            std::sync::MutexGuard<'_, BatchStepScratch>,
        ),
        String,
    > {
        let fleet = self.fleet.lock().map_err(|e| {
            format!(
                "steppable fleet state is corrupted (internal panic: {e}); \
                 create a new SteppableFleet instance"
            )
        })?;
        let scratch = self.scratch.lock().map_err(|e| {
            format!(
                "steppable fleet scratch is corrupted (internal panic: {e}); \
                 create a new SteppableFleet instance"
            )
        })?;
        Ok((fleet, scratch))
    }

    fn take_weather_ticks(&self) -> Vec<hares_input::WeatherTick> {
        let mut guard = self
            .weather_ticks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    }

    fn put_weather_ticks(&self, ticks: Vec<hares_input::WeatherTick>) {
        let mut guard = self
            .weather_ticks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = ticks;
    }

    /// Maps a detached stepping outcome to Python: a poisoned lock marks the
    /// binding dead so later calls fail fast, while a fleet error keeps its
    /// documented Python classification.
    fn finish_step_call<T>(
        &self,
        result: std::result::Result<T, SteppableCallError>,
    ) -> PyResult<T> {
        result.map_err(|error| match error {
            SteppableCallError::Mutex(message) => {
                self.poisoned.store(true, Ordering::SeqCst);
                PyRuntimeError::new_err(message)
            }
            SteppableCallError::Fleet(err) => steppable_error_to_py_err(err),
        })
    }

    /// The engine-only dual-output batch step for the release benchmark: the
    /// same `SteppableFleet::step_batch_into` call `step_into_buffers` drives
    /// after its Python buffer-protocol validation, over precompiled fleet
    /// plans and caller-owned slices, with the GIL left held and no Python
    /// list handoff. Registered nowhere on the Python class; exposed through
    /// `bench_api` so the benchmark can compare the engine's own cost with
    /// the Python buffer path's.
    #[doc(hidden)]
    pub fn bench_step_dual_outputs(
        &self,
        meter: (&PyFleetObservationPlan, &mut [f64]),
        diagnostic: (&PyFleetObservationPlan, &mut [f64]),
        voltages_pu: Option<&[f64]>,
        actions: Option<(&PyActionPlan, &[f64])>,
    ) -> PyResult<()> {
        let (mut fleet, mut scratch) =
            self.finish_step_call(self.lock_step_state().map_err(SteppableCallError::Mutex))?;
        let mut outputs = [
            BatchOutput {
                plan: meter.0.plan.as_ref(),
                out: meter.1,
            },
            BatchOutput {
                plan: diagnostic.0.plan.as_ref(),
                out: diagnostic.1,
            },
        ];
        let action_rows = actions.map(|(plan, rows)| (plan.plan.as_ref(), rows));
        fleet
            .step_batch_into(&mut outputs, voltages_pu, action_rows, &mut scratch)
            .map_err(steppable_error_to_py_err)?;
        if let Some(failure) = scratch.failures().first() {
            return Err(PyRuntimeError::new_err(format!(
                "the benchmark batch step failed at dwelling {}: {}",
                failure.dwelling_index, failure.error
            )));
        }
        Ok(())
    }
}

/// Validates that `buffer` holds `n_dwellings` rows of `width` columns in
/// either the flat 1-D form `[n_dwellings * width]` or the declared 2-D form
/// `[n_dwellings, width]`.
fn validate_rows_shape(
    buffer: &F64Buffer,
    role: &'static str,
    index: Option<usize>,
    n_dwellings: usize,
    width: usize,
) -> PyResult<()> {
    let expected = n_dwellings.checked_mul(width).ok_or_else(|| {
        let label = match index {
            Some(index) => format!("the {role} buffer at index {index}"),
            None => format!("the {role} buffer"),
        };
        PyValueError::new_err(format!(
            "{label} cannot hold {n_dwellings} dwellings of {width} columns: the size overflows"
        ))
    })?;
    let shape_matches = match buffer.dimensions() {
        1 => buffer.shape() == [expected],
        2 => buffer.shape() == [n_dwellings, width],
        _ => false,
    };
    if buffer.item_count() != expected || !shape_matches {
        let label = match index {
            Some(index) => format!("the {role} buffer at index {index}"),
            None => format!("the {role} buffer"),
        };
        return Err(PyValueError::new_err(format!(
            "{label} has shape {:?} and {} values for {n_dwellings} dwellings of {width} \
             columns: expected shape [{n_dwellings}, {width}] or flat [{expected}]",
            buffer.shape(),
            buffer.item_count(),
        )));
    }
    Ok(())
}

/// Validates that `buffer` holds one value per dwelling in the exact 1-D
/// shape `[n_dwellings]`.
fn validate_voltages_shape(buffer: &F64Buffer, n_dwellings: usize) -> PyResult<()> {
    if buffer.dimensions() != 1
        || buffer.shape() != [n_dwellings]
        || buffer.item_count() != n_dwellings
    {
        return Err(PyValueError::new_err(format!(
            "the voltages_pu buffer has shape {:?} and {} values for {n_dwellings} dwellings: \
             expected shape [{n_dwellings}]",
            buffer.shape(),
            buffer.item_count(),
        )));
    }
    Ok(())
}

/// Converts the batch step's per-home failures into the Python list of
/// `FleetStepError` dicts. A healthy step passes an empty slice, so the one
/// empty list object is the binding's only Python allocation.
fn batch_failures_to_py(py: Python<'_>, failures: &[FleetBatchFailure]) -> PyResult<Py<PyList>> {
    let list = PyList::empty(py);
    for failure in failures {
        let item = PyDict::new(py);
        item.set_item(intern!(py, "dwelling_index"), failure.dwelling_index)?;
        item.set_item(intern!(py, "bldg_id"), failure.bldg_id)?;
        item.set_item(intern!(py, "error"), failure.error.as_str())?;
        item.set_item(intern!(py, "skipped"), failure.skipped)?;
        match failure.observation_index {
            Some(index) => item.set_item(intern!(py, "observation_index"), index)?,
            None => item.set_item(intern!(py, "observation_index"), py.None())?,
        }
        list.append(item)?;
    }
    Ok(list.unbind())
}

#[pymethods]
impl PySteppableFleet {
    #[classmethod]
    #[pyo3(signature = (configs, n_threads=0, *, memory_budget_bytes=None, per_dwelling_bytes=None, fixed_reserve_bytes = 0))]
    pub fn from_configs(
        _cls: &Bound<'_, PyType>,
        configs: Vec<PyDwellingConfig>,
        n_threads: isize,
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        per_dwelling_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
    ) -> PyResult<Self> {
        let thread_count = normalize_thread_count(Some(n_threads))?;
        let memory_budget = parse_memory_budget_kwargs(
            memory_budget_bytes,
            per_dwelling_bytes,
            fixed_reserve_bytes,
        )?;
        let dwelling_configs: Vec<_> = configs
            .iter()
            .map(|c| c.to_dwelling_config())
            .collect::<PyResult<Vec<_>>>()?;

        let mut options = SteppableFleetOptions::new().with_threads(thread_count);
        if let Some(budget) = memory_budget {
            options = options.with_memory_budget(budget);
        }
        let (fleet, build_errors) =
            hares_fleet::SteppableFleet::from_configs_with_options(dwelling_configs, options)
                .map_err(steppable_error_to_py_err)?;
        Ok(Self::from_constructed(fleet, build_errors))
    }

    /// Build one steppable fleet from a batch of HPXML documents.
    ///
    /// `hpxml_paths` holds one path (or `ParsedHpxml` handle) per home.
    /// `weather_paths` is one path, `ParsedWeather`, or
    /// `ExternalWeatherConfig` broadcast over every home, or one entry per
    /// home. `schedule_paths` is absent (a schedule
    /// generated from the default profiles), one path or `ParsedSchedule`
    /// broadcast over every home, or one entry per home; a sequence entry
    /// may be `None` for a generated schedule on that home. `defaults`
    /// supplies the shared defaults directory path or `ParsedDefaults` handle
    /// (the packaged defaults tree when omitted). `bldg_ids` defaults to each
    /// document's zero-based position. `overrides` is one dict (or `None`)
    /// per home. An already-parsed handle is used as parsed: the file it came
    /// from is never read again, so a handle whose source has moved or been
    /// removed still builds.
    ///
    /// Without a `config`, both `start_time` and `duration` are required and
    /// `dt_seconds` (default 900) sets the timestep; a `config` supplies the
    /// whole span verbatim and is mutually exclusive with those three
    /// keywords. `enable_zip_voltage` selects the defaults tree's
    /// voltage-dependent ZIP table (`True`) or rewrites every defaults-carried
    /// primary equipment row to constant active and reactive power, including
    /// custom rows, gas-furnace blower rows, and gas-boiler pump rows
    /// (`False`). Hard-coded secondary motor rows (`FAN_MOTOR_ZIP` and
    /// `LOOP_PUMP_ZIP` on electric HVAC, AC, and heat pumps) and direct
    /// resistive `P = V^2/R` deep-sag physics remain outside the defaults
    /// table either way.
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
        memory_budget_bytes = None,
        per_dwelling_bytes = None,
        fixed_reserve_bytes = 0,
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
        memory_budget_bytes: Option<&Bound<'_, PyAny>>,
        per_dwelling_bytes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_fixed_reserve)] fixed_reserve_bytes: u64,
    ) -> PyResult<Self> {
        let thread_count = normalize_thread_count(Some(n_threads))?;
        let memory_budget = parse_memory_budget_kwargs(
            memory_budget_bytes,
            per_dwelling_bytes,
            fixed_reserve_bytes,
        )?;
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
            memory_budget,
        )?;
        Ok(Self::from_constructed(fleet, build_errors))
    }

    /// Steps the fleet once. `weather` is an optional one-shot weather
    /// argument: a `WeatherTick` broadcast to every active premise, a
    /// sequence of per-premise `WeatherTick` values, a `WeatherBatch` whose
    /// `float64` channels are copied into a reusable scratch buffer with the
    /// GIL held, or `None` (file-backed weather; an active external-weather
    /// dwelling refuses the step). Every supplied tick is validated before
    /// any premise mutates: one invalid tick rejects the whole call with
    /// zero partial state mutation and no latched `terminal_error`.
    #[pyo3(signature = (weather=None))]
    pub fn step(&self, py: Python<'_>, weather: Option<&Bound<'_, PyAny>>) -> PyResult<Py<PyList>> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err(
                "steppable fleet is in a fatal error state (internal state corruption); \
                 create a new SteppableFleet instance",
            ));
        }
        let weather_arg = crate::py_external_weather::fleet_weather_arg(weather)?;
        let n_dwellings = self.acquire()?.len();
        let mut weather_scratch = self.take_weather_ticks();
        let materialized = match weather_arg.materialize(py, n_dwellings, &mut weather_scratch) {
            Ok(materialized) => materialized,
            Err(err) => {
                self.put_weather_ticks(weather_scratch);
                return Err(err);
            }
        };
        let result = py.detach(
            || -> std::result::Result<Vec<PyFleetStepEntry>, SteppableCallError> {
                let (mut fleet, mut scratch) =
                    self.lock_step_state().map_err(SteppableCallError::Mutex)?;
                // One stepping path serves both Python entry points: the
                // shared scratch carries the reused step results.
                fleet
                    .step_batch_into_with_weather(
                        materialized.weather.as_fleet_weather(),
                        &mut [],
                        None,
                        None,
                        &mut scratch,
                    )
                    .map_err(SteppableCallError::Fleet)?;
                let results = scratch.step_results();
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
                let zone_labels: Vec<Arc<hares_core::ZoneLabelCache>> = (0..fleet.len())
                    .map(|idx| fleet.zone_labels(idx).map_err(SteppableCallError::Fleet))
                    .collect::<std::result::Result<_, _>>()?;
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
                    .zip(zone_labels)
                    .zip(results.iter())
                    .map(
                        |(((bldg_id, reactive_power_var), zone_labels), entry)| PyFleetStepEntry {
                            bldg_id,
                            reactive_power_var,
                            zone_labels,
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
                        },
                    )
                    .collect();
                Ok(entries)
            },
        );
        materialized.return_scratch(&mut weather_scratch);
        self.put_weather_ticks(weather_scratch);
        let entries = self.finish_step_call(result)?;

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
                        let key = entry.zone_labels.temperature_key(*zone_id).ok_or_else(|| {
                            PyRuntimeError::new_err(format!(
                                "zone {} is missing from the dwelling's zone label cache",
                                zone_id.0
                            ))
                        })?;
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

    /// Compiles the fleet's shared observation layout for `fields`: one plan
    /// per dwelling filling the same ordered row, with channels only some
    /// homes carry writing their declared placeholder.
    pub fn observation_plan(&self, fields: &Bound<'_, PyAny>) -> PyResult<PyFleetObservationPlan> {
        if fields.is_instance_of::<pyo3::types::PyString>() {
            return Err(PyValueError::new_err(
                "fields must be a sequence of field names, not a single string",
            ));
        }
        let fields = fields.extract::<Vec<String>>().map_err(|_| {
            PyValueError::new_err("fields must be a sequence of field-name strings")
        })?;
        let fleet = self.acquire()?;
        let plan = fleet
            .observation_plan(&fields)
            .map_err(steppable_error_to_py_err)?;
        Ok(PyFleetObservationPlan {
            plan: Arc::new(plan),
        })
    }

    /// Sets one grid voltage per dwelling from a C-contiguous `float64`
    /// buffer of shape `[n_dwellings]`. Every value is validated before any
    /// dwelling changes, so a refused vector leaves the fleet untouched. The
    /// buffer is read with the GIL released; no other Python thread may access
    /// it or an alias until this call returns.
    pub fn set_grid_voltages(
        &self,
        py: Python<'_>,
        voltages_pu: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let n_dwellings = {
            let fleet = self.acquire()?;
            fleet.len()
        };
        let buffer = F64Buffer::get(
            voltages_pu,
            "the voltages_pu buffer must expose a float64 buffer protocol view",
            "the voltages_pu buffer must be aligned for float64",
            "the voltages_pu buffer must be C-contiguous",
        )?;
        validate_voltages_shape(&buffer, n_dwellings)?;
        let voltages = buffer.as_slice();
        let result = py.detach(|| -> std::result::Result<(), SteppableCallError> {
            let mut fleet = self.lock_fleet_call()?;
            fleet
                .set_grid_voltages(voltages)
                .map_err(SteppableCallError::Fleet)
        });
        drop(buffer);
        self.finish_step_call(result)
    }

    /// Steps the fleet once and writes every dwelling's observation row into
    /// each `(FleetObservationPlan, buffer)` output, reading the optional
    /// `actions` and `voltages_pu` buffers in place.
    ///
    /// Every supplied buffer is validated before the GIL is released: native
    /// `float64`, C-contiguity, alignment when non-empty, writable outputs,
    /// exact 1-D/2-D shapes, consistent `actions`/`action_plan` pairing, and
    /// pairwise non-overlap across all input and output buffers. The caller
    /// contract: no other Python thread may access any supplied buffer or an
    /// alias of it until this call returns.
    ///
    /// The returned list carries one `FleetStepError` dict per failed
    /// dwelling or failed observation and is empty on a healthy step, with no
    /// per-home Python allocations on the healthy path.
    #[pyo3(signature = (outputs, *, actions=None, action_plan=None, voltages_pu=None, weather=None))]
    pub fn step_into_buffers(
        &self,
        py: Python<'_>,
        outputs: &Bound<'_, PyAny>,
        actions: Option<&Bound<'_, PyAny>>,
        action_plan: Option<PyRef<'_, PyActionPlan>>,
        voltages_pu: Option<&Bound<'_, PyAny>>,
        weather: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyList>> {
        let action_plan: Option<Arc<hares_core::ActionPlan>> = match (actions, &action_plan) {
            (Some(_), None) => {
                return Err(PyValueError::new_err(
                    "actions requires action_plan: supply both or neither",
                ));
            }
            (None, Some(_)) => {
                return Err(PyValueError::new_err(
                    "action_plan requires actions: supply both or neither",
                ));
            }
            (Some(_), Some(plan)) => Some(Arc::clone(&plan.plan)),
            (None, None) => None,
        };

        let weather_arg = crate::py_external_weather::fleet_weather_arg(weather)?;
        let (n_dwellings, fleet_id) = {
            let fleet = self.acquire()?;
            (fleet.len(), fleet.fleet_id())
        };

        let items = outputs.extract::<Vec<Bound<'_, PyAny>>>().map_err(|_| {
            PyValueError::new_err(
                "outputs must be a sequence of (FleetObservationPlan, buffer) pairs",
            )
        })?;
        let mut plan_handles: Vec<Arc<hares_fleet::FleetObservationPlan>> =
            Vec::with_capacity(items.len());
        let mut output_buffers: Vec<F64Buffer> = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            let (plan, buffer_obj) = item
                .extract::<(Py<PyFleetObservationPlan>, Bound<'_, PyAny>)>()
                .map_err(|_| {
                    PyValueError::new_err(format!(
                        "outputs[{index}] must be a (FleetObservationPlan, buffer) pair"
                    ))
                })?;
            let plan = Arc::clone(&plan.bind(py).borrow().plan);
            if plan.fleet_id() != fleet_id {
                return Err(steppable_error_to_py_err(
                    hares_fleet::FleetError::PlanFleetMismatch {
                        plan: plan.fleet_id(),
                        fleet: fleet_id,
                    },
                ));
            }
            let buffer = F64Buffer::get(
                &buffer_obj,
                "the output buffer must expose a writable float64 buffer protocol view",
                "the output buffer must be aligned for float64",
                "the output buffer must be C-contiguous",
            )?;
            if buffer.readonly() {
                return Err(PyValueError::new_err(format!(
                    "the output buffer at index {index} must be writable"
                )));
            }
            validate_rows_shape(
                &buffer,
                "output",
                Some(index),
                n_dwellings,
                plan.batch().n_fields(),
            )?;
            plan_handles.push(plan);
            output_buffers.push(buffer);
        }

        let voltage_buffer = match voltages_pu {
            None => None,
            Some(obj) => {
                let buffer = F64Buffer::get(
                    obj,
                    "the voltages_pu buffer must expose a float64 buffer protocol view",
                    "the voltages_pu buffer must be aligned for float64",
                    "the voltages_pu buffer must be C-contiguous",
                )?;
                validate_voltages_shape(&buffer, n_dwellings)?;
                Some(buffer)
            }
        };

        let action_buffer = match (actions, &action_plan) {
            (Some(obj), Some(plan)) => {
                let buffer = F64Buffer::get(
                    obj,
                    "the actions buffer must expose a float64 buffer protocol view",
                    "the actions buffer must be aligned for float64",
                    "the actions buffer must be C-contiguous",
                )?;
                validate_rows_shape(&buffer, "actions", None, n_dwellings, plan.n_columns())?;
                Some(buffer)
            }
            _ => None,
        };

        for i in 0..output_buffers.len() {
            for j in (i + 1)..output_buffers.len() {
                if buffers_overlap(&output_buffers[i], &output_buffers[j]) {
                    return Err(PyValueError::new_err(format!(
                        "the output buffers at indices {i} and {j} must not overlap: one step \
                         fills every output from the same state"
                    )));
                }
            }
            if let Some(voltages) = &voltage_buffer
                && buffers_overlap(&output_buffers[i], voltages)
            {
                return Err(PyValueError::new_err(format!(
                    "the output buffer at index {i} must not overlap the voltages_pu buffer: \
                     the batch reads the voltages while writing the observations"
                )));
            }
            if let Some(actions) = &action_buffer
                && buffers_overlap(&output_buffers[i], actions)
            {
                return Err(PyValueError::new_err(format!(
                    "the output buffer at index {i} must not overlap the actions buffer: the \
                     batch reads the actions while writing the observations"
                )));
            }
        }
        if let (Some(voltages), Some(actions)) = (&voltage_buffer, &action_buffer)
            && buffers_overlap(voltages, actions)
        {
            return Err(PyValueError::new_err(
                "the voltages_pu buffer and the actions buffer must not overlap",
            ));
        }

        if let crate::py_external_weather::FleetWeatherArg::Batch(batch) = &weather_arg {
            let batch_ref = batch.bind(py).borrow();
            for (index, output) in output_buffers.iter().enumerate() {
                if let Some(channel) = batch_ref.overlapping_channel(output) {
                    return Err(PyValueError::new_err(format!(
                        "the WeatherBatch {channel} channel must not overlap the output buffer \
                         at index {index}: the batch channels are copied into scratch before \
                         stepping, so weather inputs and output buffers must be disjoint"
                    )));
                }
            }
            if let Some(voltages) = &voltage_buffer
                && let Some(channel) = batch_ref.overlapping_channel(voltages)
            {
                return Err(PyValueError::new_err(format!(
                    "the WeatherBatch {channel} channel must not overlap the voltages_pu \
                     buffer: the batch channels are copied into scratch before stepping, so \
                     weather inputs and the voltages_pu buffer must be disjoint"
                )));
            }
            if let Some(actions) = &action_buffer
                && let Some(channel) = batch_ref.overlapping_channel(actions)
            {
                return Err(PyValueError::new_err(format!(
                    "the WeatherBatch {channel} channel must not overlap the actions buffer: \
                     the batch channels are copied into scratch before stepping, so weather \
                     inputs and the actions buffer must be disjoint"
                )));
            }
        }
        let mut weather_scratch = self.take_weather_ticks();
        let materialized = match weather_arg.materialize(py, n_dwellings, &mut weather_scratch) {
            Ok(materialized) => materialized,
            Err(err) => {
                self.put_weather_ticks(weather_scratch);
                return Err(err);
            }
        };

        let mut output_slices: Vec<&mut [f64]> = Vec::with_capacity(output_buffers.len());
        for buffer in &mut output_buffers {
            output_slices.push(buffer.as_mut_slice("an output buffer must be writable")?);
        }
        let voltage_slice = voltage_buffer.as_ref().map(F64Buffer::as_slice);
        let action_slice = action_buffer.as_ref().map(F64Buffer::as_slice);

        let (result, materialized) = py.detach(
            move || -> (
                std::result::Result<Vec<FleetBatchFailure>, SteppableCallError>,
                crate::py_external_weather::MaterializedFleetWeather,
            ) {
                let outcome = (|| -> std::result::Result<Vec<FleetBatchFailure>, SteppableCallError> {
                    let (mut fleet, mut scratch) =
                        self.lock_step_state().map_err(SteppableCallError::Mutex)?;
                    let mut batch_outputs: Vec<BatchOutput<'_>> = plan_handles
                        .iter()
                        .zip(output_slices)
                        .map(|(plan, out)| BatchOutput {
                            plan: plan.as_ref(),
                            out,
                        })
                        .collect();
                    let action_rows = match (&action_plan, action_slice) {
                        (Some(plan), Some(rows)) => Some((plan.as_ref(), rows)),
                        _ => None,
                    };
                    fleet
                        .step_batch_into_with_weather(
                            materialized.weather.as_fleet_weather(),
                            &mut batch_outputs,
                            voltage_slice,
                            action_rows,
                            &mut scratch,
                        )
                        .map_err(SteppableCallError::Fleet)?;
                    Ok(scratch.failures().to_vec())
                })();
                (outcome, materialized)
            },
        );
        materialized.return_scratch(&mut weather_scratch);
        self.put_weather_ticks(weather_scratch);
        drop(output_buffers);
        drop(voltage_buffer);
        drop(action_buffer);
        let failures = self.finish_step_call(result)?;
        batch_failures_to_py(py, &failures)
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
        // drops when the closure returns, before any Python error or
        // `PyBytes` allocation runs with the GIL held.
        let result = py.detach(|| -> std::result::Result<Vec<u8>, SteppableCallError> {
            let mut fleet = self.lock_fleet_call()?;
            fleet
                .snapshot_state_with_owned_copy(selection.as_deref())
                .map_err(SteppableCallError::Fleet)
        });
        let frame = self.finish_step_call(result)?;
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
        let result = py.detach(|| -> std::result::Result<(), SteppableCallError> {
            let mut fleet = self.lock_fleet_call()?;
            fleet
                .restore_state(&state, seed)
                .map_err(SteppableCallError::Fleet)
        });
        self.finish_step_call(result)
    }

    /// The fleet's current accounted memory usage beside a fresh diagnostic
    /// `ProcessMemory` reading.
    pub fn memory_usage(&self) -> PyResult<PyFleetMemoryUsage> {
        let fleet = self.acquire()?;
        Ok(PyFleetMemoryUsage(fleet.memory_usage()))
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

    /// The exact UTC epoch second of one dwelling's current step start (or
    /// the common instant of every active premise when `dwelling_index` is
    /// omitted), independent of any civil daylight-saving display offset:
    /// the timestamp a `WeatherTick` must carry for the next step.
    #[pyo3(signature = (dwelling_index=None))]
    pub fn current_timestamp_unix_s(
        &self,
        dwelling_index: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<i64> {
        let fleet = self.acquire()?;
        match dwelling_index {
            Some(index) if !index.is_none() => {
                let index = extract_dwelling_index(index)?;
                fleet
                    .current_timestamp_unix_s(index)
                    .map_err(steppable_error_to_py_err)
            }
            _ => fleet
                .aligned_current_timestamp_unix_s()
                .map_err(steppable_error_to_py_err),
        }
    }

    /// The common exact UTC epoch second of the fleet's active dwellings:
    /// the instant a broadcast `WeatherTick` must carry.
    pub fn aligned_current_timestamp_unix_s(&self) -> PyResult<i64> {
        let fleet = self.acquire()?;
        fleet
            .aligned_current_timestamp_unix_s()
            .map_err(steppable_error_to_py_err)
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use hares_core::{DwellingConfig, DwellingSettings};
    use hares_fleet::FleetBatchFailure;
    use hares_input::{DefaultsSource, Frequency, InputSource, Selection, WeatherInput};
    use hares_types::HaresError;
    use hares_types::panic_hook::PanicHookGuard;
    use pyo3::Python;
    use pyo3::exceptions::{PyIndexError, PyRuntimeError, PyValueError};
    use pyo3::pybacked::PyBackedBytes;
    use pyo3::types::PyTypeMethods;
    use pyo3::types::{PyAnyMethods, PyBytes, PyCapsule, PyDict, PyList, PyTuple};
    use pyo3_arrow::PyTable;

    use super::batch_failures_to_py;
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
                    hares_fleet::FleetError::HeterogeneousPhysicsProfiles {
                        first_index: 0,
                        first_bldg_id: 1,
                        first_profile: hares_input::PhysicsProfile::Accurate,
                        second_index: 1,
                        second_bldg_id: 2,
                        second_profile: hares_input::PhysicsProfile::Fast,
                    },
                    "HeterogeneousPhysicsProfiles",
                ),
                (
                    hares_fleet::FleetError::ObservationThermalEpochLength {
                        expected: 2,
                        got: 1,
                    },
                    "ObservationThermalEpochLength",
                ),
                (
                    hares_fleet::FleetError::ObservationThermalEpochMismatch {
                        index: 1,
                        bldg_id: 7,
                        required_epoch: 0,
                        current_epoch: 5,
                    },
                    "ObservationThermalEpochMismatch",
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

            let epoch_length =
                steppable_error_to_py_err(hares_fleet::FleetError::ObservationThermalEpochLength {
                    expected: 2,
                    got: 1,
                });
            let epoch_length_message = epoch_length.value(py).to_string();
            assert!(
                epoch_length_message.contains("1 entries")
                    && epoch_length_message.contains("2 dwelling plans"),
                "the message names both counts: {epoch_length_message}"
            );
            let epoch_mismatch = steppable_error_to_py_err(
                hares_fleet::FleetError::ObservationThermalEpochMismatch {
                    index: 1,
                    bldg_id: 7,
                    required_epoch: 0,
                    current_epoch: 5,
                },
            );
            let epoch_mismatch_message = epoch_mismatch.value(py).to_string();
            assert!(
                epoch_mismatch_message.contains("dwelling 7 at index 1")
                    && epoch_mismatch_message.contains("thermal epoch 0")
                    && epoch_mismatch_message.contains("epoch 5"),
                "the message names bldg_id, index, and both epochs: {epoch_mismatch_message}"
            );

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

    #[test]
    fn memory_budget_refusals_carry_structured_attributes_on_both_mappers() {
        use hares_fleet::{FleetError, MemoryComponent};

        Python::attach(|py| {
            let make_error = || FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::Checkpoint,
                budget_bytes: 1_000_000,
                accounted_bytes: 800_000,
                attempted_bytes: 1_200_000,
                fixed_reserve_bytes: 65_536,
                home_index: Some(2),
                bldg_id: Some(17),
                homes_admitted: 3,
                detail: "snapshot frame".to_string(),
            };
            let assert_attrs = |py_err: pyo3::PyErr, label: &str| {
                assert!(
                    py_err
                        .get_type(py)
                        .is_subclass_of::<HaresSimulationError>()
                        .expect("subclass check"),
                    "{label} maps to HaresSimulationError"
                );
                let value = py_err.value(py);
                let attr = |name: &str| {
                    value
                        .getattr(name)
                        .unwrap_or_else(|_| panic!("{label} carries '{name}'"))
                };
                assert_eq!(
                    attr("component")
                        .extract::<String>()
                        .expect("component str"),
                    "checkpoint"
                );
                assert_eq!(
                    attr("budget_bytes").extract::<u64>().expect("budget"),
                    1_000_000
                );
                assert_eq!(
                    attr("accounted_bytes").extract::<u64>().expect("accounted"),
                    800_000
                );
                assert_eq!(
                    attr("attempted_bytes").extract::<u64>().expect("attempted"),
                    1_200_000
                );
                assert_eq!(
                    attr("fixed_reserve_bytes")
                        .extract::<u64>()
                        .expect("reserve"),
                    65_536
                );
                assert_eq!(
                    attr("home_index")
                        .extract::<Option<usize>>()
                        .expect("home index"),
                    Some(2)
                );
                assert_eq!(
                    attr("bldg_id").extract::<Option<i64>>().expect("bldg id"),
                    Some(17)
                );
                assert_eq!(
                    attr("homes_admitted").extract::<usize>().expect("admitted"),
                    3
                );
            };
            assert_attrs(steppable_error_to_py_err(make_error()), "steppable");
            let fleet_err =
                super::fleet_error_to_py_err(py, make_error()).expect("fleet error conversion");
            assert_attrs(fleet_err, "fleet");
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
                zone_manifest: None,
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
            scratch: Mutex::new(hares_fleet::BatchStepScratch::default()),
            weather_ticks: Mutex::new(Vec::new()),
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

    /// A poisoned scratch lock is the documented `RuntimeError` on both the
    /// `step` and `step_into_buffers` paths; locking the fleet first and then
    /// the scratch keeps the binding's fixed lock order on every call.
    #[test]
    fn poisoned_scratch_lock_raises_runtime_error() {
        let _guard = PanicHookGuard::new();

        fn poison_scratch(fleet: &PySteppableFleet) {
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _held = fleet.scratch.lock().expect("the scratch lock is fresh");
                panic!("poison the scratch lock");
            }));
            assert!(poisoned.is_err(), "the poisoning panic unwinds and poisons");
        }

        fn assert_runtime_error(py: Python<'_>, err: &pyo3::PyErr, label: &str) {
            assert!(
                err.get_type(py)
                    .is_subclass_of::<PyRuntimeError>()
                    .expect("subclass check"),
                "{label} on a poisoned scratch is a RuntimeError, got: {err:?}"
            );
        }

        Python::attach(|py| {
            let step_fleet = steppable_same_offset_fleet();
            poison_scratch(&step_fleet);
            let step = step_fleet
                .step(py, None)
                .expect_err("a poisoned scratch refuses to step");
            assert_runtime_error(py, &step, "step");
            assert!(step_fleet.poisoned.load(Ordering::SeqCst));

            let batch_fleet = steppable_same_offset_fleet();
            let n_dwellings = batch_fleet
                .acquire()
                .expect("the fleet lock is fresh")
                .len();
            let fields = PyList::new(py, ["total_power_w"]).expect("field list");
            let plan = batch_fleet
                .observation_plan(fields.as_any())
                .expect("the observation plan compiles");
            let plan = pyo3::Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (n_dwellings, 1), false);
            let pair = PyTuple::new(py, [plan.into_any(), buffer.clone().into_any().unbind()])
                .expect("the output pair");
            let outputs = PyList::new(py, [pair]).expect("output list");
            poison_scratch(&batch_fleet);
            let err = batch_fleet
                .step_into_buffers(py, outputs.as_any(), None, None, None, None)
                .expect_err("a poisoned scratch refuses to step into buffers");
            assert_runtime_error(py, &err, "step_into_buffers");
            assert!(batch_fleet.poisoned.load(Ordering::SeqCst));
            let written: Vec<u8> = buffer
                .as_any()
                .call_method0("tobytes")
                .expect("tobytes")
                .extract()
                .expect("bytes");
            assert_eq!(
                written,
                vec![0_u8; 8 * n_dwellings],
                "a refused call writes nothing"
            );
        });
    }

    /// The batch failures cross to Python as `FleetStepError` dicts carrying
    /// every field, with a healthy empty failure set yielding an empty list.
    #[test]
    fn batch_failures_become_python_step_error_dicts() {
        Python::attach(|py| {
            let failures = [
                FleetBatchFailure {
                    dwelling_index: 1,
                    bldg_id: 7,
                    error: "step failed".to_string(),
                    skipped: false,
                    observation_index: None,
                },
                FleetBatchFailure {
                    dwelling_index: 0,
                    bldg_id: 6,
                    error: "observation failed".to_string(),
                    skipped: true,
                    observation_index: Some(2),
                },
            ];
            let list = batch_failures_to_py(py, &failures).expect("the list builds");
            let list = list.bind(py);
            assert_eq!(list.len().expect("list length"), 2);

            let first = list
                .get_item(0)
                .expect("first entry")
                .cast_into::<PyDict>()
                .expect("the first entry is a dict");
            assert_eq!(
                first
                    .get_item("dwelling_index")
                    .expect("key present")
                    .extract::<usize>()
                    .expect("usize"),
                1
            );
            assert_eq!(
                first
                    .get_item("bldg_id")
                    .expect("key present")
                    .extract::<i64>()
                    .expect("i64"),
                7
            );
            assert_eq!(
                first
                    .get_item("error")
                    .expect("key present")
                    .extract::<String>()
                    .expect("string"),
                "step failed"
            );
            assert!(
                !first
                    .get_item("skipped")
                    .expect("key present")
                    .extract::<bool>()
                    .expect("bool")
            );
            assert!(
                first
                    .get_item("observation_index")
                    .expect("key present")
                    .is_none(),
                "a step failure carries observation_index None"
            );

            let second = list
                .get_item(1)
                .expect("second entry")
                .cast_into::<PyDict>()
                .expect("the second entry is a dict");
            assert!(
                second
                    .get_item("skipped")
                    .expect("key present")
                    .extract::<bool>()
                    .expect("bool")
            );
            assert_eq!(
                second
                    .get_item("observation_index")
                    .expect("key present")
                    .extract::<usize>()
                    .expect("usize"),
                2
            );

            let empty = batch_failures_to_py(py, &[]).expect("empty list builds");
            assert_eq!(empty.bind(py).len().expect("empty list length"), 0);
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
