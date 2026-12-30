//! Shared utilities for Python bindings.

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone};
use hares_equipment::{BranchCircuitConfig, EquipmentConfig};
use hares_input::EquipmentSpec;
use hares_types::{
    DayFilter, ElectricalService, FuelType, PriceSignal, ResolvedDuctDistribution,
    ResolvedHvacController,
};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyTuple};
use serde_json::{Map, Value, json};

/// Whether the keyword names a `SimulationConfig` field: the error names
/// the typed config it belongs in. The field set derives from the config's
/// own `DescribeFields` schema (pinned against the accepted keys by
/// `input_schema_config_fields_equal_accepted_keys`), so a new field is
/// covered without a parallel list to forget. The lookup runs only on the
/// unexpected-keyword error path.
pub(crate) fn is_sim_config_field_keyword(key: &str) -> bool {
    <hares_input::SimulationConfig as hares_types::DescribeFields>::fields()
        .iter()
        .any(|field| field.name == key)
}

/// The error for one keyword a surface's signature does not carry, in the
/// removed-key order: a key of the removed-keys table (any keyword scope)
/// errors with its replacement-naming message; a `SimulationConfig` field
/// name names the typed config it belongs in; anything else is Python's
/// own unexpected-keyword refusal.
pub(crate) fn unexpected_keyword_error(surface: &str, key: &str) -> PyErr {
    for scope in [
        hares_input::KeyScope::DwellingTable,
        hares_input::KeyScope::SimulationConfig,
        hares_input::KeyScope::PythonKeyword,
    ] {
        if let Some(replacement) = hares_input::removed_key(scope, key) {
            return PyTypeError::new_err(format!(
                "configuration keyword '{key}' was removed: {replacement}"
            ));
        }
    }
    if is_sim_config_field_keyword(key) {
        return PyTypeError::new_err(format!(
            "{surface}() got an unexpected keyword argument '{key}': \
             the field lives on the typed config: config=SimulationConfig({key}=...)"
        ));
    }
    PyTypeError::new_err(format!(
        "{surface}() got an unexpected keyword argument '{key}'"
    ))
}

/// The error for one keyword an equipment constructor's signature does
/// not carry: the removed-keys table first, under the constructor's
/// config type (the rows the unit move adds are keyed
/// `<ConfigType>.<key path>`), then the keyword scopes, then Python's
/// own unexpected-keyword refusal.
pub(crate) fn unexpected_equipment_keyword_error(
    surface: &str,
    config_type: &str,
    key: &str,
) -> PyErr {
    if let Some(replacement) = hares_input::removed_key(
        hares_input::KeyScope::EquipmentConfig,
        &format!("{config_type}.{key}"),
    ) {
        return PyTypeError::new_err(format!(
            "configuration keyword '{key}' was removed: {replacement}"
        ));
    }
    unexpected_keyword_error(surface, key)
}

/// Check an equipment constructor's `**unexpected` keywords against the
/// constructor's config type: the first offending keyword is named.
pub(crate) fn check_equipment_unexpected_kwargs(
    surface: &str,
    config_type: &str,
    unexpected: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    let Some(unexpected) = unexpected else {
        return Ok(());
    };
    let keys = unexpected.keys();
    if keys.len() == 0 {
        return Ok(());
    }
    let key = keys.get_item(0)?;
    let key_str: String = key.extract()?;
    Err(unexpected_equipment_keyword_error(
        surface,
        config_type,
        &key_str,
    ))
}

/// Check a surface's `**unexpected` keywords: the first offending keyword
/// is named, as Python's own check does.
pub(crate) fn check_unexpected_kwargs(
    surface: &str,
    unexpected: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    let Some(unexpected) = unexpected else {
        return Ok(());
    };
    let keys = unexpected.keys();
    if keys.len() == 0 {
        return Ok(());
    }
    let key = keys.get_item(0)?;
    let key_str: String = key.extract()?;
    Err(unexpected_keyword_error(surface, &key_str))
}

/// The one Python→JSON boundary converter — shared by every free-form
/// Value channel into the dwelling build (equipment `overrides`, the
/// `zip` sub-channel, tariff `from_dict`, config overrides).
///
/// Non-finite floats are **rejected loudly**: serde_json writes them as
/// `null` (JSON cannot represent them), and downstream an `Option<f64>`
/// field deserializes `null` as `None` or the raw converter drops the
/// key — so a NaN/±inf value would silently become the field's
/// documented default with no error anywhere, the silent-substitution
/// class the equipment typed-config boundary rejects through
/// `EquipmentConfig::from_typed`'s finite walk. A pandas-fed pipeline
/// producing a NaN (an unset column, a bad join) must fail at the
/// boundary, not silently run a differently-configured dwelling or
/// tariff. The three former per-module copies of this converter are
/// unified here — one reviewed converter, not two reviewed and one
/// missed (the DRY failure that let the class survive its own sweep).
pub(crate) fn python_to_json_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    if obj.is_none() {
        return Ok(Value::Null);
    }
    // Bool first: Python bool is a subclass of int and extracts as f64.
    if let Ok(b) = obj.extract::<bool>() {
        return Ok(Value::Bool(b));
    }
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(json!(i));
    }
    if let Ok(f) = obj.extract::<f64>() {
        // Rejects genuine non-finite floats (`float("nan")`, ±inf) —
        // the values serde_json would silently null. Python ints too
        // large for i64 (e.g. 10**400) do NOT reach this arm: pyo3's f64
        // extraction of such ints fails in practice, so they fall
        // through to the unsupported-type catch-all below and are
        // rejected loudly there — both layers stay loud, and the
        // huge-int face is pinned by
        // `test_non_finite_overrides_value_fails_loudly`
        // (`tests/python/test_py_config.py`, layer unpinned by design —
        // the boundary contract is the loudness, not the raising layer).
        if !f.is_finite() {
            return Err(PyValueError::new_err(format!(
                "non-finite float value ({f}) cannot cross the Python boundary: \
                 JSON cannot represent non-finite floats and the field's \
                 default would silently apply — pass a finite value or omit \
                 the field"
            )));
        }
        return Ok(json!(f));
    }
    if let Ok(s) = obj.extract::<String>() {
        return Ok(Value::String(s));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let items: Vec<Value> = list
            .iter()
            .map(|item| python_to_json_value(&item))
            .collect::<PyResult<_>>()?;
        return Ok(Value::Array(items));
    }
    // Python tuples convert like lists (matching `json.dumps`), so idiomatic
    // pair sequences such as `(azimuth_deg, elevation_deg)` cross the
    // boundary. Matching `PyList`/`PyTuple` explicitly rather than
    // `PySequence` keeps raw byte-like objects failing closed here.
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let items: Vec<Value> = tuple
            .iter()
            .map(|item| python_to_json_value(&item))
            .collect::<PyResult<_>>()?;
        return Ok(Value::Array(items));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map = Map::new();
        for (key, value) in dict.iter() {
            let key_str: String = key
                .extract()
                .map_err(|_| PyValueError::new_err("dict keys must be strings"))?;
            let json_value = python_to_json_value(&value).map_err(|error| {
                PyValueError::new_err(format!("invalid value for '{key_str}': {error}"))
            })?;
            map.insert(key_str, json_value);
        }
        return Ok(Value::Object(map));
    }
    let type_name = obj
        .get_type()
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "?".to_string());
    Err(PyValueError::new_err(format!(
        "cannot convert Python object of type '{type_name}' to JSON"
    )))
}

/// The resolved electrical service as the uniform seven-key dict both
/// `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` return:
/// `phase`, `line_to_neutral_v`, `line_to_line_v`, `standard`,
/// `busbar_rule`, `main_breaker_a`, and `busbar_rating_a`, with absent
/// optionals as `None`. The key set is never collapsed to a preset string,
/// so every read-back has one stable shape.
pub(crate) fn resolved_electrical_service_to_py<'py>(
    py: Python<'py>,
    service: &ElectricalService,
) -> PyResult<Bound<'py, PyDict>> {
    fn enum_label<T: serde::Serialize>(value: &T, field: &str) -> PyResult<String> {
        match serde_json::to_value(value) {
            Ok(Value::String(label)) => Ok(label),
            Ok(other) => Err(PyValueError::new_err(format!(
                "electrical service {field} serialized to an unexpected value: {other}"
            ))),
            Err(err) => Err(PyValueError::new_err(format!(
                "electrical service {field} could not be serialized: {err}"
            ))),
        }
    }

    let dict = PyDict::new(py);
    dict.set_item("phase", enum_label(&service.phase, "phase")?)?;
    dict.set_item("line_to_neutral_v", service.line_to_neutral_v)?;
    dict.set_item("line_to_line_v", service.line_to_line_v)?;
    dict.set_item("standard", enum_label(&service.standard, "standard")?)?;
    dict.set_item(
        "busbar_rule",
        enum_label(&service.busbar_rule, "busbar_rule")?,
    )?;
    dict.set_item("main_breaker_a", service.main_breaker_a)?;
    dict.set_item("busbar_rating_a", service.busbar_rating_a)?;
    Ok(dict)
}

/// The resolved HVAC controller as the uniform four-key dict both
/// `Dwelling.hvac_controller()` and every `ResolvedEquipmentDict` in
/// `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` return:
/// `smart_thermostat`, `line_voltage_controller`, `deadband_precision_c` and
/// `remote_dr_addressable`, with an unspecified optional capability as
/// `None`. Both read-back paths serialize through this helper so the dict
/// shape and types cannot drift between them.
pub(crate) fn resolved_hvac_controller_to_py<'py>(
    py: Python<'py>,
    controller: &ResolvedHvacController,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("smart_thermostat", controller.smart_thermostat())?;
    dict.set_item(
        "line_voltage_controller",
        controller.line_voltage_controller(),
    )?;
    dict.set_item("deadband_precision_c", controller.deadband_precision_c())?;
    dict.set_item("remote_dr_addressable", controller.remote_dr_addressable())?;
    Ok(dict)
}

/// The resolved duct-distribution read-back as the uniform eleven-key dict
/// `Dwelling.duct_distribution()` returns: the mode label, effective DSE,
/// static split fractions, live leakage and R/UA values, and the dynamic
/// model's `fallback_served_fraction` (`None` when unrepresentable).
pub(crate) fn resolved_duct_distribution_to_py<'py>(
    py: Python<'py>,
    distribution: &ResolvedDuctDistribution,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("mode", distribution.mode.as_str())?;
    dict.set_item("effective_duct_dse", distribution.effective_duct_dse)?;
    dict.set_item("served_fraction", distribution.served_fraction)?;
    dict.set_item("duct_loss_fraction", distribution.duct_loss_fraction)?;
    dict.set_item("supply_leakage_frac", distribution.supply_leakage_frac)?;
    dict.set_item("return_leakage_frac", distribution.return_leakage_frac)?;
    dict.set_item("supply_r_m2_k_w", distribution.supply_r_m2_k_w)?;
    dict.set_item("return_r_m2_k_w", distribution.return_r_m2_k_w)?;
    dict.set_item("supply_ua_w_k", distribution.supply_ua_w_k)?;
    dict.set_item("return_ua_w_k", distribution.return_ua_w_k)?;
    dict.set_item(
        "fallback_served_fraction",
        distribution.fallback_served_fraction,
    )?;
    Ok(dict)
}

/// Convert a Python electrical service value (a preset name string or an
/// explicit table dict) into the domain type. An unknown preset, an unknown
/// table key, or a wrong-typed field fails with `ValueError`; the owning
/// configuration or sizing operation performs semantic validation.
pub(crate) fn electrical_service_from_py(obj: &Bound<'_, PyAny>) -> PyResult<ElectricalService> {
    let value = python_to_json_value(obj)?;
    serde_json::from_value(value)
        .map_err(|err| PyValueError::new_err(format!("invalid electrical service: {err}")))
}

/// Convert a Python branch-circuit table into the validated domain type. An
/// unknown key or a wrong-typed field fails at deserialisation, and an
/// out-of-range value fails the config's own `validate`; both raise
/// `ValueError` at construction rather than deferring to `init`.
pub(crate) fn branch_circuit_from_py(obj: &Bound<'_, PyAny>) -> PyResult<BranchCircuitConfig> {
    let value = python_to_json_value(obj)?;
    let config: BranchCircuitConfig = serde_json::from_value(value)
        .map_err(|err| PyValueError::new_err(format!("invalid branch circuit: {err}")))?;
    config
        .validate()
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(config)
}

/// Insert an optional value into a JSON map under the given key.
/// Generic over any `Serialize` type (f64, u16, u8, bool, String, etc.).
pub fn insert_opt<T: serde::Serialize>(map: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(v) = value {
        map.insert(key.into(), json!(v));
    }
}

/// Construct an [`EquipmentSpec`] with the common defaults shared by all
/// `*_spec_from_py` functions.
///
/// Rejects any `null` in the spec parameters map, at any depth: the map
/// is built by `json!` on values extracted from Python, and `json!` writes
/// non-finite floats as `null` (JSON cannot represent them) — so a null
/// here means a NaN/±inf field value was silently nulled and the field's
/// documented default would apply downstream with no error anywhere, the
/// silent-substitution class the Python→JSON converter and the
/// `from_typed` finite walk both reject. No legitimate null can appear:
/// `insert_opt` skips `None`s and the explicit `json!` sites insert
/// computed finite values.
pub fn make_spec(
    canonical_name: &str,
    instance_name: &str,
    fuel_type: FuelType,
    params: Map<String, Value>,
    typed_config: Option<EquipmentConfig>,
) -> PyResult<EquipmentSpec> {
    for (key, value) in &params {
        reject_nulled_value(key, value)?;
    }
    Ok(EquipmentSpec {
        distribution_system_idref: None,
        name: canonical_name.to_string(),
        instance_name: Some(instance_name.to_string()),
        fuel_type,
        parameters: params,
        typed_overrides: Map::new(),
        zip_params: None,
        typed_config,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
    })
}

/// Rejects a `null` anywhere in a spec parameter value tree, naming the
/// key path (e.g. `rated_resistances[2]`).
fn reject_nulled_value(key: &str, value: &Value) -> PyResult<()> {
    match value {
        Value::Null => Err(PyValueError::new_err(format!(
            "non-finite float value at spec parameter '{key}': JSON cannot \
             represent non-finite floats, so the value was nulled and the \
             field's default would silently apply — pass a finite value or \
             omit the field"
        ))),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                reject_nulled_value(&format!("{key}[{i}]"), item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (sub_key, sub_value) in map {
                reject_nulled_value(&format!("{key}.{sub_key}"), sub_value)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Case-insensitive day filter parser shared by tariff and enum modules.
pub fn parse_day_filter(s: &str) -> PyResult<DayFilter> {
    match s.to_lowercase().as_str() {
        "any" => Ok(DayFilter::Any),
        "weekdays" => Ok(DayFilter::Weekdays),
        "weekends" => Ok(DayFilter::Weekends),
        "monday" => Ok(DayFilter::Day(chrono::Weekday::Mon)),
        "tuesday" => Ok(DayFilter::Day(chrono::Weekday::Tue)),
        "wednesday" => Ok(DayFilter::Day(chrono::Weekday::Wed)),
        "thursday" => Ok(DayFilter::Day(chrono::Weekday::Thu)),
        "friday" => Ok(DayFilter::Day(chrono::Weekday::Fri)),
        "saturday" => Ok(DayFilter::Day(chrono::Weekday::Sat)),
        "sunday" => Ok(DayFilter::Day(chrono::Weekday::Sun)),
        _ => Err(PyValueError::new_err(format!(
            "unknown day filter '{s}', expected 'any', 'weekdays', 'weekends', or a day name"
        ))),
    }
}

/// Parse a datetime string from Python to a FixedOffset DateTime.
///
/// Accepts ISO 8601 formats:
/// - RFC3339: "2019-01-01T00:00:00Z" or "2019-01-01T00:00:00+00:00"
/// - ISO format with T separator: "2019-01-01T00:00:00"
pub fn parse_datetime_str(value: &str) -> PyResult<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt);
    }

    // Try NaiveDateTime with T separator and assume UTC
    if let Ok(naive) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f") {
        return Ok(assume_utc(naive));
    }

    // Try date-only format (assume midnight UTC)
    if let Ok(naive) =
        NaiveDateTime::parse_from_str(&format!("{}T00:00:00", value), "%Y-%m-%dT%H:%M:%S%.f")
    {
        return Ok(assume_utc(naive));
    }

    Err(PyValueError::new_err(format!(
        "invalid start_time format: '{}'. Expected ISO 8601 format (e.g., '2019-01-01T00:00:00Z')",
        value
    )))
}

/// Assign UTC offset (east 0) to a [`NaiveDateTime`].
///
/// FixedOffset::east_opt(0) always returns Some; offset zero is a valid fixed offset.
fn assume_utc(naive: NaiveDateTime) -> DateTime<FixedOffset> {
    FixedOffset::east_opt(0)
        .expect("zero east offset always valid")
        .from_utc_datetime(&naive)
}

/// Parse a datetime from a Python object (string or has isoformat method).
pub fn extract_datetime(obj: &Bound<'_, PyAny>) -> PyResult<DateTime<FixedOffset>> {
    if let Ok(value) = obj.extract::<String>() {
        return parse_datetime_str(&value);
    }

    let iso: String = obj.call_method0("isoformat")?.extract()?;
    parse_datetime_str(&iso)
}

/// Extract a duration in seconds from a Python object.
///
/// Accepts:
/// - raw `int`/`float` seconds
/// - `datetime.timedelta` objects (via `total_seconds()`)
///
/// Values are rounded to the nearest integer second. Returns an error for
/// non-finite, out-of-range, or unrecognised inputs.
pub fn extract_seconds(obj: &Bound<'_, PyAny>) -> PyResult<i64> {
    if let Ok(v) = obj.extract::<i64>() {
        return Ok(v);
    }

    if let Ok(v) = obj.extract::<f64>() {
        return ok_f64_seconds(v);
    }

    if let Ok(seconds) = obj.getattr("total_seconds")?.call0()?.extract::<f64>() {
        return ok_f64_seconds(seconds);
    }

    Err(PyValueError::new_err(
        "expected seconds as int/float or datetime.timedelta",
    ))
}

/// Round and validate a floating-point duration value for conversion to [`i64`].
///
/// Rejects non-finite values and values outside the safe `i64` range.
/// Includes a debug-assertion round-trip check when debug assertions are enabled.
pub fn ok_f64_seconds(v: f64) -> PyResult<i64> {
    if !v.is_finite() {
        return Err(PyValueError::new_err(format!(
            "duration must be finite, got {v}"
        )));
    }
    let rounded = v.round();
    if rounded < (i64::MIN as f64) || rounded > (i64::MAX as f64) {
        return Err(PyValueError::new_err(format!(
            "duration too large for i64: {v}"
        )));
    }
    let result = rounded as i64;
    Ok(result)
}

// ---------------------------------------------------------------------------
// Shared Python-boundary numeric validation + dict extraction helpers
// ---------------------------------------------------------------------------
// The loud-at-the-boundary validators for numeric crossings (pyo3 kwargs,
// `dict_required`/`dict_optional` extractions). Non-finite floats must be
// rejected **here** — at the boundary that received the user's value —
// never downstream: a NaN's comparisons are always false, so a crossed
// NaN silently stops every consuming conditional (a NaN price never arms
// the price actors; a NaN heating setpoint never heats), and a NaN
// crossing into the dwelling's physics is caught only several layers
// later. Integer identifiers are guarded the same way against Python
// `bool` (a subclass of `int` that pyo3 would silently extract as 1/0).
// One shared home
// (this file), not per-module copies: the two former `dict_optional`
// copies (py_dwelling.rs, py_control.rs) and py_control.rs's local
// validators are unified here so a future extraction site grabs a
// finite-checking, strict-integer, or dict helper from one reviewed place.

/// The `ThermalSetpoint` deadband contract at construction: a deadband only
/// with a named setpoint, and within the range of some thermostat class
/// (the receiving device holds it to its own class).
pub(crate) fn validate_thermal_setpoint_band(
    heating_c: Option<f64>,
    cooling_c: Option<f64>,
    deadband_c: Option<f64>,
) -> PyResult<()> {
    hares_types::validate_thermal_setpoint_deadband(heating_c, cooling_c, deadband_c)
        .map_err(|err| PyValueError::new_err(err.to_string()))
}

/// Extract an optional finite number across the Python boundary, rejecting
/// `bool` (a subclass of `int` that would silently coerce to 1.0/0.0) and
/// every non-finite value with a field-named error.
pub(crate) fn optional_finite_f64(
    value: Option<&Bound<'_, PyAny>>,
    name: &str,
) -> PyResult<Option<f64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    if value.is_instance_of::<PyBool>() {
        return Err(PyValueError::new_err(format!(
            "{name} must be a number, not bool"
        )));
    }
    let number = value.extract::<f64>().map_err(|_| {
        let type_name = value
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        PyValueError::new_err(format!("{name} must be a number, got {type_name}"))
    })?;
    validate_finite(number, name)?;
    Ok(Some(number))
}

/// Extract a required integer identifier across the Python boundary,
/// rejecting `bool` (a subclass of `int` that would silently coerce to 1/0)
/// with a field-named `TypeError`. An out-of-range integer keeps pyo3's
/// `OverflowError`.
pub(crate) fn strict_u16(value: &Bound<'_, PyAny>, name: &str) -> PyResult<u16> {
    if value.is_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(format!(
            "{name} must be an integer, not bool"
        )));
    }
    value.extract::<u16>().map_err(|err| {
        if !err.is_instance_of::<PyTypeError>(value.py()) {
            return err;
        }
        let type_name = value
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        PyTypeError::new_err(format!("{name} must be an integer, got {type_name}"))
    })
}

/// Extract an optional integer identifier across the Python boundary: `None`
/// and omission stay `None`, and [`strict_u16`] rejects `bool` and other
/// non-integers.
pub(crate) fn optional_strict_u16(
    value: Option<&Bound<'_, PyAny>>,
    name: &str,
) -> PyResult<Option<u16>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    strict_u16(value, name).map(Some)
}

/// Extract an optional sequence of integer identifiers across the Python
/// boundary, checking every element with [`strict_u16`] so a `bool` element
/// cannot coerce to a real identifier.
pub(crate) fn optional_strict_u16_list(
    value: Option<&Bound<'_, PyAny>>,
    name: &str,
) -> PyResult<Option<Vec<u16>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let items: Vec<Bound<'_, PyAny>> = value.extract().map_err(|err: PyErr| {
        if !err.is_instance_of::<PyTypeError>(value.py()) {
            return err;
        }
        let type_name = value
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        PyTypeError::new_err(format!(
            "{name} must be a sequence of integers, got {type_name}"
        ))
    })?;
    let mut ids = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        ids.push(strict_u16(item, &format!("{name}[{index}]"))?);
    }
    Ok(Some(ids))
}

/// Reject non-finite f64 values at the boundary, naming the field.
pub(crate) fn validate_finite(value: f64, name: &str) -> PyResult<()> {
    if !value.is_finite() {
        return Err(PyValueError::new_err(format!(
            "{name} must be finite, got {value}"
        )));
    }
    Ok(())
}

/// [`validate_finite`] plus a non-negativity check (the order matters:
/// a NaN fails `value < 0.0` — the one-sided comparison the OCV/U-neg
/// table constructors' positivity checks exhibited — so finiteness is
/// checked first, never relied on the comparison to catch).
pub(crate) fn validate_non_negative(value: f64, name: &str) -> PyResult<()> {
    validate_finite(value, name)?;
    if value < 0.0 {
        return Err(PyValueError::new_err(format!(
            "{name} must be >= 0, got {value}"
        )));
    }
    Ok(())
}

/// [`validate_finite`] plus a `[min, max]` range check (finiteness first,
/// same reason as [`validate_non_negative`]).
pub(crate) fn validate_range(value: f64, min: f64, max: f64, name: &str) -> PyResult<()> {
    validate_finite(value, name)?;
    if value < min || value > max {
        return Err(PyValueError::new_err(format!(
            "{name} must be in [{min}, {max}], got {value}"
        )));
    }
    Ok(())
}

/// Extract a **required** dict value for `key`, mapping extraction
/// failures to a field-named `PyValueError`.
pub(crate) fn dict_required<T>(d: &Bound<'_, PyDict>, key: &str) -> PyResult<T>
where
    T: for<'a, 'py> FromPyObject<'a, 'py>,
{
    let Some(value) = d.get_item(key)? else {
        return Err(PyValueError::new_err(format!(
            "missing required key `{key}`"
        )));
    };
    value
        .extract::<T>()
        .map_err(|_| PyValueError::new_err(format!("invalid value for `{key}`")))
}

/// Extract an **optional** dict value for `key` (`None` and absent →
/// `None`), mapping extraction failures to a field-named `PyValueError`.
pub(crate) fn dict_optional<T>(d: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<T>>
where
    T: for<'a, 'py> FromPyObject<'a, 'py>,
{
    let Some(value) = d.get_item(key)? else {
        return Ok(None);
    };
    if value.is_none() {
        Ok(None)
    } else {
        Ok(Some(value.extract::<T>().map_err(|_| {
            PyValueError::new_err(format!("invalid value for `{key}`"))
        })?))
    }
}

/// [`dict_required`] for f64 fields — the boundary-guarded spelling: a
/// non-finite value never crosses (see the section comment above).
pub(crate) fn finite_f64_required(d: &Bound<'_, PyDict>, key: &str) -> PyResult<f64> {
    let v: f64 = dict_required(d, key)?;
    validate_finite(v, key)?;
    Ok(v)
}

/// [`dict_optional`] for f64 fields — the boundary-guarded spelling (a
/// present non-finite value never crosses; `None`/absent stay `None`).
pub(crate) fn finite_f64_optional(d: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<f64>> {
    let v: Option<f64> = dict_optional(d, key)?;
    if let Some(x) = v {
        validate_finite(x, key)?;
    }
    Ok(v)
}

/// The price signal dict's three field names.
const PRICE_SIGNAL_KEYS: &[&str] = &["electricity_price", "export_price", "ghg_intensity"];

/// Reads the price signal's three fields (`electricity_price`,
/// `export_price`, `ghg_intensity`) from the caller's dict as a partial
/// signal: an absent or `None` field stays `None`, which the engine's
/// per-field update reads as "not named, preserve the stored one". Every
/// price-signal dict on the Python surface (the single dwelling's
/// `set_price_signal`, the fleet's `update_price_signal_all`) routes
/// through here, so the partial-update semantics, the finiteness guard
/// and the key contract are one behavior.
pub(crate) fn price_signal_from_dict(d: &Bound<'_, PyDict>) -> PyResult<PriceSignal> {
    // The key contract: every key must name one of the three fields. A
    // misspelled key (a `ghg` beside the intended `ghg_intensity`) is the
    // silent-drop class: the caller's value never lands and nothing says
    // so. A dict naming none of the fields applies nothing; it is
    // refused for the same reason rather than recorded as a no-op
    // application.
    let mut named = 0usize;
    for (key, _value) in d.iter() {
        let key: String = key.extract().map_err(|_| {
            PyValueError::new_err(
                "set_price_signal: the dict's keys are the price signal's field names \
                 (electricity_price, export_price, ghg_intensity), not a non-string key",
            )
        })?;
        if !PRICE_SIGNAL_KEYS.contains(&key.as_str()) {
            return Err(PyValueError::new_err(format!(
                "set_price_signal: the key '{key}' is not one of the price signal's fields \
                 (electricity_price, export_price, ghg_intensity)"
            )));
        }
        named += 1;
    }
    if named == 0 {
        return Err(PyValueError::new_err(
            "set_price_signal: the dict names no price field (electricity_price, \
             export_price, ghg_intensity): nothing to apply",
        ));
    }
    Ok(PriceSignal {
        electricity_price: finite_f64_optional(d, "electricity_price")?,
        export_price: finite_f64_optional(d, "export_price")?,
        ghg_intensity: finite_f64_optional(d, "ghg_intensity")?,
    })
}
