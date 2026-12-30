//! Python bindings for actors.
//!
//! Provides Python actors that implement the Rust [`Actor`] trait.
//! Python users subclass the `Actor` base class and implement `decide(env)`.
//!
//! # Strong Types
//!
//! All signal types are strongly typed enums to prevent runtime errors:
//! - [`Mode`]: Off, Heating, Cooling, Standby
//! - [`Priority`]: Schedule, UserOverride, Grid, Safety
//! - [`Signal`]: ThermalSetpoint, ModeOverride, LoadFraction, PowerLimit
//!
//! # Example (Python)
//!
//! ```python
//! from hares import Actor, DispatchRequest, Signal, Mode, Priority
//!
//! class MyThermostat(Actor):
//!     def __init__(self, target: str):
//!         self.target = target
//!         self.name = f"Thermostat({target})"
//!
//!     def decide(self, env) -> list[DispatchRequest]:
//!         zones = env["zones"]
//!         if zones and zones[0]["temperature_c"] < 18.0:
//!             return [DispatchRequest.thermal_setpoint(
//!                 target=self.target,
//!                 heating_c=20.0,
//!                 priority=Priority.user_override(),
//!             )]
//!         return []
//! ```

use std::collections::HashSet;
use std::sync::Arc;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_types::{
    ControlSignal, DutyCycleComponent, EnvironmentState, EvConnectionState, HaresError,
    OperatingMode, ProtocolId, Telemetry, TelemetryField,
};

use crate::py_enums::{
    PyDutyCycleComponent, PyEvConnectionState, PyIdealCapacityMode, PyInverterPriority,
};
use crate::utils::{strict_u16, validate_finite, validate_thermal_setpoint_band};
use pyo3::exceptions::{PyKeyError, PyNotImplementedError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyInt};

/// Python actor base class.
#[pyclass(name = "Actor", subclass)]
pub struct PyActor {
    cached_name: Arc<str>,
    /// The output variable names the registered wrapper installed from the
    /// actor's declarations: the exact set `set_output` accepts. Empty until
    /// registration, so an unregistered actor's every publication is
    /// undeclared.
    declared_keys: Arc<HashSet<String>>,
    /// The publications `set_output` collected during the current `decide()`,
    /// drained into the wrapper's sealed telemetry when the call returns.
    published: Vec<(String, f64)>,
}

#[pymethods]
impl PyActor {
    #[new]
    fn new() -> Self {
        Self {
            cached_name: Arc::from("PyActor"),
            declared_keys: Arc::new(HashSet::new()),
            published: Vec::new(),
        }
    }

    #[setter]
    fn set_name(&mut self, name: String) {
        self.cached_name = Arc::from(name);
    }

    #[getter]
    fn name(&self) -> &str {
        &self.cached_name
    }

    /// The actor's declared output variables. A Python actor overrides this
    /// to return `hares.OutputVariable` objects; the default declares
    /// nothing. Read once by `add_actor`, which builds the wrapper's sealed
    /// telemetry from them.
    fn output_variables(&self) -> Vec<Py<PyOutputVariable>> {
        Vec::new()
    }

    /// Publishes one output variable's value for this step. An undeclared
    /// name raises `KeyError` at once, and the attempted publication still
    /// latches the sealed telemetry: an undeclared published key fails the
    /// step naming the actor and the key even when this error is caught. A
    /// non-finite value latches like any actor's telemetry write.
    #[pyo3(signature = (name, value))]
    fn set_output(&mut self, name: String, value: f64) -> PyResult<()> {
        self.published.push((name.clone(), value));
        if !self.declared_keys.contains(&name) {
            return Err(PyErr::new::<PyKeyError, _>(format!(
                "'{name}' is not a declared output variable of actor '{}'; declare it in \
                 output_variables()",
                self.cached_name
            )));
        }
        Ok(())
    }

    /// The actor's mutable decision state, serialized for the checkpoint.
    /// The default actor carries none and returns empty bytes; a stateful
    /// actor overrides this to return its state (any `bytes`), and must
    /// override `load_state` with the matching read. The episode's reset
    /// restores the construction snapshot through the same hook, so the
    /// saved state is also the episode's starting state.
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Restores what this actor's `save_state` serialized. The default
    /// accepts only an empty blob (the no-state contract): a non-empty one
    /// means the actor saved state it cannot restore, and is refused
    /// instead of silently dropping it.
    fn load_state(&mut self, state: &[u8]) -> PyResult<()> {
        if state.is_empty() {
            return Ok(());
        }
        Err(PyNotImplementedError::new_err(
            "this actor's checkpoint carries non-empty state but it does not \
             implement load_state(state): a stateful actor must override both \
             save_state() and load_state(state)",
        ))
    }

    /// The schema version of the blob `save_state` returns; bump whenever
    /// the serialized shape changes. The checkpoint records it beside the
    /// blob and refuses a restore across versions.
    fn checkpoint_version(&self) -> u32 {
        1
    }
}

/// One declared output variable of a Python actor: the typed declaration
/// (`name`, unit, kind, aggregation, sampling, nullability, labels,
/// description) the output catalogue and the wrapper's sealed telemetry are
/// built from. Validated through the shared declaration parser used by
/// `TelemetryField`.
#[pyclass(name = "OutputVariable")]
pub struct PyOutputVariable {
    field: TelemetryField,
    /// The aggregation the caller declared, `None` when it declared none and
    /// the kind's default rule applies. Kept beside the validated field
    /// because the field stores only the effective rule.
    declared_aggregation: Option<String>,
}

#[pymethods]
impl PyOutputVariable {
    #[new]
    #[pyo3(signature = (
        name,
        unit,
        kind,
        aggregation=None,
        across_homes=None,
        sampling=None,
        nullable=false,
        labels=None,
        description=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        unit: String,
        kind: String,
        aggregation: Option<String>,
        across_homes: Option<String>,
        sampling: Option<String>,
        nullable: bool,
        labels: Option<Vec<String>>,
        description: Option<String>,
    ) -> PyResult<Self> {
        let field = crate::py_output_decl::parse(
            "output variable",
            name,
            unit,
            kind,
            aggregation.clone(),
            across_homes,
            sampling,
            nullable,
            labels,
            description,
        )?;
        Ok(Self {
            field,
            declared_aggregation: aggregation,
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.field.name
    }

    #[getter]
    fn unit(&self) -> String {
        self.field.unit.symbol().to_string()
    }

    #[getter]
    fn kind(&self) -> &'static str {
        self.field.kind.tag()
    }

    /// The over-time aggregation the caller declared, `None` when it
    /// declared none and the kind's default rule applies.
    #[getter]
    fn aggregation(&self) -> Option<&str> {
        self.declared_aggregation.as_deref()
    }

    #[getter]
    fn across_homes(&self) -> Option<&'static str> {
        crate::py_output_decl::across_homes_tag(&self.field)
    }

    #[getter]
    fn sampling(&self) -> &'static str {
        crate::py_output_decl::sampling_tag(&self.field)
    }

    #[getter]
    fn nullable(&self) -> bool {
        self.field.nullable
    }

    #[getter]
    fn labels(&self) -> Option<Vec<String>> {
        crate::py_output_decl::enum_labels(&self.field)
    }

    #[getter]
    fn description(&self) -> &str {
        &self.field.description
    }

    fn __repr__(&self) -> String {
        format!(
            "OutputVariable({}, {}, {})",
            self.field.name,
            self.field.unit.symbol(),
            self.field.kind.tag()
        )
    }
}

impl PyOutputVariable {
    /// The typed declaration the wrapper's sealed telemetry and the output
    /// catalogue are built from. Every field was validated at construction.
    pub(crate) fn to_field(&self) -> TelemetryField {
        self.field.clone()
    }
}

/// Rust wrapper for Python actor that implements the Actor trait.
pub struct PyActorWrapper {
    obj: Py<PyActor>,
    name: Arc<str>,
    /// The actor's typed declarations, read once from the Python actor's
    /// `output_variables()`.
    declared: Vec<TelemetryField>,
    /// The schema version of the actor's saved state, read once from the
    /// Python actor's `checkpoint_version()` beside the declarations: a
    /// version the Python actor fails to report refuses the registration.
    checkpoint_version: u32,
    /// The sealed telemetry map the declarations build
    /// (`Telemetry::from_fields`): exactly the declared keys are registered,
    /// and every later undeclared write latches.
    telemetry: Telemetry,
    /// Set when `decide()` raises an exception or returns an invalid type.
    /// Once set, `healthy()` returns false and the engine should not dispatch
    /// output from this actor.
    pub last_error: Option<String>,
}

impl PyActorWrapper {
    pub fn new(py: Python<'_>, obj: Py<PyActor>) -> PyResult<Self> {
        let name = obj
            .bind(py)
            .getattr("name")
            .and_then(|n| n.extract::<String>())
            .unwrap_or_else(|_| "PyActor".to_string());
        let declared = Self::read_declarations(py, &obj)?;
        let checkpoint_version = obj
            .bind(py)
            .call_method0("checkpoint_version")
            .and_then(|version| version.extract::<u32>())
            .map_err(|e| {
                PyValueError::new_err(format!(
                    "the Python actor '{name}' must report an integer \
                     checkpoint_version(): {e}"
                ))
            })?;
        let telemetry = Telemetry::from_fields(&declared);
        {
            let mut actor = obj.bind(py).borrow_mut();
            let keys: HashSet<String> = declared
                .iter()
                .map(|field| field.name.to_string())
                .collect();
            actor.declared_keys = Arc::new(keys);
        }
        Ok(Self {
            name: Arc::from(name),
            obj,
            declared,
            checkpoint_version,
            telemetry,
            last_error: None,
        })
    }

    /// Reads the Python actor's `output_variables()` once: the declared
    /// surface the sealed telemetry, the catalogue and `set_output`'s
    /// accepted key set are built from. Every Python error the read raises
    /// (the method's own exceptions, a wrong element type) surfaces through
    /// `add_actor`.
    fn read_declarations(py: Python<'_>, obj: &Py<PyActor>) -> PyResult<Vec<TelemetryField>> {
        let list = obj.bind(py).call_method0("output_variables")?;
        let variables = list.extract::<Vec<Py<PyOutputVariable>>>()?;
        Ok(variables
            .iter()
            .map(|variable| variable.bind(py).borrow().to_field())
            .collect())
    }
}

impl hares_core::Actor for PyActorWrapper {
    fn name(&self) -> &str {
        &self.name
    }
    fn output_variables(&self) -> &[TelemetryField] {
        &self.declared
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn healthy(&self) -> bool {
        self.last_error.is_none()
    }

    fn health_detail(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The Python actor's serialized decision state: its own
    /// `save_state()` bytes. A Python error refuses the checkpoint naming
    /// the actor, so a state the actor cannot serialize never silently
    /// leaves the checkpoint.
    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        Python::attach(|py| {
            self.obj
                .bind(py)
                .call_method0("save_state")
                .and_then(|state| state.extract::<Vec<u8>>())
                .map_err(|e| {
                    HaresError::Io(format!(
                        "Python actor '{}': save_state failed: {e}",
                        self.name
                    ))
                })
        })
    }

    /// Restores the Python actor's decision state through its own
    /// `load_state(state)`. A Python error refuses the restore naming the
    /// actor; the checkpoint's empty-blob and version gates ran already.
    fn load_state(&mut self, data: &[u8]) -> Result<(), HaresError> {
        Python::attach(|py| {
            let bytes = pyo3::types::PyBytes::new(py, data);
            self.obj
                .bind(py)
                .call_method1("load_state", (&bytes,))
                .map_err(|e| {
                    HaresError::Io(format!(
                        "Python actor '{}': load_state failed: {e}",
                        self.name
                    ))
                })?;
            Ok(())
        })
    }

    /// The schema version read once at registration (beside the actor's
    /// declared output variables); the checkpoint records it beside every
    /// blob this actor saves.
    fn checkpoint_version(&self) -> u32 {
        self.checkpoint_version
    }

    fn decide(&mut self, env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
        Python::attach(|py| {
            let obj = self.obj.bind(py);

            // Refresh cached name in case Python code updated it
            if let Ok(n) = obj.getattr("name").and_then(|v| v.extract::<String>())
                && n.as_str() != &*self.name
            {
                self.name = Arc::from(n);
            }

            let env_dict = environment_to_py_dict(py, env);

            let result = obj.call_method1("decide", (&env_dict,));

            // This decide()'s publications land in the sealed map, whatever
            // the call returned: a declared key updates its value, an
            // undeclared one latches (the publication was attempted even
            // when its KeyError was caught), and a non-finite value latches
            // like any actor's write.
            {
                let mut actor = obj.borrow_mut();
                let published = std::mem::take(&mut actor.published);
                for (key, value) in published {
                    self.telemetry.set(&key, value);
                }
            }

            match result {
                Ok(result) => match result.extract::<Vec<PyDispatchRequest>>() {
                    Ok(requests) => {
                        for req in requests {
                            match req.into_dispatch_request() {
                                Ok(dr) => out.push(dr),
                                Err(e) => {
                                    let msg = format!("decide() returned invalid signal: {e}");
                                    tracing::error!(
                                        actor = %self.name,
                                        error = %e,
                                        "Python actor decide() returned invalid signal"
                                    );
                                    self.last_error = Some(msg);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("decide() returned invalid type: {e}");
                        tracing::error!(
                            actor = %self.name,
                            error = %e,
                            "Python actor decide() returned invalid type"
                        );
                        self.last_error = Some(msg);
                    }
                },
                Err(e) => {
                    let msg = format!("decide() raised exception: {e}");
                    tracing::error!(
                        actor = %self.name,
                        error = %e,
                        "Python actor decide() raised exception"
                    );
                    self.last_error = Some(msg);
                }
            }
        });
    }
}

fn environment_to_py_dict<'py>(py: Python<'py>, env: &EnvironmentState) -> Bound<'py, PyDict> {
    let dict = PyDict::new(py);

    let zones: Vec<Bound<'py, PyDict>> = env
        .zones
        .iter()
        .map(|zone| {
            let z = PyDict::new(py);
            let _ = z.set_item("id", zone.id.0);
            let _ = z.set_item("temperature_c", zone.temperature_c);
            let _ = z.set_item("humidity_ratio", zone.humidity_ratio);
            let _ = z.set_item(
                "relative_humidity",
                hares_physics::psychrometrics::zone_relative_humidity(
                    zone,
                    env.weather.pressure_pa(),
                ),
            );
            let _ = z.set_item("volume_m3", zone.volume_m3);
            z
        })
        .collect();
    let _ = dict.set_item("zones", zones);

    let weather = PyDict::new(py);
    let _ = weather.set_item("outdoor_temp_c", env.weather.outdoor_temp_c);
    let _ = weather.set_item("outdoor_humidity_ratio", env.weather.outdoor_humidity_ratio);
    let _ = weather.set_item("wind_speed_m_s", env.weather.wind_speed_m_s);
    let _ = weather.set_item("wind_dir_deg", env.weather.wind_dir_deg);
    let _ = weather.set_item("ground_temp_c", env.weather.ground_temp_c);
    let _ = weather.set_item("sky_temp_c", env.weather.sky_temp_c);
    let _ = weather.set_item("pressure_kpa", env.weather.pressure_kpa);
    let _ = weather.set_item("ghi_w_m2", env.weather.ghi_w_m2);
    let _ = weather.set_item("dni_w_m2", env.weather.dni_w_m2);
    let _ = weather.set_item("dhi_w_m2", env.weather.dhi_w_m2);
    let _ = weather.set_item("solar_altitude_deg", env.weather.solar_altitude_deg);
    let _ = dict.set_item("weather", weather);

    let grid = PyDict::new(py);
    let _ = grid.set_item("voltage_pu", env.grid.voltage_pu);
    let _ = grid.set_item("frequency_hz", env.grid.frequency_hz);
    let _ = grid.set_item("nominal_frequency_hz", env.grid.nominal_frequency_hz);
    // Outage/islanding observability (VPP / resilience RL): `voltage_pu` is
    // the utility service voltage (0.0 = outage); `bus_voltage_pu` is what
    // equipment actually sees (nonzero when a backup source islands the
    // home). See GridState in hares-types.
    let _ = grid.set_item(
        "bus_voltage_pu",
        env.grid.bus_voltage_pu(hares_types::BusId::MAIN),
    );
    let _ = grid.set_item("islanded", env.grid.islanded());
    let _ = dict.set_item("grid", grid);

    let _ = dict.set_item("current_time", env.current_time.to_rfc3339());
    let _ = dict.set_item("time_res_s", env.time_res.num_seconds());

    dict
}

/// Python dispatch request with strongly typed fields.
#[pyclass(name = "DispatchRequest", from_py_object)]
#[derive(Clone)]
pub struct PyDispatchRequest {
    #[pyo3(get)]
    pub target: String,
    #[pyo3(get)]
    pub signal: PySignal,
    #[pyo3(get)]
    pub priority: PyPriority,
}

/// A non-HVAC zone ID whose extraction also guards pyo3's generated
/// `Signal.NonHvacZoneInput` constructor, not just the static factory.
#[derive(Clone, Copy)]
pub struct NonHvacZoneId(u16);

impl<'a, 'py> FromPyObject<'a, 'py> for NonHvacZoneId {
    type Error = PyErr;

    fn extract(value: pyo3::Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        strict_u16(&value, "Signal.NonHvacZoneInput: zone").map(Self)
    }
}

impl<'py> IntoPyObject<'py> for NonHvacZoneId {
    type Target = PyInt;
    type Output = Bound<'py, Self::Target>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        self.0.into_pyobject(py)
    }
}

impl<'py> IntoPyObject<'py> for &NonHvacZoneId {
    type Target = PyInt;
    type Output = Bound<'py, Self::Target>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        self.0.into_pyobject(py)
    }
}

impl std::fmt::Debug for NonHvacZoneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Zone selector for a zone-scoped `Signal` variant.
#[derive(Clone, Copy)]
pub struct ZoneScopedId(u16);

impl<'a, 'py> FromPyObject<'a, 'py> for ZoneScopedId {
    type Error = PyErr;

    fn extract(value: pyo3::Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        strict_u16(&value, "Signal zone-scoped variant: zone").map(Self)
    }
}

impl<'py> IntoPyObject<'py> for ZoneScopedId {
    type Target = PyInt;
    type Output = Bound<'py, Self::Target>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        self.0.into_pyobject(py)
    }
}

impl<'py> IntoPyObject<'py> for &ZoneScopedId {
    type Target = PyInt;
    type Output = Bound<'py, Self::Target>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        self.0.into_pyobject(py)
    }
}

impl std::fmt::Debug for ZoneScopedId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Strongly typed signal variants.
#[pyclass(name = "Signal", from_py_object)]
#[derive(Clone, Debug)]
pub enum PySignal {
    ThermalSetpoint {
        heating_c: Option<f64>,
        cooling_c: Option<f64>,
        deadband_c: Option<f64>,
    },
    ThermalSetpointDelta {
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    },
    ModeOverride {
        mode: PyMode,
    },
    // pyo3 0.29 complex enums: a fieldless variant must be an empty tuple.
    ModeOverrideRelease(),
    LoadFraction {
        fraction: f64,
    },
    UsageMultiplier {
        multiplier: f64,
    },
    PowerLimit {
        max_power_w: f64,
        ramp_rate_w_per_s: Option<f64>,
    },
    PowerSetpoint {
        active_power_w: f64,
        reactive_power_var: Option<f64>,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    },
    SOCTarget {
        target_soc: f64,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    },
    DutyCycle {
        on_fraction: f64,
        period_s: Option<f64>,
        component: Option<PyDutyCycleComponent>,
    },
    DemandResponse {
        level: PyDRLevel,
        duration_s: Option<f64>,
    },
    IdealCapacity {
        capacity_w: f64,
        degraded: bool,
    },
    EvPlugIn {
        state: PyEvConnectionState,
    },
    EvDrive {
        energy_j: f64,
    },
    EvSetReadyBy {
        departure_hour: f64,
        target_soc: f64,
    },
    EvClearReadyBy(),
    EvAwayCharge {
        power_w: f64,
    },
    EventDelay {
        delay_s: f64,
    },
    HumiditySetpoint {
        target_rh: f64,
        min_rh: Option<f64>,
        max_rh: Option<f64>,
    },
    GridConnect {
        connected: bool,
    },
    SelfConsumption {
        enabled: bool,
        solar_only_charging: bool,
    },
    ProtocolNative {
        protocol_id: u16,
        payload: Vec<u8>,
    },
    CurtailmentPercent {
        percent: f64,
    },
    ReactiveSetpoint {
        var: f64,
    },
    // pyo3 0.29 complex enums: a fieldless variant must be an empty tuple.
    ReactiveModeRelease(),
    PowerFactorSetpoint {
        power_factor: f64,
    },
    InverterPriorityMode {
        priority: PyInverterPriority,
    },
    IdealCapacityModeOverride {
        mode: PyIdealCapacityMode,
    },
    MaxCapacityFraction {
        fraction: f64,
    },
    ChargePowerLimit {
        max_charge_w: Option<f64>,
    },
    NonHvacZoneInput {
        zone: NonHvacZoneId,
        watts: f64,
    },
    IdealCapacityForZone {
        zone: ZoneScopedId,
        capacity_w: f64,
        degraded: bool,
    },
    ZoneThermalSetpoint {
        zone: ZoneScopedId,
        heating_c: Option<f64>,
        cooling_c: Option<f64>,
        deadband_c: Option<f64>,
    },
    ZoneThermalSetpointDelta {
        zone: ZoneScopedId,
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    },
    ZoneModeOverride {
        zone: ZoneScopedId,
        mode: Option<PyMode>,
    },
}

/// Strongly typed DR levels.
#[pyclass(name = "DRLevel", from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyDRLevel {
    Normal,
    Moderate,
    High,
    Critical,
    GridEmergency,
}

/// Strongly typed operating modes.
#[pyclass(name = "Mode", from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PyMode {
    Off,
    Heating,
    Cooling,
    Standby,
    Defrost,
    Charging,
    Discharging,
    HeatingHP,
    HeatingER,
    HeatingHPAndER,
    HeatPumpWH,
    BackupElement,
    On,
}

/// Strongly typed priority tiers.
#[pyclass(name = "Priority", from_py_object)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PyPriority {
    Schedule,
    UserOverride,
    Grid,
    Safety,
}

impl PyDispatchRequest {
    pub fn into_dispatch_request(self) -> pyo3::PyResult<DispatchRequest> {
        Ok(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from(self.target)),
            signal: self.signal.into_control_signal()?,
            priority: self.priority.into_priority_tier(),
        })
    }
}

impl PySignal {
    pub fn into_control_signal(self) -> pyo3::PyResult<ControlSignal> {
        // A DutyCycle on_fraction is a user value: an out-of-range one is a
        // Python value error at the boundary, not a debug-only assert.
        if let PySignal::DutyCycle { on_fraction, .. } = &self
            && (!on_fraction.is_finite() || !(0.0..=1.0).contains(on_fraction))
        {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "DutyCycle on_fraction must be finite in [0.0, 1.0], got {on_fraction}"
            )));
        }
        let result = match self {
            PySignal::ThermalSetpoint {
                heating_c,
                cooling_c,
                deadband_c,
            } => ControlSignal::ThermalSetpoint {
                heating_setpoint_c: heating_c,
                cooling_setpoint_c: cooling_c,
                deadband_c,
            },
            PySignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            } => ControlSignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            },
            PySignal::ModeOverride { mode } => ControlSignal::ModeOverride {
                mode: mode.into_operating_mode(),
            },
            PySignal::ModeOverrideRelease() => ControlSignal::ModeOverrideRelease,
            PySignal::LoadFraction { fraction } => ControlSignal::LoadFraction { fraction },
            PySignal::UsageMultiplier { multiplier } => ControlSignal::UsageMultiplier {
                multiplier: hares_types::validate_usage_multiplier(multiplier)
                    .map_err(|err| PyValueError::new_err(err.to_string()))?,
            },
            PySignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            } => ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            },
            PySignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            } => ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            },
            PySignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            },
            PySignal::DutyCycle {
                on_fraction,
                period_s,
                component,
            } => ControlSignal::DutyCycle {
                on_fraction,
                period_s,
                component: component.map(DutyCycleComponent::from),
            },
            PySignal::DemandResponse { level, duration_s } => ControlSignal::DemandResponse {
                level: level.into_dr_level(),
                duration_s,
            },
            PySignal::IdealCapacity {
                capacity_w,
                degraded,
            } => ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            },
            PySignal::EvPlugIn { state } => ControlSignal::EvPlugIn {
                state: EvConnectionState::from(state),
            },
            PySignal::EvDrive { energy_j } => ControlSignal::EvDrive { energy_j },
            PySignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            },
            PySignal::EvClearReadyBy() => ControlSignal::EvClearReadyBy,
            PySignal::EvAwayCharge { power_w } => ControlSignal::EvAwayCharge { power_w },
            PySignal::EventDelay { delay_s } => ControlSignal::EventDelay { delay_s },
            PySignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            } => ControlSignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            },
            PySignal::GridConnect { connected } => ControlSignal::GridConnect { connected },
            PySignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            },
            PySignal::ProtocolNative {
                protocol_id,
                payload,
            } => ControlSignal::ProtocolNative {
                protocol: ProtocolId(protocol_id),
                payload,
            },
            PySignal::CurtailmentPercent { percent } => {
                ControlSignal::CurtailmentPercent { percent }
            }
            PySignal::ReactiveSetpoint { var } => ControlSignal::ReactiveSetpoint { var },
            PySignal::ReactiveModeRelease() => ControlSignal::ReactiveModeRelease,
            PySignal::PowerFactorSetpoint { power_factor } => {
                ControlSignal::PowerFactorSetpoint { power_factor }
            }
            PySignal::InverterPriorityMode { priority } => ControlSignal::InverterPriorityMode {
                priority: priority.into(),
            },
            PySignal::IdealCapacityModeOverride { mode } => {
                ControlSignal::IdealCapacityModeOverride { mode: mode.into() }
            }
            PySignal::MaxCapacityFraction { fraction } => {
                ControlSignal::MaxCapacityFraction { fraction }
            }
            PySignal::ChargePowerLimit { max_charge_w } => {
                ControlSignal::ChargePowerLimit { max_charge_w }
            }
            PySignal::NonHvacZoneInput { zone, watts } => ControlSignal::NonHvacZoneInput {
                zone: hares_types::ZoneId(zone.0),
                watts,
            },
            PySignal::IdealCapacityForZone {
                zone,
                capacity_w,
                degraded,
            } => ControlSignal::IdealCapacityForZone(hares_types::IdealZoneCapacity {
                zone: hares_types::ZoneId(zone.0),
                capacity_w,
                degraded,
            }),
            PySignal::ZoneThermalSetpoint {
                zone,
                heating_c,
                cooling_c,
                deadband_c,
            } => ControlSignal::ZoneThermalSetpoint {
                zone: hares_types::ZoneId(zone.0),
                heating_setpoint_c: heating_c,
                cooling_setpoint_c: cooling_c,
                deadband_c,
            },
            PySignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c,
                cooling_delta_c,
            } => ControlSignal::ZoneThermalSetpointDelta {
                zone: hares_types::ZoneId(zone.0),
                heating_delta_c,
                cooling_delta_c,
            },
            PySignal::ZoneModeOverride { zone, mode } => ControlSignal::ZoneModeOverride {
                zone: hares_types::ZoneId(zone.0),
                mode: mode.map(PyMode::into_operating_mode),
            },
        };
        Ok(result)
    }
}

/// The inspectable mirror of a dispatched [`ControlSignal`]: the engine hands
/// a custom-equipment hook the typed signal it received, as the same
/// pattern-matchable `hares.Signal` Python actors construct.
impl From<&ControlSignal> for PySignal {
    fn from(signal: &ControlSignal) -> Self {
        match signal {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => PySignal::ThermalSetpoint {
                heating_c: *heating_setpoint_c,
                cooling_c: *cooling_setpoint_c,
                deadband_c: *deadband_c,
            },
            ControlSignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            } => PySignal::HumiditySetpoint {
                target_rh: *target_rh,
                min_rh: *min_rh,
                max_rh: *max_rh,
            },
            ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            } => PySignal::PowerSetpoint {
                active_power_w: *active_power_w,
                reactive_power_var: *reactive_power_var,
                min_soc: *min_soc,
                max_soc: *max_soc,
            },
            ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            } => PySignal::PowerLimit {
                max_power_w: *max_power_w,
                ramp_rate_w_per_s: *ramp_rate_w_per_s,
            },
            ControlSignal::ChargePowerLimit { max_charge_w } => PySignal::ChargePowerLimit {
                max_charge_w: *max_charge_w,
            },
            ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => PySignal::SOCTarget {
                target_soc: *target_soc,
                min_soc: *min_soc,
                max_soc: *max_soc,
            },
            ControlSignal::ModeOverride { mode } => PySignal::ModeOverride {
                mode: PyMode::from(*mode),
            },
            ControlSignal::ModeOverrideRelease => PySignal::ModeOverrideRelease(),
            ControlSignal::DutyCycle {
                on_fraction,
                period_s,
                component,
            } => PySignal::DutyCycle {
                on_fraction: *on_fraction,
                period_s: *period_s,
                component: component.map(PyDutyCycleComponent::from),
            },
            ControlSignal::LoadFraction { fraction } => PySignal::LoadFraction {
                fraction: *fraction,
            },
            ControlSignal::UsageMultiplier { multiplier } => PySignal::UsageMultiplier {
                multiplier: *multiplier,
            },
            ControlSignal::GridConnect { connected } => PySignal::GridConnect {
                connected: *connected,
            },
            ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => PySignal::SelfConsumption {
                enabled: *enabled,
                solar_only_charging: *solar_only_charging,
            },
            ControlSignal::DemandResponse { level, duration_s } => PySignal::DemandResponse {
                level: PyDRLevel::from(*level),
                duration_s: *duration_s,
            },
            ControlSignal::ProtocolNative { protocol, payload } => PySignal::ProtocolNative {
                protocol_id: protocol.0,
                payload: payload.clone(),
            },
            ControlSignal::CurtailmentPercent { percent } => {
                PySignal::CurtailmentPercent { percent: *percent }
            }
            ControlSignal::ReactiveSetpoint { var } => PySignal::ReactiveSetpoint { var: *var },
            ControlSignal::ReactiveModeRelease => PySignal::ReactiveModeRelease(),
            ControlSignal::PowerFactorSetpoint { power_factor } => PySignal::PowerFactorSetpoint {
                power_factor: *power_factor,
            },
            ControlSignal::InverterPriorityMode { priority } => PySignal::InverterPriorityMode {
                priority: PyInverterPriority::from(*priority),
            },
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => PySignal::IdealCapacity {
                capacity_w: *capacity_w,
                degraded: *degraded,
            },
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            } => PySignal::ThermalSetpointDelta {
                heating_delta_c: *heating_delta_c,
                cooling_delta_c: *cooling_delta_c,
            },
            ControlSignal::IdealCapacityModeOverride { mode } => {
                PySignal::IdealCapacityModeOverride {
                    mode: PyIdealCapacityMode::from(*mode),
                }
            }
            ControlSignal::EvPlugIn { state } => PySignal::EvPlugIn {
                state: PyEvConnectionState::from(*state),
            },
            ControlSignal::EvDrive { energy_j } => PySignal::EvDrive {
                energy_j: *energy_j,
            },
            ControlSignal::EvAwayCharge { power_w } => PySignal::EvAwayCharge { power_w: *power_w },
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => PySignal::EvSetReadyBy {
                departure_hour: *departure_hour,
                target_soc: *target_soc,
            },
            ControlSignal::EvClearReadyBy => PySignal::EvClearReadyBy(),
            ControlSignal::EventDelay { delay_s } => PySignal::EventDelay { delay_s: *delay_s },
            ControlSignal::MaxCapacityFraction { fraction } => PySignal::MaxCapacityFraction {
                fraction: *fraction,
            },
            ControlSignal::NonHvacZoneInput { zone, watts } => PySignal::NonHvacZoneInput {
                zone: NonHvacZoneId(zone.0),
                watts: *watts,
            },
            ControlSignal::IdealCapacityForZone(ideal) => PySignal::IdealCapacityForZone {
                zone: ZoneScopedId(ideal.zone.0),
                capacity_w: ideal.capacity_w,
                degraded: ideal.degraded,
            },
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => PySignal::ZoneThermalSetpoint {
                zone: ZoneScopedId(zone.0),
                heating_c: *heating_setpoint_c,
                cooling_c: *cooling_setpoint_c,
                deadband_c: *deadband_c,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c,
                cooling_delta_c,
            } => PySignal::ZoneThermalSetpointDelta {
                zone: ZoneScopedId(zone.0),
                heating_delta_c: *heating_delta_c,
                cooling_delta_c: *cooling_delta_c,
            },
            ControlSignal::ZoneModeOverride { zone, mode } => PySignal::ZoneModeOverride {
                zone: ZoneScopedId(zone.0),
                mode: mode.map(PyMode::from),
            },
        }
    }
}

impl PyDRLevel {
    pub fn into_dr_level(self) -> hares_types::DRLevel {
        match self {
            PyDRLevel::Normal => hares_types::DRLevel::Normal,
            PyDRLevel::Moderate => hares_types::DRLevel::Moderate,
            PyDRLevel::High => hares_types::DRLevel::High,
            PyDRLevel::Critical => hares_types::DRLevel::Critical,
            PyDRLevel::GridEmergency => hares_types::DRLevel::GridEmergency,
        }
    }
}

impl From<hares_types::DRLevel> for PyDRLevel {
    fn from(level: hares_types::DRLevel) -> Self {
        match level {
            hares_types::DRLevel::Normal => PyDRLevel::Normal,
            hares_types::DRLevel::Moderate => PyDRLevel::Moderate,
            hares_types::DRLevel::High => PyDRLevel::High,
            hares_types::DRLevel::Critical => PyDRLevel::Critical,
            hares_types::DRLevel::GridEmergency => PyDRLevel::GridEmergency,
        }
    }
}

impl PyMode {
    pub fn into_operating_mode(self) -> OperatingMode {
        match self {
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
}

impl From<OperatingMode> for PyMode {
    fn from(mode: OperatingMode) -> Self {
        match mode {
            OperatingMode::Off => PyMode::Off,
            OperatingMode::Heating => PyMode::Heating,
            OperatingMode::Cooling => PyMode::Cooling,
            OperatingMode::Standby => PyMode::Standby,
            OperatingMode::Defrost => PyMode::Defrost,
            OperatingMode::Charging => PyMode::Charging,
            OperatingMode::Discharging => PyMode::Discharging,
            OperatingMode::HeatingHP => PyMode::HeatingHP,
            OperatingMode::HeatingER => PyMode::HeatingER,
            OperatingMode::HeatingHPAndER => PyMode::HeatingHPAndER,
            OperatingMode::HeatPumpWH => PyMode::HeatPumpWH,
            OperatingMode::BackupElement => PyMode::BackupElement,
            OperatingMode::On => PyMode::On,
        }
    }
}

impl PyPriority {
    pub fn into_priority_tier(self) -> PriorityTier {
        match self {
            PyPriority::Schedule => PriorityTier::Schedule,
            PyPriority::UserOverride => PriorityTier::UserOverride,
            PyPriority::Grid => PriorityTier::Grid,
            PyPriority::Safety => PriorityTier::Safety,
        }
    }
}

#[pymethods]
impl PyDispatchRequest {
    #[staticmethod]
    #[pyo3(signature = (target, heating_c=None, cooling_c=None, deadband_c=None, priority=None))]
    fn thermal_setpoint(
        target: String,
        heating_c: Option<f64>,
        cooling_c: Option<f64>,
        deadband_c: Option<f64>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        validate_thermal_setpoint_band(heating_c, cooling_c, deadband_c)?;
        Ok(Self {
            target,
            signal: PySignal::ThermalSetpoint {
                heating_c,
                cooling_c,
                deadband_c,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, heating_delta_c=None, cooling_delta_c=None, priority=None))]
    fn thermal_setpoint_delta(
        target: String,
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, mode, priority=None))]
    fn mode_override(target: String, mode: PyMode, priority: Option<PyPriority>) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::ModeOverride { mode },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, fraction, priority=None))]
    fn load_fraction(
        target: String,
        fraction: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::LoadFraction { fraction },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, multiplier, priority=None))]
    fn usage_multiplier(
        target: String,
        multiplier: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        let multiplier = hares_types::validate_usage_multiplier(multiplier)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self {
            target,
            signal: PySignal::UsageMultiplier { multiplier },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, *, max_power_w, ramp_rate_w_per_s=None, priority=None, **kwargs))]
    fn power_limit(
        target: String,
        max_power_w: f64,
        ramp_rate_w_per_s: Option<f64>,
        priority: Option<PyPriority>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("DispatchRequest.power_limit", kwargs)?;
        Ok(Self {
            target,
            signal: PySignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, *, active_power_w, reactive_power_var=None, min_soc=None, max_soc=None, priority=None, **kwargs))]
    fn power_setpoint(
        target: String,
        active_power_w: f64,
        reactive_power_var: Option<f64>,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
        priority: Option<PyPriority>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("DispatchRequest.power_setpoint", kwargs)?;
        validate_finite(active_power_w, "active_power_w")?;
        if let Some(q) = reactive_power_var {
            validate_finite(q, "reactive_power_var")?;
        }
        Ok(Self {
            target,
            signal: PySignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, target_soc, min_soc=None, max_soc=None, priority=None))]
    fn soc_target(
        target: String,
        target_soc: f64,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, on_fraction, period_s=None, component=None, priority=None))]
    fn duty_cycle(
        target: String,
        on_fraction: f64,
        period_s: Option<f64>,
        component: Option<PyDutyCycleComponent>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::DutyCycle {
                on_fraction,
                period_s,
                component,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, level, duration_s=None, priority=None))]
    fn demand_response(
        target: String,
        level: PyDRLevel,
        duration_s: Option<f64>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::DemandResponse { level, duration_s },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, capacity_w, priority=None))]
    fn ideal_capacity(
        target: String,
        capacity_w: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::IdealCapacity {
                capacity_w,
                degraded: false,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, state, priority=None))]
    fn ev_plug_in(
        target: String,
        state: PyEvConnectionState,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::EvPlugIn { state },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, *, energy_j, priority=None, **kwargs))]
    fn ev_drive(
        target: String,
        energy_j: f64,
        priority: Option<PyPriority>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("DispatchRequest.ev_drive", kwargs)?;
        Ok(Self {
            target,
            signal: PySignal::EvDrive { energy_j },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, *, power_w, priority=None, **kwargs))]
    fn ev_away_charge(
        target: String,
        power_w: f64,
        priority: Option<PyPriority>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("DispatchRequest.ev_away_charge", kwargs)?;
        Ok(Self {
            target,
            signal: PySignal::EvAwayCharge { power_w },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, departure_hour, target_soc, priority=None))]
    fn ev_set_ready_by(
        target: String,
        departure_hour: f64,
        target_soc: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, priority=None))]
    fn ev_clear_ready_by(target: String, priority: Option<PyPriority>) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::EvClearReadyBy(),
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, delay_s, priority=None))]
    fn event_delay(target: String, delay_s: f64, priority: Option<PyPriority>) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::EventDelay { delay_s },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, target_rh, min_rh=None, max_rh=None, priority=None))]
    fn humidity_setpoint(
        target: String,
        target_rh: f64,
        min_rh: Option<f64>,
        max_rh: Option<f64>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, connected, priority=None))]
    fn grid_connect(
        target: String,
        connected: bool,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::GridConnect { connected },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, enabled, solar_only_charging, priority=None))]
    fn self_consumption(
        target: String,
        enabled: bool,
        solar_only_charging: bool,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::SelfConsumption {
                enabled,
                solar_only_charging,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, protocol_id, payload, priority=None))]
    fn protocol_native(
        target: String,
        protocol_id: u16,
        payload: Vec<u8>,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::ProtocolNative {
                protocol_id,
                payload,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, percent, priority=None))]
    fn curtailment_percent(
        target: String,
        percent: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::CurtailmentPercent { percent },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, *, var, priority=None, **kwargs))]
    fn reactive_setpoint(
        target: String,
        var: f64,
        priority: Option<PyPriority>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("DispatchRequest.reactive_setpoint", kwargs)?;
        Ok(Self {
            target,
            signal: PySignal::ReactiveSetpoint { var },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    /// The release form of `reactive_setpoint`: hands the inverter's reactive
    /// output back to its own control.
    #[staticmethod]
    #[pyo3(signature = (target, priority=None))]
    fn reactive_mode_release(target: String, priority: Option<PyPriority>) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::ReactiveModeRelease(),
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, power_factor, priority=None))]
    fn power_factor_setpoint(
        target: String,
        power_factor: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::PowerFactorSetpoint { power_factor },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, priority_enum, priority=None))]
    fn inverter_priority_mode(
        target: String,
        priority_enum: PyInverterPriority,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::InverterPriorityMode {
                priority: priority_enum,
            },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, mode, priority=None))]
    fn ideal_capacity_mode_override(
        target: String,
        mode: PyIdealCapacityMode,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::IdealCapacityModeOverride { mode },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, fraction, priority=None))]
    fn max_capacity_fraction(
        target: String,
        fraction: f64,
        priority: Option<PyPriority>,
    ) -> PyResult<Self> {
        Ok(Self {
            target,
            signal: PySignal::MaxCapacityFraction { fraction },
            priority: priority.unwrap_or(PyPriority::Schedule),
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "DispatchRequest(target={:?}, signal={:?}, priority={:?})",
            self.target, self.signal, self.priority
        )
    }
}

#[pymethods]
impl PySignal {
    #[staticmethod]
    #[pyo3(signature = (heating_c=None, cooling_c=None, deadband_c=None))]
    fn thermal_setpoint(
        heating_c: Option<f64>,
        cooling_c: Option<f64>,
        deadband_c: Option<f64>,
    ) -> PyResult<Self> {
        validate_thermal_setpoint_band(heating_c, cooling_c, deadband_c)?;
        Ok(PySignal::ThermalSetpoint {
            heating_c,
            cooling_c,
            deadband_c,
        })
    }

    /// The release form of `thermal_setpoint`: hands both setpoints back to
    /// the schedule and the band back to its configured value.
    #[staticmethod]
    fn thermal_setpoint_release() -> Self {
        PySignal::ThermalSetpoint {
            heating_c: None,
            cooling_c: None,
            deadband_c: None,
        }
    }

    #[staticmethod]
    #[pyo3(signature = (heating_delta_c=None, cooling_delta_c=None))]
    fn thermal_setpoint_delta(heating_delta_c: Option<f64>, cooling_delta_c: Option<f64>) -> Self {
        PySignal::ThermalSetpointDelta {
            heating_delta_c,
            cooling_delta_c,
        }
    }

    #[staticmethod]
    fn mode_override(mode: PyMode) -> Self {
        PySignal::ModeOverride { mode }
    }

    /// The release form of `mode_override`: clears a stored mode override.
    #[staticmethod]
    fn mode_override_release() -> Self {
        PySignal::ModeOverrideRelease()
    }

    #[staticmethod]
    fn load_fraction(fraction: f64) -> Self {
        PySignal::LoadFraction { fraction }
    }

    #[staticmethod]
    fn usage_multiplier(multiplier: f64) -> PyResult<Self> {
        let multiplier = hares_types::validate_usage_multiplier(multiplier)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(PySignal::UsageMultiplier { multiplier })
    }

    #[staticmethod]
    #[pyo3(signature = (*, max_power_w, ramp_rate_w_per_s=None, **kwargs))]
    fn power_limit(
        max_power_w: f64,
        ramp_rate_w_per_s: Option<f64>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("Signal.power_limit", kwargs)?;
        Ok(PySignal::PowerLimit {
            max_power_w,
            ramp_rate_w_per_s,
        })
    }

    #[staticmethod]
    #[pyo3(signature = (*, active_power_w, reactive_power_var=None, min_soc=None, max_soc=None, **kwargs))]
    fn power_setpoint(
        active_power_w: f64,
        reactive_power_var: Option<f64>,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("Signal.power_setpoint", kwargs)?;
        validate_finite(active_power_w, "active_power_w")?;
        if let Some(q) = reactive_power_var {
            validate_finite(q, "reactive_power_var")?;
        }
        Ok(PySignal::PowerSetpoint {
            active_power_w,
            reactive_power_var,
            min_soc,
            max_soc,
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target_soc, min_soc=None, max_soc=None))]
    fn soc_target(target_soc: f64, min_soc: Option<f64>, max_soc: Option<f64>) -> Self {
        PySignal::SOCTarget {
            target_soc,
            min_soc,
            max_soc,
        }
    }

    #[staticmethod]
    #[pyo3(signature = (on_fraction, period_s=None, component=None))]
    fn duty_cycle(
        on_fraction: f64,
        period_s: Option<f64>,
        component: Option<PyDutyCycleComponent>,
    ) -> Self {
        PySignal::DutyCycle {
            on_fraction,
            period_s,
            component,
        }
    }

    #[staticmethod]
    #[pyo3(signature = (level, duration_s=None))]
    fn demand_response(level: PyDRLevel, duration_s: Option<f64>) -> Self {
        PySignal::DemandResponse { level, duration_s }
    }

    #[staticmethod]
    fn ideal_capacity(capacity_w: f64) -> Self {
        PySignal::IdealCapacity {
            capacity_w,
            degraded: false,
        }
    }

    #[staticmethod]
    #[pyo3(signature = (zone, capacity_w, degraded=false))]
    fn ideal_capacity_for_zone(
        zone: &Bound<'_, PyAny>,
        capacity_w: f64,
        degraded: bool,
    ) -> PyResult<Self> {
        let signal = crate::py_control::PyControlSignal::ideal_capacity_for_zone(
            zone, capacity_w, degraded,
        )?;
        Ok(PySignal::from(&signal.signal))
    }

    #[staticmethod]
    #[pyo3(signature = (zone, heating_c=None, cooling_c=None, deadband_c=None))]
    fn zone_thermal_setpoint(
        zone: &Bound<'_, PyAny>,
        heating_c: Option<f64>,
        cooling_c: Option<f64>,
        deadband_c: Option<f64>,
    ) -> PyResult<Self> {
        let signal = crate::py_control::PyControlSignal::zone_thermal_setpoint(
            zone, heating_c, cooling_c, deadband_c,
        )?;
        Ok(PySignal::from(&signal.signal))
    }

    #[staticmethod]
    #[pyo3(signature = (zone, heating_delta_c=None, cooling_delta_c=None))]
    fn zone_thermal_setpoint_delta(
        zone: &Bound<'_, PyAny>,
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    ) -> PyResult<Self> {
        let signal = crate::py_control::PyControlSignal::zone_thermal_setpoint_delta(
            zone,
            heating_delta_c,
            cooling_delta_c,
        )?;
        Ok(PySignal::from(&signal.signal))
    }

    #[staticmethod]
    #[pyo3(signature = (zone, mode))]
    fn zone_mode_override(zone: &Bound<'_, PyAny>, mode: Option<PyMode>) -> PyResult<Self> {
        let signal = crate::py_control::PyControlSignal::zone_mode_override(zone, mode)?;
        Ok(PySignal::from(&signal.signal))
    }

    #[staticmethod]
    fn ev_plug_in(state: PyEvConnectionState) -> Self {
        PySignal::EvPlugIn { state }
    }

    #[staticmethod]
    #[pyo3(signature = (*, energy_j, **kwargs))]
    fn ev_drive(energy_j: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("Signal.ev_drive", kwargs)?;
        Ok(PySignal::EvDrive { energy_j })
    }

    #[staticmethod]
    fn ev_set_ready_by(departure_hour: f64, target_soc: f64) -> Self {
        PySignal::EvSetReadyBy {
            departure_hour,
            target_soc,
        }
    }

    #[staticmethod]
    fn ev_clear_ready_by() -> Self {
        PySignal::EvClearReadyBy()
    }

    #[staticmethod]
    #[pyo3(signature = (*, power_w, **kwargs))]
    fn ev_away_charge(power_w: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("Signal.ev_away_charge", kwargs)?;
        Ok(PySignal::EvAwayCharge { power_w })
    }

    #[staticmethod]
    fn event_delay(delay_s: f64) -> Self {
        PySignal::EventDelay { delay_s }
    }

    #[staticmethod]
    #[pyo3(signature = (target_rh, min_rh=None, max_rh=None))]
    fn humidity_setpoint(target_rh: f64, min_rh: Option<f64>, max_rh: Option<f64>) -> Self {
        PySignal::HumiditySetpoint {
            target_rh,
            min_rh,
            max_rh,
        }
    }

    #[staticmethod]
    fn grid_connect(connected: bool) -> Self {
        PySignal::GridConnect { connected }
    }

    #[staticmethod]
    fn self_consumption(enabled: bool, solar_only_charging: bool) -> Self {
        PySignal::SelfConsumption {
            enabled,
            solar_only_charging,
        }
    }

    #[staticmethod]
    fn protocol_native(protocol_id: u16, payload: Vec<u8>) -> Self {
        PySignal::ProtocolNative {
            protocol_id,
            payload,
        }
    }

    #[staticmethod]
    fn curtailment_percent(percent: f64) -> Self {
        PySignal::CurtailmentPercent { percent }
    }

    #[staticmethod]
    #[pyo3(signature = (*, var, **kwargs))]
    fn reactive_setpoint(var: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        crate::py_control::check_signal_kwargs("Signal.reactive_setpoint", kwargs)?;
        Ok(PySignal::ReactiveSetpoint { var })
    }

    /// The release form of `reactive_setpoint`: hands the inverter's reactive
    /// output back to its own control.
    #[staticmethod]
    fn reactive_mode_release() -> Self {
        PySignal::ReactiveModeRelease()
    }

    #[staticmethod]
    fn power_factor_setpoint(power_factor: f64) -> Self {
        PySignal::PowerFactorSetpoint { power_factor }
    }

    #[staticmethod]
    fn inverter_priority_mode(priority: PyInverterPriority) -> Self {
        PySignal::InverterPriorityMode { priority }
    }

    #[staticmethod]
    fn ideal_capacity_mode_override(mode: PyIdealCapacityMode) -> PyResult<Self> {
        Ok(PySignal::IdealCapacityModeOverride { mode })
    }

    #[staticmethod]
    fn max_capacity_fraction(fraction: f64) -> Self {
        PySignal::MaxCapacityFraction { fraction }
    }

    #[staticmethod]
    #[pyo3(signature = (max_charge_w=None))]
    fn charge_power_limit(max_charge_w: Option<f64>) -> PyResult<Self> {
        ControlSignal::ChargePowerLimit { max_charge_w }
            .validate_numeric_bounds()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(PySignal::ChargePowerLimit { max_charge_w })
    }

    #[staticmethod]
    fn non_hvac_zone_input(zone: &Bound<'_, PyAny>, watts: f64) -> PyResult<Self> {
        let zone = strict_u16(zone, "Signal.non_hvac_zone_input: zone")?;
        validate_finite(watts, "watts")?;
        Ok(PySignal::NonHvacZoneInput {
            zone: NonHvacZoneId(zone),
            watts,
        })
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self)
    }
}

#[pymethods]
impl PyMode {
    #[staticmethod]
    fn off() -> Self {
        PyMode::Off
    }

    #[staticmethod]
    fn heating() -> Self {
        PyMode::Heating
    }

    #[staticmethod]
    fn cooling() -> Self {
        PyMode::Cooling
    }

    #[staticmethod]
    fn standby() -> Self {
        PyMode::Standby
    }

    #[staticmethod]
    fn defrost() -> Self {
        PyMode::Defrost
    }

    #[staticmethod]
    fn charging() -> Self {
        PyMode::Charging
    }

    #[staticmethod]
    fn discharging() -> Self {
        PyMode::Discharging
    }

    #[staticmethod]
    fn heating_hp() -> Self {
        PyMode::HeatingHP
    }

    #[staticmethod]
    fn heating_er() -> Self {
        PyMode::HeatingER
    }

    #[staticmethod]
    fn heating_hp_and_er() -> Self {
        PyMode::HeatingHPAndER
    }

    #[staticmethod]
    fn heat_pump_wh() -> Self {
        PyMode::HeatPumpWH
    }

    #[staticmethod]
    fn backup_element() -> Self {
        PyMode::BackupElement
    }

    #[staticmethod]
    fn on() -> Self {
        PyMode::On
    }

    #[staticmethod]
    fn from_str(name: &str) -> PyResult<Self> {
        match name.to_lowercase().as_str() {
            "off" => Ok(PyMode::Off),
            "heating" => Ok(PyMode::Heating),
            "cooling" => Ok(PyMode::Cooling),
            "standby" => Ok(PyMode::Standby),
            "defrost" => Ok(PyMode::Defrost),
            "charging" => Ok(PyMode::Charging),
            "discharging" => Ok(PyMode::Discharging),
            "heating_hp" => Ok(PyMode::HeatingHP),
            "heating_er" => Ok(PyMode::HeatingER),
            "heating_hp_and_er" => Ok(PyMode::HeatingHPAndER),
            "heat_pump_wh" => Ok(PyMode::HeatPumpWH),
            "backup_element" => Ok(PyMode::BackupElement),
            "on" => Ok(PyMode::On),
            _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                "invalid OperatingMode variant: {}",
                name
            ))),
        }
    }

    /// The canonical `OperatingMode` integer code: `Defrost == 3`,
    /// `Standby == 4`, matching `int(mode)`.
    #[getter]
    fn code(&self) -> u8 {
        self.into_operating_mode() as u8
    }

    /// The mode for a canonical `OperatingMode` integer code (`0..=12`),
    /// raising `ValueError` outside the vocabulary.
    #[staticmethod]
    fn from_code(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let raw = code
            .extract::<u8>()
            .map_err(|_| PyValueError::new_err(format!("invalid Mode code: {code}")))?;
        OperatingMode::try_from(raw)
            .map(Self::from)
            .map_err(|_| PyValueError::new_err(format!("invalid Mode code: {code}")))
    }

    fn __int__(&self) -> u8 {
        self.into_operating_mode() as u8
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self)
    }

    fn __str__(&self) -> String {
        match self {
            PyMode::Off => "off".to_string(),
            PyMode::Heating => "heating".to_string(),
            PyMode::Cooling => "cooling".to_string(),
            PyMode::Standby => "standby".to_string(),
            PyMode::Defrost => "defrost".to_string(),
            PyMode::Charging => "charging".to_string(),
            PyMode::Discharging => "discharging".to_string(),
            PyMode::HeatingHP => "heating_hp".to_string(),
            PyMode::HeatingER => "heating_er".to_string(),
            PyMode::HeatingHPAndER => "heating_hp_and_er".to_string(),
            PyMode::HeatPumpWH => "heat_pump_wh".to_string(),
            PyMode::BackupElement => "backup_element".to_string(),
            PyMode::On => "on".to_string(),
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> PyResult<bool> {
        if let Ok(other_mode) = other.extract::<PyMode>() {
            Ok(*self == other_mode)
        } else {
            Ok(false)
        }
    }

    /// The hash is the canonical code, so equal modes hash equal and the
    /// hash agrees with `int(mode)`.
    fn __hash__(&self) -> u64 {
        u64::from(self.into_operating_mode() as u8)
    }
}

#[pymethods]
impl PyPriority {
    #[staticmethod]
    fn schedule() -> Self {
        PyPriority::Schedule
    }

    #[staticmethod]
    fn user_override() -> Self {
        PyPriority::UserOverride
    }

    #[staticmethod]
    fn grid() -> Self {
        PyPriority::Grid
    }

    #[staticmethod]
    fn safety() -> Self {
        PyPriority::Safety
    }

    #[staticmethod]
    fn from_str(name: &str) -> PyResult<Self> {
        match name.to_lowercase().as_str() {
            "schedule" => Ok(PyPriority::Schedule),
            "user_override" | "useroverride" => Ok(PyPriority::UserOverride),
            "grid" => Ok(PyPriority::Grid),
            "safety" => Ok(PyPriority::Safety),
            _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                "invalid Priority variant: {}",
                name
            ))),
        }
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self)
    }

    fn __str__(&self) -> String {
        match self {
            PyPriority::Schedule => "Schedule".to_string(),
            PyPriority::UserOverride => "UserOverride".to_string(),
            PyPriority::Grid => "Grid".to_string(),
            PyPriority::Safety => "Safety".to_string(),
        }
    }
}

#[pymethods]
impl PyDRLevel {
    #[staticmethod]
    fn normal() -> Self {
        PyDRLevel::Normal
    }

    #[staticmethod]
    fn moderate() -> Self {
        PyDRLevel::Moderate
    }

    #[staticmethod]
    fn high() -> Self {
        PyDRLevel::High
    }

    #[staticmethod]
    fn critical() -> Self {
        PyDRLevel::Critical
    }

    #[staticmethod]
    fn grid_emergency() -> Self {
        PyDRLevel::GridEmergency
    }

    #[staticmethod]
    fn from_str(name: &str) -> PyResult<Self> {
        match name.to_lowercase().as_str() {
            "normal" => Ok(PyDRLevel::Normal),
            "moderate" => Ok(PyDRLevel::Moderate),
            "high" => Ok(PyDRLevel::High),
            "critical" => Ok(PyDRLevel::Critical),
            "grid_emergency" | "gridemergency" => Ok(PyDRLevel::GridEmergency),
            _ => Err(PyErr::new::<pyo3::exceptions::PyValueError, _>(format!(
                "invalid DRLevel variant: {}",
                name
            ))),
        }
    }

    /// The canonical `DRLevel` integer code (`0..=4`), matching
    /// `int(level)`.
    #[getter]
    fn code(&self) -> u8 {
        self.into_dr_level().as_code()
    }

    /// The level for a canonical `DRLevel` integer code (`0..=4`), raising
    /// `ValueError` outside the vocabulary.
    #[staticmethod]
    fn from_code(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let raw = code
            .extract::<u8>()
            .map_err(|_| PyValueError::new_err(format!("invalid DRLevel code: {code}")))?;
        hares_types::DRLevel::try_from(raw)
            .map(Self::from)
            .map_err(|_| PyValueError::new_err(format!("invalid DRLevel code: {code}")))
    }

    fn __int__(&self) -> u8 {
        self.into_dr_level().as_code()
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self)
    }

    fn __str__(&self) -> String {
        match self {
            PyDRLevel::Normal => "Normal".to_string(),
            PyDRLevel::Moderate => "Moderate".to_string(),
            PyDRLevel::High => "High".to_string(),
            PyDRLevel::Critical => "Critical".to_string(),
            PyDRLevel::GridEmergency => "GridEmergency".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::*;
    use hares_core::Actor;
    use hares_output::{CatalogueActor, CatalogueInput, build_catalogue};
    use hares_types::{AcrossHomes, Aggregation, Sampling, Unit, VariableKind};
    use pyo3::types::PyModule;

    /// Every `PySignal` variant maps to a `ControlSignal` with a non-zero
    /// required capability: a variant mapping to zero would be silently
    /// undeliverable. Replaced the gated dispatch-time assert: the variant
    /// set is static, so the property is a unit test.
    #[test]
    fn every_py_signal_variant_maps_to_a_nonzero_capability() {
        let signals: Vec<PySignal> = vec![
            PySignal::ThermalSetpoint {
                heating_c: Some(20.0),
                cooling_c: Some(25.0),
                deadband_c: None,
            },
            PySignal::ThermalSetpointDelta {
                heating_delta_c: None,
                cooling_delta_c: Some(1.0),
            },
            PySignal::DutyCycle {
                on_fraction: 0.5,
                period_s: None,
                component: None,
            },
            PySignal::LoadFraction { fraction: 0.7 },
            PySignal::UsageMultiplier { multiplier: 2.0 },
            PySignal::PowerSetpoint {
                active_power_w: 2.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            PySignal::PowerLimit {
                max_power_w: 3000.0,
                ramp_rate_w_per_s: None,
            },
            PySignal::ModeOverride {
                mode: PyMode::Cooling,
            },
            PySignal::MaxCapacityFraction { fraction: 0.9 },
        ];
        for signal in signals {
            let cs = signal
                .into_control_signal()
                .expect("signal converts to a control signal");
            assert_ne!(
                cs.required_capability().bits(),
                0,
                "PySignal variant mapped to zero-capability ControlSignal: {cs:?}"
            );
        }
    }

    #[test]
    fn max_capacity_fraction_signal_converts_to_control_signal() {
        let signal = PySignal::MaxCapacityFraction { fraction: 0.8 };
        let cs = signal.into_control_signal().unwrap();
        assert!(matches!(
            cs,
            ControlSignal::MaxCapacityFraction { fraction: f } if f == 0.8
        ));
    }

    #[test]
    fn max_capacity_fraction_dispatch_request_constructs() {
        let req = PyDispatchRequest {
            target: "test_equip".to_string(),
            signal: PySignal::MaxCapacityFraction { fraction: 0.6 },
            priority: PyPriority::UserOverride,
        };
        let dr = req.into_dispatch_request().unwrap();
        assert!(matches!(
            dr.target,
            DispatchTarget::ByName(ref name) if name.as_ref() == "test_equip"
        ));
        assert!(matches!(
            dr.signal,
            ControlSignal::MaxCapacityFraction { fraction: f } if f == 0.6
        ));
    }

    #[test]
    fn duty_cycle_with_component_round_trips_through_into_control_signal() {
        let signal = PySignal::DutyCycle {
            on_fraction: 0.5,
            period_s: None,
            component: Some(PyDutyCycleComponent::Compressor),
        };
        let cs = signal.into_control_signal().unwrap();
        assert!(matches!(
            cs,
            ControlSignal::DutyCycle {
                on_fraction,
                component: Some(DutyCycleComponent::Compressor),
                ..
            } if (on_fraction - 0.5).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn duty_cycle_with_backup_element_round_trips() {
        let signal = PySignal::DutyCycle {
            on_fraction: 0.3,
            period_s: None,
            component: Some(PyDutyCycleComponent::BackupElement),
        };
        let cs = signal.into_control_signal().unwrap();
        assert!(matches!(
            cs,
            ControlSignal::DutyCycle {
                on_fraction,
                component: Some(DutyCycleComponent::BackupElement),
                ..
            } if (on_fraction - 0.3).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn duty_cycle_without_component_round_trips() {
        let signal = PySignal::DutyCycle {
            on_fraction: 0.7,
            period_s: Some(300.0),
            component: None,
        };
        let cs = signal.into_control_signal().unwrap();
        assert!(matches!(
            cs,
            ControlSignal::DutyCycle {
                on_fraction,
                period_s: Some(300.0),
                component: None,
            } if (on_fraction - 0.7).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn duty_cycle_with_component_round_trips_through_dispatch_request() {
        let req = PyDispatchRequest {
            target: "hpwh".to_string(),
            signal: PySignal::DutyCycle {
                on_fraction: 0.3,
                period_s: None,
                component: Some(PyDutyCycleComponent::BackupElement),
            },
            priority: PyPriority::Schedule,
        };
        let dr = req.into_dispatch_request().unwrap();
        assert!(matches!(
            dr.target,
            DispatchTarget::ByName(ref name) if name.as_ref() == "hpwh"
        ));
        assert!(matches!(
            dr.signal,
            ControlSignal::DutyCycle {
                on_fraction,
                component: Some(DutyCycleComponent::BackupElement),
                ..
            } if (on_fraction - 0.3).abs() < f64::EPSILON
        ));
    }

    fn ensure_python<F>(f: F)
    where
        F: for<'py> FnOnce(Python<'py>),
    {
        // Python::attach initialises the interpreter exactly once and
        // thread-safely through the dev-only auto-initialize feature.
        // Raw Py_Initialize() is fatal when two parallel test
        // threads initialise concurrently (CPython 3.13: "_PyImport_Init:
        // global import state already initialized").
        Python::attach(f);
    }

    #[test]
    fn py_actor_wrapper_healthy_returns_true_when_no_error() {
        ensure_python(|py| {
            let actor_obj = Py::new(py, PyActor::new()).expect("could not create PyActor");
            let wrapper =
                PyActorWrapper::new(py, actor_obj).expect("the base actor declares nothing");
            assert!(wrapper.healthy(), "fresh PyActorWrapper should be healthy");
            assert!(
                wrapper.last_error.is_none(),
                "fresh PyActorWrapper should have no error"
            );
        });
    }

    #[test]
    fn py_actor_wrapper_healthy_returns_false_after_decide_raises() {
        ensure_python(|py| {
            let actor_obj = Py::new(py, PyActor::new()).expect("could not create PyActor");
            let mut wrapper =
                PyActorWrapper::new(py, actor_obj).expect("the base actor declares nothing");

            let env = hares_core::actor::testing::test_env().build();
            let mut out = Vec::new();
            // PyActor base class has no decide() method — calling it will
            // raise an AttributeError which triggers the error path.
            wrapper.decide(&env, &mut out);

            assert!(
                !wrapper.healthy(),
                "PyActorWrapper should be unhealthy after decide() raises"
            );
            assert!(
                wrapper.last_error.is_some(),
                "PyActorWrapper should have last_error set after decide() raises"
            );
            let err_msg = wrapper.last_error.as_ref().unwrap();
            assert_eq!(
                wrapper.health_detail(),
                Some(err_msg.as_str()),
                "the step error carries the Python exception"
            );
            assert!(
                err_msg.contains("AttributeError"),
                "last_error should contain AttributeError, got: {err_msg}"
            );
            assert!(
                out.is_empty(),
                "dispatch buffer should be empty after decide() raises"
            );
        });
    }

    #[test]
    fn py_actor_decide_executes_from_rust_driven_thread_without_pre_held_gil() {
        // Create the wrapper on the main thread while holding the GIL.
        // After Python::attach returns the GIL is released, so the
        // spawned thread starts without the GIL held. The decide() call
        // uses Python::attach internally and must acquire it cleanly.
        let wrapper = Python::attach(|py| {
            let actor_obj = Py::new(py, PyActor::new()).expect("could not create PyActor");
            PyActorWrapper::new(py, actor_obj).expect("the base actor declares nothing")
        });

        let handle = std::thread::spawn(move || {
            let mut wrapper = wrapper;
            let env = hares_core::actor::testing::test_env().build();
            let mut out = Vec::new();

            // This is the key assertion: decide() must succeed even though
            // this thread started without the GIL. Python::attach in
            // decide() acquires the GIL, runs the Python method, and
            // releases it — all transparently.
            wrapper.decide(&env, &mut out);

            // PyActor base class has no decide() method; calling it raises
            // AttributeError which the wrapper converts to last_error.
            assert!(
                !wrapper.healthy(),
                "PyActorWrapper should be unhealthy after decide() raises"
            );
            assert!(
                wrapper.last_error.is_some(),
                "PyActorWrapper should have last_error set after decide() raises"
            );
            let err_msg = wrapper.last_error.as_ref().unwrap();
            assert_eq!(
                wrapper.health_detail(),
                Some(err_msg.as_str()),
                "the step error carries the Python exception"
            );
            assert!(
                err_msg.contains("AttributeError"),
                "last_error should contain AttributeError, got: {err_msg}"
            );
            assert!(
                out.is_empty(),
                "dispatch buffer should be empty after decide() raises"
            );
        });

        handle.join().expect("spawned thread panicked");
    }

    /// Defines a Python `Probe(Actor)` subclass in a module that carries
    /// this test binary's registered classes, so the wrapper's extraction
    /// sees its own `OutputVariable` type. `body` is Python source spliced
    /// into the class body.
    fn probe_actor(py: Python<'_>, body: &str) -> Py<PyActor> {
        let module = PyModule::new(py, "probe_actor_module").expect("create the test's module");
        crate::_hares(&module).expect("register the classes");
        let globals = PyDict::new(py);
        globals
            .set_item("Actor", module.getattr("Actor").expect("the Actor class"))
            .expect("globals");
        globals
            .set_item(
                "OutputVariable",
                module
                    .getattr("OutputVariable")
                    .expect("the OutputVariable class"),
            )
            .expect("globals");
        let source = format!("class Probe(Actor):\n{body}\n\nprobe = Probe()\n");
        let code = CString::new(source).expect("source has no interior NUL");
        py.run(code.as_c_str(), Some(&globals), None)
            .expect("define the Probe subclass");
        globals
            .get_item("probe")
            .expect("the globals hold probe")
            .expect("probe is set")
            .extract::<Py<PyActor>>()
            .expect("a Probe instance is an Actor")
    }

    /// The class body of the declaration-and-publish probe: three declared
    /// variables (a power, an enum with labels, a quantity with its
    /// across-homes rule) and a `decide` that publishes all three.
    const DECLARING_BODY: &str = "
    def __init__(self):
        super().__init__()
        self.name = \"probe\"

    def output_variables(self):
        return [
            OutputVariable(\"probe_kw\", \"kW\", \"power\", description=\"the probe's power\"),
            OutputVariable(\"probe_mode\", \"code\", \"enum\", labels=[\"off\", \"low\", \"high\"]),
            OutputVariable(
                \"probe_level\", \"count\", \"quantity\", aggregation=\"last\", across_homes=\"mean\"
            ),
        ]

    def decide(self, env):
        self.set_output(\"probe_kw\", 7.5)
        self.set_output(\"probe_mode\", 1.0)
        self.set_output(\"probe_level\", 3.0)
        return []
    ";

    #[test]
    fn python_actor_declarations_build_the_wrappers_sealed_telemetry() {
        ensure_python(|py| {
            let obj = probe_actor(py, DECLARING_BODY);
            let wrapper = PyActorWrapper::new(py, obj).expect("the wrapper builds");
            let fields = wrapper.output_variables();
            assert_eq!(fields.len(), 3, "the declared list passes through");
            assert_eq!(fields[0].name.as_ref(), "probe_kw");
            assert_eq!(fields[0].unit, Unit::Kilowatt);
            assert!(matches!(fields[0].kind, VariableKind::Power));
            assert_eq!(fields[0].description.as_ref(), "the probe's power");
            match &fields[1].kind {
                VariableKind::Enum { labels } => {
                    assert_eq!(labels.get(0), Some("off"));
                    assert_eq!(labels.get(2), Some("high"));
                }
                other => panic!("the enum declaration carries its labels: {other:?}"),
            }
            assert_eq!(fields[1].aggregation, Aggregation::Mode);
            match &fields[2].kind {
                VariableKind::Quantity { across_homes } => {
                    assert_eq!(*across_homes, AcrossHomes::Mean);
                }
                other => panic!("the quantity declaration carries across_homes: {other:?}"),
            }
            assert_eq!(fields[2].aggregation, Aggregation::Last);
            let telemetry = wrapper
                .telemetry()
                .expect("the wrapper exposes the telemetry built from the declarations");
            assert!(telemetry.is_sealed(), "the telemetry is sealed");
            assert_eq!(telemetry.len(), 3);
        });
    }

    #[test]
    fn python_actor_sealed_telemetry_latches_an_undeclared_set() {
        ensure_python(|py| {
            let obj = probe_actor(py, DECLARING_BODY);
            let mut wrapper = PyActorWrapper::new(py, obj).expect("the wrapper builds");
            // The same-module field access the Actor trait's shared &Telemetry
            // read cannot do: the point is the seal's behavior on this map.
            wrapper.telemetry.set("sneaky", 1.0);
            assert_eq!(
                wrapper.telemetry().expect("telemetry").unknown_key_latch(),
                Some("sneaky"),
                "the seal covers a Python actor's map: an undeclared set latches"
            );
        });
    }

    #[test]
    fn python_actor_decide_publications_land_in_the_sealed_map() {
        ensure_python(|py| {
            let obj = probe_actor(py, DECLARING_BODY);
            let mut wrapper = PyActorWrapper::new(py, obj).expect("the wrapper builds");
            let env = hares_core::actor::testing::test_env().build();
            let mut out = Vec::new();
            wrapper.decide(&env, &mut out);
            assert!(
                wrapper.healthy(),
                "a clean publication keeps the actor healthy"
            );
            let telemetry = wrapper.telemetry().expect("telemetry");
            assert_eq!(telemetry.get("probe_kw"), Some(7.5));
            assert_eq!(telemetry.get("probe_mode"), Some(1.0));
            assert_eq!(telemetry.get("probe_level"), Some(3.0));
        });
    }

    #[test]
    fn python_actor_undeclared_publication_latches_and_fails_the_decide() {
        ensure_python(|py| {
            let body = "
    def __init__(self):
        super().__init__()
        self.name = \"probe\"

    def output_variables(self):
        return [OutputVariable(\"probe_kw\", \"kW\", \"power\")]

    def decide(self, env):
        self.set_output(\"sneaky\", 1.0)
        return []
    ";
            let obj = probe_actor(py, body);
            let mut wrapper = PyActorWrapper::new(py, obj).expect("the wrapper builds");
            let env = hares_core::actor::testing::test_env().build();
            let mut out = Vec::new();
            wrapper.decide(&env, &mut out);
            assert!(
                !wrapper.healthy(),
                "the KeyError out of set_output fails the decide"
            );
            let detail = wrapper.health_detail().expect("the cause");
            assert!(
                detail.contains("sneaky"),
                "the cause names the key: {detail}"
            );
            assert_eq!(
                wrapper.telemetry().expect("telemetry").unknown_key_latch(),
                Some("sneaky"),
                "the attempted publication latched the undeclared key"
            );
        });
    }

    #[test]
    fn catalogue_from_python_actor_declarations_carries_the_declared_surface() {
        ensure_python(|py| {
            let obj = probe_actor(py, DECLARING_BODY);
            let wrapper = PyActorWrapper::new(py, obj).expect("the wrapper builds");
            let input = CatalogueInput {
                equipment: Vec::new(),
                zones: Vec::new(),
                zone_metrics: Vec::new(),
                actors: vec![CatalogueActor {
                    name: Arc::from("probe"),
                    output_variables: wrapper.output_variables().to_vec(),
                }],
                buses: Vec::new(),
                island_components: Vec::new(),
                has_immediate_transfer: false,
                multi_zone: false,
                doorways: Vec::new(),
            };
            let catalogue =
                build_catalogue(&input).expect("the catalogue builds from the declarations");
            let power = catalogue
                .resolve("actor:probe:probe_kw")
                .expect("the power variable is in the catalogue");
            assert_eq!(power.unit, Unit::Kilowatt);
            let mode = catalogue
                .resolve("actor:probe:probe_mode")
                .expect("the enum variable is in the catalogue");
            match &mode.kind {
                VariableKind::Enum { labels } => {
                    assert_eq!(
                        labels.get(1),
                        Some("low"),
                        "the catalogue's labels decode the codes"
                    );
                }
                other => panic!("enum labels in the catalogue: {other:?}"),
            }
            let level = catalogue
                .resolve("actor:probe:probe_level")
                .expect("the quantity variable is in the catalogue");
            match &level.kind {
                VariableKind::Quantity { across_homes } => {
                    assert_eq!(*across_homes, AcrossHomes::Mean);
                }
                other => panic!("quantity across homes in the catalogue: {other:?}"),
            }
            assert_eq!(level.aggregation, Aggregation::Last);
        });
    }

    /// The `interval_total` sampling spelling parses to
    /// `Sampling::IntervalTotal`, and an unknown spelling's error lists it.
    #[test]
    fn interval_total_sampling_round_trips_through_the_declaration() {
        let variable = PyOutputVariable::new(
            "step_energy_j".to_string(),
            "J".to_string(),
            "energy".to_string(),
            None,
            None,
            Some("interval_total".to_string()),
            false,
            None,
            None,
        )
        .expect("interval_total is a known sampling");
        assert_eq!(variable.to_field().sampling, Sampling::IntervalTotal);

        let err = match PyOutputVariable::new(
            "bad".to_string(),
            "J".to_string(),
            "energy".to_string(),
            None,
            None,
            Some("interval_totl".to_string()),
            false,
            None,
            None,
        ) {
            Ok(_) => panic!("an unknown sampling is rejected"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("'interval_total'"),
            "the error lists the accepted spellings: {err}"
        );
    }

    /// Every `ControlSignal` variant converts to the inspectable `PySignal`
    /// and back unchanged. The `From<&ControlSignal>` match is exhaustive,
    /// so a new variant fails to compile until it is handled; this test pins
    /// that each handled variant is faithful, the property custom-equipment
    /// control dispatch relies on.
    #[test]
    fn every_control_signal_round_trips_through_py_signal() {
        use hares_types::{
            DRLevel, DutyCycleComponent as RustDutyCycleComponent, EvConnectionState,
            IdealCapacityMode, IdealZoneCapacity, InverterPriority, ZoneId,
        };

        let signals = vec![
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(1.0),
            },
            ControlSignal::HumiditySetpoint {
                target_rh: 0.5,
                min_rh: Some(0.3),
                max_rh: Some(0.7),
            },
            ControlSignal::PowerSetpoint {
                active_power_w: 1500.0,
                reactive_power_var: Some(100.0),
                min_soc: Some(0.1),
                max_soc: Some(0.9),
            },
            ControlSignal::PowerLimit {
                max_power_w: 3000.0,
                ramp_rate_w_per_s: Some(10.0),
            },
            ControlSignal::ChargePowerLimit {
                max_charge_w: Some(2500.0),
            },
            ControlSignal::ChargePowerLimit { max_charge_w: None },
            ControlSignal::SOCTarget {
                target_soc: 0.8,
                min_soc: None,
                max_soc: Some(1.0),
            },
            ControlSignal::ModeOverride {
                mode: OperatingMode::Cooling,
            },
            ControlSignal::ModeOverrideRelease,
            ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: Some(900.0),
                component: Some(RustDutyCycleComponent::Compressor),
            },
            ControlSignal::LoadFraction { fraction: 0.7 },
            ControlSignal::UsageMultiplier { multiplier: 2.0 },
            ControlSignal::GridConnect { connected: true },
            ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: false,
            },
            ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(3600.0),
            },
            ControlSignal::ProtocolNative {
                protocol: ProtocolId(7),
                payload: vec![1, 2, 3],
            },
            ControlSignal::CurtailmentPercent { percent: 50.0 },
            ControlSignal::ReactiveSetpoint { var: 250.0 },
            ControlSignal::ReactiveModeRelease,
            ControlSignal::PowerFactorSetpoint { power_factor: 0.95 },
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Watt,
            },
            ControlSignal::IdealCapacity {
                capacity_w: 5000.0,
                degraded: true,
            },
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c: Some(1.5),
                cooling_delta_c: None,
            },
            ControlSignal::IdealCapacityModeOverride {
                mode: IdealCapacityMode::On,
            },
            ControlSignal::EvPlugIn {
                state: EvConnectionState::HomePluggedIn,
            },
            ControlSignal::EvDrive { energy_j: 1000.0 },
            ControlSignal::EvAwayCharge { power_w: 7000.0 },
            ControlSignal::EvSetReadyBy {
                departure_hour: 7.5,
                target_soc: 0.9,
            },
            ControlSignal::EvClearReadyBy,
            ControlSignal::EventDelay { delay_s: 60.0 },
            ControlSignal::MaxCapacityFraction { fraction: 0.6 },
            ControlSignal::NonHvacZoneInput {
                zone: ZoneId(3),
                watts: 250.0,
            },
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(4),
                capacity_w: 3200.0,
                degraded: true,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(4),
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(1.0),
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(5),
                heating_delta_c: Some(1.5),
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(5),
                mode: Some(OperatingMode::Cooling),
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(5),
                mode: None,
            },
        ];

        for signal in signals {
            let round_tripped = PySignal::from(&signal)
                .into_control_signal()
                .expect("the mirrored signal converts back");
            assert_eq!(
                round_tripped, signal,
                "a ControlSignal must survive the PySignal mirror unchanged"
            );
        }
    }

    #[test]
    fn usage_multiplier_builders_validate_and_mirror_their_payloads() {
        let signal = PySignal::usage_multiplier(2.5).expect("valid multiplier");
        assert!(matches!(
            signal,
            PySignal::UsageMultiplier { multiplier } if multiplier == 2.5
        ));
        let negative_zero = PySignal::usage_multiplier(-0.0).expect("signed zero is valid");
        match negative_zero {
            PySignal::UsageMultiplier { multiplier } => {
                assert_eq!(multiplier.to_bits(), 0.0_f64.to_bits());
            }
            other => panic!("unexpected signal: {other:?}"),
        }
        for bad in [-0.1, f64::NAN, f64::INFINITY] {
            assert!(PySignal::usage_multiplier(bad).is_err());
            assert!(PyDispatchRequest::usage_multiplier("load".to_string(), bad, None).is_err());
        }
        let request = PyDispatchRequest::usage_multiplier("load".to_string(), 2.0, None).unwrap();
        assert_eq!(request.priority, PyPriority::Schedule);
        assert_eq!(
            request.signal.into_control_signal().unwrap(),
            ControlSignal::UsageMultiplier { multiplier: 2.0 }
        );
    }

    /// The two new variants carry their payload through the mirror.
    #[test]
    fn charge_power_limit_and_non_hvac_zone_input_mirror_their_payloads() {
        let limit = ControlSignal::ChargePowerLimit {
            max_charge_w: Some(1234.0),
        };
        assert!(matches!(
            PySignal::from(&limit),
            PySignal::ChargePowerLimit {
                max_charge_w: Some(w)
            } if w == 1234.0
        ));

        let zone_input = ControlSignal::NonHvacZoneInput {
            zone: hares_types::ZoneId(2),
            watts: 321.0,
        };
        assert!(matches!(
            PySignal::from(&zone_input),
            PySignal::NonHvacZoneInput {
                zone: NonHvacZoneId(2),
                watts
            } if watts == 321.0
        ));
    }

    /// Every `Mode` code is the canonical `OperatingMode` discriminant:
    /// `Defrost == 3`, `Standby == 4`, and each round-trips through
    /// `from_code`.
    #[test]
    fn mode_codes_match_the_canonical_discriminants() {
        for (mode, code) in [
            (PyMode::Off, 0u8),
            (PyMode::Heating, 1),
            (PyMode::Cooling, 2),
            (PyMode::Defrost, 3),
            (PyMode::Standby, 4),
            (PyMode::Charging, 5),
            (PyMode::Discharging, 6),
            (PyMode::HeatingHP, 7),
            (PyMode::HeatingER, 8),
            (PyMode::HeatingHPAndER, 9),
            (PyMode::HeatPumpWH, 10),
            (PyMode::BackupElement, 11),
            (PyMode::On, 12),
        ] {
            assert_eq!(mode.code(), code, "{mode:?}");
            Python::attach(|py| {
                let code = i64::from(code).into_pyobject(py).unwrap();
                assert_eq!(PyMode::from_code(code.as_any()).unwrap(), mode);
            });
        }
        Python::attach(|py| {
            for code in [13i64, -1] {
                let code = code.into_pyobject(py).unwrap();
                assert!(PyMode::from_code(code.as_any()).is_err());
            }
        });
    }

    /// Every `DRLevel` code round-trips through `from_code`.
    #[test]
    fn dr_level_codes_match_the_canonical_discriminants() {
        for (level, code) in [
            (PyDRLevel::Normal, 0u8),
            (PyDRLevel::Moderate, 1),
            (PyDRLevel::High, 2),
            (PyDRLevel::Critical, 3),
            (PyDRLevel::GridEmergency, 4),
        ] {
            assert_eq!(level.code(), code, "{level:?}");
            Python::attach(|py| {
                let code = i64::from(code).into_pyobject(py).unwrap();
                assert_eq!(PyDRLevel::from_code(code.as_any()).unwrap(), level);
            });
        }
        Python::attach(|py| {
            for code in [5i64, -1] {
                let code = code.into_pyobject(py).unwrap();
                assert!(PyDRLevel::from_code(code.as_any()).is_err());
            }
        });
    }
}
