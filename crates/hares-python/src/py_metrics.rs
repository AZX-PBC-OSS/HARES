//! Python bindings for the run's metrics (the result surface's `RunMetrics`).

use std::collections::BTreeMap;

use hares_core::RunMetrics;
use hares_output::metrics::{
    EnvelopeComponentLoadsKwh, GasEnergyMetrics, Reliability, SimulationCoverage,
    ZoneEnvelopeLoadsKwh, ZoneMetrics,
};
use pyo3::prelude::*;
use pyo3::types::PyDict;

#[pyclass(frozen, name = "TotalEnergyKwh")]
pub struct PyTotalEnergyKwh {
    pub(crate) inner: hares_output::metrics::TotalEnergyKwh,
}

#[pymethods]
impl PyTotalEnergyKwh {
    #[getter]
    fn net_energy_kwh(&self) -> f64 {
        self.inner.net_energy_kwh
    }

    #[getter]
    fn gross_consumption_kwh(&self) -> f64 {
        self.inner.gross_consumption_kwh
    }

    #[getter]
    fn gross_pv_generation_kwh(&self) -> f64 {
        self.inner.gross_pv_generation_kwh
    }

    #[getter]
    fn per_end_use(&self) -> BTreeMap<String, f64> {
        self.inner.per_end_use.clone()
    }

    #[getter]
    fn duration_hours(&self) -> f64 {
        self.inner.duration_hours
    }

    fn __repr__(&self) -> String {
        format!(
            "TotalEnergyKwh(net={:.2} kWh, gross_consumption={:.2} kWh, gross_pv={:.2} kWh, duration={:.1} h)",
            self.inner.net_energy_kwh,
            self.inner.gross_consumption_kwh,
            self.inner.gross_pv_generation_kwh,
            self.inner.duration_hours
        )
    }
}

#[pyclass(frozen, name = "RollingPeakKw")]
pub struct PyRollingPeakKw {
    pub(crate) inner: hares_output::metrics::RollingPeakKw,
}

#[pymethods]
impl PyRollingPeakKw {
    #[getter]
    fn peak_15min_kw(&self) -> f64 {
        self.inner.peak_15min_kw
    }

    #[getter]
    fn peak_30min_kw(&self) -> f64 {
        self.inner.peak_30min_kw
    }

    #[getter]
    fn peak_60min_kw(&self) -> f64 {
        self.inner.peak_60min_kw
    }

    fn __repr__(&self) -> String {
        format!(
            "RollingPeakKw(15min={:.2}, 30min={:.2}, 60min={:.2} kW)",
            self.inner.peak_15min_kw, self.inner.peak_30min_kw, self.inner.peak_60min_kw
        )
    }
}

#[pyclass(frozen, name = "PeakPowerKw")]
pub struct PyPeakPowerKw {
    pub(crate) inner: hares_output::metrics::PeakPowerKw,
}

#[pymethods]
impl PyPeakPowerKw {
    #[getter]
    fn per_end_use(&self) -> BTreeMap<String, f64> {
        self.inner.per_end_use.clone()
    }

    #[getter]
    fn rolling_15min_kw(&self) -> f64 {
        self.inner.rolling.peak_15min_kw
    }

    #[getter]
    fn rolling_30min_kw(&self) -> f64 {
        self.inner.rolling.peak_30min_kw
    }

    #[getter]
    fn rolling_60min_kw(&self) -> f64 {
        self.inner.rolling.peak_60min_kw
    }

    fn __repr__(&self) -> String {
        format!(
            "PeakPowerKw(rolling_15min={:.2} kW, {} end uses)",
            self.inner.rolling.peak_15min_kw,
            self.inner.per_end_use.len()
        )
    }
}

#[pyclass(frozen, name = "GridInteractionMetrics")]
pub struct PyGridInteractionMetrics {
    pub(crate) inner: hares_output::metrics::GridInteractionMetrics,
}

#[pymethods]
impl PyGridInteractionMetrics {
    #[getter]
    fn peak_import_kw(&self) -> f64 {
        self.inner.peak_import_kw
    }

    #[getter]
    fn peak_export_kw(&self) -> f64 {
        self.inner.peak_export_kw
    }

    fn __repr__(&self) -> String {
        format!(
            "GridInteractionMetrics(import={:.2}, export={:.2} kW)",
            self.inner.peak_import_kw, self.inner.peak_export_kw
        )
    }
}

#[pyclass(frozen, name = "EnvelopeComponentLoadsKwh")]
pub struct PyEnvelopeComponentLoadsKwh {
    pub(crate) inner: EnvelopeComponentLoadsKwh,
}

#[pymethods]
impl PyEnvelopeComponentLoadsKwh {
    #[getter]
    fn window_solar_kwh(&self) -> f64 {
        self.inner.window_solar_kwh
    }

    #[getter]
    fn opaque_conduction_kwh(&self) -> f64 {
        self.inner.opaque_conduction_kwh
    }

    #[getter]
    fn window_conduction_kwh(&self) -> f64 {
        self.inner.window_conduction_kwh
    }

    #[getter]
    fn internal_mass_kwh(&self) -> f64 {
        self.inner.internal_mass_kwh
    }

    #[getter]
    fn interior_lwr_kwh(&self) -> f64 {
        self.inner.interior_lwr_kwh
    }

    #[getter]
    fn infiltration_kwh(&self) -> f64 {
        self.inner.infiltration_kwh
    }

    #[getter]
    fn ventilation_kwh(&self) -> f64 {
        self.inner.ventilation_kwh
    }

    #[getter]
    fn hvac_heating_kwh(&self) -> f64 {
        self.inner.hvac_heating_kwh
    }

    #[getter]
    fn hvac_cooling_kwh(&self) -> f64 {
        self.inner.hvac_cooling_kwh
    }

    #[getter]
    fn internal_gains_kwh(&self) -> f64 {
        self.inner.internal_gains_kwh
    }

    #[getter]
    fn duct_loss_kwh(&self) -> f64 {
        self.inner.duct_loss_kwh
    }

    fn __repr__(&self) -> String {
        format!(
            "EnvelopeComponentLoadsKwh(window_solar={:.2}, hvac_heating={:.2}, hvac_cooling={:.2} kWh)",
            self.inner.window_solar_kwh, self.inner.hvac_heating_kwh, self.inner.hvac_cooling_kwh
        )
    }
}

/// One zone's envelope component loads on a multi-zone run.
#[pyclass(frozen, name = "ZoneEnvelopeLoadsKwh")]
pub struct PyZoneEnvelopeLoadsKwh {
    pub(crate) inner: ZoneEnvelopeLoadsKwh,
}

#[pymethods]
impl PyZoneEnvelopeLoadsKwh {
    #[getter]
    fn window_solar_kwh(&self) -> f64 {
        self.inner.window_solar_kwh
    }

    #[getter]
    fn window_conduction_kwh(&self) -> f64 {
        self.inner.window_conduction_kwh
    }

    #[getter]
    fn opaque_conduction_kwh(&self) -> f64 {
        self.inner.opaque_conduction_kwh
    }

    #[getter]
    fn interior_lwr_kwh(&self) -> f64 {
        self.inner.interior_lwr_kwh
    }

    #[getter]
    fn infiltration_kwh(&self) -> f64 {
        self.inner.infiltration_kwh
    }

    #[getter]
    fn ventilation_kwh(&self) -> f64 {
        self.inner.ventilation_kwh
    }

    #[getter]
    fn hvac_heating_kwh(&self) -> f64 {
        self.inner.hvac_heating_kwh
    }

    #[getter]
    fn hvac_cooling_kwh(&self) -> f64 {
        self.inner.hvac_cooling_kwh
    }

    #[getter]
    fn internal_gains_kwh(&self) -> f64 {
        self.inner.internal_gains_kwh
    }

    #[getter]
    fn internal_mass_kwh(&self) -> f64 {
        self.inner.internal_mass_kwh
    }

    #[getter]
    fn interzone_partition_kwh(&self) -> f64 {
        self.inner.interzone_partition_kwh
    }

    #[getter]
    fn interzone_sensible_kwh(&self) -> f64 {
        self.inner.interzone_sensible_kwh
    }

    fn __repr__(&self) -> String {
        format!(
            "ZoneEnvelopeLoadsKwh(window_solar={:.2}, hvac_heating={:.2}, hvac_cooling={:.2} kWh)",
            self.inner.window_solar_kwh, self.inner.hvac_heating_kwh, self.inner.hvac_cooling_kwh
        )
    }
}

#[pyclass(frozen, name = "EfficiencyMetrics")]
pub struct PyEfficiencyMetrics {
    pub(crate) inner: hares_output::metrics::EfficiencyMetrics,
}

#[pymethods]
impl PyEfficiencyMetrics {
    #[getter]
    fn hvac_heating_cop(&self) -> Option<f64> {
        self.inner.hvac_heating_cop
    }

    #[getter]
    fn hvac_cooling_cop(&self) -> Option<f64> {
        self.inner.hvac_cooling_cop
    }

    /// Seasonal cooling energy efficiency ratio: the cooling COP converted
    /// to BTU/h per W. `None` exactly when `hvac_cooling_cop` is `None`.
    #[getter]
    fn hvac_cooling_seasonal_eer(&self) -> Option<f64> {
        self.inner.hvac_cooling_seasonal_eer
    }

    /// The heating season's active steps as a fraction of the run's steps,
    /// or `None` when the heating plant or its delivered column is absent.
    #[getter]
    fn hvac_heating_runtime_fraction(&self) -> Option<f64> {
        self.inner.hvac_heating_runtime_fraction
    }

    /// The cooling season's active steps as a fraction of the run's steps,
    /// or `None` when the cooling plant or its delivered column is absent.
    #[getter]
    fn hvac_cooling_runtime_fraction(&self) -> Option<f64> {
        self.inner.hvac_cooling_runtime_fraction
    }

    #[getter]
    fn water_heater_cop(&self) -> Option<f64> {
        self.inner.water_heater_cop
    }

    #[getter]
    fn battery_round_trip_efficiency(&self) -> Option<f64> {
        self.inner.battery_round_trip_efficiency
    }

    fn __repr__(&self) -> String {
        format!(
            "EfficiencyMetrics(heating_cop={:?}, cooling_cop={:?}, \
             cooling_seasonal_eer={:?}, heating_runtime_fraction={:?}, \
             cooling_runtime_fraction={:?}, battery_eff={:?})",
            self.inner.hvac_heating_cop,
            self.inner.hvac_cooling_cop,
            self.inner.hvac_cooling_seasonal_eer,
            self.inner.hvac_heating_runtime_fraction,
            self.inner.hvac_cooling_runtime_fraction,
            self.inner.battery_round_trip_efficiency
        )
    }
}

#[pyclass(frozen, name = "GasEnergyMetrics")]
pub struct PyGasEnergyMetrics {
    pub(crate) inner: GasEnergyMetrics,
}

#[pymethods]
impl PyGasEnergyMetrics {
    #[getter]
    fn total_therms(&self) -> f64 {
        self.inner.total_therms
    }

    #[getter]
    fn total_kwh_equivalent(&self) -> f64 {
        self.inner.total_kwh_equivalent
    }

    fn __repr__(&self) -> String {
        format!(
            "GasEnergyMetrics({:.2} therms, {:.2} kWh)",
            self.inner.total_therms, self.inner.total_kwh_equivalent
        )
    }
}

/// One zone's metrics on a multi-zone run: the per-zone record
/// `RunMetrics.zone_metrics` and `FleetResult.zone_metrics` expose.
#[pyclass(frozen, name = "ZoneMetrics")]
pub struct PyZoneMetrics {
    pub(crate) inner: ZoneMetrics,
}

/// Format an optional metric as a Python float or `None` for `__repr__`.
fn format_optional_metric(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}"),
        None => "None".to_string(),
    }
}

#[pymethods]
impl PyZoneMetrics {
    #[getter]
    fn zone_key(&self) -> &str {
        &self.inner.zone_key
    }

    #[getter]
    fn display_name(&self) -> &str {
        &self.inner.display_name
    }

    #[getter]
    fn floor_area_m2(&self) -> f64 {
        self.inner.floor_area_m2
    }

    #[getter]
    fn is_conditioned(&self) -> bool {
        self.inner.is_conditioned
    }

    #[getter]
    fn served_by_hvac(&self) -> bool {
        self.inner.served_by_hvac
    }

    #[getter]
    fn mean_temp_c(&self) -> Option<f64> {
        self.inner.mean_temp_c
    }

    #[getter]
    fn min_temp_c(&self) -> Option<f64> {
        self.inner.min_temp_c
    }

    #[getter]
    fn max_temp_c(&self) -> Option<f64> {
        self.inner.max_temp_c
    }

    #[getter]
    fn comfort_hours(&self) -> Option<f64> {
        self.inner.comfort_hours
    }

    #[getter]
    fn unmet_load_hours(&self) -> Option<f64> {
        self.inner.unmet_load_hours
    }

    #[getter]
    fn unmet_heating_hours(&self) -> Option<f64> {
        self.inner.unmet_heating_hours
    }

    #[getter]
    fn unmet_cooling_hours(&self) -> Option<f64> {
        self.inner.unmet_cooling_hours
    }

    #[getter]
    fn envelope_loads_kwh(&self) -> Option<PyZoneEnvelopeLoadsKwh> {
        self.inner
            .envelope_loads_kwh
            .as_ref()
            .map(|e| PyZoneEnvelopeLoadsKwh { inner: e.clone() })
    }

    #[getter]
    fn hvac_electric_kwh(&self) -> Option<f64> {
        self.inner.hvac_electric_kwh
    }

    #[getter]
    fn hvac_heating_delivered_kwh(&self) -> Option<f64> {
        self.inner.hvac_heating_delivered_kwh
    }

    #[getter]
    fn hvac_cooling_delivered_kwh(&self) -> Option<f64> {
        self.inner.hvac_cooling_delivered_kwh
    }

    #[getter]
    fn unmet_heating_kwh(&self) -> Option<f64> {
        self.inner.unmet_heating_kwh
    }

    #[getter]
    fn unmet_cooling_kwh(&self) -> Option<f64> {
        self.inner.unmet_cooling_kwh
    }

    fn __repr__(&self) -> String {
        format!(
            "ZoneMetrics(zone_key='{}', display_name='{}', mean_temp_c={}, comfort_hours={}, unmet_load_hours={})",
            self.inner.zone_key,
            self.inner.display_name,
            format_optional_metric(self.inner.mean_temp_c),
            format_optional_metric(self.inner.comfort_hours),
            format_optional_metric(self.inner.unmet_load_hours),
        )
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}

/// The finished run's metrics: the `RunResult.metrics` getter's payload.
#[pyclass(frozen, name = "RunMetrics")]
pub struct PyRunMetrics {
    pub(crate) inner: RunMetrics,
}

#[pymethods]
impl PyRunMetrics {
    #[getter]
    fn total_energy_kwh(&self) -> PyTotalEnergyKwh {
        PyTotalEnergyKwh {
            inner: self.inner.total_energy_kwh.clone(),
        }
    }

    #[getter]
    fn peak_power_kw(&self) -> PyPeakPowerKw {
        PyPeakPowerKw {
            inner: self.inner.peak_power_kw.clone(),
        }
    }

    #[getter]
    fn comfort_hours(&self) -> Option<f64> {
        self.inner.comfort_hours
    }

    #[getter]
    fn unmet_load_hours(&self) -> Option<f64> {
        self.inner.unmet_load_hours
    }

    #[getter]
    fn renewable_energy_fraction(&self) -> Option<f64> {
        self.inner.renewable_energy_fraction
    }

    #[getter]
    fn grid_interaction(&self) -> PyGridInteractionMetrics {
        PyGridInteractionMetrics {
            inner: self.inner.grid_interaction_metrics.clone(),
        }
    }

    #[getter]
    fn envelope_loads_kwh(&self) -> Option<PyEnvelopeComponentLoadsKwh> {
        self.inner
            .envelope_loads_kwh
            .as_ref()
            .map(|e| PyEnvelopeComponentLoadsKwh { inner: e.clone() })
    }

    #[getter]
    fn efficiency(&self) -> PyEfficiencyMetrics {
        PyEfficiencyMetrics {
            inner: self.inner.efficiency.clone(),
        }
    }

    #[getter]
    fn rows_with_partial_setpoint_data_fraction(&self) -> Option<f64> {
        self.inner.rows_with_partial_setpoint_data_fraction
    }

    #[getter]
    fn simulation_duration_hours(&self) -> f64 {
        self.inner.simulation_duration_hours
    }

    #[getter]
    fn coverage(&self) -> String {
        match self.inner.coverage {
            SimulationCoverage::FullYear => "FullYear".to_string(),
            SimulationCoverage::LeapYear => "LeapYear".to_string(),
            SimulationCoverage::PartialYear => "PartialYear".to_string(),
            SimulationCoverage::MultiYear => "MultiYear".to_string(),
        }
    }

    #[getter]
    fn nan_step_count(&self) -> u64 {
        self.inner.nan_step_count
    }

    #[getter]
    fn metrics_reliability(&self) -> String {
        match self.inner.metrics_reliability {
            Reliability::Reliable => "Reliable".to_string(),
            Reliability::Degraded => "Degraded".to_string(),
        }
    }

    #[getter]
    fn gas_energy(&self) -> Option<PyGasEnergyMetrics> {
        self.inner
            .gas_energy
            .as_ref()
            .map(|g| PyGasEnergyMetrics { inner: g.clone() })
    }

    /// Per-zone metrics keyed by canonical zone key. Empty on single-zone
    /// runs; populated on multi-zone runs with every modelled zone's record.
    #[getter]
    fn zone_metrics(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let dict = PyDict::new(py);
        for (zone_key, zone_metrics) in &self.inner.zone_metrics {
            dict.set_item(
                zone_key,
                Py::new(
                    py,
                    PyZoneMetrics {
                        inner: zone_metrics.clone(),
                    },
                )?,
            )?;
        }
        Ok(dict.unbind())
    }

    /// The worst eligible conditioned zone's unmet-load hours, or `None` when
    /// no zone carries band metrics.
    #[getter]
    fn worst_zone_unmet_load_hours(&self) -> Option<f64> {
        self.inner.worst_zone_unmet_load_hours
    }

    #[getter]
    fn combined_total_energy_kwh(&self) -> f64 {
        self.inner.combined_total_energy_kwh()
    }

    fn __repr__(&self) -> String {
        let total = &self.inner.total_energy_kwh;
        let gas = self.inner.gas_energy.as_ref();
        if let Some(g) = gas {
            format!(
                "RunMetrics(electric={:.0} kWh, gas={:.0} therms, peak={:.1} kW)",
                total.net_energy_kwh,
                g.total_therms,
                self.inner.peak_power_kw.rolling.peak_15min_kw
            )
        } else {
            format!(
                "RunMetrics(electric={:.0} kWh, peak={:.1} kW)",
                total.net_energy_kwh, self.inner.peak_power_kw.rolling.peak_15min_kw
            )
        }
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}
