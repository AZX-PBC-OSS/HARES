//! Python bindings for typed HVAC heating/cooling equipment configuration.

use hares_equipment::EquipmentConfig;
use hares_equipment::HvacCurveSetConfig;
use hares_equipment::SecondaryMotorPfConfig;
use hares_equipment::hvac::SpeedControlMode;
use hares_equipment::hvac::cooling_config::{CentralAirConditionerConfig, RoomAcConfig};
use hares_equipment::hvac::heat_pump_config::{
    HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
};
use hares_equipment::hvac::heating_config::{
    DuctConfig, ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig,
    GasBoilerConfig, GasFurnaceConfig, HvacSetpointConfig, IdealHvacConfig,
};
use hares_equipment::{
    CapacityAllocationPolicy, CombinationRatioCurveConfig, CondenserType, DefrostConfig,
    DefrostControl, DefrostStrategy, HeadConfig, ModePriority, MultiHeadMiniSplitConfig,
    MultispeedOutdoorAxisConfig, OutdoorPerformanceModel, VrfSysCurveAxisConfig,
    defrost_default_vrf,
};
use hares_input::hpxml::validate_multi_head_rating_supported;
use hares_input::{Building, EquipmentSpec, HvacRating, HvacRatingKind};
use hares_physics::hvac_ratings::ashp_single_speed_hspf_to_eir_47;
use hares_types::{Conditioning, FuelType, SpaceKind, ZoneKey};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::py_enums::PyFuelType;
use crate::utils::{insert_opt, make_spec, optional_strict_u16, python_to_json_value};

const BTU_PER_HR_PER_W: f64 = 3.412_141_633;

fn setpoint_config(
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
) -> HvacSetpointConfig {
    HvacSetpointConfig {
        heating_setpoint_c,
        cooling_setpoint_c,
        ..HvacSetpointConfig::default()
    }
}

// ---------------------------------------------------------------------------
// Shared DX performance inputs
// ---------------------------------------------------------------------------

/// The typed DX performance inputs the DX constructors share: a
/// caller-declared curve set, a rating, a per-stage ladder, a speed-control
/// mode, and the axis-specific cycling / minimum-speed coefficients.
///
/// The wrapper keeps them verbatim so its read-only properties report exactly
/// what the caller declared, and building an `EquipmentSpec` from the wrapper
/// never mutates it. Rating resolution, curve validation, and defaults
/// composition stay in `hares-input`; this type only carries the payloads
/// across the Python boundary.
#[derive(Debug, Clone, Default)]
pub(crate) struct DxExtensions {
    pub curves: Option<HvacCurveSetConfig>,
    pub rating: Option<HvacRating>,
    pub stage_capacities_w: Option<Vec<f64>>,
    pub stage_eirs: Option<Vec<f64>>,
    pub stage_shrs: Option<Vec<f64>>,
    pub speed_control_mode: Option<SpeedControlMode>,
    pub plf_cd: Option<f64>,
    pub min_compressor_fraction: Option<f64>,
}

impl DxExtensions {
    /// Whether the caller declared any DX extension, so the constructor must
    /// route the spec through composition-time defaults resolution.
    fn is_empty(&self) -> bool {
        self.curves.is_none()
            && self.rating.is_none()
            && self.stage_capacities_w.is_none()
            && self.stage_eirs.is_none()
            && self.stage_shrs.is_none()
            && self.speed_control_mode.is_none()
            && self.plf_cd.is_none()
            && self.min_compressor_fraction.is_none()
    }
}

/// Parse the `curves` keyword into the strict typed curve set. A Python dict
/// deserializes directly into `HvacCurveSetConfig` (`deny_unknown_fields`), so
/// unknown keys, wrong types, and invalid array lengths raise `ValueError`.
fn parse_curves(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<HvacCurveSetConfig>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let json = crate::utils::python_to_json_value(value)?;
    serde_json::from_value(json)
        .map(Some)
        .map_err(|err| PyValueError::new_err(format!("curves: invalid curve set: {err}")))
}

/// Parse the `rating` keyword into the typed `HvacRating`.
fn parse_rating(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<HvacRating>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let json = crate::utils::python_to_json_value(value)?;
    serde_json::from_value(json)
        .map(Some)
        .map_err(|err| PyValueError::new_err(format!("rating: invalid rating: {err}")))
}

/// Which secondary motor components a Python HVAC class exposes.
#[derive(Clone, Copy)]
enum SecondaryMotor {
    /// A fan-only unit: a `pump` override is refused.
    FanOnly,
    /// A pump-only unit: a `fan` override is refused.
    PumpOnly,
    /// A unit with both a blower fan and a circulation pump (GSHP/WSHP).
    FanAndPump,
}

/// Parse the `secondary_pf` keyword into the strict typed override and
/// enforce the class's component applicability and range. An unknown nested
/// key, a non-numeric value, an out-of-range power factor, or an inapplicable
/// `fan`/`pump` raises `ValueError`.
fn parse_secondary_pf(
    context: &str,
    value: Option<&Bound<'_, PyAny>>,
    motor: SecondaryMotor,
) -> PyResult<Option<SecondaryMotorPfConfig>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let json = crate::utils::python_to_json_value(value)?;
    let pf: SecondaryMotorPfConfig = serde_json::from_value(json)
        .map_err(|err| PyValueError::new_err(format!("{context}: invalid secondary_pf: {err}")))?;
    let checked = match motor {
        SecondaryMotor::FanOnly => pf.validate_fan_only(context),
        SecondaryMotor::PumpOnly => pf.validate_pump_only(context),
        SecondaryMotor::FanAndPump => pf.validate(context),
    };
    checked.map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(Some(pf))
}

/// The Python dict for a `secondary_pf` override, or `None`.
fn secondary_pf_to_py(py: Python<'_>, pf: &Option<SecondaryMotorPfConfig>) -> PyResult<Py<PyAny>> {
    match pf {
        Some(pf) => crate::py_tariff::json_value_to_py(py, &to_json_value(pf, "secondary_pf")?),
        None => Ok(py.None()),
    }
}

/// Write the `secondary_pf` override into the spec parameter map under the
/// key the composition-time resolver reads, so an autosized or DX-extended
/// spec never drops it during the typed-config rebuild.
fn insert_secondary_pf_params(
    params: &mut Map<String, Value>,
    pf: &Option<SecondaryMotorPfConfig>,
) -> PyResult<()> {
    if let Some(pf) = pf {
        params.insert("secondary_pf".into(), to_json_value(pf, "secondary_pf")?);
    }
    Ok(())
}

/// The Python spelling of a declared speed-control mode.
fn speed_control_mode_name(mode: SpeedControlMode) -> &'static str {
    match mode {
        SpeedControlMode::SingleSpeed => "single_speed",
        SpeedControlMode::TwoSpeedSetpoint => "two_speed_setpoint",
        SpeedControlMode::TwoSpeedTime => "two_speed_time",
        SpeedControlMode::TwoSpeedAlternating => "two_speed_alternating",
        SpeedControlMode::MultiSpeedInterpolated => "multi_speed_interpolated",
        SpeedControlMode::VariableSpeedIdeal => "variable_speed",
    }
}

/// Parse the `speed_control_mode` keyword into the typed mode, rejecting an
/// unrecognized token rather than letting it read as an absent declaration.
fn parse_speed_control_mode(value: Option<String>) -> PyResult<Option<SpeedControlMode>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let mode = match value.as_str() {
        "single_speed" => SpeedControlMode::SingleSpeed,
        "two_speed_setpoint" => SpeedControlMode::TwoSpeedSetpoint,
        "two_speed_time" => SpeedControlMode::TwoSpeedTime,
        "two_speed_alternating" => SpeedControlMode::TwoSpeedAlternating,
        "multi_speed_interpolated" => SpeedControlMode::MultiSpeedInterpolated,
        "variable_speed" => SpeedControlMode::VariableSpeedIdeal,
        other => {
            return Err(PyValueError::new_err(format!(
                "speed_control_mode: unrecognized mode '{other}'; valid modes are \
                 single_speed, two_speed_setpoint, two_speed_time, \
                 two_speed_alternating, multi_speed_interpolated, variable_speed"
            )));
        }
    };
    Ok(Some(mode))
}

/// Collect the DX extension keywords into one payload.
#[allow(clippy::too_many_arguments)]
fn dx_extensions(
    curves: Option<&Bound<'_, PyAny>>,
    rating: Option<&Bound<'_, PyAny>>,
    stage_capacities_w: Option<Vec<f64>>,
    stage_eirs: Option<Vec<f64>>,
    stage_shrs: Option<Vec<f64>>,
    speed_control_mode: Option<String>,
    plf_cd: Option<f64>,
    min_compressor_fraction: Option<f64>,
) -> PyResult<DxExtensions> {
    Ok(DxExtensions {
        curves: parse_curves(curves)?,
        rating: parse_rating(rating)?,
        stage_capacities_w,
        stage_eirs,
        stage_shrs,
        speed_control_mode: parse_speed_control_mode(speed_control_mode)?,
        plf_cd,
        min_compressor_fraction,
    })
}

/// Reject `cop` combined with another efficiency declaration: they state the
/// same quantity, and silently preferring one would hide the caller's mistake.
fn reject_cop_conflict(
    context: &str,
    cop: Option<f64>,
    conflicts: &[(&str, bool)],
) -> PyResult<()> {
    if cop.is_none() {
        return Ok(());
    }
    let named: Vec<&str> = conflicts
        .iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| *name)
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    Err(PyValueError::new_err(format!(
        "{context}: 'cop' conflicts with {}; supply either cop or the other \
         efficiency declaration, not both",
        named.join(", ")
    )))
}

/// Reject `rating` combined with an explicit scalar efficiency: the two state
/// the same quantity, and silently preferring one would hide the caller's
/// mistake.
fn reject_rating_conflict(
    context: &str,
    rating: &Option<HvacRating>,
    conflicts: &[(&str, bool)],
) -> PyResult<()> {
    if rating.is_none() {
        return Ok(());
    }
    let named: Vec<&str> = conflicts
        .iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| *name)
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    Err(PyValueError::new_err(format!(
        "{context}: 'rating' conflicts with {}; supply either the rating or the \
         explicit efficiency, not both",
        named.join(", ")
    )))
}

/// Write the DX extension payload into the spec parameter map under the keys
/// the composition-time resolver reads. The stage-capacity and stage-EIR keys
/// are the resolver's typed spellings; it maps them onto the axis's raw
/// per-stage keys during composition.
fn insert_dx_params(
    params: &mut Map<String, Value>,
    dx: &DxExtensions,
    stage_capacity_key: &str,
    stage_eir_key: &str,
) -> PyResult<()> {
    if let Some(curves) = &dx.curves {
        params.insert("curves".into(), to_json_value(curves, "curves")?);
    }
    if let Some(rating) = &dx.rating {
        params.insert("rating".into(), to_json_value(rating, "rating")?);
    }
    if let Some(caps) = &dx.stage_capacities_w {
        params.insert(stage_capacity_key.into(), json!(caps));
    }
    if let Some(eirs) = &dx.stage_eirs {
        params.insert(stage_eir_key.into(), json!(eirs));
    }
    if let Some(shrs) = &dx.stage_shrs {
        params.insert("stage_shrs".into(), json!(shrs));
    }
    if let Some(mode) = dx.speed_control_mode {
        params.insert(
            "speed_control_mode".into(),
            json!(speed_control_mode_name(mode)),
        );
    }
    if let Some(plf_cd) = dx.plf_cd {
        params.insert("plf_cd".into(), json!(plf_cd));
    }
    if let Some(fraction) = dx.min_compressor_fraction {
        params.insert("min_compressor_fraction".into(), json!(fraction));
    }
    Ok(())
}

fn to_json_value<T: serde::Serialize>(value: &T, field: &str) -> PyResult<Value> {
    serde_json::to_value(value)
        .map_err(|err| PyValueError::new_err(format!("{field}: serialization failed: {err}")))
}

/// Wrap one resolved DX stage table as the Python `HvacStageTable` dict. The
/// `speed_control_mode` field is presented as its Python literal token rather
/// than the Rust enum variant name.
pub(crate) fn hvac_stage_table_to_py(
    py: Python<'_>,
    table: &hares_core::HvacStageTable,
) -> PyResult<Py<PyAny>> {
    let mut value = serde_json::to_value(table)
        .map_err(|err| PyValueError::new_err(format!("hvac stage table: {err}")))?;
    if let Some(object) = value.as_object_mut()
        && let Some(mode) = table.speed_control_mode
    {
        object.insert(
            "speed_control_mode".into(),
            Value::String(speed_control_mode_name(mode).into()),
        );
    }
    crate::py_tariff::json_value_to_py(py, &value)
}

/// Wrap one resolved multi-head stage summary as the Python
/// `MshpStageTable` dict. Speed-control modes are presented as their Python
/// literal tokens rather than the Rust enum variant names.
pub(crate) fn multi_head_stage_table_to_py(
    py: Python<'_>,
    table: &hares_equipment::MultiHeadStageTable,
) -> PyResult<Py<PyAny>> {
    let mut value = serde_json::to_value(table)
        .map_err(|err| PyValueError::new_err(format!("multi-head stage table: {err}")))?;
    if let Some(object) = value.as_object_mut() {
        for (axis, mode) in [
            ("cooling", table.cooling.speed_control_mode),
            ("heating", table.heating.speed_control_mode),
        ] {
            if let Some(mode) = mode
                && let Some(axis_object) = object.get_mut(axis).and_then(Value::as_object_mut)
            {
                axis_object.insert(
                    "speed_control_mode".into(),
                    Value::String(speed_control_mode_name(mode).into()),
                );
            }
        }
    }
    crate::py_tariff::json_value_to_py(py, &value)
}

// ---------------------------------------------------------------------------
// GasFurnace
// ---------------------------------------------------------------------------

/// Gas furnace heating equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "GasFurnace", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGasFurnace {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub afue: Option<f64>,
    /// The fuel the furnace burns. A combustion furnace accepts `Gas`,
    /// `Propane`, `Oil`, `Wood`, `Coal`, and `WoodPellet`; `Electric` and
    /// `NoFuel` are rejected at construction.
    #[pyo3(get)]
    pub fuel_type: PyFuelType,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    /// Specific fan power [W/(m^3/s)], the SI form of HPXML's
    /// `FanPowerWattsPerCFM`. Takes precedence over `fan_power_w`.
    #[pyo3(get)]
    pub fan_power_w_per_m3_s: Option<f64>,
    #[pyo3(get)]
    pub number_of_speeds: Option<u8>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
}

#[pymethods]
impl PyGasFurnace {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, afue=None, zone_id=None, fan_power_w=None, number_of_speeds=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, electrical_bus_id=None, *, fan_power_w_per_m3_s=None, fuel_type=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        afue: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        fan_power_w: Option<f64>,
        number_of_speeds: Option<u8>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        fan_power_w_per_m3_s: Option<f64>,
        fuel_type: Option<PyFuelType>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "GasFurnace: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "GasFurnace: electrical_bus_id")?;
        let fuel_type = fuel_type.unwrap_or(PyFuelType::Gas);
        if matches!(fuel_type, PyFuelType::Electric | PyFuelType::NoFuel) {
            return Err(PyValueError::new_err(format!(
                "GasFurnace: fuel_type must be a combustion fuel \
                 (Gas, Propane, Oil, Wood, Coal, WoodPellet), got {fuel_type:?}"
            )));
        }
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "GasFurnace: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "GasFurnace: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = afue
            && (v <= 0.0 || v > 1.0)
        {
            return Err(PyValueError::new_err(
                "GasFurnace: afue must be between 0 and 1",
            ));
        }
        if let Some(v) = fan_power_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "GasFurnace: fan_power_w must be finite and non-negative",
            ));
        }
        if let Some(v) = fan_power_w_per_m3_s
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "GasFurnace: fan_power_w_per_m3_s must be finite and non-negative",
            ));
        }
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            afue,
            fuel_type,
            zone_id,
            fan_power_w,
            fan_power_w_per_m3_s,
            number_of_speeds,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "GasFurnace(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
}

pub fn gas_furnace_spec_from_py(gf: &PyGasFurnace) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let fuel_type: FuelType = gf.fuel_type.into();
    params.insert("fuel_type".into(), json!(fuel_type));

    if gf.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", gf.capacity_w);
    insert_opt(&mut params, "efficiency_afue", gf.afue);
    insert_opt(&mut params, "zone_id", gf.zone_id);
    insert_opt(&mut params, "fan_power_w", gf.fan_power_w);
    insert_opt(&mut params, "fan_power_w_per_m3_s", gf.fan_power_w_per_m3_s);
    insert_opt(&mut params, "number_of_speeds", gf.number_of_speeds);
    insert_opt(&mut params, "heating_setpoint_c", gf.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", gf.cooling_setpoint_c);
    if gf.autosize
        && let Some(v) = gf.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }

    let typed_config = if gf.autosize {
        None
    } else {
        let cfg = GasFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: gf.capacity_w.unwrap(),
            afue: gf.afue.unwrap_or(0.80),
            fuel_type,
            zone_id: gf.zone_id,
            fan_power_w: gf.fan_power_w,
            fan_power_w_per_m3_s: gf.fan_power_w_per_m3_s,
            number_of_speeds: gf.number_of_speeds.unwrap_or(1),
            setpoint: setpoint_config(gf.heating_setpoint_c, gf.cooling_setpoint_c),
            ..GasFurnaceConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(gf.name.clone(), "Gas Furnace".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec("Gas Furnace", &gf.name, fuel_type, params, typed_config)
}

// ---------------------------------------------------------------------------
/// Present a wrapper's declared curve set as the Python dict shape, or None.
fn dx_curves_to_py(dx: &DxExtensions, py: Python<'_>) -> PyResult<Py<PyAny>> {
    match &dx.curves {
        Some(curves) => crate::py_tariff::json_value_to_py(py, &to_json_value(curves, "curves")?),
        None => Ok(py.None()),
    }
}

/// Present a wrapper's declared rating as the Python dict shape, or None.
fn dx_rating_to_py(dx: &DxExtensions, py: Python<'_>) -> PyResult<Py<PyAny>> {
    match &dx.rating {
        Some(rating) => crate::py_tariff::json_value_to_py(py, &to_json_value(rating, "rating")?),
        None => Ok(py.None()),
    }
}

// ---------------------------------------------------------------------------
// AirConditioner
// ---------------------------------------------------------------------------

/// Central air conditioner cooling equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "AirConditioner", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyAirConditioner {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eir: Option<f64>,
    #[pyo3(get)]
    pub seer: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub shr: Option<f64>,
    #[pyo3(get)]
    pub number_of_speeds: Option<u8>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyAirConditioner {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eir=None, seer=None, zone_id=None, shr=None, number_of_speeds=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, stage_capacities_w=None, stage_eirs=None, stage_shrs=None, speed_control_mode=None, plf_cd=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eir: Option<f64>,
        seer: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        shr: Option<f64>,
        number_of_speeds: Option<u8>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        stage_capacities_w: Option<Vec<f64>>,
        stage_eirs: Option<Vec<f64>>,
        stage_shrs: Option<Vec<f64>>,
        speed_control_mode: Option<String>,
        plf_cd: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "AirConditioner: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "AirConditioner: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() && stage_capacities_w.is_none() {
            return Err(PyValueError::new_err(
                "AirConditioner: capacity_w is required when autosize=False unless stage_capacities_w is supplied",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "AirConditioner: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = seer
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "AirConditioner: seer must be positive",
            ));
        }
        let dx = dx_extensions(
            curves,
            rating,
            stage_capacities_w,
            stage_eirs,
            stage_shrs,
            speed_control_mode,
            plf_cd,
            None,
        )?;
        reject_rating_conflict(
            "AirConditioner",
            &dx.rating,
            &[("eir", eir.is_some()), ("seer", seer.is_some())],
        )?;
        let secondary_pf =
            parse_secondary_pf("AirConditioner", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eir,
            seer,
            zone_id,
            shr,
            number_of_speeds,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "AirConditioner(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared absolute per-stage capacities, or None.
    #[getter]
    fn stage_capacities_w(&self) -> Option<Vec<f64>> {
        self.dx.stage_capacities_w.clone()
    }
    /// The caller-declared per-stage EIRs, or None.
    #[getter]
    fn stage_eirs(&self) -> Option<Vec<f64>> {
        self.dx.stage_eirs.clone()
    }
    /// The caller-declared per-stage SHRs, or None.
    #[getter]
    fn stage_shrs(&self) -> Option<Vec<f64>> {
        self.dx.stage_shrs.clone()
    }
    /// The caller-declared speed-control mode, or None.
    #[getter]
    fn speed_control_mode(&self) -> Option<&'static str> {
        self.dx.speed_control_mode.map(speed_control_mode_name)
    }
    /// The caller-declared PLF cycling coefficient, or None.
    #[getter]
    fn plf_cd(&self) -> Option<f64> {
        self.dx.plf_cd
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

fn resolve_eir(eir: Option<f64>, seer: Option<f64>, default_seer: f64) -> f64 {
    eir.unwrap_or_else(|| {
        let effective_seer = seer.unwrap_or(default_seer);
        BTU_PER_HR_PER_W / effective_seer.max(1e-6)
    })
}

pub fn ac_spec_from_py(ac: &PyAirConditioner) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    // A caller-declared rating carries the efficiency; the resolver folds it
    // into the analytical EIR. A measured stage-EIR table supplies an omitted
    // scalar during composition, so neither path takes the class default.
    let use_rating = ac.dx.rating.is_some();
    let eir = resolve_eir(ac.eir, ac.seer, 14.0);

    if ac.autosize {
        params.insert("autosize_cooling".into(), json!(true));
    }
    insert_opt(&mut params, "cooling_capacity_w", ac.capacity_w);
    if !use_rating {
        if ac.eir.is_some() || (ac.seer.is_none() && ac.dx.stage_eirs.is_none()) {
            params.insert("eir".into(), json!(eir));
        }
        insert_opt(&mut params, "efficiency_seer", ac.seer);
    }
    insert_opt(&mut params, "zone_id", ac.zone_id);
    insert_opt(&mut params, "shr", ac.shr);
    insert_opt(&mut params, "number_of_speeds", ac.number_of_speeds);
    insert_opt(&mut params, "fan_power_w", ac.fan_power_w);
    insert_opt(&mut params, "heating_setpoint_c", ac.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", ac.cooling_setpoint_c);
    if ac.autosize
        && let Some(v) = ac.oversizing_factor
    {
        params.insert("autosize_cooling_factor".into(), json!(v));
    }
    insert_dx_params(&mut params, &ac.dx, "stage_capacities_w", "stage_eirs")?;
    insert_secondary_pf_params(&mut params, &ac.secondary_pf)?;

    // Build a typed config only for a plain explicit-efficiency spec. A
    // seasonal rating or any DX extension routes through composition-time
    // defaults resolution, which rebuilds and validates the typed config.
    let typed_config = if ac.autosize
        || use_rating
        || !ac.dx.is_empty()
        || (ac.eir.is_none() && ac.seer.is_some())
    {
        None
    } else {
        let cfg = CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            capacity_w: ac.capacity_w.unwrap(),
            eir,
            zone_id: ac.zone_id,
            shr: ac.shr,
            number_of_speeds: ac.number_of_speeds.unwrap_or(1),
            fan_power_w: ac.fan_power_w,
            setpoint: setpoint_config(ac.heating_setpoint_c, ac.cooling_setpoint_c),
            equipment_id: None,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w_per_cfm: None,
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: None,
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: ac.secondary_pf,
        };
        Some(
            EquipmentConfig::from_typed(ac.name.clone(), "Air Conditioner".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(
        "Air Conditioner",
        &ac.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// RoomAC
// ---------------------------------------------------------------------------

/// Room (window/through-wall) air conditioner cooling equipment. Scalar only:
/// it carries no per-stage ladder, no speed-control mode, and no fan-power
/// parameter. Supports autosizing when `autosize=True`.
#[pyclass(name = "RoomAC", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyRoomAC {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eir: Option<f64>,
    #[pyo3(get)]
    pub eer: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub shr: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyRoomAC {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eir=None, eer=None, zone_id=None, shr=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, plf_cd=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eir: Option<f64>,
        eer: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        shr: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        plf_cd: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "RoomAC: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "RoomAC: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "RoomAC: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "RoomAC: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = eer
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err("RoomAC: eer must be positive"));
        }
        let dx = dx_extensions(curves, rating, None, None, None, None, plf_cd, None)?;
        reject_rating_conflict(
            "RoomAC",
            &dx.rating,
            &[("eir", eir.is_some()), ("eer", eer.is_some())],
        )?;
        if let Some(curves) = &dx.curves
            && curves.stages.len() > 1
        {
            return Err(PyValueError::new_err(
                "RoomAC: 'curves' must declare a single stage; a room air conditioner \
                 is scalar and carries no multi-speed ladder",
            ));
        }
        let secondary_pf = parse_secondary_pf("RoomAC", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eir,
            eer,
            zone_id,
            shr,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "RoomAC(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared PLF cycling coefficient, or None.
    #[getter]
    fn plf_cd(&self) -> Option<f64> {
        self.dx.plf_cd
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

/// The analytical EIR for a Room AC: a measured EIR wins, otherwise the
/// EER-derived conversion (`EIR = BTU_PER_HR_PER_W / EER`).
fn room_ac_eir(eir: Option<f64>, eer: Option<f64>) -> PyResult<f64> {
    if let Some(eir) = eir {
        return Ok(eir);
    }
    let eer = eer.unwrap_or(11.0);
    Ok(BTU_PER_HR_PER_W / eer.max(1e-6))
}

pub fn room_ac_spec_from_py(ac: &PyRoomAC) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let use_rating = ac.dx.rating.is_some();
    let eir = room_ac_eir(ac.eir, ac.eer)?;

    if ac.autosize {
        params.insert("autosize_cooling".into(), json!(true));
    }
    insert_opt(&mut params, "cooling_capacity_w", ac.capacity_w);
    if !use_rating {
        if ac.eir.is_some() || (ac.eer.is_none() && ac.dx.stage_eirs.is_none()) {
            params.insert("eir".into(), json!(eir));
        }
        insert_opt(&mut params, "efficiency_eer", ac.eer);
    }
    insert_opt(&mut params, "zone_id", ac.zone_id);
    insert_opt(&mut params, "shr", ac.shr);
    insert_opt(&mut params, "heating_setpoint_c", ac.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", ac.cooling_setpoint_c);
    if ac.autosize
        && let Some(v) = ac.oversizing_factor
    {
        params.insert("autosize_cooling_factor".into(), json!(v));
    }
    insert_dx_params(&mut params, &ac.dx, "stage_capacities_w", "stage_eirs")?;
    insert_secondary_pf_params(&mut params, &ac.secondary_pf)?;

    let typed_config =
        if ac.autosize || use_rating || !ac.dx.is_empty() || (ac.eir.is_none() && ac.eer.is_some())
        {
            None
        } else {
            let cfg = RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                equipment_id: None,
                zone_id: ac.zone_id,
                capacity_w: ac.capacity_w.unwrap(),
                eir,
                setpoint: setpoint_config(ac.heating_setpoint_c, ac.cooling_setpoint_c),
                hysteresis_c: None,
                airflow_m3_s_per_w: None,
                fraction_load_served: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                shr: ac.shr,
                startup_cd: None,
                plf_cd: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                curves: None,
                secondary_pf: ac.secondary_pf,
            };
            Some(
                EquipmentConfig::from_typed(ac.name.clone(), "Room AC".to_string(), cfg)
                    .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
            )
        };

    make_spec(
        "Room AC",
        &ac.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// ASHPHeater
// ---------------------------------------------------------------------------

/// Air-source heat pump in heating mode. Supports autosizing when `autosize=True`.
#[pyclass(name = "ASHPHeater", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyASHPHeater {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub hspf: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub is_mini_split: Option<bool>,
    #[pyo3(get)]
    pub backup_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub backup_fuel: Option<String>,
    /// Pre-parsed fuel type, validated during construction.
    pub(crate) backup_fuel_parsed: Option<FuelType>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// Rated heating COP at the 47 F AHRI rated point; mapped to
    /// `HvacRatingKind::Cop` through composition-time resolution.
    #[pyo3(get)]
    pub cop: Option<f64>,
    /// Outdoor temperature below which the compressor is locked out, Celsius.
    #[pyo3(get)]
    pub hp_lockout_temp_c: Option<f64>,
    /// Outdoor temperature above which electric-resistance backup is locked
    /// out, Celsius.
    #[pyo3(get)]
    pub er_lockout_temp_c: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyASHPHeater {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, hspf=None, zone_id=None, is_mini_split=None, backup_capacity_w=None, backup_fuel=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, stage_capacities_w=None, stage_eirs=None, speed_control_mode=None, min_compressor_fraction=None, secondary_pf=None, electrical_bus_id=None, cop=None, hp_lockout_temp_c=None, er_lockout_temp_c=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        hspf: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        is_mini_split: Option<bool>,
        backup_capacity_w: Option<f64>,
        backup_fuel: Option<String>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        stage_capacities_w: Option<Vec<f64>>,
        stage_eirs: Option<Vec<f64>>,
        speed_control_mode: Option<String>,
        min_compressor_fraction: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        cop: Option<&Bound<'_, PyAny>>,
        hp_lockout_temp_c: Option<&Bound<'_, PyAny>>,
        er_lockout_temp_c: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "ASHPHeater: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ASHPHeater: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() && stage_capacities_w.is_none() {
            return Err(PyValueError::new_err(
                "ASHPHeater: capacity_w is required when autosize=False unless stage_capacities_w is supplied",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ASHPHeater: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = hspf
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err("ASHPHeater: hspf must be positive"));
        }
        let dx = dx_extensions(
            curves,
            rating,
            stage_capacities_w,
            stage_eirs,
            None,
            speed_control_mode,
            None,
            min_compressor_fraction,
        )?;
        let cop = crate::utils::optional_finite_f64(cop, "ASHPHeater: cop")?;
        if let Some(v) = cop
            && v <= 0.0
        {
            return Err(PyValueError::new_err(
                "ASHPHeater: cop must be positive and finite",
            ));
        }
        let hp_lockout_temp_c =
            crate::utils::optional_finite_f64(hp_lockout_temp_c, "ASHPHeater: hp_lockout_temp_c")?;
        let er_lockout_temp_c =
            crate::utils::optional_finite_f64(er_lockout_temp_c, "ASHPHeater: er_lockout_temp_c")?;
        reject_rating_conflict("ASHPHeater", &dx.rating, &[("hspf", hspf.is_some())])?;
        reject_cop_conflict(
            "ASHPHeater",
            cop,
            &[
                ("hspf", hspf.is_some()),
                ("rating", dx.rating.is_some()),
                ("stage_eirs", dx.stage_eirs.is_some()),
            ],
        )?;
        let backup_fuel_parsed = parse_fuel_type(backup_fuel.as_deref())?;
        let secondary_pf = parse_secondary_pf("ASHPHeater", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            hspf,
            zone_id,
            is_mini_split,
            backup_capacity_w,
            backup_fuel,
            backup_fuel_parsed,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            cop,
            hp_lockout_temp_c,
            er_lockout_temp_c,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ASHPHeater(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared absolute per-stage capacities, or None.
    #[getter]
    fn stage_capacities_w(&self) -> Option<Vec<f64>> {
        self.dx.stage_capacities_w.clone()
    }
    /// The caller-declared per-stage EIRs, or None.
    #[getter]
    fn stage_eirs(&self) -> Option<Vec<f64>> {
        self.dx.stage_eirs.clone()
    }
    /// The caller-declared speed-control mode, or None.
    #[getter]
    fn speed_control_mode(&self) -> Option<&'static str> {
        self.dx.speed_control_mode.map(speed_control_mode_name)
    }
    /// The caller-declared minimum compressor fraction, or None.
    #[getter]
    fn min_compressor_fraction(&self) -> Option<f64> {
        self.dx.min_compressor_fraction
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

fn parse_fuel_type(s: Option<&str>) -> PyResult<Option<FuelType>> {
    match s.map(|s| s.to_lowercase()).as_deref() {
        None => Ok(None),
        Some("electric") => Ok(Some(FuelType::Electric)),
        Some("gas") | Some("natural gas") => Ok(Some(FuelType::Gas)),
        Some("propane") => Ok(Some(FuelType::Propane)),
        Some("oil") | Some("fuel oil") => Ok(Some(FuelType::Oil)),
        Some("wood") => Ok(Some(FuelType::Wood)),
        Some("coal") => Ok(Some(FuelType::Coal)),
        Some("woodpellet") | Some("wood_pellet") => Ok(Some(FuelType::WoodPellet)),
        Some("none") | Some("nofuel") => Ok(Some(FuelType::None)),
        Some(invalid) => Err(PyValueError::new_err(format!(
            "invalid backup_fuel '{invalid}'. \
             Valid: Electric, Gas, Natural Gas, Propane, Oil, Fuel Oil, Wood, Coal, WoodPellet, NoFuel"
        ))),
    }
}

/// Build a heat-pump heater spec from the shared fields. `is_mini_split`
/// selects the `MSHP Heater` routing (and its mini-split defaults, so no ASHP
/// backup capacity is required); the Rust struct stays the shared heat-pump
/// config.
#[allow(clippy::too_many_arguments)]
fn heat_pump_heater_spec(
    name: &str,
    autosize: bool,
    capacity_w: Option<f64>,
    hspf: Option<f64>,
    zone_id: Option<u16>,
    is_mini_split: Option<bool>,
    backup_capacity_w: Option<f64>,
    backup_fuel: Option<&str>,
    backup_fuel_parsed: Option<FuelType>,
    fan_power_w: Option<f64>,
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
    oversizing_factor: Option<f64>,
    cop: Option<f64>,
    hp_lockout_temp_c: Option<f64>,
    er_lockout_temp_c: Option<f64>,
    dx: &DxExtensions,
    secondary_pf: &Option<SecondaryMotorPfConfig>,
) -> PyResult<EquipmentSpec> {
    let canonical = if is_mini_split == Some(true) {
        "MSHP Heater"
    } else {
        "ASHP Heater"
    };
    // A caller-declared rating or COP carries the efficiency; the resolver
    // folds it into the analytical EIR. A measured stage-EIR table supplies an
    // omitted scalar during composition, so neither path takes the class
    // default.
    let use_rating = dx.rating.is_some() || cop.is_some();
    let hspf_value = hspf.unwrap_or(8.2);
    // The 47 F gross rated EIR follows the OpenStudio-HPXML regression, not
    // the seasonal HSPF reciprocal; an out-of-domain rating fails closed
    // rather than defaulting to a fabricated rated point.
    let heating_eir = ashp_single_speed_hspf_to_eir_47(hspf_value)
        .ok_or_else(|| PyValueError::new_err("hspf must be positive and finite"))?;
    let mut params = Map::new();

    if autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", capacity_w);
    if !use_rating {
        if hspf.is_none() && dx.stage_eirs.is_none() {
            params.insert("heating_eir".into(), json!(heating_eir));
        }
        if hspf.is_some() {
            params.insert("efficiency_hspf".into(), json!(hspf_value));
        }
    }
    if let Some(cop) = cop {
        params.insert(
            "rating".into(),
            to_json_value(&HvacRating::new(HvacRatingKind::Cop, cop), "rating")?,
        );
    }
    insert_opt(&mut params, "hp_lockout_temp_c", hp_lockout_temp_c);
    insert_opt(&mut params, "er_lockout_temp_c", er_lockout_temp_c);
    insert_opt(&mut params, "is_mini_split", is_mini_split);
    insert_opt(&mut params, "zone_id", zone_id);
    insert_opt(&mut params, "backup_capacity_w", backup_capacity_w);
    if let Some(fuel) = backup_fuel {
        params.insert("backup_fuel".into(), json!(fuel));
    }
    insert_opt(&mut params, "fan_power_w", fan_power_w);
    insert_opt(&mut params, "heating_setpoint_c", heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", cooling_setpoint_c);
    if autosize && let Some(v) = oversizing_factor {
        params.insert("autosize_heating_factor".into(), json!(v));
    }
    insert_dx_params(
        &mut params,
        dx,
        "stage_heating_capacities_w",
        "stage_heating_eirs",
    )?;
    insert_secondary_pf_params(&mut params, secondary_pf)?;

    let typed_config = if autosize || use_rating || !dx.is_empty() || hspf.is_some() {
        None
    } else {
        let common = HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            heating_capacity_w: capacity_w,
            heating_eir: Some(heating_eir),
            zone_id,
            is_mini_split: is_mini_split.unwrap_or(false),
            backup_capacity_w,
            backup_fuel: backup_fuel_parsed,
            fan_power_w,
            setpoint: setpoint_config(heating_setpoint_c, cooling_setpoint_c),
            secondary_pf: *secondary_pf,
            ..HeatPumpCommonConfig::default()
        };
        let cfg = HeatPumpHeaterConfig {
            common,
            hp_lockout_temp_c,
            er_lockout_temp_c,
            ..HeatPumpHeaterConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(name.to_string(), canonical.to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(canonical, name, FuelType::Electric, params, typed_config)
}

pub fn ashp_heater_spec_from_py(hp: &PyASHPHeater) -> PyResult<EquipmentSpec> {
    heat_pump_heater_spec(
        &hp.name,
        hp.autosize,
        hp.capacity_w,
        hp.hspf,
        hp.zone_id,
        hp.is_mini_split,
        hp.backup_capacity_w,
        hp.backup_fuel.as_deref(),
        hp.backup_fuel_parsed,
        hp.fan_power_w,
        hp.heating_setpoint_c,
        hp.cooling_setpoint_c,
        hp.oversizing_factor,
        hp.cop,
        hp.hp_lockout_temp_c,
        hp.er_lockout_temp_c,
        &hp.dx,
        &hp.secondary_pf,
    )
}

// ---------------------------------------------------------------------------
// ASHPCooler
// ---------------------------------------------------------------------------

/// Air-source heat pump in cooling mode. Supports autosizing when `autosize=True`.
#[pyclass(name = "ASHPCooler", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyASHPCooler {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub seer: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub is_mini_split: Option<bool>,
    #[pyo3(get)]
    pub shr: Option<f64>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyASHPCooler {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, seer=None, zone_id=None, is_mini_split=None, shr=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, stage_capacities_w=None, stage_eirs=None, stage_shrs=None, speed_control_mode=None, plf_cd=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        seer: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        is_mini_split: Option<bool>,
        shr: Option<f64>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        stage_capacities_w: Option<Vec<f64>>,
        stage_eirs: Option<Vec<f64>>,
        stage_shrs: Option<Vec<f64>>,
        speed_control_mode: Option<String>,
        plf_cd: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "ASHPCooler: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ASHPCooler: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() && stage_capacities_w.is_none() {
            return Err(PyValueError::new_err(
                "ASHPCooler: capacity_w is required when autosize=False unless stage_capacities_w is supplied",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ASHPCooler: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = seer
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err("ASHPCooler: seer must be positive"));
        }
        let dx = dx_extensions(
            curves,
            rating,
            stage_capacities_w,
            stage_eirs,
            stage_shrs,
            speed_control_mode,
            plf_cd,
            None,
        )?;
        reject_rating_conflict("ASHPCooler", &dx.rating, &[("seer", seer.is_some())])?;
        let secondary_pf = parse_secondary_pf("ASHPCooler", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            seer,
            zone_id,
            is_mini_split,
            shr,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ASHPCooler(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared absolute per-stage capacities, or None.
    #[getter]
    fn stage_capacities_w(&self) -> Option<Vec<f64>> {
        self.dx.stage_capacities_w.clone()
    }
    /// The caller-declared per-stage EIRs, or None.
    #[getter]
    fn stage_eirs(&self) -> Option<Vec<f64>> {
        self.dx.stage_eirs.clone()
    }
    /// The caller-declared per-stage SHRs, or None.
    #[getter]
    fn stage_shrs(&self) -> Option<Vec<f64>> {
        self.dx.stage_shrs.clone()
    }
    /// The caller-declared speed-control mode, or None.
    #[getter]
    fn speed_control_mode(&self) -> Option<&'static str> {
        self.dx.speed_control_mode.map(speed_control_mode_name)
    }
    /// The caller-declared PLF cycling coefficient, or None.
    #[getter]
    fn plf_cd(&self) -> Option<f64> {
        self.dx.plf_cd
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

/// Build a heat-pump cooler spec from the shared fields. `is_mini_split`
/// selects the `MSHP Cooler` routing (and its mini-split curve/default
/// policy); the Rust struct stays the shared heat-pump config.
#[allow(clippy::too_many_arguments)]
fn heat_pump_cooler_spec(
    name: &str,
    autosize: bool,
    capacity_w: Option<f64>,
    seer: Option<f64>,
    zone_id: Option<u16>,
    is_mini_split: Option<bool>,
    shr: Option<f64>,
    fan_power_w: Option<f64>,
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
    oversizing_factor: Option<f64>,
    dx: &DxExtensions,
    secondary_pf: &Option<SecondaryMotorPfConfig>,
) -> PyResult<EquipmentSpec> {
    let canonical = if is_mini_split == Some(true) {
        "MSHP Cooler"
    } else {
        "ASHP Cooler"
    };
    // A caller-declared rating carries the efficiency; the resolver folds it
    // into the analytical EIR. A measured stage-EIR table supplies an omitted
    // scalar during composition, so neither path takes the class default.
    let use_rating = dx.rating.is_some();
    let seer_value = seer.unwrap_or(14.0);
    let cooling_eir = BTU_PER_HR_PER_W / seer_value.max(1e-6);
    let mut params = Map::new();

    if autosize {
        params.insert("autosize_cooling".into(), json!(true));
    }
    insert_opt(&mut params, "cooling_capacity_w", capacity_w);
    if !use_rating {
        if seer.is_none() && dx.stage_eirs.is_none() {
            params.insert("cooling_eir".into(), json!(cooling_eir));
        }
        if seer.is_some() {
            params.insert("efficiency_seer".into(), json!(seer_value));
        }
    }
    insert_opt(&mut params, "is_mini_split", is_mini_split);
    insert_opt(&mut params, "zone_id", zone_id);
    insert_opt(&mut params, "shr", shr);
    insert_opt(&mut params, "fan_power_w", fan_power_w);
    insert_opt(&mut params, "heating_setpoint_c", heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", cooling_setpoint_c);
    if autosize && let Some(v) = oversizing_factor {
        params.insert("autosize_cooling_factor".into(), json!(v));
    }
    insert_dx_params(
        &mut params,
        dx,
        "stage_cooling_capacities_w",
        "stage_cooling_eirs",
    )?;
    insert_secondary_pf_params(&mut params, secondary_pf)?;

    let typed_config = if autosize || use_rating || !dx.is_empty() || seer.is_some() {
        None
    } else {
        let common = HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            cooling_capacity_w: capacity_w,
            cooling_eir: Some(cooling_eir),
            zone_id,
            is_mini_split: is_mini_split.unwrap_or(false),
            shr,
            fan_power_w,
            setpoint: setpoint_config(heating_setpoint_c, cooling_setpoint_c),
            secondary_pf: *secondary_pf,
            ..HeatPumpCommonConfig::default()
        };
        let cfg = HeatPumpCoolerConfig {
            common,
            ..HeatPumpCoolerConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(name.to_string(), canonical.to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(canonical, name, FuelType::Electric, params, typed_config)
}

pub fn ashp_cooler_spec_from_py(hp: &PyASHPCooler) -> PyResult<EquipmentSpec> {
    heat_pump_cooler_spec(
        &hp.name,
        hp.autosize,
        hp.capacity_w,
        hp.seer,
        hp.zone_id,
        hp.is_mini_split,
        hp.shr,
        hp.fan_power_w,
        hp.heating_setpoint_c,
        hp.cooling_setpoint_c,
        hp.oversizing_factor,
        &hp.dx,
        &hp.secondary_pf,
    )
}

// ---------------------------------------------------------------------------
// MSHPCooler / MSHPHeater
// ---------------------------------------------------------------------------

/// First-class mini-split cooling equipment (`MSHP Cooler`). The mini-split
/// flag is implicit: the class routes through composition-time resolution as
/// an `MSHP Cooler`, so it takes the mini-split defaults and requires no ASHP
/// backup capacity. Supports autosizing when `autosize=True`.
#[pyclass(name = "MSHPCooler", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMSHPCooler {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub seer: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub shr: Option<f64>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyMSHPCooler {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, seer=None, zone_id=None, shr=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, stage_capacities_w=None, stage_eirs=None, stage_shrs=None, speed_control_mode=None, plf_cd=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        seer: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        shr: Option<f64>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        stage_capacities_w: Option<Vec<f64>>,
        stage_eirs: Option<Vec<f64>>,
        stage_shrs: Option<Vec<f64>>,
        speed_control_mode: Option<String>,
        plf_cd: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "MSHPCooler: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "MSHPCooler: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() && stage_capacities_w.is_none() {
            return Err(PyValueError::new_err(
                "MSHPCooler: capacity_w is required when autosize=False unless stage_capacities_w is supplied",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "MSHPCooler: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = seer
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err("MSHPCooler: seer must be positive"));
        }
        let dx = dx_extensions(
            curves,
            rating,
            stage_capacities_w,
            stage_eirs,
            stage_shrs,
            speed_control_mode,
            plf_cd,
            None,
        )?;
        reject_rating_conflict("MSHPCooler", &dx.rating, &[("seer", seer.is_some())])?;
        let secondary_pf = parse_secondary_pf("MSHPCooler", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            seer,
            zone_id,
            shr,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "MSHPCooler(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared absolute per-stage capacities, or None.
    #[getter]
    fn stage_capacities_w(&self) -> Option<Vec<f64>> {
        self.dx.stage_capacities_w.clone()
    }
    /// The caller-declared per-stage EIRs, or None.
    #[getter]
    fn stage_eirs(&self) -> Option<Vec<f64>> {
        self.dx.stage_eirs.clone()
    }
    /// The caller-declared per-stage SHRs, or None.
    #[getter]
    fn stage_shrs(&self) -> Option<Vec<f64>> {
        self.dx.stage_shrs.clone()
    }
    /// The caller-declared speed-control mode, or None.
    #[getter]
    fn speed_control_mode(&self) -> Option<&'static str> {
        self.dx.speed_control_mode.map(speed_control_mode_name)
    }
    /// The caller-declared PLF cycling coefficient, or None.
    #[getter]
    fn plf_cd(&self) -> Option<f64> {
        self.dx.plf_cd
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

/// First-class mini-split heating equipment (`MSHP Heater`). The mini-split
/// flag is implicit, so no ASHP backup capacity is required. Supports
/// autosizing when `autosize=True`.
#[pyclass(name = "MSHPHeater", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMSHPHeater {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub hspf: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub backup_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub backup_fuel: Option<String>,
    /// Pre-parsed fuel type, validated during construction.
    pub(crate) backup_fuel_parsed: Option<FuelType>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// Rated heating COP at the 47 F AHRI rated point; mapped to
    /// `HvacRatingKind::Cop` through composition-time resolution.
    #[pyo3(get)]
    pub cop: Option<f64>,
    /// Outdoor temperature below which the compressor is locked out, Celsius.
    #[pyo3(get)]
    pub hp_lockout_temp_c: Option<f64>,
    /// Outdoor temperature above which electric-resistance backup is locked
    /// out, Celsius.
    #[pyo3(get)]
    pub er_lockout_temp_c: Option<f64>,
    /// The caller-declared DX extensions, kept verbatim.
    pub(crate) dx: DxExtensions,
    /// The caller-declared secondary fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyMSHPHeater {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, hspf=None, zone_id=None, backup_capacity_w=None, backup_fuel=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, curves=None, rating=None, stage_capacities_w=None, stage_eirs=None, speed_control_mode=None, min_compressor_fraction=None, secondary_pf=None, electrical_bus_id=None, cop=None, hp_lockout_temp_c=None, er_lockout_temp_c=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        hspf: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        backup_capacity_w: Option<f64>,
        backup_fuel: Option<String>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        curves: Option<&Bound<'_, PyAny>>,
        rating: Option<&Bound<'_, PyAny>>,
        stage_capacities_w: Option<Vec<f64>>,
        stage_eirs: Option<Vec<f64>>,
        speed_control_mode: Option<String>,
        min_compressor_fraction: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        cop: Option<&Bound<'_, PyAny>>,
        hp_lockout_temp_c: Option<&Bound<'_, PyAny>>,
        er_lockout_temp_c: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "MSHPHeater: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "MSHPHeater: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() && stage_capacities_w.is_none() {
            return Err(PyValueError::new_err(
                "MSHPHeater: capacity_w is required when autosize=False unless stage_capacities_w is supplied",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "MSHPHeater: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = hspf
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err("MSHPHeater: hspf must be positive"));
        }
        let dx = dx_extensions(
            curves,
            rating,
            stage_capacities_w,
            stage_eirs,
            None,
            speed_control_mode,
            None,
            min_compressor_fraction,
        )?;
        let cop = crate::utils::optional_finite_f64(cop, "MSHPHeater: cop")?;
        if let Some(v) = cop
            && v <= 0.0
        {
            return Err(PyValueError::new_err(
                "MSHPHeater: cop must be positive and finite",
            ));
        }
        let hp_lockout_temp_c =
            crate::utils::optional_finite_f64(hp_lockout_temp_c, "MSHPHeater: hp_lockout_temp_c")?;
        let er_lockout_temp_c =
            crate::utils::optional_finite_f64(er_lockout_temp_c, "MSHPHeater: er_lockout_temp_c")?;
        reject_rating_conflict("MSHPHeater", &dx.rating, &[("hspf", hspf.is_some())])?;
        reject_cop_conflict(
            "MSHPHeater",
            cop,
            &[
                ("hspf", hspf.is_some()),
                ("rating", dx.rating.is_some()),
                ("stage_eirs", dx.stage_eirs.is_some()),
            ],
        )?;
        let backup_fuel_parsed = parse_fuel_type(backup_fuel.as_deref())?;
        let secondary_pf = parse_secondary_pf("MSHPHeater", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            hspf,
            zone_id,
            backup_capacity_w,
            backup_fuel,
            backup_fuel_parsed,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            cop,
            hp_lockout_temp_c,
            er_lockout_temp_c,
            dx,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "MSHPHeater(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared typed curve set, or None.
    #[getter]
    fn curves(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_curves_to_py(&self.dx, py)
    }
    /// The caller-declared rating, or None.
    #[getter]
    fn rating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dx_rating_to_py(&self.dx, py)
    }
    /// The caller-declared absolute per-stage capacities, or None.
    #[getter]
    fn stage_capacities_w(&self) -> Option<Vec<f64>> {
        self.dx.stage_capacities_w.clone()
    }
    /// The caller-declared per-stage EIRs, or None.
    #[getter]
    fn stage_eirs(&self) -> Option<Vec<f64>> {
        self.dx.stage_eirs.clone()
    }
    /// The caller-declared speed-control mode, or None.
    #[getter]
    fn speed_control_mode(&self) -> Option<&'static str> {
        self.dx.speed_control_mode.map(speed_control_mode_name)
    }
    /// The caller-declared minimum compressor fraction, or None.
    #[getter]
    fn min_compressor_fraction(&self) -> Option<f64> {
        self.dx.min_compressor_fraction
    }
    /// The caller-declared secondary fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

pub fn mshp_cooler_spec_from_py(hp: &PyMSHPCooler) -> PyResult<EquipmentSpec> {
    heat_pump_cooler_spec(
        &hp.name,
        hp.autosize,
        hp.capacity_w,
        hp.seer,
        hp.zone_id,
        Some(true),
        hp.shr,
        hp.fan_power_w,
        hp.heating_setpoint_c,
        hp.cooling_setpoint_c,
        hp.oversizing_factor,
        &hp.dx,
        &hp.secondary_pf,
    )
}

pub fn mshp_heater_spec_from_py(hp: &PyMSHPHeater) -> PyResult<EquipmentSpec> {
    heat_pump_heater_spec(
        &hp.name,
        hp.autosize,
        hp.capacity_w,
        hp.hspf,
        hp.zone_id,
        Some(true),
        hp.backup_capacity_w,
        hp.backup_fuel.as_deref(),
        hp.backup_fuel_parsed,
        hp.fan_power_w,
        hp.heating_setpoint_c,
        hp.cooling_setpoint_c,
        hp.oversizing_factor,
        hp.cop,
        hp.hp_lockout_temp_c,
        hp.er_lockout_temp_c,
        &hp.dx,
        &hp.secondary_pf,
    )
}

// ---------------------------------------------------------------------------
// MSHPOutdoorUnit / MSHPHead / MultiHeadMiniSplit
// ---------------------------------------------------------------------------

/// One declared multi-head outdoor performance axis, normalized for both the
/// Python read-back and the composition-time resolver parameter bag.
#[derive(Debug, Clone)]
enum MshpOutdoorModelInput {
    Rating {
        rating: HvacRating,
        rated_capacity_w: Option<f64>,
    },
    VrfSysCurve(VrfSysCurveAxisConfig),
    MultispeedStages(MultispeedOutdoorAxisConfig),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MshpOutdoorAxisInput {
    #[serde(default)]
    rating: Option<HvacRating>,
    #[serde(default)]
    rated_capacity_w: Option<f64>,
    #[serde(default)]
    vrf_sys_curve: Option<VrfSysCurveAxisConfig>,
    #[serde(default)]
    multispeed_stages: Option<MshpMultispeedStagesInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MshpMultispeedStagesInput {
    stage_capacities_w: Vec<f64>,
    stage_eirs: Vec<f64>,
    #[serde(default)]
    stage_shrs: Vec<f64>,
    #[serde(default)]
    speed_control_mode: Option<String>,
    #[serde(default)]
    plf_cd: Option<f64>,
    #[serde(default)]
    min_plr: Option<f64>,
    #[serde(default)]
    curves: Option<HvacCurveSetConfig>,
}

fn parse_mshp_defrost_control(token: &str) -> PyResult<DefrostControl> {
    match token {
        "on_demand" => Ok(DefrostControl::OnDemand),
        "timed" => Ok(DefrostControl::Timed),
        "disabled" => Ok(DefrostControl::Disabled),
        other => Err(PyValueError::new_err(format!(
            "MSHPOutdoorUnit: defrost_control must be 'on_demand', 'timed', or 'disabled', got '{other}'"
        ))),
    }
}

fn mshp_defrost_control_name(control: DefrostControl) -> &'static str {
    match control {
        DefrostControl::OnDemand => "on_demand",
        DefrostControl::Timed => "timed",
        DefrostControl::Disabled => "disabled",
    }
}

fn parse_mshp_defrost_strategy(token: &str) -> PyResult<DefrostStrategy> {
    match token {
        "reverse_cycle" => Ok(DefrostStrategy::ReverseCycle),
        "resistive" => Ok(DefrostStrategy::Resistive),
        other => Err(PyValueError::new_err(format!(
            "MSHPOutdoorUnit: defrost_strategy must be 'reverse_cycle' or 'resistive', got '{other}'"
        ))),
    }
}

fn mshp_defrost_strategy_name(strategy: DefrostStrategy) -> &'static str {
    match strategy {
        DefrostStrategy::ReverseCycle => "reverse_cycle",
        DefrostStrategy::Resistive => "resistive",
    }
}

fn parse_mshp_mode_priority(token: &str, master_head_id: Option<String>) -> PyResult<ModePriority> {
    let has_master = master_head_id.is_some();
    let mode = match token {
        "load_priority" => ModePriority::LoadPriority,
        "zone_count_priority" => ModePriority::ZoneCountPriority,
        "master_zone" => {
            let master_head_id = master_head_id.ok_or_else(|| {
                PyValueError::new_err(
                    "MSHPOutdoorUnit: mode_priority='master_zone' requires master_head_id",
                )
            })?;
            if master_head_id.trim().is_empty() {
                return Err(PyValueError::new_err(
                    "MSHPOutdoorUnit: master_head_id must not be empty",
                ));
            }
            ModePriority::MasterZone { master_head_id }
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "MSHPOutdoorUnit: mode_priority must be 'load_priority', 'zone_count_priority', or 'master_zone', got '{other}'"
            )));
        }
    };
    if !matches!(mode, ModePriority::MasterZone { .. }) && has_master {
        return Err(PyValueError::new_err(
            "MSHPOutdoorUnit: master_head_id is only accepted with mode_priority='master_zone'",
        ));
    }
    Ok(mode)
}

fn mshp_mode_priority_name(mode: &ModePriority) -> &'static str {
    match mode {
        ModePriority::LoadPriority => "load_priority",
        ModePriority::ZoneCountPriority => "zone_count_priority",
        ModePriority::MasterZone { .. } => "master_zone",
    }
}

fn parse_mshp_capacity_allocation(token: &str) -> PyResult<CapacityAllocationPolicy> {
    match token {
        "water_filling" => Ok(CapacityAllocationPolicy::WaterFilling),
        "pro_rata" => Ok(CapacityAllocationPolicy::ProRata),
        "priority_order" => Ok(CapacityAllocationPolicy::PriorityOrder),
        other => Err(PyValueError::new_err(format!(
            "MSHPOutdoorUnit: capacity_allocation must be 'water_filling', 'pro_rata', or 'priority_order', got '{other}'"
        ))),
    }
}

fn mshp_capacity_allocation_name(policy: CapacityAllocationPolicy) -> &'static str {
    match policy {
        CapacityAllocationPolicy::WaterFilling => "water_filling",
        CapacityAllocationPolicy::ProRata => "pro_rata",
        CapacityAllocationPolicy::PriorityOrder => "priority_order",
    }
}

fn parse_mshp_axis(value: &Bound<'_, PyAny>, axis: &str) -> PyResult<MshpOutdoorModelInput> {
    let json = python_to_json_value(value)?;
    let input: MshpOutdoorAxisInput = serde_json::from_value(json)
        .map_err(|err| PyValueError::new_err(format!("MSHPOutdoorUnit: {axis}: {err}")))?;
    let choices = usize::from(input.rating.is_some())
        + usize::from(input.vrf_sys_curve.is_some())
        + usize::from(input.multispeed_stages.is_some());
    if choices != 1 {
        return Err(PyValueError::new_err(format!(
            "MSHPOutdoorUnit: {axis} axis must declare exactly one of rating, vrf_sys_curve, or multispeed_stages"
        )));
    }
    if let Some(rating) = input.rating {
        validate_multi_head_rating_supported(rating, axis == "heating")
            .map_err(|err| PyValueError::new_err(format!("MSHPOutdoorUnit: {axis}: {err}")))?;
        if let Some(capacity) = input.rated_capacity_w
            && (!capacity.is_finite() || capacity <= 0.0)
        {
            return Err(PyValueError::new_err(format!(
                "MSHPOutdoorUnit: {axis} rated_capacity_w must be finite and positive, got {capacity}"
            )));
        }
        return Ok(MshpOutdoorModelInput::Rating {
            rating,
            rated_capacity_w: input.rated_capacity_w,
        });
    }
    if let Some(config) = input.vrf_sys_curve {
        if input.rated_capacity_w.is_some() {
            return Err(PyValueError::new_err(format!(
                "MSHPOutdoorUnit: {axis} vrf_sys_curve carries its own rated_capacity_w; remove the separate capacity declaration"
            )));
        }
        let label = format!("Multi Head Mini Split {axis}");
        config
            .validate(&label)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        return Ok(MshpOutdoorModelInput::VrfSysCurve(config));
    }
    let raw = input.multispeed_stages.ok_or_else(|| {
        PyValueError::new_err(format!(
            "MSHPOutdoorUnit: {axis} axis must declare exactly one of rating, vrf_sys_curve, or multispeed_stages"
        ))
    })?;
    if input.rated_capacity_w.is_some() {
        return Err(PyValueError::new_err(format!(
            "MSHPOutdoorUnit: {axis} multispeed_stages carries its own stage_capacities_w; remove the separate capacity declaration"
        )));
    }
    let mut map = Map::new();
    map.insert(
        "stage_capacities_w".into(),
        to_json_value(&raw.stage_capacities_w, "stage_capacities_w")?,
    );
    map.insert(
        "stage_eirs".into(),
        to_json_value(&raw.stage_eirs, "stage_eirs")?,
    );
    map.insert(
        "stage_shrs".into(),
        to_json_value(&raw.stage_shrs, "stage_shrs")?,
    );
    if let Some(mode) = raw.speed_control_mode {
        let mode = parse_speed_control_mode(Some(mode))?
            .ok_or_else(|| PyValueError::new_err("MSHPOutdoorUnit: missing speed_control_mode"))?;
        map.insert(
            "speed_control_mode".into(),
            to_json_value(&mode, "speed_control_mode")?,
        );
    }
    if let Some(plf_cd) = raw.plf_cd {
        map.insert("plf_cd".into(), json!(plf_cd));
    }
    if let Some(min_plr) = raw.min_plr {
        map.insert("min_plr".into(), json!(min_plr));
    }
    if let Some(curves) = raw.curves {
        map.insert("curves".into(), to_json_value(&curves, "curves")?);
    }
    let config: MultispeedOutdoorAxisConfig =
        serde_json::from_value(Value::Object(map)).map_err(|err| {
            PyValueError::new_err(format!("MSHPOutdoorUnit: {axis} multispeed_stages: {err}"))
        })?;
    let label = format!("Multi Head Mini Split {axis}");
    config
        .validate(&label)
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(MshpOutdoorModelInput::MultispeedStages(config))
}

fn parse_optional_mshp_curve(
    value: Option<&Bound<'_, PyAny>>,
    field: &str,
) -> PyResult<Option<CombinationRatioCurveConfig>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let json = python_to_json_value(value)?;
    let curve: CombinationRatioCurveConfig = serde_json::from_value(json)
        .map_err(|err| PyValueError::new_err(format!("MSHPOutdoorUnit: {field}: {err}")))?;
    Ok(Some(curve))
}

fn parse_mshp_coefficients<const N: usize>(
    value: Option<Vec<f64>>,
    field: &str,
) -> PyResult<Option<[f64; N]>> {
    let Some(values) = value else {
        return Ok(None);
    };
    values.try_into().map(Some).map_err(|values: Vec<f64>| {
        PyValueError::new_err(format!(
            "MSHPOutdoorUnit: {field} must have exactly {N} finite coefficients, got {}",
            values.len()
        ))
    })
}

fn dummy_mshp_vrf_axis() -> VrfSysCurveAxisConfig {
    VrfSysCurveAxisConfig {
        rated_capacity_w: 1.0,
        rated_eir: 1.0,
        cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        outdoor_temp_boundary_c: None,
        cap_ft_high: None,
        eir_ft_high: None,
        eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
        eir_fplr_high: None,
        plf_fplr: [0.85, 0.15, 0.0],
        min_plr: 0.25,
    }
}

fn dummy_mshp_head(head_id: &str, zone: &str) -> HeadConfig {
    HeadConfig {
        head_id: head_id.to_string(),
        zone_key: ZoneKey::from(zone),
        heating_capacity_w: 1.0,
        cooling_capacity_w: 1.0,
        rated_shr: 0.8,
        fan_power_w: 0.0,
        airflow_m3_s: None,
        fraction_heat_load_served: 1.0,
        fraction_cool_load_served: 1.0,
        setpoint: HvacSetpointConfig::default(),
        deadband_c: None,
        priority: None,
        latent_degradation_gamma: 0.0,
    }
}

impl MshpOutdoorModelInput {
    fn to_py_value(&self) -> PyResult<Value> {
        let mut map = Map::new();
        match self {
            MshpOutdoorModelInput::Rating {
                rating,
                rated_capacity_w,
            } => {
                map.insert("rating".into(), to_json_value(rating, "rating")?);
                if let Some(capacity) = rated_capacity_w {
                    map.insert("rated_capacity_w".into(), json!(capacity));
                }
            }
            MshpOutdoorModelInput::VrfSysCurve(config) => {
                map.insert(
                    "vrf_sys_curve".into(),
                    to_json_value(config, "vrf_sys_curve")?,
                );
            }
            MshpOutdoorModelInput::MultispeedStages(config) => {
                let mut value = to_json_value(config, "multispeed_stages")?;
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "speed_control_mode".into(),
                        Value::String(speed_control_mode_name(config.speed_control_mode).into()),
                    );
                }
                map.insert("multispeed_stages".into(), value);
            }
        }
        Ok(Value::Object(map))
    }

    fn to_raw_value(&self, axis: &str) -> PyResult<Value> {
        match self {
            MshpOutdoorModelInput::Rating {
                rating,
                rated_capacity_w,
            } => {
                let mut map = Map::new();
                map.insert("model".into(), json!("rating"));
                map.insert("rating".into(), to_json_value(rating, "rating")?);
                if let Some(capacity) = rated_capacity_w {
                    map.insert("rated_capacity_w".into(), json!(capacity));
                }
                Ok(Value::Object(map))
            }
            MshpOutdoorModelInput::VrfSysCurve(config) => {
                let mut value = to_json_value(config, axis)?;
                if let Some(object) = value.as_object_mut() {
                    object.insert("model".into(), json!("vrf_sys_curve"));
                }
                remove_null_fields(&mut value);
                Ok(value)
            }
            MshpOutdoorModelInput::MultispeedStages(config) => {
                let mut value = to_json_value(config, axis)?;
                if let Some(object) = value.as_object_mut() {
                    object.insert("model".into(), json!("multispeed_stages"));
                }
                remove_null_fields(&mut value);
                Ok(value)
            }
        }
    }

    fn to_validation_model(&self) -> OutdoorPerformanceModel {
        match self {
            MshpOutdoorModelInput::VrfSysCurve(config) => {
                OutdoorPerformanceModel::VrfSysCurve(config.clone())
            }
            MshpOutdoorModelInput::MultispeedStages(config) => {
                OutdoorPerformanceModel::MultispeedStages(config.clone())
            }
            MshpOutdoorModelInput::Rating { .. } => {
                OutdoorPerformanceModel::VrfSysCurve(dummy_mshp_vrf_axis())
            }
        }
    }

    fn is_pending_rating(&self) -> bool {
        matches!(self, MshpOutdoorModelInput::Rating { .. })
    }
}

/// Remove absent (`null`) optional fields from a serialized raw resolver
/// payload: Python's spec builder rejects any null parameter value because a
/// null there means a non-finite float was silently nulled. An absent field
/// and a `null` optional field deserialize identically in the resolver.
fn remove_null_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, item| !item.is_null());
            for item in map.values_mut() {
                remove_null_fields(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_null_fields(item);
            }
        }
        _ => {}
    }
}

/// Declared outdoor performance model and shared outdoor-unit settings of a
/// multi-head mini-split. Validated by the same typed configuration rules the
/// manifest and HPXML surfaces use; rating-based axes resolve through the
/// composition-time defaults bridge, never in Python.
#[pyclass(name = "MSHPOutdoorUnit", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMSHPOutdoorUnit {
    cooling: MshpOutdoorModelInput,
    heating: MshpOutdoorModelInput,
    piping_correction_factor_cooling: f64,
    piping_correction_factor_heating: f64,
    mode_priority: ModePriority,
    min_mode_switch_time_s: f64,
    capacity_allocation: CapacityAllocationPolicy,
    defrost: DefrostConfig,
    crankcase_heater_w: f64,
    crankcase_max_temp_c: f64,
    crankcase_capacity_curve_coeffs: Option<[f64; 3]>,
    pan_heater_w: f64,
    pan_heater_temp_c: f64,
    design_combination_ratio: f64,
    cr_curve_cooling: Option<CombinationRatioCurveConfig>,
    cr_curve_heating: Option<CombinationRatioCurveConfig>,
    min_oat_compressor_cooling_c: Option<f64>,
    max_oat_heating_c: Option<f64>,
}

impl PyMSHPOutdoorUnit {
    fn validation_config(&self, heads: Vec<HeadConfig>) -> MultiHeadMiniSplitConfig {
        MultiHeadMiniSplitConfig {
            equipment_id: None,
            heads,
            cooling: self.cooling.to_validation_model(),
            heating: self.heating.to_validation_model(),
            piping_correction_factor_cooling: self.piping_correction_factor_cooling,
            piping_correction_factor_heating: self.piping_correction_factor_heating,
            mode_priority: self.mode_priority.clone(),
            min_mode_switch_time_s: self.min_mode_switch_time_s,
            capacity_allocation_policy: self.capacity_allocation,
            defrost: self.defrost,
            crankcase_heater_w: self.crankcase_heater_w,
            crankcase_max_temp_c: self.crankcase_max_temp_c,
            crankcase_capacity_curve_coeffs: self.crankcase_capacity_curve_coeffs,
            pan_heater_w: self.pan_heater_w,
            pan_heater_temp_c: self.pan_heater_temp_c,
            design_combination_ratio: self.design_combination_ratio,
            cr_curve_cooling: self.cr_curve_cooling.clone(),
            cr_curve_heating: self.cr_curve_heating.clone(),
            min_oat_compressor_cooling_c: self.min_oat_compressor_cooling_c,
            max_oat_heating_c: self.max_oat_heating_c,
            num_compressors: 1,
            heat_recovery: false,
            condenser_type: CondenserType::AirCooled,
            integrated_electric_backup: false,
            continuous_fan: false,
            autosize_heating: false,
            autosize_cooling: false,
        }
    }

    fn validate(&self) -> PyResult<()> {
        let master = match &self.mode_priority {
            ModePriority::MasterZone { master_head_id } => master_head_id.clone(),
            _ => "__head_a".to_string(),
        };
        let second = if master == "__head_b" {
            "__head_a".to_string()
        } else {
            "__head_b".to_string()
        };
        let config = self.validation_config(vec![
            dummy_mshp_head(&master, "__zone_a"),
            dummy_mshp_head(&second, "__zone_b"),
        ]);
        config
            .validate_parts()
            .map_err(|err| PyValueError::new_err(err.to_string()))
    }
}

#[pymethods]
impl PyMSHPOutdoorUnit {
    #[new]
    #[pyo3(signature = (*, cooling, heating, piping_correction_factor_cooling=1.0, piping_correction_factor_heating=1.0, mode_priority="load_priority", master_head_id=None, min_mode_switch_time_s=300.0, capacity_allocation="water_filling", defrost_control="on_demand", defrost_strategy="reverse_cycle", defrost_time_fraction=None, defrost_max_oat_c=None, defrost_capacity_reduction_factor=1.0, defrost_power_w=0.0, defrost_eir_coeffs=None, defrost_resistive_capacity_w=0.0, defrost_resistive_zone_fraction=0.0, defrost_discrete_cycle=false, crankcase_heater_w=15.0, crankcase_max_temp_c=0.0, crankcase_capacity_curve_coeffs=None, pan_heater_w=150.0, pan_heater_temp_c=0.0, design_combination_ratio=1.0, cr_curve_cooling=None, cr_curve_heating=None, min_oat_compressor_cooling_c=None, max_oat_heating_c=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        cooling: &Bound<'_, PyAny>,
        heating: &Bound<'_, PyAny>,
        piping_correction_factor_cooling: f64,
        piping_correction_factor_heating: f64,
        mode_priority: &str,
        master_head_id: Option<String>,
        min_mode_switch_time_s: f64,
        capacity_allocation: &str,
        defrost_control: &str,
        defrost_strategy: &str,
        defrost_time_fraction: Option<f64>,
        defrost_max_oat_c: Option<f64>,
        defrost_capacity_reduction_factor: f64,
        defrost_power_w: f64,
        defrost_eir_coeffs: Option<Vec<f64>>,
        defrost_resistive_capacity_w: f64,
        defrost_resistive_zone_fraction: f64,
        defrost_discrete_cycle: bool,
        crankcase_heater_w: f64,
        crankcase_max_temp_c: f64,
        crankcase_capacity_curve_coeffs: Option<Vec<f64>>,
        pan_heater_w: f64,
        pan_heater_temp_c: f64,
        design_combination_ratio: f64,
        cr_curve_cooling: Option<&Bound<'_, PyAny>>,
        cr_curve_heating: Option<&Bound<'_, PyAny>>,
        min_oat_compressor_cooling_c: Option<f64>,
        max_oat_heating_c: Option<f64>,
    ) -> PyResult<Self> {
        let cooling = parse_mshp_axis(cooling, "cooling")?;
        let heating = parse_mshp_axis(heating, "heating")?;
        let mode_priority = parse_mshp_mode_priority(mode_priority, master_head_id)?;
        let capacity_allocation = parse_mshp_capacity_allocation(capacity_allocation)?;
        let mut defrost = defrost_default_vrf();
        defrost.control = parse_mshp_defrost_control(defrost_control)?;
        defrost.strategy = parse_mshp_defrost_strategy(defrost_strategy)?;
        if let Some(value) = defrost_time_fraction {
            defrost.defrost_time_fraction = value;
        }
        if let Some(value) = defrost_max_oat_c {
            defrost.max_oat_defrost_c = value;
        }
        defrost.capacity_reduction_factor = defrost_capacity_reduction_factor;
        defrost.defrost_power_w = defrost_power_w;
        defrost.defrost_eir_coeffs =
            parse_mshp_coefficients(defrost_eir_coeffs, "defrost_eir_coeffs")?;
        defrost.resistive_defrost_capacity_w = defrost_resistive_capacity_w;
        defrost.resistive_defrost_zone_fraction = defrost_resistive_zone_fraction;
        defrost.defrost_discrete_cycle = defrost_discrete_cycle;
        let crankcase_capacity_curve_coeffs = parse_mshp_coefficients(
            crankcase_capacity_curve_coeffs,
            "crankcase_capacity_curve_coeffs",
        )?;
        let cr_curve_cooling = parse_optional_mshp_curve(cr_curve_cooling, "cr_curve_cooling")?;
        let cr_curve_heating = parse_optional_mshp_curve(cr_curve_heating, "cr_curve_heating")?;
        let outdoor = Self {
            cooling,
            heating,
            piping_correction_factor_cooling,
            piping_correction_factor_heating,
            mode_priority,
            min_mode_switch_time_s,
            capacity_allocation,
            defrost,
            crankcase_heater_w,
            crankcase_max_temp_c,
            crankcase_capacity_curve_coeffs,
            pan_heater_w,
            pan_heater_temp_c,
            design_combination_ratio,
            cr_curve_cooling,
            cr_curve_heating,
            min_oat_compressor_cooling_c,
            max_oat_heating_c,
        };
        outdoor.validate()?;
        Ok(outdoor)
    }

    #[getter]
    fn cooling(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::py_tariff::json_value_to_py(py, &self.cooling.to_py_value()?)
    }

    #[getter]
    fn heating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::py_tariff::json_value_to_py(py, &self.heating.to_py_value()?)
    }

    #[getter]
    fn piping_correction_factor_cooling(&self) -> f64 {
        self.piping_correction_factor_cooling
    }

    #[getter]
    fn piping_correction_factor_heating(&self) -> f64 {
        self.piping_correction_factor_heating
    }

    #[getter]
    fn mode_priority(&self) -> &'static str {
        mshp_mode_priority_name(&self.mode_priority)
    }

    #[getter]
    fn master_head_id(&self) -> Option<&str> {
        match &self.mode_priority {
            ModePriority::MasterZone { master_head_id } => Some(master_head_id.as_str()),
            _ => None,
        }
    }

    #[getter]
    fn min_mode_switch_time_s(&self) -> f64 {
        self.min_mode_switch_time_s
    }

    #[getter]
    fn capacity_allocation(&self) -> &'static str {
        mshp_capacity_allocation_name(self.capacity_allocation)
    }

    #[getter]
    fn defrost_control(&self) -> &'static str {
        mshp_defrost_control_name(self.defrost.control)
    }

    #[getter]
    fn defrost_strategy(&self) -> &'static str {
        mshp_defrost_strategy_name(self.defrost.strategy)
    }

    #[getter]
    fn defrost_time_fraction(&self) -> f64 {
        self.defrost.defrost_time_fraction
    }

    #[getter]
    fn defrost_max_oat_c(&self) -> f64 {
        self.defrost.max_oat_defrost_c
    }

    #[getter]
    fn defrost_capacity_reduction_factor(&self) -> f64 {
        self.defrost.capacity_reduction_factor
    }

    #[getter]
    fn defrost_power_w(&self) -> f64 {
        self.defrost.defrost_power_w
    }

    #[getter]
    fn defrost_eir_coeffs(&self) -> Option<Vec<f64>> {
        self.defrost
            .defrost_eir_coeffs
            .map(|coeffs| coeffs.to_vec())
    }

    #[getter]
    fn defrost_resistive_capacity_w(&self) -> f64 {
        self.defrost.resistive_defrost_capacity_w
    }

    #[getter]
    fn defrost_resistive_zone_fraction(&self) -> f64 {
        self.defrost.resistive_defrost_zone_fraction
    }

    #[getter]
    fn defrost_discrete_cycle(&self) -> bool {
        self.defrost.defrost_discrete_cycle
    }

    #[getter]
    fn crankcase_heater_w(&self) -> f64 {
        self.crankcase_heater_w
    }

    #[getter]
    fn crankcase_max_temp_c(&self) -> f64 {
        self.crankcase_max_temp_c
    }

    #[getter]
    fn crankcase_capacity_curve_coeffs(&self) -> Option<Vec<f64>> {
        self.crankcase_capacity_curve_coeffs
            .map(|coeffs| coeffs.to_vec())
    }

    #[getter]
    fn pan_heater_w(&self) -> f64 {
        self.pan_heater_w
    }

    #[getter]
    fn pan_heater_temp_c(&self) -> f64 {
        self.pan_heater_temp_c
    }

    #[getter]
    fn design_combination_ratio(&self) -> f64 {
        self.design_combination_ratio
    }

    #[getter]
    fn cr_curve_cooling(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        mshp_curve_to_py(py, &self.cr_curve_cooling)
    }

    #[getter]
    fn cr_curve_heating(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        mshp_curve_to_py(py, &self.cr_curve_heating)
    }

    #[getter]
    fn min_oat_compressor_cooling_c(&self) -> Option<f64> {
        self.min_oat_compressor_cooling_c
    }

    #[getter]
    fn max_oat_heating_c(&self) -> Option<f64> {
        self.max_oat_heating_c
    }

    fn __repr__(&self) -> String {
        format!(
            "MSHPOutdoorUnit(mode_priority={:?}, capacity_allocation={:?}, pan_heater_w={})",
            self.mode_priority, self.capacity_allocation, self.pan_heater_w
        )
    }
}

fn mshp_curve_to_py(
    py: Python<'_>,
    curve: &Option<CombinationRatioCurveConfig>,
) -> PyResult<Py<PyAny>> {
    match curve {
        Some(curve) => crate::py_tariff::json_value_to_py(py, &to_json_value(curve, "cr_curve")?),
        None => Ok(py.None()),
    }
}

/// One indoor head of a multi-head mini-split. `zone` names the canonical
/// conditioned indoor zone key; `zone_id` optionally pins the resolved zone
/// id. Capacities left unset are autosized by the dwelling build.
#[pyclass(name = "MSHPHead", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMSHPHead {
    #[pyo3(get)]
    pub head_id: String,
    #[pyo3(get)]
    pub zone: String,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub heating_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub cooling_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub rated_shr: f64,
    #[pyo3(get)]
    pub fan_power_w: f64,
    #[pyo3(get)]
    pub airflow_m3_s: Option<f64>,
    #[pyo3(get)]
    pub fraction_heat_load_served: f64,
    #[pyo3(get)]
    pub fraction_cool_load_served: f64,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub deadband_c: Option<f64>,
    #[pyo3(get)]
    pub min_cycle_time_s: Option<f64>,
    #[pyo3(get)]
    pub min_on_time_s: Option<f64>,
    #[pyo3(get)]
    pub min_off_time_s: Option<f64>,
    #[pyo3(get)]
    pub priority: Option<u32>,
    #[pyo3(get)]
    pub latent_degradation_gamma: f64,
}

impl PyMSHPHead {
    fn to_head_config(&self) -> HeadConfig {
        HeadConfig {
            head_id: self.head_id.clone(),
            zone_key: ZoneKey::from(self.zone.as_str()),
            heating_capacity_w: self.heating_capacity_w.unwrap_or(1.0),
            cooling_capacity_w: self.cooling_capacity_w.unwrap_or(1.0),
            rated_shr: self.rated_shr,
            fan_power_w: self.fan_power_w,
            airflow_m3_s: self.airflow_m3_s,
            fraction_heat_load_served: self.fraction_heat_load_served,
            fraction_cool_load_served: self.fraction_cool_load_served,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: self.heating_setpoint_c,
                cooling_setpoint_c: self.cooling_setpoint_c,
                min_cycle_time_s: self.min_cycle_time_s,
                min_on_time_s: self.min_on_time_s,
                min_off_time_s: self.min_off_time_s,
                ..HvacSetpointConfig::default()
            },
            deadband_c: self.deadband_c,
            priority: self.priority,
            latent_degradation_gamma: self.latent_degradation_gamma,
        }
    }

    fn to_raw_value(&self) -> PyResult<Value> {
        let mut map = Map::new();
        map.insert("head_id".into(), json!(self.head_id));
        map.insert("zone_key".into(), json!(self.zone));
        insert_opt(&mut map, "heating_capacity_w", self.heating_capacity_w);
        insert_opt(&mut map, "cooling_capacity_w", self.cooling_capacity_w);
        map.insert("rated_shr".into(), json!(self.rated_shr));
        map.insert("fan_power_w".into(), json!(self.fan_power_w));
        insert_opt(&mut map, "airflow_m3_s", self.airflow_m3_s);
        map.insert(
            "fraction_heat_load_served".into(),
            json!(self.fraction_heat_load_served),
        );
        map.insert(
            "fraction_cool_load_served".into(),
            json!(self.fraction_cool_load_served),
        );
        let setpoint = HvacSetpointConfig {
            heating_setpoint_c: self.heating_setpoint_c,
            cooling_setpoint_c: self.cooling_setpoint_c,
            min_cycle_time_s: self.min_cycle_time_s,
            min_on_time_s: self.min_on_time_s,
            min_off_time_s: self.min_off_time_s,
            ..HvacSetpointConfig::default()
        };
        map.insert("setpoint".into(), to_json_value(&setpoint, "setpoint")?);
        insert_opt(&mut map, "deadband_c", self.deadband_c);
        insert_opt(&mut map, "priority", self.priority);
        map.insert(
            "latent_degradation_gamma".into(),
            json!(self.latent_degradation_gamma),
        );
        Ok(Value::Object(map))
    }
}

#[pymethods]
impl PyMSHPHead {
    #[new]
    #[pyo3(signature = (head_id, zone, *, rated_shr, fan_power_w, zone_id=None, heating_capacity_w=None, cooling_capacity_w=None, airflow_m3_s=None, fraction_heat_load_served=1.0, fraction_cool_load_served=1.0, heating_setpoint_c=None, cooling_setpoint_c=None, deadband_c=None, min_cycle_time_s=None, min_on_time_s=None, min_off_time_s=None, priority=None, latent_degradation_gamma=0.0))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        head_id: String,
        zone: String,
        rated_shr: f64,
        fan_power_w: f64,
        zone_id: Option<&Bound<'_, PyAny>>,
        heating_capacity_w: Option<f64>,
        cooling_capacity_w: Option<f64>,
        airflow_m3_s: Option<f64>,
        fraction_heat_load_served: f64,
        fraction_cool_load_served: f64,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        deadband_c: Option<f64>,
        min_cycle_time_s: Option<f64>,
        min_on_time_s: Option<f64>,
        min_off_time_s: Option<f64>,
        priority: Option<u32>,
        latent_degradation_gamma: f64,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "MSHPHead: zone_id")?;
        if zone_id == Some(0) {
            return Err(PyValueError::new_err("MSHPHead: zone_id must be >= 1"));
        }
        for (name, value) in [
            ("heating_capacity_w", heating_capacity_w),
            ("cooling_capacity_w", cooling_capacity_w),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(PyValueError::new_err(format!(
                    "MSHPHead: {name} must be finite and positive, got {value}"
                )));
            }
        }
        if let Some(airflow) = airflow_m3_s
            && (!airflow.is_finite() || airflow <= 0.0)
        {
            return Err(PyValueError::new_err(format!(
                "MSHPHead: airflow_m3_s must be finite and positive, got {airflow}"
            )));
        }
        let head = Self {
            head_id,
            zone,
            zone_id,
            heating_capacity_w,
            cooling_capacity_w,
            rated_shr,
            fan_power_w,
            airflow_m3_s,
            fraction_heat_load_served,
            fraction_cool_load_served,
            heating_setpoint_c,
            cooling_setpoint_c,
            deadband_c,
            min_cycle_time_s,
            min_on_time_s,
            min_off_time_s,
            priority,
            latent_degradation_gamma,
        };
        head.to_head_config()
            .validate(0)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(head)
    }

    fn __repr__(&self) -> String {
        format!(
            "MSHPHead(head_id={:?}, zone={:?}, priority={:?})",
            self.head_id, self.zone, self.priority
        )
    }
}

/// A complete multi-head mini-split equipment declaration: one shared outdoor
/// unit serving `N >= 2` indoor heads on unique conditioned zones.
#[pyclass(name = "MultiHeadMiniSplit", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMultiHeadMiniSplit {
    pub name: String,
    pub outdoor: PyMSHPOutdoorUnit,
    pub heads: Vec<PyMSHPHead>,
    pub electrical_bus_id: Option<u16>,
}

#[pymethods]
impl PyMultiHeadMiniSplit {
    #[new]
    #[pyo3(signature = (name, outdoor, heads, *, electrical_bus_id=None))]
    fn new(
        name: String,
        outdoor: PyRef<'_, PyMSHPOutdoorUnit>,
        heads: Vec<PyRef<'_, PyMSHPHead>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let outdoor = (*outdoor).clone();
        let heads: Vec<PyMSHPHead> = heads.into_iter().map(|head| (*head).clone()).collect();
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "MultiHeadMiniSplit: electrical_bus_id")?;
        if name.trim().is_empty() {
            return Err(PyValueError::new_err(
                "MultiHeadMiniSplit: name must not be empty",
            ));
        }
        if heads.len() < 2 {
            return Err(PyValueError::new_err(format!(
                "Multi Head Mini Split requires at least two indoor heads; got {}",
                heads.len()
            )));
        }
        let validation_heads = heads.iter().map(PyMSHPHead::to_head_config).collect();
        let config = outdoor.validation_config(validation_heads);
        let explicit_axes =
            !outdoor.cooling.is_pending_rating() && !outdoor.heating.is_pending_rating();
        let all_capacities_declared = heads
            .iter()
            .all(|head| head.heating_capacity_w.is_some() && head.cooling_capacity_w.is_some());
        if explicit_axes && all_capacities_declared {
            config
                .validate()
                .map_err(|err| PyValueError::new_err(err.to_string()))?;
        } else {
            config
                .validate_parts()
                .map_err(|err| PyValueError::new_err(err.to_string()))?;
        }
        Ok(Self {
            name,
            outdoor,
            heads,
            electrical_bus_id,
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    #[getter]
    fn outdoor(&self) -> PyMSHPOutdoorUnit {
        self.outdoor.clone()
    }

    #[getter]
    fn heads(&self) -> Vec<PyMSHPHead> {
        self.heads.clone()
    }

    #[getter]
    fn electrical_bus_id(&self) -> Option<u16> {
        self.electrical_bus_id
    }

    fn __repr__(&self) -> String {
        format!(
            "MultiHeadMiniSplit(name={:?}, heads={})",
            self.name,
            self.heads.len()
        )
    }
}

/// Lower a Python `MultiHeadMiniSplit` declaration into the canonical
/// `"Multi Head Mini Split"` composition spec. Heads are sorted by ascending
/// resolved `(ZoneId, head_id)` so declaration order never reaches the
/// resolver; a rating-based or capacity-deferred axis stays raw for the
/// composition-time defaults bridge.
pub fn multi_head_spec_from_py(
    declaration: &PyMultiHeadMiniSplit,
    building: &Building,
) -> PyResult<EquipmentSpec> {
    let mut ordered: Vec<(u16, &PyMSHPHead)> = Vec::with_capacity(declaration.heads.len());
    for head in &declaration.heads {
        let zone_key = ZoneKey::from(head.zone.as_str());
        let zone_index = building.zone_index_by_key(&zone_key).ok_or_else(|| {
            PyValueError::new_err(format!(
                "MultiHeadMiniSplit: head '{}' references unknown zone '{}'",
                head.head_id, head.zone
            ))
        })?;
        let resolved = u16::try_from(zone_index + 1).map_err(|_| {
            PyValueError::new_err(format!(
                "MultiHeadMiniSplit: zone '{}' exceeds the u16 zone range",
                head.zone
            ))
        })?;
        let zone = &building.zones[zone_index];
        if zone.kind != SpaceKind::Indoor || zone.conditioning != Conditioning::Conditioned {
            return Err(PyValueError::new_err(format!(
                "zone '{}': a Multi Head Mini Split head requires a conditioned indoor zone",
                head.zone
            )));
        }
        if let Some(explicit) = head.zone_id
            && explicit != resolved
        {
            return Err(PyValueError::new_err(format!(
                "MultiHeadMiniSplit: head '{}' zone_id {explicit} does not match zone '{}' id {resolved}",
                head.head_id, head.zone
            )));
        }
        ordered.push((resolved, head));
    }
    ordered.sort_by(|(zone_a, head_a), (zone_b, head_b)| {
        zone_a
            .cmp(zone_b)
            .then_with(|| head_a.head_id.cmp(&head_b.head_id))
    });
    if ordered.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(PyValueError::new_err(
            "MultiHeadMiniSplit: every head must bind a unique conditioned indoor zone",
        ));
    }
    let head_zone_keys: Vec<ZoneKey> = ordered
        .iter()
        .map(|(_, head)| ZoneKey::from(head.zone.as_str()))
        .collect();
    let mut params = Map::new();
    let raw_heads = ordered
        .iter()
        .map(|(_, head)| head.to_raw_value())
        .collect::<PyResult<Vec<_>>>()?;
    params.insert("heads".into(), Value::Array(raw_heads));
    params.insert(
        "cooling".into(),
        declaration.outdoor.cooling.to_raw_value("cooling")?,
    );
    params.insert(
        "heating".into(),
        declaration.outdoor.heating.to_raw_value("heating")?,
    );
    params.insert(
        "piping_correction_factor_cooling".into(),
        json!(declaration.outdoor.piping_correction_factor_cooling),
    );
    params.insert(
        "piping_correction_factor_heating".into(),
        json!(declaration.outdoor.piping_correction_factor_heating),
    );
    params.insert(
        "mode_priority".into(),
        to_json_value(&declaration.outdoor.mode_priority, "mode_priority")?,
    );
    params.insert(
        "min_mode_switch_time_s".into(),
        json!(declaration.outdoor.min_mode_switch_time_s),
    );
    params.insert(
        "capacity_allocation_policy".into(),
        to_json_value(
            &declaration.outdoor.capacity_allocation,
            "capacity_allocation_policy",
        )?,
    );
    params.insert(
        "defrost".into(),
        to_json_value(&declaration.outdoor.defrost, "defrost")?,
    );
    params.insert(
        "crankcase_heater_w".into(),
        json!(declaration.outdoor.crankcase_heater_w),
    );
    params.insert(
        "crankcase_max_temp_c".into(),
        json!(declaration.outdoor.crankcase_max_temp_c),
    );
    if let Some(coeffs) = declaration.outdoor.crankcase_capacity_curve_coeffs {
        params.insert("crankcase_capacity_curve_coeffs".into(), json!(coeffs));
    }
    params.insert(
        "pan_heater_w".into(),
        json!(declaration.outdoor.pan_heater_w),
    );
    params.insert(
        "pan_heater_temp_c".into(),
        json!(declaration.outdoor.pan_heater_temp_c),
    );
    params.insert(
        "design_combination_ratio".into(),
        json!(declaration.outdoor.design_combination_ratio),
    );
    if let Some(curve) = &declaration.outdoor.cr_curve_cooling {
        let mut value = to_json_value(curve, "cr_curve_cooling")?;
        remove_null_fields(&mut value);
        params.insert("cr_curve_cooling".into(), value);
    }
    if let Some(curve) = &declaration.outdoor.cr_curve_heating {
        let mut value = to_json_value(curve, "cr_curve_heating")?;
        remove_null_fields(&mut value);
        params.insert("cr_curve_heating".into(), value);
    }
    insert_opt(
        &mut params,
        "min_oat_compressor_cooling_c",
        declaration.outdoor.min_oat_compressor_cooling_c,
    );
    insert_opt(
        &mut params,
        "max_oat_heating_c",
        declaration.outdoor.max_oat_heating_c,
    );
    let mut spec = make_spec(
        "Multi Head Mini Split",
        &declaration.name,
        FuelType::Electric,
        params,
        None,
    )?;
    spec.head_zone_keys = head_zone_keys;
    Ok(spec)
}

// ---------------------------------------------------------------------------
// GSHPHeater / GSHPCooler
// ---------------------------------------------------------------------------

/// Ground-loop borehole geometry and circulation-pump fields shared by the two
/// ground-source heat pump wrappers.
#[derive(Debug, Clone, Default)]
struct GroundLoopFields {
    borehole_depth_m: Option<f64>,
    borehole_radius_m: Option<f64>,
    borehole_shank_spacing_m: Option<f64>,
    number_of_boreholes: Option<u32>,
    borehole_soil_conductivity_w_per_m_k: Option<f64>,
    borehole_soil_diffusivity_m2_per_day: Option<f64>,
    borehole_grout_conductivity_w_per_m_k: Option<f64>,
    borehole_pipe_outer_radius_m: Option<f64>,
    borehole_pipe_inner_radius_m: Option<f64>,
    borehole_pipe_conductivity_w_per_m_k: Option<f64>,
    pump_loop_depth_m: Option<f64>,
    pump_pipe_diameter_m: Option<f64>,
    pump_flow_rate_m3_per_s: Option<f64>,
    pump_efficiency: Option<f64>,
    pump_motor_efficiency: Option<f64>,
    pump_system_head_loss_m: Option<f64>,
}

impl GroundLoopFields {
    fn insert_params(&self, params: &mut Map<String, Value>) {
        for (key, value) in [
            ("borehole_depth_m", self.borehole_depth_m),
            ("borehole_radius_m", self.borehole_radius_m),
            ("borehole_shank_spacing_m", self.borehole_shank_spacing_m),
            (
                "borehole_soil_conductivity_w_per_m_k",
                self.borehole_soil_conductivity_w_per_m_k,
            ),
            (
                "borehole_soil_diffusivity_m2_per_day",
                self.borehole_soil_diffusivity_m2_per_day,
            ),
            (
                "borehole_grout_conductivity_w_per_m_k",
                self.borehole_grout_conductivity_w_per_m_k,
            ),
            (
                "borehole_pipe_outer_radius_m",
                self.borehole_pipe_outer_radius_m,
            ),
            (
                "borehole_pipe_inner_radius_m",
                self.borehole_pipe_inner_radius_m,
            ),
            (
                "borehole_pipe_conductivity_w_per_m_k",
                self.borehole_pipe_conductivity_w_per_m_k,
            ),
            ("pump_loop_depth_m", self.pump_loop_depth_m),
            ("pump_pipe_diameter_m", self.pump_pipe_diameter_m),
            ("pump_flow_rate_m3_per_s", self.pump_flow_rate_m3_per_s),
            ("pump_efficiency", self.pump_efficiency),
            ("pump_motor_efficiency", self.pump_motor_efficiency),
            ("pump_system_head_loss_m", self.pump_system_head_loss_m),
        ] {
            insert_opt(params, key, value);
        }
        insert_opt(params, "number_of_boreholes", self.number_of_boreholes);
    }

    fn apply_to_common(&self, common: &mut HeatPumpCommonConfig) {
        common.borehole_depth_m = self.borehole_depth_m;
        common.borehole_radius_m = self.borehole_radius_m;
        common.borehole_shank_spacing_m = self.borehole_shank_spacing_m;
        common.number_of_boreholes = self.number_of_boreholes;
        common.borehole_soil_conductivity_w_per_m_k = self.borehole_soil_conductivity_w_per_m_k;
        common.borehole_soil_diffusivity_m2_per_day = self.borehole_soil_diffusivity_m2_per_day;
        common.borehole_grout_conductivity_w_per_m_k = self.borehole_grout_conductivity_w_per_m_k;
        common.borehole_pipe_outer_radius_m = self.borehole_pipe_outer_radius_m;
        common.borehole_pipe_inner_radius_m = self.borehole_pipe_inner_radius_m;
        common.borehole_pipe_conductivity_w_per_m_k = self.borehole_pipe_conductivity_w_per_m_k;
        common.pump_loop_depth_m = self.pump_loop_depth_m;
        common.pump_pipe_diameter_m = self.pump_pipe_diameter_m;
        common.pump_flow_rate_m3_per_s = self.pump_flow_rate_m3_per_s;
        common.pump_efficiency = self.pump_efficiency;
        common.pump_motor_efficiency = self.pump_motor_efficiency;
        common.pump_system_head_loss_m = self.pump_system_head_loss_m;
    }
}

fn positive_ground_field(
    context: &str,
    field: &str,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<f64>> {
    let parsed = crate::utils::optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = parsed
        && v <= 0.0
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be finite and positive, got {v}"
        )));
    }
    Ok(parsed)
}

fn non_negative_ground_field(
    context: &str,
    field: &str,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<f64>> {
    let parsed = crate::utils::optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = parsed
        && v < 0.0
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be finite and non-negative, got {v}"
        )));
    }
    Ok(parsed)
}

fn efficiency_ground_field(
    context: &str,
    field: &str,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<f64>> {
    let parsed = crate::utils::optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = parsed
        && (v <= 0.0 || v > 1.0)
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be finite and in (0, 1], got {v}"
        )));
    }
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
fn parse_ground_loop_fields(
    context: &str,
    borehole_depth_m: Option<&Bound<'_, PyAny>>,
    borehole_radius_m: Option<&Bound<'_, PyAny>>,
    borehole_shank_spacing_m: Option<&Bound<'_, PyAny>>,
    number_of_boreholes: Option<u32>,
    borehole_soil_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
    borehole_soil_diffusivity_m2_per_day: Option<&Bound<'_, PyAny>>,
    borehole_grout_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
    borehole_pipe_outer_radius_m: Option<&Bound<'_, PyAny>>,
    borehole_pipe_inner_radius_m: Option<&Bound<'_, PyAny>>,
    borehole_pipe_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
    pump_loop_depth_m: Option<&Bound<'_, PyAny>>,
    pump_pipe_diameter_m: Option<&Bound<'_, PyAny>>,
    pump_flow_rate_m3_per_s: Option<&Bound<'_, PyAny>>,
    pump_efficiency: Option<&Bound<'_, PyAny>>,
    pump_motor_efficiency: Option<&Bound<'_, PyAny>>,
    pump_system_head_loss_m: Option<&Bound<'_, PyAny>>,
) -> PyResult<GroundLoopFields> {
    if number_of_boreholes == Some(0) {
        return Err(PyValueError::new_err(format!(
            "{context}: number_of_boreholes must be positive"
        )));
    }
    Ok(GroundLoopFields {
        borehole_depth_m: positive_ground_field(context, "borehole_depth_m", borehole_depth_m)?,
        borehole_radius_m: positive_ground_field(context, "borehole_radius_m", borehole_radius_m)?,
        borehole_shank_spacing_m: positive_ground_field(
            context,
            "borehole_shank_spacing_m",
            borehole_shank_spacing_m,
        )?,
        number_of_boreholes,
        borehole_soil_conductivity_w_per_m_k: positive_ground_field(
            context,
            "borehole_soil_conductivity_w_per_m_k",
            borehole_soil_conductivity_w_per_m_k,
        )?,
        borehole_soil_diffusivity_m2_per_day: positive_ground_field(
            context,
            "borehole_soil_diffusivity_m2_per_day",
            borehole_soil_diffusivity_m2_per_day,
        )?,
        borehole_grout_conductivity_w_per_m_k: positive_ground_field(
            context,
            "borehole_grout_conductivity_w_per_m_k",
            borehole_grout_conductivity_w_per_m_k,
        )?,
        borehole_pipe_outer_radius_m: positive_ground_field(
            context,
            "borehole_pipe_outer_radius_m",
            borehole_pipe_outer_radius_m,
        )?,
        borehole_pipe_inner_radius_m: positive_ground_field(
            context,
            "borehole_pipe_inner_radius_m",
            borehole_pipe_inner_radius_m,
        )?,
        borehole_pipe_conductivity_w_per_m_k: positive_ground_field(
            context,
            "borehole_pipe_conductivity_w_per_m_k",
            borehole_pipe_conductivity_w_per_m_k,
        )?,
        pump_loop_depth_m: positive_ground_field(context, "pump_loop_depth_m", pump_loop_depth_m)?,
        pump_pipe_diameter_m: positive_ground_field(
            context,
            "pump_pipe_diameter_m",
            pump_pipe_diameter_m,
        )?,
        pump_flow_rate_m3_per_s: positive_ground_field(
            context,
            "pump_flow_rate_m3_per_s",
            pump_flow_rate_m3_per_s,
        )?,
        pump_efficiency: efficiency_ground_field(context, "pump_efficiency", pump_efficiency)?,
        pump_motor_efficiency: efficiency_ground_field(
            context,
            "pump_motor_efficiency",
            pump_motor_efficiency,
        )?,
        pump_system_head_loss_m: non_negative_ground_field(
            context,
            "pump_system_head_loss_m",
            pump_system_head_loss_m,
        )?,
    })
}

/// Ground-source (water-to-air) heat pump in heating mode (`GSHP Heater`).
/// Supports autosizing when `autosize=True`.
#[pyclass(name = "GSHPHeater", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGSHPHeater {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub cop: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub backup_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub backup_fuel: Option<String>,
    pub(crate) backup_fuel_parsed: Option<FuelType>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    #[pyo3(get)]
    pub hp_lockout_temp_c: Option<f64>,
    #[pyo3(get)]
    pub er_lockout_temp_c: Option<f64>,
    ground: GroundLoopFields,
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyGSHPHeater {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, cop=None, zone_id=None, backup_capacity_w=None, backup_fuel=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, hp_lockout_temp_c=None, er_lockout_temp_c=None, borehole_depth_m=None, borehole_radius_m=None, borehole_shank_spacing_m=None, number_of_boreholes=None, borehole_soil_conductivity_w_per_m_k=None, borehole_soil_diffusivity_m2_per_day=None, borehole_grout_conductivity_w_per_m_k=None, borehole_pipe_outer_radius_m=None, borehole_pipe_inner_radius_m=None, borehole_pipe_conductivity_w_per_m_k=None, pump_loop_depth_m=None, pump_pipe_diameter_m=None, pump_flow_rate_m3_per_s=None, pump_efficiency=None, pump_motor_efficiency=None, pump_system_head_loss_m=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        cop: Option<&Bound<'_, PyAny>>,
        zone_id: Option<&Bound<'_, PyAny>>,
        backup_capacity_w: Option<f64>,
        backup_fuel: Option<String>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        hp_lockout_temp_c: Option<&Bound<'_, PyAny>>,
        er_lockout_temp_c: Option<&Bound<'_, PyAny>>,
        borehole_depth_m: Option<&Bound<'_, PyAny>>,
        borehole_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_shank_spacing_m: Option<&Bound<'_, PyAny>>,
        number_of_boreholes: Option<u32>,
        borehole_soil_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        borehole_soil_diffusivity_m2_per_day: Option<&Bound<'_, PyAny>>,
        borehole_grout_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        borehole_pipe_outer_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_pipe_inner_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_pipe_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        pump_loop_depth_m: Option<&Bound<'_, PyAny>>,
        pump_pipe_diameter_m: Option<&Bound<'_, PyAny>>,
        pump_flow_rate_m3_per_s: Option<&Bound<'_, PyAny>>,
        pump_efficiency: Option<&Bound<'_, PyAny>>,
        pump_motor_efficiency: Option<&Bound<'_, PyAny>>,
        pump_system_head_loss_m: Option<&Bound<'_, PyAny>>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "GSHPHeater: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "GSHPHeater: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "GSHPHeater: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "GSHPHeater: capacity_w must be positive and finite",
            ));
        }
        let cop = crate::utils::optional_finite_f64(cop, "GSHPHeater: cop")?;
        if let Some(v) = cop
            && v <= 0.0
        {
            return Err(PyValueError::new_err(
                "GSHPHeater: cop must be positive and finite",
            ));
        }
        let hp_lockout_temp_c =
            crate::utils::optional_finite_f64(hp_lockout_temp_c, "GSHPHeater: hp_lockout_temp_c")?;
        let er_lockout_temp_c =
            crate::utils::optional_finite_f64(er_lockout_temp_c, "GSHPHeater: er_lockout_temp_c")?;
        if let Some(v) = backup_capacity_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "GSHPHeater: backup_capacity_w must be finite and non-negative",
            ));
        }
        if let Some(v) = fan_power_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "GSHPHeater: fan_power_w must be finite and non-negative",
            ));
        }
        let backup_fuel_parsed = parse_fuel_type(backup_fuel.as_deref())?;
        let ground = parse_ground_loop_fields(
            "GSHPHeater",
            borehole_depth_m,
            borehole_radius_m,
            borehole_shank_spacing_m,
            number_of_boreholes,
            borehole_soil_conductivity_w_per_m_k,
            borehole_soil_diffusivity_m2_per_day,
            borehole_grout_conductivity_w_per_m_k,
            borehole_pipe_outer_radius_m,
            borehole_pipe_inner_radius_m,
            borehole_pipe_conductivity_w_per_m_k,
            pump_loop_depth_m,
            pump_pipe_diameter_m,
            pump_flow_rate_m3_per_s,
            pump_efficiency,
            pump_motor_efficiency,
            pump_system_head_loss_m,
        )?;
        let secondary_pf =
            parse_secondary_pf("GSHPHeater", secondary_pf, SecondaryMotor::FanAndPump)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            cop,
            zone_id,
            backup_capacity_w,
            backup_fuel,
            backup_fuel_parsed,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            hp_lockout_temp_c,
            er_lockout_temp_c,
            ground,
            secondary_pf,
        })
    }

    /// The number of boreholes in the ground loop, or None.
    #[getter]
    fn number_of_boreholes(&self) -> Option<u32> {
        self.ground.number_of_boreholes
    }

    #[getter]
    fn borehole_depth_m(&self) -> Option<f64> {
        self.ground.borehole_depth_m
    }
    #[getter]
    fn borehole_radius_m(&self) -> Option<f64> {
        self.ground.borehole_radius_m
    }
    #[getter]
    fn borehole_shank_spacing_m(&self) -> Option<f64> {
        self.ground.borehole_shank_spacing_m
    }
    #[getter]
    fn borehole_soil_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_soil_conductivity_w_per_m_k
    }
    #[getter]
    fn borehole_soil_diffusivity_m2_per_day(&self) -> Option<f64> {
        self.ground.borehole_soil_diffusivity_m2_per_day
    }
    #[getter]
    fn borehole_grout_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_grout_conductivity_w_per_m_k
    }
    #[getter]
    fn borehole_pipe_outer_radius_m(&self) -> Option<f64> {
        self.ground.borehole_pipe_outer_radius_m
    }
    #[getter]
    fn borehole_pipe_inner_radius_m(&self) -> Option<f64> {
        self.ground.borehole_pipe_inner_radius_m
    }
    #[getter]
    fn borehole_pipe_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_pipe_conductivity_w_per_m_k
    }
    #[getter]
    fn pump_loop_depth_m(&self) -> Option<f64> {
        self.ground.pump_loop_depth_m
    }
    #[getter]
    fn pump_pipe_diameter_m(&self) -> Option<f64> {
        self.ground.pump_pipe_diameter_m
    }
    #[getter]
    fn pump_flow_rate_m3_per_s(&self) -> Option<f64> {
        self.ground.pump_flow_rate_m3_per_s
    }
    #[getter]
    fn pump_efficiency(&self) -> Option<f64> {
        self.ground.pump_efficiency
    }
    #[getter]
    fn pump_motor_efficiency(&self) -> Option<f64> {
        self.ground.pump_motor_efficiency
    }
    #[getter]
    fn pump_system_head_loss_m(&self) -> Option<f64> {
        self.ground.pump_system_head_loss_m
    }

    /// The caller-declared secondary motor power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }

    fn __repr__(&self) -> String {
        format!(
            "GSHPHeater(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
}

pub fn gshp_heater_spec_from_py(hp: &PyGSHPHeater) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    if hp.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", hp.capacity_w);
    insert_opt(&mut params, "efficiency_cop", hp.cop);
    insert_opt(&mut params, "hp_lockout_temp_c", hp.hp_lockout_temp_c);
    insert_opt(&mut params, "er_lockout_temp_c", hp.er_lockout_temp_c);
    insert_opt(&mut params, "zone_id", hp.zone_id);
    insert_opt(&mut params, "backup_capacity_w", hp.backup_capacity_w);
    if let Some(fuel) = hp.backup_fuel.as_deref() {
        params.insert("backup_fuel".into(), json!(fuel));
    }
    insert_opt(&mut params, "fan_power_w", hp.fan_power_w);
    insert_opt(&mut params, "heating_setpoint_c", hp.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", hp.cooling_setpoint_c);
    if hp.autosize
        && let Some(v) = hp.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }
    hp.ground.insert_params(&mut params);
    insert_secondary_pf_params(&mut params, &hp.secondary_pf)?;

    let typed_config = if hp.autosize {
        None
    } else {
        let mut common = HeatPumpCommonConfig {
            heating_capacity_w: hp.capacity_w,
            heating_eir: hp.cop.map(|cop| 1.0 / cop),
            zone_id: hp.zone_id,
            backup_capacity_w: hp.backup_capacity_w,
            backup_fuel: hp.backup_fuel_parsed,
            fan_power_w: hp.fan_power_w,
            setpoint: setpoint_config(hp.heating_setpoint_c, hp.cooling_setpoint_c),
            secondary_pf: hp.secondary_pf,
            ..HeatPumpCommonConfig::default()
        };
        hp.ground.apply_to_common(&mut common);
        let cfg = HeatPumpHeaterConfig {
            common,
            hp_lockout_temp_c: hp.hp_lockout_temp_c,
            er_lockout_temp_c: hp.er_lockout_temp_c,
            ..HeatPumpHeaterConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(hp.name.clone(), "GSHP Heater".to_string(), cfg)
                .map_err(|e| PyValueError::new_err(e.to_string()))?,
        )
    };

    make_spec(
        "GSHP Heater",
        &hp.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

/// Ground-source (water-to-air) heat pump in cooling mode (`GSHP Cooler`).
/// Supports autosizing when `autosize=True`.
#[pyclass(name = "GSHPCooler", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGSHPCooler {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eer: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub shr: Option<f64>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    ground: GroundLoopFields,
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyGSHPCooler {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eer=None, zone_id=None, shr=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, borehole_depth_m=None, borehole_radius_m=None, borehole_shank_spacing_m=None, number_of_boreholes=None, borehole_soil_conductivity_w_per_m_k=None, borehole_soil_diffusivity_m2_per_day=None, borehole_grout_conductivity_w_per_m_k=None, borehole_pipe_outer_radius_m=None, borehole_pipe_inner_radius_m=None, borehole_pipe_conductivity_w_per_m_k=None, pump_loop_depth_m=None, pump_pipe_diameter_m=None, pump_flow_rate_m3_per_s=None, pump_efficiency=None, pump_motor_efficiency=None, pump_system_head_loss_m=None, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eer: Option<&Bound<'_, PyAny>>,
        zone_id: Option<&Bound<'_, PyAny>>,
        shr: Option<f64>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        borehole_depth_m: Option<&Bound<'_, PyAny>>,
        borehole_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_shank_spacing_m: Option<&Bound<'_, PyAny>>,
        number_of_boreholes: Option<u32>,
        borehole_soil_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        borehole_soil_diffusivity_m2_per_day: Option<&Bound<'_, PyAny>>,
        borehole_grout_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        borehole_pipe_outer_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_pipe_inner_radius_m: Option<&Bound<'_, PyAny>>,
        borehole_pipe_conductivity_w_per_m_k: Option<&Bound<'_, PyAny>>,
        pump_loop_depth_m: Option<&Bound<'_, PyAny>>,
        pump_pipe_diameter_m: Option<&Bound<'_, PyAny>>,
        pump_flow_rate_m3_per_s: Option<&Bound<'_, PyAny>>,
        pump_efficiency: Option<&Bound<'_, PyAny>>,
        pump_motor_efficiency: Option<&Bound<'_, PyAny>>,
        pump_system_head_loss_m: Option<&Bound<'_, PyAny>>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "GSHPCooler: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "GSHPCooler: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "GSHPCooler: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "GSHPCooler: capacity_w must be positive and finite",
            ));
        }
        let eer = crate::utils::optional_finite_f64(eer, "GSHPCooler: eer")?;
        if let Some(v) = eer
            && v <= 0.0
        {
            return Err(PyValueError::new_err(
                "GSHPCooler: eer must be positive and finite",
            ));
        }
        if let Some(v) = shr
            && (!v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(PyValueError::new_err(
                "GSHPCooler: shr must be finite and in [0, 1]",
            ));
        }
        if let Some(v) = fan_power_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "GSHPCooler: fan_power_w must be finite and non-negative",
            ));
        }
        let ground = parse_ground_loop_fields(
            "GSHPCooler",
            borehole_depth_m,
            borehole_radius_m,
            borehole_shank_spacing_m,
            number_of_boreholes,
            borehole_soil_conductivity_w_per_m_k,
            borehole_soil_diffusivity_m2_per_day,
            borehole_grout_conductivity_w_per_m_k,
            borehole_pipe_outer_radius_m,
            borehole_pipe_inner_radius_m,
            borehole_pipe_conductivity_w_per_m_k,
            pump_loop_depth_m,
            pump_pipe_diameter_m,
            pump_flow_rate_m3_per_s,
            pump_efficiency,
            pump_motor_efficiency,
            pump_system_head_loss_m,
        )?;
        let secondary_pf =
            parse_secondary_pf("GSHPCooler", secondary_pf, SecondaryMotor::FanAndPump)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eer,
            zone_id,
            shr,
            fan_power_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            ground,
            secondary_pf,
        })
    }

    /// The number of boreholes in the ground loop, or None.
    #[getter]
    fn number_of_boreholes(&self) -> Option<u32> {
        self.ground.number_of_boreholes
    }

    #[getter]
    fn borehole_depth_m(&self) -> Option<f64> {
        self.ground.borehole_depth_m
    }
    #[getter]
    fn borehole_radius_m(&self) -> Option<f64> {
        self.ground.borehole_radius_m
    }
    #[getter]
    fn borehole_shank_spacing_m(&self) -> Option<f64> {
        self.ground.borehole_shank_spacing_m
    }
    #[getter]
    fn borehole_soil_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_soil_conductivity_w_per_m_k
    }
    #[getter]
    fn borehole_soil_diffusivity_m2_per_day(&self) -> Option<f64> {
        self.ground.borehole_soil_diffusivity_m2_per_day
    }
    #[getter]
    fn borehole_grout_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_grout_conductivity_w_per_m_k
    }
    #[getter]
    fn borehole_pipe_outer_radius_m(&self) -> Option<f64> {
        self.ground.borehole_pipe_outer_radius_m
    }
    #[getter]
    fn borehole_pipe_inner_radius_m(&self) -> Option<f64> {
        self.ground.borehole_pipe_inner_radius_m
    }
    #[getter]
    fn borehole_pipe_conductivity_w_per_m_k(&self) -> Option<f64> {
        self.ground.borehole_pipe_conductivity_w_per_m_k
    }
    #[getter]
    fn pump_loop_depth_m(&self) -> Option<f64> {
        self.ground.pump_loop_depth_m
    }
    #[getter]
    fn pump_pipe_diameter_m(&self) -> Option<f64> {
        self.ground.pump_pipe_diameter_m
    }
    #[getter]
    fn pump_flow_rate_m3_per_s(&self) -> Option<f64> {
        self.ground.pump_flow_rate_m3_per_s
    }
    #[getter]
    fn pump_efficiency(&self) -> Option<f64> {
        self.ground.pump_efficiency
    }
    #[getter]
    fn pump_motor_efficiency(&self) -> Option<f64> {
        self.ground.pump_motor_efficiency
    }
    #[getter]
    fn pump_system_head_loss_m(&self) -> Option<f64> {
        self.ground.pump_system_head_loss_m
    }

    /// The caller-declared secondary motor power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }

    fn __repr__(&self) -> String {
        format!(
            "GSHPCooler(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
}

pub fn gshp_cooler_spec_from_py(hp: &PyGSHPCooler) -> PyResult<EquipmentSpec> {
    let eer = hp.eer.unwrap_or(18.0);
    let cooling_eir = BTU_PER_HR_PER_W / eer;
    let mut params = Map::new();
    if hp.autosize {
        params.insert("autosize_cooling".into(), json!(true));
    }
    insert_opt(&mut params, "cooling_capacity_w", hp.capacity_w);
    insert_opt(&mut params, "efficiency_eer", hp.eer);
    params.insert("cooling_eir".into(), json!(cooling_eir));
    insert_opt(&mut params, "zone_id", hp.zone_id);
    insert_opt(&mut params, "shr", hp.shr);
    insert_opt(&mut params, "fan_power_w", hp.fan_power_w);
    insert_opt(&mut params, "heating_setpoint_c", hp.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", hp.cooling_setpoint_c);
    if hp.autosize
        && let Some(v) = hp.oversizing_factor
    {
        params.insert("autosize_cooling_factor".into(), json!(v));
    }
    hp.ground.insert_params(&mut params);
    insert_secondary_pf_params(&mut params, &hp.secondary_pf)?;

    let typed_config = if hp.autosize {
        None
    } else {
        let mut common = HeatPumpCommonConfig {
            cooling_capacity_w: hp.capacity_w,
            cooling_eir: Some(cooling_eir),
            zone_id: hp.zone_id,
            shr: hp.shr,
            fan_power_w: hp.fan_power_w,
            setpoint: setpoint_config(hp.heating_setpoint_c, hp.cooling_setpoint_c),
            secondary_pf: hp.secondary_pf,
            ..HeatPumpCommonConfig::default()
        };
        hp.ground.apply_to_common(&mut common);
        let cfg = HeatPumpCoolerConfig {
            common,
            ..HeatPumpCoolerConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(hp.name.clone(), "GSHP Cooler".to_string(), cfg)
                .map_err(|e| PyValueError::new_err(e.to_string()))?,
        )
    };

    make_spec(
        "GSHP Cooler",
        &hp.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// ElectricBaseboard
// ---------------------------------------------------------------------------

/// Electric baseboard (resistive) heating equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "ElectricBaseboard", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyElectricBaseboard {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eir: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
}

#[pymethods]
impl PyElectricBaseboard {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eir=None, zone_id=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eir: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "ElectricBaseboard: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ElectricBaseboard: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "ElectricBaseboard: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricBaseboard: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = eir
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricBaseboard: eir must be positive and finite",
            ));
        }
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eir,
            zone_id,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ElectricBaseboard(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
}

pub fn baseboard_spec_from_py(bb: &PyElectricBaseboard) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let eir = bb.eir.unwrap_or(1.0);

    if bb.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", bb.capacity_w);
    params.insert("eir".into(), json!(eir));
    insert_opt(&mut params, "zone_id", bb.zone_id);
    insert_opt(&mut params, "heating_setpoint_c", bb.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", bb.cooling_setpoint_c);
    if bb.autosize
        && let Some(v) = bb.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }

    let typed_config = if bb.autosize {
        None
    } else {
        let cfg = ElectricBaseboardConfig {
            capacity_w: bb.capacity_w.unwrap(),
            eir,
            zone_id: bb.zone_id,
            setpoint: setpoint_config(bb.heating_setpoint_c, bb.cooling_setpoint_c),
            ..ElectricBaseboardConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(bb.name.clone(), "Electric Baseboard".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(
        "Electric Baseboard",
        &bb.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// IdealHVAC
// ---------------------------------------------------------------------------

/// Ideal (load-based) HVAC with no physical equipment model. Supports autosizing when `autosize=True`.
#[pyclass(name = "IdealHVAC", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyIdealHVAC {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub heating_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub cooling_capacity_w: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub deadband_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
}

#[pymethods]
impl PyIdealHVAC {
    #[new]
    #[pyo3(signature = (name, autosize=false, zone_id=None, heating_capacity_w=None, cooling_capacity_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, deadband_c=None, oversizing_factor=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        zone_id: Option<&Bound<'_, PyAny>>,
        heating_capacity_w: Option<f64>,
        cooling_capacity_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        deadband_c: Option<f64>,
        oversizing_factor: Option<f64>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "IdealHVAC: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "IdealHVAC: electrical_bus_id")?;
        if !autosize && heating_capacity_w.is_none() && cooling_capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "IdealHVAC: at least one of heating_capacity_w or cooling_capacity_w is required when autosize=False",
            ));
        }
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            zone_id,
            heating_capacity_w,
            cooling_capacity_w,
            heating_setpoint_c,
            cooling_setpoint_c,
            deadband_c,
            oversizing_factor,
        })
    }

    fn __repr__(&self) -> String {
        format!("IdealHVAC(name={:?})", self.name)
    }
}

pub fn ideal_hvac_spec_from_py(ih: &PyIdealHVAC) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();

    if ih.autosize {
        params.insert("autosize_heating".into(), json!(true));
        params.insert("autosize_cooling".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", ih.heating_capacity_w);
    insert_opt(&mut params, "cooling_capacity_w", ih.cooling_capacity_w);
    insert_opt(&mut params, "zone_id", ih.zone_id);
    insert_opt(&mut params, "heating_setpoint_c", ih.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", ih.cooling_setpoint_c);
    insert_opt(&mut params, "deadband_c", ih.deadband_c);
    if ih.autosize
        && let Some(v) = ih.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
        params.insert("autosize_cooling_factor".into(), json!(v));
    }

    let typed_config = if ih.autosize {
        None
    } else {
        let cfg = IdealHvacConfig {
            heating_capacity_w: ih.heating_capacity_w,
            cooling_capacity_w: ih.cooling_capacity_w,
            zone_id: ih.zone_id,
            deadband_c: ih.deadband_c,
            setpoint: setpoint_config(ih.heating_setpoint_c, ih.cooling_setpoint_c),
            ..IdealHvacConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(ih.name.clone(), "Ideal HVAC".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(
        "Ideal HVAC",
        &ih.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// GasBoiler
// ---------------------------------------------------------------------------

/// Gas-fired boiler heating equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "GasBoiler", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyGasBoiler {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub afue: Option<f64>,
    /// The fuel the boiler burns. A combustion boiler accepts `Gas`,
    /// `Propane`, `Oil`, `Wood`, `Coal`, and `WoodPellet`; `Electric` and
    /// `NoFuel` are rejected at construction.
    #[pyo3(get)]
    pub fuel_type: PyFuelType,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
}

#[pymethods]
impl PyGasBoiler {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, afue=None, zone_id=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, electrical_bus_id=None, *, fuel_type=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        afue: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        fuel_type: Option<PyFuelType>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "GasBoiler: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "GasBoiler: electrical_bus_id")?;
        let fuel_type = fuel_type.unwrap_or(PyFuelType::Gas);
        if matches!(fuel_type, PyFuelType::Electric | PyFuelType::NoFuel) {
            return Err(PyValueError::new_err(format!(
                "GasBoiler: fuel_type must be a combustion fuel \
                 (Gas, Propane, Oil, Wood, Coal, WoodPellet), got {fuel_type:?}"
            )));
        }
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "GasBoiler: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "GasBoiler: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = afue
            && (v <= 0.0 || v > 1.0)
        {
            return Err(PyValueError::new_err(
                "GasBoiler: afue must be between 0 and 1",
            ));
        }
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            afue,
            fuel_type,
            zone_id,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "GasBoiler(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
}

pub fn gas_boiler_spec_from_py(gb: &PyGasBoiler) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let fuel_type: FuelType = gb.fuel_type.into();
    params.insert("fuel_type".into(), json!(fuel_type));

    if gb.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", gb.capacity_w);
    insert_opt(&mut params, "efficiency_afue", gb.afue);
    insert_opt(&mut params, "zone_id", gb.zone_id);
    insert_opt(&mut params, "heating_setpoint_c", gb.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", gb.cooling_setpoint_c);
    if gb.autosize
        && let Some(v) = gb.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }

    let typed_config = if gb.autosize {
        None
    } else {
        let cfg = GasBoilerConfig {
            capacity_w: gb.capacity_w.unwrap(),
            afue: gb.afue.unwrap_or(0.80),
            fuel_type,
            zone_id: gb.zone_id,
            setpoint: setpoint_config(gb.heating_setpoint_c, gb.cooling_setpoint_c),
            ..GasBoilerConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(gb.name.clone(), "Gas Boiler".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec("Gas Boiler", &gb.name, fuel_type, params, typed_config)
}

// ---------------------------------------------------------------------------
// ElectricBoiler
// ---------------------------------------------------------------------------

/// Electric boiler heating equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "ElectricBoiler", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyElectricBoiler {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eir: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared secondary circulation pump power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyElectricBoiler {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eir=None, zone_id=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, secondary_pf=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eir: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "ElectricBoiler: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ElectricBoiler: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "ElectricBoiler: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricBoiler: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = eir
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricBoiler: eir must be positive and finite",
            ));
        }
        let secondary_pf =
            parse_secondary_pf("ElectricBoiler", secondary_pf, SecondaryMotor::PumpOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eir,
            zone_id,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ElectricBoiler(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared secondary circulation pump power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

pub fn electric_boiler_spec_from_py(eb: &PyElectricBoiler) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let eir = eb.eir.unwrap_or(1.0);

    if eb.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", eb.capacity_w);
    params.insert("eir".into(), json!(eir));
    insert_opt(&mut params, "zone_id", eb.zone_id);
    insert_opt(&mut params, "heating_setpoint_c", eb.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", eb.cooling_setpoint_c);
    if eb.autosize
        && let Some(v) = eb.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }
    insert_secondary_pf_params(&mut params, &eb.secondary_pf)?;

    let typed_config = if eb.autosize {
        None
    } else {
        let cfg = ElectricBoilerConfig {
            capacity_w: eb.capacity_w.unwrap(),
            eir,
            zone_id: eb.zone_id,
            setpoint: setpoint_config(eb.heating_setpoint_c, eb.cooling_setpoint_c),
            secondary_pf: eb.secondary_pf,
            ..ElectricBoilerConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(eb.name.clone(), "Electric Boiler".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(
        "Electric Boiler",
        &eb.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

// ---------------------------------------------------------------------------
// ElectricFurnace
// ---------------------------------------------------------------------------

/// Electric furnace heating equipment. Supports autosizing when `autosize=True`.
#[pyclass(name = "ElectricFurnace", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyElectricFurnace {
    #[pyo3(get)]
    pub name: String,
    /// The electrical bus this equipment is wired to. `None` (the default)
    /// is the main utility service bus; a non-main id places the equipment
    /// behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub autosize: bool,
    #[pyo3(get)]
    pub capacity_w: Option<f64>,
    #[pyo3(get)]
    pub eir: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub fan_power_w: Option<f64>,
    /// Specific fan power [W/(m^3/s)], the SI form of HPXML's
    /// `FanPowerWattsPerCFM`. Takes precedence over `fan_power_w`.
    #[pyo3(get)]
    pub fan_power_w_per_m3_s: Option<f64>,
    #[pyo3(get)]
    pub heating_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub cooling_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub oversizing_factor: Option<f64>,
    /// The caller-declared secondary blower fan power-factor override.
    pub(crate) secondary_pf: Option<SecondaryMotorPfConfig>,
}

#[pymethods]
impl PyElectricFurnace {
    #[new]
    #[pyo3(signature = (name, autosize=true, capacity_w=None, eir=None, zone_id=None, fan_power_w=None, heating_setpoint_c=None, cooling_setpoint_c=None, oversizing_factor=None, *, secondary_pf=None, electrical_bus_id=None, fan_power_w_per_m3_s=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        autosize: bool,
        capacity_w: Option<f64>,
        eir: Option<f64>,
        zone_id: Option<&Bound<'_, PyAny>>,
        fan_power_w: Option<f64>,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        oversizing_factor: Option<f64>,
        secondary_pf: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        fan_power_w_per_m3_s: Option<f64>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "ElectricFurnace: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ElectricFurnace: electrical_bus_id")?;
        if !autosize && capacity_w.is_none() {
            return Err(PyValueError::new_err(
                "ElectricFurnace: capacity_w is required when autosize=False",
            ));
        }
        if let Some(v) = capacity_w
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricFurnace: capacity_w must be positive and finite",
            ));
        }
        if let Some(v) = eir
            && (v <= 0.0 || !v.is_finite())
        {
            return Err(PyValueError::new_err(
                "ElectricFurnace: eir must be positive and finite",
            ));
        }
        if let Some(v) = fan_power_w
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "ElectricFurnace: fan_power_w must be finite and non-negative",
            ));
        }
        if let Some(v) = fan_power_w_per_m3_s
            && (!v.is_finite() || v < 0.0)
        {
            return Err(PyValueError::new_err(
                "ElectricFurnace: fan_power_w_per_m3_s must be finite and non-negative",
            ));
        }
        let secondary_pf =
            parse_secondary_pf("ElectricFurnace", secondary_pf, SecondaryMotor::FanOnly)?;
        Ok(Self {
            electrical_bus_id,
            name,
            autosize,
            capacity_w,
            eir,
            zone_id,
            fan_power_w,
            fan_power_w_per_m3_s,
            heating_setpoint_c,
            cooling_setpoint_c,
            oversizing_factor,
            secondary_pf,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ElectricFurnace(name={:?}, autosize={}, capacity_w={:?})",
            self.name, self.autosize, self.capacity_w
        )
    }
    /// The caller-declared secondary blower fan power-factor override, or None.
    #[getter]
    fn secondary_pf(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        secondary_pf_to_py(py, &self.secondary_pf)
    }
}

pub fn electric_furnace_spec_from_py(ef: &PyElectricFurnace) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    let eir = ef.eir.unwrap_or(1.0);

    if ef.autosize {
        params.insert("autosize_heating".into(), json!(true));
    }
    insert_opt(&mut params, "heating_capacity_w", ef.capacity_w);
    params.insert("eir".into(), json!(eir));
    insert_opt(&mut params, "zone_id", ef.zone_id);
    insert_opt(&mut params, "fan_power_w", ef.fan_power_w);
    insert_opt(&mut params, "fan_power_w_per_m3_s", ef.fan_power_w_per_m3_s);
    insert_opt(&mut params, "heating_setpoint_c", ef.heating_setpoint_c);
    insert_opt(&mut params, "cooling_setpoint_c", ef.cooling_setpoint_c);
    if ef.autosize
        && let Some(v) = ef.oversizing_factor
    {
        params.insert("autosize_heating_factor".into(), json!(v));
    }
    insert_secondary_pf_params(&mut params, &ef.secondary_pf)?;

    let typed_config = if ef.autosize {
        None
    } else {
        let cfg = ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            capacity_w: ef.capacity_w.unwrap(),
            eir,
            zone_id: ef.zone_id,
            fan_power_w: ef.fan_power_w,
            fan_power_w_per_m3_s: ef.fan_power_w_per_m3_s,
            setpoint: setpoint_config(ef.heating_setpoint_c, ef.cooling_setpoint_c),
            secondary_pf: ef.secondary_pf,
            ..ElectricFurnaceConfig::default()
        };
        Some(
            EquipmentConfig::from_typed(ef.name.clone(), "Electric Furnace".to_string(), cfg)
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyValueError, _>(e.to_string()))?,
        )
    };

    make_spec(
        "Electric Furnace",
        &ef.name,
        FuelType::Electric,
        params,
        typed_config,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Python heat-pump heater builder converts the default and explicit
    /// `HSPF` through the 47 F gross rated regression, and rejects an
    /// out-of-domain `hspf` instead of defaulting.
    #[test]
    fn heat_pump_heater_spec_uses_the_47f_regression() {
        let dx = DxExtensions::default();
        let expected = ashp_single_speed_hspf_to_eir_47(8.2).expect("8.2 HSPF converts");

        let default_spec = heat_pump_heater_spec(
            "ASHP Heater",
            false,
            Some(10_000.0),
            None,
            None,
            Some(false),
            Some(5_000.0),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &dx,
            &None,
        )
        .expect("the default-HSPF heater spec builds");
        assert_eq!(
            default_spec.parameters.get("heating_eir"),
            Some(&json!(expected)),
            "the default HSPF 8.2 must carry the 47 F rated EIR"
        );

        let explicit_spec = heat_pump_heater_spec(
            "ASHP Heater",
            false,
            Some(10_000.0),
            Some(8.2),
            None,
            Some(false),
            Some(5_000.0),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &dx,
            &None,
        )
        .expect("the explicit-HSPF heater spec builds");
        assert_eq!(
            explicit_spec.parameters.get("efficiency_hspf"),
            Some(&json!(8.2)),
            "an explicit HSPF reaches the resolver as efficiency_hspf"
        );
        assert!(
            explicit_spec.parameters.get("heating_eir").is_none(),
            "an explicit HSPF must resolve through the regression, not a baked EIR"
        );

        let err = heat_pump_heater_spec(
            "ASHP Heater",
            false,
            Some(10_000.0),
            Some(0.0),
            None,
            Some(false),
            Some(5_000.0),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &dx,
            &None,
        )
        .expect_err("an invalid hspf must fail closed");
        assert!(err.to_string().contains("hspf"), "got: {err}");
    }

    #[test]
    fn measured_stage_eirs_supply_omitted_scalar_eir() {
        let dx = DxExtensions {
            stage_capacities_w: Some(vec![6_000.0, 9_000.0]),
            stage_eirs: Some(vec![0.30, 0.25]),
            ..DxExtensions::default()
        };
        let ac = PyAirConditioner {
            name: "Measured AC".to_string(),
            autosize: false,
            capacity_w: None,
            eir: None,
            seer: None,
            zone_id: None,
            shr: None,
            number_of_speeds: None,
            fan_power_w: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            oversizing_factor: None,
            dx: dx.clone(),
            secondary_pf: None,
            electrical_bus_id: None,
        };
        let mut specs = vec![(ac_spec_from_py(&ac).expect("AC spec"), "eir")];
        for is_mini_split in [false, true] {
            specs.push((
                heat_pump_cooler_spec(
                    "Measured Cooler",
                    false,
                    None,
                    None,
                    None,
                    Some(is_mini_split),
                    None,
                    None,
                    None,
                    None,
                    None,
                    &dx,
                    &None,
                )
                .expect("cooler spec"),
                "cooling_eir",
            ));
            specs.push((
                heat_pump_heater_spec(
                    "Measured Heater",
                    false,
                    None,
                    None,
                    None,
                    Some(is_mini_split),
                    Some(5_000.0),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    &dx,
                    &None,
                )
                .expect("heater spec"),
                "heating_eir",
            ));
        }

        for (mut spec, scalar_key) in specs {
            hares_input::resolve_dx_spec_with_defaults(
                &mut spec,
                &hares_input::DefaultsStore::default(),
                &mut Vec::new(),
            )
            .expect("measured stage table resolves without rating data");
            assert_eq!(
                spec.parameters.get(scalar_key),
                Some(&json!(0.25)),
                "{} must derive its omitted scalar EIR from the final measured stage",
                spec.name
            );
        }
    }

    #[test]
    fn autosized_ground_source_specs_preserve_borehole_count() {
        let ground = GroundLoopFields {
            number_of_boreholes: Some(4),
            ..GroundLoopFields::default()
        };
        let heater = PyGSHPHeater {
            name: "GH".to_string(),
            electrical_bus_id: None,
            autosize: true,
            capacity_w: None,
            cop: Some(3.6),
            zone_id: Some(1),
            backup_capacity_w: None,
            backup_fuel: None,
            backup_fuel_parsed: None,
            fan_power_w: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            oversizing_factor: None,
            hp_lockout_temp_c: None,
            er_lockout_temp_c: None,
            ground: ground.clone(),
            secondary_pf: None,
        };
        let cooler = PyGSHPCooler {
            name: "GC".to_string(),
            electrical_bus_id: None,
            autosize: true,
            capacity_w: None,
            eer: Some(20.0),
            zone_id: Some(1),
            shr: None,
            fan_power_w: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            oversizing_factor: None,
            ground,
            secondary_pf: None,
        };

        let mut heater_spec = gshp_heater_spec_from_py(&heater).expect("GSHP heater spec");
        heater_spec
            .parameters
            .insert("heating_capacity_w".to_string(), json!(12_000.0));
        let rebuilt_heater = hares_input::hpxml::resolve_hvac::rebuild_hvac_typed_config(
            "GSHP Heater",
            &heater_spec.parameters,
            &hares_input::hpxml::resolve_hvac::DuctDseParams::default(),
        )
        .expect("autosized GSHP heater rebuild");
        let heater_config: HeatPumpHeaterConfig =
            rebuilt_heater.typed().expect("heater typed config");
        assert_eq!(heater_config.common.number_of_boreholes, Some(4));

        let mut cooler_spec = gshp_cooler_spec_from_py(&cooler).expect("GSHP cooler spec");
        cooler_spec
            .parameters
            .insert("cooling_capacity_w".to_string(), json!(10_000.0));
        let rebuilt_cooler = hares_input::hpxml::resolve_hvac::rebuild_hvac_typed_config(
            "GSHP Cooler",
            &cooler_spec.parameters,
            &hares_input::hpxml::resolve_hvac::DuctDseParams::default(),
        )
        .expect("autosized GSHP cooler rebuild");
        let cooler_config: HeatPumpCoolerConfig =
            rebuilt_cooler.typed().expect("cooler typed config");
        assert_eq!(cooler_config.common.number_of_boreholes, Some(4));
    }

    #[test]
    fn room_ac_spec_leaves_separate_fan_power_absent() {
        let ac = PyRoomAC {
            name: "Room AC".to_string(),
            electrical_bus_id: None,
            autosize: false,
            capacity_w: Some(3_500.0),
            eir: Some(0.3),
            eer: None,
            zone_id: Some(1),
            shr: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            oversizing_factor: None,
            dx: DxExtensions::default(),
            secondary_pf: None,
        };
        let spec = room_ac_spec_from_py(&ac).expect("the RoomAC spec builds");
        let typed = spec
            .typed_config
            .as_ref()
            .expect("a scalar RoomAC carries its typed config");
        let cfg: hares_equipment::hvac::cooling_config::RoomAcConfig =
            typed.typed().expect("the typed payload is a RoomAcConfig");
        assert_eq!(
            cfg.fan_power_w_per_m3_s, None,
            "Python RoomAC construction must leave separate blower power absent"
        );
    }
}
