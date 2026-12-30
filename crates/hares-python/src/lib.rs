//! PyO3 bindings for the HARES simulation engine.

// The unit-test binary installs the workspace's shared counting allocator
// so the RL batch path's hand-run allocation measurements read real
// per-thread counts; it applies to this crate's test build alone. Under
// the profiling feature the dev-dependency `frame_golden`'s library
// installs the same allocator, and a binary holds one.
#[cfg(all(test, not(feature = "profiling")))]
#[global_allocator]
static TEST_ALLOCATOR: hares_types::alloc_count::CountingAllocator =
    hares_types::alloc_count::CountingAllocator;

use pyo3::prelude::*;

mod buffer;
mod conversions;
mod py_action_plan;
mod py_actor;
mod py_blueprint;
mod py_bridge;
mod py_calibration;
mod py_callback;
mod py_catalogue;
mod py_config;
mod py_control;
mod py_custom_equipment;
mod py_dwelling;
mod py_enums;
mod py_equipment;
mod py_external_weather;
mod py_fleet;
mod py_fleet_batch;
mod py_gym;
mod py_hvac;
mod py_inputs;
mod py_loads;
mod py_metrics;
mod py_output_decl;
mod py_pv_sizing;
mod py_report;
mod py_resolved;
mod py_result;
mod py_scenario;
mod py_schema;
mod py_spec;
mod py_tariff;
mod py_telemetry;
mod py_water_heater;
mod py_weather;
mod py_weather_resample;
mod utils;

/// The in-process benchmark entry points. The extension's Rust types stay
/// private to this crate, and a bench target is a separate crate, so a
/// bench reaches the same `pub fn`s the extension registers through this
/// `doc(hidden)` facade rather than an installed extension module (whose
/// build interpreter need not match the one the bench links).
#[doc(hidden)]
pub mod bench_api {
    use pyo3::prelude::*;

    /// Registers the extension's classes into `module`, so a benchmark can
    /// define a Python `CustomEquipment` subclass against the same classes
    /// the linked extension registers instead of an installed copy.
    pub fn register_hares_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::_hares(module)
    }
    pub use crate::py_action_plan::PyActionPlan;
    pub use crate::py_config::{PySimulationConfig, PyWarmupArg, WholeSeconds};
    pub use crate::py_dwelling::PyDwelling;
    pub use crate::py_fleet::{PyFleetObservationPlan, PySteppableFleet};
    pub use crate::py_gym::{PyObservationPlan, batch_step_py, batch_step_with_plan_py};
    pub use crate::py_inputs::PyParsedWeather;
}

use py_actor::{
    PyActor, PyDRLevel, PyDispatchRequest, PyMode, PyOutputVariable, PyPriority, PySignal,
};
use py_config::{
    PyDwellingConfig, PyGridServiceConfig, PyHealthPolicy, PyNaturalVentilationConfig,
    PySimulationConfig, PySiteLocationOverride, PyWarmupConfig,
};
use py_control::PyControlSignal;
use py_custom_equipment::{
    PyCustomEquipment, PyElectricalSummaryView, PyEnvironmentView, PyEquipmentInitContext,
    PyGridView, PyPriceSignalView, PyStepPorts, PyWeatherView, PyZoneView,
};
use py_dwelling::{PyDwelling, PyTimestepsIter};
use py_enums::{
    PyBatteryChemistry, PyBatteryProductId, PyBmsAction, PyBmsMode, PyBmsScheduleWindow,
    PyChargingLevel, PyChargingStrategy, PyControlCapabilities, PyCoreCapabilities,
    PyDepartureConstraint, PyDutyCycleComponent, PyEndUse, PyEvArchetypeId, PyEvConnectionState,
    PyEvDriverMode, PyExecutionStage, PyExtrapolationStrategy, PyFluidType, PyFuelType,
    PyGridExportRule, PyIdealCapacityMode, PyInverterPriority, PyIslandTransfer, PyLutType,
    PyPlugInPolicy, PyPortDirection, PyPortType, PyResStockVersion, PySimStatus,
    PyStormWatchTrigger, PyThermalCategory, PyVehicleId, PyVehicleType, PyWarmupCheck,
};
use py_equipment::{
    PyBattery, PyCoreOutput, PyEquipment, PyEquipmentDescriptor, PyEv, PyPortDeclaration,
    PyProtocolBridge, PyPv, PyPvSoilingConfig, PyTelemetryField,
};
use py_fleet::{
    PyAlignment, PyCoverage, PyFleet, PyFleetObservationPlan, PyFleetReport, PyFleetResult,
    PySteppableFleet,
};
use py_metrics::{
    PyEfficiencyMetrics, PyEnvelopeComponentLoadsKwh, PyGasEnergyMetrics, PyGridInteractionMetrics,
    PyPeakPowerKw, PyRollingPeakKw, PyRunMetrics, PyTotalEnergyKwh, PyZoneEnvelopeLoadsKwh,
    PyZoneMetrics,
};
use py_pv_sizing::{PyPvCandidate, PyPvSizingResult, PyRoofPlane, PyRoofShape, PyUsableRoofArea};
use py_report::{PyDestination, PyFrequency, PyReportSpec, PySelection};
use py_tariff::{
    PyElectricTariff, PyGasTariff, PyGasTariffBuilder, PyTariffBuilder, PyTariffEvaluator,
};
use py_telemetry::{PyBillingPeriodSummary, PyTariffTelemetry, PyTelemetry};
use py_weather::PyWeatherTimeSeries;

#[pymodule]
fn _hares(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyDwelling>()?;
    m.add_class::<py_calibration::PyCalibrationDwelling>()?;
    m.add_class::<py_calibration::PyCalibrationRun>()?;
    m.add_class::<py_gym::PyObservationPlan>()?;
    m.add_class::<py_action_plan::PyActionPlan>()?;
    m.add_class::<py_callback::PyBatchInfo>()?;
    m.add_class::<PyTimestepsIter>()?;
    m.add_class::<PySimulationConfig>()?;
    m.add_class::<PyGridServiceConfig>()?;
    m.add_class::<PyWarmupConfig>()?;
    m.add_class::<PySiteLocationOverride>()?;
    m.add_class::<PyDwellingConfig>()?;
    m.add_class::<PyNaturalVentilationConfig>()?;
    m.add_class::<py_scenario::PyScenarioSpec>()?;
    m.add_class::<py_scenario::PyScenarioSample>()?;
    m.add_class::<PyReportSpec>()?;
    m.add_class::<PySelection>()?;
    m.add_class::<PyFrequency>()?;
    m.add_class::<PyDestination>()?;
    m.add_class::<PyAlignment>()?;
    m.add_class::<PyControlSignal>()?;
    m.add_class::<PyTelemetry>()?;
    m.add_class::<PyCoreOutput>()?;
    m.add_class::<PyEquipment>()?;
    m.add_class::<py_hvac::PyAirConditioner>()?;
    m.add_class::<py_hvac::PyASHPCooler>()?;
    m.add_class::<py_hvac::PyASHPHeater>()?;
    m.add_class::<py_hvac::PyMSHPCooler>()?;
    m.add_class::<py_hvac::PyMSHPHeater>()?;
    m.add_class::<py_hvac::PyMSHPOutdoorUnit>()?;
    m.add_class::<py_hvac::PyMSHPHead>()?;
    m.add_class::<py_hvac::PyMultiHeadMiniSplit>()?;
    m.add_class::<py_hvac::PyGSHPHeater>()?;
    m.add_class::<py_hvac::PyGSHPCooler>()?;
    m.add_class::<py_hvac::PyRoomAC>()?;
    m.add_class::<py_loads::PyCookingRange>()?;
    m.add_class::<py_loads::PyClothesDryer>()?;
    m.add_class::<py_loads::PyPortableHeater>()?;
    m.add_class::<PyBattery>()?;
    m.add_class::<py_blueprint::PyDwellingBlueprint>()?;
    m.add_class::<py_blueprint::PyDwellingBlueprintRef>()?;
    m.add_class::<py_blueprint::ParsedInputsRef>()?;
    m.add_class::<py_inputs::PyParsedHpxml>()?;
    m.add_class::<py_inputs::PyParsedWeather>()?;
    m.add_class::<py_inputs::PyParsedSchedule>()?;
    m.add_class::<py_inputs::PyParsedDefaults>()?;
    m.add_class::<py_hvac::PyElectricBaseboard>()?;
    m.add_class::<py_hvac::PyElectricBoiler>()?;
    m.add_class::<py_hvac::PyElectricFurnace>()?;
    m.add_class::<py_water_heater::PyElectricResistanceWH>()?;
    m.add_class::<PyEv>()?;
    m.add_class::<py_hvac::PyGasBoiler>()?;
    m.add_class::<py_hvac::PyGasFurnace>()?;
    m.add_class::<py_water_heater::PyGasWaterHeater>()?;
    m.add_class::<py_water_heater::PyHeatPumpWH>()?;
    m.add_class::<py_hvac::PyIdealHVAC>()?;
    m.add_class::<py_water_heater::PyIndirectTank>()?;
    m.add_class::<py_water_heater::PyTanklessWaterHeater>()?;
    m.add_class::<PyPv>()?;
    m.add_class::<PyPvSoilingConfig>()?;
    m.add_class::<PyProtocolBridge>()?;
    m.add_class::<PyTelemetryField>()?;
    m.add_class::<PyEquipmentDescriptor>()?;
    m.add_class::<PyPortDeclaration>()?;
    m.add_class::<PyPortType>()?;
    m.add_class::<PyPortDirection>()?;
    m.add_class::<PyThermalCategory>()?;
    m.add_class::<PyWarmupCheck>()?;
    m.add_class::<PyCoreCapabilities>()?;
    m.add_class::<PyCustomEquipment>()?;
    m.add_class::<PyEnvironmentView>()?;
    m.add_class::<PyZoneView>()?;
    m.add_class::<PyWeatherView>()?;
    m.add_class::<PyGridView>()?;
    m.add_class::<PyElectricalSummaryView>()?;
    m.add_class::<PyPriceSignalView>()?;
    m.add_class::<PyEquipmentInitContext>()?;
    m.add_class::<PyStepPorts>()?;
    m.add_class::<PyFleet>()?;
    m.add_class::<PySteppableFleet>()?;
    m.add_class::<PyFleetObservationPlan>()?;
    m.add_class::<PyFleetReport>()?;
    m.add_class::<PyFleetResult>()?;
    m.add_class::<py_fleet::PyFleetTable>()?;
    m.add_class::<PyCoverage>()?;
    m.add_class::<PyActor>()?;
    m.add_class::<PyOutputVariable>()?;
    m.add_class::<PyDispatchRequest>()?;
    m.add_class::<PyMode>()?;
    m.add_class::<PyPriority>()?;
    m.add_class::<PySignal>()?;
    m.add_class::<PyDRLevel>()?;
    m.add_class::<PyEndUse>()?;
    m.add_class::<PyFuelType>()?;
    m.add_class::<PyExecutionStage>()?;
    m.add_class::<PyFluidType>()?;
    m.add_class::<PyInverterPriority>()?;
    m.add_class::<PyIdealCapacityMode>()?;
    m.add_class::<PyDutyCycleComponent>()?;
    m.add_class::<PySimStatus>()?;
    m.add_class::<PyResStockVersion>()?;
    m.add_class::<PyControlCapabilities>()?;
    m.add_class::<PyLutType>()?;
    m.add_class::<PyBatteryChemistry>()?;
    m.add_class::<PyBatteryProductId>()?;
    m.add_class::<PyChargingLevel>()?;
    m.add_class::<PyVehicleType>()?;
    m.add_class::<PyEvConnectionState>()?;
    m.add_class::<PyEvDriverMode>()?;
    m.add_class::<PyPlugInPolicy>()?;
    m.add_class::<PyVehicleId>()?;
    m.add_class::<PyEvArchetypeId>()?;
    m.add_class::<PyChargingStrategy>()?;
    m.add_class::<PyBmsMode>()?;
    m.add_class::<PyBmsAction>()?;
    m.add_class::<PyBmsScheduleWindow>()?;
    m.add_class::<PyGridExportRule>()?;
    m.add_class::<PyIslandTransfer>()?;
    m.add_class::<PyStormWatchTrigger>()?;
    m.add_class::<PyDepartureConstraint>()?;
    m.add_class::<PyExtrapolationStrategy>()?;
    m.add_class::<PyRunMetrics>()?;
    m.add_class::<PyZoneMetrics>()?;
    m.add_class::<py_catalogue::PyCatalogue>()?;
    m.add_class::<py_catalogue::PyVariable>()?;
    m.add_class::<py_result::PyRunResult>()?;
    m.add_class::<py_result::PyCapabilityFlags>()?;
    m.add_class::<py_result::PyModelValidity>()?;
    m.add_class::<py_result::PyModelCorrectionValidity>()?;
    m.add_class::<py_result::PyReportResult>()?;
    m.add_class::<py_result::PyRunHealth>()?;
    m.add_class::<py_result::PyEnergyClosureReport>()?;
    m.add_class::<py_result::PyClosureRow>()?;
    m.add_class::<py_result::PyZoneClosureRow>()?;
    m.add_class::<py_result::PyWarmupOutcome>()?;
    m.add_class::<py_result::PyWarmupResiduals>()?;
    m.add_class::<py_result::PyWarmupZoneResiduals>()?;
    m.add_class::<py_result::PyWarning>()?;
    m.add_class::<py_result::PyBuildInfo>()?;
    m.add_class::<py_result::PyProvenance>()?;
    m.add_class::<py_result::PyEquipmentProvenance>()?;
    m.add_class::<PyTotalEnergyKwh>()?;
    m.add_class::<PyPeakPowerKw>()?;
    m.add_class::<PyRollingPeakKw>()?;
    m.add_class::<PyGridInteractionMetrics>()?;
    m.add_class::<PyEnvelopeComponentLoadsKwh>()?;
    m.add_class::<PyZoneEnvelopeLoadsKwh>()?;
    m.add_class::<PyEfficiencyMetrics>()?;
    m.add_class::<PyGasEnergyMetrics>()?;
    m.add_class::<PyWeatherTimeSeries>()?;
    py_external_weather::register(m)?;
    m.add_class::<PyRoofPlane>()?;
    m.add_class::<PyRoofShape>()?;
    m.add_class::<PyUsableRoofArea>()?;
    m.add_class::<PyPvCandidate>()?;
    m.add_class::<PyPvSizingResult>()?;
    m.add_class::<PyElectricTariff>()?;
    m.add_class::<PyTariffBuilder>()?;
    m.add_class::<PyTariffEvaluator>()?;
    m.add_class::<PyGasTariff>()?;
    m.add_class::<PyGasTariffBuilder>()?;
    m.add_class::<PyBillingPeriodSummary>()?;
    m.add_class::<PyTariffTelemetry>()?;
    m.add_class::<PyHealthPolicy>()?;

    m.add(
        "HaresConfigError",
        m.py().get_type::<py_dwelling::HaresConfigError>(),
    )?;
    m.add(
        "HaresEquipmentError",
        m.py().get_type::<py_dwelling::HaresEquipmentError>(),
    )?;
    m.add(
        "HaresSimulationError",
        m.py().get_type::<py_dwelling::HaresSimulationError>(),
    )?;
    m.add(
        "HaresCallbackError",
        m.py().get_type::<py_dwelling::HaresCallbackError>(),
    )?;
    m.add(
        "HaresHealthPolicyError",
        m.py().get_type::<py_dwelling::HaresHealthPolicyError>(),
    )?;
    m.add(
        "FatalDwellingError",
        m.py().get_type::<py_dwelling::FatalDwellingError>(),
    )?;

    m.add("MIN_THERMOSTAT_BAND_C", hares_types::MIN_THERMOSTAT_BAND_C)?;
    m.add(
        "MAX_HVAC_THERMOSTAT_BAND_C",
        hares_types::MAX_HVAC_THERMOSTAT_BAND_C,
    )?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add(
        "MAX_TANK_THERMOSTAT_BAND_C",
        hares_types::MAX_TANK_THERMOSTAT_BAND_C,
    )?;

    m.add("OperatingMode", m.getattr("Mode")?)?;
    m.add("Mode", m.getattr("Mode")?)?;
    m.add("PyMode", m.getattr("Mode")?)?;

    m.add_function(wrap_pyfunction!(py_gym::batch_step_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::batch_step_with_plan_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::clip_action_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::field_bounds_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::field_bounds_table_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::infer_signal_type_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::validate_discrete_action_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_gym::build_control_signal_py, m)?)?;
    m.add_function(wrap_pyfunction!(py_catalogue::metrics_from_table, m)?)?;
    m.add_function(wrap_pyfunction!(py_result::build_info, m)?)?;
    m.add_function(wrap_pyfunction!(py_inputs::defaults_dir, m)?)?;
    m.add_function(wrap_pyfunction!(py_schema::input_schema, m)?)?;
    m.add_function(wrap_pyfunction!(py_report::_selection_from_state, m)?)?;
    m.add_function(wrap_pyfunction!(py_report::_frequency_from_state, m)?)?;
    m.add_function(wrap_pyfunction!(py_report::_destination_from_state, m)?)?;
    m.add_function(wrap_pyfunction!(py_report::_reportspec_from_state, m)?)?;
    m.add_function(wrap_pyfunction!(py_dwelling::_dwelling_from_state, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather_resample::resample_weather, m)?)?;
    m.add_function(wrap_pyfunction!(py_result::replay, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather::parse_weather, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather::parse_epw, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather::parse_psm3, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather::parse_tmy3, m)?)?;
    m.add_function(wrap_pyfunction!(py_weather::parse_resstock_csv, m)?)?;
    m.add_function(wrap_pyfunction!(
        py_pv_sizing::compute_annual_diffuse_fraction,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::default_diffuse_fraction, m)?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::is_north_facing, m)?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::infer_roof_shape, m)?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::compute_usable_area, m)?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::enumerate_pv_candidates, m)?)?;
    m.add_function(wrap_pyfunction!(py_pv_sizing::size_pv_system, m)?)?;
    m.add_function(wrap_pyfunction!(
        py_pv_sizing::required_main_panel_ampacity,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        py_pv_sizing::required_service_ampacity,
        m
    )?)?;
    Ok(())
}
