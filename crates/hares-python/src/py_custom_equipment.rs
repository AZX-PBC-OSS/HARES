//! Python-implemented custom equipment.
//!
//! `hares.CustomEquipment` is a subclassable base class a Python user
//! implements a physical equipment model on, and `PyEquipmentAdapter` is the
//! real [`hares_equipment::Equipment`] that carries it into the dwelling's
//! simulation loop. The adapter caches the subclass's declaration once, calls
//! its hooks with the GIL re-acquired, and stages every write so a failing
//! hook leaves the engine's ports and the adapter's caches untouched.
//!
//! The views (`EnvironmentView` and its subviews) are frozen snapshots of the
//! Rust environment, and `StepPorts` is the transactional RAII handle a step
//! writes its port contributions and staged telemetry through.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hares_equipment::{
    ComponentRollback, Equipment, EquipmentConfig, EquipmentRollback, apply_identity_write,
};
use hares_types::rng::RngStream;
use hares_types::{
    BusId, CoreOutput, ElectricalService, EnvironmentState, EquipmentDescriptor, EquipmentId,
    FuelType, HaresError, OperatingMode, PortContribution, PortDeclaration, PortSlots, PortType,
    ResolvedParameter, Telemetry, ThermalCategory, Warning, ZoneId, ZoneState,
    ensure_signal_supported,
};
use pyo3::exceptions::{
    PyAttributeError, PyKeyError, PyNotImplementedError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PySet, PyTuple};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::py_actor::{PyMode, PySignal};
use crate::py_bridge::{PyErrorSlot, ReentryGuard, record_py_error};
use crate::py_enums::{PyFuelType, PyThermalCategory};
use crate::py_equipment::{PyCoreOutput, PyEquipmentDescriptor, PyPortDeclaration};
use crate::utils::strict_u16;

/// The default nominal service voltage a custom equipment sees when no
/// resolved electrical service reached its `init`: the North American
/// single-phase line-to-neutral value.
const DEFAULT_NOMINAL_VOLTAGE_V: f64 = 120.0;

/// The envelope version of a custom equipment's checkpoint blob, passed to
/// [`hares_equipment::serial::try_save_versioned`]. It gates the blob's
/// shape independently of the outer checkpoint's `CHECKPOINT_VERSION`: a
/// field added or removed here bumps this token so a blob written by an
/// older adapter is rejected with a version mismatch naming the equipment.
const PY_EQUIPMENT_ENVELOPE_VERSION: u32 = 1;

/// The magic tag at the head of a custom equipment's checkpoint payload: a
/// blob that decodes with the right version and CRC but a different tag is
/// not one this adapter wrote.
const PY_EQUIPMENT_BLOB_MAGIC: [u8; 4] = *b"HPYE";

/// The checkpoint payload one custom equipment stores inside the opaque
/// `EquipmentStateCheckpoint.blob`.
///
/// The envelope version and CRC-32/ISCSI come from
/// [`hares_equipment::serial::try_save_versioned`]; `magic` tags the payload,
/// `user_checkpoint_version` is the subclass's own format version, and
/// `descriptor_fingerprint` is a deterministic SHA-256 of the declaration so
/// a checkpoint cannot be restored onto a differently-declared equipment.
/// The cached `core_output`, `telemetry`, `current_mode` and
/// `stored_energy_j` are the adapter's committed state, restored only after
/// every check passes and the subclass's `load_state` accepts its bytes.
#[derive(Debug, Serialize, Deserialize)]
struct PyEquipmentBlob {
    magic: [u8; 4],
    user_checkpoint_version: u32,
    descriptor_fingerprint: [u8; 32],
    user_state: Vec<u8>,
    core_output: CoreOutput,
    telemetry: Telemetry,
    current_mode: OperatingMode,
    stored_energy_j: Option<f64>,
}

// ---------------------------------------------------------------------------
// Staged telemetry
// ---------------------------------------------------------------------------

/// The per-hook staging a custom equipment's `set_output`/`clear_output`/
/// `set_stored_energy_j` write into. Installed by the adapter around `init`
/// and `step`, taken back after the call, and committed only when the whole
/// hook succeeded.
struct Staging {
    /// Declared key name to dense slot index.
    keys: Arc<HashMap<String, usize>>,
    /// Per-slot nullability, parallel to the declared telemetry fields.
    nullable: Arc<Vec<bool>>,
    /// Per-slot staged value: `Some(v)` publishes, `None` withdraws or omits.
    values: Vec<Option<f64>>,
    /// `Some(Some(v))` sets the stored energy, `Some(None)` clears it, `None`
    /// leaves it untouched.
    stored_energy_j: Option<Option<f64>>,
}

// ---------------------------------------------------------------------------
// Base class
// ---------------------------------------------------------------------------

/// The subclassable base class of a Python custom equipment model. The
/// read-only identity properties are populated by the adapter before `init`;
/// the required `descriptor` and `step` hooks and the optional hooks are
/// overridden by the subclass.
#[pyclass(subclass, name = "CustomEquipment")]
pub struct PyCustomEquipment {
    /// The single-owner guard shared with the adapter: `true` while an
    /// adapter owns this instance, cleared without the GIL when the adapter
    /// drops.
    attached: Arc<AtomicBool>,
    /// The adapter's staging context, present only inside `init`/`step`.
    staging: Option<Staging>,
    equipment_id: u32,
    name: String,
    zone: Option<u16>,
    electrical_bus_id: u16,
    current_mode: PyMode,
}

impl Default for PyCustomEquipment {
    fn default() -> Self {
        Self {
            attached: Arc::new(AtomicBool::new(false)),
            staging: None,
            equipment_id: 0,
            name: String::new(),
            zone: None,
            electrical_bus_id: 0,
            current_mode: PyMode::Off,
        }
    }
}

#[pymethods]
impl PyCustomEquipment {
    /// The base constructor accepts and ignores any arguments a Python
    /// subclass's `__init__` receives, so a subclass may declare its own
    /// `__init__(self, ...)` parameters and call `super().__init__()`.
    #[new]
    #[pyo3(signature = (*_args, **_kwargs))]
    fn new(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) -> Self {
        Self::default()
    }

    /// The dwelling-assigned equipment id, populated before `init` and never
    /// the unassigned sentinel 0 inside a hook.
    #[getter]
    fn equipment_id(&self) -> u32 {
        self.equipment_id
    }

    /// The equipment's instance name.
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    /// The zone the equipment's descriptor names, `None` when it names none.
    #[getter]
    fn zone(&self) -> Option<u16> {
        self.zone
    }

    /// The electrical bus the equipment is wired to.
    #[getter]
    fn electrical_bus_id(&self) -> u16 {
        self.electrical_bus_id
    }

    /// The required declaration: the equipment's static metadata, including
    /// its telemetry fields and core capabilities.
    fn descriptor(&self) -> PyResult<PyEquipmentDescriptor> {
        Err(PyNotImplementedError::new_err(
            "CustomEquipment subclasses must override descriptor()",
        ))
    }

    /// The required per-step hook: read the frozen environment and write the
    /// step's port contributions and outputs through `ports`.
    fn step(
        &self,
        _env: &PyEnvironmentView,
        _dt_s: f64,
        _ports: &PyStepPorts,
    ) -> PyResult<PyCoreOutput> {
        Err(PyNotImplementedError::new_err(
            "CustomEquipment subclasses must override step(env, dt_s, ports)",
        ))
    }

    /// The equipment's declared ports. The default declares none.
    fn ports(&self) -> Vec<PyPortDeclaration> {
        Vec::new()
    }

    /// Initialization hook. The default returns `None`, which is accepted
    /// only when the declared core capabilities are satisfied by an empty
    /// output.
    fn init(&self, _context: &PyEquipmentInitContext) -> PyResult<Option<PyCoreOutput>> {
        Ok(None)
    }

    /// Pre-solver preparation. The adapter skips this hook entirely unless the
    /// subclass overrides it, so a simple model never pays a second Python
    /// call per step.
    fn prepare_control(&self, _env: &PyEnvironmentView) {}

    /// The single authoritative control transition. The default returns the
    /// equipment's current operating mode.
    fn update_control(&self, _env: &PyEnvironmentView) -> PyMode {
        self.current_mode
    }

    /// Applies one control signal. The default refuses.
    fn apply_control(&self, _signal: &PySignal) -> PyResult<()> {
        Err(PyNotImplementedError::new_err(
            "this CustomEquipment does not accept control signals",
        ))
    }

    /// Read-only pre-flight check of one control signal. The default accepts
    /// (the engine's Rust capability check runs before it).
    fn validate_control(&self, _signal: &PySignal) {}

    /// Read-only pre-flight check of a candidate electrical service. The
    /// default accepts every service; the adapter skips the call entirely
    /// when the subclass does not override it.
    fn validate_electrical_service(&self, _service: &Bound<'_, PyDict>) {}

    /// The subclass's serialized state. The default holds none.
    fn save_state<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &[])
    }

    /// Restores the subclass's state. The default requires the empty state.
    fn load_state(&self, state: &[u8]) -> PyResult<()> {
        if !state.is_empty() {
            return Err(PyValueError::new_err(
                "this CustomEquipment holds no state: load_state expects b\"\"",
            ));
        }
        Ok(())
    }

    /// The subclass's checkpoint format version.
    fn checkpoint_version(&self) -> u32 {
        1
    }

    /// Whether the equipment draws from an assigned random stream.
    fn uses_rng_stream(&self) -> bool {
        false
    }

    /// Re-derives the equipment's random stream. Only called when
    /// `uses_rng_stream()` is true; the default refuses.
    fn reseed(&self, _seed: &[u8]) -> PyResult<()> {
        Err(PyNotImplementedError::new_err(
            "uses_rng_stream() is true but reseed(seed) is not implemented",
        ))
    }

    /// Rewinds every stochastic schedule source. The default does nothing.
    fn reset_stochastic_state(&self) {}

    /// Publishes one declared telemetry field for the current `init`/`step`.
    fn set_output(&mut self, name: &str, value: f64) -> PyResult<()> {
        let staging = self.active_staging("set_output")?;
        let Some(&index) = staging.keys.get(name) else {
            return Err(PyKeyError::new_err(format!(
                "unknown telemetry field '{name}': declare it in descriptor().telemetry_fields"
            )));
        };
        if !value.is_finite() {
            return Err(PyValueError::new_err(format!(
                "telemetry field '{name}': value must be finite, got {value}"
            )));
        }
        staging.values[index] = Some(value);
        Ok(())
    }

    /// Withdraws one declared nullable telemetry field for the current
    /// `init`/`step`.
    fn clear_output(&mut self, name: &str) -> PyResult<()> {
        let staging = self.active_staging("clear_output")?;
        let Some(&index) = staging.keys.get(name) else {
            return Err(PyKeyError::new_err(format!(
                "unknown telemetry field '{name}': declare it in descriptor().telemetry_fields"
            )));
        };
        if !staging.nullable[index] {
            return Err(PyValueError::new_err(format!(
                "telemetry field '{name}' is not nullable: a non-nullable field must \
                 publish a value every step"
            )));
        }
        staging.values[index] = None;
        Ok(())
    }

    /// Stages the equipment's stored energy for the current `init`/`step`.
    fn set_stored_energy_j(&mut self, joules: Option<f64>) -> PyResult<()> {
        let staging = self.active_staging("set_stored_energy_j")?;
        if let Some(value) = joules
            && (!value.is_finite() || value < 0.0)
        {
            return Err(PyValueError::new_err(format!(
                "stored energy must be finite and non-negative, got {value}"
            )));
        }
        staging.stored_energy_j = Some(joules);
        Ok(())
    }

    fn __reduce__<'py>(&self, _py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Err(PyTypeError::new_err(format!(
            "CustomEquipment instances cannot be pickled: '{}' holds live simulation \
             state; rebuild it and register it with a fresh dwelling",
            self.name
        )))
    }
}

impl PyCustomEquipment {
    fn active_staging(&mut self, method: &str) -> PyResult<&mut Staging> {
        self.staging.as_mut().ok_or_else(|| {
            PyRuntimeError::new_err(format!("{method} is active only inside init() or step()"))
        })
    }
}

// ---------------------------------------------------------------------------
// Frozen environment views
// ---------------------------------------------------------------------------

/// A snapshot of one zone's state.
#[derive(Clone)]
struct ZoneSnapshot {
    id: ZoneId,
    temperature_c: f64,
    humidity_ratio: f64,
    volume_m3: f64,
}

/// A frozen view of one zone.
#[pyclass(frozen, name = "ZoneView")]
pub struct PyZoneView {
    snapshot: ZoneSnapshot,
    pressure_pa: f64,
}

#[pymethods]
impl PyZoneView {
    #[getter]
    fn zone_id(&self) -> u16 {
        self.snapshot.id.0
    }

    #[getter]
    fn temp_c(&self) -> f64 {
        self.snapshot.temperature_c
    }

    #[getter]
    fn humidity_ratio(&self) -> f64 {
        self.snapshot.humidity_ratio
    }

    #[getter]
    fn volume_m3(&self) -> f64 {
        self.snapshot.volume_m3
    }

    #[getter]
    fn relative_humidity(&self) -> f64 {
        hares_physics::psychrometrics::zone_relative_humidity(&self.state(), self.pressure_pa)
    }

    #[getter]
    fn wet_bulb_c(&self) -> f64 {
        hares_physics::psychrometrics::zone_wet_bulb_c(&self.state(), self.pressure_pa)
    }

    fn __repr__(&self) -> String {
        format!(
            "ZoneView(zone_id={}, temp_c={})",
            self.snapshot.id.0, self.snapshot.temperature_c
        )
    }
}

impl PyZoneView {
    fn state(&self) -> ZoneState {
        ZoneState {
            id: self.snapshot.id,
            temperature_c: self.snapshot.temperature_c,
            humidity_ratio: self.snapshot.humidity_ratio,
            volume_m3: self.snapshot.volume_m3,
        }
    }
}

/// The exposed weather fields, snapshotted once per step so the view never
/// clones the unexposed irradiance list.
#[derive(Clone)]
struct WeatherSnapshot {
    outdoor_temp_c: f64,
    outdoor_humidity_ratio: f64,
    outdoor_wet_bulb_c: f64,
    outdoor_enthalpy_j_kg: f64,
    wind_speed_m_s: f64,
    wind_dir_deg: f64,
    ground_temp_c: f64,
    sky_temp_c: f64,
    pressure_kpa: f64,
    ghi_w_m2: f64,
    dni_w_m2: f64,
    dhi_w_m2: f64,
    solar_altitude_deg: f64,
    solar_azimuth_deg: f64,
    mains_temp_c: f64,
}

impl WeatherSnapshot {
    fn from_state(weather: &hares_types::WeatherState) -> Self {
        Self {
            outdoor_temp_c: weather.outdoor_temp_c,
            outdoor_humidity_ratio: weather.outdoor_humidity_ratio,
            outdoor_wet_bulb_c: weather.outdoor_wet_bulb_c,
            outdoor_enthalpy_j_kg: weather.outdoor_enthalpy_j_kg,
            wind_speed_m_s: weather.wind_speed_m_s,
            wind_dir_deg: weather.wind_dir_deg,
            ground_temp_c: weather.ground_temp_c,
            sky_temp_c: weather.sky_temp_c,
            pressure_kpa: weather.pressure_kpa,
            ghi_w_m2: weather.ghi_w_m2,
            dni_w_m2: weather.dni_w_m2,
            dhi_w_m2: weather.dhi_w_m2,
            solar_altitude_deg: weather.solar_altitude_deg,
            solar_azimuth_deg: weather.solar_azimuth_deg,
            mains_temp_c: weather.mains_temp_c,
        }
    }
}

/// A frozen view of the outdoor weather state.
#[pyclass(frozen, name = "WeatherView")]
pub struct PyWeatherView {
    inner: WeatherSnapshot,
}

#[pymethods]
impl PyWeatherView {
    #[getter]
    fn outdoor_temp_c(&self) -> f64 {
        self.inner.outdoor_temp_c
    }
    #[getter]
    fn outdoor_humidity_ratio(&self) -> f64 {
        self.inner.outdoor_humidity_ratio
    }
    #[getter]
    fn outdoor_wet_bulb_c(&self) -> f64 {
        self.inner.outdoor_wet_bulb_c
    }
    #[getter]
    fn outdoor_enthalpy_j_kg(&self) -> f64 {
        self.inner.outdoor_enthalpy_j_kg
    }
    #[getter]
    fn wind_speed_m_s(&self) -> f64 {
        self.inner.wind_speed_m_s
    }
    #[getter]
    fn wind_dir_deg(&self) -> f64 {
        self.inner.wind_dir_deg
    }
    #[getter]
    fn ground_temp_c(&self) -> f64 {
        self.inner.ground_temp_c
    }
    #[getter]
    fn sky_temp_c(&self) -> f64 {
        self.inner.sky_temp_c
    }
    #[getter]
    fn pressure_kpa(&self) -> f64 {
        self.inner.pressure_kpa
    }
    #[getter]
    fn ghi_w_m2(&self) -> f64 {
        self.inner.ghi_w_m2
    }
    #[getter]
    fn dni_w_m2(&self) -> f64 {
        self.inner.dni_w_m2
    }
    #[getter]
    fn dhi_w_m2(&self) -> f64 {
        self.inner.dhi_w_m2
    }
    #[getter]
    fn solar_altitude_deg(&self) -> f64 {
        self.inner.solar_altitude_deg
    }
    #[getter]
    fn solar_azimuth_deg(&self) -> f64 {
        self.inner.solar_azimuth_deg
    }
    #[getter]
    fn mains_temp_c(&self) -> f64 {
        self.inner.mains_temp_c
    }
}

/// A frozen view of the electrical grid state.
#[pyclass(frozen, name = "GridView")]
pub struct PyGridView {
    inner: hares_types::GridState,
}

#[pymethods]
impl PyGridView {
    #[getter]
    fn voltage_pu(&self) -> f64 {
        self.inner.voltage_pu
    }
    #[getter]
    fn frequency_hz(&self) -> f64 {
        self.inner.frequency_hz
    }
    #[getter]
    fn nominal_frequency_hz(&self) -> f64 {
        self.inner.nominal_frequency_hz
    }
    #[getter]
    fn islanded(&self) -> bool {
        self.inner.islanded()
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_voltage_pu(&self, bus_id: u16) -> f64 {
        self.inner.bus_voltage_pu(BusId(bus_id))
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_energized(&self, bus_id: u16) -> bool {
        self.inner.bus_energized(BusId(bus_id))
    }
}

/// A frozen view of the prior step's electrical summary.
#[pyclass(frozen, name = "ElectricalSummaryView")]
pub struct PyElectricalSummaryView {
    inner: hares_types::ElectricalSummary,
}

#[pymethods]
impl PyElectricalSummaryView {
    #[getter]
    fn pv_generation_w(&self) -> f64 {
        self.inner.pv_generation_w
    }
    #[getter]
    fn base_load_w(&self) -> f64 {
        self.inner.base_load_w
    }
    #[getter]
    fn net_grid_w(&self) -> f64 {
        self.inner.net_grid_w
    }
    #[getter]
    fn battery_power_w(&self) -> f64 {
        self.inner.battery_power_w
    }
    #[getter]
    fn ev_power_w(&self) -> f64 {
        self.inner.ev_power_w
    }
    #[getter]
    fn actual_pv_w(&self) -> f64 {
        self.inner.actual_pv_w
    }
}

/// A frozen view of the tariff and greenhouse-gas signals.
#[pyclass(frozen, name = "PriceSignalView")]
pub struct PyPriceSignalView {
    inner: hares_types::PriceSignal,
}

#[pymethods]
impl PyPriceSignalView {
    #[getter]
    fn electricity_price(&self) -> Option<f64> {
        self.inner.electricity_price
    }
    #[getter]
    fn export_price(&self) -> Option<f64> {
        self.inner.export_price
    }
    #[getter]
    fn ghg_intensity(&self) -> Option<f64> {
        self.inner.ghg_intensity
    }
}

/// The frozen, typed environment a custom equipment's hooks read.
#[pyclass(frozen, name = "EnvironmentView")]
pub struct PyEnvironmentView {
    zones: Vec<ZoneSnapshot>,
    pressure_pa: f64,
    weather: WeatherSnapshot,
    grid: hares_types::GridState,
    electrical: hares_types::ElectricalSummary,
    price_signal: hares_types::PriceSignal,
    current_time: chrono::DateTime<chrono::FixedOffset>,
    time_res_s: f64,
}

impl PyEnvironmentView {
    fn from_state(env: &EnvironmentState) -> Self {
        Self {
            zones: env
                .zones
                .iter()
                .map(|zone| ZoneSnapshot {
                    id: zone.id,
                    temperature_c: zone.temperature_c,
                    humidity_ratio: zone.humidity_ratio,
                    volume_m3: zone.volume_m3,
                })
                .collect(),
            pressure_pa: env.weather.pressure_pa(),
            weather: WeatherSnapshot::from_state(&env.weather),
            grid: env.grid.clone(),
            electrical: env.electrical.clone(),
            price_signal: env.price_signal.clone(),
            current_time: env.current_time,
            time_res_s: env.time_step_secs(),
        }
    }

    fn find_zone(&self, zone_id: u16) -> PyResult<PyZoneView> {
        let id = ZoneId(zone_id);
        self.zones
            .iter()
            .find(|zone| zone.id == id)
            .map(|snapshot| PyZoneView {
                snapshot: snapshot.clone(),
                pressure_pa: self.pressure_pa,
            })
            .ok_or_else(|| PyKeyError::new_err(format!("no zone with id {zone_id}")))
    }
}

#[pymethods]
impl PyEnvironmentView {
    #[getter]
    fn zones<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let views: Vec<PyZoneView> = self
            .zones
            .iter()
            .map(|snapshot| PyZoneView {
                snapshot: snapshot.clone(),
                pressure_pa: self.pressure_pa,
            })
            .collect();
        PyTuple::new(py, views)
    }

    fn zone(&self, zone_id: u16) -> PyResult<PyZoneView> {
        self.find_zone(zone_id)
    }

    #[getter]
    fn weather(&self) -> PyWeatherView {
        PyWeatherView {
            inner: self.weather.clone(),
        }
    }

    #[getter]
    fn grid(&self) -> PyGridView {
        PyGridView {
            inner: self.grid.clone(),
        }
    }

    #[getter]
    fn electrical(&self) -> PyElectricalSummaryView {
        PyElectricalSummaryView {
            inner: self.electrical.clone(),
        }
    }

    #[getter]
    fn price_signal(&self) -> PyPriceSignalView {
        PyPriceSignalView {
            inner: self.price_signal.clone(),
        }
    }

    #[getter]
    fn current_time(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::conversions::naive_chrono_to_py_datetime(py, self.current_time.naive_local())
    }

    #[getter]
    fn time_res_s(&self) -> f64 {
        self.time_res_s
    }
}

/// The context a custom equipment's `init` hook reads: its assigned identity,
/// wiring and the dwelling's zone list.
#[pyclass(frozen, name = "EquipmentInitContext")]
pub struct PyEquipmentInitContext {
    equipment_id: u32,
    name: String,
    zone: Option<u16>,
    electrical_bus_id: u16,
    zone_ids: Vec<u16>,
    nominal_voltage_v: f64,
    nominal_frequency_hz: f64,
    rng_seed: Option<Vec<u8>>,
}

#[pymethods]
impl PyEquipmentInitContext {
    #[getter]
    fn equipment_id(&self) -> u32 {
        self.equipment_id
    }
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }
    #[getter]
    fn zone(&self) -> Option<u16> {
        self.zone
    }
    #[getter]
    fn electrical_bus_id(&self) -> u16 {
        self.electrical_bus_id
    }
    #[getter]
    fn zone_ids(&self) -> Vec<u16> {
        self.zone_ids.clone()
    }
    #[getter]
    fn nominal_voltage_v(&self) -> f64 {
        self.nominal_voltage_v
    }
    #[getter]
    fn nominal_frequency_hz(&self) -> f64 {
        self.nominal_frequency_hz
    }
    #[getter]
    fn rng_seed<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.rng_seed.as_ref().map(|seed| PyBytes::new(py, seed))
    }
}

// ---------------------------------------------------------------------------
// Transactional step ports
// ---------------------------------------------------------------------------

/// The pre-step electrical totals of one bus, read back through the read-only
/// `bus_*` accessors.
#[derive(Clone, Copy)]
struct BusSnapshot {
    load_w: f64,
    generation_w: f64,
    reactive_var: f64,
}

struct StepPortsState {
    contributions: Vec<PortContribution>,
    electrical_buses: HashSet<BusId>,
    thermal_zones: HashSet<ZoneId>,
    humidity_zones: HashSet<ZoneId>,
    explicit_latent_zones: HashSet<ZoneId>,
    has_fuel: bool,
    snapshots: HashMap<BusId, BusSnapshot>,
}

/// The transactional handle a custom equipment's `step` writes through.
///
/// Contributions are staged here and committed by the adapter only after the
/// whole hook succeeded, so a hook that raises after writing leaves the
/// engine's port slots untouched. The handle is deactivated when the hook
/// returns; a leaked reference then raises `RuntimeError` on any write.
#[pyclass(name = "StepPorts")]
pub struct PyStepPorts {
    active: AtomicBool,
    state: Mutex<StepPortsState>,
}

impl PyStepPorts {
    fn new(
        declarations: &[PortDeclaration],
        slots: &PortSlots,
        automatic_thermal_zones: &HashSet<ZoneId>,
    ) -> Self {
        let mut electrical_buses = HashSet::new();
        let mut thermal_zones = HashSet::new();
        let mut humidity_zones = HashSet::new();
        let mut has_fuel = false;
        for decl in declarations {
            match decl.port_type {
                PortType::Electrical => {
                    electrical_buses.insert(decl.electrical_bus_id.unwrap_or(BusId::MAIN));
                }
                PortType::Thermal => {
                    if let Some(zone) = decl.zone
                        && !automatic_thermal_zones.contains(&zone)
                    {
                        // The humidity channel's implicit latent-energy port
                        // is engine wiring, not authorization for a user
                        // write to an undeclared thermal port.
                        thermal_zones.insert(zone);
                    }
                }
                PortType::Humidity => {
                    if let Some(zone) = decl.zone {
                        humidity_zones.insert(zone);
                    }
                }
                PortType::Fuel => has_fuel = true,
                // Fluid and custom ports are rejected at adapter construction,
                // so they never reach a live StepPorts.
                PortType::Fluid | PortType::Custom => {}
            }
        }
        // Reads are not write authorization: every live bus is observable,
        // including for a model that contributes no electrical port itself.
        let mut snapshots = HashMap::new();
        snapshots.insert(BusId::MAIN, bus_snapshot(slots, BusId::MAIN));
        for sub_bus in &slots.electrical_sub_buses {
            snapshots.insert(sub_bus.bus_id, bus_snapshot(slots, sub_bus.bus_id));
        }
        Self {
            active: AtomicBool::new(true),
            state: Mutex::new(StepPortsState {
                contributions: Vec::new(),
                electrical_buses,
                thermal_zones,
                humidity_zones,
                explicit_latent_zones: HashSet::new(),
                has_fuel,
                snapshots,
            }),
        }
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }

    fn take_contributions(&self) -> Vec<PortContribution> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let explicit_latent_zones = std::mem::take(&mut state.explicit_latent_zones);
        let mut contributions = std::mem::take(&mut state.contributions);
        let automatic: Vec<PortContribution> = contributions
            .iter()
            .filter_map(|contribution| match contribution {
                PortContribution::Humidity {
                    zone,
                    moisture_mass_flow_kg_s,
                    ..
                } if !explicit_latent_zones.contains(zone) => Some(PortContribution::Thermal {
                    zone: *zone,
                    sensible_gain_w: 0.0,
                    radiant_gain_w: 0.0,
                    latent_gain_w: *moisture_mass_flow_kg_s
                        * hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG,
                    category: if *moisture_mass_flow_kg_s >= 0.0 {
                        ThermalCategory::InternalGain
                    } else {
                        ThermalCategory::HvacDehumidification
                    },
                }),
                _ => None,
            })
            .collect();
        contributions.extend(automatic);
        contributions
    }

    fn require_active(&self, method: &str) -> PyResult<()> {
        if self.active.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(PyRuntimeError::new_err(format!(
                "{method} was called on a StepPorts handle after step() returned"
            )))
        }
    }
}

fn bus_snapshot(slots: &PortSlots, bus: BusId) -> BusSnapshot {
    match slots.electrical_on_bus(bus) {
        Some(acc) => BusSnapshot {
            load_w: acc.load_power_w,
            generation_w: acc.generation_power_w,
            reactive_var: acc.reactive_power_var,
        },
        None => BusSnapshot {
            load_w: 0.0,
            generation_w: 0.0,
            reactive_var: 0.0,
        },
    }
}

fn validate_finite(value: f64, field: &str) -> PyResult<()> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(PyValueError::new_err(format!(
            "{field} must be finite, got {value}"
        )))
    }
}

fn extract_step_bus_id(value: &Bound<'_, PyAny>) -> PyResult<u16> {
    strict_u16(value, "StepPorts: bus_id")
}

fn extract_step_zone(value: &Bound<'_, PyAny>) -> PyResult<u16> {
    strict_u16(value, "StepPorts: zone")
}

#[pymethods]
impl PyStepPorts {
    #[pyo3(signature = (active_power_w, reactive_power_var=0.0, *, bus_id=0))]
    fn add_electrical(
        &self,
        active_power_w: f64,
        reactive_power_var: f64,
        #[pyo3(from_py_with = extract_step_bus_id)] bus_id: u16,
    ) -> PyResult<()> {
        self.require_active("add_electrical")?;
        validate_finite(active_power_w, "active_power_w")?;
        validate_finite(reactive_power_var, "reactive_power_var")?;
        let bus = BusId(bus_id);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.electrical_buses.contains(&bus) {
            return Err(PyValueError::new_err(format!(
                "electrical bus {bus_id} is not declared: declare \
                 PortDeclaration.electrical(bus_id={bus_id}) in ports()"
            )));
        }
        state.contributions.push(PortContribution::Electrical {
            active_power_w,
            reactive_power_var,
            bus_id: bus,
            switchover_unserved_w: 0.0,
        });
        Ok(())
    }

    #[pyo3(signature = (
        zone,
        *,
        sensible_w=0.0,
        radiant_w=0.0,
        latent_w=0.0,
        category=PyThermalCategory::InternalGain
    ))]
    fn add_thermal(
        &self,
        #[pyo3(from_py_with = extract_step_zone)] zone: u16,
        sensible_w: f64,
        radiant_w: f64,
        latent_w: f64,
        category: PyThermalCategory,
    ) -> PyResult<()> {
        self.require_active("add_thermal")?;
        validate_finite(sensible_w, "sensible_w")?;
        validate_finite(radiant_w, "radiant_w")?;
        validate_finite(latent_w, "latent_w")?;
        let zone_id = ZoneId(zone);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.thermal_zones.contains(&zone_id) {
            return Err(PyValueError::new_err(format!(
                "thermal zone {zone} is not declared: declare \
                 PortDeclaration.thermal(zone={zone}) in ports()"
            )));
        }
        if latent_w != 0.0 {
            state.explicit_latent_zones.insert(zone_id);
        }
        state.contributions.push(PortContribution::Thermal {
            zone: zone_id,
            sensible_gain_w: sensible_w,
            radiant_gain_w: radiant_w,
            latent_gain_w: latent_w,
            category: ThermalCategory::from(category),
        });
        Ok(())
    }

    fn add_shortwave(
        &self,
        #[pyo3(from_py_with = extract_step_zone)] zone: u16,
        shortwave_w: f64,
    ) -> PyResult<()> {
        self.require_active("add_shortwave")?;
        validate_finite(shortwave_w, "shortwave_w")?;
        let zone_id = ZoneId(zone);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.thermal_zones.contains(&zone_id) {
            return Err(PyValueError::new_err(format!(
                "short-wave zone {zone} is not declared: declare \
                 PortDeclaration.thermal(zone={zone}) in ports()"
            )));
        }
        state.contributions.push(PortContribution::ShortWave {
            zone: zone_id,
            shortwave_gain_w: shortwave_w,
        });
        Ok(())
    }

    fn add_humidity(
        &self,
        #[pyo3(from_py_with = extract_step_zone)] zone: u16,
        moisture_mass_flow_kg_s: f64,
    ) -> PyResult<()> {
        self.require_active("add_humidity")?;
        validate_finite(moisture_mass_flow_kg_s, "moisture_mass_flow_kg_s")?;
        let zone_id = ZoneId(zone);
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.humidity_zones.contains(&zone_id) {
            return Err(PyValueError::new_err(format!(
                "humidity zone {zone} is not declared: declare \
                 PortDeclaration.humidity(zone={zone}) in ports()"
            )));
        }
        state.contributions.push(PortContribution::Humidity {
            zone: zone_id,
            moisture_mass_flow_kg_s,
            paired_latent_gain_w: moisture_mass_flow_kg_s
                * hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG,
        });
        Ok(())
    }

    fn add_fuel(&self, fuel_type: PyFuelType, consumption_w: f64) -> PyResult<()> {
        self.require_active("add_fuel")?;
        validate_finite(consumption_w, "consumption_w")?;
        let fuel = FuelType::from(fuel_type);
        if fuel == FuelType::None {
            return Err(PyValueError::new_err(
                "fuel_type NoFuel cannot carry a fuel consumption",
            ));
        }
        if consumption_w < 0.0 {
            return Err(PyValueError::new_err(format!(
                "fuel consumption must be non-negative, got {consumption_w}"
            )));
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.has_fuel {
            return Err(PyValueError::new_err(
                "no fuel port is declared: declare PortDeclaration.fuel() in ports()",
            ));
        }
        state.contributions.push(PortContribution::Fuel {
            fuel_type: fuel,
            consumption_w,
        });
        Ok(())
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_load_w(&self, bus_id: u16) -> PyResult<f64> {
        self.require_active("bus_load_w")?;
        Ok(self.snapshot(BusId(bus_id)).load_w)
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_generation_w(&self, bus_id: u16) -> PyResult<f64> {
        self.require_active("bus_generation_w")?;
        Ok(self.snapshot(BusId(bus_id)).generation_w)
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_net_active_w(&self, bus_id: u16) -> PyResult<f64> {
        self.require_active("bus_net_active_w")?;
        let snapshot = self.snapshot(BusId(bus_id));
        Ok(snapshot.load_w + snapshot.generation_w)
    }

    #[pyo3(signature = (bus_id=0))]
    fn bus_reactive_var(&self, bus_id: u16) -> PyResult<f64> {
        self.require_active("bus_reactive_var")?;
        Ok(self.snapshot(BusId(bus_id)).reactive_var)
    }
}

impl PyStepPorts {
    fn snapshot(&self, bus: BusId) -> BusSnapshot {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.snapshots.get(&bus).copied().unwrap_or(BusSnapshot {
            load_w: 0.0,
            generation_w: 0.0,
            reactive_var: 0.0,
        })
    }
}

// ---------------------------------------------------------------------------
// The Equipment adapter
// ---------------------------------------------------------------------------

/// The real `Equipment` over a Python `CustomEquipment`. Every read-only
/// trait getter answers from a Rust cache with zero GIL acquisition; the
/// hooks that must run Python re-acquire the GIL, guard against re-entry and
/// catch panics.
pub struct PyEquipmentAdapter {
    obj: Py<PyAny>,
    error_slot: PyErrorSlot,
    attached: Arc<AtomicBool>,
    descriptor: EquipmentDescriptor,
    ports: Arc<[PortDeclaration]>,
    automatic_thermal_zones: Arc<HashSet<ZoneId>>,
    telemetry: Telemetry,
    telemetry_slots: Vec<hares_types::TelemetrySlot>,
    telemetry_keys: Arc<HashMap<String, usize>>,
    telemetry_nullable: Arc<Vec<bool>>,
    core_output: CoreOutput,
    mode: OperatingMode,
    stored_energy_j: Option<f64>,
    initialized: bool,
    electrical_service: Option<ElectricalService>,
    rng_stream: Option<RngStream>,
    has_prepare_control: bool,
    has_update_control: bool,
    has_validate_control: bool,
    has_validate_electrical_service: bool,
    has_apply_control: bool,
    has_reset_stochastic_state: bool,
    uses_rng_stream: bool,
    pending_error: Option<HaresError>,
    warnings: Vec<Warning>,
    /// The state a failed `load_state` restores: the subclass's attribute
    /// namespace and the adapter's committed caches as of the most recent
    /// `save_state`. The core captures every equipment's state before loading
    /// any, so this is the whole checkpoint transaction's pre-restore point;
    /// a per-call snapshot would instead capture whatever an earlier load in
    /// the transaction already wrote.
    rollback: Mutex<Option<RollbackPoint>>,
}

impl PyEquipmentAdapter {
    fn record_host_error(&self, operation: &str, err: PyErr) -> HaresError {
        let message = Python::attach(|_py| {
            let _guard = ReentryGuard::new();
            err.to_string()
        });
        record_py_error(&self.error_slot, err);
        HaresError::HostEquipment {
            equipment: self.descriptor.name.clone(),
            operation: operation.to_string(),
            message,
        }
    }

    fn panicked(&self, operation: &str, payload: Box<dyn std::any::Any + Send>) -> HaresError {
        HaresError::HostEquipment {
            equipment: self.descriptor.name.clone(),
            operation: operation.to_string(),
            message: format!(
                "the Python {operation} hook panicked: {}",
                hares_types::panic_hook::panic_payload_to_string(payload)
            ),
        }
    }

    /// Runs a Python hook that takes no staged output: acquires the GIL,
    /// marks re-entry, catches a Rust panic, and converts a Python exception
    /// into a fail-closed host error with the original exception recorded.
    fn call_python<R>(
        &self,
        operation: &str,
        f: impl FnOnce(Python<'_>) -> PyResult<R>,
    ) -> Result<R, HaresError> {
        let outcome = Python::attach(|py| {
            let _guard = ReentryGuard::new();
            catch_unwind(AssertUnwindSafe(|| f(py)))
        });
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(self.record_host_error(operation, err)),
            Err(payload) => Err(self.panicked(operation, payload)),
        }
    }

    /// Installs the staging context on the Python object. The value buffer is
    /// allocated per hook: the GIL acquisition and the Python call dominate,
    /// and a fresh buffer cannot leak partial state across a failed hook.
    fn begin_staging(&mut self, py: Python<'_>) -> PyResult<()> {
        let bound = self.obj.bind(py);
        let base = bound.cast::<PyCustomEquipment>().map_err(|err| {
            PyTypeError::new_err(format!(
                "a custom equipment must be a CustomEquipment instance: {err}"
            ))
        })?;
        let values = vec![None; self.telemetry_nullable.len()];
        let mut base = base.borrow_mut();
        // Identity assignment happens after adapter construction and before
        // `init`, so mirror the final values onto the Python instance here.
        base.equipment_id = self.descriptor.id.0;
        base.name = self.descriptor.name.clone();
        base.zone = self.descriptor.zone.map(|zone| zone.0);
        base.electrical_bus_id = electrical_bus_of(&self.ports).0;
        // The base's `current_mode` mirrors the adapter's cached mode, so a
        // subclass calling `super().update_control(env)` reads the mode from
        // before this step rather than a stale default.
        base.current_mode = PyMode::from(self.mode);
        base.staging = Some(Staging {
            keys: Arc::clone(&self.telemetry_keys),
            nullable: Arc::clone(&self.telemetry_nullable),
            values,
            stored_energy_j: None,
        });
        Ok(())
    }

    /// Takes the staging context back off the Python object.
    fn end_staging(&mut self, py: Python<'_>) -> PyResult<Staging> {
        let bound = self.obj.bind(py);
        let base = bound.cast::<PyCustomEquipment>().map_err(|err| {
            PyTypeError::new_err(format!(
                "a custom equipment must be a CustomEquipment instance: {err}"
            ))
        })?;
        let mut base = base.borrow_mut();
        let staging = base.staging.take().ok_or_else(|| {
            PyRuntimeError::new_err("internal error: the custom equipment staging context was lost")
        })?;
        Ok(staging)
    }

    /// Validates and commits one hook's staged telemetry: a non-nullable
    /// field omitted this step fails closed, a nullable one is withdrawn so
    /// the output cell reads null with no stale carry-forward.
    fn validate_staged_telemetry(&self, staging: &Staging) -> Result<(), HaresError> {
        for (index, value) in staging.values.iter().enumerate() {
            if value.is_none() && !self.telemetry_nullable[index] {
                let key = self
                    .telemetry
                    .keys()
                    .nth(index)
                    .unwrap_or("<unknown>")
                    .to_string();
                return Err(HaresError::HostEquipment {
                    equipment: self.descriptor.name.clone(),
                    operation: "step".to_string(),
                    message: format!(
                        "telemetry field '{key}' is not nullable and was not published \
                         this step: publish it with set_output()"
                    ),
                });
            }
        }
        Ok(())
    }

    fn commit_staged_telemetry(&mut self, staging: &Staging) {
        for (index, value) in staging.values.iter().enumerate() {
            match value {
                Some(v) => {
                    let slot = self.telemetry_slots[index];
                    let _ = self.telemetry.set_slot(slot, *v);
                }
                None => {
                    // Only a nullable field withdraws; a non-nullable one was
                    // already rejected by `validate_staged_telemetry`.
                    if self.telemetry_nullable[index] {
                        let key = self.telemetry.keys().nth(index).map(str::to_string);
                        if let Some(key) = key {
                            self.telemetry.remove(&key);
                        }
                    }
                }
            }
        }
        if let Some(stored) = staging.stored_energy_j {
            self.stored_energy_j = stored;
        }
    }

    fn apply_operating_mode(&mut self, output: &CoreOutput) -> Result<(), PyErr> {
        if let Some(mode) = output.state.operating_mode {
            self.write_base_mode(mode)?;
            self.mode = mode;
        }
        Ok(())
    }

    /// Applies the staged port contributions to `slots` atomically: a failure
    /// leaves the live port slots untouched.
    fn commit_contributions(
        &self,
        contributions: &[PortContribution],
        output: &CoreOutput,
        slots: &mut PortSlots,
    ) -> Result<(), HaresError> {
        let pre_electrical = slots.electrical_totals();
        let mut candidate = slots.clone();
        for contribution in contributions {
            candidate
                .accumulate(contribution)
                .map_err(|err| HaresError::HostEquipment {
                    equipment: self.descriptor.name.clone(),
                    operation: "step".to_string(),
                    message: format!("port contribution rejected: {err}"),
                })?;
        }
        let validation = hares_types::validate_port_core_electrical_consistency(
            &self.descriptor,
            output,
            pre_electrical,
            &candidate.electrical_totals(),
        )
        .and_then(|()| {
            hares_types::validate_port_core_thermal_consistency(
                &self.descriptor,
                output,
                slots,
                &candidate,
                None,
            )
        });
        validation.map_err(|err| HaresError::HostEquipment {
            equipment: self.descriptor.name.clone(),
            operation: "validate_step".to_string(),
            message: err.to_string(),
        })?;
        slots.copy_into(&candidate);
        Ok(())
    }
}

impl Equipment for PyEquipmentAdapter {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> hares_equipment::Result<()> {
        apply_identity_write(self.initialized, &mut self.descriptor, id)
    }

    fn is_initialized(&self) -> bool {
        self.initialized
    }

    fn mark_initialized(&mut self) {
        self.initialized = true;
    }

    fn unmark_initialized(&mut self) {
        self.initialized = false;
    }

    fn set_electrical_service(&mut self, service: ElectricalService) {
        self.electrical_service = Some(service);
    }

    fn validate_electrical_service(
        &self,
        service: ElectricalService,
    ) -> hares_equipment::Result<Vec<hares_equipment::ElectricalServiceWarning>> {
        if !self.has_validate_electrical_service {
            return Ok(Vec::new());
        }
        self.call_python("validate_electrical_service", |py| {
            let service_dict = crate::utils::resolved_electrical_service_to_py(py, &service)?;
            self.obj
                .bind(py)
                .call_method1("validate_electrical_service", (service_dict,))
                .map(|_| ())
        })?;
        Ok(Vec::new())
    }

    fn init(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> hares_equipment::Result<()> {
        self.rng_stream = config.rng_stream;
        let context = PyEquipmentInitContext {
            equipment_id: self.descriptor.id.0,
            name: self.descriptor.name.clone(),
            zone: self.descriptor.zone.map(|zone| zone.0),
            electrical_bus_id: electrical_bus_of(&self.ports).0,
            zone_ids: env.zones.iter().map(|zone| zone.id.0).collect(),
            nominal_voltage_v: self
                .electrical_service
                .as_ref()
                .map_or(DEFAULT_NOMINAL_VOLTAGE_V, |service| {
                    service.line_to_neutral_v
                }),
            nominal_frequency_hz: env.grid.nominal_frequency_hz,
            rng_seed: self
                .rng_stream
                .map(|stream| python_rng_seed(stream).to_vec()),
        };

        type InitSuccess = (CoreOutput, Staging, Vec<Warning>);

        enum InitCall {
            Returned(Box<InitSuccess>),
            Raised(PyErr),
            Panicked(String),
        }

        let call = Python::attach(|py| {
            let _guard = ReentryGuard::new();
            let installed = catch_unwind(AssertUnwindSafe(
                || -> PyResult<(CoreOutput, Staging, Vec<Warning>)> {
                    let context_obj = Py::new(py, context)?;
                    self.begin_staging(py)?;
                    // Take the staging back before propagating a hook error,
                    // so a failed `init` cannot leave a live staging context
                    // on the instance.
                    let raw = self.obj.bind(py).call_method1("init", (context_obj,));
                    let staging = self.end_staging(py)?;
                    let returned = raw?;
                    let output = if returned.is_none() {
                        CoreOutput::default()
                    } else {
                        returned.extract::<PyRef<PyCoreOutput>>()?.to_rust()
                    };
                    let mut warnings = Vec::new();
                    hares_types::validate_core_contract(&self.descriptor, &output, &mut warnings)
                        .map_err(|err| {
                        PyValueError::new_err(format!("init returned an invalid CoreOutput: {err}"))
                    })?;
                    // `init` establishes the initial publication: an omitted
                    // field keeps its initial value rather than failing, so a
                    // model with no initial reading is expressible. The
                    // per-step completeness contract applies to `step` alone.
                    Ok((output, staging, warnings))
                },
            ));
            match installed {
                Ok(Ok(success)) => InitCall::Returned(Box::new(success)),
                Ok(Err(err)) => InitCall::Raised(err),
                Err(payload) => {
                    InitCall::Panicked(hares_types::panic_hook::panic_payload_to_string(payload))
                }
            }
        });

        match call {
            InitCall::Returned(success) => {
                let (output, staging, warnings) = *success;
                self.apply_operating_mode(&output)
                    .map_err(|err| self.record_host_error("init", err))?;
                self.commit_staged_telemetry(&staging);
                self.core_output = output;
                self.warnings.extend(warnings);
                Ok(())
            }
            InitCall::Raised(err) => Err(self.record_host_error("init", err)),
            InitCall::Panicked(message) => Err(HaresError::HostEquipment {
                equipment: self.descriptor.name.clone(),
                operation: "init".to_string(),
                message,
            }),
        }
    }

    fn prepare_control(&mut self, env: &EnvironmentState) {
        if !self.has_prepare_control {
            return;
        }
        let env_view = PyEnvironmentView::from_state(env);
        if let Err(err) = self.call_python("prepare_control", |py| {
            let env_obj = Py::new(py, env_view)?;
            self.obj
                .bind(py)
                .call_method1("prepare_control", (env_obj,))
                .map(|_| ())
        }) {
            self.pending_error = Some(err);
        }
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        if !self.has_update_control {
            return self.mode;
        }
        let env_view = PyEnvironmentView::from_state(env);
        match self.call_python("update_control", |py| {
            let env_obj = Py::new(py, env_view)?;
            let returned = self
                .obj
                .bind(py)
                .call_method1("update_control", (env_obj,))?;
            Ok(returned.extract::<PyMode>()?)
        }) {
            Ok(mode) => {
                let mode = operating_mode_from(mode);
                if let Err(err) = self.write_base_mode(mode) {
                    self.pending_error = Some(self.record_host_error("update_control", err));
                } else {
                    self.mode = mode;
                }
                self.mode
            }
            Err(err) => {
                self.pending_error = Some(err);
                self.mode
            }
        }
    }

    fn apply_signal(&mut self, signal: &hares_types::ControlSignal) -> hares_equipment::Result<()> {
        if !self.has_apply_control {
            return Err(HaresError::HostEquipment {
                equipment: self.descriptor.name.clone(),
                operation: "apply_control".to_string(),
                message: "declares control capabilities but does not override apply_control"
                    .to_string(),
            });
        }
        let py_signal = PySignal::from(signal);
        self.call_python("apply_control", |py| {
            let signal_obj = py_signal.clone().into_pyobject(py)?;
            self.obj
                .bind(py)
                .call_method1("apply_control", (signal_obj,))
                .map(|_| ())
        })
    }

    fn validate_signal(&self, signal: &hares_types::ControlSignal) -> hares_equipment::Result<()> {
        ensure_signal_supported(self.descriptor.control_capabilities, signal)?;
        if !self.has_validate_control {
            return Ok(());
        }
        let py_signal = PySignal::from(signal);
        self.call_python("validate_control", |py| {
            let signal_obj = py_signal.clone().into_pyobject(py)?;
            self.obj
                .bind(py)
                .call_method1("validate_control", (signal_obj,))
                .map(|_| ())
        })
    }

    fn reset_stochastic_state(&mut self) {
        if !self.has_reset_stochastic_state {
            return;
        }
        if let Err(err) = self.call_python("reset_stochastic_state", |py| {
            self.obj
                .bind(py)
                .call_method0("reset_stochastic_state")
                .map(|_| ())
        }) {
            self.pending_error = Some(err);
        }
    }

    fn uses_rng_stream(&self) -> bool {
        self.uses_rng_stream
    }

    fn reseed(&mut self, seed: [u8; 32]) -> hares_equipment::Result<()> {
        if !self.uses_rng_stream {
            return Err(HaresError::Control(
                "this equipment holds no reseedable random stream".to_string(),
            ));
        }
        let stream = RngStream::event_load(seed, &self.descriptor.name);
        let python_seed = python_rng_seed(stream);
        self.call_python("reseed", |py| {
            let seed_bytes = PyBytes::new(py, &python_seed);
            self.obj
                .bind(py)
                .call_method1("reseed", (seed_bytes,))
                .map(|_| ())
        })?;
        self.rng_stream = Some(stream);
        Ok(())
    }

    fn take_pending_error(&mut self) -> Option<HaresError> {
        self.pending_error.take()
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> hares_equipment::Result<()> {
        let dt_s = dt.as_secs_f64();
        let env_view = PyEnvironmentView::from_state(env);
        let declarations = Arc::clone(&self.ports);

        type StepSuccess = (CoreOutput, Staging, Vec<PortContribution>);

        enum StepCall {
            Returned(Box<StepSuccess>),
            Raised(PyErr),
            Panicked(String),
        }

        let call = Python::attach(|py| {
            let _guard = ReentryGuard::new();
            let installed = catch_unwind(AssertUnwindSafe(
                || -> PyResult<(CoreOutput, Staging, Vec<PortContribution>)> {
                    self.begin_staging(py)?;
                    let env_obj = Py::new(py, env_view)?;
                    let ports_obj = Py::new(
                        py,
                        PyStepPorts::new(&declarations, ports, &self.automatic_thermal_zones),
                    )?;
                    let raw = self
                        .obj
                        .bind(py)
                        .call_method1("step", (env_obj, dt_s, ports_obj.clone_ref(py)));
                    // Deactivate and drain the handle whatever the call did,
                    // so a leaked reference can never write after the step
                    // returns.
                    let contributions = {
                        let handle = ports_obj.bind(py).borrow();
                        handle.deactivate();
                        handle.take_contributions()
                    };
                    let staging = self.end_staging(py)?;
                    let returned = raw?;
                    let output = returned.extract::<PyRef<PyCoreOutput>>()?.to_rust();
                    let mut warnings = Vec::new();
                    hares_types::validate_core_contract(&self.descriptor, &output, &mut warnings)
                        .map_err(|err| {
                        PyValueError::new_err(format!("step returned an invalid CoreOutput: {err}"))
                    })?;
                    self.validate_staged_telemetry(&staging).map_err(|err| {
                        PyValueError::new_err(format!("step staged invalid telemetry: {err}"))
                    })?;
                    // The dwelling's post-step validation publishes these
                    // warnings. Do not cache a second copy here; `init` has
                    // no such later pass and keeps its warnings instead.
                    Ok((output, staging, contributions))
                },
            ));
            match installed {
                Ok(Ok(success)) => StepCall::Returned(Box::new(success)),
                Ok(Err(err)) => StepCall::Raised(err),
                Err(payload) => {
                    StepCall::Panicked(hares_types::panic_hook::panic_payload_to_string(payload))
                }
            }
        });

        let (output, staging, contributions) = match call {
            StepCall::Returned(success) => *success,
            StepCall::Raised(err) => return Err(self.record_host_error("step", err)),
            StepCall::Panicked(message) => {
                return Err(HaresError::HostEquipment {
                    equipment: self.descriptor.name.clone(),
                    operation: "step".to_string(),
                    message,
                });
            }
        };

        self.commit_contributions(&contributions, &output, ports)?;
        self.apply_operating_mode(&output)
            .map_err(|err| self.record_host_error("step", err))?;
        self.commit_staged_telemetry(&staging);
        self.core_output = output;
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn stored_energy_j(&self) -> Option<f64> {
        self.stored_energy_j
    }

    fn resolved_parameters(&self) -> Vec<ResolvedParameter> {
        Vec::new()
    }

    fn publishes_declared_telemetry_columns(&self) -> bool {
        true
    }

    fn is_host_equipment(&self) -> bool {
        true
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn save_state(&self) -> hares_equipment::Result<Vec<u8>> {
        // The rollback point is the state as of this save: the core captures
        // every equipment's state before loading any, so a failed load later
        // in the transaction restores this point rather than a partially
        // loaded state.
        self.remember_rollback_point("save_state")?;
        // The subclass's own format version is read every save so a change
        // is caught at the next restore, not silently overwritten.
        let user_checkpoint_version = self.read_checkpoint_version()?;
        let user_state = self.call_python("save_state", |py| {
            let returned = self.obj.bind(py).call_method0("save_state")?;
            let bytes = returned.cast::<PyBytes>().map_err(|_| {
                PyTypeError::new_err("CustomEquipment.save_state() must return bytes")
            })?;
            Ok(bytes.as_bytes().to_vec())
        })?;
        let blob = PyEquipmentBlob {
            magic: PY_EQUIPMENT_BLOB_MAGIC,
            user_checkpoint_version,
            descriptor_fingerprint: self.descriptor_fingerprint()?,
            user_state,
            core_output: self.core_output.clone(),
            telemetry: self.telemetry.clone(),
            current_mode: self.mode,
            stored_energy_j: self.stored_energy_j,
        };
        hares_equipment::serial::try_save_versioned(
            &blob,
            PY_EQUIPMENT_ENVELOPE_VERSION,
            "custom equipment",
        )
    }

    fn load_state(&mut self, state: &[u8]) -> hares_equipment::Result<()> {
        match self.load_state_inner(state) {
            ComponentRollback::Restored => Ok(()),
            ComponentRollback::RestoredWithHookError(err) | ComponentRollback::Corrupted(err) => {
                Err(err)
            }
        }
    }

    fn rollback_state(&mut self, state: &EquipmentRollback) -> ComponentRollback {
        let Some(bytes) = state.as_bytes() else {
            return ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "equipment '{}': rollback snapshot kind mismatch for equipment {:?}: expected raw bytes",
                self.descriptor.name, self.descriptor.id
            )));
        };
        self.load_state_inner(bytes)
    }
}

impl PyEquipmentAdapter {
    fn load_state_inner(&mut self, state: &[u8]) -> ComponentRollback {
        // Everything is checked before the subclass sees its bytes: the
        // envelope, magic, the subclass's own version, the declaration
        // fingerprint, and the restored caches. A rejected blob therefore
        // leaves both the adapter and the subclass untouched, and during
        // rollback indicates the saved blob itself could not be decoded or
        // validated.
        let blob = match decode_blob(state, self.descriptor.id) {
            Ok(blob) => blob,
            Err(err) => return ComponentRollback::Corrupted(err),
        };
        let expected_version = match self.read_checkpoint_version() {
            Ok(version) => version,
            Err(err) => return ComponentRollback::Corrupted(err),
        };
        if blob.user_checkpoint_version != expected_version {
            return ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "equipment '{}': custom-equipment checkpoint version mismatch: blob={} \
                 expected={}",
                self.descriptor.name, blob.user_checkpoint_version, expected_version
            )));
        }
        let fingerprint = match self.descriptor_fingerprint() {
            Ok(fp) => fp,
            Err(err) => return ComponentRollback::Corrupted(err),
        };
        if blob.descriptor_fingerprint != fingerprint {
            return ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "equipment '{}': custom-equipment checkpoint descriptor/ports fingerprint \
                 mismatch: the checkpoint was written for a different declaration",
                self.descriptor.name
            )));
        }
        if let Err(err) = self.validate_restored_core_output(&blob.core_output) {
            return ComponentRollback::Corrupted(err);
        }
        if let Err(err) = self.validate_restored_telemetry(&blob.telemetry) {
            return ComponentRollback::Corrupted(err);
        }
        if let Some(value) = blob.stored_energy_j
            && (!value.is_finite() || value < 0.0)
        {
            return ComponentRollback::Corrupted(HaresError::Equipment(format!(
                "equipment '{}': custom-equipment checkpoint stored_energy_j must be finite \
                 and non-negative, got {value}",
                self.descriptor.name
            )));
        }

        // The hook mutates the Python instance directly, so a hook that
        // raises after mutating would otherwise leave it partially restored.
        // Restore the rollback point `save_state` recorded: the core saves
        // every equipment before loading any, so it is the transaction's
        // pre-restore state, not the state an earlier load already wrote.
        let user_state = blob.user_state;
        let restored_mode = blob.current_mode;
        let rollback = match self.rollback_snapshot() {
            Ok(rollback) => rollback,
            Err(err) => return ComponentRollback::Corrupted(err),
        };
        let hook = self.call_python("load_state", |py| {
            let bytes = PyBytes::new(py, &user_state);
            self.obj
                .bind(py)
                .call_method1("load_state", (bytes,))
                .map(|_| ())
        });
        if let Err(hook_err) = hook {
            // Restore the committed caches, the mirrored base mode and the
            // subclass's attributes together: an earlier load in this
            // transaction may have committed the incoming state before this
            // one failed.
            self.core_output = rollback.core_output;
            self.mode = rollback.mode;
            self.stored_energy_j = rollback.stored_energy_j;
            self.commit_restored_telemetry(&rollback.telemetry);
            let mode_restored = self.write_base_mode(rollback.mode);
            let Some(namespace) = rollback.namespace.as_ref() else {
                let message = match mode_restored {
                    Ok(()) => format!(
                        "{hook_err}; cannot roll back a __slots__-only CustomEquipment \
                         subclass without a __dict__ snapshot"
                    ),
                    Err(mode_err) => format!(
                        "{hook_err}; cannot roll back a __slots__-only CustomEquipment \
                         subclass without a __dict__ snapshot; additionally failed to \
                         restore the mirrored base mode: {mode_err}"
                    ),
                };
                return ComponentRollback::Corrupted(HaresError::HostEquipment {
                    equipment: self.descriptor.name.clone(),
                    operation: "load_state".to_string(),
                    message,
                });
            };
            let restored =
                mode_restored.and_then(|()| self.restore_user_namespace(Some(namespace)));
            return match restored {
                Ok(()) => ComponentRollback::RestoredWithHookError(hook_err),
                Err(rollback_err) => ComponentRollback::Corrupted(HaresError::HostEquipment {
                    equipment: self.descriptor.name.clone(),
                    operation: "load_state".to_string(),
                    message: format!(
                        "{hook_err}; additionally failed to roll back the subclass's \
                         Python attributes: {rollback_err}"
                    ),
                }),
            };
        }

        self.core_output = blob.core_output;
        self.mode = blob.current_mode;
        self.stored_energy_j = blob.stored_energy_j;
        self.commit_restored_telemetry(&blob.telemetry);
        // Control runs before the next step's staging refresh, so mirror the
        // restored mode now: a subclass calling super().update_control() on
        // the first post-restore step reads the restored mode, not the
        // pre-restore one.
        if let Err(err) = self.write_base_mode(restored_mode) {
            return ComponentRollback::Corrupted(self.record_host_error("load_state", err));
        }
        ComponentRollback::Restored
    }
}

/// The state a failed `load_state` restores: the subclass's Python attribute
/// namespace and the adapter's committed caches as of the last `save_state`,
/// which the core calls before loading any equipment. The caches are part of
/// it because an earlier load in the same transaction already commits them.
struct RollbackPoint {
    namespace: Option<Py<PyAny>>,
    core_output: CoreOutput,
    mode: OperatingMode,
    stored_energy_j: Option<f64>,
    telemetry: Telemetry,
}

/// A detached structural copy of `value` for the rollback snapshot: exact
/// built-in containers (`dict`, `list`, `tuple`, `set`) are copied iteratively
/// via an explicit heap worklist so a later in-place mutation can be undone
/// without risking stack overflow on deeply nested containers, while every
/// other object is kept by reference. Container subclasses stay by reference
/// too, preserving their type and bindings rather than restoring them as plain
/// built-ins. This deliberately avoids `copy.deepcopy`, which fails or runs
/// user code on a subclass's live-equipment references (their `__reduce__`
/// refuses pickling), locks, and handles. `memo` keys on identity so shared
/// references are retained and cyclic container graphs terminate.
fn structural_copy<'py>(
    value: &Bound<'py, PyAny>,
    memo: &mut HashMap<usize, Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    enum CopyFrame<'py> {
        Dict {
            copy: Bound<'py, PyDict>,
            iter: pyo3::types::iter::BoundDictIterator<'py>,
            pending_key: Option<Bound<'py, PyAny>>,
        },
        List {
            source: Bound<'py, PyList>,
            copy: Bound<'py, PyList>,
            index: usize,
            len: usize,
        },
        Tuple {
            key: usize,
            source: Bound<'py, PyTuple>,
            index: usize,
            len: usize,
            built: Vec<Bound<'py, PyAny>>,
        },
        Set {
            copy: Bound<'py, PySet>,
            iter: pyo3::types::iter::BoundSetIterator<'py>,
        },
    }

    fn enter_or_resolve<'py>(
        value: Bound<'py, PyAny>,
        memo: &mut HashMap<usize, Bound<'py, PyAny>>,
        stack: &mut Vec<CopyFrame<'py>>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let key = value.as_ptr() as usize;
        if let Some(existing) = memo.get(&key) {
            return Ok(Some(existing.clone()));
        }
        let py = value.py();
        if value.is_exact_instance_of::<PyDict>()
            && let Ok(dict) = value.cast::<PyDict>()
        {
            let copy = PyDict::new(py);
            memo.insert(key, copy.clone().into_any());
            if dict.is_empty() {
                return Ok(Some(copy.into_any()));
            }
            stack.push(CopyFrame::Dict {
                copy,
                iter: dict.iter(),
                pending_key: None,
            });
            return Ok(None);
        }
        if value.is_exact_instance_of::<PyList>()
            && let Ok(list) = value.cast::<PyList>()
        {
            let copy = PyList::empty(py);
            memo.insert(key, copy.clone().into_any());
            let len = list.len();
            if len == 0 {
                return Ok(Some(copy.into_any()));
            }
            stack.push(CopyFrame::List {
                source: list.clone(),
                copy,
                index: 0,
                len,
            });
            return Ok(None);
        }
        if value.is_exact_instance_of::<PyTuple>()
            && let Ok(tuple) = value.cast::<PyTuple>()
        {
            let len = tuple.len();
            if len == 0 {
                let copy = PyTuple::empty(py).into_any();
                memo.insert(key, copy.clone());
                return Ok(Some(copy));
            }
            // A tuple is immutable, so its own binding cannot change; only the
            // containers it holds can. Seed the memo with the original first so
            // a cycle through a tuple cannot loop forever.
            memo.insert(key, value.clone());
            stack.push(CopyFrame::Tuple {
                key,
                source: tuple.clone(),
                index: 0,
                len,
                built: Vec::with_capacity(len),
            });
            return Ok(None);
        }
        if value.is_exact_instance_of::<PySet>()
            && let Ok(set) = value.cast::<PySet>()
        {
            let copy = PySet::empty(py)?;
            memo.insert(key, copy.clone().into_any());
            if set.is_empty() {
                return Ok(Some(copy.into_any()));
            }
            stack.push(CopyFrame::Set {
                copy,
                iter: set.iter(),
            });
            return Ok(None);
        }
        Ok(Some(value))
    }

    let py = value.py();
    let mut stack: Vec<CopyFrame<'py>> = Vec::new();
    let mut completed = enter_or_resolve(value.clone(), memo, &mut stack)?;

    loop {
        if let Some(child_copy) = completed.take() {
            let Some(frame) = stack.last_mut() else {
                return Ok(child_copy);
            };
            match frame {
                CopyFrame::Dict {
                    copy, pending_key, ..
                } => {
                    if let Some(item_key) = pending_key.take() {
                        copy.set_item(&item_key, child_copy)?;
                    }
                }
                CopyFrame::List { copy, .. } => {
                    copy.append(child_copy)?;
                }
                CopyFrame::Tuple { built, .. } => {
                    built.push(child_copy);
                }
                CopyFrame::Set { copy, .. } => {
                    copy.add(child_copy)?;
                }
            }
        }

        let Some(top) = stack.last_mut() else {
            return Ok(value.clone());
        };
        let next_child = match top {
            CopyFrame::Dict {
                iter, pending_key, ..
            } => {
                if let Some((item_key, item_val)) = iter.next() {
                    *pending_key = Some(item_key);
                    Some(item_val)
                } else {
                    None
                }
            }
            CopyFrame::List {
                source, index, len, ..
            } => {
                if *index < *len {
                    let item = source.get_item(*index)?;
                    *index += 1;
                    Some(item)
                } else {
                    None
                }
            }
            CopyFrame::Tuple {
                source, index, len, ..
            } => {
                if *index < *len {
                    let item = source.get_item(*index)?;
                    *index += 1;
                    Some(item)
                } else {
                    None
                }
            }
            CopyFrame::Set { iter, .. } => iter.next(),
        };

        if let Some(child) = next_child {
            completed = enter_or_resolve(child, memo, &mut stack)?;
        } else if let Some(finished_frame) = stack.pop() {
            let finished = match finished_frame {
                CopyFrame::Dict { copy, .. } => copy.into_any(),
                CopyFrame::List { copy, .. } => copy.into_any(),
                CopyFrame::Tuple { key, built, .. } => {
                    let copy = PyTuple::new(py, built)?.into_any();
                    memo.insert(key, copy.clone());
                    copy
                }
                CopyFrame::Set { copy, .. } => copy.into_any(),
            };
            completed = Some(finished);
        }
    }
}

impl PyEquipmentAdapter {
    /// Records the subclass's namespace and the adapter's caches as the point
    /// a later failed `load_state` in the same checkpoint transaction
    /// restores.
    fn remember_rollback_point(&self, operation: &str) -> Result<(), HaresError> {
        let point = self.current_rollback_point(operation)?;
        *self
            .rollback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(point);
        Ok(())
    }

    /// The adapter's current state as a rollback point.
    fn current_rollback_point(&self, operation: &str) -> Result<RollbackPoint, HaresError> {
        Ok(RollbackPoint {
            namespace: self.capture_user_namespace(operation)?,
            core_output: self.core_output.clone(),
            mode: self.mode,
            stored_energy_j: self.stored_energy_j,
            telemetry: self.telemetry.clone(),
        })
    }

    /// The state a failed `load_state` restores: the point `save_state`
    /// recorded, or the current state when no save preceded this load. Taken
    /// under the GIL and released before the hook runs, so a hook that
    /// re-enters `save_state` cannot deadlock on the rollback mutex.
    fn rollback_snapshot(&self) -> Result<RollbackPoint, HaresError> {
        let recorded = Python::attach(|py| {
            self.rollback
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|point| RollbackPoint {
                    namespace: point.namespace.as_ref().map(|ns| ns.clone_ref(py)),
                    core_output: point.core_output.clone(),
                    mode: point.mode,
                    stored_energy_j: point.stored_energy_j,
                    telemetry: point.telemetry.clone(),
                })
        });
        match recorded {
            Some(point) => Ok(point),
            None => self.current_rollback_point("load_state"),
        }
    }

    /// Snapshots the Python instance's own attribute namespace (`__dict__`)
    /// for rollback, as a detached structural copy of its built-in containers
    /// so a later in-place mutation can be undone. `None` when the subclass
    /// stores no attributes in a `__dict__` (a `__slots__`-only subclass),
    /// which this adapter does not roll back.
    fn capture_user_namespace(&self, operation: &str) -> Result<Option<Py<PyAny>>, HaresError> {
        let captured: PyResult<Option<Py<PyAny>>> = Python::attach(|py| {
            let _guard = ReentryGuard::new();
            let instance = self.obj.bind(py);
            match instance.getattr("__dict__") {
                Ok(namespace) => {
                    let mut memo = HashMap::new();
                    Ok(Some(structural_copy(&namespace, &mut memo)?.unbind()))
                }
                Err(err) if err.is_instance_of::<PyAttributeError>(py) => Ok(None),
                Err(err) => Err(err),
            }
        });
        captured.map_err(|err| self.record_host_error(operation, err))
    }

    /// Restores a namespace captured by [`Self::capture_user_namespace`] onto
    /// the instance's current `__dict__`, from a fresh structural copy so the
    /// restored containers are detached from the snapshot and a further hook
    /// failure can restore them again.
    fn restore_user_namespace(&self, namespace: Option<&Py<PyAny>>) -> Result<(), PyErr> {
        let Some(namespace) = namespace else {
            return Ok(());
        };
        Python::attach(|py| {
            let _guard = ReentryGuard::new();
            let mut memo = HashMap::new();
            let restored = structural_copy(namespace.bind(py), &mut memo)?;
            let current = self.obj.bind(py).getattr("__dict__")?;
            current.call_method1("clear", ())?;
            current.call_method1("update", (restored,))?;
            Ok(())
        })
    }

    /// Mirrors `mode` onto the Python base object, whose `current_mode` a
    /// subclass's `super().update_control()` reads. A load changes the mode
    /// outside the step's staging refresh, so both the restored and the rolled
    /// back mode are written here.
    fn write_base_mode(&self, mode: OperatingMode) -> Result<(), PyErr> {
        Python::attach(|py| {
            let base = self.obj.bind(py).cast::<PyCustomEquipment>()?;
            base.borrow_mut().current_mode = PyMode::from(mode);
            Ok(())
        })
    }

    /// The subclass's declared checkpoint format version.
    fn read_checkpoint_version(&self) -> Result<u32, HaresError> {
        self.call_python("checkpoint_version", |py| {
            self.obj
                .bind(py)
                .call_method0("checkpoint_version")?
                .extract::<u32>()
        })
    }

    /// A deterministic SHA-256 fingerprint of the equipment's declaration:
    /// the canonical postcard encoding of its descriptor and port
    /// declarations. Two builds that agree on the declaration agree on the
    /// fingerprint, in every process, so a checkpoint restored onto a
    /// differently-declared equipment is rejected before its state is used.
    fn descriptor_fingerprint(&self) -> Result<[u8; 32], HaresError> {
        descriptor_fingerprint(&self.descriptor, &self.ports)
    }

    /// Validates a restored `CoreOutput` against the live descriptor exactly
    /// as a fresh step's output is validated.
    fn validate_restored_core_output(&self, output: &CoreOutput) -> Result<(), HaresError> {
        validate_restored_core_output(&self.descriptor, output)
    }

    /// Validates a restored telemetry map against the sealed declaration.
    fn validate_restored_telemetry(&self, restored: &Telemetry) -> Result<(), HaresError> {
        validate_restored_telemetry(
            &self.descriptor,
            &self.telemetry,
            &self.telemetry_nullable,
            restored,
        )
    }

    /// Copies a validated restored telemetry map into the adapter's sealed
    /// map slot by slot, preserving the declaration's schema generation and
    /// the pre-resolved slots: a finite value writes through its slot, a
    /// withdrawn field takes the NaN marker. The key set was already checked
    /// against the declaration, so no structural mutation happens here.
    fn commit_restored_telemetry(&mut self, restored: &Telemetry) {
        let keys: Vec<String> = self.telemetry.keys().map(str::to_string).collect();
        for (index, key) in keys.iter().enumerate() {
            match restored.get(key) {
                Some(value) => {
                    let _ = self.telemetry.set_slot(self.telemetry_slots[index], value);
                }
                None => self.telemetry.remove(key),
            }
        }
    }
}

impl Drop for PyEquipmentAdapter {
    fn drop(&mut self) {
        // Zero GIL acquisition: the guard is a plain atomic flag so a dropped
        // adapter releases its owner on a detached thread or at interpreter
        // shutdown, and the instance can be re-attached cleanly.
        self.attached.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// Claims single ownership of a Python instance's `attached` flag, releasing
/// it again if construction fails before an adapter takes it over.
struct AttachClaim {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for AttachClaim {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(false, Ordering::Release);
        }
    }
}

fn is_overridden(py: Python<'_>, obj: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    let base = py.get_type::<PyCustomEquipment>();
    let subclass = obj.get_type().getattr(name)?;
    let base_method = base.getattr(name)?;
    Ok(!subclass.is(&base_method))
}

fn read_descriptor(_py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<EquipmentDescriptor> {
    let descriptor = obj.call_method0("descriptor")?;
    let descriptor = descriptor.extract::<PyRef<PyEquipmentDescriptor>>()?;
    let descriptor = descriptor.to_rust();
    if descriptor.name.is_empty() {
        return Err(PyValueError::new_err(
            "equipment descriptor: name must be non-empty",
        ));
    }
    Ok(descriptor)
}

fn read_ports(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<(Vec<PortDeclaration>, HashSet<ZoneId>)> {
    let ports = obj.call_method0("ports")?;
    let ports = ports.extract::<Vec<Py<PyPortDeclaration>>>()?;
    let mut declarations = Vec::with_capacity(ports.len());
    for port in &ports {
        let port = port.bind(py).borrow();
        let declaration = port.to_rust();
        if matches!(declaration.port_type, PortType::Fluid | PortType::Custom) {
            return Err(PyValueError::new_err(
                "custom equipment cannot declare fluid or custom-domain ports in this version",
            ));
        }
        declarations.push(declaration);
    }
    // Humidity carries latent energy as well as mass. Declare its thermal
    // channel alongside the direct mass channel so the dwelling pre-sizes
    // the same dual-port layout built-in humidification equipment uses.
    let thermal_zones: HashSet<ZoneId> = declarations
        .iter()
        .filter(|declaration| declaration.port_type == PortType::Thermal)
        .filter_map(|declaration| declaration.zone)
        .collect();
    let mut missing_thermal: Vec<ZoneId> = declarations
        .iter()
        .filter(|declaration| declaration.port_type == PortType::Humidity)
        .filter_map(|declaration| declaration.zone)
        .filter(|zone| !thermal_zones.contains(zone))
        .collect();
    missing_thermal.sort_unstable();
    missing_thermal.dedup();
    let automatic_thermal_zones = missing_thermal.iter().copied().collect();
    declarations.extend(missing_thermal.into_iter().map(PortDeclaration::thermal));
    Ok((declarations, automatic_thermal_zones))
}

/// The Rust operating mode a Python `Mode` names, the reverse of the
/// `From<OperatingMode> for PyMode` conversion.
fn operating_mode_from(mode: PyMode) -> OperatingMode {
    match mode {
        PyMode::Off => OperatingMode::Off,
        PyMode::Heating => OperatingMode::Heating,
        PyMode::Cooling => OperatingMode::Cooling,
        PyMode::Standby => OperatingMode::Standby,
        PyMode::Defrost => OperatingMode::Defrost,
        PyMode::Charging => OperatingMode::Charging,
        PyMode::Discharging => OperatingMode::Discharging,
        PyMode::HeatingHP => OperatingMode::HeatingHP,
        PyMode::HeatingER => OperatingMode::HeatingER,
        PyMode::HeatingHPAndER => OperatingMode::HeatingHPAndER,
        PyMode::HeatPumpWH => OperatingMode::HeatPumpWH,
        PyMode::BackupElement => OperatingMode::BackupElement,
        PyMode::On => OperatingMode::On,
    }
}

/// The electrical input bus an equipment's declarations wire it to: the first
/// electrical port's bus, or the main utility service bus when it declares
/// none. Mirrors [`Equipment::electrical_bus_id`].
fn electrical_bus_of(ports: &[PortDeclaration]) -> BusId {
    ports
        .iter()
        .find(|decl| decl.port_type == PortType::Electrical)
        .and_then(|decl| decl.electrical_bus_id)
        .unwrap_or(BusId::MAIN)
}

/// The seed a Python generator receives for one assigned Rust stream. The
/// stream's name-keyed nonce is part of the derivation, so two custom models
/// that seed their own generators directly do not correlate merely because
/// the dwelling key is the same. Hashing both halves also keeps the public
/// seed fixed at 32 bytes.
fn python_rng_seed(stream: RngStream) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"hares/python-equipment/rng-seed/v1");
    hasher.update(stream.seed);
    hasher.update(stream.stream.to_le_bytes());
    hasher.finalize().into()
}

/// A deterministic SHA-256 fingerprint of an equipment declaration: the
/// canonical postcard encoding of the descriptor and port declarations.
/// Postcard serialization of these plain types is byte-for-byte stable
/// across runs and processes, so two builds that agree on the declaration
/// agree on the fingerprint.
fn descriptor_fingerprint(
    descriptor: &EquipmentDescriptor,
    ports: &[PortDeclaration],
) -> Result<[u8; 32], HaresError> {
    let canonical = hares_equipment::serial::try_save_postcard(&(descriptor, ports))?;
    Ok(Sha256::digest(canonical).into())
}

/// Decodes a custom equipment checkpoint blob: the versioned postcard
/// envelope (version token and CRC-32/ISCSI) and the payload's magic tag.
/// Both are checked here, before any subclass hook or cache is touched.
fn decode_blob(state: &[u8], equipment_id: EquipmentId) -> Result<PyEquipmentBlob, HaresError> {
    let blob: PyEquipmentBlob = hares_equipment::serial::load_versioned(
        state,
        PY_EQUIPMENT_ENVELOPE_VERSION,
        "custom equipment",
        equipment_id,
    )?;
    if blob.magic != PY_EQUIPMENT_BLOB_MAGIC {
        return Err(HaresError::Equipment(format!(
            "custom equipment checkpoint for {:?} has an invalid magic tag {:?}",
            equipment_id, blob.magic
        )));
    }
    Ok(blob)
}

/// Validates a restored `CoreOutput` against the live descriptor exactly as a
/// fresh step's output is validated.
fn validate_restored_core_output(
    descriptor: &EquipmentDescriptor,
    output: &CoreOutput,
) -> Result<(), HaresError> {
    let invalid = |err: HaresError| {
        HaresError::Equipment(format!(
            "equipment '{}': custom-equipment checkpoint CoreOutput is invalid: {err}",
            descriptor.name
        ))
    };
    // Serde can construct these values without their validating constructors.
    // Reapply those constructors at the checkpoint boundary before any hook
    // or cache sees the restored output.
    if let Some(power) = output.flows.electric_w {
        match power {
            hares_types::ElectricPower::Consumption(value) => {
                hares_types::ElectricPower::consumption(value)
            }
            hares_types::ElectricPower::Generation(value) => {
                hares_types::ElectricPower::generation(value)
            }
            hares_types::ElectricPower::Bidirectional(value) => {
                hares_types::ElectricPower::bidirectional(value)
            }
        }
        .map_err(invalid)?;
    }
    if let Some(fuel) = output.flows.fuel_w {
        if fuel.fuel_type == FuelType::None {
            return Err(invalid(HaresError::Equipment(
                "fuel_w requires a concrete fuel type".to_string(),
            )));
        }
        hares_types::FuelPower::new(fuel.fuel_type, fuel.consumption_w).map_err(invalid)?;
    }
    if let Some(soc) = output.state.soc {
        hares_types::Soc::try_from(soc.get()).map_err(invalid)?;
    }

    let mut warnings = Vec::new();
    hares_types::validate_core_contract(descriptor, output, &mut warnings).map_err(invalid)
}

/// Validates a restored telemetry map against the sealed declaration: its key
/// set must be exactly the declared fields, a non-nullable field must carry a
/// finite value, a nullable field may carry the withdrawn NaN marker, and no
/// non-finite value or latch may survive.
fn validate_restored_telemetry(
    descriptor: &EquipmentDescriptor,
    declared: &Telemetry,
    nullable: &[bool],
    restored: &Telemetry,
) -> Result<(), HaresError> {
    let restored_values: HashMap<&str, f64> = restored.iter_all().collect();
    let declared_count = declared.keys().count();
    let keys_match = restored_values.len() == declared_count
        && declared.keys().all(|key| restored_values.contains_key(key));
    if !keys_match {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': custom-equipment checkpoint telemetry keys do not match \
             the declaration",
            descriptor.name
        )));
    }
    for (index, key) in declared.keys().enumerate() {
        let value = restored_values[key];
        if value.is_nan() {
            if !nullable[index] {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}': custom-equipment checkpoint withdraws non-nullable \
                     telemetry field '{key}'",
                    descriptor.name
                )));
            }
        } else if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "equipment '{}': custom-equipment checkpoint telemetry field '{key}' is \
                 non-finite",
                descriptor.name
            )));
        }
    }
    if let Some((key, value)) = restored.non_finite_latch() {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': custom-equipment checkpoint telemetry carries a non-finite \
             latch for '{key}' ({value})",
            descriptor.name
        )));
    }
    Ok(())
}

/// Builds the adapter over one Python `CustomEquipment` instance, claiming the
/// single-owner guard and reading the declaration once.
pub(crate) fn build_adapter(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    error_slot: &PyErrorSlot,
) -> PyResult<PyEquipmentAdapter> {
    let base = obj.cast::<PyCustomEquipment>().map_err(|err| {
        PyTypeError::new_err(format!(
            "custom equipment must be a CustomEquipment instance: {err}"
        ))
    })?;
    let attached = {
        let base = base.borrow();
        Arc::clone(&base.attached)
    };
    if attached
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(PyValueError::new_err(format!(
            "custom equipment '{}' is already attached to a dwelling; a factory must \
             return a fresh instance each time it is called",
            base.borrow().name
        )));
    }
    let mut claim = AttachClaim {
        flag: Arc::clone(&attached),
        armed: true,
    };

    let descriptor = read_descriptor(py, obj)?;
    let (declarations, automatic_thermal_zones) = read_ports(py, obj)?;
    let ports: Arc<[PortDeclaration]> = declarations.into();
    let telemetry = Telemetry::from_fields(&descriptor.telemetry_fields);
    let telemetry_slots: Vec<_> = telemetry
        .keys()
        .map(|key| {
            telemetry
                .slot(key)
                .expect("a sealed telemetry key resolves to a slot")
        })
        .collect();
    let telemetry_keys: Arc<HashMap<String, usize>> = Arc::new(
        telemetry
            .keys()
            .enumerate()
            .map(|(index, key)| (key.to_string(), index))
            .collect(),
    );
    let telemetry_nullable: Arc<Vec<bool>> = Arc::new(
        descriptor
            .telemetry_fields
            .iter()
            .map(|field| field.nullable)
            .collect(),
    );

    let uses_rng_stream = obj.call_method0("uses_rng_stream")?.extract::<bool>()?;

    // Populate the read-only identity properties before any hook runs.
    {
        let mut base = base.borrow_mut();
        base.equipment_id = descriptor.id.0;
        base.name = descriptor.name.clone();
        base.zone = descriptor.zone.map(|zone| zone.0);
        base.electrical_bus_id = electrical_bus_of(&ports).0;
    }

    let adapter = PyEquipmentAdapter {
        obj: obj.clone().unbind(),
        error_slot: Arc::clone(error_slot),
        attached: Arc::clone(&attached),
        descriptor,
        ports,
        automatic_thermal_zones: Arc::new(automatic_thermal_zones),
        telemetry,
        telemetry_slots,
        telemetry_keys,
        telemetry_nullable,
        core_output: CoreOutput::default(),
        mode: OperatingMode::Off,
        stored_energy_j: None,
        initialized: false,
        electrical_service: None,
        rng_stream: None,
        has_prepare_control: is_overridden(py, obj, "prepare_control")?,
        has_update_control: is_overridden(py, obj, "update_control")?,
        has_validate_control: is_overridden(py, obj, "validate_control")?,
        has_validate_electrical_service: is_overridden(py, obj, "validate_electrical_service")?,
        has_apply_control: is_overridden(py, obj, "apply_control")?,
        has_reset_stochastic_state: is_overridden(py, obj, "reset_stochastic_state")?,
        uses_rng_stream,
        pending_error: None,
        warnings: Vec::new(),
        rollback: Mutex::new(None),
    };
    claim.armed = false;
    Ok(adapter)
}

/// The factory closure a `DwellingBlueprint.add_custom_equipment` registration
/// wraps: invokes the Python callable with the GIL re-acquired and adapts the
/// fresh instance it returns.
pub(crate) fn adapter_from_factory(
    callable: &Py<PyAny>,
    error_slot: &PyErrorSlot,
) -> Result<Box<dyn Equipment>, HaresError> {
    let outcome = Python::attach(|py| {
        let _guard = ReentryGuard::new();
        catch_unwind(AssertUnwindSafe(|| -> PyResult<PyEquipmentAdapter> {
            let instance = callable.bind(py).call0()?;
            build_adapter(py, &instance, error_slot)
        }))
    });
    match outcome {
        Ok(Ok(adapter)) => Ok(Box::new(adapter)),
        Ok(Err(err)) => {
            let message = Python::attach(|_py| {
                let _guard = ReentryGuard::new();
                err.to_string()
            });
            record_py_error(error_slot, err);
            Err(HaresError::HostEquipment {
                equipment: "custom equipment factory".to_string(),
                operation: "add_custom_equipment".to_string(),
                message,
            })
        }
        Err(payload) => Err(HaresError::HostEquipment {
            equipment: "custom equipment factory".to_string(),
            operation: "add_custom_equipment".to_string(),
            message: format!(
                "the custom equipment factory panicked: {}",
                hares_types::panic_hook::panic_payload_to_string(payload)
            ),
        }),
    }
}

/// Adapts a directly supplied Python instance for `Dwelling.add_custom_equipment`
/// and `Dwelling.replace_equipment`.
pub(crate) fn adapter_from_equipment(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    error_slot: &PyErrorSlot,
) -> PyResult<Box<dyn Equipment>> {
    // A construction failure returns the Python exception directly, so it is
    // raised as-is and never recorded in the slot: the slot is for hooks the
    // engine converts to a `HaresError` and needs re-raised later.
    let outcome = catch_unwind(AssertUnwindSafe(|| build_adapter(py, obj, error_slot)));
    match outcome {
        Ok(Ok(adapter)) => Ok(Box::new(adapter)),
        Ok(Err(err)) => Err(err),
        Err(payload) => Err(PyRuntimeError::new_err(format!(
            "the custom equipment adapter construction panicked: {}",
            hares_types::panic_hook::panic_payload_to_string(payload)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::sync::{Arc, Mutex};

    use hares_types::{
        ControlCapabilities, CoreCapabilities, CoreOutput, EndUse, ExecutionStage, FuelType,
        TelemetryField,
    };
    use pyo3::Python;
    use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods, PyList, PyModule};

    use super::*;

    fn descriptor_with(
        telemetry_fields: Vec<TelemetryField>,
        core_capabilities: CoreCapabilities,
    ) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(7),
            name: "TestEquipment".to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("TestEquipment"),
            zone: None,
            fuel: FuelType::None,
            stage: ExecutionStage::Electrical,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities,
            telemetry_fields,
            zone_type: None,
        }
    }

    fn sample_blob() -> PyEquipmentBlob {
        PyEquipmentBlob {
            magic: PY_EQUIPMENT_BLOB_MAGIC,
            user_checkpoint_version: 3,
            descriptor_fingerprint: [0xAB; 32],
            user_state: vec![1, 2, 3],
            core_output: CoreOutput::default(),
            telemetry: Telemetry::new(),
            current_mode: OperatingMode::Standby,
            stored_energy_j: Some(42.0),
        }
    }

    fn encoded(blob: &PyEquipmentBlob, version: u32) -> Vec<u8> {
        hares_equipment::serial::try_save_versioned(blob, version, "custom equipment")
            .expect("the sample blob serializes")
    }

    /// Builds a `Telemetry` with arbitrary raw channel values, including the
    /// non-finite values and NaN withdrawal markers `insert` refuses, by
    /// round-tripping the wire shape its own `Deserialize` reads.
    fn raw_telemetry(channels: &[(&str, f64)], latch: Option<(&str, f64)>) -> Telemetry {
        let channels: HashMap<String, f64> = channels
            .iter()
            .map(|(key, value)| ((*key).to_string(), *value))
            .collect();
        let latch = latch.map(|(key, value)| (key.to_string(), value));
        let bytes = hares_equipment::serial::try_save_postcard(&(channels, latch))
            .expect("the raw channel map serializes");
        hares_equipment::serial::load_postcard(&bytes).expect("the raw channel map deserializes")
    }

    #[test]
    fn decode_blob_accepts_a_round_tripped_blob() {
        let bytes = encoded(&sample_blob(), PY_EQUIPMENT_ENVELOPE_VERSION);
        let decoded = decode_blob(&bytes, EquipmentId(7)).expect("a valid blob decodes");
        assert_eq!(decoded.user_state, vec![1, 2, 3]);
        assert_eq!(decoded.user_checkpoint_version, 3);
        assert_eq!(decoded.current_mode, OperatingMode::Standby);
        assert_eq!(decoded.stored_energy_j, Some(42.0));
    }

    #[test]
    fn decode_blob_rejects_a_bad_magic_tag() {
        let mut blob = sample_blob();
        blob.magic = *b"XXXX";
        let bytes = encoded(&blob, PY_EQUIPMENT_ENVELOPE_VERSION);
        let err = decode_blob(&bytes, EquipmentId(7)).expect_err("a bad magic tag is rejected");
        assert!(
            err.to_string().contains("magic"),
            "the error names the magic tag, got: {err}"
        );
    }

    #[test]
    fn decode_blob_rejects_crc_corruption() {
        let mut bytes = encoded(&sample_blob(), PY_EQUIPMENT_ENVELOPE_VERSION);
        // Past the 4-byte version prefix: the postcard payload's CRC-32/ISCSI
        // suffix must catch the flip.
        bytes[6] ^= 0x01;
        assert!(decode_blob(&bytes, EquipmentId(7)).is_err());
    }

    #[test]
    fn decode_blob_rejects_a_truncated_blob() {
        let bytes = encoded(&sample_blob(), PY_EQUIPMENT_ENVELOPE_VERSION);
        let err = decode_blob(&bytes[..3], EquipmentId(7)).expect_err("a short blob is rejected");
        assert!(
            err.to_string().contains("too short"),
            "the error names the truncation, got: {err}"
        );
    }

    #[test]
    fn decode_blob_rejects_a_mismatched_envelope_version() {
        let bytes = encoded(&sample_blob(), PY_EQUIPMENT_ENVELOPE_VERSION + 1);
        let err = decode_blob(&bytes, EquipmentId(7)).expect_err("a foreign envelope is rejected");
        assert!(
            err.to_string().contains("version mismatch"),
            "the error names the version mismatch, got: {err}"
        );
    }

    #[test]
    fn descriptor_fingerprint_is_stable_and_declaration_sensitive() {
        let base = descriptor_with(
            vec![TelemetryField::power_w("power", "Power")],
            CoreCapabilities::ELECTRIC,
        );
        let ports = vec![
            PortDeclaration::electrical(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        let same = descriptor_with(
            vec![TelemetryField::power_w("power", "Power")],
            CoreCapabilities::ELECTRIC,
        );
        assert_eq!(
            descriptor_fingerprint(&base, &ports).unwrap(),
            descriptor_fingerprint(&same, &ports).unwrap(),
            "the same declaration fingerprints identically"
        );

        let different_ports = vec![PortDeclaration::electrical()];
        assert_ne!(
            descriptor_fingerprint(&base, &ports).unwrap(),
            descriptor_fingerprint(&base, &different_ports).unwrap(),
            "a different port set fingerprints differently"
        );

        let different_fields = descriptor_with(
            vec![TelemetryField::power_w("voltage", "Voltage")],
            CoreCapabilities::ELECTRIC,
        );
        assert_ne!(
            descriptor_fingerprint(&base, &ports).unwrap(),
            descriptor_fingerprint(&different_fields, &ports).unwrap(),
            "a different telemetry declaration fingerprints differently"
        );
    }

    #[test]
    fn validate_restored_core_output_rejects_an_invalid_output() {
        let descriptor = descriptor_with(vec![], CoreCapabilities::ELECTRIC);
        let err = validate_restored_core_output(&descriptor, &CoreOutput::default())
            .expect_err("a missing declared capability is rejected");
        assert!(
            err.to_string().contains("CoreOutput"),
            "the error names the restored output, got: {err}"
        );

        let valid = CoreOutput {
            flows: hares_types::CoreFlows {
                electric_w: Some(hares_types::ElectricPower::Consumption(1.0)),
                ..Default::default()
            },
            ..Default::default()
        };
        validate_restored_core_output(&descriptor, &valid).expect("a valid output is accepted");
    }

    #[test]
    fn validate_restored_core_output_enforces_deserialized_value_invariants() {
        let invalid_soc: hares_types::Soc =
            serde_json::from_str("1.5").expect("deserialize past the constructor");
        let cases = [
            (
                CoreCapabilities::ELECTRIC,
                CoreOutput {
                    flows: hares_types::CoreFlows {
                        electric_w: Some(hares_types::ElectricPower::Consumption(f64::NAN)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                CoreCapabilities::ELECTRIC,
                CoreOutput {
                    flows: hares_types::CoreFlows {
                        electric_w: Some(hares_types::ElectricPower::Generation(-1.0)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                CoreCapabilities::FUEL,
                CoreOutput {
                    flows: hares_types::CoreFlows {
                        fuel_w: Some(hares_types::FuelPower {
                            fuel_type: FuelType::Gas,
                            consumption_w: f64::INFINITY,
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                CoreCapabilities::FUEL,
                CoreOutput {
                    flows: hares_types::CoreFlows {
                        fuel_w: Some(hares_types::FuelPower {
                            fuel_type: FuelType::None,
                            consumption_w: 1.0,
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                CoreCapabilities::HAS_SOC,
                CoreOutput {
                    state: hares_types::CoreState {
                        soc: Some(invalid_soc),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
        ];

        for (capabilities, output) in cases {
            let descriptor = descriptor_with(vec![], capabilities);
            assert!(
                validate_restored_core_output(&descriptor, &output).is_err(),
                "deserialization must not bypass the output value invariant: {output:?}"
            );
        }
    }

    fn declared_telemetry() -> (Telemetry, Vec<bool>) {
        let fields = vec![
            TelemetryField::power_w("power", "Power").not_nullable(),
            TelemetryField::power_w("reading", "Reading"),
        ];
        let nullable = fields.iter().map(|field| field.nullable).collect();
        (Telemetry::from_fields(&fields), nullable)
    }

    #[test]
    fn validate_restored_telemetry_accepts_a_finite_declared_map() {
        let (declared, nullable) = declared_telemetry();
        let restored = raw_telemetry(&[("power", 1.0), ("reading", 2.0)], None);
        validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &restored,
        )
        .expect("a finite declared map is accepted");
    }

    #[test]
    fn validate_restored_telemetry_rejects_an_undeclared_key() {
        let (declared, nullable) = declared_telemetry();
        let restored = raw_telemetry(&[("power", 1.0), ("extra", 2.0)], None);
        let err = validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &restored,
        )
        .expect_err("an undeclared key is rejected");
        assert!(
            err.to_string().contains("keys do not match"),
            "the error names the key mismatch, got: {err}"
        );
    }

    #[test]
    fn validate_restored_telemetry_rejects_a_non_finite_value() {
        let (declared, nullable) = declared_telemetry();
        let restored = raw_telemetry(&[("power", f64::INFINITY), ("reading", 2.0)], None);
        let err = validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &restored,
        )
        .expect_err("a non-finite value is rejected");
        assert!(
            err.to_string().contains("non-finite"),
            "the error names the non-finite value, got: {err}"
        );
    }

    #[test]
    fn validate_restored_telemetry_enforces_nullability_on_withdrawal() {
        let (declared, nullable) = declared_telemetry();
        let withdrawn_non_nullable = raw_telemetry(&[("power", f64::NAN), ("reading", 2.0)], None);
        let err = validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &withdrawn_non_nullable,
        )
        .expect_err("a withdrawn non-nullable field is rejected");
        assert!(
            err.to_string().contains("non-nullable"),
            "the error names the nullability violation, got: {err}"
        );

        let withdrawn_nullable = raw_telemetry(&[("power", 1.0), ("reading", f64::NAN)], None);
        validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &withdrawn_nullable,
        )
        .expect("a withdrawn nullable field is accepted");
    }

    #[test]
    fn validate_restored_telemetry_rejects_a_non_finite_latch() {
        let (declared, nullable) = declared_telemetry();
        let restored = raw_telemetry(
            &[("power", 1.0), ("reading", 2.0)],
            Some(("power", f64::INFINITY)),
        );
        let err = validate_restored_telemetry(
            &descriptor_with(vec![], CoreCapabilities::empty()),
            &declared,
            &nullable,
            &restored,
        )
        .expect_err("a non-finite latch is rejected");
        assert!(
            err.to_string().contains("latch"),
            "the error names the latch, got: {err}"
        );
    }

    /// Defines a `CustomEquipment` subclass in a module carrying this test
    /// binary's registered classes, and builds the adapter over it. The
    /// returned list records every `load_state` the subclass's hook receives,
    /// so a test can prove the adapter rejected a blob before calling it (and
    /// that a valid blob did reach it).
    fn adapter_with_load_calls<'py>(py: Python<'py>) -> (PyEquipmentAdapter, Bound<'py, PyList>) {
        let module = PyModule::new(py, "checkpoint_custom_equipment_module")
            .expect("create the test's module");
        crate::_hares(&module).expect("register the classes");
        let globals = PyDict::new(py);
        for name in [
            "CustomEquipment",
            "CoreOutput",
            "EndUse",
            "CoreCapabilities",
            "EquipmentDescriptor",
            "PortDeclaration",
            "TelemetryField",
        ] {
            globals
                .set_item(name, module.getattr(name).expect("the class"))
                .expect("globals");
        }
        let calls = PyList::empty(py);
        globals.set_item("calls", &calls).expect("globals");
        let source = "\
class CheckpointModel(CustomEquipment):
    def descriptor(self):
        return EquipmentDescriptor(
            name=\"CheckpointEquipment\",
            end_use=EndUse.OTHER,
            equipment_type=\"CheckpointEquipment\",
            core_capabilities=CoreCapabilities.ELECTRIC,
            telemetry_fields=[TelemetryField(\"power\", \"W\", \"power\")],
        )

    def ports(self):
        return [PortDeclaration.electrical()]

    def step(self, env, dt_s, ports):
        return CoreOutput(electric_w=0.0, electric_convention=\"consumption\")

    def save_state(self):
        return b\"\"

    def load_state(self, state):
        calls.append(state)

    def checkpoint_version(self):
        return 1

model = CheckpointModel()
";
        let code = CString::new(source).expect("source has no interior NUL");
        py.run(code.as_c_str(), Some(&globals), None)
            .expect("define the CheckpointModel subclass");
        let obj = globals
            .get_item("model")
            .expect("globals")
            .expect("model is set");
        let slot: PyErrorSlot = Arc::new(Mutex::new(None));
        let adapter = build_adapter(py, &obj, &slot).expect("the checkpoint model adapts");
        (adapter, calls)
    }

    fn electric_output() -> CoreOutput {
        CoreOutput {
            flows: hares_types::CoreFlows {
                electric_w: Some(hares_types::ElectricPower::Consumption(1.0)),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn crafted_blob(
        adapter: &PyEquipmentAdapter,
        core_output: CoreOutput,
        telemetry: Telemetry,
    ) -> PyEquipmentBlob {
        PyEquipmentBlob {
            magic: PY_EQUIPMENT_BLOB_MAGIC,
            user_checkpoint_version: 1,
            descriptor_fingerprint: descriptor_fingerprint(adapter.descriptor(), adapter.ports())
                .expect("the checkpoint declaration fingerprints"),
            user_state: Vec::new(),
            core_output,
            telemetry,
            current_mode: OperatingMode::Off,
            stored_energy_j: None,
        }
    }

    /// The full `load_state` path rejects an invalid restored `CoreOutput`
    /// before the subclass's `load_state` hook runs, so the validation call is
    /// behaviourally pinned and not just its standalone function.
    #[test]
    fn load_state_rejects_an_invalid_restored_core_output_before_the_hook() {
        Python::attach(|py| {
            let (mut adapter, calls) = adapter_with_load_calls(py);
            let non_finite_electric = CoreOutput {
                flows: hares_types::CoreFlows {
                    electric_w: Some(hares_types::ElectricPower::Consumption(f64::NAN)),
                    ..Default::default()
                },
                ..Default::default()
            };
            for output in [CoreOutput::default(), non_finite_electric] {
                let bytes = encoded(
                    &crafted_blob(&adapter, output, raw_telemetry(&[("power", 1.0)], None)),
                    PY_EQUIPMENT_ENVELOPE_VERSION,
                );
                let err = adapter
                    .load_state(&bytes)
                    .expect_err("an invalid CoreOutput is rejected");
                assert!(
                    err.to_string().contains("CoreOutput"),
                    "the validation error precedes the hook, got: {err}"
                );
                assert_eq!(calls.len(), 0, "the subclass load_state hook must not run");
            }
        });
    }

    /// The full `load_state` path rejects non-finite restored telemetry before
    /// the subclass's `load_state` hook runs.
    #[test]
    fn load_state_rejects_non_finite_restored_telemetry_before_the_hook() {
        Python::attach(|py| {
            let (mut adapter, calls) = adapter_with_load_calls(py);
            let bytes = encoded(
                &crafted_blob(
                    &adapter,
                    electric_output(),
                    raw_telemetry(&[("power", f64::INFINITY)], None),
                ),
                PY_EQUIPMENT_ENVELOPE_VERSION,
            );
            let err = adapter
                .load_state(&bytes)
                .expect_err("non-finite telemetry is rejected");
            assert!(
                err.to_string().contains("non-finite"),
                "the validation error precedes the hook, got: {err}"
            );
            assert_eq!(calls.len(), 0, "the subclass load_state hook must not run");
        });
    }

    #[test]
    fn load_state_rejects_invalid_stored_energy_before_the_hook() {
        Python::attach(|py| {
            for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
                let (mut adapter, calls) = adapter_with_load_calls(py);
                let mut blob = crafted_blob(
                    &adapter,
                    electric_output(),
                    raw_telemetry(&[("power", 1.0)], None),
                );
                blob.stored_energy_j = Some(value);
                let bytes = encoded(&blob, PY_EQUIPMENT_ENVELOPE_VERSION);

                assert!(
                    adapter.load_state(&bytes).is_err(),
                    "stored energy {value} must be rejected"
                );
                assert_eq!(
                    calls.len(),
                    0,
                    "stored energy {value} reached the subclass load_state hook"
                );
            }
        });
    }

    /// A valid blob restores the adapter's committed state, including the
    /// `stored_energy_j` cache that has no other observable surface, and the
    /// subclass's `load_state` hook receives the saved user bytes.
    #[test]
    fn load_state_commits_the_restored_caches_and_user_state() {
        Python::attach(|py| {
            let (mut adapter, calls) = adapter_with_load_calls(py);
            let mut blob = crafted_blob(
                &adapter,
                electric_output(),
                raw_telemetry(&[("power", 42.0)], None),
            );
            blob.user_state = vec![1, 2, 3];
            blob.stored_energy_j = Some(1234.0);
            let bytes = encoded(&blob, PY_EQUIPMENT_ENVELOPE_VERSION);

            adapter.load_state(&bytes).expect("a valid blob restores");

            assert_eq!(calls.len(), 1, "the subclass load_state hook ran once");
            assert_eq!(
                adapter.stored_energy_j(),
                Some(1234.0),
                "the stored energy cache restores"
            );
            assert_eq!(
                adapter.telemetry().get("power"),
                Some(42.0),
                "the restored telemetry value is committed"
            );
        });
    }

    /// The rollback snapshot is a detached structural copy: built-in
    /// containers are copied so a later in-place mutation cannot reach the
    /// snapshot, while a non-container object (a live equipment instance, a
    /// handle) is kept by reference rather than deep-copied.
    #[test]
    fn structural_copy_detaches_containers_and_keeps_other_objects() {
        Python::attach(|py| {
            let sentinel = PyBytes::new(py, b"sentinel");
            let inner = PyList::new(py, [1_i64, 2, 3]).expect("a list");
            let nested = PyDict::new(py);
            nested
                .set_item("tuple", (1_i64, 2_i64))
                .expect("tuple entry");
            let original = PyDict::new(py);
            original.set_item("list", &inner).expect("list entry");
            original.set_item("nested", &nested).expect("nested entry");
            original
                .set_item("sentinel", &sentinel)
                .expect("sentinel entry");

            let mut memo = HashMap::new();
            let snapshot = structural_copy(original.as_any(), &mut memo)
                .expect("the namespace copies")
                .cast_into::<PyDict>()
                .expect("a dict");

            // Mutate the original's containers in place after the snapshot.
            inner.append(4_i64).expect("append");
            nested.set_item("tuple", (9_i64, 9_i64)).expect("overwrite");

            let copied_list = snapshot
                .get_item("list")
                .expect("list entry")
                .expect("list entry")
                .cast_into::<PyList>()
                .expect("a list");
            assert_eq!(copied_list.len(), 3, "the snapshot list is detached");
            let copied_nested = snapshot
                .get_item("nested")
                .expect("nested entry")
                .expect("nested entry")
                .cast_into::<PyDict>()
                .expect("a dict");
            assert_eq!(
                copied_nested
                    .get_item("tuple")
                    .expect("tuple entry")
                    .expect("tuple entry")
                    .extract::<(i64, i64)>()
                    .expect("a tuple"),
                (1, 2),
                "the nested tuple is a detached copy"
            );
            assert!(
                snapshot
                    .get_item("sentinel")
                    .expect("sentinel entry")
                    .expect("sentinel entry")
                    .is(&sentinel),
                "a non-container object is kept by reference"
            );
        });
    }

    /// Deeply nested containers and cyclic graphs copy iteratively on a small
    /// worker thread stack without overflowing, preserving cycles, shared
    /// identity, and exact built-in container detachment.
    #[test]
    fn structural_copy_handles_deep_nesting_and_cycles_on_small_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                Python::attach(|py| {
                    const DEPTH: usize = 5_000;
                    // Build a depth-5,000 chain alternating list, dict, and tuple.
                    let leaf = PyList::new(py, [42_i64]).expect("leaf list");
                    let mut current = leaf.clone().into_any();
                    for i in 0..DEPTH {
                        current = match i % 3 {
                            0 => {
                                let list = PyList::empty(py);
                                list.append(&current).expect("append");
                                list.into_any()
                            }
                            1 => {
                                let dict = PyDict::new(py);
                                dict.set_item("next", &current).expect("set_item");
                                dict.into_any()
                            }
                            _ => PyTuple::new(py, [&current]).expect("tuple").into_any(),
                        };
                    }

                    // Add a shared list, self-referential list, self-referential dict,
                    // and cyclic list-through-tuple.
                    let shared = PyList::new(py, [7_i64]).expect("shared list");
                    let cyclic_list = PyList::empty(py);
                    cyclic_list.append(&cyclic_list).expect("self list");
                    let cyclic_dict = PyDict::new(py);
                    cyclic_dict
                        .set_item("self", &cyclic_dict)
                        .expect("self dict");
                    let tuple_cycle_list = PyList::empty(py);
                    let tuple_cycle = PyTuple::new(py, [&tuple_cycle_list]).expect("cycle tuple");
                    tuple_cycle_list
                        .append(&tuple_cycle)
                        .expect("append cycle tuple");
                    let py_set = PySet::new(py, [1_i64, 2_i64]).expect("set");

                    let root = PyDict::new(py);
                    root.set_item("deep", &current).expect("deep");
                    root.set_item("shared_a", &shared).expect("shared_a");
                    root.set_item("shared_b", &shared).expect("shared_b");
                    root.set_item("cyclic_list", &cyclic_list)
                        .expect("cyclic_list");
                    root.set_item("cyclic_dict", &cyclic_dict)
                        .expect("cyclic_dict");
                    root.set_item("tuple_cycle_list", &tuple_cycle_list)
                        .expect("tuple_cycle_list");
                    root.set_item("set", &py_set).expect("set");

                    let mut memo = HashMap::new();
                    let snapshot = structural_copy(root.as_any(), &mut memo)
                        .expect("iterative structural copy succeeds")
                        .cast_into::<PyDict>()
                        .expect("root dict");

                    // Mutate original leaf and set; snapshot must remain detached.
                    leaf.append(99_i64).expect("mutate leaf");
                    py_set.add(3_i64).expect("mutate set");

                    let mut cursor = snapshot.get_item("deep").expect("deep").expect("deep");
                    for i in (0..DEPTH).rev() {
                        cursor = match i % 3 {
                            0 => cursor
                                .cast_into::<PyList>()
                                .expect("list")
                                .get_item(0)
                                .expect("item 0"),
                            1 => cursor
                                .cast_into::<PyDict>()
                                .expect("dict")
                                .get_item("next")
                                .expect("next")
                                .expect("next"),
                            _ => cursor
                                .cast_into::<PyTuple>()
                                .expect("tuple")
                                .get_item(0)
                                .expect("item 0"),
                        };
                    }
                    let copied_leaf = cursor.cast_into::<PyList>().expect("copied leaf");
                    assert_eq!(
                        copied_leaf.extract::<Vec<i64>>().expect("leaf values"),
                        vec![42],
                        "the deep leaf list is detached from the original"
                    );

                    let sa = snapshot.get_item("shared_a").expect("sa").expect("sa");
                    let sb = snapshot.get_item("shared_b").expect("sb").expect("sb");
                    assert!(sa.is(&sb), "shared reference identity is preserved");
                    assert!(!sa.is(&shared), "shared list is detached from original");

                    let cl = snapshot
                        .get_item("cyclic_list")
                        .expect("cl")
                        .expect("cl")
                        .cast_into::<PyList>()
                        .expect("list");
                    assert!(!cl.is(&cyclic_list));
                    assert!(cl.get_item(0).expect("self").is(&cl));

                    let cd = snapshot
                        .get_item("cyclic_dict")
                        .expect("cd")
                        .expect("cd")
                        .cast_into::<PyDict>()
                        .expect("dict");
                    assert!(!cd.is(&cyclic_dict));
                    assert!(cd.get_item("self").expect("self").expect("self").is(&cd));

                    let tcl = snapshot
                        .get_item("tuple_cycle_list")
                        .expect("tcl")
                        .expect("tcl")
                        .cast_into::<PyList>()
                        .expect("list");
                    assert!(!tcl.is(&tuple_cycle_list));
                    let copied_tuple = tcl
                        .get_item(0)
                        .expect("tuple")
                        .cast_into::<PyTuple>()
                        .expect("tuple");
                    assert!(copied_tuple.get_item(0).expect("back").is(&tcl));

                    let copied_set = snapshot
                        .get_item("set")
                        .expect("set")
                        .expect("set")
                        .cast_into::<PySet>()
                        .expect("set");
                    assert_eq!(copied_set.len(), 2, "copied set is detached");
                });
            })
            .expect("spawn 512 KiB worker thread");
        handle.join().expect("worker thread completed cleanly");
    }

    #[test]
    fn rollback_state_distinguishes_restored_hook_error_from_corrupted() {
        Python::attach(|py| {
            let module =
                PyModule::new(py, "rollback_state_test_module").expect("create the test's module");
            crate::_hares(&module).expect("register the classes");
            let globals = PyDict::new(py);
            for name in [
                "CustomEquipment",
                "CoreOutput",
                "EndUse",
                "CoreCapabilities",
                "EquipmentDescriptor",
                "PortDeclaration",
            ] {
                globals
                    .set_item(name, module.getattr(name).expect("the class"))
                    .expect("globals");
            }
            let source = "\
class RollbackModel(CustomEquipment):
    def __init__(self):
        super().__init__()
        self.value = 10
        self.fail_load = False
        self.fail_dict_reads = False

    def __getattribute__(self, name):
        if name == \"__dict__\" and object.__getattribute__(self, \"fail_dict_reads\"):
            raise RuntimeError(\"namespace restore blocked\")
        return super().__getattribute__(name)

    def descriptor(self):
        return EquipmentDescriptor(
            name=\"RollbackEquipment\",
            end_use=EndUse.OTHER,
            equipment_type=\"RollbackEquipment\",
            core_capabilities=CoreCapabilities.ELECTRIC,
        )

    def ports(self):
        return [PortDeclaration.electrical()]

    def step(self, env, dt_s, ports):
        return CoreOutput(electric_w=0.0, electric_convention=\"consumption\")

    def save_state(self):
        return str(self.value).encode()

    def load_state(self, state):
        self.value = -1
        if self.fail_load:
            raise ValueError(\"hook rejected rollback\")
        self.value = int(state.decode())

    def checkpoint_version(self):
        return 1

model = RollbackModel()
";
            let code = CString::new(source).expect("source has no interior NUL");
            py.run(code.as_c_str(), Some(&globals), None)
                .expect("define RollbackModel");
            let obj = globals
                .get_item("model")
                .expect("globals")
                .expect("model is set");
            let slot: PyErrorSlot = Arc::new(Mutex::new(None));
            let mut adapter = build_adapter(py, &obj, &slot).expect("build adapter");
            adapter.core_output = electric_output();

            // 1. Clean rollback returns Restored.
            let saved = adapter.save_rollback_state().expect("save_rollback_state");
            let outcome = adapter.rollback_state(&saved);
            assert!(
                matches!(outcome, ComponentRollback::Restored),
                "clean rollback must return Restored, got: {outcome:?}"
            );

            // 2. Hook failure with intact RollbackPoint returns RestoredWithHookError
            //    and restores the mutated attribute back to the pre-restore value.
            obj.setattr("value", 20).expect("set value=20");
            obj.setattr("fail_load", true).expect("enable fail_load");
            let saved_fail = adapter
                .save_rollback_state()
                .expect("save_rollback_state before hook fail");
            let outcome = adapter.rollback_state(&saved_fail);
            assert!(
                matches!(outcome, ComponentRollback::RestoredWithHookError(_)),
                "hook error with intact rollback point must return RestoredWithHookError, got: {outcome:?}"
            );
            assert_eq!(
                obj.getattr("value")
                    .expect("value")
                    .extract::<i64>()
                    .expect("i64"),
                20,
                "detached rollback point restored value"
            );
            assert!(
                crate::py_bridge::take_py_error(&slot).is_some(),
                "hook exception stays stashed in the error slot"
            );

            // 3. Hook failure where RollbackPoint namespace restore also fails
            //    returns Corrupted so the dwelling fails closed.
            obj.setattr("fail_dict_reads", true)
                .expect("block __dict__ reads");
            let outcome = adapter.rollback_state(&saved_fail);
            assert!(
                matches!(outcome, ComponentRollback::Corrupted(_)),
                "failed RollbackPoint restore must return Corrupted, got: {outcome:?}"
            );
            obj.setattr("fail_dict_reads", false)
                .expect("unblock __dict__ reads");
            let _ = crate::py_bridge::take_py_error(&slot);

            // 4. Corrupt envelope bytes return Corrupted before invoking the hook.
            let outcome = adapter
                .rollback_state(&EquipmentRollback::from_bytes(b"not-a-valid-blob".to_vec()));
            assert!(
                matches!(outcome, ComponentRollback::Corrupted(_)),
                "corrupt envelope must return Corrupted, got: {outcome:?}"
            );
        });
    }

    #[test]
    fn rollback_state_corrupts_slots_only_subclass_on_hook_error() {
        Python::attach(|py| {
            let module = PyModule::new(py, "_test_slots_rollback").expect("module");
            crate::_hares(&module).expect("register the classes");
            let globals = PyDict::new(py);
            for name in [
                "CustomEquipment",
                "CoreOutput",
                "EndUse",
                "CoreCapabilities",
                "EquipmentDescriptor",
                "PortDeclaration",
                "Mode",
            ] {
                globals
                    .set_item(name, module.getattr(name).expect("the class"))
                    .expect("globals");
            }
            let source = "\
class SlotsRollbackModel(CustomEquipment):
    __slots__ = (\"value\", \"fail_load\")

    def __init__(self):
        super().__init__()
        self.value = 10
        self.fail_load = False

    def descriptor(self):
        return EquipmentDescriptor(
            name=\"SlotsRollbackEquipment\",
            end_use=EndUse.OTHER,
            equipment_type=\"SlotsRollbackEquipment\",
            core_capabilities=CoreCapabilities.ELECTRIC | CoreCapabilities.HAS_MODE,
        )

    def ports(self):
        return [PortDeclaration.electrical()]

    def step(self, env, dt_s, ports):
        return CoreOutput(electric_w=0.0, electric_convention=\"consumption\")

    def save_state(self):
        return str(self.value).encode()

    def load_state(self, state):
        self.value = -1
        if self.fail_load:
            raise ValueError(\"slots hook rejected rollback\")
        self.value = int(state.decode())

    def checkpoint_version(self):
        return 1

model = SlotsRollbackModel()
";
            let code = CString::new(source).expect("source has no interior NUL");
            py.run(code.as_c_str(), Some(&globals), None)
                .expect("define SlotsRollbackModel");
            let obj = globals
                .get_item("model")
                .expect("globals")
                .expect("model is set");
            assert!(
                !obj.hasattr("__dict__").expect("hasattr"),
                "test model must be __slots__-only without a __dict__"
            );
            let slot: PyErrorSlot = Arc::new(Mutex::new(None));
            let mut adapter = build_adapter(py, &obj, &slot).expect("build adapter");
            let mut output = electric_output();
            output.state.operating_mode = Some(OperatingMode::Heating);
            adapter.core_output = output;
            adapter.mode = OperatingMode::Heating;
            adapter
                .write_base_mode(OperatingMode::Heating)
                .expect("mirror initial mode");

            // 1. A __slots__-only subclass whose rollback load_state succeeds
            //    still returns ComponentRollback::Restored.
            let saved = adapter.save_rollback_state().expect("save_rollback_state");
            obj.setattr("value", 99).expect("mutate slot value");
            let outcome = adapter.rollback_state(&saved);
            assert!(
                matches!(outcome, ComponentRollback::Restored),
                "clean __slots__ rollback must return Restored, got: {outcome:?}"
            );
            assert_eq!(
                obj.getattr("value")
                    .expect("value")
                    .extract::<i64>()
                    .expect("i64"),
                10,
                "clean __slots__ rollback restored slot value"
            );

            // 2. When a __slots__-only subclass raises in load_state during
            //    rollback, there is no __dict__ snapshot to undo slot
            //    mutations, so rollback_state must return Corrupted while still
            //    restoring the mirrored base mode.
            obj.setattr("value", 20).expect("set value=20");
            obj.setattr("fail_load", true).expect("enable fail_load");
            let saved_fail = adapter
                .save_rollback_state()
                .expect("save_rollback_state before hook fail");
            adapter
                .write_base_mode(OperatingMode::Cooling)
                .expect("overwrite base mode before rollback");
            let outcome = adapter.rollback_state(&saved_fail);
            match outcome {
                ComponentRollback::Corrupted(HaresError::HostEquipment {
                    operation,
                    message,
                    ..
                }) => {
                    assert_eq!(operation, "load_state");
                    assert!(
                        message.contains("__slots__-only"),
                        "expected __slots__-only diagnostic, got: {message}"
                    );
                }
                other => {
                    panic!(
                        "__slots__-only hook failure during rollback must return Corrupted(HostEquipment), got: {other:?}"
                    );
                }
            }
            let base = obj
                .cast::<PyCustomEquipment>()
                .expect("PyCustomEquipment base");
            assert_eq!(
                operating_mode_from(base.borrow().current_mode),
                OperatingMode::Heating,
                "mirrored base mode is still restored on __slots__-only rollback failure"
            );
            assert!(
                crate::py_bridge::take_py_error(&slot).is_some(),
                "hook exception stays stashed in the error slot"
            );
        });
    }

    /// Runs `source` (which must define a `model` instance of a
    /// `CustomEquipment` subclass) in a fresh module carrying this test
    /// binary's registered classes, and adapts the instance.
    fn adapter_from_subclass(
        py: Python<'_>,
        module_name: &str,
        source: &str,
    ) -> (PyEquipmentAdapter, PyErrorSlot) {
        let module = PyModule::new(py, module_name).expect("create the test's module");
        crate::_hares(&module).expect("register the classes");
        let globals = PyDict::new(py);
        for name in [
            "CustomEquipment",
            "CoreOutput",
            "EndUse",
            "CoreCapabilities",
            "EquipmentDescriptor",
            "PortDeclaration",
        ] {
            globals
                .set_item(name, module.getattr(name).expect("the class"))
                .expect("globals");
        }
        let code = CString::new(source).expect("source has no interior NUL");
        py.run(code.as_c_str(), Some(&globals), None)
            .expect("run the test's subclass source");
        let obj = globals
            .get_item("model")
            .expect("globals")
            .expect("model is set");
        let slot: PyErrorSlot = Arc::new(Mutex::new(None));
        let adapter = build_adapter(py, &obj, &slot).expect("the test model adapts");
        (adapter, slot)
    }

    #[test]
    fn unoverridden_custom_equipment_skips_electrical_service_validation() {
        Python::attach(|py| {
            let source = "\
class Unvalidated(CustomEquipment):
    def descriptor(self):
        return EquipmentDescriptor(
            name=\"Unvalidated\",
            end_use=EndUse.OTHER,
            equipment_type=\"Unvalidated\",
        )

    def step(self, env, dt_s, ports):
        return CoreOutput()

model = Unvalidated()
";
            let (adapter, _slot) =
                adapter_from_subclass(py, "electrical_service_noop_module", source);
            assert!(
                !adapter.has_validate_electrical_service,
                "an unoverridden hook must be cached as absent"
            );
            // A later instance attribute must not be dispatched when the
            // construction-time cache says the subclass has no hook.
            adapter
                .obj
                .bind(py)
                .setattr("validate_electrical_service", py.None())
                .expect("install a non-callable instance attribute");
            let warnings = adapter
                .validate_electrical_service(ElectricalService::iec_single_phase_230v())
                .expect("the default validation accepts every service");
            assert!(warnings.is_empty());
        });
    }

    #[test]
    fn overridden_electrical_service_hook_receives_the_seven_key_table() {
        Python::attach(|py| {
            let source = "\
class ServiceRecorder(CustomEquipment):
    def __init__(self):
        super().__init__()
        self.calls = []

    def descriptor(self):
        return EquipmentDescriptor(
            name=\"ServiceRecorder\",
            end_use=EndUse.OTHER,
            equipment_type=\"ServiceRecorder\",
        )

    def validate_electrical_service(self, service):
        self.calls.append(service)

    def step(self, env, dt_s, ports):
        return CoreOutput()

model = ServiceRecorder()
";
            let (adapter, _slot) =
                adapter_from_subclass(py, "electrical_service_dict_module", source);
            assert!(
                adapter.has_validate_electrical_service,
                "an overridden hook must be cached as present"
            );
            let service = ElectricalService {
                phase: hares_types::ServicePhase::SplitPhase,
                line_to_neutral_v: 120.0,
                line_to_line_v: Some(240.0),
                standard: hares_types::ElectricalStandard::Nec,
                busbar_rule: hares_types::BusbarRule::ServiceRated,
                main_breaker_a: Some(200),
                busbar_rating_a: Some(225),
            };
            adapter
                .validate_electrical_service(service)
                .expect("the recorder accepts the service");

            let calls = adapter
                .obj
                .bind(py)
                .getattr("calls")
                .expect("calls")
                .cast_into::<PyList>()
                .expect("a list");
            assert_eq!(calls.len(), 1, "the hook ran once");
            let dict = calls
                .get_item(0)
                .expect("the recorded call")
                .cast_into::<PyDict>()
                .expect("a dict");
            assert_eq!(dict.len(), 7, "exactly the seven uniform keys");
            assert_eq!(
                dict.get_item("phase")
                    .expect("phase")
                    .expect("phase present")
                    .extract::<String>()
                    .expect("a string"),
                "split_phase"
            );
            assert_eq!(
                dict.get_item("line_to_neutral_v")
                    .expect("line_to_neutral_v")
                    .expect("line_to_neutral_v present")
                    .extract::<f64>()
                    .expect("a float"),
                120.0
            );
            assert_eq!(
                dict.get_item("line_to_line_v")
                    .expect("line_to_line_v")
                    .expect("line_to_line_v present")
                    .extract::<f64>()
                    .expect("a float"),
                240.0
            );
            assert_eq!(
                dict.get_item("standard")
                    .expect("standard")
                    .expect("standard present")
                    .extract::<String>()
                    .expect("a string"),
                "nec"
            );
            assert_eq!(
                dict.get_item("busbar_rule")
                    .expect("busbar_rule")
                    .expect("busbar_rule present")
                    .extract::<String>()
                    .expect("a string"),
                "service_rated"
            );
            assert_eq!(
                dict.get_item("main_breaker_a")
                    .expect("main_breaker_a")
                    .expect("main_breaker_a present")
                    .extract::<u32>()
                    .expect("an integer"),
                200
            );
            assert_eq!(
                dict.get_item("busbar_rating_a")
                    .expect("busbar_rating_a")
                    .expect("busbar_rating_a present")
                    .extract::<u32>()
                    .expect("an integer"),
                225
            );
        });
    }

    #[test]
    fn electrical_service_hook_exception_is_recorded_with_its_payload() {
        Python::attach(|py| {
            let source = "\
class ServiceRejection(ValueError):
    pass

class RejectingService(CustomEquipment):
    def descriptor(self):
        return EquipmentDescriptor(
            name=\"RejectingService\",
            end_use=EndUse.OTHER,
            equipment_type=\"RejectingService\",
        )

    def validate_electrical_service(self, service):
        raise ServiceRejection(\"candidate rejected\", 7)

    def step(self, env, dt_s, ports):
        return CoreOutput()

model = RejectingService()
";
            let (adapter, slot) =
                adapter_from_subclass(py, "electrical_service_reject_module", source);
            let err = adapter
                .validate_electrical_service(ElectricalService::north_america_split_phase())
                .expect_err("the hook rejection fails validation");
            match &err {
                HaresError::HostEquipment { operation, .. } => {
                    assert_eq!(operation, "validate_electrical_service");
                }
                other => panic!("expected a host equipment error, got: {other:?}"),
            }
            let recorded =
                crate::py_bridge::take_py_error(&slot).expect("the hook exception is recorded");
            Python::attach(|py| {
                let value = recorded.value(py);
                assert_eq!(
                    value.get_type().name().expect("type name").to_string(),
                    "ServiceRejection"
                );
                assert!(value.is_instance_of::<PyValueError>());
                assert_eq!(
                    value
                        .getattr("args")
                        .expect("args")
                        .extract::<(String, i64)>()
                        .expect("the original args"),
                    ("candidate rejected".to_string(), 7)
                );
            });
        });
    }
}
