//! The resolution behind `SteppableFleet.from_hpxml_batch`: one batch of
//! HPXML documents into one shared defaults handle, one simulation span and
//! parallel per-home preparation for [`SteppableFleet::try_from_prepared`].
//!
//! Nothing here builds a second fleet or duplicates the ZIP engine: the
//! voltage toggle rewrites the defaults tree's effective ZIP rows through
//! `hares-input`'s public seam, every per-home source parses once through
//! the batch's shared cache, a shared undiversified default schedule is
//! generated at most once per batch when any home omits a schedule, and an
//! already-parsed handle is used as parsed, so the constructor never re-reads
//! a file a caller handed over as a handle.

use std::collections::BTreeMap;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyAnyMethods, PyDict, PyString};

use hares_core::DwellingSettings;
use hares_fleet::{
    DwellingBuildError, FleetError, MemoryBudget, PreparedDwelling, SteppableFleet,
    SteppableFleetOptions,
};
use hares_input::{
    ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedInputsCache, ParsedSchedule, ParsedWeather,
    SimulationConfig, ZipOverride,
};
use hares_types::HaresError;

use crate::py_config::{MAX_CHRONO_SECONDS, PySimulationConfig};
use crate::py_inputs::{
    DefaultsArg, HpxmlArg, PyParsedSchedule, PyParsedWeather, ScheduleArg, WeatherArg,
    defaults_arg_or_packaged, hpxml_arg, schedule_arg, weather_arg,
};

/// The default timestep a batch constructor without an explicit
/// `dt_seconds` runs at, seconds.
const DEFAULT_BATCH_DT_SECONDS: f64 = 900.0;

/// The fully resolved constructor arguments: owned, `Send` handle-or-source
/// arguments the detached construction turns into prepared homes.
pub(crate) struct BatchInputs {
    hpxml: Vec<HpxmlArg>,
    weather: Vec<WeatherArg>,
    schedule: Vec<Option<ScheduleArg>>,
    defaults: DefaultsArg,
    sim_config: SimulationConfig,
    bldg_ids: Vec<i64>,
    overrides: Vec<Option<serde_json::Value>>,
}

/// Resolve every Python argument into the batch's owned handle-or-source
/// arguments. Validation is at this boundary and fails closed: an empty
/// batch, a per-home sequence of the wrong length, a mutually exclusive
/// simulation span, and an invalid timestep all raise `ValueError` naming the
/// argument before any input is parsed or any dwelling is built.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_batch_inputs(
    hpxml_paths: &Bound<'_, PyAny>,
    weather_paths: &Bound<'_, PyAny>,
    start_time: Option<&str>,
    duration: Option<crate::py_config::WholeSeconds>,
    dt_seconds: Option<f64>,
    config: Option<PySimulationConfig>,
    schedule_paths: Option<&Bound<'_, PyAny>>,
    defaults: Option<&Bound<'_, PyAny>>,
    bldg_ids: Option<&Bound<'_, PyAny>>,
    overrides: Option<&Bound<'_, PyAny>>,
) -> PyResult<BatchInputs> {
    let hpxml = resolve_hpxml(hpxml_paths)?;
    let homes = hpxml.len();
    let weather = resolve_weather(weather_paths, homes)?;
    let schedule = resolve_schedule(schedule_paths, homes)?;
    let bldg_ids = resolve_bldg_ids(bldg_ids, homes)?;
    let overrides = resolve_overrides(overrides, homes)?;
    let sim_config = resolve_sim_config(start_time, duration, dt_seconds, config)?;
    let defaults = defaults_arg_or_packaged(hpxml_paths.py(), defaults)?;

    Ok(BatchInputs {
        hpxml,
        weather,
        schedule,
        defaults,
        sim_config,
        bldg_ids,
        overrides,
    })
}

/// A batch construction failure before Python classification: an input
/// resolution error carrying its display text, or a fleet construction error
/// whose variant decides the Python class and structured attributes.
enum BatchBuildError {
    Message(String),
    Fleet(FleetError),
}

impl From<HaresError> for BatchBuildError {
    fn from(err: HaresError) -> Self {
        Self::Message(err.to_string())
    }
}

/// One zipped home's inputs passed into [`SteppableFleet::try_from_prepared`].
struct BatchHomeInput {
    hpxml: HpxmlArg,
    weather: WeatherArg,
    schedule: Option<ScheduleArg>,
    bldg_id: i64,
    overrides: Option<serde_json::Value>,
}

/// Build the fleet from the resolved inputs, with the GIL released: the
/// shared defaults tree (when the voltage toggle rewrites it), at-most-once
/// undiversified default schedule generation, and parallel per-home
/// preparation and construction on the step pool.
pub(crate) fn build_fleet(
    py: Python<'_>,
    inputs: BatchInputs,
    enable_zip_voltage: bool,
    n_threads: usize,
    memory_budget: Option<MemoryBudget>,
) -> PyResult<(SteppableFleet, Vec<DwellingBuildError>)> {
    let built =
        crate::py_dwelling::construct_detached(py, move || -> Result<_, BatchBuildError> {
            let BatchInputs {
                hpxml,
                weather,
                schedule,
                defaults,
                sim_config,
                bldg_ids,
                overrides,
            } = inputs;
            let needs_generated_schedule = schedule.iter().any(Option::is_none);
            let homes: Vec<BatchHomeInput> = hpxml
                .into_iter()
                .zip(weather)
                .zip(schedule)
                .zip(bldg_ids)
                .zip(overrides)
                .map(
                    |((((hpxml, weather), schedule), bldg_id), overrides)| BatchHomeInput {
                        hpxml,
                        weather,
                        schedule,
                        bldg_id,
                        overrides,
                    },
                )
                .collect();
            if let Some(budget) = memory_budget {
                hares_fleet::fleet::admit_roster_before_io_without_shared(
                    budget,
                    homes.len(),
                    |index| homes[index].bldg_id,
                )
                .map_err(BatchBuildError::Fleet)?;
            }

            let cache = ParsedInputsCache::new();
            let defaults = resolve_defaults(defaults, enable_zip_voltage, &cache)
                .map_err(|err| BatchBuildError::Message(err.to_string()))?;
            let shared_generated: Option<Result<Arc<ParsedSchedule>, HaresError>> =
                needs_generated_schedule.then(|| {
                    let settings = DwellingSettings::new(sim_config.clone(), None, 0, None);
                    let generation = settings.schedule_generation()?;
                    ParsedSchedule::generate(
                        generation.start,
                        generation.duration,
                        generation.interval,
                        &defaults.profiles(),
                    )
                    .map(Arc::new)
                });

            let mut options = SteppableFleetOptions::new().with_threads(n_threads);
            if let Some(budget) = memory_budget {
                options = options.with_memory_budget(budget);
            }
            SteppableFleet::try_from_prepared_with_options_and_shared_cache(
                &homes,
                options,
                |home| home.bldg_id,
                |home| {
                    let settings = DwellingSettings::new(
                        sim_config.clone(),
                        home.overrides.clone(),
                        home.bldg_id,
                        None,
                    );
                    let weather = weather_handle(&home.weather, &cache)?;
                    let hpxml = hpxml_handle(&home.hpxml, &cache)?;
                    let schedule = match &home.schedule {
                        Some(schedule) => schedule_handle(schedule, &weather, &cache)?,
                        None => match shared_generated.as_ref() {
                            Some(Ok(generated)) => Arc::clone(generated),
                            Some(Err(err)) => return Err(err.clone()),
                            None => unreachable!(
                                "shared_generated is populated whenever any home omits a schedule"
                            ),
                        },
                    };
                    let inputs = ParsedInputs::from_handles(
                        hpxml,
                        Some(schedule),
                        weather,
                        Arc::clone(&defaults),
                        None,
                    )?;
                    Ok(PreparedDwelling { inputs, settings })
                },
                Some(&cache),
            )
            .map_err(BatchBuildError::Fleet)
        });
    match built {
        Ok(fleet) => Ok(fleet),
        Err(BatchBuildError::Message(message)) => Err(PyValueError::new_err(message)),
        Err(BatchBuildError::Fleet(err)) => Err(crate::py_fleet::steppable_error_to_py_err(err)),
    }
}

/// One home's HPXML handle: a parsed handle is shared as is, a path parses
/// once per unique path across the batch.
fn hpxml_handle(arg: &HpxmlArg, cache: &ParsedInputsCache) -> Result<Arc<ParsedHpxml>, HaresError> {
    match arg {
        HpxmlArg::Parsed(handle) => Ok(Arc::clone(handle)),
        HpxmlArg::Source(source) => cache.parsed_hpxml(source),
    }
}

/// One home's weather handle: a parsed handle is shared as is, a path parses
/// once per unique file across the batch.
fn weather_handle(
    arg: &WeatherArg,
    cache: &ParsedInputsCache,
) -> Result<Arc<ParsedWeather>, HaresError> {
    match arg {
        WeatherArg::Parsed(handle) => Ok(Arc::clone(handle)),
        WeatherArg::Source(source) => cache.parsed_weather(source),
    }
}

/// One home's schedule handle: a parsed handle is shared as is (a generated
/// schedule's own series included), a path parses once per unique file
/// against the home's weather meta.
fn schedule_handle(
    arg: &ScheduleArg,
    weather: &ParsedWeather,
    cache: &ParsedInputsCache,
) -> Result<Arc<ParsedSchedule>, HaresError> {
    match arg {
        ScheduleArg::Parsed(handle) => Ok(Arc::clone(handle)),
        ScheduleArg::Source(source) => cache.parsed_schedule(source, weather),
    }
}

/// The defaults handle every home builds from. With voltage dependence
/// enabled it is the caller's tree as given. With it disabled the tree's
/// effective ZIP table is rewritten to constant active/reactive power
/// across every class it resolves, including a custom row the tree carries:
/// the override travels `with_zip_overrides`' generated-replacement
/// provenance path, so the run records and replays the same table it built.
fn resolve_defaults(
    defaults: DefaultsArg,
    enable_zip_voltage: bool,
    cache: &ParsedInputsCache,
) -> Result<Arc<ParsedDefaults>, HaresError> {
    let parsed = match defaults {
        DefaultsArg::Parsed(handle) => handle,
        DefaultsArg::Source(source) => cache.parsed_defaults(&source)?,
    };
    if enable_zip_voltage {
        return Ok(parsed);
    }
    let overrides: BTreeMap<String, ZipOverride> = parsed
        .effective_zip_classes()
        .into_iter()
        .map(|class| (class, constant_power_override()))
        .collect();
    let disabled = parsed.with_zip_overrides(&overrides)?;
    Ok(Arc::new(disabled))
}

/// Constant active and reactive power: the real and reactive polynomials
/// are both `(0, 0, 1)`. The power factor is left at the class's own value,
/// so the reactive/active ratio stays physical while neither side responds
/// to voltage.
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

/// The HPXML documents, in fleet order. A single string is refused rather
/// than iterated as characters, and an empty batch names the argument.
fn resolve_hpxml(hpxml_paths: &Bound<'_, PyAny>) -> PyResult<Vec<HpxmlArg>> {
    let items = sequence_items("hpxml_paths", hpxml_paths)?;
    if items.is_empty() {
        return Err(PyValueError::new_err(
            "hpxml_paths must name at least one HPXML document",
        ));
    }
    items.iter().map(hpxml_arg).collect()
}

/// The weather inputs: one path or handle broadcasts over every home, a
/// sequence supplies one per home and must match the batch length.
fn resolve_weather(weather_paths: &Bound<'_, PyAny>, homes: usize) -> PyResult<Vec<WeatherArg>> {
    if is_path_string(weather_paths) || is_parsed_weather(weather_paths) {
        let arg = weather_arg(weather_paths)?;
        return Ok(vec![arg; homes]);
    }
    let items = sequence_items("weather_paths", weather_paths)?;
    check_per_home_length("weather_paths", items.len(), homes)?;
    items.iter().map(weather_arg).collect()
}

/// The schedule inputs: absent for every home (a generated schedule), one
/// path or handle broadcast over every home, or one entry per home. A
/// sequence entry may be `None` for a generated schedule on that home.
fn resolve_schedule(
    schedule_paths: Option<&Bound<'_, PyAny>>,
    homes: usize,
) -> PyResult<Vec<Option<ScheduleArg>>> {
    let Some(obj) = schedule_paths else {
        return Ok(vec![None; homes]);
    };
    if is_path_string(obj) || is_parsed_schedule(obj) {
        let arg = schedule_arg(obj)?;
        return Ok(vec![arg; homes]);
    }
    let items = sequence_items("schedule_paths", obj)?;
    check_per_home_length("schedule_paths", items.len(), homes)?;
    items.iter().map(schedule_arg).collect()
}

/// The per-home building ids; absent means the document's zero-based
/// position, so a batch's homes are distinct by default.
fn resolve_bldg_ids(bldg_ids: Option<&Bound<'_, PyAny>>, homes: usize) -> PyResult<Vec<i64>> {
    let Some(obj) = bldg_ids else {
        return Ok((0..homes as i64).collect());
    };
    let items = sequence_items("bldg_ids", obj)?;
    check_per_home_length("bldg_ids", items.len(), homes)?;
    items
        .iter()
        .map(|item| {
            item.extract::<i64>()
                .map_err(|_| PyValueError::new_err("bldg_ids must be a sequence of integers"))
        })
        .collect()
}

/// The per-home override objects; absent for every home, otherwise one
/// entry per home (each a dict or `None`).
fn resolve_overrides(
    overrides: Option<&Bound<'_, PyAny>>,
    homes: usize,
) -> PyResult<Vec<Option<serde_json::Value>>> {
    let Some(obj) = overrides else {
        return Ok(vec![None; homes]);
    };
    let items = sequence_items("overrides", obj)?;
    check_per_home_length("overrides", items.len(), homes)?;
    items
        .iter()
        .map(|item| {
            if item.is_none() {
                return Ok(None);
            }
            let dict = item.cast::<PyDict>().map_err(|_| {
                PyValueError::new_err("overrides must be a sequence of dicts or None")
            })?;
            crate::py_config::parse_overrides(Some(dict))
        })
        .collect()
}

/// The span keyword contract. With a `SimulationConfig`, the span keywords
/// are mutually exclusive (the config's own `time_res`, start and duration
/// are used verbatim). Without one, both `start_time` and `duration` are
/// required and `dt_seconds` sets `time_res`, defaulting to 900 s. The
/// config is built through the same serde table `SimulationConfig::from_toml`
/// fills, so every omitted field takes the documented default.
fn resolve_sim_config(
    start_time: Option<&str>,
    duration: Option<crate::py_config::WholeSeconds>,
    dt_seconds: Option<f64>,
    config: Option<PySimulationConfig>,
) -> PyResult<SimulationConfig> {
    if let Some(config) = config {
        let conflicting: Vec<&str> = [
            ("start_time", start_time.is_some()),
            ("duration", duration.is_some()),
            ("dt_seconds", dt_seconds.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, supplied)| supplied.then_some(name))
        .collect();
        if !conflicting.is_empty() {
            return Err(PyValueError::new_err(format!(
                "config already carries the simulation span: do not pass {} alongside config",
                conflicting.join(", ")
            )));
        }
        return Ok(config.0);
    }
    let start_time = start_time.ok_or_else(|| {
        PyValueError::new_err(
            "start_time is required when config is None; pass a SimulationConfig to set the span",
        )
    })?;
    let duration = duration.ok_or_else(|| {
        PyValueError::new_err(
            "duration is required when config is None; pass a SimulationConfig to set the span",
        )
    })?;
    if duration.0 <= 0 {
        return Err(PyValueError::new_err(format!(
            "duration must be positive, got {}",
            duration.0
        )));
    }
    if duration.0 > MAX_CHRONO_SECONDS {
        return Err(PyValueError::new_err(format!(
            "duration is outside the seconds range a chrono Duration carries: {}",
            duration.0
        )));
    }
    let time_res = time_res_seconds(dt_seconds)?;
    let start = crate::utils::parse_datetime_str(start_time)?;

    let mut span = serde_json::Map::new();
    span.insert(
        "start_time".to_string(),
        serde_json::Value::String(start.to_rfc3339()),
    );
    span.insert("duration".to_string(), serde_json::Value::from(duration.0));
    span.insert("time_res".to_string(), serde_json::Value::from(time_res));
    let config: SimulationConfig = serde_json::from_value(serde_json::Value::Object(span))
        .map_err(|err| PyValueError::new_err(format!("invalid simulation span: {err}")))?;
    config
        .validate()
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(config)
}

/// The timestep in whole seconds: finite, positive, and integral. A
/// fractional timestep is refused rather than silently truncated, because
/// the schedule and weather grids would shift under the caller's intent.
fn time_res_seconds(dt_seconds: Option<f64>) -> PyResult<i64> {
    let seconds = dt_seconds.unwrap_or(DEFAULT_BATCH_DT_SECONDS);
    if !seconds.is_finite() {
        return Err(PyValueError::new_err(format!(
            "dt_seconds must be finite, got {seconds}"
        )));
    }
    if seconds <= 0.0 {
        return Err(PyValueError::new_err(format!(
            "dt_seconds must be positive, got {seconds}"
        )));
    }
    if seconds.fract() != 0.0 {
        return Err(PyValueError::new_err(format!(
            "dt_seconds must be a whole number of seconds, got {seconds}"
        )));
    }
    if seconds > MAX_CHRONO_SECONDS as f64 {
        return Err(PyValueError::new_err(format!(
            "dt_seconds is outside the seconds range a chrono Duration carries: {seconds}"
        )));
    }
    Ok(seconds as i64)
}

/// A Python sequence's items. A string is refused explicitly: Python treats
/// it as a sequence, so iterating it would pass each character on as a path
/// and bury the caller's real mistake.
fn sequence_items<'py>(name: &str, obj: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    if obj.is_instance_of::<PyString>() {
        return Err(PyValueError::new_err(format!(
            "{name} must be a sequence, not a single string"
        )));
    }
    obj.extract::<Vec<Bound<'py, PyAny>>>()
        .map_err(|_| PyValueError::new_err(format!("{name} must be a sequence")))
}

fn check_per_home_length(name: &str, got: usize, homes: usize) -> PyResult<()> {
    if got == homes {
        return Ok(());
    }
    Err(PyValueError::new_err(format!(
        "{name} has {got} entries; expected one per HPXML document ({homes})"
    )))
}

fn is_path_string(obj: &Bound<'_, PyAny>) -> bool {
    obj.is_instance_of::<PyString>()
}

fn is_parsed_weather(obj: &Bound<'_, PyAny>) -> bool {
    obj.extract::<PyRef<'_, PyParsedWeather>>().is_ok()
        || obj
            .extract::<PyRef<'_, crate::py_external_weather::PyExternalWeatherConfig>>()
            .is_ok()
}

fn is_parsed_schedule(obj: &Bound<'_, PyAny>) -> bool {
    obj.extract::<PyRef<'_, PyParsedSchedule>>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::time_res_seconds;

    /// The timestep contract at the boundary: finite, positive and whole
    /// seconds are accepted; every other value is a `ValueError`.
    #[test]
    fn time_res_seconds_accepts_only_positive_whole_seconds() {
        assert_eq!(time_res_seconds(None).expect("the default is 900 s"), 900);
        assert_eq!(time_res_seconds(Some(300.0)).expect("whole seconds"), 300);
        for rejected in [f64::NAN, f64::INFINITY, 0.0, -60.0, 60.5] {
            assert!(
                time_res_seconds(Some(rejected)).is_err(),
                "dt_seconds {rejected} must be refused"
            );
        }
    }

    /// The constant-power row the toggle applies: real and reactive
    /// polynomials both `(0, 0, 1)`, with the class's power factor kept.
    #[test]
    fn constant_power_override_is_voltage_independent() {
        let row = super::constant_power_override().apply_to(
            hares_physics::zip::zip_defaults_for_class("Air Conditioner").expect("canonical row"),
        );
        assert_eq!(
            (row.zp, row.ip, row.pp, row.zq, row.iq, row.pq),
            (0.0, 0.0, 1.0, 0.0, 0.0, 1.0)
        );
        let (nominal_w, nominal_var) = row.apply(1000.0, 1.0);
        for voltage in [0.95, 1.05] {
            let (real_w, reactive_var) = row.apply(1000.0, voltage);
            assert_eq!(real_w, nominal_w, "active power at {voltage} pu");
            assert_eq!(reactive_var, nominal_var, "reactive power at {voltage} pu");
        }
    }
}
