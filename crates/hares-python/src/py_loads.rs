//! Python bindings for the typed fuel-switching appliance configs.

use hares_input::EquipmentSpec;
use hares_types::FuelType;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBool;
use serde_json::{Map, json};

use crate::py_enums::PyFuelType;
use crate::utils::{insert_opt, make_spec, optional_finite_f64, optional_strict_u16};

fn required_electric_or_combustion(context: &str, fuel: FuelType) -> PyResult<FuelType> {
    if fuel == FuelType::None {
        return Err(PyValueError::new_err(format!(
            "{context}: fuel_type must be Electric or a combustion fuel, got NoFuel"
        )));
    }
    Ok(fuel)
}

fn optional_non_negative(
    value: Option<&Bound<'_, PyAny>>,
    context: &str,
    field: &str,
) -> PyResult<Option<f64>> {
    let value = optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = value
        && v < 0.0
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be non-negative and finite"
        )));
    }
    Ok(value)
}

fn optional_positive(
    value: Option<&Bound<'_, PyAny>>,
    context: &str,
    field: &str,
) -> PyResult<Option<f64>> {
    let value = optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = value
        && v <= 0.0
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be positive and finite"
        )));
    }
    Ok(value)
}

fn optional_fraction(
    value: Option<&Bound<'_, PyAny>>,
    context: &str,
    field: &str,
) -> PyResult<Option<f64>> {
    let value = optional_finite_f64(value, &format!("{context}: {field}"))?;
    if let Some(v) = value
        && !(0.0..=1.0).contains(&v)
    {
        return Err(PyValueError::new_err(format!(
            "{context}: {field} must be within [0, 1]"
        )));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// CookingRange
// ---------------------------------------------------------------------------

/// Gas or electric/induction cooking range (`Cooking Range`).
#[pyclass(name = "CookingRange", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyCookingRange {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub fuel_type: PyFuelType,
    #[pyo3(get)]
    pub is_induction: bool,
    #[pyo3(get)]
    pub annual_electric_j: Option<f64>,
    #[pyo3(get)]
    pub annual_gas_j: Option<f64>,
    #[pyo3(get)]
    pub active_power_w: Option<f64>,
    #[pyo3(get)]
    pub active_duration_s: Option<f64>,
    #[pyo3(get)]
    pub cooldown_duration_s: Option<f64>,
    #[pyo3(get)]
    pub sensible_gain_fraction: Option<f64>,
    #[pyo3(get)]
    pub latent_gain_fraction: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub usage_multiplier: Option<f64>,
}

#[pymethods]
impl PyCookingRange {
    #[new]
    #[pyo3(signature = (name, *, fuel_type=None, is_induction=false, annual_electric_j=None, annual_gas_j=None, active_power_w=None, active_duration_s=None, cooldown_duration_s=None, sensible_gain_fraction=None, latent_gain_fraction=None, zone_id=None, usage_multiplier=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        fuel_type: Option<PyFuelType>,
        is_induction: bool,
        annual_electric_j: Option<&Bound<'_, PyAny>>,
        annual_gas_j: Option<&Bound<'_, PyAny>>,
        active_power_w: Option<&Bound<'_, PyAny>>,
        active_duration_s: Option<&Bound<'_, PyAny>>,
        cooldown_duration_s: Option<&Bound<'_, PyAny>>,
        sensible_gain_fraction: Option<&Bound<'_, PyAny>>,
        latent_gain_fraction: Option<&Bound<'_, PyAny>>,
        zone_id: Option<&Bound<'_, PyAny>>,
        usage_multiplier: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let fuel_type = fuel_type.unwrap_or(PyFuelType::Electric);
        required_electric_or_combustion("CookingRange", fuel_type.into())?;
        let zone_id = optional_strict_u16(zone_id, "CookingRange: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "CookingRange: electrical_bus_id")?;
        let annual_electric_j =
            optional_non_negative(annual_electric_j, "CookingRange", "annual_electric_j")?;
        let annual_gas_j = optional_non_negative(annual_gas_j, "CookingRange", "annual_gas_j")?;
        let active_power_w =
            optional_non_negative(active_power_w, "CookingRange", "active_power_w")?;
        let active_duration_s =
            optional_positive(active_duration_s, "CookingRange", "active_duration_s")?;
        let cooldown_duration_s =
            optional_non_negative(cooldown_duration_s, "CookingRange", "cooldown_duration_s")?;
        let sensible_gain_fraction = optional_fraction(
            sensible_gain_fraction,
            "CookingRange",
            "sensible_gain_fraction",
        )?;
        let latent_gain_fraction =
            optional_fraction(latent_gain_fraction, "CookingRange", "latent_gain_fraction")?;
        if let (Some(sensible), Some(latent)) = (sensible_gain_fraction, latent_gain_fraction)
            && sensible + latent > 1.0
        {
            return Err(PyValueError::new_err(
                "CookingRange: sensible_gain_fraction + latent_gain_fraction must not exceed 1",
            ));
        }
        let usage_multiplier =
            optional_non_negative(usage_multiplier, "CookingRange", "usage_multiplier")?;
        Ok(Self {
            name,
            electrical_bus_id,
            fuel_type,
            is_induction,
            annual_electric_j,
            annual_gas_j,
            active_power_w,
            active_duration_s,
            cooldown_duration_s,
            sensible_gain_fraction,
            latent_gain_fraction,
            zone_id,
            usage_multiplier,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "CookingRange(name={:?}, fuel_type={:?}, is_induction={})",
            self.name, self.fuel_type, self.is_induction
        )
    }
}

pub fn cooking_range_spec_from_py(
    range: &PyCookingRange,
    building: &hares_input::Building,
) -> PyResult<EquipmentSpec> {
    let fuel_type: FuelType = range.fuel_type.into();
    let multiplier = range.usage_multiplier.unwrap_or(1.0);
    let (base_electric, base_gas) =
        if range.annual_electric_j.is_none() && range.annual_gas_j.is_none() {
            hares_input::hpxml::default_cooking_range_annual_energy(
                building,
                fuel_type,
                range.is_induction,
            )
            .map_err(|err| PyValueError::new_err(format!("CookingRange: {err}")))?
        } else {
            (range.annual_electric_j, range.annual_gas_j)
        };
    let annual_electric_j = base_electric.map(|j| j * multiplier);
    let annual_gas_j = base_gas.map(|j| j * multiplier);
    let (default_sensible, default_latent) =
        hares_input::hpxml::default_gain_fractions("Cooking Range", fuel_type)
            .expect("Cooking Range has default gain fractions");
    let sensible = range.sensible_gain_fraction.unwrap_or(default_sensible);
    // HPXML supplies the class's latent default only alongside its sensible
    // default. A sensible-only declaration leaves latent gain absent (zero).
    let latent = match (range.sensible_gain_fraction, range.latent_gain_fraction) {
        (Some(_), None) => 0.0,
        (_, latent) => latent.unwrap_or(default_latent),
    };

    let mut params = Map::new();
    params.insert("fuel_type".into(), json!(fuel_type));
    insert_opt(&mut params, "annual_electric_j", annual_electric_j);
    insert_opt(&mut params, "annual_gas_j", annual_gas_j);
    insert_opt(
        &mut params,
        "active_power_w",
        range.active_power_w.map(|watts| watts * multiplier),
    );
    insert_opt(&mut params, "active_duration_s", range.active_duration_s);
    insert_opt(
        &mut params,
        "cooldown_duration_s",
        range.cooldown_duration_s,
    );
    params.insert("sensible_gain_fraction".into(), json!(sensible));
    params.insert("latent_gain_fraction".into(), json!(latent));
    params.insert(
        "radiant_share_of_sensible".into(),
        json!(
            hares_input::hpxml::default_radiant_share("Cooking Range")
                .expect("Cooking Range has a default radiant share")
        ),
    );
    insert_opt(&mut params, "zone_id", range.zone_id);

    make_spec("Cooking Range", &range.name, fuel_type, params, None)
}

// ---------------------------------------------------------------------------
// ClothesDryer
// ---------------------------------------------------------------------------

/// Gas or electric/heat-pump clothes dryer (`Clothes Dryer`).
#[pyclass(name = "ClothesDryer", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyClothesDryer {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub fuel_type: PyFuelType,
    #[pyo3(get)]
    pub combined_energy_factor: Option<f64>,
    #[pyo3(get)]
    pub vented: bool,
    #[pyo3(get)]
    pub annual_electric_j: Option<f64>,
    #[pyo3(get)]
    pub annual_gas_j: Option<f64>,
    #[pyo3(get)]
    pub active_power_w: Option<f64>,
    #[pyo3(get)]
    pub active_duration_s: Option<f64>,
    #[pyo3(get)]
    pub sensible_gain_fraction: Option<f64>,
    #[pyo3(get)]
    pub latent_gain_fraction: Option<f64>,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
    #[pyo3(get)]
    pub usage_multiplier: Option<f64>,
}

#[pymethods]
impl PyClothesDryer {
    #[new]
    #[pyo3(signature = (name, *, fuel_type=None, combined_energy_factor=None, vented=true, annual_electric_j=None, annual_gas_j=None, active_power_w=None, active_duration_s=None, sensible_gain_fraction=None, latent_gain_fraction=None, zone_id=None, usage_multiplier=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        fuel_type: Option<PyFuelType>,
        combined_energy_factor: Option<&Bound<'_, PyAny>>,
        vented: bool,
        annual_electric_j: Option<&Bound<'_, PyAny>>,
        annual_gas_j: Option<&Bound<'_, PyAny>>,
        active_power_w: Option<&Bound<'_, PyAny>>,
        active_duration_s: Option<&Bound<'_, PyAny>>,
        sensible_gain_fraction: Option<&Bound<'_, PyAny>>,
        latent_gain_fraction: Option<&Bound<'_, PyAny>>,
        zone_id: Option<&Bound<'_, PyAny>>,
        usage_multiplier: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let fuel_type = fuel_type.unwrap_or(PyFuelType::Electric);
        let rust_fuel: FuelType = fuel_type.into();
        required_electric_or_combustion("ClothesDryer", rust_fuel)?;
        let zone_id = optional_strict_u16(zone_id, "ClothesDryer: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "ClothesDryer: electrical_bus_id")?;
        if rust_fuel != FuelType::Electric && !vented {
            return Err(PyValueError::new_err(
                "ClothesDryer: a fuel-fired clothes dryer must be vented to outdoors",
            ));
        }
        let combined_energy_factor = optional_positive(
            combined_energy_factor,
            "ClothesDryer",
            "combined_energy_factor",
        )?;
        let annual_electric_j =
            optional_non_negative(annual_electric_j, "ClothesDryer", "annual_electric_j")?;
        let annual_gas_j = optional_non_negative(annual_gas_j, "ClothesDryer", "annual_gas_j")?;
        let active_power_w =
            optional_non_negative(active_power_w, "ClothesDryer", "active_power_w")?;
        let active_duration_s =
            optional_positive(active_duration_s, "ClothesDryer", "active_duration_s")?;
        let sensible_gain_fraction = optional_fraction(
            sensible_gain_fraction,
            "ClothesDryer",
            "sensible_gain_fraction",
        )?;
        let latent_gain_fraction =
            optional_fraction(latent_gain_fraction, "ClothesDryer", "latent_gain_fraction")?;
        if let (Some(sensible), Some(latent)) = (sensible_gain_fraction, latent_gain_fraction)
            && sensible + latent > 1.0
        {
            return Err(PyValueError::new_err(
                "ClothesDryer: sensible_gain_fraction + latent_gain_fraction must not exceed 1",
            ));
        }
        let usage_multiplier =
            optional_non_negative(usage_multiplier, "ClothesDryer", "usage_multiplier")?;
        Ok(Self {
            name,
            electrical_bus_id,
            fuel_type,
            combined_energy_factor,
            vented,
            annual_electric_j,
            annual_gas_j,
            active_power_w,
            active_duration_s,
            sensible_gain_fraction,
            latent_gain_fraction,
            zone_id,
            usage_multiplier,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ClothesDryer(name={:?}, fuel_type={:?}, vented={})",
            self.name, self.fuel_type, self.vented
        )
    }
}

pub fn clothes_dryer_spec_from_py(
    dryer: &PyClothesDryer,
    building: &hares_input::Building,
) -> PyResult<EquipmentSpec> {
    let fuel_type: FuelType = dryer.fuel_type.into();
    let multiplier = dryer.usage_multiplier.unwrap_or(1.0);
    let (base_electric, base_gas) =
        if dryer.annual_electric_j.is_none() && dryer.annual_gas_j.is_none() {
            hares_input::hpxml::default_clothes_dryer_annual_energy(
                building,
                fuel_type,
                dryer.combined_energy_factor,
            )
            .map_err(|err| PyValueError::new_err(format!("ClothesDryer: {err}")))?
        } else {
            (dryer.annual_electric_j, dryer.annual_gas_j)
        };
    let annual_electric_j = base_electric.map(|j| j * multiplier);
    let annual_gas_j = base_gas.map(|j| j * multiplier);
    let (default_sensible, default_latent) =
        hares_input::hpxml::default_clothes_dryer_gain_fractions(dryer.vented);
    let sensible = dryer.sensible_gain_fraction.unwrap_or(default_sensible);
    let latent = dryer.latent_gain_fraction.unwrap_or(default_latent);

    let mut params = Map::new();
    params.insert("fuel_type".into(), json!(fuel_type));
    insert_opt(&mut params, "annual_electric_j", annual_electric_j);
    insert_opt(&mut params, "annual_gas_j", annual_gas_j);
    insert_opt(
        &mut params,
        "active_power_w",
        dryer.active_power_w.map(|watts| watts * multiplier),
    );
    insert_opt(&mut params, "active_duration_s", dryer.active_duration_s);
    params.insert("sensible_gain_fraction".into(), json!(sensible));
    params.insert("latent_gain_fraction".into(), json!(latent));
    params.insert(
        "radiant_share_of_sensible".into(),
        json!(
            hares_input::hpxml::default_radiant_share("Clothes Dryer")
                .expect("Clothes Dryer has a default radiant share")
        ),
    );
    insert_opt(&mut params, "zone_id", dryer.zone_id);

    make_spec("Clothes Dryer", &dryer.name, fuel_type, params, None)
}

// ---------------------------------------------------------------------------
// PortableHeater
// ---------------------------------------------------------------------------

/// Plug-in portable resistance space heater (`Portable Heater`).
#[pyclass(name = "PortableHeater", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyPortableHeater {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    #[pyo3(get)]
    pub rated_power_w: f64,
    #[pyo3(get)]
    pub radiant_fraction: f64,
    #[pyo3(get)]
    pub local_setpoint_c: Option<f64>,
    #[pyo3(get)]
    pub deadband_c: f64,
    #[pyo3(get)]
    pub initial_on: bool,
    #[pyo3(get)]
    pub zone_id: Option<u16>,
}

fn extract_portable_heater_f64(arg: &str, obj: &Bound<'_, PyAny>) -> PyResult<f64> {
    if obj.is_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(format!(
            "PortableHeater: {arg} must be a number, got bool"
        )));
    }
    obj.extract::<f64>().map_err(|_| {
        let type_name = obj
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        PyTypeError::new_err(format!(
            "PortableHeater: {arg} must be a number, got {type_name}"
        ))
    })
}

fn extract_portable_heater_opt_f64(arg: &str, obj: &Bound<'_, PyAny>) -> PyResult<Option<f64>> {
    if obj.is_none() {
        return Ok(None);
    }
    extract_portable_heater_f64(arg, obj).map(Some)
}

fn extract_rated_power_w(obj: &Bound<'_, PyAny>) -> PyResult<f64> {
    extract_portable_heater_f64("rated_power_w", obj)
}

fn extract_radiant_fraction(obj: &Bound<'_, PyAny>) -> PyResult<f64> {
    extract_portable_heater_f64("radiant_fraction", obj)
}

fn extract_local_setpoint_c(obj: &Bound<'_, PyAny>) -> PyResult<Option<f64>> {
    extract_portable_heater_opt_f64("local_setpoint_c", obj)
}

fn extract_deadband_c(obj: &Bound<'_, PyAny>) -> PyResult<f64> {
    extract_portable_heater_f64("deadband_c", obj)
}

#[pymethods]
impl PyPortableHeater {
    #[new]
    #[pyo3(signature = (name, rated_power_w, *, radiant_fraction=0.0, local_setpoint_c=None, deadband_c=1.0, initial_on=false, zone_id=None, electrical_bus_id=None))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        #[pyo3(from_py_with = extract_rated_power_w)] rated_power_w: f64,
        #[pyo3(from_py_with = extract_radiant_fraction)] radiant_fraction: f64,
        #[pyo3(from_py_with = extract_local_setpoint_c)] local_setpoint_c: Option<f64>,
        #[pyo3(from_py_with = extract_deadband_c)] deadband_c: f64,
        initial_on: bool,
        zone_id: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let zone_id = optional_strict_u16(zone_id, "PortableHeater: zone_id")?;
        let electrical_bus_id =
            optional_strict_u16(electrical_bus_id, "PortableHeater: electrical_bus_id")?;
        if !rated_power_w.is_finite() || rated_power_w <= 0.0 {
            return Err(PyValueError::new_err(
                "PortableHeater: rated_power_w must be positive and finite",
            ));
        }
        if !radiant_fraction.is_finite() || !(0.0..=1.0).contains(&radiant_fraction) {
            return Err(PyValueError::new_err(
                "PortableHeater: radiant_fraction must be within [0, 1]",
            ));
        }
        if let Some(setpoint_c) = local_setpoint_c
            && (!setpoint_c.is_finite()
                || !(hares_physics::constants::SETPOINT_PLAUSIBILITY_MIN_C
                    ..=hares_physics::constants::SETPOINT_PLAUSIBILITY_MAX_C)
                    .contains(&setpoint_c))
        {
            return Err(PyValueError::new_err(
                "PortableHeater: local_setpoint_c must be a finite plausible Celsius setpoint",
            ));
        }
        hares_types::validate_thermostat_band_c(
            hares_types::ThermostatBandClass::Cycling,
            "deadband_c",
            deadband_c,
        )
        .map_err(|err| PyValueError::new_err(format!("PortableHeater: {err}")))?;
        Ok(Self {
            name,
            electrical_bus_id,
            rated_power_w,
            radiant_fraction,
            local_setpoint_c,
            deadband_c,
            initial_on,
            zone_id,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "PortableHeater(name={:?}, rated_power_w={}, radiant_fraction={})",
            self.name, self.rated_power_w, self.radiant_fraction
        )
    }
}

pub fn portable_heater_spec_from_py(heater: &PyPortableHeater) -> PyResult<EquipmentSpec> {
    let mut params = Map::new();
    params.insert("rated_power_w".into(), json!(heater.rated_power_w));
    params.insert("radiant_fraction".into(), json!(heater.radiant_fraction));
    params.insert("deadband_c".into(), json!(heater.deadband_c));
    params.insert("initial_on".into(), json!(heater.initial_on));
    insert_opt(&mut params, "local_setpoint_c", heater.local_setpoint_c);
    insert_opt(&mut params, "zone_id", heater.zone_id);
    make_spec(
        "Portable Heater",
        &heater.name,
        FuelType::Electric,
        params,
        None,
    )
}
