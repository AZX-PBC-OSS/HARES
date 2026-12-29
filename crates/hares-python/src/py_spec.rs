//! Shared Python-to-`EquipmentSpec` lowering for the typed equipment config
//! wrappers.
//!
//! Both `DwellingBlueprint.add_equipment` and the live `Dwelling` add/replace
//! surfaces lower the same typed wrappers through this one seam, so the
//! accepted classes, per-class spec construction, and electrical bus wiring
//! cannot drift.

use hares_input::{Building, EquipmentSpec};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::py_hvac::{
    PyASHPCooler, PyASHPHeater, PyAirConditioner, PyElectricBaseboard, PyElectricBoiler,
    PyElectricFurnace, PyGSHPCooler, PyGSHPHeater, PyGasBoiler, PyGasFurnace, PyIdealHVAC,
    PyMSHPCooler, PyMSHPHeater, PyMultiHeadMiniSplit, PyRoomAC, ac_spec_from_py,
    ashp_cooler_spec_from_py, ashp_heater_spec_from_py, baseboard_spec_from_py,
    electric_boiler_spec_from_py, electric_furnace_spec_from_py, gas_boiler_spec_from_py,
    gas_furnace_spec_from_py, gshp_cooler_spec_from_py, gshp_heater_spec_from_py,
    ideal_hvac_spec_from_py, mshp_cooler_spec_from_py, mshp_heater_spec_from_py,
    multi_head_spec_from_py, room_ac_spec_from_py,
};
use crate::py_loads::{
    PyClothesDryer, PyCookingRange, PyPortableHeater, clothes_dryer_spec_from_py,
    cooking_range_spec_from_py, portable_heater_spec_from_py,
};
use crate::py_water_heater::{
    PyElectricResistanceWH, PyGasWaterHeater, PyHeatPumpWH, PyIndirectTank, PyTanklessWaterHeater,
    elec_res_wh_spec_from_py, gas_wh_spec_from_py, hpwh_spec_from_py, indirect_tank_spec_from_py,
    tankless_wh_spec_from_py,
};

/// Lower `obj` when it is one of the typed spec-backed equipment config
/// classes, or return `None` for every other Python object.
///
/// The wrapper's declared electrical bus reaches the spec here, one seam for
/// every class that has an electrical port: the dwelling's topology then
/// registers and validates it (an unbacked non-main bus defaults to
/// `BusId::MAIN` as its parent). An `IndirectTank` has no electrical port or
/// `electrical_bus_id` property, so its spec carries no bus.
pub(crate) fn try_equipment_spec_from_py(
    obj: &Bound<'_, PyAny>,
    building: &Building,
) -> PyResult<Option<EquipmentSpec>> {
    let (mut spec, assign_bus) = if let Ok(f) = obj.extract::<PyRef<'_, PyGasFurnace>>() {
        (gas_furnace_spec_from_py(&f)?, true)
    } else if let Ok(ac) = obj.extract::<PyRef<'_, PyAirConditioner>>() {
        (ac_spec_from_py(&ac)?, true)
    } else if let Ok(ac) = obj.extract::<PyRef<'_, PyRoomAC>>() {
        (room_ac_spec_from_py(&ac)?, true)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyASHPHeater>>() {
        (ashp_heater_spec_from_py(&hp)?, true)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyASHPCooler>>() {
        (ashp_cooler_spec_from_py(&hp)?, true)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyMSHPHeater>>() {
        (mshp_heater_spec_from_py(&hp)?, true)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyMSHPCooler>>() {
        (mshp_cooler_spec_from_py(&hp)?, true)
    } else if let Ok(mshp) = obj.extract::<PyRef<'_, PyMultiHeadMiniSplit>>() {
        (multi_head_spec_from_py(&mshp, building)?, true)
    } else if let Ok(hvac) = obj.extract::<PyRef<'_, PyIdealHVAC>>() {
        (ideal_hvac_spec_from_py(&hvac)?, true)
    } else if let Ok(bb) = obj.extract::<PyRef<'_, PyElectricBaseboard>>() {
        (baseboard_spec_from_py(&bb)?, true)
    } else if let Ok(wh) = obj.extract::<PyRef<'_, PyGasWaterHeater>>() {
        (gas_wh_spec_from_py(&wh)?, true)
    } else if let Ok(wh) = obj.extract::<PyRef<'_, PyElectricResistanceWH>>() {
        (elec_res_wh_spec_from_py(&wh)?, true)
    } else if let Ok(wh) = obj.extract::<PyRef<'_, PyHeatPumpWH>>() {
        (hpwh_spec_from_py(&wh)?, true)
    } else if let Ok(gb) = obj.extract::<PyRef<'_, PyGasBoiler>>() {
        (gas_boiler_spec_from_py(&gb)?, true)
    } else if let Ok(eb) = obj.extract::<PyRef<'_, PyElectricBoiler>>() {
        (electric_boiler_spec_from_py(&eb)?, true)
    } else if let Ok(ef) = obj.extract::<PyRef<'_, PyElectricFurnace>>() {
        (electric_furnace_spec_from_py(&ef)?, true)
    } else if let Ok(wh) = obj.extract::<PyRef<'_, PyTanklessWaterHeater>>() {
        (tankless_wh_spec_from_py(&wh)?, true)
    } else if let Ok(it) = obj.extract::<PyRef<'_, PyIndirectTank>>() {
        (indirect_tank_spec_from_py(&it)?, false)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyGSHPHeater>>() {
        (gshp_heater_spec_from_py(&hp)?, true)
    } else if let Ok(hp) = obj.extract::<PyRef<'_, PyGSHPCooler>>() {
        (gshp_cooler_spec_from_py(&hp)?, true)
    } else if let Ok(range) = obj.extract::<PyRef<'_, PyCookingRange>>() {
        (cooking_range_spec_from_py(&range, building)?, true)
    } else if let Ok(dryer) = obj.extract::<PyRef<'_, PyClothesDryer>>() {
        (clothes_dryer_spec_from_py(&dryer, building)?, true)
    } else if let Ok(heater) = obj.extract::<PyRef<'_, PyPortableHeater>>() {
        (portable_heater_spec_from_py(&heater)?, true)
    } else {
        return Ok(None);
    };
    if assign_bus {
        let bus_id: Option<u16> = obj.getattr("electrical_bus_id")?.extract()?;
        spec.electrical_bus_id = bus_id.map(hares_types::BusId);
    }
    Ok(Some(spec))
}

/// Lower a blueprint `add_equipment` input, refusing anything outside the
/// typed spec-backed config classes.
pub(crate) fn blueprint_equipment_spec_from_py(
    obj: &Bound<'_, PyAny>,
    building: &Building,
) -> PyResult<EquipmentSpec> {
    try_equipment_spec_from_py(obj, building)?.ok_or_else(|| {
        PyValueError::new_err(
            "equipment must be a typed HVAC, water heater, appliance, or portable-heater config object",
        )
    })
}
