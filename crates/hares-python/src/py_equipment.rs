//! Python bindings for equipment configuration.

use hares_equipment::battery::catalog::{BatteryProductId, BatterySpec};
use hares_equipment::ev::catalog::{EvArchetypeId, VehicleId, VehicleSpec};
use hares_equipment::ndinterp::ExtrapolationStrategy;
use hares_equipment::ndinterp::RegularGridInterpolator;
use hares_equipment::{OcvTable, UNegTable};
use std::borrow::Cow;

use hares_types::{
    BusId, ControlCapabilities as RustControlCapabilities,
    CoreCapabilities as RustCoreCapabilities, CoreFlows, CoreOutput as RustCoreOutput,
    CorePerformance, CoreState, DomainId, ElectricPower, EndUse as RustEndUse,
    EquipmentDescriptor as RustEquipmentDescriptor, EquipmentId,
    ExecutionStage as RustExecutionStage, FluidNodeId, FuelPower, FuelType, IslandTransfer, LoopId,
    OperatingMode, PortDeclaration as RustPortDeclaration, Soc, Telemetry as RustTelemetry,
    TelemetryField as RustTelemetryField, ZoneId,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::py_actor::PyMode;
use crate::py_enums::{
    PyBatteryChemistry, PyBatteryProductId, PyChargingLevel, PyControlCapabilities,
    PyCoreCapabilities, PyEndUse, PyEvArchetypeId, PyEvConnectionState, PyEvDriverMode,
    PyExecutionStage, PyFluidType, PyFuelType, PyIslandTransfer, PyPortType, PyVehicleId,
};
use crate::utils::{optional_strict_u16, optional_strict_u16_list, strict_u16};

/// Extract a `RegularGridInterpolator` from a Python dict with numpy arrays or an NPZ path.
///
/// Accepted forms:
/// - `str`: path to an NPZ file with keys `soc_grid`, `temp_grid`, `crate_grid`, `soh_grid`, `lut`
/// - `dict`: with the same keys as numpy arrays
///
/// The `lut` values are flattened to row-major f32.  Axis arrays are float64, 1-D, strictly ascending.
/// The interpolator is constructed with `ExtrapolationStrategy::Clamp` for safe runtime behaviour.
/// Use `ExtrapolationStrategy::NaN` during offline LUT validation to detect coverage gaps.
pub fn extract_charging_lut(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<RegularGridInterpolator> {
    // If it's a string, load NPZ
    if let Ok(path) = obj.extract::<String>() {
        return load_npz_lut(py, &path);
    }

    // Otherwise expect a dict with numpy arrays
    let dict: &Bound<'_, PyDict> = obj.cast()?;

    let soc = extract_f64_axis(py, dict, "soc_grid")?;
    let temp = extract_f64_axis(py, dict, "temp_grid")?;
    let crate_ax = extract_f64_axis(py, dict, "crate_grid")?;
    let soh = extract_f64_axis(py, dict, "soh_grid")?;

    let lut_arr = dict
        .get_item("lut")?
        .ok_or_else(|| PyValueError::new_err("charging_curve_lut dict missing 'lut' key"))?;
    let values = extract_flat_f32(py, &lut_arr)?;

    let n_soc = soc.len();
    let n_temp = temp.len();
    let n_crate = crate_ax.len();
    let n_soh = soh.len();

    let mut interp = RegularGridInterpolator::new(
        vec![soc, temp, crate_ax, soh],
        values,
        ExtrapolationStrategy::Clamp,
    )
    .map_err(|e| PyValueError::new_err(e.to_string()))?;

    if let Ok(Some(mask_obj)) = dict.get_item("fallback_mask") {
        let flat = broadcast_fallback_mask(py, &mask_obj, n_soc, n_temp, n_crate, n_soh)?;
        if !flat.is_empty() {
            interp
                .set_fallback_mask(flat)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
        }
    }

    if interp.ndim() != 4 {
        return Err(PyValueError::new_err(format!(
            "charging_curve_lut must have exactly 4 dimensions (SOC × temp × c_rate × SOH), got {}",
            interp.ndim()
        )));
    }
    Ok(interp)
}

fn broadcast_fallback_mask(
    py: Python<'_>,
    mask_obj: &Bound<'_, PyAny>,
    n_soc: usize,
    n_temp: usize,
    n_crate: usize,
    n_soh: usize,
) -> PyResult<Vec<u8>> {
    let ndim: usize = mask_obj.getattr("ndim")?.extract()?;
    if ndim == 3 {
        // Outer-grid mask from Python: shape (n_temp, n_crate, n_soh).
        // Broadcast to full-grid shape (n_soc, n_temp, n_crate, n_soh).
        let np = py.import("numpy")?;
        let reshaped = mask_obj.call_method1(
            "reshape",
            ((1i64, n_temp as i64, n_crate as i64, n_soh as i64),),
        )?;
        let target = (n_soc as i64, n_temp as i64, n_crate as i64, n_soh as i64);
        let full = np.call_method1("broadcast_to", (reshaped, target))?;
        Ok(full
            .call_method0("copy")?
            .call_method1("astype", ("uint8",))?
            .call_method0("ravel")?
            .call_method0("tolist")?
            .extract()?)
    } else {
        // Already full-grid mask (4D), use as-is.
        Ok(mask_obj
            .call_method1("astype", ("uint8",))?
            .call_method0("ravel")?
            .call_method0("tolist")?
            .extract()?)
    }
}

fn extract_f64_axis(_py: Python<'_>, dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<f64>> {
    let arr = dict.get_item(key)?.ok_or_else(|| {
        PyValueError::new_err(format!("charging_curve_lut dict missing '{key}' key"))
    })?;
    // Convert to list of f64 via Python -- works with any array-like
    let list: Vec<f64> = arr.call_method0("tolist")?.extract()?;
    Ok(list)
}

fn extract_flat_f32(_py: Python<'_>, arr: &Bound<'_, PyAny>) -> PyResult<Vec<f32>> {
    // Flatten and convert to f32 list via Python
    let flat = arr
        .call_method1("astype", ("float32",))?
        .call_method0("ravel")?;
    let list: Vec<f32> = flat.call_method0("tolist")?.extract()?;
    Ok(list)
}

fn load_npz_lut(py: Python<'_>, path: &str) -> PyResult<RegularGridInterpolator> {
    let np_mod = py.import("numpy")?;
    let data = np_mod.call_method1("load", (path,))?;

    let soc: Vec<f64> = data
        .get_item("soc_grid")?
        .call_method0("tolist")?
        .extract()?;
    let temp: Vec<f64> = data
        .get_item("temp_grid")?
        .call_method0("tolist")?
        .extract()?;
    let crate_ax: Vec<f64> = data
        .get_item("crate_grid")?
        .call_method0("tolist")?
        .extract()?;
    let soh: Vec<f64> = data
        .get_item("soh_grid")?
        .call_method0("tolist")?
        .extract()?;
    let values = extract_flat_f32(py, &data.get_item("lut")?)?;

    let n_soc = soc.len();
    let n_temp = temp.len();
    let n_crate = crate_ax.len();
    let n_soh = soh.len();

    let mut interp = RegularGridInterpolator::new(
        vec![soc, temp, crate_ax, soh],
        values,
        ExtrapolationStrategy::Clamp,
    )
    .map_err(|e| PyValueError::new_err(e.to_string()))?;

    if let Ok(mask_obj) = data.get_item("fallback_mask") {
        let flat = broadcast_fallback_mask(py, &mask_obj, n_soc, n_temp, n_crate, n_soh)?;
        if !flat.is_empty() {
            interp
                .set_fallback_mask(flat)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
        }
    }

    if interp.ndim() != 4 {
        return Err(PyValueError::new_err(format!(
            "charging_curve_lut must have exactly 4 dimensions (SOC × temp × c_rate × SOH), got {}",
            interp.ndim()
        )));
    }
    Ok(interp)
}

#[pyclass(name = "Battery")]
#[derive(Debug)]
pub struct PyBattery {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub capacity_j: f64,
    #[pyo3(get)]
    pub max_charge_w: Option<f64>,
    #[pyo3(get)]
    pub max_discharge_w: Option<f64>,
    #[pyo3(get)]
    pub chemistry: Option<PyBatteryChemistry>,
    #[pyo3(get)]
    pub initial_soc: Option<f64>,
    #[pyo3(get)]
    pub min_soc: Option<f64>,
    #[pyo3(get)]
    pub max_soc: Option<f64>,
    #[pyo3(get)]
    pub inverter_efficiency: Option<f64>,
    #[pyo3(get)]
    pub charge_efficiency: Option<f64>,
    #[pyo3(get)]
    pub discharge_efficiency: Option<f64>,
    /// Displacement power-factor magnitude for the battery inverter.
    /// `None` defaults to 1.0 (unity, no reactive power). Values in (0, 1]
    /// produce lagging reactive power proportional to active power.
    #[pyo3(get)]
    pub power_factor: Option<f64>,
    /// Inverter apparent-power rating [VA]. When `None`, defaults to
    /// `inverter_ac_limit_w` for a hybrid and to
    /// `max(max_charge_w, max_discharge_w)` otherwise. Bounds apparent power
    /// under the resolved inverter priority.
    #[pyo3(get)]
    pub inverter_capacity_va: Option<f64>,
    #[pyo3(get)]
    pub self_discharge_pct_per_day: Option<f64>,
    #[pyo3(get)]
    pub standby_power_w: Option<f64>,
    #[pyo3(get)]
    pub import_limit_w: Option<f64>,
    #[pyo3(get)]
    pub export_limit_w: Option<f64>,
    #[pyo3(get)]
    pub n_series: Option<u32>,
    #[pyo3(get)]
    pub n_parallel: Option<u32>,
    #[pyo3(get)]
    pub cell_resistance_ohm: Option<f64>,
    #[pyo3(get)]
    pub heater_power_w: Option<f64>,
    #[pyo3(get)]
    pub heater_threshold_c: Option<f64>,
    #[pyo3(get)]
    pub min_charge_temp_c: Option<f64>,
    #[pyo3(get)]
    pub full_power_temp_c: Option<f64>,
    #[pyo3(get)]
    pub cell_thermal_mass_j_per_k: Option<f64>,
    #[pyo3(get)]
    pub cell_ua_w_per_k: Option<f64>,
    pub charging_curve_lut: Option<RegularGridInterpolator>,
    pub ocv_table: Option<OcvTable>,
    pub u_neg_table: Option<UNegTable>,
    /// The inverter's grid-code response surface (`der_1547`): a dict with
    /// exactly one legacy `category` or `grid_code`, plus optional
    /// `overrides`, deserialized into the typed settings at the
    /// Python→JSON boundary. `None` leaves the layer unconfigured.
    pub der_1547: Option<hares_equipment::Der1547Settings>,
    /// The nested DC-coupled PV block: the DC-side array, geometry,
    /// soiling, shading, incidence-angle and bifacial fields, validated at
    /// construction so an unknown or AC-only key fails at `Battery(...)`.
    /// `None` leaves the battery AC-coupled.
    pub dc_pv: Option<hares_equipment::pv::DcPvConfig>,
    /// The shared inverter's AC active-power limit [W]; required positive
    /// when `dc_pv` is set and rejected on an AC-coupled battery.
    #[pyo3(get)]
    pub inverter_ac_limit_w: Option<f64>,
    /// The PV DC to battery cell DC/DC efficiency, in (0, 1]. Defaults to
    /// 0.99 when `dc_pv` is set.
    #[pyo3(get)]
    pub dc_dc_efficiency: Option<f64>,
    /// Whether the battery inverter can form an island bus during a utility
    /// outage. `None` (the default) is grid-forming.
    #[pyo3(get)]
    pub grid_forming: Option<bool>,
    /// The declared BMS control, canonicalized to text: a bare variant
    /// identifier (`"Manual"`) or a typed mode object serialized to JSON.
    pub bms_mode: Option<String>,
    /// The declared grid-export rule, canonicalized to text (e.g.
    /// `"SolarOnly"`, `"Unrestricted"`, `"Disabled"`).
    pub grid_export_rule: Option<String>,
    /// The electrical bus this battery is wired to. `None` (the default) is
    /// the main utility service bus; a non-main id places the battery behind
    /// that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
    /// The buses this battery's inverter backs during an outage, or `None`
    /// for a whole-home source that backs every declared bus. A non-empty
    /// list names one output component (all main or all non-main).
    #[pyo3(get)]
    pub backed_buses: Option<Vec<u16>>,
    /// Whether this battery is an inline UPS in bypass mode: its downstream
    /// backed loads pass through while its input is live, and it islands its
    /// backed buses on stored energy when the input is lost.
    #[pyo3(get)]
    pub bypass_mode: bool,
    /// The continuous active-power rating of the UPS bypass path `[W]`. A
    /// downstream load above it fails the step closed. `None` leaves the
    /// pass-through unbounded.
    #[pyo3(get)]
    pub pass_through_limit_w: Option<f64>,
    /// The one-way efficiency of the UPS bypass path, in `(0, 1]`. `None`
    /// models an ideal switch (zero pass-through loss).
    #[pyo3(get)]
    pub bypass_efficiency: Option<f64>,
    /// The maximum utility AC recharge power while in bypass `[W]`. `None`
    /// recharges up to `max_charge_w`; `Some(0.0)` disables AC recharge.
    #[pyo3(get)]
    pub bypass_charge_limit_w: Option<f64>,
    /// How the inverter transfers onto an island when the utility drops.
    pub island_transfer: IslandTransfer,
}

impl PyBattery {
    /// Build the typed `BatteryConfig` shared by construction-time validation
    /// and dwelling attachment so both boundaries enforce identical invariants.
    pub(crate) fn to_battery_config(&self) -> hares_equipment::BatteryConfig {
        hares_equipment::BatteryConfig {
            backed_buses: self
                .backed_buses
                .as_ref()
                .map(|buses| buses.iter().copied().map(BusId).collect::<Vec<BusId>>()),
            equipment_id: None,
            zone_id: None,
            capacity_j: self.capacity_j,
            max_charge_w: self.max_charge_w.unwrap_or(5000.0),
            max_discharge_w: self.max_discharge_w.unwrap_or(5000.0),
            power_factor: self.power_factor,
            inverter_capacity_va: self.inverter_capacity_va,
            n_series: self.n_series,
            n_parallel: self.n_parallel,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: self.cell_resistance_ohm,
            pack_voltage_v: None,
            chemistry: self.chemistry.map(|c| {
                hares_types::BatteryChemistry::from(c)
                    .as_config_str()
                    .to_string()
            }),
            standby_power_w: self.standby_power_w,
            self_discharge_pct_per_day: self.self_discharge_pct_per_day,
            min_soc: self.min_soc,
            max_soc: self.max_soc,
            initial_soc: self.initial_soc,
            initial_cell_temp_c: None,
            import_limit_w: self.import_limit_w,
            export_limit_w: self.export_limit_w,
            dc_pv: self.dc_pv.clone(),
            inverter_ac_limit_w: self.inverter_ac_limit_w,
            dc_dc_efficiency: self.dc_dc_efficiency,
            heater_power_w: self.heater_power_w,
            heater_threshold_c: self.heater_threshold_c,
            min_discharge_temp_c: None,
            full_power_temp_c: self.full_power_temp_c,
            min_charge_temp_c: self.min_charge_temp_c,
            cell_thermal_mass_j_per_k: self.cell_thermal_mass_j_per_k,
            cell_ua_w_per_k: self.cell_ua_w_per_k,
            inverter_efficiency: self.inverter_efficiency,
            charge_efficiency: self.charge_efficiency,
            discharge_efficiency: self.discharge_efficiency,
            bms_mode: self.bms_mode.clone(),
            grid_export_rule: self.grid_export_rule.clone(),
            grid_forming: self.grid_forming,
            min_dwell_steps: 0,
            der_1547: self.der_1547.clone(),
            bypass_mode: self.bypass_mode,
            pass_through_limit_w: self.pass_through_limit_w,
            bypass_efficiency: self.bypass_efficiency,
            bypass_charge_limit_w: self.bypass_charge_limit_w,
            island_transfer: self.island_transfer,
        }
    }

    fn from_spec(spec: &BatterySpec) -> Self {
        let eta = spec.round_trip_efficiency.sqrt();
        Self {
            name: spec.label.to_string(),
            capacity_j: spec.capacity_j(),
            max_charge_w: Some(spec.max_charge_w()),
            max_discharge_w: Some(spec.max_discharge_w()),
            chemistry: Some(PyBatteryChemistry::from(spec.chemistry)),
            initial_soc: None,
            min_soc: Some(spec.min_soc),
            max_soc: Some(spec.max_soc),
            inverter_efficiency: None,
            charge_efficiency: Some(eta),
            discharge_efficiency: Some(eta),
            power_factor: None,
            inverter_capacity_va: None,
            self_discharge_pct_per_day: Some(spec.self_discharge_pct_per_day),
            standby_power_w: Some(spec.standby_power_w),
            import_limit_w: None,
            export_limit_w: None,
            n_series: None,
            n_parallel: None,
            cell_resistance_ohm: None,
            heater_power_w: Some(spec.heater_power_w),
            heater_threshold_c: Some(spec.heater_threshold_c),
            min_charge_temp_c: Some(spec.min_charge_temp_c),
            full_power_temp_c: Some(spec.full_power_temp_c),
            cell_thermal_mass_j_per_k: Some(spec.thermal_mass_j_per_k),
            cell_ua_w_per_k: Some(spec.ua_w_per_k),
            charging_curve_lut: None,
            ocv_table: None,
            u_neg_table: None,
            der_1547: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            grid_forming: None,
            bms_mode: None,
            grid_export_rule: None,
            electrical_bus_id: None,
            backed_buses: None,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        }
    }

    /// Builds a catalog preset with explicit sub-bus / inline-UPS wiring and
    /// validates the combined config at construction, so a factory cannot
    /// return an invalid combination (for example `pass_through_limit_w`
    /// without `bypass_mode=True`).
    fn from_spec_with_wiring(spec: &BatterySpec, wiring: BatteryWiring) -> PyResult<Self> {
        let mut battery = Self::from_spec(spec);
        battery.electrical_bus_id = wiring.electrical_bus_id;
        battery.backed_buses = wiring.backed_buses;
        battery.bypass_mode = wiring.bypass_mode;
        battery.pass_through_limit_w = wiring.pass_through_limit_w;
        battery.bypass_efficiency = wiring.bypass_efficiency;
        battery.bypass_charge_limit_w = wiring.bypass_charge_limit_w;
        battery.island_transfer = wiring
            .island_transfer
            .map(IslandTransfer::from)
            .unwrap_or_default();
        battery
            .to_battery_config()
            .validate()
            .map_err(crate::py_dwelling::to_py_err_display)?;
        Ok(battery)
    }
    /// Builds a catalog preset by string id with explicit sub-bus / inline-UPS
    /// wiring.
    fn by_product_id_with_wiring(id: &str, wiring: BatteryWiring) -> PyResult<Self> {
        let spec = hares_equipment::battery::catalog::by_id(id)
            .ok_or_else(|| PyValueError::new_err(format!("unknown battery product: {id}")))?;
        Self::from_spec_with_wiring(spec, wiring)
    }

    fn format_repr(&self) -> String {
        let mut parts = vec![
            format!("name={:?}", self.name),
            format!("capacity_j={}", self.capacity_j),
        ];
        if let Some(v) = self.max_charge_w {
            parts.push(format!("max_charge_w={v}"));
        }
        if let Some(v) = self.max_discharge_w {
            parts.push(format!("max_discharge_w={v}"));
        }
        if let Some(c) = self.chemistry {
            parts.push(format!("chemistry={c:?}"));
        }
        if let Some(v) = self.initial_soc {
            parts.push(format!("initial_soc={v}"));
        }
        if let Some(v) = self.min_soc {
            parts.push(format!("min_soc={v}"));
        }
        if let Some(v) = self.max_soc {
            parts.push(format!("max_soc={v}"));
        }
        if let Some(v) = self.inverter_efficiency {
            parts.push(format!("inverter_efficiency={v}"));
        }
        if let Some(v) = self.charge_efficiency {
            parts.push(format!("charge_efficiency={v}"));
        }
        if let Some(v) = self.discharge_efficiency {
            parts.push(format!("discharge_efficiency={v}"));
        }
        if let Some(v) = self.power_factor {
            parts.push(format!("power_factor={v}"));
        }
        if let Some(v) = self.inverter_capacity_va {
            parts.push(format!("inverter_capacity_va={v}"));
        }
        if let Some(v) = self.self_discharge_pct_per_day {
            parts.push(format!("self_discharge_pct_per_day={v}"));
        }
        if let Some(v) = self.standby_power_w {
            parts.push(format!("standby_power_w={v}"));
        }
        if let Some(v) = self.import_limit_w {
            parts.push(format!("import_limit_w={v}"));
        }
        if let Some(v) = self.export_limit_w {
            parts.push(format!("export_limit_w={v}"));
        }
        if let Some(v) = self.n_series {
            parts.push(format!("n_series={v}"));
        }
        if let Some(v) = self.n_parallel {
            parts.push(format!("n_parallel={v}"));
        }
        if let Some(v) = self.cell_resistance_ohm {
            parts.push(format!("cell_resistance_ohm={v}"));
        }
        if let Some(v) = self.heater_power_w {
            parts.push(format!("heater_power_w={v}"));
        }
        if let Some(v) = self.heater_threshold_c {
            parts.push(format!("heater_threshold_c={v}"));
        }
        if let Some(v) = self.min_charge_temp_c {
            parts.push(format!("min_charge_temp_c={v}"));
        }
        if let Some(v) = self.full_power_temp_c {
            parts.push(format!("full_power_temp_c={v}"));
        }
        if let Some(v) = self.cell_thermal_mass_j_per_k {
            parts.push(format!("cell_thermal_mass_j_per_k={v}"));
        }
        if let Some(v) = self.cell_ua_w_per_k {
            parts.push(format!("cell_ua_w_per_k={v}"));
        }
        if let Some(dc_pv) = &self.dc_pv {
            let text = serde_json::to_string(dc_pv).unwrap_or_default();
            parts.push(format!("dc_pv={text}"));
        }
        if let Some(v) = self.inverter_ac_limit_w {
            parts.push(format!("inverter_ac_limit_w={v}"));
        }
        if let Some(v) = self.dc_dc_efficiency {
            parts.push(format!("dc_dc_efficiency={v}"));
        }
        if let Some(v) = self.grid_forming {
            parts.push(format!("grid_forming={v}"));
        }
        if let Some(v) = &self.bms_mode {
            parts.push(format!("bms_mode={v:?}"));
        }
        if let Some(v) = &self.grid_export_rule {
            parts.push(format!("grid_export_rule={v:?}"));
        }
        if let Some(v) = self.electrical_bus_id {
            parts.push(format!("electrical_bus_id={v}"));
        }
        if let Some(buses) = &self.backed_buses {
            parts.push(format!("backed_buses={buses:?}"));
        }
        if self.bypass_mode {
            parts.push("bypass_mode=True".to_string());
        }
        if let Some(v) = self.pass_through_limit_w {
            parts.push(format!("pass_through_limit_w={v}"));
        }
        if let Some(v) = self.bypass_efficiency {
            parts.push(format!("bypass_efficiency={v}"));
        }
        if let Some(v) = self.bypass_charge_limit_w {
            parts.push(format!("bypass_charge_limit_w={v}"));
        }
        if let Some(switchover_ms) = self.island_transfer.switchover_ms() {
            parts.push(format!("island_transfer={switchover_ms}"));
        }
        format!("Battery({})", parts.join(", "))
    }
}

/// The sub-bus and inline-UPS wiring a catalog battery factory accepts,
/// mirroring the matching `PyBattery.__new__` keyword arguments.
struct BatteryWiring {
    electrical_bus_id: Option<u16>,
    backed_buses: Option<Vec<u16>>,
    bypass_mode: bool,
    pass_through_limit_w: Option<f64>,
    bypass_efficiency: Option<f64>,
    bypass_charge_limit_w: Option<f64>,
    island_transfer: Option<PyIslandTransfer>,
}

/// Emits the `#[pymethods]` block for [`PyBattery`], expanding all 14 catalog
/// factories (`from_product`, `by_product_id`, and the 12 named presets) from
/// one definition of the sub-bus and inline-UPS wiring signature.
macro_rules! battery_product_factories {
    (
        factories: [
            $(
                $( #[$meta:meta] )*
                fn $fn_name:ident ( $( $lead_name:ident : $lead_ty:ty ),* ) => $dispatch:expr;
            )+
        ],
        methods: {
            $( $methods:tt )*
        }
    ) => {
        #[pymethods]
        impl PyBattery {
            $( $methods )*

            $(
                #[staticmethod]
                #[pyo3(signature = (
                    $( $lead_name, )*
                    *,
                    electrical_bus_id=None,
                    backed_buses=None,
                    bypass_mode=false,
                    pass_through_limit_w=None,
                    bypass_efficiency=None,
                    bypass_charge_limit_w=None,
                    island_transfer=None,
                ))]
                $( #[$meta] )*
                fn $fn_name(
                    $( $lead_name: $lead_ty, )*
                    electrical_bus_id: Option<&Bound<'_, PyAny>>,
                    backed_buses: Option<&Bound<'_, PyAny>>,
                    bypass_mode: bool,
                    pass_through_limit_w: Option<f64>,
                    bypass_efficiency: Option<f64>,
                    bypass_charge_limit_w: Option<f64>,
                    island_transfer: Option<PyIslandTransfer>,
                ) -> PyResult<Self> {
                    let electrical_bus_id =
                        optional_strict_u16(electrical_bus_id, "Battery: electrical_bus_id")?;
                    let backed_buses =
                        optional_strict_u16_list(backed_buses, "Battery: backed_buses")?;
                    let wiring = BatteryWiring {
                        electrical_bus_id,
                        backed_buses,
                        bypass_mode,
                        pass_through_limit_w,
                        bypass_efficiency,
                        bypass_charge_limit_w,
                        island_transfer,
                    };
                    ($dispatch)(wiring)
                }
            )+
        }
    };
}

battery_product_factories! {
    factories: [
        #[expect(
            clippy::too_many_arguments,
            reason = "the factory mirrors the Python keyword wiring signature"
        )]
        fn from_product(product_id: PyBatteryProductId) => |wiring| {
            let rust_id: BatteryProductId = product_id.into();
            Self::from_spec_with_wiring(rust_id.spec(), wiring)
        };
        #[expect(
            clippy::too_many_arguments,
            reason = "the factory mirrors the Python keyword wiring signature"
        )]
        fn by_product_id(id: &str) => |wiring| Self::by_product_id_with_wiring(id, wiring);
        fn tesla_pw3() => |wiring| Self::from_spec_with_wiring(BatteryProductId::TeslaPw3.spec(), wiring);
        fn tesla_pw2() => |wiring| Self::from_spec_with_wiring(BatteryProductId::TeslaPw2.spec(), wiring);
        fn tesla_pw2_nca() => |wiring| Self::from_spec_with_wiring(BatteryProductId::TeslaPw2Nca.spec(), wiring);
        fn tesla_pw3_x2() => |wiring| Self::from_spec_with_wiring(BatteryProductId::TeslaPw3X2.spec(), wiring);
        fn enphase_iq5p() => |wiring| Self::from_spec_with_wiring(BatteryProductId::EnphaseIq5p.spec(), wiring);
        fn enphase_iq5p_x2() => |wiring| Self::from_spec_with_wiring(BatteryProductId::EnphaseIq5pX2.spec(), wiring);
        fn enphase_iq10c() => |wiring| Self::from_spec_with_wiring(BatteryProductId::EnphaseIq10c.spec(), wiring);
        fn franklin_apower() => |wiring| Self::from_spec_with_wiring(BatteryProductId::FranklinApower.spec(), wiring);
        fn franklin_apower2() => |wiring| Self::from_spec_with_wiring(BatteryProductId::FranklinApower2.spec(), wiring);
        fn franklin_apower2_x2() => |wiring| Self::from_spec_with_wiring(BatteryProductId::FranklinApower2X2.spec(), wiring);
        fn solaredge_home() => |wiring| Self::from_spec_with_wiring(BatteryProductId::SolaredgeHome.spec(), wiring);
        fn lg_resu10h() => |wiring| Self::from_spec_with_wiring(BatteryProductId::LgResu10h.spec(), wiring);
    ],
    methods: {
        #[new]
        #[pyo3(signature = (
            name,
            *,
            capacity_j,
            max_charge_w=None,
            max_discharge_w=None,
            chemistry=None,
            initial_soc=None,
            min_soc=None,
            max_soc=None,
            inverter_efficiency=None,
            charge_efficiency=None,
            discharge_efficiency=None,
            power_factor=None,
            inverter_capacity_va=None,
            self_discharge_pct_per_day=None,
            standby_power_w=None,
            import_limit_w=None,
            export_limit_w=None,
            n_series=None,
            n_parallel=None,
            cell_resistance_ohm=None,
            heater_power_w=None,
            heater_threshold_c=None,
            min_charge_temp_c=None,
            full_power_temp_c=None,
            cell_thermal_mass_j_per_k=None,
            cell_ua_w_per_k=None,
            charging_curve_lut=None,
            ocv_table=None,
            uneg_table=None,
            der_1547=None,
            dc_pv=None,
            inverter_ac_limit_w=None,
            dc_dc_efficiency=None,
            grid_forming=None,
            bms_mode=None,
            grid_export_rule=None,
            electrical_bus_id=None,
            backed_buses=None,
            bypass_mode=false,
            pass_through_limit_w=None,
            bypass_efficiency=None,
            bypass_charge_limit_w=None,
            island_transfer=None,
            **unexpected,
        ))]
        // PyO3 #[new] constructor must match the Python API parameter list.
        #[allow(clippy::too_many_arguments)]
        fn new(
            py: Python<'_>,
            name: String,
            capacity_j: f64,
            max_charge_w: Option<f64>,
            max_discharge_w: Option<f64>,
            chemistry: Option<PyBatteryChemistry>,
            initial_soc: Option<f64>,
            min_soc: Option<f64>,
            max_soc: Option<f64>,
            inverter_efficiency: Option<f64>,
            charge_efficiency: Option<f64>,
            discharge_efficiency: Option<f64>,
            power_factor: Option<f64>,
            inverter_capacity_va: Option<f64>,
            self_discharge_pct_per_day: Option<f64>,
            standby_power_w: Option<f64>,
            import_limit_w: Option<f64>,
            export_limit_w: Option<f64>,
            n_series: Option<u32>,
            n_parallel: Option<u32>,
            cell_resistance_ohm: Option<f64>,
            heater_power_w: Option<f64>,
            heater_threshold_c: Option<f64>,
            min_charge_temp_c: Option<f64>,
            full_power_temp_c: Option<f64>,
            cell_thermal_mass_j_per_k: Option<f64>,
            cell_ua_w_per_k: Option<f64>,
            charging_curve_lut: Option<&Bound<'_, PyAny>>,
            ocv_table: Option<&Bound<'_, PyAny>>,
            uneg_table: Option<&Bound<'_, PyAny>>,
            der_1547: Option<&Bound<'_, PyAny>>,
            dc_pv: Option<&Bound<'_, PyAny>>,
            inverter_ac_limit_w: Option<f64>,
            dc_dc_efficiency: Option<f64>,
            grid_forming: Option<bool>,
            bms_mode: Option<&Bound<'_, PyAny>>,
            grid_export_rule: Option<&Bound<'_, PyAny>>,
            electrical_bus_id: Option<&Bound<'_, PyAny>>,
            backed_buses: Option<&Bound<'_, PyAny>>,
            bypass_mode: bool,
            pass_through_limit_w: Option<f64>,
            bypass_efficiency: Option<f64>,
            bypass_charge_limit_w: Option<f64>,
            island_transfer: Option<PyIslandTransfer>,
            unexpected: Option<&Bound<'_, PyDict>>,
        ) -> PyResult<Self> {
            crate::utils::check_equipment_unexpected_kwargs("Battery", "BatteryConfig", unexpected)?;
            let electrical_bus_id =
                optional_strict_u16(electrical_bus_id, "Battery: electrical_bus_id")?;
            let backed_buses =
                optional_strict_u16_list(backed_buses, "Battery: backed_buses")?;
            // The nested DC-coupled block crosses the Python->JSON boundary with
            // standalone `PvSoilingConfig` normalization so users can pass either
            // the user-facing `PvSoilingConfig` spelling or SI `SoilingConfig`
            // keys; all hybrid and battery invariants are enforced once via
            // `BatteryConfig::validate` below.
            let dc_pv = dc_pv.map(dc_pv_from_py).transpose()?;
            let bms_mode = bms_mode
                .map(|obj| battery_control_text(obj, "bms_mode", true))
                .transpose()?;
            let grid_export_rule = grid_export_rule
                .map(|obj| battery_control_text(obj, "grid_export_rule", false))
                .transpose()?;
            let der_1547 = match der_1547 {
                Some(obj) => {
                    let value = crate::utils::python_to_json_value(obj)?;
                    Some(
                        serde_json::from_value::<hares_equipment::Der1547Settings>(value)
                            .map_err(crate::py_dwelling::to_py_err_display)?,
                    )
                }
                None => None,
            };
            let lut = match charging_curve_lut {
                Some(obj) => Some(extract_charging_lut(py, obj)?),
                None => None,
            };
            let ocv = match ocv_table {
                Some(obj) => Some(extract_ocv_table(py, obj)?),
                None => None,
            };
            let u_neg = match uneg_table {
                Some(obj) => Some(extract_u_neg_table(py, obj)?),
                None => None,
            };
            let battery = Self {
                der_1547,
                dc_pv,
                inverter_ac_limit_w,
                dc_dc_efficiency,
                grid_forming,
                bms_mode,
                grid_export_rule,
                electrical_bus_id,
                backed_buses,
                bypass_mode,
                pass_through_limit_w,
                bypass_efficiency,
                bypass_charge_limit_w,
                island_transfer: island_transfer
                    .map(IslandTransfer::from)
                    .unwrap_or_default(),
                name,
                capacity_j,
                max_charge_w,
                max_discharge_w,
                chemistry,
                initial_soc,
                min_soc,
                max_soc,
                inverter_efficiency,
                charge_efficiency,
                discharge_efficiency,
                power_factor,
                inverter_capacity_va,
                self_discharge_pct_per_day,
                standby_power_w,
                import_limit_w,
                export_limit_w,
                n_series,
                n_parallel,
                cell_resistance_ohm,
                heater_power_w,
                heater_threshold_c,
                min_charge_temp_c,
                full_power_temp_c,
                cell_thermal_mass_j_per_k,
                cell_ua_w_per_k,
                charging_curve_lut: lut,
                ocv_table: ocv,
                u_neg_table: u_neg,
            };
            battery
                .to_battery_config()
                .validate()
                .map_err(crate::py_dwelling::to_py_err_display)?;
            Ok(battery)
        }

        #[staticmethod]
        fn product_catalog() -> Vec<PyBatteryProductId> {
            BatteryProductId::ALL
                .iter()
                .copied()
                .map(PyBatteryProductId::from)
                .collect()
        }

        /// The nested DC-coupled PV block as its canonical SI-normalized dict
        /// (for example user-unit soiling keys normalized to `cleaning_threshold_m`
        /// and seconds), or `None` when the battery is AC-coupled. A fresh copy
        /// each read.
        #[getter]
        fn dc_pv(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
            optional_config_to_py(py, self.dc_pv.as_ref(), "dc_pv")
        }

        /// The declared BMS control as the string or dict it was built from, or
        /// `None` when undeclared. A fresh copy each read.
        #[getter]
        fn bms_mode(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
            self.bms_mode
                .as_deref()
                .map(|text| control_text_to_py(py, text))
                .transpose()
        }

        /// The declared grid-export rule as its canonical string, or `None` when
        /// undeclared.
        #[getter]
        fn grid_export_rule(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
            self.grid_export_rule
                .as_deref()
                .map(|text| control_text_to_py(py, text))
                .transpose()
        }

        /// How the inverter transfers onto an island when the utility drops.
        #[getter]
        fn island_transfer(&self) -> PyIslandTransfer {
            PyIslandTransfer::from(self.island_transfer)
        }

        fn __repr__(&self) -> String {
            self.format_repr()
        }
    }
}

const DEFAULT_SOILING_CLEANING_THRESHOLD_MM: f64 = 6.0;
const DEFAULT_SOILING_LOSS_RATE_PER_DAY: f64 = 0.0015;
const DEFAULT_SOILING_GRACE_PERIOD_DAYS: f64 = 14.0;
const DEFAULT_SOILING_MAX_LOSS: f64 = 0.30;
const DEFAULT_SOILING_INITIAL_LOSS: f64 = 0.0;
const DEFAULT_SOILING_RAIN_ACCUM_HOURS: f64 = 24.0;

#[pyclass(name = "PvSoilingConfig", from_py_object)]
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PyPvSoilingConfig {
    #[pyo3(get)]
    pub cleaning_threshold_mm: f64,
    #[pyo3(get)]
    pub loss_rate_per_day: f64,
    #[pyo3(get)]
    pub grace_period_days: f64,
    #[pyo3(get)]
    pub max_loss: f64,
    #[pyo3(get)]
    pub initial_loss: f64,
    #[pyo3(get)]
    pub rain_accum_hours: f64,
}

impl Default for PyPvSoilingConfig {
    fn default() -> Self {
        Self {
            cleaning_threshold_mm: DEFAULT_SOILING_CLEANING_THRESHOLD_MM,
            loss_rate_per_day: DEFAULT_SOILING_LOSS_RATE_PER_DAY,
            grace_period_days: DEFAULT_SOILING_GRACE_PERIOD_DAYS,
            max_loss: DEFAULT_SOILING_MAX_LOSS,
            initial_loss: DEFAULT_SOILING_INITIAL_LOSS,
            rain_accum_hours: DEFAULT_SOILING_RAIN_ACCUM_HOURS,
        }
    }
}

impl PyPvSoilingConfig {
    /// Convert user-facing soiling units (mm, per-day, days, hours) into the
    /// engine's SI `SoilingConfig`. Shared by standalone `PV` and hybrid
    /// `Battery(dc_pv={"soiling": ...})`.
    pub(crate) fn to_soiling_config(&self) -> hares_equipment::pv::soiling::SoilingConfig {
        hares_equipment::pv::soiling::SoilingConfig {
            cleaning_threshold_m: self.cleaning_threshold_mm / 1000.0,
            rain_accum_period_s: self.rain_accum_hours * 3600.0,
            soiling_loss_rate_per_s: self.loss_rate_per_day / 86_400.0,
            grace_period_s: self.grace_period_days * 86_400.0,
            max_soiling: self.max_loss,
            initial_soiling: self.initial_loss,
        }
    }
}

const PY_SOILING_KEYS: &[&str] = &[
    "cleaning_threshold_mm",
    "loss_rate_per_day",
    "grace_period_days",
    "max_loss",
    "initial_loss",
    "rain_accum_hours",
];

fn soiling_to_json_value(
    cfg: &hares_equipment::pv::soiling::SoilingConfig,
) -> PyResult<serde_json::Value> {
    for (name, val) in [
        ("rain_accum_period_s", cfg.rain_accum_period_s),
        ("cleaning_threshold_m", cfg.cleaning_threshold_m),
        ("soiling_loss_rate_per_s", cfg.soiling_loss_rate_per_s),
        ("grace_period_s", cfg.grace_period_s),
        ("max_soiling", cfg.max_soiling),
        ("initial_soiling", cfg.initial_soiling),
    ] {
        if !val.is_finite() {
            return Err(PyValueError::new_err(format!(
                "dc_pv.soiling {name} must be finite, got {val}"
            )));
        }
    }
    serde_json::to_value(cfg).map_err(crate::py_dwelling::to_py_err_display)
}

fn dc_pv_soiling_from_py(obj: &Bound<'_, PyAny>) -> PyResult<serde_json::Value> {
    if obj.is_none() {
        return Ok(serde_json::Value::Null);
    }
    if let Ok(cfg) = obj.extract::<PyRef<'_, PyPvSoilingConfig>>() {
        return soiling_to_json_value(&cfg.to_soiling_config());
    }
    let value = crate::utils::python_to_json_value(obj)?;
    if let serde_json::Value::Object(ref map) = value
        && map.keys().any(|k| PY_SOILING_KEYS.contains(&k.as_str()))
    {
        let parsed: PyPvSoilingConfig =
            serde_json::from_value(value).map_err(crate::py_dwelling::to_py_err_display)?;
        return soiling_to_json_value(&parsed.to_soiling_config());
    }
    Ok(value)
}

fn dc_pv_from_py(obj: &Bound<'_, PyAny>) -> PyResult<hares_equipment::pv::DcPvConfig> {
    let value = if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map = serde_json::Map::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            let key: String = k
                .extract()
                .map_err(|_| PyValueError::new_err("dc_pv dict keys must be strings"))?;
            let json_val = if key == "soiling" {
                dc_pv_soiling_from_py(&v)?
            } else {
                crate::utils::python_to_json_value(&v)?
            };
            map.insert(key, json_val);
        }
        serde_json::Value::Object(map)
    } else {
        crate::utils::python_to_json_value(obj)?
    };
    serde_json::from_value::<hares_equipment::pv::DcPvConfig>(value)
        .map_err(crate::py_dwelling::to_py_err_display)
}

#[pymethods]
impl PyPvSoilingConfig {
    #[new]
    #[pyo3(signature = (
        cleaning_threshold_mm=DEFAULT_SOILING_CLEANING_THRESHOLD_MM,
        loss_rate_per_day=DEFAULT_SOILING_LOSS_RATE_PER_DAY,
        grace_period_days=DEFAULT_SOILING_GRACE_PERIOD_DAYS,
        max_loss=DEFAULT_SOILING_MAX_LOSS,
        initial_loss=DEFAULT_SOILING_INITIAL_LOSS,
        rain_accum_hours=DEFAULT_SOILING_RAIN_ACCUM_HOURS,
    ))]
    fn new(
        cleaning_threshold_mm: f64,
        loss_rate_per_day: f64,
        grace_period_days: f64,
        max_loss: f64,
        initial_loss: f64,
        rain_accum_hours: f64,
    ) -> Self {
        Self {
            cleaning_threshold_mm,
            loss_rate_per_day,
            grace_period_days,
            max_loss,
            initial_loss,
            rain_accum_hours,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "PvSoilingConfig(cleaning_threshold_mm={}, loss_rate_per_day={})",
            self.cleaning_threshold_mm, self.loss_rate_per_day
        )
    }
}

/// Serialize an optional typed config to a fresh Python value, mapping a
/// serialization failure to a `ValueError` naming the field. Every dict getter
/// routes through this so the copy-on-read contract and the error text have
/// one implementation.
fn optional_config_to_py<T: serde::Serialize>(
    py: Python<'_>,
    config: Option<&T>,
    field: &str,
) -> PyResult<Option<Py<PyAny>>> {
    config
        .map(|config| {
            let value = serde_json::to_value(config).map_err(|err| {
                PyValueError::new_err(format!("{field} config could not be serialized: {err}"))
            })?;
            crate::py_tariff::json_value_to_py(py, &value)
        })
        .transpose()
}

/// Canonicalize a battery control field (`bms_mode`, `grid_export_rule`)
/// from its Python spelling to the text `BatteryConfig` stores. A string
/// passes through; with `allow_object`, a typed mode object is serialized to
/// its JSON text. Numbers, booleans and arrays name no control policy and
/// fail here.
fn battery_control_text(
    obj: &Bound<'_, PyAny>,
    field: &str,
    allow_object: bool,
) -> PyResult<String> {
    if let Ok(text) = obj.extract::<String>() {
        return Ok(text);
    }
    if allow_object {
        let value = crate::utils::python_to_json_value(obj)?;
        if matches!(value, serde_json::Value::Object(_)) {
            return serde_json::to_string(&value).map_err(|err| {
                PyValueError::new_err(format!("Battery {field} could not be serialized: {err}"))
            });
        }
    }
    Err(PyValueError::new_err(format!(
        "Battery {field} must be a string{}",
        if allow_object { " or an object" } else { "" }
    )))
}

/// Render a stored battery control text back to its Python spelling: a typed
/// mode object becomes the dict it was built from, a JSON string becomes its
/// inner string, and a bare identifier stays the string.
fn control_text_to_py(py: Python<'_>, text: &str) -> PyResult<Py<PyAny>> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        match &value {
            serde_json::Value::Object(_) => return crate::py_tariff::json_value_to_py(py, &value),
            serde_json::Value::String(inner) => {
                return Ok(pyo3::types::PyString::new(py, inner).into_any().unbind());
            }
            _ => {}
        }
    }
    Ok(pyo3::types::PyString::new(py, text).into_any().unbind())
}

#[pyclass(name = "PV")]
#[derive(Debug)]
pub struct PyPv {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub capacity_w: f64,
    #[pyo3(get)]
    pub tilt: f64,
    #[pyo3(get)]
    pub azimuth: f64,
    #[pyo3(get)]
    pub sam_lut_path: Option<String>,
    #[pyo3(get)]
    pub soiling: Option<PyPvSoilingConfig>,
    /// The inverter's AC rating [W]; `None` derives it from the `pv_watts`
    /// `dc_ac_ratio` when configured, else the array's DC capacity (1:1).
    #[pyo3(get)]
    pub inverter_capacity_w: Option<f64>,
    /// The inverter's apparent-power rating [VA]; `None` (the default)
    /// resolves to the effective active-power rating, and a supplied value
    /// below it is rejected.
    #[pyo3(get)]
    pub inverter_capacity_va: Option<f64>,
    /// The typed shading configuration, validated at construction so an
    /// unknown key or out-of-range value fails at `PV(...)`.
    pub shading: Option<hares_equipment::pv::PvShadingConfig>,
    /// The typed optical incidence-angle-modifier configuration, validated at
    /// construction so an unknown key or out-of-range value fails at
    /// `PV(...)`.
    pub iam: Option<hares_equipment::pv::PvIamConfig>,
    /// The typed part-load inverter model, validated at construction against
    /// the AC rating (explicit `inverter_capacity_w`, or the DC capacity
    /// divided by `dc_ac_ratio` for `pv_watts`) so a malformed or incompatible
    /// curve fails at `PV(...)` rather than at `add_pv`.
    pub inverter_model: Option<hares_equipment::pv::PvInverterModelConfig>,
    /// A device-terminal AC export ceiling `[W]`; `None` leaves the inverter's
    /// own clipping as the only ceiling.
    #[pyo3(get)]
    pub export_limit_w: Option<f64>,
    /// The typed bifacial rear-irradiance configuration, validated at
    /// construction so an unknown key or out-of-range value fails at
    /// `PV(...)`.
    pub bifacial: Option<hares_equipment::pv::PvBifacialConfig>,
    /// The inverter's grid-code response surface (`der_1547`): a dict with
    /// exactly one legacy `category` or `grid_code`, plus optional
    /// `overrides`, deserialized into the typed settings at the
    /// Python→JSON boundary. `None` leaves the layer unconfigured.
    pub der_1547: Option<hares_equipment::Der1547Settings>,
    /// The electrical bus this array is wired to. `None` (the default) is
    /// the main utility service bus; a non-main id places the array behind
    /// that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
}

#[pymethods]
impl PyPv {
    #[new]
    #[pyo3(signature = (name, *, capacity_w, tilt, azimuth, sam_lut_path=None, soiling=None, inverter_capacity_w=None, inverter_capacity_va=None, shading=None, iam=None, inverter_model=None, export_limit_w=None, bifacial=None, der_1547=None, electrical_bus_id=None, **unexpected))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        capacity_w: f64,
        tilt: f64,
        azimuth: f64,
        sam_lut_path: Option<String>,
        soiling: Option<PyPvSoilingConfig>,
        inverter_capacity_w: Option<f64>,
        inverter_capacity_va: Option<f64>,
        shading: Option<&Bound<'_, PyAny>>,
        iam: Option<&Bound<'_, PyAny>>,
        inverter_model: Option<&Bound<'_, PyAny>>,
        export_limit_w: Option<&Bound<'_, PyAny>>,
        bifacial: Option<&Bound<'_, PyAny>>,
        der_1547: Option<&Bound<'_, PyAny>>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::utils::check_equipment_unexpected_kwargs("PV", "PvConfig", unexpected)?;
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "PV: electrical_bus_id")?;
        // The shading dict crosses the Python→JSON boundary and is
        // validated immediately: an unknown key (rejected by serde's
        // `deny_unknown_fields`) or an out-of-range parameter fails here,
        // not later at `add_pv`.
        let shading = match shading {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                let config = serde_json::from_value::<hares_equipment::pv::PvShadingConfig>(value)
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                config
                    .validate()
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                Some(config)
            }
            None => None,
        };
        // The optical model dicts cross the Python→JSON boundary and are
        // validated immediately: an unknown key (rejected by serde's
        // `deny_unknown_fields`) or an out-of-range parameter fails here,
        // not later at `add_pv`.
        let iam = match iam {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                let config = serde_json::from_value::<hares_equipment::pv::PvIamConfig>(value)
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                config
                    .validate()
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                Some(config)
            }
            None => None,
        };
        let bifacial = match bifacial {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                let config = serde_json::from_value::<hares_equipment::pv::PvBifacialConfig>(value)
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                config
                    .validate()
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                Some(config)
            }
            None => None,
        };
        // The part-load model is resolved against the AC rating, matching
        // `PvConfig::validate`: `sandia` and `tabulated` require an explicit
        // `inverter_capacity_w`, while `pv_watts` derives it from the DC
        // capacity and `dc_ac_ratio` when omitted.
        let inverter_model = match inverter_model {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                let config =
                    serde_json::from_value::<hares_equipment::pv::PvInverterModelConfig>(value)
                        .map_err(crate::py_dwelling::to_py_err_display)?;
                let p_ac0_w = match (inverter_capacity_w, &config) {
                    (Some(capacity_w), _) => capacity_w,
                    (
                        None,
                        hares_equipment::pv::PvInverterModelConfig::PvWatts { dc_ac_ratio, .. },
                    ) => capacity_w / dc_ac_ratio,
                    (None, _) => {
                        return Err(PyValueError::new_err(
                            "PV inverter_model requires inverter_capacity_w as the AC rating",
                        ));
                    }
                };
                config
                    .resolve(p_ac0_w)
                    .map_err(crate::py_dwelling::to_py_err_display)?;
                Some(config)
            }
            None => None,
        };
        // Extract here rather than in PyO3's argument conversion so an
        // invalid scalar type raises the same ValueError as every other
        // invalid PV option at this boundary.
        let export_limit_w = export_limit_w
            .map(|obj| {
                obj.extract::<f64>().map_err(|err| {
                    PyValueError::new_err(format!("PV export_limit_w must be a real number: {err}"))
                })
            })
            .transpose()?;
        if let Some(export) = export_limit_w
            && (!export.is_finite() || export < 0.0)
        {
            return Err(PyValueError::new_err(format!(
                "PV export_limit_w must be finite and >= 0, got {export}"
            )));
        }
        let der_1547 = match der_1547 {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                Some(
                    serde_json::from_value::<hares_equipment::Der1547Settings>(value)
                        .map_err(crate::py_dwelling::to_py_err_display)?,
                )
            }
            None => None,
        };
        Ok(Self {
            name,
            capacity_w,
            tilt,
            azimuth,
            sam_lut_path,
            soiling,
            inverter_capacity_w,
            inverter_capacity_va,
            shading,
            iam,
            inverter_model,
            export_limit_w,
            bifacial,
            der_1547,
            electrical_bus_id,
        })
    }

    /// The configured shading configuration as the dict it was built from,
    /// or `None` when unshaded. A fresh copy each read.
    #[getter]
    fn shading(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_config_to_py(py, self.shading.as_ref(), "shading")
    }

    /// The configured incidence-angle modifier as the dict it was built from,
    /// or `None` when inactive. A fresh copy each read.
    #[getter]
    fn iam(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_config_to_py(py, self.iam.as_ref(), "iam")
    }

    /// The configured part-load inverter model as the dict it was built from,
    /// or `None` when inactive. A fresh copy each read.
    #[getter]
    fn inverter_model(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_config_to_py(py, self.inverter_model.as_ref(), "inverter_model")
    }

    /// The configured bifacial rear-irradiance model as the dict it was built
    /// from, or `None` when monofacial. A fresh copy each read.
    #[getter]
    fn bifacial(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_config_to_py(py, self.bifacial.as_ref(), "bifacial")
    }

    fn __repr__(&self) -> String {
        format!(
            "PV(name={:?}, capacity_w={}, tilt={}, azimuth={}, sam_lut_path={:?})",
            self.name, self.capacity_w, self.tilt, self.azimuth, self.sam_lut_path
        )
    }
}

#[pyclass(name = "EV")]
#[derive(Debug)]
pub struct PyEv {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub capacity_j: Option<f64>,
    #[pyo3(get)]
    pub max_charging_power_w: Option<f64>,
    /// The AC charging level; `None` leaves the equipment to default to L2.
    #[pyo3(get)]
    pub charging_level: Option<PyChargingLevel>,
    /// The level-1 circuit current [A]; `None` leaves the circuit unstated.
    #[pyo3(get)]
    pub l1_current_a: Option<f64>,
    /// The level-1 circuit voltage [V]; `None` leaves the circuit unstated.
    #[pyo3(get)]
    pub l1_voltage_v: Option<f64>,
    #[pyo3(get)]
    pub initial_soc: Option<f64>,
    #[pyo3(get)]
    pub initial_connection_state: Option<PyEvConnectionState>,
    #[pyo3(get)]
    pub power_factor: Option<f64>,
    #[pyo3(get)]
    pub charger_capacity_va: Option<f64>,
    /// Explicit initial pack temperature [°C]; `None` → ambient-aware
    /// cascade at init (outdoor weather).
    #[pyo3(get)]
    pub battery_temp_c: Option<f64>,
    /// Pack plating-cutoff charge temperature [°C]; `None` → 0 °C.
    #[pyo3(get)]
    pub min_charge_temp_c: Option<f64>,
    /// Full charge power above this temperature [°C]; `None` → 10 °C.
    #[pyo3(get)]
    pub full_power_temp_c: Option<f64>,
    /// Pack preheating heater power [W]; `None` → the 5 kW pack-duty
    /// default. `Some(0.0)` models a heaterless vehicle.
    #[pyo3(get)]
    pub heater_power_w: Option<f64>,
    /// Heater activation threshold [°C]; `None` → 5 °C.
    #[pyo3(get)]
    pub heater_threshold_c: Option<f64>,
    /// Pack thermal mass [J/K]; `None` → capacity-derived (pack mass ×
    /// cell specific heat).
    #[pyo3(get)]
    pub thermal_mass_j_per_k: Option<f64>,
    /// Pack-to-ambient UA [W/K]; `None` → area-scaled default.
    #[pyo3(get)]
    pub ua_w_per_k: Option<f64>,
    /// Series cell count; `None` → 96 (≈350–360 V nominal).
    #[pyo3(get)]
    pub n_series: Option<u32>,
    /// Parallel string count; `None` → derived from capacity.
    #[pyo3(get)]
    pub n_parallel: Option<u32>,
    /// Cell internal resistance [Ω]; `None` → the 5 mΩ cell default.
    #[pyo3(get)]
    pub cell_resistance_ohm: Option<f64>,
    /// Cell chemistry; `None` → the NMC OCV/U_neg tables.
    #[pyo3(get)]
    pub chemistry: Option<PyBatteryChemistry>,
    /// Wall-to-wheels fuel economy [J/m]; `None` → the equipment default.
    #[pyo3(get)]
    pub fuel_economy_j_per_m: Option<f64>,
    /// Optional 4D charging curve LUT (soc × temp × c_rate × soh → power_fraction).
    pub charging_curve_lut: Option<RegularGridInterpolator>,
    /// Whether the dwelling auto-registers the built-in `EvDriver:<name>`
    /// actor; `None` keeps the `Auto` default.
    #[pyo3(get)]
    pub driver_mode: Option<PyEvDriverMode>,
    /// The export inverter's grid-code response surface (`der_1547`): a
    /// dict with exactly one legacy `category` or `grid_code`, plus optional
    /// `overrides`, deserialized into the typed settings at the
    /// Python→JSON boundary. `None` leaves the layer unconfigured.
    pub der_1547: Option<hares_equipment::Der1547Settings>,
    /// The electrical bus this vehicle's charger is wired to. `None` (the
    /// default) is the main utility service bus; a non-main id places the
    /// charger behind that sub-bus.
    #[pyo3(get)]
    pub electrical_bus_id: Option<u16>,
}

#[pymethods]
impl PyEv {
    #[new]
    #[pyo3(signature = (name, *, capacity_j=None, max_charging_power_w=None, charging_level=None, l1_current_a=None, l1_voltage_v=None, initial_soc=None, initial_connection_state=None, power_factor=None, charger_capacity_va=None, battery_temp_c=None, min_charge_temp_c=None, full_power_temp_c=None, heater_power_w=None, heater_threshold_c=None, thermal_mass_j_per_k=None, ua_w_per_k=None, n_series=None, n_parallel=None, cell_resistance_ohm=None, chemistry=None, fuel_economy_j_per_m=None, charging_curve_lut=None, der_1547=None, driver_mode=None, electrical_bus_id=None, **unexpected))]
    // PyO3 #[new] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        name: String,
        capacity_j: Option<f64>,
        max_charging_power_w: Option<f64>,
        charging_level: Option<PyChargingLevel>,
        l1_current_a: Option<f64>,
        l1_voltage_v: Option<f64>,
        initial_soc: Option<f64>,
        initial_connection_state: Option<PyEvConnectionState>,
        power_factor: Option<f64>,
        charger_capacity_va: Option<f64>,
        battery_temp_c: Option<f64>,
        min_charge_temp_c: Option<f64>,
        full_power_temp_c: Option<f64>,
        heater_power_w: Option<f64>,
        heater_threshold_c: Option<f64>,
        thermal_mass_j_per_k: Option<f64>,
        ua_w_per_k: Option<f64>,
        n_series: Option<u32>,
        n_parallel: Option<u32>,
        cell_resistance_ohm: Option<f64>,
        chemistry: Option<PyBatteryChemistry>,
        fuel_economy_j_per_m: Option<f64>,
        charging_curve_lut: Option<&Bound<'_, PyAny>>,
        der_1547: Option<&Bound<'_, PyAny>>,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        crate::utils::check_equipment_unexpected_kwargs("EV", "EvConfig", unexpected)?;
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        let lut = match charging_curve_lut {
            Some(obj) => Some(extract_charging_lut(py, obj)?),
            None => None,
        };
        let der_1547 = match der_1547 {
            Some(obj) => {
                let value = crate::utils::python_to_json_value(obj)?;
                Some(
                    serde_json::from_value::<hares_equipment::Der1547Settings>(value)
                        .map_err(crate::py_dwelling::to_py_err_display)?,
                )
            }
            None => None,
        };
        Ok(Self {
            name,
            capacity_j,
            max_charging_power_w,
            charging_level,
            l1_current_a,
            l1_voltage_v,
            initial_soc,
            initial_connection_state,
            power_factor,
            charger_capacity_va,
            battery_temp_c,
            min_charge_temp_c,
            full_power_temp_c,
            heater_power_w,
            heater_threshold_c,
            thermal_mass_j_per_k,
            ua_w_per_k,
            n_series,
            n_parallel,
            cell_resistance_ohm,
            chemistry,
            fuel_economy_j_per_m,
            charging_curve_lut: lut,
            der_1547,
            driver_mode,
            electrical_bus_id,
        })
    }

    #[staticmethod]
    #[pyo3(signature = (vehicle_id, *, driver_mode=None, electrical_bus_id=None))]
    fn from_vehicle(
        vehicle_id: PyVehicleId,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        let rust_id: VehicleId = vehicle_id.into();
        Ok(Self::from_spec(
            rust_id.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }

    #[staticmethod]
    #[pyo3(signature = (vehicle_id, archetype_id, *, max_charging_power_w=None, driver_mode=None, electrical_bus_id=None))]
    fn from_vehicle_with_archetype(
        vehicle_id: PyVehicleId,
        archetype_id: PyEvArchetypeId,
        max_charging_power_w: Option<f64>,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        let rust_vid: VehicleId = vehicle_id.into();
        let rust_aid: EvArchetypeId = archetype_id.into();
        Ok(Self::from_spec_with_preset(
            rust_vid.spec(),
            rust_aid.preset(),
            max_charging_power_w,
            driver_mode,
            electrical_bus_id,
        ))
    }

    #[staticmethod]
    #[pyo3(signature = (id, *, driver_mode=None, electrical_bus_id=None))]
    fn by_vehicle_id(
        id: &str,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        let spec = hares_equipment::ev::catalog::by_id(id)
            .ok_or_else(|| PyValueError::new_err(format!("unknown vehicle: {id}")))?;
        Ok(Self::from_spec(spec, driver_mode, electrical_bus_id))
    }

    #[staticmethod]
    fn vehicle_catalog() -> Vec<PyVehicleId> {
        VehicleId::ALL
            .iter()
            .copied()
            .map(PyVehicleId::from)
            .collect()
    }

    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn tesla_model_y_lr(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::TeslaModelYLr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn tesla_model_y_sr(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::TeslaModelYSr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn tesla_model_3_lr(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::TeslaModel3Lr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn chevy_bolt_ev(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::ChevyBoltEv.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn chevy_bolt_euv(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::ChevyBoltEuv.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn ford_mache_sr(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::FordMacheSr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn ford_mache_er(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::FordMacheEr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn ford_lightning_er(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::FordLightningEr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn hyundai_ioniq5_lr(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::HyundaiIoniq5Lr.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn nissan_leaf30(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::NissanLeaf30.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn jeep_4xe(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::Jeep4xe.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn toyota_rav4_prime(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::ToyotaRav4Prime.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }
    #[staticmethod]
    #[pyo3(signature = (*, driver_mode=None, electrical_bus_id=None))]
    fn chevy_volt_gen1(
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let electrical_bus_id = optional_strict_u16(electrical_bus_id, "EV: electrical_bus_id")?;
        Ok(Self::from_spec(
            VehicleId::ChevyVoltGen1.spec(),
            driver_mode,
            electrical_bus_id,
        ))
    }

    fn __repr__(&self) -> String {
        let lut_info = if self.charging_curve_lut.is_some() {
            ", lut=loaded"
        } else {
            ""
        };
        format!(
            "EV(name={:?}, capacity_j={:?}, max_charging_power_w={:?}{lut_info})",
            self.name, self.capacity_j, self.max_charging_power_w
        )
    }
}

impl PyEv {
    fn from_spec(
        spec: &VehicleSpec,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<u16>,
    ) -> Self {
        Self {
            name: spec.label.to_string(),
            capacity_j: Some(spec.capacity_j()),
            max_charging_power_w: Some(spec.charger_power_w()),
            charging_level: Some(PyChargingLevel::L2),
            l1_current_a: None,
            l1_voltage_v: None,
            initial_soc: None,
            initial_connection_state: None,
            power_factor: None,
            charger_capacity_va: None,
            battery_temp_c: None,
            min_charge_temp_c: None,
            full_power_temp_c: None,
            heater_power_w: None,
            heater_threshold_c: None,
            thermal_mass_j_per_k: None,
            ua_w_per_k: None,
            n_series: None,
            n_parallel: None,
            cell_resistance_ohm: None,
            chemistry: Some(PyBatteryChemistry::from(spec.chemistry)),
            fuel_economy_j_per_m: Some(spec.fuel_economy_j_per_m()),
            charging_curve_lut: None,
            der_1547: None,
            driver_mode,
            electrical_bus_id,
        }
    }

    /// The catalog defaults plus an archetype preset's charging level and
    /// effective power: the one construction `from_vehicle_with_archetype`
    /// and `add_ev_with_driver` share, so the two paths cannot drift.
    pub(crate) fn from_spec_with_preset(
        spec: &VehicleSpec,
        preset: &hares_equipment::ev::catalog::ArchetypePreset,
        max_charging_power_w: Option<f64>,
        driver_mode: Option<PyEvDriverMode>,
        electrical_bus_id: Option<u16>,
    ) -> Self {
        let mut ev = Self::from_spec(spec, driver_mode, electrical_bus_id);
        ev.max_charging_power_w =
            Some(max_charging_power_w.unwrap_or_else(|| preset.effective_charging_power_w(spec)));
        ev.charging_level = Some(PyChargingLevel::from(preset.charging_level));
        ev
    }
}

#[pyclass(name = "TelemetryField", from_py_object)]
#[derive(Clone)]
pub struct PyTelemetryField {
    inner: RustTelemetryField,
    /// The aggregation the caller declared, `None` when it declared none and
    /// the kind's default rule applies. A field built from a Rust declaration
    /// always carries its effective rule, so this is `Some` there.
    declared_aggregation: Option<String>,
}

impl PyTelemetryField {
    pub(crate) fn new(inner: RustTelemetryField) -> Self {
        let declared_aggregation = Some(inner.aggregation.tag().to_string());
        Self {
            inner,
            declared_aggregation,
        }
    }
}

#[pymethods]
impl PyTelemetryField {
    /// Declares one telemetry channel an equipment publishes. Validated
    /// through the shared declaration parser used by `OutputVariable`.
    #[new]
    #[pyo3(signature = (
        name,
        unit,
        kind,
        aggregation=None,
        across_homes=None,
        sampling=None,
        nullable=false,
        enum_labels=None,
        description=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new_declaration(
        name: String,
        unit: String,
        kind: String,
        aggregation: Option<String>,
        across_homes: Option<String>,
        sampling: Option<String>,
        nullable: bool,
        enum_labels: Option<Vec<String>>,
        description: Option<String>,
    ) -> PyResult<Self> {
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "telemetry field: name must be non-empty",
            ));
        }
        let inner = crate::py_output_decl::parse(
            "telemetry field",
            name,
            unit,
            kind,
            aggregation.clone(),
            across_homes,
            sampling,
            nullable,
            enum_labels,
            description,
        )?;
        Ok(Self {
            inner,
            declared_aggregation: aggregation,
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn unit(&self) -> String {
        self.inner.unit.symbol().to_string()
    }

    #[getter]
    fn kind(&self) -> &'static str {
        self.inner.kind.tag()
    }

    /// The over-time aggregation the caller declared, `None` when it
    /// declared none and the kind's default rule applies.
    #[getter]
    fn aggregation(&self) -> Option<&str> {
        self.declared_aggregation.as_deref()
    }

    #[getter]
    fn across_homes(&self) -> Option<&'static str> {
        crate::py_output_decl::across_homes_tag(&self.inner)
    }

    #[getter]
    fn sampling(&self) -> &'static str {
        crate::py_output_decl::sampling_tag(&self.inner)
    }

    #[getter]
    fn nullable(&self) -> bool {
        self.inner.nullable
    }

    #[getter]
    fn enum_labels(&self) -> Option<Vec<String>> {
        crate::py_output_decl::enum_labels(&self.inner)
    }

    #[getter]
    fn description(&self) -> &str {
        &self.inner.description
    }

    fn __repr__(&self) -> String {
        format!(
            "TelemetryField({} ({}))",
            self.inner.name,
            self.inner.unit.symbol()
        )
    }
}

impl From<RustTelemetryField> for PyTelemetryField {
    fn from(inner: RustTelemetryField) -> Self {
        Self::new(inner)
    }
}

/// One port a custom equipment declares: the typed contribution channel the
/// dwelling pre-sizes and validates against. Mirrors
/// `hares_types::PortDeclaration`; the constructors only build valid
/// declarations, so an incompatible field combination cannot be expressed.
#[pyclass(name = "PortDeclaration", frozen, from_py_object)]
#[derive(Clone, Copy)]
pub struct PyPortDeclaration {
    inner: RustPortDeclaration,
}

impl PyPortDeclaration {
    /// The validated Rust declaration a custom-equipment adapter registers
    /// and pre-sizes its port slots from.
    pub(crate) fn to_rust(self) -> RustPortDeclaration {
        self.inner
    }
}

fn extract_port_bus_id(value: &Bound<'_, PyAny>) -> PyResult<u16> {
    strict_u16(value, "PortDeclaration: bus_id")
}

fn extract_port_node_id(value: &Bound<'_, PyAny>) -> PyResult<u16> {
    strict_u16(value, "PortDeclaration: node_id")
}

#[pymethods]
impl PyPortDeclaration {
    #[staticmethod]
    #[pyo3(signature = (bus_id=0))]
    fn electrical(#[pyo3(from_py_with = extract_port_bus_id)] bus_id: u16) -> Self {
        Self {
            inner: RustPortDeclaration::electrical_on_bus(BusId(bus_id)),
        }
    }

    #[staticmethod]
    fn thermal(zone: &Bound<'_, PyAny>) -> PyResult<Self> {
        let zone = strict_u16(zone, "PortDeclaration: zone")?;
        Ok(Self {
            inner: RustPortDeclaration::thermal(ZoneId(zone)),
        })
    }

    #[staticmethod]
    fn humidity(zone: &Bound<'_, PyAny>) -> PyResult<Self> {
        let zone = strict_u16(zone, "PortDeclaration: zone")?;
        Ok(Self {
            inner: RustPortDeclaration::humidity(ZoneId(zone)),
        })
    }

    #[staticmethod]
    fn fuel() -> Self {
        Self {
            inner: RustPortDeclaration::fuel(),
        }
    }

    #[staticmethod]
    #[pyo3(signature = (loop_id, fluid_type, node_id=0))]
    fn fluid(
        loop_id: &Bound<'_, PyAny>,
        fluid_type: PyFluidType,
        #[pyo3(from_py_with = extract_port_node_id)] node_id: u16,
    ) -> PyResult<Self> {
        let loop_id = strict_u16(loop_id, "PortDeclaration: loop_id")?;
        Ok(Self {
            inner: RustPortDeclaration::fluid_with_node(
                LoopId(loop_id),
                fluid_type.into(),
                FluidNodeId(node_id),
            ),
        })
    }

    #[staticmethod]
    fn custom(domain_id: &Bound<'_, PyAny>) -> PyResult<Self> {
        let domain_id = strict_u16(domain_id, "PortDeclaration: domain_id")?;
        Ok(Self {
            inner: RustPortDeclaration::custom(DomainId(domain_id)),
        })
    }

    #[getter]
    fn port_type(&self) -> PyPortType {
        PyPortType::from(self.inner.port_type)
    }

    #[getter]
    fn zone(&self) -> Option<u16> {
        self.inner.zone.map(|zone| zone.0)
    }

    #[getter]
    fn loop_id(&self) -> Option<u16> {
        self.inner.loop_id.map(|loop_id| loop_id.0)
    }

    #[getter]
    fn domain_id(&self) -> Option<u16> {
        self.inner.domain_id.map(|domain_id| domain_id.0)
    }

    #[getter]
    fn fluid_type(&self) -> Option<PyFluidType> {
        self.inner.fluid_type.map(PyFluidType::from)
    }

    #[getter]
    fn fluid_node_id(&self) -> Option<u16> {
        self.inner.fluid_node_id.map(|node| node.0)
    }

    #[getter]
    fn electrical_bus_id(&self) -> Option<u16> {
        self.inner.electrical_bus_id.map(|bus| bus.0)
    }

    fn __repr__(&self) -> String {
        format!(
            "PortDeclaration(port_type={:?}, zone={:?}, loop_id={:?}, domain_id={:?})",
            self.inner.port_type,
            self.zone(),
            self.loop_id(),
            self.domain_id()
        )
    }
}

#[pyclass(name = "EquipmentDescriptor", frozen, from_py_object)]
#[derive(Clone)]
pub struct PyEquipmentDescriptor {
    inner: RustEquipmentDescriptor,
    /// Python's declaration wrappers, retained because the Rust field stores
    /// only the effective aggregation, not whether the caller declared it.
    python_fields: Option<Vec<PyTelemetryField>>,
}

impl PyEquipmentDescriptor {
    pub(crate) fn new(inner: RustEquipmentDescriptor) -> Self {
        Self {
            inner,
            python_fields: None,
        }
    }

    /// The Rust descriptor a custom-equipment adapter caches for its
    /// zero-GIL `descriptor()` getter. The engine assigns the final id at
    /// registration, so the declaration carries the unassigned sentinel 0.
    pub(crate) fn to_rust(&self) -> RustEquipmentDescriptor {
        self.inner.clone()
    }
}

#[pymethods]
impl PyEquipmentDescriptor {
    /// Declares one equipment's static metadata. The engine assigns the
    /// final id at registration, so a declaration carries the unassigned
    /// sentinel 0. `REACTIVE` requires `ELECTRIC`, and `FUEL` requires a
    /// fuel type other than `NoFuel`: an incompatible capability/fuel
    /// combination is rejected here, not at the first step.
    #[new]
    #[pyo3(signature = (
        name,
        end_use,
        equipment_type,
        fuel_type=None,
        stage=None,
        zone=None,
        control_capabilities=None,
        core_capabilities=None,
        telemetry_fields=None,
        zone_type=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new_declaration(
        name: String,
        end_use: PyEndUse,
        equipment_type: String,
        fuel_type: Option<PyFuelType>,
        stage: Option<PyExecutionStage>,
        zone: Option<&Bound<'_, PyAny>>,
        control_capabilities: Option<PyControlCapabilities>,
        core_capabilities: Option<PyCoreCapabilities>,
        telemetry_fields: Option<Vec<PyTelemetryField>>,
        zone_type: Option<String>,
    ) -> PyResult<Self> {
        let zone = optional_strict_u16(zone, "EquipmentDescriptor: zone")?;
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "equipment descriptor: name must be non-empty",
            ));
        }
        if equipment_type.is_empty() {
            return Err(PyValueError::new_err(
                "equipment descriptor: equipment_type must be non-empty",
            ));
        }
        let fuel = fuel_type.map(FuelType::from).unwrap_or(FuelType::None);
        let caps: RustCoreCapabilities = core_capabilities.map(Into::into).unwrap_or_default();
        if caps.contains(RustCoreCapabilities::REACTIVE)
            && !caps.contains(RustCoreCapabilities::ELECTRIC)
        {
            return Err(PyValueError::new_err(format!(
                "equipment descriptor '{name}': the REACTIVE capability requires ELECTRIC"
            )));
        }
        if caps.contains(RustCoreCapabilities::FUEL) && fuel == FuelType::None {
            return Err(PyValueError::new_err(format!(
                "equipment descriptor '{name}': the FUEL capability requires a fuel type \
                 other than NoFuel"
            )));
        }
        let python_fields = telemetry_fields.unwrap_or_default();
        let rust_fields = python_fields
            .iter()
            .map(|field| field.inner.clone())
            .collect();
        Ok(Self {
            inner: RustEquipmentDescriptor {
                id: EquipmentId(0),
                name,
                end_use: RustEndUse::from(end_use),
                equipment_type: Cow::Owned(equipment_type),
                zone: zone.map(ZoneId),
                fuel,
                stage: stage
                    .map(RustExecutionStage::from)
                    .unwrap_or(RustExecutionStage::Independent),
                control_capabilities: control_capabilities
                    .map(RustControlCapabilities::from)
                    .unwrap_or_else(RustControlCapabilities::empty),
                core_capabilities: caps,
                telemetry_fields: rust_fields,
                zone_type,
            },
            python_fields: Some(python_fields),
        })
    }

    #[getter]
    fn id(&self) -> u32 {
        self.inner.id.0
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn end_use(&self) -> crate::py_enums::PyEndUse {
        crate::py_enums::PyEndUse::new(self.inner.end_use.clone())
    }

    #[getter]
    fn equipment_type(&self) -> String {
        self.inner.equipment_type.to_string()
    }

    #[getter]
    fn zone(&self) -> Option<u16> {
        self.inner.zone.map(|z| z.0)
    }

    #[getter]
    fn fuel_type(&self) -> crate::py_enums::PyFuelType {
        self.inner.fuel.into()
    }

    #[getter]
    fn stage(&self) -> crate::py_enums::PyExecutionStage {
        self.inner.stage.into()
    }

    #[getter]
    fn control_capabilities(&self) -> PyControlCapabilities {
        PyControlCapabilities::new(self.inner.control_capabilities)
    }

    #[getter]
    fn core_capabilities(&self) -> PyCoreCapabilities {
        PyCoreCapabilities::new(self.inner.core_capabilities)
    }

    #[getter]
    fn zone_type(&self) -> Option<&str> {
        self.inner.zone_type.as_deref()
    }

    #[getter]
    fn telemetry_fields(&self) -> Vec<PyTelemetryField> {
        if let Some(fields) = &self.python_fields {
            return fields.clone();
        }
        self.inner
            .telemetry_fields
            .iter()
            .map(|f| PyTelemetryField::new(f.clone()))
            .collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "EquipmentDescriptor(name={:?}, equipment_type={:?}, end_use={})",
            self.inner.name,
            self.inner.equipment_type,
            self.inner.end_use.as_str()
        )
    }
}

impl From<RustEquipmentDescriptor> for PyEquipmentDescriptor {
    fn from(inner: RustEquipmentDescriptor) -> Self {
        Self::new(inner)
    }
}

#[pyclass(name = "CoreOutput", frozen, from_py_object)]
#[derive(Clone)]
pub struct PyCoreOutput {
    inner: RustCoreOutput,
}

impl PyCoreOutput {
    pub(crate) fn new(inner: RustCoreOutput) -> Self {
        Self { inner }
    }

    /// The validated Rust output a custom-equipment adapter commits to its
    /// cached core output after the contract check.
    pub(crate) fn to_rust(&self) -> RustCoreOutput {
        self.inner.clone()
    }
}

#[pymethods]
impl PyCoreOutput {
    /// Builds one step's typed output. `electric_w` is a non-negative
    /// magnitude for `"consumption"` and `"generation"`, or a signed net
    /// for `"bidirectional"`; the `electric_w` getter always reports the
    /// signed net. Every float is rejected when non-finite,
    /// and an incompatible combination (`reactive_power_var` without
    /// `electric_w`, a `fuel_w` without its `fuel_type`) fails here.
    #[new]
    #[pyo3(signature = (
        electric_w=None,
        electric_convention="consumption",
        reactive_power_var=None,
        fuel_w=None,
        fuel_type=None,
        operating_mode=None,
        soc=None,
        thermal_output_w=None,
        sensible_cooling_w=None,
        latent_cooling_w=None,
        speed_index=None,
        setpoint_c=None,
        cop=None,
        main_power_w=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new_output(
        electric_w: Option<f64>,
        electric_convention: &str,
        reactive_power_var: Option<f64>,
        fuel_w: Option<f64>,
        fuel_type: Option<PyFuelType>,
        operating_mode: Option<PyMode>,
        soc: Option<f64>,
        thermal_output_w: Option<f64>,
        sensible_cooling_w: Option<f64>,
        latent_cooling_w: Option<f64>,
        speed_index: Option<u8>,
        setpoint_c: Option<f64>,
        cop: Option<f64>,
        main_power_w: Option<f64>,
    ) -> PyResult<Self> {
        // The convention is validated even with no `electric_w`, so a
        // misspelled value never silently passes as the default.
        let convention: fn(f64) -> Result<ElectricPower, hares_types::HaresError> =
            match electric_convention {
                "consumption" => ElectricPower::consumption,
                "generation" => ElectricPower::generation,
                "bidirectional" => ElectricPower::bidirectional,
                other => {
                    return Err(PyValueError::new_err(format!(
                        "unknown electric_convention '{other}'; it is one of \
                         'consumption', 'generation', 'bidirectional'"
                    )));
                }
            };
        let electric = match electric_w {
            None => None,
            Some(watts) => {
                crate::utils::validate_finite(watts, "electric_w")?;
                Some(convention(watts).map_err(|err| {
                    PyValueError::new_err(format!(
                        "electric_w is invalid for electric_convention \
                         '{electric_convention}': {err}"
                    ))
                })?)
            }
        };
        if reactive_power_var.is_some() && electric.is_none() {
            return Err(PyValueError::new_err(
                "reactive_power_var requires electric_w: reactive power has no meaning \
                 without real electric power",
            ));
        }
        if let Some(var) = reactive_power_var {
            crate::utils::validate_finite(var, "reactive_power_var")?;
        }
        let fuel = match (fuel_w, fuel_type) {
            (None, None) => None,
            (Some(watts), Some(kind)) => {
                if kind == PyFuelType::NoFuel {
                    return Err(PyValueError::new_err(
                        "fuel_type NoFuel cannot carry a fuel consumption",
                    ));
                }
                Some(FuelPower::new(kind.into(), watts).map_err(|_| {
                    PyValueError::new_err(format!("fuel_w must be finite and >= 0.0, got {watts}"))
                })?)
            }
            (Some(_), None) => {
                return Err(PyValueError::new_err(
                    "fuel_w requires fuel_type: a fuel consumption names the fuel it burns",
                ));
            }
            (None, Some(_)) => {
                return Err(PyValueError::new_err(
                    "fuel_type requires fuel_w: a fuel type with no consumption is meaningless",
                ));
            }
        };
        let parsed_soc = match soc {
            Some(value) => Some(Soc::try_from(value).map_err(|_| {
                PyValueError::new_err(format!("soc must be finite and in [0.0, 1.0], got {value}"))
            })?),
            None => None,
        };
        for (value, name) in [
            (thermal_output_w, "thermal_output_w"),
            (sensible_cooling_w, "sensible_cooling_w"),
            (latent_cooling_w, "latent_cooling_w"),
            (setpoint_c, "setpoint_c"),
            (cop, "cop"),
            (main_power_w, "main_power_w"),
        ] {
            if let Some(value) = value {
                crate::utils::validate_finite(value, name)?;
            }
        }
        for (value, name) in [(cop, "cop"), (main_power_w, "main_power_w")] {
            if let Some(value) = value
                && value < 0.0
            {
                return Err(PyValueError::new_err(format!(
                    "{name} must be >= 0.0, got {value}"
                )));
            }
        }
        for (value, name) in [
            (sensible_cooling_w, "sensible_cooling_w"),
            (latent_cooling_w, "latent_cooling_w"),
        ] {
            if let Some(value) = value
                && value > 0.0
            {
                return Err(PyValueError::new_err(format!(
                    "{name} must be <= 0.0, got {value}"
                )));
            }
        }
        Ok(Self {
            inner: RustCoreOutput {
                flows: CoreFlows {
                    electric_w: electric,
                    reactive_power_var,
                    fuel_w: fuel,
                    thermal_output_w,
                    sensible_cooling_w,
                    latent_cooling_w,
                },
                state: CoreState {
                    operating_mode: operating_mode.map(PyMode::into_operating_mode),
                    soc: parsed_soc,
                    speed_index,
                    setpoint_c,
                },
                performance: CorePerformance { cop, main_power_w },
            },
        })
    }

    #[getter]
    fn electric_w(&self) -> Option<f64> {
        self.inner.flows.electric_w.map(|e| e.net_consumption_w())
    }

    #[getter]
    fn electric_convention(&self) -> Option<String> {
        match self.inner.flows.electric_w {
            Some(ElectricPower::Consumption(_)) => Some("consumption".to_string()),
            Some(ElectricPower::Generation(_)) => Some("generation".to_string()),
            Some(ElectricPower::Bidirectional(_)) => Some("bidirectional".to_string()),
            None => None,
        }
    }

    #[getter]
    fn reactive_power_var(&self) -> Option<f64> {
        self.inner.flows.reactive_power_var
    }

    #[getter]
    fn fuel_w(&self) -> Option<f64> {
        self.inner.flows.fuel_w.map(|f| f.consumption_w)
    }

    #[getter]
    fn fuel_type(&self) -> Option<String> {
        self.inner.flows.fuel_w.map(|f| match f.fuel_type {
            FuelType::Electric => "Electric".to_string(),
            FuelType::Gas => "Gas".to_string(),
            FuelType::Propane => "Propane".to_string(),
            FuelType::Oil => "Oil".to_string(),
            FuelType::Wood => "Wood".to_string(),
            FuelType::Coal => "Coal".to_string(),
            FuelType::WoodPellet => "WoodPellet".to_string(),
            FuelType::None => "NoFuel".to_string(),
        })
    }

    #[getter]
    fn operating_mode(&self) -> Option<String> {
        self.inner.state.operating_mode.map(|mode| match mode {
            OperatingMode::Off => "Off".to_string(),
            OperatingMode::Heating => "Heating".to_string(),
            OperatingMode::Cooling => "Cooling".to_string(),
            OperatingMode::Defrost => "Defrost".to_string(),
            OperatingMode::Standby => "Standby".to_string(),
            OperatingMode::Charging => "Charging".to_string(),
            OperatingMode::Discharging => "Discharging".to_string(),
            OperatingMode::HeatingHP => "HeatingHP".to_string(),
            OperatingMode::HeatingER => "HeatingER".to_string(),
            OperatingMode::HeatingHPAndER => "HeatingHPAndER".to_string(),
            OperatingMode::HeatPumpWH => "HeatPumpWH".to_string(),
            OperatingMode::BackupElement => "BackupElement".to_string(),
            OperatingMode::On => "On".to_string(),
        })
    }

    #[getter]
    fn soc(&self) -> Option<f64> {
        self.inner.state.soc.map(|s| s.get())
    }

    #[getter]
    fn thermal_output_w(&self) -> Option<f64> {
        self.inner.flows.thermal_output_w
    }

    #[getter]
    fn sensible_cooling_w(&self) -> Option<f64> {
        self.inner.flows.sensible_cooling_w
    }

    #[getter]
    fn latent_cooling_w(&self) -> Option<f64> {
        self.inner.flows.latent_cooling_w
    }

    #[getter]
    fn speed_index(&self) -> Option<u8> {
        self.inner.state.speed_index
    }

    #[getter]
    fn setpoint_c(&self) -> Option<f64> {
        self.inner.state.setpoint_c
    }

    #[getter]
    fn cop(&self) -> Option<f64> {
        self.inner.performance.cop
    }

    #[getter]
    fn main_power_w(&self) -> Option<f64> {
        self.inner.performance.main_power_w
    }

    fn __repr__(&self) -> String {
        format!(
            "CoreOutput(electric_w={:?}, mode={:?}, soc={:?})",
            self.electric_w(),
            self.operating_mode(),
            self.soc()
        )
    }
}

/// Render a resolved [`ResolvedZip`] as a Python dict with one key per
/// struct field (`zp`/`ip`/`pp`/`zq`/`iq`/`pq`/`pf`/`v0`, matching the
/// `defaults/zip_parameters.toml` row names and the `"zip"` override keys)
/// plus `real_power_zip_applies`, which declares whether the real-power
/// coefficients govern the equipment's real power or are the Rule R1
/// structural `(0, 0, 1)` pin (real power from physics/DER, reactive-only
/// ZIP).
pub(crate) fn zip_to_pydict<'py>(
    py: Python<'py>,
    resolved: &hares_physics::zip::ResolvedZip,
) -> PyResult<Bound<'py, PyDict>> {
    let zip = &resolved.zip;
    let out = PyDict::new(py);
    out.set_item("zp", zip.zp)?;
    out.set_item("ip", zip.ip)?;
    out.set_item("pp", zip.pp)?;
    out.set_item("zq", zip.zq)?;
    out.set_item("iq", zip.iq)?;
    out.set_item("pq", zip.pq)?;
    out.set_item("pf", zip.pf)?;
    out.set_item("v0", zip.v0)?;
    out.set_item("real_power_zip_applies", resolved.real_power_zip_applies)?;
    Ok(out)
}

#[pyclass(name = "Equipment", frozen, from_py_object)]
#[derive(Clone)]
pub struct PyEquipment {
    descriptor: RustEquipmentDescriptor,
    core_output: RustCoreOutput,
    telemetry: RustTelemetry,
    resolved_zip: Option<hares_physics::zip::ResolvedZip>,
    electrical_bus_id: u16,
}

impl PyEquipment {
    pub(crate) fn new(
        descriptor: RustEquipmentDescriptor,
        core_output: RustCoreOutput,
        telemetry: RustTelemetry,
        resolved_zip: Option<hares_physics::zip::ResolvedZip>,
        electrical_bus_id: u16,
    ) -> Self {
        Self {
            descriptor,
            core_output,
            telemetry,
            resolved_zip,
            electrical_bus_id,
        }
    }
}

#[pymethods]
impl PyEquipment {
    #[getter]
    fn name(&self) -> &str {
        &self.descriptor.name
    }

    /// The electrical bus this equipment is wired to: `0` is the main
    /// utility service bus, a non-zero id is a backed sub-bus.
    #[getter]
    fn electrical_bus_id(&self) -> u16 {
        self.electrical_bus_id
    }

    #[getter]
    fn descriptor(&self) -> PyEquipmentDescriptor {
        PyEquipmentDescriptor::new(self.descriptor.clone())
    }

    #[getter]
    fn core_output(&self) -> PyCoreOutput {
        PyCoreOutput::new(self.core_output.clone())
    }

    /// The primary resolved ZIP/power-factor model this equipment applies to
    /// its (primary-component) real power for reactive purposes, as a dict
    /// with keys ``zp``/``ip``/``pp``/``zq``/``iq``/``pq``/``pf``/``v0``.
    ///
    /// For DER with live var control (battery, EV, PV) the ``pf`` value is
    /// the *current* effective power factor (config baseline, later mutated
    /// by a ``PowerFactorSetpoint``). ``None`` means the equipment has no
    /// electrical ZIP concept; ``pf == 0.0`` is the "reactive disabled"
    /// sentinel. ``real_power_zip_applies`` is ``True`` for scheduled/event
    /// loads and typed physics equipment (the published real coefficients
    /// govern real power at the bus voltage: the scheduled draw scales by
    /// the polynomial, the physics-computed draw by the class row through
    /// the recorded deep-sag form) and ``False`` for DER (real power comes
    /// from the equipment's own controller; only the reactive coefficients
    /// apply, with the real side the structural ``(0, 0, 1)`` pin).
    /// Pure inspection — never influences the simulation.
    #[getter]
    fn resolved_zip<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.resolved_zip
            .as_ref()
            .map(|zip| zip_to_pydict(py, zip))
            .transpose()
    }

    /// Non-authoritative diagnostic telemetry map for this equipment.
    ///
    /// For simulation-critical values (power, fuel, mode, SoC), use
    /// `equipment.core_output` instead of this dictionary.
    fn telemetry<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        for (k, v) in &self.telemetry {
            out.set_item(k, v)?;
        }
        Ok(out)
    }

    fn __repr__(&self) -> String {
        format!(
            "Equipment(name={:?}, type={:?})",
            self.descriptor.name, self.descriptor.equipment_type
        )
    }
}

// ---------------------------------------------------------------------------
// LUT table extraction helpers
// ---------------------------------------------------------------------------

/// Extract an `OcvTable` from Python data.
///
/// Accepted formats:
/// - list of (soc, voltage) tuples
/// - dict with `soc` and `voltage` keys (lists or numpy arrays)
/// - polars DataFrame with `soc` and `voltage` columns
pub fn extract_ocv_table(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<OcvTable> {
    if let Ok(list) = obj.cast::<PyList>() {
        return extract_ocv_from_tuples(list);
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        return extract_ocv_from_dict(dict);
    }
    // Try polars DataFrame
    if is_polars_dataframe(obj)? {
        return extract_ocv_from_dataframe(py, obj);
    }
    Err(PyValueError::new_err(
        "ocv_table must be a list of (soc, voltage) tuples, \
         dict with 'soc'/'voltage' keys, or polars DataFrame",
    ))
}

/// Extract a `UNegTable` from Python data.
///
/// Same formats as `extract_ocv_table` but with `soc` and `potential` keys/columns.
pub fn extract_u_neg_table(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<UNegTable> {
    if let Ok(list) = obj.cast::<PyList>() {
        return extract_u_neg_from_tuples(list);
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        return extract_u_neg_from_dict(dict);
    }
    if is_polars_dataframe(obj)? {
        return extract_u_neg_from_dataframe(py, obj);
    }
    Err(PyValueError::new_err(
        "uneg_table must be a list of (soc, potential) tuples, \
         dict with 'soc'/'potential' keys, or polars DataFrame",
    ))
}

fn is_polars_dataframe(obj: &Bound<'_, PyAny>) -> PyResult<bool> {
    if let Ok(cls) = obj.getattr("__class__")
        && let Ok(name) = cls.getattr("__name__")
        && let Ok(s) = name.extract::<String>()
    {
        return Ok(s == "DataFrame");
    }
    Ok(false)
}

fn extract_f64_column(obj: &Bound<'_, PyAny>, col: &str) -> PyResult<Vec<f64>> {
    let series = obj.call_method1("get_column", (col,))?;
    let py_list = series.call_method0("to_list")?;
    py_list.extract::<Vec<f64>>()
}

fn extract_ocv_from_tuples(list: &Bound<'_, PyList>) -> PyResult<OcvTable> {
    let mut soc_points = Vec::with_capacity(list.len());
    let mut voltage_v = Vec::with_capacity(list.len());
    for item in list.iter() {
        let (s, v): (f64, f64) = item.extract()?;
        soc_points.push(s);
        voltage_v.push(v);
    }
    OcvTable::new(soc_points, voltage_v).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn extract_ocv_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<OcvTable> {
    let soc = dict
        .get_item("soc")?
        .ok_or_else(|| PyValueError::new_err("ocv dict missing 'soc' key"))?
        .extract::<Vec<f64>>()?;
    let voltage = dict
        .get_item("voltage")?
        .ok_or_else(|| PyValueError::new_err("ocv dict missing 'voltage' key"))?
        .extract::<Vec<f64>>()?;
    OcvTable::new(soc, voltage).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn extract_ocv_from_dataframe(py: Python<'_>, df: &Bound<'_, PyAny>) -> PyResult<OcvTable> {
    let _ = py;
    let soc = extract_f64_column(df, "soc")?;
    let voltage = extract_f64_column(df, "voltage")?;
    OcvTable::new(soc, voltage).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn extract_u_neg_from_tuples(list: &Bound<'_, PyList>) -> PyResult<UNegTable> {
    let mut soc_points = Vec::with_capacity(list.len());
    let mut potential_v = Vec::with_capacity(list.len());
    for item in list.iter() {
        let (s, p): (f64, f64) = item.extract()?;
        soc_points.push(s);
        potential_v.push(p);
    }
    UNegTable::new(soc_points, potential_v).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn extract_u_neg_from_dict(dict: &Bound<'_, PyDict>) -> PyResult<UNegTable> {
    let soc = dict
        .get_item("soc")?
        .ok_or_else(|| PyValueError::new_err("uneg dict missing 'soc' key"))?
        .extract::<Vec<f64>>()?;
    let potential = dict
        .get_item("potential")?
        .ok_or_else(|| PyValueError::new_err("uneg dict missing 'potential' key"))?
        .extract::<Vec<f64>>()?;
    UNegTable::new(soc, potential).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn extract_u_neg_from_dataframe(py: Python<'_>, df: &Bound<'_, PyAny>) -> PyResult<UNegTable> {
    let _ = py;
    let soc = extract_f64_column(df, "soc")?;
    let potential = extract_f64_column(df, "potential")?;
    UNegTable::new(soc, potential).map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Python-facing protocol bridge configuration.
///
/// Registers protocol IDs that the bridge should recognise.
/// An empty or omitted `registered_protocols` means accept all.
///
/// `json_handlers` specifies protocol IDs for which a JSON payload handler
/// is configured. Each entry creates a `JsonHandler` that parses UTF-8 JSON
/// payloads of the form `[{"target": "...", "signal": {...}}]`. Without at
/// least one handler, the bridge records dispatch in telemetry but never
/// routes commands to target equipment.
#[pyclass(name = "ProtocolBridge")]
#[derive(Debug)]
pub struct PyProtocolBridge {
    #[pyo3(get)]
    pub name: String,
    #[pyo3(get)]
    pub registered_protocols: Vec<u16>,
    #[pyo3(get)]
    pub json_handlers: Vec<u16>,
}

#[pymethods]
impl PyProtocolBridge {
    #[new]
    #[pyo3(signature = (name, registered_protocols=None, json_handlers=None))]
    pub fn new(
        name: String,
        registered_protocols: Option<Vec<u16>>,
        json_handlers: Option<Vec<u16>>,
    ) -> Self {
        Self {
            name,
            registered_protocols: registered_protocols.unwrap_or_default(),
            json_handlers: json_handlers.unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::ElectricPower;

    #[test]
    fn py_core_output_missing_electric_has_no_convention() {
        let py_core = PyCoreOutput::new(RustCoreOutput::default());
        assert_eq!(py_core.electric_w(), None);
        assert_eq!(py_core.electric_convention(), None);
    }

    #[test]
    fn py_core_output_reports_electric_convention_variants() {
        let consumption = PyCoreOutput::new(RustCoreOutput {
            flows: hares_types::CoreFlows {
                electric_w: Some(ElectricPower::Consumption(1200.0)),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            consumption.electric_convention(),
            Some("consumption".to_string())
        );

        let generation = PyCoreOutput::new(RustCoreOutput {
            flows: hares_types::CoreFlows {
                electric_w: Some(ElectricPower::Generation(1200.0)),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            generation.electric_convention(),
            Some("generation".to_string())
        );

        let bidirectional = PyCoreOutput::new(RustCoreOutput {
            flows: hares_types::CoreFlows {
                electric_w: Some(ElectricPower::Bidirectional(-200.0)),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            bidirectional.electric_convention(),
            Some("bidirectional".to_string())
        );
    }
}
