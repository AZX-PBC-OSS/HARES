//! Python bindings for simulation and dwelling configuration.
//!
//! Every construction path builds the one [`SimulationConfig`]: the Python
//! constructor wraps it directly (`PySimulationConfig(SimulationConfig)`),
//! its keywords are the Rust field names and its defaults the Rust serde
//! defaults, so a config built here resolves exactly like one parsed from
//! TOML.

use chrono::Duration;
use hares_core::DwellingConfig;
use hares_input::{
    GridServiceConfig, HealthPolicy, NaturalVentilationControlConfig, NaturalVentilationMode,
    NaturalVentilationOverride, ReportSpec, SimulationConfig, SiteLocationOverride,
};
use hares_types::ScheduleSourceConfig;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods, PyType};

use crate::utils::parse_datetime_str;
use crate::utils::python_to_json_value;

pub(crate) const MAX_CHRONO_SECONDS: i64 = i64::MAX / 1_000;

/// Parse a physics-profile token through the shared `PhysicsProfile`
/// parser; its error names every accepted label.
pub(crate) fn physics_profile_from_str(token: &str) -> PyResult<hares_input::PhysicsProfile> {
    token
        .parse::<hares_input::PhysicsProfile>()
        .map_err(PyValueError::new_err)
}

/// Whole seconds from a Python `int` or `datetime.timedelta`: the two
/// duration forms the TOML scalar and the plan's segment arithmetic carry.
/// A non-whole-second `timedelta` is a `ValueError`; anything else is a
/// `TypeError` naming the type, as Python's own extraction is.
#[derive(Debug, Clone, Copy)]
pub struct WholeSeconds(pub i64);

impl<'a, 'py> FromPyObject<'a, 'py> for WholeSeconds {
    type Error = PyErr;

    fn extract(obj: pyo3::Borrowed<'a, 'py, PyAny>) -> Result<Self, PyErr> {
        if let Ok(v) = obj.extract::<i64>() {
            return Ok(Self(v));
        }
        let type_name = obj
            .get_type()
            .name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let type_name = type_name.as_str();
        let is_timedelta = type_name == "timedelta";
        if !is_timedelta {
            return Err(PyTypeError::new_err(format!(
                "expected int seconds or a datetime.timedelta, got {type_name}"
            )));
        }
        let total: f64 = obj
            .call_method0("total_seconds")
            .and_then(|v| v.extract())
            .map_err(|_| PyValueError::new_err("timedelta seconds are outside the f64 range"))?;
        if !total.is_finite() {
            return Err(PyValueError::new_err(format!(
                "timedelta must be finite seconds, got {total}"
            )));
        }
        if total.fract() != 0.0 {
            return Err(PyValueError::new_err(format!(
                "timedelta must be a whole number of seconds, got {total}"
            )));
        }
        let rounded = total.round();
        if !(i64::MIN as f64..=i64::MAX as f64).contains(&rounded) {
            return Err(PyValueError::new_err(format!(
                "timedelta is outside the seconds range a chrono Duration carries: {total}"
            )));
        }
        Ok(Self(rounded as i64))
    }
}

/// Validate the first unexpected keyword against `scopes`' removed keys and
/// raise: the removed-key message when one matches, else Python's own
/// unexpected-keyword `TypeError` naming the key.
fn unexpected_keyword_error(
    class: &str,
    unexpected: &Bound<'_, PyDict>,
    scopes: &[hares_input::KeyScope],
) -> PyResult<()> {
    // The first unexpected keyword is the one named, as Python's own
    // check does; the rest are irrelevant to the raised error.
    if let Some(key) = unexpected.keys().into_iter().next() {
        let key_str: String = key.extract()?;
        for scope in scopes {
            if let Some(message) = hares_input::removed_key_message(*scope, &key_str) {
                return Err(PyTypeError::new_err(message));
            }
        }
        if crate::utils::is_sim_config_field_keyword(&key_str) {
            return Err(PyTypeError::new_err(format!(
                "{class}.__new__() got an unexpected keyword argument '{key_str}': \
                 the field lives on the typed config: config=SimulationConfig({key_str}=...)"
            )));
        }
        return Err(PyTypeError::new_err(format!(
            "{class}.__new__() got an unexpected keyword argument '{key_str}'"
        )));
    }
    Ok(())
}

/// The explicit site-location override, one frozen Python object over
/// [`hares_input::SiteLocationOverride`]. Its constructor runs the same
/// site-location check `SimulationConfig::validate` runs and raises that
/// message as `ValueError`.
#[pyclass(name = "SiteLocationOverride", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PySiteLocationOverride(pub SiteLocationOverride);

#[pymethods]
impl PySiteLocationOverride {
    #[new]
    #[pyo3(signature = (
        *,
        latitude_deg = None,
        longitude_deg = None,
        elevation_m = None,
        utc_offset_h = None,
    ))]
    pub fn new(
        latitude_deg: Option<f64>,
        longitude_deg: Option<f64>,
        elevation_m: Option<f64>,
        utc_offset_h: Option<f64>,
    ) -> PyResult<Self> {
        let inner = SiteLocationOverride {
            latitude_deg,
            longitude_deg,
            elevation_m,
            utc_offset_h,
        };
        inner
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(inner))
    }

    #[getter]
    pub fn latitude_deg(&self) -> Option<f64> {
        self.0.latitude_deg
    }

    #[getter]
    pub fn longitude_deg(&self) -> Option<f64> {
        self.0.longitude_deg
    }

    #[getter]
    pub fn elevation_m(&self) -> Option<f64> {
        self.0.elevation_m
    }

    #[getter]
    pub fn utc_offset_h(&self) -> Option<f64> {
        self.0.utc_offset_h
    }

    pub fn __repr__(&self) -> String {
        format!(
            "SiteLocationOverride(latitude_deg={}, longitude_deg={}, elevation_m={}, utc_offset_h={})",
            opt_f64(self.0.latitude_deg),
            opt_f64(self.0.longitude_deg),
            opt_f64(self.0.elevation_m),
            opt_f64(self.0.utc_offset_h),
        )
    }
}

fn opt_f64(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v}"),
        None => "None".to_string(),
    }
}

/// The declared grid service, a frozen pyclass over
/// [`hares_input::GridServiceConfig`]: the nominal service frequency,
/// baseline voltage, and optional site-level export ceiling. Its
/// constructor runs the same validation `SimulationConfig::validate` runs
/// and raises that message as `ValueError`.
#[pyclass(name = "GridServiceConfig", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGridServiceConfig(pub GridServiceConfig);

#[pymethods]
impl PyGridServiceConfig {
    #[new]
    #[pyo3(signature = (
        *,
        frequency_hz = GridServiceConfig::default().frequency_hz,
        voltage_pu = GridServiceConfig::default().voltage_pu,
        service = None,
        site_export_limit_w = GridServiceConfig::default().site_export_limit_w,
        **unexpected
    ))]
    pub fn new(
        frequency_hz: f64,
        voltage_pu: f64,
        service: Option<&Bound<'_, PyAny>>,
        site_export_limit_w: Option<f64>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if let Some(unexpected) = unexpected {
            unexpected_keyword_error("GridServiceConfig", unexpected, &[])?;
        }
        let service = match service {
            Some(obj) => Some(crate::utils::electrical_service_from_py(obj)?),
            None => None,
        };
        let inner = GridServiceConfig {
            frequency_hz,
            voltage_pu,
            service,
            site_export_limit_w,
        };
        inner
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(inner))
    }

    #[getter]
    pub fn frequency_hz(&self) -> f64 {
        self.0.frequency_hz
    }

    #[getter]
    pub fn voltage_pu(&self) -> f64 {
        self.0.voltage_pu
    }

    /// The declared electrical service, as the preset name it matches or
    /// the explicit table it was built from; `None` when undeclared. A
    /// fresh Python object each read.
    #[getter]
    pub fn service(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.0
            .service
            .map(|service| {
                let value = serde_json::to_value(service).map_err(|err| {
                    PyValueError::new_err(format!(
                        "the electrical service could not be serialized: {err}"
                    ))
                })?;
                crate::py_tariff::json_value_to_py(py, &value)
            })
            .transpose()
    }

    /// The site-level active-power export ceiling [W]; `None` leaves the
    /// premise uncapped and `Some(0.0)` is strict zero-export.
    #[getter]
    pub fn site_export_limit_w(&self) -> Option<f64> {
        self.0.site_export_limit_w
    }

    pub fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub fn __repr__(&self) -> String {
        let mut out = format!(
            "GridServiceConfig(frequency_hz={}, voltage_pu={}",
            self.0.frequency_hz, self.0.voltage_pu,
        );
        if let Some(service) = &self.0.service {
            let service = match service.preset_name() {
                Some(name) => format!("'{name}'"),
                None => format!("{service:?}"),
            };
            out.push_str(&format!(", service={service}"));
        }
        if let Some(limit_w) = self.0.site_export_limit_w {
            out.push_str(&format!(", site_export_limit_w={limit_w}"));
        }
        out.push(')');
        out
    }
}

/// The run's health policy: which counted health events escalate to a run
/// failure, and which stay counted. The empty policy (the default) keeps
/// every event counted and nothing escalated; `strict` rejects an
/// evaluation on its first counted event. The class is frozen: a policy is
/// built once and passed to a config.
#[pyclass(name = "HealthPolicy", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyHealthPolicy(pub HealthPolicy);

#[pymethods]
impl PyHealthPolicy {
    #[new]
    #[pyo3(signature = (
        *,
        max_port_rollbacks = None,
        max_rejected_control_signals = None,
        max_clamped_actions = None,
        max_curve_index_clamps = None,
        require_warmup_convergence = false
    ))]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        max_port_rollbacks: Option<u64>,
        max_rejected_control_signals: Option<u64>,
        max_clamped_actions: Option<u64>,
        max_curve_index_clamps: Option<u64>,
        require_warmup_convergence: bool,
    ) -> Self {
        Self(HealthPolicy {
            max_port_rollbacks,
            max_rejected_control_signals,
            max_clamped_actions,
            max_curve_index_clamps,
            require_warmup_convergence,
        })
    }

    /// The policy that rejects an evaluation on its first counted event:
    /// every limit 0 and warm-up convergence required.
    #[classmethod]
    pub fn strict(_cls: &Bound<'_, PyType>) -> Self {
        Self(HealthPolicy::strict())
    }

    #[getter]
    pub fn max_port_rollbacks(&self) -> Option<u64> {
        self.0.max_port_rollbacks
    }

    #[getter]
    pub fn max_rejected_control_signals(&self) -> Option<u64> {
        self.0.max_rejected_control_signals
    }

    #[getter]
    pub fn max_clamped_actions(&self) -> Option<u64> {
        self.0.max_clamped_actions
    }

    #[getter]
    pub fn max_curve_index_clamps(&self) -> Option<u64> {
        self.0.max_curve_index_clamps
    }

    #[getter]
    pub fn require_warmup_convergence(&self) -> bool {
        self.0.require_warmup_convergence
    }

    pub fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub fn __repr__(&self) -> String {
        let limit = |value: Option<u64>| match value {
            Some(v) => format!("Some({v})"),
            None => "None".to_string(),
        };
        format!(
            "HealthPolicy(max_port_rollbacks={}, max_rejected_control_signals={}, \
             max_clamped_actions={}, max_curve_index_clamps={}, \
             require_warmup_convergence={})",
            limit(self.0.max_port_rollbacks),
            limit(self.0.max_rejected_control_signals),
            limit(self.0.max_clamped_actions),
            limit(self.0.max_curve_index_clamps),
            self.0.require_warmup_convergence,
        )
    }
}

/// The humidity-cutoff keyword's three cases: an absent keyword takes the
/// mode's default, an explicit `None` clears the cutoff, and a value sets
/// it. The signature default (`Absent`) distinguishes absent from an
/// explicit `None`, mirroring [`NaturalVentilationOverride`]'s
/// double-option field.
#[derive(Debug, Clone, Copy)]
pub enum NaturalVentilationHumidityArg {
    Absent,
    Cleared,
    Value(f64),
}

impl<'a, 'py> FromPyObject<'a, 'py> for NaturalVentilationHumidityArg {
    type Error = PyErr;

    fn extract(obj: pyo3::Borrowed<'a, 'py, PyAny>) -> Result<Self, PyErr> {
        if obj.is_none() {
            return Ok(Self::Cleared);
        }
        match obj.extract::<f64>() {
            Ok(value) => Ok(Self::Value(value)),
            Err(_) => {
                let type_name = obj
                    .get_type()
                    .name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                Err(PyTypeError::new_err(format!(
                    "max_outdoor_humidity_ratio must be a number or None, got {type_name}"
                )))
            }
        }
    }
}

/// The operable-window natural-ventilation control policy: a frozen Python
/// object over the validated [`NaturalVentilationControlConfig`].
///
/// The constructor mirrors the raw `natural_ventilation` override's fields,
/// applies the mode-dependent defaults, and fails closed on every boundary
/// invariant: an unknown mode, an unknown schedule key, a non-stateless
/// schedule, an out-of-range cutoff, or a mode reading a field it does not
/// support. A `schedule` is the tagged schedule dict the override's own
/// `schedule` key carries; a constant schedule is refused with the
/// `forced_open` guidance because the internally tagged representation
/// cannot persist it.
#[pyclass(name = "NaturalVentilationConfig", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyNaturalVentilationConfig(pub NaturalVentilationControlConfig);

#[pymethods]
impl PyNaturalVentilationConfig {
    #[new]
    #[pyo3(signature = (
        *,
        mode = "automatic_comfort",
        open_fraction = None,
        schedule = None,
        close_on_hvac = None,
        t_base_c = None,
        min_outdoor_temp_c = None,
        max_outdoor_temp_c = None,
        max_outdoor_humidity_ratio = NaturalVentilationHumidityArg::Absent,
        max_ach = None,
        **unexpected
    ))]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: &str,
        open_fraction: Option<f64>,
        schedule: Option<&Bound<'_, PyAny>>,
        close_on_hvac: Option<bool>,
        t_base_c: Option<f64>,
        min_outdoor_temp_c: Option<f64>,
        max_outdoor_temp_c: Option<f64>,
        max_outdoor_humidity_ratio: NaturalVentilationHumidityArg,
        max_ach: Option<f64>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if let Some(unexpected) = unexpected {
            unexpected_keyword_error("NaturalVentilationConfig", unexpected, &[])?;
        }
        let mode: NaturalVentilationMode = serde_json::from_value(serde_json::json!(mode))
            .map_err(|_| {
                PyValueError::new_err(format!(
                    "mode must be one of 'automatic_comfort', 'scheduled', \
                     'forced_open' or 'no_vent', got '{mode}'"
                ))
            })?;
        let schedule = schedule.map(schedule_from_py).transpose()?;
        let max_outdoor_humidity_ratio = match max_outdoor_humidity_ratio {
            NaturalVentilationHumidityArg::Absent => None,
            NaturalVentilationHumidityArg::Cleared => Some(None),
            NaturalVentilationHumidityArg::Value(value) => Some(Some(value)),
        };
        let control = NaturalVentilationOverride {
            mode,
            open_fraction,
            schedule,
            close_on_hvac,
            t_base_c,
            min_outdoor_temp_c,
            max_outdoor_temp_c,
            max_outdoor_humidity_ratio,
            max_ach,
        }
        .resolve()
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(control))
    }

    #[getter]
    pub fn mode(&self) -> &'static str {
        self.0.mode.label()
    }

    #[getter]
    pub fn open_fraction(&self) -> f64 {
        self.0.open_fraction
    }

    /// The stateless schedule as the tagged dict the override carries, or
    /// `None` when the policy reads no schedule.
    #[getter]
    pub fn schedule(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        match &self.0.schedule {
            Some(source) => {
                let json = serde_json::to_value(source)
                    .map_err(|err| PyValueError::new_err(err.to_string()))?;
                Ok(Some(crate::py_tariff::json_value_to_py(py, &json)?))
            }
            None => Ok(None),
        }
    }

    #[getter]
    pub fn close_on_hvac(&self) -> bool {
        self.0.close_on_hvac
    }

    #[getter]
    pub fn t_base_c(&self) -> Option<f64> {
        self.0.t_base_c
    }

    #[getter]
    pub fn min_outdoor_temp_c(&self) -> Option<f64> {
        self.0.min_outdoor_temp_c
    }

    #[getter]
    pub fn max_outdoor_temp_c(&self) -> Option<f64> {
        self.0.max_outdoor_temp_c
    }

    #[getter]
    pub fn max_outdoor_humidity_ratio(&self) -> Option<f64> {
        self.0.max_outdoor_humidity_ratio
    }

    #[getter]
    pub fn max_ach(&self) -> f64 {
        self.0.max_ach
    }

    pub fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub fn __repr__(&self) -> String {
        format!(
            "NaturalVentilationConfig(mode='{}', open_fraction={}, close_on_hvac={}, \
             t_base_c={}, min_outdoor_temp_c={}, max_outdoor_temp_c={}, \
             max_outdoor_humidity_ratio={}, max_ach={})",
            self.0.mode.label(),
            self.0.open_fraction,
            self.0.close_on_hvac,
            opt_f64(self.0.t_base_c),
            opt_f64(self.0.min_outdoor_temp_c),
            opt_f64(self.0.max_outdoor_temp_c),
            opt_f64(self.0.max_outdoor_humidity_ratio),
            self.0.max_ach,
        )
    }
}

/// Convert a Python schedule dict into the validated schedule config. The
/// dict is the tagged [`ScheduleSourceConfig`] shape, so a mistyped key is
/// rejected by its `deny_unknown_fields`. A `kind = "constant"` dict cannot
/// round-trip through the internally tagged representation, so it is
/// refused here with the same `forced_open` guidance the Rust resolution
/// gives rather than an opaque serde error.
fn schedule_from_py(obj: &Bound<'_, PyAny>) -> PyResult<ScheduleSourceConfig> {
    let value = python_to_json_value(obj)?;
    if value.get("kind").and_then(serde_json::Value::as_str) == Some("constant") {
        return Err(PyValueError::new_err(
            "the 'natural_ventilation' override's schedule cannot be constant: \
             express a constant opening fraction with mode='forced_open'",
        ));
    }
    serde_json::from_value(value).map_err(|err| {
        PyValueError::new_err(format!(
            "the 'natural_ventilation' override's schedule is invalid: {err}"
        ))
    })
}

/// Apply a `natural_ventilation=` keyword to an already-resolved dwelling
/// config: fail closed when the caller supplied both the keyword and
/// `overrides["natural_ventilation"]`, else insert the validated override
/// through the one shared settings mechanism.
pub(crate) fn apply_natural_ventilation_override(
    config: &mut DwellingConfig,
    natural_ventilation: Option<&PyNaturalVentilationConfig>,
) -> PyResult<()> {
    let Some(control) = natural_ventilation else {
        return Ok(());
    };
    let key = hares_input::NATURAL_VENTILATION_OVERRIDE_KEY;
    let already_supplied = config
        .settings
        .overrides
        .as_ref()
        .and_then(|overrides| overrides.get(key))
        .is_some();
    if already_supplied {
        return Err(PyValueError::new_err(format!(
            "the '{key}' override is supplied twice: pass it either through the \
             natural_ventilation= keyword or as overrides['{key}'], not both"
        )));
    }
    config.settings = config
        .settings
        .clone()
        .with_natural_ventilation(&control.0)
        .map_err(crate::py_dwelling::to_py_err)?;
    Ok(())
}

/// The one simulation config: a newtype over [`SimulationConfig`], so the
/// TOML path, the synthetic TOML path and this constructor build the same
/// typed config with the same defaults. `physics_profile` defaults to the
/// exact `accurate` profile; `fast` is an explicit provisional opt-in whose
/// committed measured validation envelope records legitimate cases above the
/// pre-registered ceilings, so it makes no BESTEST, A3, EnergyPlus-parity, or
/// performance claim.
#[pyclass(name = "SimulationConfig", from_py_object)]
#[derive(Debug, Clone)]
pub struct PySimulationConfig(pub SimulationConfig);

/// The warm-up keyword's three cases: an absent keyword means the Rust
/// default (the converging warm-up at the EnergyPlus defaults), an
/// explicit `None` means `Warmup::Disabled`, and a `WarmupConfig` sets
/// the criteria. The signature default (`PyWarmupArg::Absent`) is what
/// distinguishes absent from an explicit `None`.
#[derive(Debug, Clone)]
pub enum PyWarmupArg {
    Absent,
    ExplicitNone,
    Config(hares_input::WarmupConfig),
}

impl<'a, 'py> FromPyObject<'a, 'py> for PyWarmupArg {
    type Error = PyErr;

    fn extract(obj: pyo3::Borrowed<'a, 'py, PyAny>) -> Result<Self, PyErr> {
        if obj.is_none() {
            return Ok(Self::ExplicitNone);
        }
        if let Ok(config) = obj.extract::<PyWarmupConfig>() {
            return Ok(Self::Config(config.0));
        }
        let type_name = obj
            .get_type()
            .name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        Err(PyTypeError::new_err(format!(
            "warmup must be a WarmupConfig or None, got {type_name}"
        )))
    }
}

impl PyWarmupArg {
    /// The `Warmup` the argument stands for; absent is the Rust default.
    fn into_warmup(self) -> hares_input::Warmup {
        match self {
            Self::Absent => hares_input::Warmup::default(),
            Self::ExplicitNone => hares_input::Warmup::Disabled,
            Self::Config(config) => hares_input::Warmup::Converge(config),
        }
    }
}

/// The warm-up convergence criteria, a frozen pyclass over the Rust
/// `WarmupConfig`: the EnergyPlus tolerances and day counts. A partial
/// construction keeps the Rust defaults for the fields left unset.
#[pyclass(name = "WarmupConfig", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyWarmupConfig(pub hares_input::WarmupConfig);

#[pymethods]
impl PyWarmupConfig {
    #[new]
    #[pyo3(signature = (
        *,
        temperature_tolerance_c = hares_input::DEFAULT_TEMPERATURE_TOLERANCE_C,
        loads_tolerance = hares_input::DEFAULT_LOADS_TOLERANCE,
        min_days = hares_input::DEFAULT_MIN_WARMUP_DAYS,
        max_days = hares_input::DEFAULT_MAX_WARMUP_DAYS,
        **unexpected
    ))]
    pub fn new(
        temperature_tolerance_c: f64,
        loads_tolerance: f64,
        min_days: u32,
        max_days: u32,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if let Some(unexpected) = unexpected {
            unexpected_keyword_error("WarmupConfig", unexpected, &[])?;
        }
        let config = hares_input::WarmupConfig {
            temperature_tolerance_c,
            loads_tolerance,
            min_days,
            max_days,
        };
        config
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(config))
    }

    #[getter]
    pub fn temperature_tolerance_c(&self) -> f64 {
        self.0.temperature_tolerance_c
    }

    #[getter]
    pub fn loads_tolerance(&self) -> f64 {
        self.0.loads_tolerance
    }

    #[getter]
    pub fn min_days(&self) -> u32 {
        self.0.min_days
    }

    #[getter]
    pub fn max_days(&self) -> u32 {
        self.0.max_days
    }

    pub fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub fn __repr__(&self) -> String {
        format!(
            "WarmupConfig(temperature_tolerance_c={}, loads_tolerance={}, \
             min_days={}, max_days={})",
            self.0.temperature_tolerance_c,
            self.0.loads_tolerance,
            self.0.min_days,
            self.0.max_days,
        )
    }
}

#[pymethods]
impl PySimulationConfig {
    #[new]
    #[pyo3(signature = (
        *,
        start_time,
        duration,
        time_res = WholeSeconds(hares_input::DEFAULT_TIME_RES_SECS),
        reports = None,
        diagnostics = false,
        metrics = false,
        output_chunk_size = hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
        max_memory_rows = None,
        setpoint_deadband_c = None,
        metrics_min_hvac_runtime_fraction = hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j = hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        master_seed = 0,
        scenario_seed = None,
        schedule_diversity = "on",
        civil_timezone = None,
        daylight_saving = "hpxml",
        site_location = None,
        max_consecutive_step_failures = hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy = None,
        warmup = PyWarmupArg::Absent,
        first_hour_interpolation = "hour24",
        weather_year = "typical",
        grid = None,
        strict_envelope_lut = false,
        physics_profile = hares_input::PhysicsProfile::DEFAULT_LABEL,
        **unexpected
    ))]
    // PyO3 #[new] with kwargs maps 1:1 to Python kwargs; builder adds no value here.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        start_time: &str,
        duration: WholeSeconds,
        time_res: WholeSeconds,
        reports: Option<Vec<crate::py_report::PyReportSpec>>,
        diagnostics: bool,
        metrics: bool,
        output_chunk_size: usize,
        max_memory_rows: Option<usize>,
        setpoint_deadband_c: Option<f64>,
        metrics_min_hvac_runtime_fraction: f64,
        metrics_min_hvac_delivered_j: f64,
        master_seed: u64,
        scenario_seed: Option<u64>,
        schedule_diversity: &str,
        civil_timezone: Option<String>,
        daylight_saving: &str,
        site_location: Option<PySiteLocationOverride>,
        max_consecutive_step_failures: u32,
        health_policy: Option<PyHealthPolicy>,
        warmup: PyWarmupArg,
        first_hour_interpolation: &str,
        weather_year: &str,
        grid: Option<PyGridServiceConfig>,
        strict_envelope_lut: bool,
        physics_profile: &str,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        if let Some(unexpected) = unexpected {
            unexpected_keyword_error(
                "SimulationConfig",
                unexpected,
                &[
                    hares_input::KeyScope::SimulationConfig,
                    hares_input::KeyScope::PythonKeyword,
                ],
            )?;
        }

        if duration.0 <= 0 {
            return Err(PyValueError::new_err("duration must be positive"));
        }
        if time_res.0 <= 0 {
            return Err(PyValueError::new_err("time_res must be positive"));
        }

        let start = parse_datetime_str(start_time)?;

        let first_hour = match first_hour_interpolation {
            "hour24" => hares_input::FirstHour::Hour24,
            "hour1" => hares_input::FirstHour::Hour1,
            other => {
                return Err(PyValueError::new_err(format!(
                    "first_hour_interpolation must be 'hour24' or 'hour1', got '{other}'"
                )));
            }
        };

        let weather_year = match weather_year {
            "typical" => hares_input::WeatherYear::Typical,
            "actual" => hares_input::WeatherYear::Actual,
            other => {
                return Err(PyValueError::new_err(format!(
                    "weather_year must be 'typical' or 'actual', got '{other}'"
                )));
            }
        };

        let schedule_diversity = match schedule_diversity {
            "on" => hares_input::ScheduleDiversity::On,
            "off" => hares_input::ScheduleDiversity::Off,
            other => {
                return Err(PyValueError::new_err(format!(
                    "schedule_diversity must be 'on' or 'off', got '{other}'"
                )));
            }
        };

        let daylight_saving = match daylight_saving {
            "hpxml" => hares_input::DaylightSavingMode::Hpxml,
            "off" => hares_input::DaylightSavingMode::Off,
            other => {
                return Err(PyValueError::new_err(format!(
                    "daylight_saving must be 'hpxml' or 'off', got '{other}'"
                )));
            }
        };

        let physics_profile = physics_profile_from_str(physics_profile)?;

        let inner = SimulationConfig {
            metrics_min_hvac_runtime_fraction,
            metrics_min_hvac_delivered_j,
            start_time: start,
            duration: Duration::try_seconds(duration.0).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "duration too large for chrono Duration: {}",
                    duration.0
                ))
            })?,
            time_res: Duration::try_seconds(time_res.0).ok_or_else(|| {
                PyValueError::new_err(format!(
                    "time_res too large for chrono Duration: {}",
                    time_res.0
                ))
            })?,
            reports: reports
                .unwrap_or_default()
                .into_iter()
                .map(|report| report.0)
                .collect::<Vec<ReportSpec>>(),
            diagnostics,
            metrics,
            output_chunk_size,
            max_memory_rows,
            setpoint_deadband_c,
            master_seed,
            scenario_seed,
            schedule_diversity,
            civil_timezone,
            daylight_saving,
            site_location: site_location.map(|s| s.0).unwrap_or_default(),
            max_consecutive_step_failures,
            health_policy: health_policy.map(|p| p.0).unwrap_or_default(),
            warmup: warmup.into_warmup(),
            first_hour_interpolation: first_hour,
            weather_year,
            grid: grid.map(|g| g.0).unwrap_or_default(),
            strict_envelope_lut,
            physics_profile,
        };
        inner
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(inner))
    }

    /// The one validation every construction path runs.
    pub fn validate(&self) -> PyResult<()> {
        self.0
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))
    }

    /// Serialise to TOML: `from_toml`'s inverse, so a config built here
    /// round-trips the same way a parsed one does.
    pub fn to_toml(&self) -> PyResult<String> {
        self.0
            .to_toml()
            .map_err(|err| PyValueError::new_err(err.to_string()))
    }

    #[classmethod]
    pub fn from_toml(_cls: &Bound<'_, PyType>, s: &str) -> PyResult<Self> {
        let cfg =
            SimulationConfig::from_toml(s).map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(cfg))
    }

    #[getter]
    pub fn start_time(&self) -> String {
        self.0.start_time.to_rfc3339()
    }

    #[setter]
    pub fn set_start_time(&mut self, value: String) -> PyResult<()> {
        let parsed = parse_datetime_str(&value)?;
        self.assign(|cfg| cfg.start_time = parsed)
    }

    #[getter]
    pub fn duration(&self) -> i64 {
        self.0.duration.num_seconds()
    }

    #[setter]
    pub fn set_duration(&mut self, value: WholeSeconds) -> PyResult<()> {
        let d = Duration::try_seconds(value.0).ok_or_else(|| {
            PyValueError::new_err(format!(
                "duration too large for chrono Duration: {}",
                value.0
            ))
        })?;
        self.assign(|cfg| cfg.duration = d)
    }

    #[getter]
    pub fn time_res(&self) -> i64 {
        self.0.time_res.num_seconds()
    }

    #[setter]
    pub fn set_time_res(&mut self, value: WholeSeconds) -> PyResult<()> {
        let d = Duration::try_seconds(value.0).ok_or_else(|| {
            PyValueError::new_err(format!(
                "time_res too large for chrono Duration: {}",
                value.0
            ))
        })?;
        self.assign(|cfg| cfg.time_res = d)
    }

    /// Whether the run requests the diagnostics report: the per-step
    /// diagnostics variables join the run's schema, and the per-step
    /// diagnostics recording runs. Without it a run records no diagnostics
    /// variable and pays nothing for them.
    #[getter]
    pub fn diagnostics(&self) -> bool {
        self.0.diagnostics
    }

    #[setter]
    pub fn set_diagnostics(&mut self, value: bool) -> PyResult<()> {
        self.assign(|cfg| cfg.diagnostics = value)
    }

    /// Whether the run requests the run metrics: a fixed metrics input
    /// plan freezes from the catalogue and the accumulator is fed per
    /// step. Without the request the run builds no metrics plan and no
    /// accumulator, feeds nothing per step, and its result carries no
    /// metrics.
    #[getter]
    pub fn metrics(&self) -> bool {
        self.0.metrics
    }

    #[setter]
    pub fn set_metrics(&mut self, value: bool) -> PyResult<()> {
        self.assign(|cfg| cfg.metrics = value)
    }

    #[getter]
    pub fn reports(&self) -> Vec<crate::py_report::PyReportSpec> {
        self.0
            .reports
            .iter()
            .cloned()
            .map(crate::py_report::PyReportSpec)
            .collect()
    }

    #[setter]
    pub fn set_reports(&mut self, value: Vec<crate::py_report::PyReportSpec>) -> PyResult<()> {
        self.assign(move |cfg| {
            cfg.reports = value.into_iter().map(|report| report.0).collect();
        })
    }

    #[getter]
    pub fn output_chunk_size(&self) -> usize {
        self.0.output_chunk_size
    }

    #[setter]
    pub fn set_output_chunk_size(&mut self, value: usize) -> PyResult<()> {
        self.assign(|cfg| cfg.output_chunk_size = value)
    }

    #[getter]
    pub fn max_memory_rows(&self) -> Option<usize> {
        self.0.max_memory_rows
    }

    #[setter]
    pub fn set_max_memory_rows(&mut self, value: Option<usize>) -> PyResult<()> {
        self.assign(|cfg| cfg.max_memory_rows = value)
    }

    #[getter]
    pub fn setpoint_deadband_c(&self) -> Option<f64> {
        self.0.setpoint_deadband_c
    }

    #[setter]
    pub fn set_setpoint_deadband_c(&mut self, value: Option<f64>) -> PyResult<()> {
        self.assign(|cfg| cfg.setpoint_deadband_c = value)
    }

    /// The minimum HVAC runtime fraction, in `[0.0, 1.0]`, for a seasonal
    /// heating or cooling COP to be reported: a season whose active steps
    /// fall below this fraction of the run's steps reports no COP rather
    /// than a standby-dominated value.
    #[getter]
    pub fn metrics_min_hvac_runtime_fraction(&self) -> f64 {
        self.0.metrics_min_hvac_runtime_fraction
    }

    #[setter]
    pub fn set_metrics_min_hvac_runtime_fraction(&mut self, value: f64) -> PyResult<()> {
        self.assign(|cfg| cfg.metrics_min_hvac_runtime_fraction = value)
    }

    /// The minimum HVAC delivered energy in joules, `>= 0.0`, for a
    /// seasonal heating or cooling COP to be reported.
    #[getter]
    pub fn metrics_min_hvac_delivered_j(&self) -> f64 {
        self.0.metrics_min_hvac_delivered_j
    }

    #[setter]
    pub fn set_metrics_min_hvac_delivered_j(&mut self, value: f64) -> PyResult<()> {
        self.assign(|cfg| cfg.metrics_min_hvac_delivered_j = value)
    }

    #[getter]
    pub fn master_seed(&self) -> u64 {
        self.0.master_seed
    }

    #[setter]
    pub fn set_master_seed(&mut self, value: u64) -> PyResult<()> {
        self.assign(|cfg| cfg.master_seed = value)
    }

    /// The run's scenario seed: mixed into every per-dwelling stream key
    /// when set, the absent scenario keeping the scenario-less
    /// derivation's exact bytes.
    #[getter]
    pub fn scenario_seed(&self) -> Option<u64> {
        self.0.scenario_seed
    }

    #[setter]
    pub fn set_scenario_seed(&mut self, value: Option<u64>) -> PyResult<()> {
        self.assign(|cfg| cfg.scenario_seed = value)
    }

    /// The generated-schedule family's behavioral diversity: "on" (the
    /// default, every no-CSV home draws its own behavioral schedule under
    /// its scenario-mixed key) or "off" (every no-CSV home runs the same
    /// default-profile columns). A schedule CSV is never diversified.
    #[getter]
    pub fn schedule_diversity(&self) -> String {
        match self.0.schedule_diversity {
            hares_input::ScheduleDiversity::On => "on".to_string(),
            hares_input::ScheduleDiversity::Off => "off".to_string(),
        }
    }

    #[setter]
    pub fn set_schedule_diversity(&mut self, value: &str) -> PyResult<()> {
        let mode = match value {
            "on" => hares_input::ScheduleDiversity::On,
            "off" => hares_input::ScheduleDiversity::Off,
            other => {
                return Err(PyValueError::new_err(format!(
                    "schedule_diversity must be 'on' or 'off', got '{other}'"
                )));
            }
        };
        self.assign(|cfg| cfg.schedule_diversity = mode)
    }

    #[getter]
    pub fn civil_timezone(&self) -> Option<String> {
        self.0.civil_timezone.clone()
    }

    #[setter]
    pub fn set_civil_timezone(&mut self, value: Option<String>) -> PyResult<()> {
        self.assign(|cfg| cfg.civil_timezone = value)
    }

    /// Whether the run applies the home's HPXML daylight-saving declaration
    /// ("hpxml", the default) or ignores it and runs every schedule on local
    /// standard time ("off").
    #[getter]
    pub fn daylight_saving(&self) -> String {
        match self.0.daylight_saving {
            hares_input::DaylightSavingMode::Hpxml => "hpxml".to_string(),
            hares_input::DaylightSavingMode::Off => "off".to_string(),
        }
    }

    #[setter]
    pub fn set_daylight_saving(&mut self, value: &str) -> PyResult<()> {
        let mode = match value {
            "hpxml" => hares_input::DaylightSavingMode::Hpxml,
            "off" => hares_input::DaylightSavingMode::Off,
            other => {
                return Err(PyValueError::new_err(format!(
                    "daylight_saving must be 'hpxml' or 'off', got '{other}'"
                )));
            }
        };
        self.assign(|cfg| cfg.daylight_saving = mode)
    }

    /// The weather-year rule: "typical" (the default, EnergyPlus's
    /// "Treat Weather as Actual" = No) or "actual".
    #[getter]
    pub fn weather_year(&self) -> String {
        match self.0.weather_year {
            hares_input::WeatherYear::Typical => "typical".to_string(),
            hares_input::WeatherYear::Actual => "actual".to_string(),
        }
    }

    #[setter]
    pub fn set_weather_year(&mut self, value: &str) -> PyResult<()> {
        let year = match value {
            "typical" => hares_input::WeatherYear::Typical,
            "actual" => hares_input::WeatherYear::Actual,
            other => {
                return Err(PyValueError::new_err(format!(
                    "weather_year must be 'typical' or 'actual', got '{other}'"
                )));
            }
        };
        self.assign(|cfg| cfg.weather_year = year)
    }

    /// The warm-up: a `WarmupConfig` (the converging warm-up's criteria) or
    /// `None` (disabled). The constructor's three cases are wider: an
    /// absent `warmup` keyword is the Rust default (the converging
    /// warm-up), which no getter can distinguish from an explicit
    /// `WarmupConfig()` at the Rust defaults.
    #[getter]
    pub fn warmup(&self) -> Option<PyWarmupConfig> {
        self.0.warmup.config().map(|config| PyWarmupConfig(*config))
    }

    #[setter]
    pub fn set_warmup(&mut self, value: Option<PyWarmupConfig>) -> PyResult<()> {
        let warmup = match value {
            None => hares_input::Warmup::Disabled,
            Some(config) => hares_input::Warmup::Converge(config.0),
        };
        self.assign(move |cfg| cfg.warmup = warmup)
    }

    #[getter]
    pub fn site_location(&self) -> PySiteLocationOverride {
        PySiteLocationOverride(self.0.site_location)
    }

    #[setter]
    pub fn set_site_location(&mut self, value: PySiteLocationOverride) -> PyResult<()> {
        let site = value.0;
        self.assign(move |cfg| cfg.site_location = site)
    }

    #[getter]
    pub fn grid(&self) -> PyGridServiceConfig {
        PyGridServiceConfig(self.0.grid)
    }

    #[setter]
    pub fn set_grid(&mut self, value: PyGridServiceConfig) -> PyResult<()> {
        let grid = value.0;
        self.assign(move |cfg| cfg.grid = grid)
    }

    /// Whether an envelope construction-table (LUT) lookup that cannot
    /// select a construction fails the build instead of relaxing to a
    /// fallback with a structured warning (default: `false`).
    #[getter]
    pub fn strict_envelope_lut(&self) -> bool {
        self.0.strict_envelope_lut
    }

    #[setter]
    pub fn set_strict_envelope_lut(&mut self, value: bool) -> PyResult<()> {
        self.assign(|cfg| cfg.strict_envelope_lut = value)
    }

    /// The physics fidelity profile: `accurate` (the default exact interior
    /// exchange) or the explicitly provisional `fast` opt-in, whose committed
    /// measured validation envelope records legitimate cases above the
    /// pre-registered ceilings with no BESTEST, A3, EnergyPlus-parity, or
    /// performance claim.
    #[getter]
    pub fn physics_profile(&self) -> String {
        self.0.physics_profile.as_str().to_string()
    }

    #[setter]
    pub fn set_physics_profile(&mut self, value: &str) -> PyResult<()> {
        let profile = physics_profile_from_str(value)?;
        self.assign(|cfg| cfg.physics_profile = profile)
    }

    #[getter]
    pub fn max_consecutive_step_failures(&self) -> u32 {
        self.0.max_consecutive_step_failures
    }

    #[setter]
    pub fn set_max_consecutive_step_failures(&mut self, value: u32) -> PyResult<()> {
        self.assign(|cfg| cfg.max_consecutive_step_failures = value)
    }

    #[getter]
    pub fn health_policy(&self) -> PyHealthPolicy {
        PyHealthPolicy(self.0.health_policy.clone())
    }

    #[setter]
    pub fn set_health_policy(&mut self, value: PyHealthPolicy) -> PyResult<()> {
        let policy = value.0;
        self.assign(move |cfg| cfg.health_policy = policy)
    }

    pub fn __repr__(&self) -> String {
        format!(
            "SimulationConfig(start_time='{}', duration={}, time_res={}, reports={}, \
             master_seed={}, daylight_saving='{}', strict_envelope_lut={}, \
             physics_profile='{}')",
            self.0.start_time.to_rfc3339(),
            self.0.duration.num_seconds(),
            self.0.time_res.num_seconds(),
            self.0.reports.len(),
            self.0.master_seed,
            self.daylight_saving(),
            self.0.strict_envelope_lut,
            self.0.physics_profile.as_str(),
        )
    }
}

impl PySimulationConfig {
    /// Set a field through the one validation: the candidate config is
    /// validated and only a valid one is stored, so a config object is
    /// valid after every successful mutation.
    fn assign<F>(&mut self, f: F) -> PyResult<()>
    where
        F: FnOnce(&mut SimulationConfig),
    {
        let mut candidate = self.0.clone();
        f(&mut candidate);
        candidate
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        self.0 = candidate;
        Ok(())
    }
}

/// The dwelling-level config, a wrapper over [`DwellingConfig`]: the same
/// field names the Rust struct carries, with the sim config passed as the
/// one `SimulationConfig` object.
#[pyclass(name = "DwellingConfig", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyDwellingConfig(pub DwellingConfig);

/// The dwelling-constructor arguments every Python-facing dwelling
/// constructor shares: the input triple, the one config object and the
/// dwelling-level keywords. One struct, so the dwelling config's, the
/// dwelling's and the blueprint's constructors forward one shape instead
/// of nine arguments. Every input argument is either a path/content
/// source or an already-parsed handle: the handle is shared (its parse is
/// used as is), the source is parsed in the constructor's detached
/// section.
pub(crate) struct DwellingConfigArgs<'a> {
    pub hpxml: crate::py_inputs::HpxmlArg,
    pub schedule: Option<crate::py_inputs::ScheduleArg>,
    pub weather: crate::py_inputs::WeatherArg,
    pub defaults: crate::py_inputs::DefaultsArg,
    pub config: PySimulationConfig,
    pub bldg_id: i64,
    pub overrides: Option<&'a Bound<'a, PyDict>>,
    pub zone_manifest: Option<hares_input::InputSource>,
    pub unexpected: Option<&'a Bound<'a, PyDict>>,
}

pub(crate) fn parse_overrides(
    overrides: Option<&Bound<'_, PyDict>>,
) -> PyResult<Option<serde_json::Value>> {
    let Some(dict) = overrides else {
        return Ok(None);
    };
    let mut map = serde_json::Map::new();
    for key in dict.keys() {
        let key_str = key.extract::<String>()?;
        let value = dict.get_item(&key)?.ok_or_else(|| {
            PyValueError::new_err(format!("missing value for override key: {key_str}"))
        })?;
        let json_value = python_to_json_value(value.as_ref())?;
        map.insert(key_str, json_value);
    }
    if map.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::Value::Object(map)))
    }
}

#[pymethods]
impl PyDwellingConfig {
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        hpxml,
        schedule,
        weather,
        config,
        *,
        bldg_id = 0,
        defaults = None,
        overrides = None,
        zone_manifest = None,
        **unexpected,
    ))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hpxml: &Bound<'_, PyAny>,
        schedule: Option<&Bound<'_, PyAny>>,
        weather: &Bound<'_, PyAny>,
        config: PySimulationConfig,
        bldg_id: i64,
        defaults: Option<&Bound<'_, PyAny>>,
        overrides: Option<&Bound<'_, PyDict>>,
        zone_manifest: Option<&Bound<'_, PyAny>>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let schedule = crate::py_blueprint::schedule_arg_maybe(schedule)?;
        // The record-based config can carry a schedule file, not a parsed
        // series: a generated handle would otherwise be recorded as "generate
        // the default schedule", silently stepping a different schedule than
        // the one the caller passed. The dwelling and blueprint constructors
        // keep the handle itself and accept it.
        if let Some(crate::py_inputs::ScheduleArg::Parsed(handle)) = &schedule
            && handle.record().is_none()
        {
            return Err(PyValueError::new_err(
                "a generated ParsedSchedule has no schedule file a DwellingConfig can carry: \
                 pass schedule=None to generate the default schedule for this config, or a \
                 schedule CSV path",
            ));
        }
        Self::from_args(DwellingConfigArgs {
            hpxml: crate::py_inputs::hpxml_arg(hpxml)?,
            schedule,
            weather: crate::py_inputs::weather_arg(weather)?,
            defaults: match defaults {
                Some(path) => crate::py_inputs::defaults_arg(path)?,
                None => crate::py_inputs::defaults_arg_or_packaged(hpxml.py(), None)?,
            },
            config,
            bldg_id,
            overrides,
            zone_manifest: crate::py_inputs::zone_manifest_arg(zone_manifest)?,
            unexpected,
        })
    }

    #[getter]
    pub fn hpxml(&self) -> String {
        self.0.hpxml.display()
    }

    #[getter]
    pub fn schedule(&self) -> Option<String> {
        self.0.schedule.as_ref().map(|source| source.display())
    }

    #[getter]
    pub fn weather(&self) -> String {
        if self.0.weather.is_external() {
            return "<external weather>".to_string();
        }
        match self.0.weather.path() {
            Some(path) => path.display().to_string(),
            None => "<weather content>".to_string(),
        }
    }

    /// The multi-zone manifest source's display form (`None` when absent).
    #[getter]
    pub fn zone_manifest(&self) -> Option<String> {
        self.0
            .zone_manifest
            .as_ref()
            .map(hares_input::InputSource::display)
    }

    #[getter]
    pub fn config(&self) -> PySimulationConfig {
        PySimulationConfig(self.0.settings.sim_config.clone())
    }

    #[getter]
    pub fn defaults(&self) -> String {
        self.0.defaults.base.display().to_string()
    }

    #[getter]
    pub fn bldg_id(&self) -> i64 {
        self.0.settings.bldg_id
    }

    #[getter]
    pub fn overrides(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        let Some(serde_json::Value::Object(map)) = self.0.settings.overrides.as_ref() else {
            return Ok(None);
        };
        let dict = PyDict::new(py);
        for (k, v) in map {
            let json_str = serde_json::to_string(v).unwrap_or_default();
            let py_obj: Py<PyAny> = py
                .import("json")?
                .call_method1("loads", (json_str,))?
                .into();
            dict.set_item(k, py_obj)?;
        }
        Ok(Some(dict.into()))
    }

    pub fn __repr__(&self) -> String {
        let schedule = self
            .schedule()
            .map(|s| format!("'{s}'"))
            .unwrap_or_else(|| "None".to_string());
        format!(
            "DwellingConfig(hpxml='{}', schedule={}, weather='{}', bldg_id={})",
            self.hpxml(),
            schedule,
            self.weather(),
            self.0.settings.bldg_id
        )
    }
}

impl PyDwellingConfig {
    /// The one dwelling-config construction the Python-facing constructors
    /// share.
    ///
    /// # Errors
    ///
    /// A removed keyword, or an override that is not a JSON object.
    pub(crate) fn from_args(args: DwellingConfigArgs<'_>) -> PyResult<Self> {
        // Every unexpected keyword is either a removed key this surface once
        // carried (the removed-keys table's message names where the
        // capability lives now) or a typo Python itself would refuse. The
        // first offending keyword is named, as Python's own check does.
        // Every scope is in the lookup, so a removed key names its
        // replacement on the dwelling constructors too, not only on the
        // config's own.
        if let Some(unexpected) = args.unexpected {
            unexpected_keyword_error(
                "DwellingConfig",
                unexpected,
                &[
                    hares_input::KeyScope::DwellingTable,
                    hares_input::KeyScope::SimulationConfig,
                    hares_input::KeyScope::PythonKeyword,
                ],
            )?;
        }

        let parsed_overrides = parse_overrides(args.overrides)?;
        let schedule = args
            .schedule
            .and_then(crate::py_inputs::ScheduleArg::into_record);

        Ok(Self(DwellingConfig {
            hpxml: args.hpxml.into_record(),
            schedule,
            weather: args.weather.into_record(),
            defaults: args.defaults.into_record(),
            settings: hares_core::DwellingSettings::new(
                args.config.0,
                parsed_overrides,
                args.bldg_id,
                None,
            ),
            zone_manifest: args.zone_manifest,
        }))
    }

    pub fn to_dwelling_config(&self) -> PyResult<DwellingConfig> {
        Ok(self.0.clone())
    }
}

/// The constructor's detached-section inputs: every input argument in its
/// handle-or-source form (Send: no Python object inside), the generated
/// schedule's span from the sim config. The detached section parses the
/// sources and assembles the builder's inputs from them.
pub(crate) struct ConstructorInputs {
    pub hpxml: crate::py_inputs::HpxmlArg,
    pub schedule: Option<crate::py_inputs::ScheduleArg>,
    pub weather: crate::py_inputs::WeatherArg,
    pub defaults: crate::py_inputs::DefaultsArg,
    pub zone_manifest: Option<hares_input::InputSource>,
    pub generation: Option<hares_input::ScheduleGeneration>,
}

/// The one dwelling-constructor resolution the Python-facing constructors
/// share, part one (the GIL held): the config's validation and the
/// sources' record forms, plus the Send form the constructor's detached
/// section assembles. A schedule source absent generates from the
/// defaults handle's profiles over the settings' span.
///
/// # Errors
///
/// The config's own errors: a removed keyword, or an override that is not
/// a JSON object.
pub(crate) fn resolve_args(
    args: DwellingConfigArgs<'_>,
) -> PyResult<(DwellingConfig, ConstructorInputs)> {
    let generation = hares_input::ScheduleGeneration {
        start: args.config.0.start_time,
        duration: args.config.0.duration,
        interval: std::time::Duration::from_secs(
            args.config
                .0
                .time_res
                .num_seconds()
                .clamp(1, i64::from(u32::MAX)) as u64,
        ),
    };
    let detached = ConstructorInputs {
        hpxml: args.hpxml.clone(),
        schedule: args.schedule.clone(),
        weather: args.weather.clone(),
        defaults: args.defaults.clone(),
        zone_manifest: args.zone_manifest.clone(),
        generation: Some(generation),
    };
    let config = PyDwellingConfig::from_args(args)?.0;
    Ok((config, detached))
}

#[cfg(test)]
mod tests {
    use pyo3::prelude::*;
    use pyo3::types::PyDict;
    use pyo3::types::PyDictMethods;

    use super::PySimulationConfig;
    use super::PySiteLocationOverride;
    use super::PyWarmupArg;
    use super::WholeSeconds;
    use hares_core::Dwelling;
    use hares_input::SimulationConfig;

    /// The Python constructor with only the two required keywords: the same
    /// logical configuration the TOML string carries.
    fn required_only(start_time: &str, duration: i64) -> PyResult<SimulationConfig> {
        let cfg = PySimulationConfig::new(
            start_time,
            WholeSeconds(duration),
            WholeSeconds(hares_input::DEFAULT_TIME_RES_SECS),
            None,
            false,
            false,
            hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
            None,
            None,
            hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            0,
            None,
            "on",
            None,
            "hpxml",
            None,
            hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            None,
            crate::py_config::PyWarmupArg::Absent,
            "hour24",
            "typical",
            None,
            false,
            hares_input::PhysicsProfile::DEFAULT_LABEL,
            None,
        )?;
        Ok(cfg.0)
    }

    /// The differential test: the same logical configuration through the
    /// Python constructor and `from_toml` resolves field for field equal,
    /// defaults included.
    #[test]
    fn python_and_toml_defaults_come_from_one_table() {
        Python::attach(|_py| {
            let py_cfg =
                required_only("2024-01-01T00:00:00Z", 3600).expect("the python constructor builds");
            let toml_cfg = SimulationConfig::from_toml(
                "\nstart_time = \"2024-01-01T00:00:00Z\"\nduration = 3600\n",
            )
            .expect("from_toml");
            assert_eq!(
                py_cfg, toml_cfg,
                "the same logical configuration through the Python constructor and the \
                 TOML path must resolve field for field equal"
            );
        });
    }

    /// A keyword in `unexpected` is looked up in the `SimulationConfig` and
    /// `PythonKeyword` scopes and raises the removed-key message; any other
    /// is a `TypeError` naming it, as Python's own is.
    #[test]
    fn python_removed_keyword_names_replacement() {
        Python::attach(|py| {
            for (key, replacement) in [
                ("latitude", "site_location"),
                ("longitude", "site_location"),
                ("elevation_m", "site_location"),
                ("utc_offset_h", "site_location"),
                ("output_to_parquet", "reports"),
                ("write_output", "reports"),
                ("output_format", "reports"),
                ("output_path", "reports"),
                ("output_verbosity", "reports"),
                ("retain_batches", "reports"),
                ("rotation", "reports"),
                ("duration_s", "duration"),
                ("time_res_s", "time_res"),
            ] {
                let dict = PyDict::new(py);
                dict.set_item(key, 1.0).expect("set item");
                let err = PySimulationConfig::new(
                    "2024-01-01T00:00:00Z",
                    WholeSeconds(3600),
                    WholeSeconds(hares_input::DEFAULT_TIME_RES_SECS),
                    None,
                    false,
                    false,
                    hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
                    None,
                    None,
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                    hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                    0,
                    None,
                    "on",
                    None,
                    "hpxml",
                    None,
                    hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                    None,
                    PyWarmupArg::Absent,
                    "hour24",
                    "typical",
                    None,
                    false,
                    hares_input::PhysicsProfile::DEFAULT_LABEL,
                    Some(&dict),
                )
                .expect_err("a removed keyword is an error");
                let message = err.to_string();
                assert!(
                    message.contains(key) && message.contains(replacement),
                    "the error names {key} and its replacement {replacement}, got: {message}"
                );
                assert!(
                    err.is_instance_of::<pyo3::exceptions::PyTypeError>(py),
                    "the removed keyword is a TypeError, like Python's own"
                );
            }
            let dict = PyDict::new(py);
            dict.set_item("not_a_real_keyword", 1.0).expect("set item");
            let err = PySimulationConfig::new(
                "2024-01-01T00:00:00Z",
                WholeSeconds(3600),
                WholeSeconds(hares_input::DEFAULT_TIME_RES_SECS),
                None,
                false,
                false,
                hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
                None,
                None,
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                0,
                None,
                "on",
                None,
                "hpxml",
                None,
                hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                None,
                PyWarmupArg::Absent,
                "hour24",
                "typical",
                None,
                false,
                hares_input::PhysicsProfile::DEFAULT_LABEL,
                Some(&dict),
            )
            .expect_err("an unknown keyword is an error");
            assert!(
                err.to_string().contains("not_a_real_keyword"),
                "the error names the keyword, as Python's own does, got: {err}"
            );
        });
    }

    /// The same removed key gives the same message from the synthetic
    /// TOML's [simulation] table and from the Python keyword surface.
    #[test]
    fn removed_key_messages_equal_across_toml_and_python() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("duration_s", 3600).expect("set item");
            let py_err = PySimulationConfig::new(
                "2024-01-01T00:00:00Z",
                WholeSeconds(3600),
                WholeSeconds(hares_input::DEFAULT_TIME_RES_SECS),
                None,
                false,
                false,
                hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
                None,
                None,
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                0,
                None,
                "on",
                None,
                "hpxml",
                None,
                hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                None,
                PyWarmupArg::Absent,
                "hour24",
                "typical",
                None,
                false,
                hares_input::PhysicsProfile::DEFAULT_LABEL,
                Some(&dict),
            )
            .expect_err("duration_s is a removed keyword");
            let toml_err = {
                let dir = tempfile::tempdir().expect("temp dir");
                let path = dir.path().join("removed_key.toml");
                std::fs::write(
                    &path,
                    "building_id = 1\n\n[simulation]\nstart_time = \"2024-01-01T00:00:00Z\"\n\
                     time_res = 60\nduration = 3600\nduration_s = 3600\n",
                )
                .expect("write temp TOML");
                let Err(err) = Dwelling::from_toml_config(&path) else {
                    panic!("duration_s is a removed [simulation] key");
                };
                err.to_string()
            };
            // Each surface prefixes its own exception class; the removed-key
            // message both raise is the one string the table carries.
            let canonical = hares_input::removed_key_message(
                hares_input::KeyScope::SimulationConfig,
                "duration_s",
            )
            .expect("duration_s is a removed key of the simulation config");
            assert!(
                py_err.to_string().contains(&canonical) && toml_err.contains(&canonical),
                "one removed key, one message, on both surfaces; python gives \
                 {py_err}, the synthetic [simulation] table gives {toml_err}"
            );
        });
    }
    /// `SiteLocationOverride(latitude_deg=95.0)` raises the message
    /// `validate()` runs, and the pyclass round-trips its fields.
    #[test]
    fn site_location_override_constructor_validates() {
        Python::attach(|_py| {
            let site = PySiteLocationOverride::new(Some(40.0), None, None, None)
                .expect("a valid override constructs");
            assert_eq!(site.0.latitude_deg, Some(40.0));
            let err = PySiteLocationOverride::new(Some(95.0), None, None, None)
                .expect_err("an out-of-range latitude is a ValueError");
            assert!(
                err.to_string().contains("latitude") && err.to_string().contains("[-90, 90]"),
                "the message names the field and its range, got: {err}"
            );
        });
    }
}
