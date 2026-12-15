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

use hares_equipment::{Equipment, EquipmentConfig, apply_identity_write};
use hares_types::rng::RngStream;
use hares_types::{
    BusId, CoreOutput, ElectricalService, EnvironmentState, EquipmentDescriptor, EquipmentId,
    FuelType, HaresError, OperatingMode, PortContribution, PortDeclaration, PortSlots, PortType,
    ResolvedParameter, Telemetry, ThermalCategory, Warning, ZoneId, ZoneState,
    ensure_signal_supported,
};
use pyo3::exceptions::{
    PyKeyError, PyNotImplementedError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyTuple};

use crate::py_actor::{PyMode, PySignal};
use crate::py_bridge::{PyErrorSlot, ReentryGuard, record_py_error};
use crate::py_enums::{PyFuelType, PyThermalCategory};
use crate::py_equipment::{PyCoreOutput, PyEquipmentDescriptor, PyPortDeclaration};

/// The default nominal service voltage a custom equipment sees when no
/// resolved electrical service reached its `init`: the North American
/// single-phase line-to-neutral value.
const DEFAULT_NOMINAL_VOLTAGE_V: f64 = 120.0;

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
    automatic_thermal_zones: HashSet<ZoneId>,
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
                automatic_thermal_zones: automatic_thermal_zones.clone(),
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
        let automatic_thermal_zones = std::mem::take(&mut state.automatic_thermal_zones);
        let explicit_latent_zones = std::mem::take(&mut state.explicit_latent_zones);
        let mut contributions = std::mem::take(&mut state.contributions);
        let automatic: Vec<PortContribution> = contributions
            .iter()
            .filter_map(|contribution| match contribution {
                PortContribution::Humidity {
                    zone,
                    moisture_mass_flow_kg_s,
                } if automatic_thermal_zones.contains(zone)
                    || !explicit_latent_zones.contains(zone) =>
                {
                    Some(PortContribution::Thermal {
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
                    })
                }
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

#[pymethods]
impl PyStepPorts {
    #[pyo3(signature = (active_power_w, reactive_power_var=0.0, *, bus_id=0))]
    fn add_electrical(
        &self,
        active_power_w: f64,
        reactive_power_var: f64,
        bus_id: u16,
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
        zone: u16,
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

    fn add_shortwave(&self, zone: u16, shortwave_w: f64) -> PyResult<()> {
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

    fn add_humidity(&self, zone: u16, moisture_mass_flow_kg_s: f64) -> PyResult<()> {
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
    has_apply_control: bool,
    has_reset_stochastic_state: bool,
    uses_rng_stream: bool,
    pending_error: Option<HaresError>,
    warnings: Vec<Warning>,
}

impl PyEquipmentAdapter {
    fn record_host_error(&self, operation: &str, err: PyErr) -> HaresError {
        let message = err.to_string();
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

    fn apply_operating_mode(&mut self, output: &CoreOutput) {
        if let Some(mode) = output.state.operating_mode {
            self.mode = mode;
        }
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
            rng_seed: self.rng_stream.map(|stream| stream.seed.to_vec()),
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
                self.commit_staged_telemetry(&staging);
                self.apply_operating_mode(&output);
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
                self.mode = operating_mode_from(mode);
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
            return Err(HaresError::Equipment(format!(
                "equipment '{}' declares control capabilities but does not override apply_control",
                self.descriptor.name
            )));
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
        self.call_python("reseed", |py| {
            let seed_bytes = PyBytes::new(py, &seed);
            self.obj
                .bind(py)
                .call_method1("reseed", (seed_bytes,))
                .map(|_| ())
        })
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
        self.commit_staged_telemetry(&staging);
        self.apply_operating_mode(&output);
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
        Err(HaresError::Equipment(format!(
            "equipment '{}': custom-equipment checkpointing is not yet implemented",
            self.descriptor.name
        )))
    }

    fn load_state(&mut self, _state: &[u8]) -> hares_equipment::Result<()> {
        Err(HaresError::Equipment(format!(
            "equipment '{}': custom-equipment checkpointing is not yet implemented",
            self.descriptor.name
        )))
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

fn is_overridden(py: Python<'_>, obj: &Bound<'_, PyAny>, name: &str) -> bool {
    let base = py.get_type::<PyCustomEquipment>();
    match (obj.get_type().getattr(name), base.getattr(name)) {
        (Ok(subclass), Ok(base_method)) => !subclass.is(&base_method),
        _ => false,
    }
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
        has_prepare_control: is_overridden(py, obj, "prepare_control"),
        has_update_control: is_overridden(py, obj, "update_control"),
        has_validate_control: is_overridden(py, obj, "validate_control"),
        has_apply_control: is_overridden(py, obj, "apply_control"),
        has_reset_stochastic_state: is_overridden(py, obj, "reset_stochastic_state"),
        uses_rng_stream,
        pending_error: None,
        warnings: Vec::new(),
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
            let message = err.to_string();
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
