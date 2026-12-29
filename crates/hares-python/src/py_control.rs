//! Python bindings for control signals.

use hares_types::{
    ControlSignal, DRLevel, DutyCycleComponent as RustDutyCycleComponent,
    EvConnectionState as RustEvConnectionState, IdealCapacityMode, IdealZoneCapacity,
    InverterPriority, OperatingMode, ProtocolId, ZoneId, validate_usage_multiplier,
};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyType};

use crate::py_actor::{PyDRLevel, PyMode};
use crate::py_enums::{
    PyDutyCycleComponent, PyEvConnectionState, PyIdealCapacityMode, PyInverterPriority,
};
use crate::utils::{
    dict_optional, dict_required, finite_f64_optional, finite_f64_required, strict_u16,
    unexpected_keyword_error, validate_finite, validate_non_negative, validate_range,
    validate_thermal_setpoint_band,
};

/// The signal surfaces' removed-keyword check: the first offending keyword
/// of the `ControlSignal` removed-keys scope is named, then the generic
/// keyword scopes' refusal.
pub(crate) fn check_signal_kwargs(
    surface: &str,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<()> {
    let Some(kwargs) = kwargs else {
        return Ok(());
    };
    let keys = kwargs.keys();
    if keys.is_empty() {
        return Ok(());
    }
    let key = keys.get_item(0)?;
    let key_str: String = key.extract()?;
    if let Some(replacement) =
        hares_input::removed_key(hares_input::KeyScope::ControlSignal, &key_str)
    {
        return Err(PyTypeError::new_err(format!(
            "signal keyword '{key_str}' was removed: {replacement}"
        )));
    }
    Err(unexpected_keyword_error(surface, &key_str))
}

#[pyclass(name = "ControlSignal")]
#[derive(Debug)]
pub struct PyControlSignal {
    pub(crate) signal: ControlSignal,
}

#[pymethods]
impl PyControlSignal {
    #[staticmethod]
    #[pyo3(signature = (*, active_power_w, reactive_power_var=None, min_soc=None, max_soc=None, **kwargs))]
    pub fn power_setpoint(
        active_power_w: f64,
        reactive_power_var: Option<f64>,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        check_signal_kwargs("ControlSignal.power_setpoint", kwargs)?;
        // Signed per the core ControlSignal contract: positive = charge,
        // negative = discharge (V2G/V2H). Finiteness only — semantic
        // limits are the receiving equipment's to enforce.
        validate_finite(active_power_w, "active_power_w")?;
        if let Some(q) = reactive_power_var {
            validate_finite(q, "reactive_power_var")?;
        }
        // The SOC floor/ceiling are finiteness-only at this boundary —
        // semantic range checks are the receiving equipment's (the
        // SOCTarget arm validates its own same-named fields to [0, 1]
        // because there the SOC *is* the command, not a guard).
        if let Some(v) = min_soc {
            validate_finite(v, "min_soc")?;
        }
        if let Some(v) = max_soc {
            validate_finite(v, "max_soc")?;
        }
        Ok(Self {
            signal: ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (heat_c=None, cool_c=None, deadband_c=None))]
    pub fn thermal_setpoint(
        heat_c: Option<f64>,
        cool_c: Option<f64>,
        deadband_c: Option<f64>,
    ) -> PyResult<Self> {
        // Loud on non-finite setpoints at the boundary (the shared
        // validators' section rationale, `utils.rs`): a NaN setpoint's
        // comparisons are always false, so the receiving thermostat's
        // conditionals silently stop firing in release builds.
        if let Some(v) = heat_c {
            validate_finite(v, "heating_setpoint_c")?;
        }
        if let Some(v) = cool_c {
            validate_finite(v, "cooling_setpoint_c")?;
        }
        validate_thermal_setpoint_band(heat_c, cool_c, deadband_c)?;
        Ok(Self {
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: heat_c,
                cooling_setpoint_c: cool_c,
                deadband_c,
            },
        })
    }

    /// The release form of `thermal_setpoint`: hands both setpoints back to
    /// the schedule and the band back to its configured value.
    #[staticmethod]
    pub fn thermal_setpoint_release() -> Self {
        Self {
            signal: ControlSignal::thermal_release(),
        }
    }

    #[staticmethod]
    #[pyo3(signature = (heating_delta_c=None, cooling_delta_c=None))]
    pub fn thermal_setpoint_delta(
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    ) -> PyResult<Self> {
        // Same boundary rationale as `thermal_setpoint` above.
        if let Some(v) = heating_delta_c {
            validate_finite(v, "heating_delta_c")?;
        }
        if let Some(v) = cooling_delta_c {
            validate_finite(v, "cooling_delta_c")?;
        }
        Ok(Self {
            signal: ControlSignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            },
        })
    }

    #[staticmethod]
    pub fn ideal_capacity(capacity_w: f64) -> PyResult<Self> {
        validate_non_negative(capacity_w, "capacity_w")?;
        Ok(Self {
            signal: ControlSignal::IdealCapacity {
                capacity_w,
                degraded: false,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (zone, capacity_w, degraded=false))]
    pub fn ideal_capacity_for_zone(
        zone: &Bound<'_, PyAny>,
        capacity_w: f64,
        degraded: bool,
    ) -> PyResult<Self> {
        let zone = zone_scoped_id(zone, "IdealCapacityForZone: zone")?;
        validate_non_negative(capacity_w, "capacity_w")?;
        Ok(Self {
            signal: ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded,
            }),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (zone, heat_c=None, cool_c=None, deadband_c=None))]
    pub fn zone_thermal_setpoint(
        zone: &Bound<'_, PyAny>,
        heat_c: Option<f64>,
        cool_c: Option<f64>,
        deadband_c: Option<f64>,
    ) -> PyResult<Self> {
        let zone = zone_scoped_id(zone, "ZoneThermalSetpoint: zone")?;
        let signal = ControlSignal::ZoneThermalSetpoint {
            zone,
            heating_setpoint_c: heat_c,
            cooling_setpoint_c: cool_c,
            deadband_c,
        };
        signal
            .validate_numeric_bounds()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self { signal })
    }

    #[staticmethod]
    #[pyo3(signature = (zone, heating_delta_c=None, cooling_delta_c=None))]
    pub fn zone_thermal_setpoint_delta(
        zone: &Bound<'_, PyAny>,
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    ) -> PyResult<Self> {
        let zone = zone_scoped_id(zone, "ZoneThermalSetpointDelta: zone")?;
        let signal = ControlSignal::ZoneThermalSetpointDelta {
            zone,
            heating_delta_c,
            cooling_delta_c,
        };
        signal
            .validate_numeric_bounds()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self { signal })
    }

    #[staticmethod]
    #[pyo3(signature = (zone, mode))]
    pub fn zone_mode_override(zone: &Bound<'_, PyAny>, mode: Option<PyMode>) -> PyResult<Self> {
        let zone = zone_scoped_id(zone, "ZoneModeOverride: zone")?;
        Ok(Self {
            signal: ControlSignal::ZoneModeOverride {
                zone,
                mode: mode.map(PyMode::into_operating_mode),
            },
        })
    }

    #[staticmethod]
    pub fn load_fraction(fraction: f64) -> PyResult<Self> {
        validate_range(fraction, 0.0, 1.0, "fraction")?;
        Ok(Self {
            signal: ControlSignal::LoadFraction { fraction },
        })
    }

    #[staticmethod]
    pub fn usage_multiplier(multiplier: f64) -> PyResult<Self> {
        let multiplier = validate_usage_multiplier(multiplier)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self {
            signal: ControlSignal::UsageMultiplier { multiplier },
        })
    }

    #[staticmethod]
    pub fn mode_override(mode: PyMode) -> Self {
        Self {
            signal: ControlSignal::ModeOverride {
                mode: mode.into_operating_mode(),
            },
        }
    }

    #[staticmethod]
    pub fn mode_override_str(mode: &str) -> PyResult<Self> {
        Ok(Self {
            signal: ControlSignal::ModeOverride {
                mode: parse_mode(mode)?,
            },
        })
    }

    /// The release form of `mode_override`: clears a stored mode override,
    /// returning the unit to its own control.
    #[staticmethod]
    pub fn mode_override_release() -> Self {
        Self {
            signal: ControlSignal::ModeOverrideRelease,
        }
    }

    #[staticmethod]
    #[pyo3(signature = (level, duration_s=None))]
    pub fn demand_response(level: PyDRLevel, duration_s: Option<f64>) -> PyResult<Self> {
        // Same boundary rationale as `thermal_setpoint` above.
        if let Some(v) = duration_s {
            validate_finite(v, "duration_s")?;
        }
        Ok(Self {
            signal: ControlSignal::DemandResponse {
                level: level.into_dr_level(),
                duration_s,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (level, duration_s=None))]
    pub fn demand_response_str(level: &str, duration_s: Option<f64>) -> PyResult<Self> {
        // Same boundary rationale as `thermal_setpoint` above.
        if let Some(v) = duration_s {
            validate_finite(v, "duration_s")?;
        }
        Ok(Self {
            signal: ControlSignal::DemandResponse {
                level: parse_dr_level(level)?,
                duration_s,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target, min=None, max=None))]
    pub fn soc_target(target: f64, min: Option<f64>, max: Option<f64>) -> PyResult<Self> {
        validate_range(target, 0.0, 1.0, "target_soc")?;
        if let Some(v) = min {
            validate_range(v, 0.0, 1.0, "min_soc")?;
        }
        if let Some(v) = max {
            validate_range(v, 0.0, 1.0, "max_soc")?;
        }
        Ok(Self {
            signal: ControlSignal::SOCTarget {
                target_soc: target,
                min_soc: min,
                max_soc: max,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (target_rh, min_rh=None, max_rh=None))]
    pub fn humidity_setpoint(
        target_rh: f64,
        min_rh: Option<f64>,
        max_rh: Option<f64>,
    ) -> PyResult<Self> {
        // Same boundary rationale as `thermal_setpoint` above: a NaN
        // relative-humidity setpoint silently stops the humidistat's
        // conditionals in release builds.
        validate_finite(target_rh, "target_rh")?;
        if let Some(v) = min_rh {
            validate_finite(v, "min_rh")?;
        }
        if let Some(v) = max_rh {
            validate_finite(v, "max_rh")?;
        }
        Ok(Self {
            signal: ControlSignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (*, max_power_w, ramp_rate_w_per_s=None, **kwargs))]
    pub fn power_limit(
        max_power_w: f64,
        ramp_rate_w_per_s: Option<f64>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        check_signal_kwargs("ControlSignal.power_limit", kwargs)?;
        validate_non_negative(max_power_w, "max_power_w")?;
        // Same boundary rationale as `thermal_setpoint` above.
        if let Some(v) = ramp_rate_w_per_s {
            validate_finite(v, "ramp_rate_w_per_s")?;
        }
        Ok(Self {
            signal: ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (on_fraction, period_s=None, component=None))]
    pub fn duty_cycle(
        on_fraction: f64,
        period_s: Option<f64>,
        component: Option<PyDutyCycleComponent>,
    ) -> PyResult<Self> {
        validate_range(on_fraction, 0.0, 1.0, "on_fraction")?;
        // Same boundary rationale as `thermal_setpoint` above.
        if let Some(v) = period_s {
            validate_finite(v, "period_s")?;
        }
        Ok(Self {
            signal: ControlSignal::DutyCycle {
                on_fraction,
                period_s,
                component: component.map(RustDutyCycleComponent::from),
            },
        })
    }

    #[staticmethod]
    pub fn grid_connect(connected: bool) -> Self {
        Self {
            signal: ControlSignal::GridConnect { connected },
        }
    }

    #[staticmethod]
    pub fn self_consumption(enabled: bool, solar_only_charging: bool) -> Self {
        Self {
            signal: ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            },
        }
    }

    #[staticmethod]
    pub fn curtailment_percent(percent: f64) -> PyResult<Self> {
        validate_range(percent, 0.0, 100.0, "percent")?;
        Ok(Self {
            signal: ControlSignal::CurtailmentPercent { percent },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (*, var, **kwargs))]
    pub fn reactive_setpoint(var: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        check_signal_kwargs("ControlSignal.reactive_setpoint", kwargs)?;
        // Signed per the core contract (positive = absorbing, negative = supplying);
        // only — same boundary rationale as `thermal_setpoint` above.
        validate_finite(var, "var")?;
        Ok(Self {
            signal: ControlSignal::ReactiveSetpoint { var },
        })
    }

    /// The release form of the external reactive-power overrides
    /// (`reactive_setpoint`, `power_setpoint(reactive_power_var=...)` and
    /// `power_factor_setpoint`): hands the inverter's reactive output back
    /// to its own control.
    #[staticmethod]
    pub fn reactive_mode_release() -> Self {
        Self {
            signal: ControlSignal::ReactiveModeRelease,
        }
    }

    #[staticmethod]
    pub fn power_factor_setpoint(power_factor: f64) -> PyResult<Self> {
        // Semantic range ([0, 1]) is the receiving inverter's; finiteness
        // is the boundary's — same rationale as `thermal_setpoint`.
        validate_finite(power_factor, "power_factor")?;
        Ok(Self {
            signal: ControlSignal::PowerFactorSetpoint { power_factor },
        })
    }

    #[staticmethod]
    pub fn inverter_priority_mode(priority: PyInverterPriority) -> Self {
        Self {
            signal: ControlSignal::InverterPriorityMode {
                priority: priority.into(),
            },
        }
    }

    #[staticmethod]
    pub fn protocol_native(protocol_id: u16, payload: Vec<u8>) -> Self {
        Self {
            signal: ControlSignal::ProtocolNative {
                protocol: ProtocolId(protocol_id),
                payload,
            },
        }
    }

    #[staticmethod]
    pub fn ideal_capacity_mode_override(mode: PyIdealCapacityMode) -> Self {
        Self {
            signal: ControlSignal::IdealCapacityModeOverride { mode: mode.into() },
        }
    }

    #[staticmethod]
    pub fn ideal_capacity_mode_override_str(mode: &str) -> PyResult<Self> {
        let mode = match mode.to_lowercase().as_str() {
            "auto" => IdealCapacityMode::Auto,
            "on" => IdealCapacityMode::On,
            "off" => IdealCapacityMode::Off,
            _ => {
                return Err(PyValueError::new_err(format!(
                    "unsupported IdealCapacityMode `{mode}`"
                )));
            }
        };
        Ok(Self {
            signal: ControlSignal::IdealCapacityModeOverride { mode },
        })
    }

    #[staticmethod]
    pub fn ev_plug_in(state: PyEvConnectionState) -> Self {
        Self {
            signal: ControlSignal::EvPlugIn {
                state: RustEvConnectionState::from(state),
            },
        }
    }

    #[staticmethod]
    #[pyo3(signature = (*, energy_j, **kwargs))]
    pub fn ev_drive(energy_j: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        check_signal_kwargs("ControlSignal.ev_drive", kwargs)?;
        validate_non_negative(energy_j, "energy_j")?;
        Ok(Self {
            signal: ControlSignal::EvDrive { energy_j },
        })
    }

    #[staticmethod]
    #[pyo3(signature = (*, power_w, **kwargs))]
    pub fn ev_away_charge(power_w: f64, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        check_signal_kwargs("ControlSignal.ev_away_charge", kwargs)?;
        validate_non_negative(power_w, "power_w")?;
        Ok(Self {
            signal: ControlSignal::EvAwayCharge { power_w },
        })
    }

    #[staticmethod]
    pub fn ev_set_ready_by(departure_hour: f64, target_soc: f64) -> PyResult<Self> {
        // `departure_hour` is finiteness-only at this boundary — the
        // hour-of-day wrap is the receiving scheduler's. Same boundary
        // rationale as `thermal_setpoint` above.
        validate_finite(departure_hour, "departure_hour")?;
        validate_range(target_soc, 0.0, 1.0, "target_soc")?;
        Ok(Self {
            signal: ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            },
        })
    }

    #[staticmethod]
    pub fn ev_clear_ready_by() -> PyResult<Self> {
        Ok(Self {
            signal: ControlSignal::EvClearReadyBy,
        })
    }

    #[staticmethod]
    #[pyo3(signature = (fraction))]
    pub fn max_capacity_fraction(fraction: f64) -> PyResult<Self> {
        validate_range(fraction, 0.0, 1.0, "fraction")?;
        Ok(Self {
            signal: ControlSignal::MaxCapacityFraction { fraction },
        })
    }

    #[staticmethod]
    pub fn event_delay(delay_s: f64) -> PyResult<Self> {
        // Same boundary rationale as `thermal_setpoint` above: a NaN
        // delay silently stops the scheduler's elapsed-time comparison.
        validate_finite(delay_s, "delay_s")?;
        Ok(Self {
            signal: ControlSignal::EventDelay { delay_s },
        })
    }

    #[classmethod]
    pub fn from_dict(_cls: &Bound<'_, PyType>, d: &Bound<'_, PyDict>) -> PyResult<Self> {
        // The dict keys are the signal surface: each is checked against
        // the removed-keys table before the payload parses, so an old key
        // names its replacement instead of failing as a missing field.
        for key in d.keys() {
            let key_str: String = key.extract()?;
            if let Some(replacement) =
                hares_input::removed_key(hares_input::KeyScope::ControlSignal, &key_str)
            {
                return Err(PyValueError::new_err(format!(
                    "signal key '{key_str}' was removed: {replacement}"
                )));
            }
        }
        let kind: String = dict_required(d, "type")?;
        let signal = match kind.as_str() {
            "ThermalSetpoint" => {
                let heating_setpoint_c = finite_f64_optional(d, "heating_setpoint_c")?;
                let cooling_setpoint_c = finite_f64_optional(d, "cooling_setpoint_c")?;
                let deadband_c = finite_f64_optional(d, "deadband_c")?;
                validate_thermal_setpoint_band(heating_setpoint_c, cooling_setpoint_c, deadband_c)?;
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c,
                    cooling_setpoint_c,
                    deadband_c,
                }
            }
            "ModeOverride" => ControlSignal::ModeOverride {
                mode: parse_mode_or_enum(d, "mode")?,
            },
            "ModeOverrideRelease" => ControlSignal::ModeOverrideRelease,
            "PowerSetpoint" => {
                // Signed per the core contract (negative = discharge);
                // finiteness only, same as the typed constructor.
                let active_power_w = finite_f64_required(d, "active_power_w")?;
                let reactive_power_var = finite_f64_optional(d, "reactive_power_var")?;
                // Same-named fields here are finiteness-only, matching
                // the typed constructor (the SOCTarget arm below
                // validates its own to [0, 1] because there the SOC *is*
                // the command).
                ControlSignal::PowerSetpoint {
                    active_power_w,
                    reactive_power_var,
                    min_soc: finite_f64_optional(d, "min_soc")?,
                    max_soc: finite_f64_optional(d, "max_soc")?,
                }
            }
            "HumiditySetpoint" => ControlSignal::HumiditySetpoint {
                target_rh: finite_f64_required(d, "target_rh")?,
                min_rh: finite_f64_optional(d, "min_rh")?,
                max_rh: finite_f64_optional(d, "max_rh")?,
            },
            "SelfConsumption" => ControlSignal::SelfConsumption {
                enabled: dict_required(d, "enabled")?,
                solar_only_charging: dict_required(d, "solar_only_charging")?,
            },
            "PowerLimit" => {
                let max_power_w: f64 = dict_required(d, "max_power_w")?;
                validate_non_negative(max_power_w, "max_power_w")?;
                ControlSignal::PowerLimit {
                    max_power_w,
                    ramp_rate_w_per_s: finite_f64_optional(d, "ramp_rate_w_per_s")?,
                }
            }
            "SOCTarget" => {
                let target_soc: f64 = dict_required(d, "target_soc")?;
                validate_range(target_soc, 0.0, 1.0, "target_soc")?;
                let min_soc: Option<f64> = dict_optional(d, "min_soc")?;
                if let Some(v) = min_soc {
                    validate_range(v, 0.0, 1.0, "min_soc")?;
                }
                let max_soc: Option<f64> = dict_optional(d, "max_soc")?;
                if let Some(v) = max_soc {
                    validate_range(v, 0.0, 1.0, "max_soc")?;
                }
                ControlSignal::SOCTarget {
                    target_soc,
                    min_soc,
                    max_soc,
                }
            }
            "DutyCycle" => {
                let on_fraction: f64 = dict_required(d, "on_fraction")?;
                validate_range(on_fraction, 0.0, 1.0, "on_fraction")?;
                ControlSignal::DutyCycle {
                    on_fraction,
                    period_s: finite_f64_optional(d, "period_s")?,
                    component: parse_duty_cycle_component_or_enum(d, "component")?,
                }
            }
            "LoadFraction" => {
                let fraction: f64 = dict_required(d, "fraction")?;
                validate_range(fraction, 0.0, 1.0, "fraction")?;
                ControlSignal::LoadFraction { fraction }
            }
            "UsageMultiplier" => {
                let multiplier: f64 = dict_required(d, "multiplier")?;
                let multiplier = validate_usage_multiplier(multiplier)
                    .map_err(|err| PyValueError::new_err(err.to_string()))?;
                ControlSignal::UsageMultiplier { multiplier }
            }
            "GridConnect" => ControlSignal::GridConnect {
                connected: dict_required(d, "connected")?,
            },
            "DemandResponse" => ControlSignal::DemandResponse {
                level: parse_dr_level_or_enum(d, "level")?,
                duration_s: finite_f64_optional(d, "duration_s")?,
            },
            "ProtocolNative" => ControlSignal::ProtocolNative {
                protocol: ProtocolId(dict_required(d, "protocol")?),
                payload: dict_required(d, "payload")?,
            },
            "CurtailmentPercent" => {
                let percent: f64 = dict_required(d, "percent")?;
                validate_range(percent, 0.0, 100.0, "percent")?;
                ControlSignal::CurtailmentPercent { percent }
            }
            "ReactiveSetpoint" => ControlSignal::ReactiveSetpoint {
                var: finite_f64_required(d, "var")?,
            },
            "ReactiveModeRelease" => ControlSignal::ReactiveModeRelease,
            "PowerFactorSetpoint" => ControlSignal::PowerFactorSetpoint {
                power_factor: finite_f64_required(d, "power_factor")?,
            },
            "InverterPriorityMode" => ControlSignal::InverterPriorityMode {
                priority: parse_inverter_priority_or_enum(d, "priority")?,
            },
            "IdealCapacity" => {
                let capacity_w: f64 = dict_required(d, "capacity_w")?;
                validate_non_negative(capacity_w, "capacity_w")?;
                ControlSignal::IdealCapacity {
                    capacity_w,
                    degraded: false,
                }
            }
            "IdealCapacityForZone" => {
                let zone = dict_zone_id(d)?;
                let capacity_w: f64 = dict_required(d, "capacity_w")?;
                validate_non_negative(capacity_w, "capacity_w")?;
                let degraded: bool = dict_optional(d, "degraded")?.unwrap_or(false);
                ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone,
                    capacity_w,
                    degraded,
                })
            }
            "ZoneThermalSetpoint" => {
                let zone = dict_zone_id(d)?;
                let heating_setpoint_c = finite_f64_optional(d, "heating_setpoint_c")?;
                let cooling_setpoint_c = finite_f64_optional(d, "cooling_setpoint_c")?;
                let deadband_c = finite_f64_optional(d, "deadband_c")?;
                let signal = ControlSignal::ZoneThermalSetpoint {
                    zone,
                    heating_setpoint_c,
                    cooling_setpoint_c,
                    deadband_c,
                };
                signal
                    .validate_numeric_bounds()
                    .map_err(|err| PyValueError::new_err(err.to_string()))?;
                signal
            }
            "ZoneThermalSetpointDelta" => {
                let zone = dict_zone_id(d)?;
                let signal = ControlSignal::ZoneThermalSetpointDelta {
                    zone,
                    heating_delta_c: finite_f64_optional(d, "heating_delta_c")?,
                    cooling_delta_c: finite_f64_optional(d, "cooling_delta_c")?,
                };
                signal
                    .validate_numeric_bounds()
                    .map_err(|err| PyValueError::new_err(err.to_string()))?;
                signal
            }
            "ZoneModeOverride" => {
                let zone = dict_zone_id(d)?;
                let mode = parse_optional_mode_or_enum(d, "mode")?;
                ControlSignal::ZoneModeOverride { zone, mode }
            }
            "ThermalSetpointDelta" => ControlSignal::ThermalSetpointDelta {
                heating_delta_c: finite_f64_optional(d, "heating_delta_c")?,
                cooling_delta_c: finite_f64_optional(d, "cooling_delta_c")?,
            },
            "IdealCapacityModeOverride" => {
                let mode_str: String = dict_required(d, "mode")?;
                let mode = match mode_str.to_lowercase().as_str() {
                    "auto" => IdealCapacityMode::Auto,
                    "on" => IdealCapacityMode::On,
                    "off" => IdealCapacityMode::Off,
                    _ => {
                        return Err(PyValueError::new_err(format!(
                            "unsupported IdealCapacityMode `{mode_str}`"
                        )));
                    }
                };
                ControlSignal::IdealCapacityModeOverride { mode }
            }
            "EvPlugIn" => {
                let state_str: String = dict_required(d, "state")?;
                let state = state_str
                    .parse::<hares_types::EvConnectionState>()
                    .map_err(PyValueError::new_err)?;
                ControlSignal::EvPlugIn { state }
            }
            "EvDrive" => {
                let energy_j: f64 = dict_required(d, "energy_j")?;
                validate_non_negative(energy_j, "energy_j")?;
                ControlSignal::EvDrive { energy_j }
            }
            "EvAwayCharge" => {
                let power_w: f64 = dict_required(d, "power_w")?;
                validate_non_negative(power_w, "power_w")?;
                ControlSignal::EvAwayCharge { power_w }
            }
            "EvSetReadyBy" => {
                let target_soc: f64 = dict_required(d, "target_soc")?;
                validate_range(target_soc, 0.0, 1.0, "target_soc")?;
                ControlSignal::EvSetReadyBy {
                    departure_hour: finite_f64_required(d, "departure_hour")?,
                    target_soc,
                }
            }
            "EvClearReadyBy" => ControlSignal::EvClearReadyBy,
            "EventDelay" => ControlSignal::EventDelay {
                delay_s: finite_f64_required(d, "delay_s")?,
            },
            "MaxCapacityFraction" => {
                let fraction: f64 = dict_required(d, "fraction")?;
                validate_range(fraction, 0.0, 1.0, "fraction")?;
                ControlSignal::MaxCapacityFraction { fraction }
            }
            "ChargePowerLimit" => {
                let max_charge_w = finite_f64_optional(d, "max_charge_w")?;
                if let Some(w) = max_charge_w {
                    validate_non_negative(w, "max_charge_w")?;
                }
                ControlSignal::ChargePowerLimit { max_charge_w }
            }
            "NonHvacZoneInput" => {
                let zone = dict_zone_id(d)?;
                let watts = finite_f64_required(d, "watts")?;
                ControlSignal::NonHvacZoneInput { zone, watts }
            }
            _ => {
                return Err(PyValueError::new_err(format!(
                    "unsupported control signal type `{kind}`"
                )));
            }
        };

        Ok(Self { signal })
    }

    fn to_dict<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyDict>> {
        let dict = PyDict::new(py);
        match &self.signal {
            ControlSignal::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            } => {
                dict.set_item("type", "PowerSetpoint")?;
                dict.set_item("active_power_w", active_power_w)?;
                if let Some(q) = reactive_power_var {
                    dict.set_item("reactive_power_var", q)?;
                }
                if let Some(v) = min_soc {
                    dict.set_item("min_soc", v)?;
                }
                if let Some(v) = max_soc {
                    dict.set_item("max_soc", v)?;
                }
            }
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                dict.set_item("type", "ThermalSetpoint")?;
                if let Some(v) = heating_setpoint_c {
                    dict.set_item("heating_setpoint_c", v)?;
                }
                if let Some(v) = cooling_setpoint_c {
                    dict.set_item("cooling_setpoint_c", v)?;
                }
                if let Some(v) = deadband_c {
                    dict.set_item("deadband_c", v)?;
                }
            }
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            } => {
                dict.set_item("type", "ThermalSetpointDelta")?;
                if let Some(v) = heating_delta_c {
                    dict.set_item("heating_delta_c", v)?;
                }
                if let Some(v) = cooling_delta_c {
                    dict.set_item("cooling_delta_c", v)?;
                }
            }
            ControlSignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            } => {
                dict.set_item("type", "HumiditySetpoint")?;
                dict.set_item("target_rh", target_rh)?;
                if let Some(v) = min_rh {
                    dict.set_item("min_rh", v)?;
                }
                if let Some(v) = max_rh {
                    dict.set_item("max_rh", v)?;
                }
            }
            ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            } => {
                dict.set_item("type", "PowerLimit")?;
                dict.set_item("max_power_w", max_power_w)?;
                if let Some(v) = ramp_rate_w_per_s {
                    dict.set_item("ramp_rate_w_per_s", v)?;
                }
            }
            ControlSignal::ChargePowerLimit { max_charge_w } => {
                dict.set_item("type", "ChargePowerLimit")?;
                if let Some(v) = max_charge_w {
                    dict.set_item("max_charge_w", v)?;
                }
            }
            ControlSignal::DutyCycle {
                on_fraction,
                period_s,
                component,
            } => {
                dict.set_item("type", "DutyCycle")?;
                dict.set_item("on_fraction", on_fraction)?;
                if let Some(v) = period_s {
                    dict.set_item("period_s", v)?;
                }
                if let Some(c) = component {
                    let c_str = match c {
                        RustDutyCycleComponent::Compressor => "Compressor",
                        RustDutyCycleComponent::BackupElement => "BackupElement",
                    };
                    dict.set_item("component", c_str)?;
                }
            }
            ControlSignal::GridConnect { connected } => {
                dict.set_item("type", "GridConnect")?;
                dict.set_item("connected", connected)?;
            }
            ControlSignal::SelfConsumption {
                enabled,
                solar_only_charging,
            } => {
                dict.set_item("type", "SelfConsumption")?;
                dict.set_item("enabled", enabled)?;
                dict.set_item("solar_only_charging", solar_only_charging)?;
            }
            ControlSignal::CurtailmentPercent { percent } => {
                dict.set_item("type", "CurtailmentPercent")?;
                dict.set_item("percent", percent)?;
            }
            ControlSignal::ReactiveSetpoint { var } => {
                dict.set_item("type", "ReactiveSetpoint")?;
                dict.set_item("var", var)?;
            }
            ControlSignal::ReactiveModeRelease => {
                dict.set_item("type", "ReactiveModeRelease")?;
            }
            ControlSignal::PowerFactorSetpoint { power_factor } => {
                dict.set_item("type", "PowerFactorSetpoint")?;
                dict.set_item("power_factor", power_factor)?;
            }
            ControlSignal::InverterPriorityMode { priority } => {
                dict.set_item("type", "InverterPriorityMode")?;
                let p_str = match priority {
                    InverterPriority::Watt => "Watt",
                    InverterPriority::Var => "Var",
                    InverterPriority::Cpf => "Cpf",
                };
                dict.set_item("priority", p_str)?;
            }
            ControlSignal::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => {
                dict.set_item("type", "SOCTarget")?;
                dict.set_item("target_soc", target_soc)?;
                if let Some(v) = min_soc {
                    dict.set_item("min_soc", v)?;
                }
                if let Some(v) = max_soc {
                    dict.set_item("max_soc", v)?;
                }
            }
            ControlSignal::LoadFraction { fraction } => {
                dict.set_item("type", "LoadFraction")?;
                dict.set_item("fraction", fraction)?;
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                dict.set_item("type", "UsageMultiplier")?;
                dict.set_item("multiplier", multiplier)?;
            }
            ControlSignal::ModeOverride { mode } => {
                dict.set_item("type", "ModeOverride")?;
                dict.set_item("mode", operating_mode_name(*mode))?;
            }
            ControlSignal::ModeOverrideRelease => {
                dict.set_item("type", "ModeOverrideRelease")?;
            }
            ControlSignal::DemandResponse { level, duration_s } => {
                dict.set_item("type", "DemandResponse")?;
                let l_str = match level {
                    DRLevel::Normal => "Normal",
                    DRLevel::Moderate => "Moderate",
                    DRLevel::High => "High",
                    DRLevel::Critical => "Critical",
                    DRLevel::GridEmergency => "GridEmergency",
                };
                dict.set_item("level", l_str)?;
                if let Some(v) = duration_s {
                    dict.set_item("duration_s", v)?;
                }
            }
            ControlSignal::ProtocolNative { protocol, payload } => {
                dict.set_item("type", "ProtocolNative")?;
                dict.set_item("protocol", protocol.0)?;
                dict.set_item("payload", PyBytes::new(py, payload))?;
            }
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                dict.set_item("type", "IdealCapacity")?;
                dict.set_item("capacity_w", capacity_w)?;
                dict.set_item("degraded", degraded)?;
            }
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded,
            }) => {
                dict.set_item("type", "IdealCapacityForZone")?;
                dict.set_item("zone", zone.0)?;
                dict.set_item("capacity_w", capacity_w)?;
                dict.set_item("degraded", degraded)?;
            }
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => {
                dict.set_item("type", "ZoneThermalSetpoint")?;
                dict.set_item("zone", zone.0)?;
                if let Some(v) = heating_setpoint_c {
                    dict.set_item("heating_setpoint_c", v)?;
                }
                if let Some(v) = cooling_setpoint_c {
                    dict.set_item("cooling_setpoint_c", v)?;
                }
                if let Some(v) = deadband_c {
                    dict.set_item("deadband_c", v)?;
                }
            }
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c,
                cooling_delta_c,
            } => {
                dict.set_item("type", "ZoneThermalSetpointDelta")?;
                dict.set_item("zone", zone.0)?;
                if let Some(v) = heating_delta_c {
                    dict.set_item("heating_delta_c", v)?;
                }
                if let Some(v) = cooling_delta_c {
                    dict.set_item("cooling_delta_c", v)?;
                }
            }
            ControlSignal::ZoneModeOverride { zone, mode } => {
                dict.set_item("type", "ZoneModeOverride")?;
                dict.set_item("zone", zone.0)?;
                if let Some(mode) = mode {
                    dict.set_item("mode", operating_mode_name(*mode))?;
                }
            }
            ControlSignal::IdealCapacityModeOverride { mode } => {
                dict.set_item("type", "IdealCapacityModeOverride")?;
                let m_str = match mode {
                    IdealCapacityMode::Auto => "Auto",
                    IdealCapacityMode::On => "On",
                    IdealCapacityMode::Off => "Off",
                };
                dict.set_item("mode", m_str)?;
            }
            ControlSignal::EvPlugIn { state } => {
                dict.set_item("type", "EvPlugIn")?;
                dict.set_item("state", format!("{state}"))?;
            }
            ControlSignal::EvDrive { energy_j } => {
                dict.set_item("type", "EvDrive")?;
                dict.set_item("energy_j", energy_j)?;
            }
            ControlSignal::EvAwayCharge { power_w } => {
                dict.set_item("type", "EvAwayCharge")?;
                dict.set_item("power_w", power_w)?;
            }
            ControlSignal::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                dict.set_item("type", "EvSetReadyBy")?;
                dict.set_item("departure_hour", departure_hour)?;
                dict.set_item("target_soc", target_soc)?;
            }
            ControlSignal::EvClearReadyBy => {
                dict.set_item("type", "EvClearReadyBy")?;
            }
            ControlSignal::EventDelay { delay_s } => {
                dict.set_item("type", "EventDelay")?;
                dict.set_item("delay_s", delay_s)?;
            }
            ControlSignal::MaxCapacityFraction { fraction } => {
                dict.set_item("type", "MaxCapacityFraction")?;
                dict.set_item("fraction", fraction)?;
            }
            ControlSignal::NonHvacZoneInput { zone, watts } => {
                dict.set_item("type", "NonHvacZoneInput")?;
                dict.set_item("zone", zone.0)?;
                dict.set_item("watts", watts)?;
            }
        }
        Ok(dict)
    }

    fn __repr__(&self) -> String {
        format!("ControlSignal({:?})", self.signal)
    }
}

fn operating_mode_name(mode: OperatingMode) -> &'static str {
    match mode {
        OperatingMode::Off => "Off",
        OperatingMode::Heating => "Heating",
        OperatingMode::Cooling => "Cooling",
        OperatingMode::Defrost => "Defrost",
        OperatingMode::Standby => "Standby",
        OperatingMode::Charging => "Charging",
        OperatingMode::Discharging => "Discharging",
        OperatingMode::HeatingHP => "HeatingHP",
        OperatingMode::HeatingER => "HeatingER",
        OperatingMode::HeatingHPAndER => "HeatingHPAndER",
        OperatingMode::HeatPumpWH => "HeatPumpWH",
        OperatingMode::BackupElement => "BackupElement",
        OperatingMode::On => "On",
    }
}

fn zone_scoped_id(value: &Bound<'_, PyAny>, context: &str) -> PyResult<ZoneId> {
    strict_u16(value, context).map(ZoneId)
}

fn dict_zone_id(d: &Bound<'_, PyDict>) -> PyResult<ZoneId> {
    let zone_val = d
        .get_item("zone")?
        .ok_or_else(|| PyValueError::new_err("missing required key `zone`"))?;
    if zone_val.is_instance_of::<PyBool>() {
        return Err(PyValueError::new_err(
            "invalid value for `zone`: bool is not a zone id",
        ));
    }
    let zone: u16 = zone_val
        .extract()
        .map_err(|_| PyValueError::new_err("invalid value for `zone`"))?;
    Ok(ZoneId(zone))
}

fn parse_optional_mode_or_enum(
    d: &Bound<'_, PyDict>,
    key: &str,
) -> PyResult<Option<OperatingMode>> {
    let Some(value) = d.get_item(key)? else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    if let Ok(mode) = value.extract::<PyMode>() {
        return Ok(Some(mode.into_operating_mode()));
    }
    if let Ok(s) = value.extract::<String>() {
        return Ok(Some(parse_mode(&s)?));
    }
    Err(PyValueError::new_err(format!("invalid value for `{key}`")))
}

fn parse_mode(mode: &str) -> PyResult<OperatingMode> {
    match mode {
        "Off" => Ok(OperatingMode::Off),
        "Heating" => Ok(OperatingMode::Heating),
        "Cooling" => Ok(OperatingMode::Cooling),
        "Defrost" => Ok(OperatingMode::Defrost),
        "Standby" => Ok(OperatingMode::Standby),
        "Charging" => Ok(OperatingMode::Charging),
        "Discharging" => Ok(OperatingMode::Discharging),
        "HeatingHP" => Ok(OperatingMode::HeatingHP),
        "HeatingER" => Ok(OperatingMode::HeatingER),
        "HeatingHPAndER" => Ok(OperatingMode::HeatingHPAndER),
        "HeatPumpWH" => Ok(OperatingMode::HeatPumpWH),
        "BackupElement" => Ok(OperatingMode::BackupElement),
        "On" => Ok(OperatingMode::On),
        _ => Err(PyValueError::new_err(format!(
            "unsupported OperatingMode `{mode}`"
        ))),
    }
}

fn parse_dr_level(level: &str) -> PyResult<DRLevel> {
    match level {
        "Normal" => Ok(DRLevel::Normal),
        "Moderate" => Ok(DRLevel::Moderate),
        "High" => Ok(DRLevel::High),
        "Critical" => Ok(DRLevel::Critical),
        "GridEmergency" => Ok(DRLevel::GridEmergency),
        _ => Err(PyValueError::new_err(format!(
            "unsupported DRLevel `{level}`"
        ))),
    }
}

fn parse_inverter_priority(priority: &str) -> PyResult<InverterPriority> {
    match priority {
        "Watt" => Ok(InverterPriority::Watt),
        "Var" => Ok(InverterPriority::Var),
        "Cpf" => Ok(InverterPriority::Cpf),
        _ => Err(PyValueError::new_err(format!(
            "unsupported InverterPriority `{priority}`"
        ))),
    }
}

fn parse_mode_or_enum(d: &Bound<'_, PyDict>, key: &str) -> PyResult<OperatingMode> {
    if let Some(value) = d.get_item(key)? {
        if let Ok(mode) = value.extract::<PyMode>() {
            return Ok(mode.into_operating_mode());
        }
        if let Ok(s) = value.extract::<String>() {
            return parse_mode(&s);
        }
    }
    Err(PyValueError::new_err(format!("invalid value for `{key}`")))
}

fn parse_dr_level_or_enum(d: &Bound<'_, PyDict>, key: &str) -> PyResult<DRLevel> {
    if let Some(value) = d.get_item(key)? {
        if let Ok(level) = value.extract::<PyDRLevel>() {
            return Ok(level.into_dr_level());
        }
        if let Ok(s) = value.extract::<String>() {
            return parse_dr_level(&s);
        }
    }
    Err(PyValueError::new_err(format!("invalid value for `{key}`")))
}

fn parse_inverter_priority_or_enum(d: &Bound<'_, PyDict>, key: &str) -> PyResult<InverterPriority> {
    if let Some(value) = d.get_item(key)? {
        if let Ok(priority) = value.extract::<PyInverterPriority>() {
            return Ok(priority.into());
        }
        if let Ok(s) = value.extract::<String>() {
            return parse_inverter_priority(&s);
        }
    }
    Err(PyValueError::new_err(format!("invalid value for `{key}`")))
}

fn parse_duty_cycle_component_or_enum(
    d: &Bound<'_, PyDict>,
    key: &str,
) -> PyResult<Option<RustDutyCycleComponent>> {
    if let Some(value) = d.get_item(key)? {
        if value.is_none() {
            return Ok(None);
        }
        if let Ok(component) = value.extract::<PyDutyCycleComponent>() {
            return Ok(Some(component.into()));
        }
        if let Ok(s) = value.extract::<String>() {
            return Ok(match s.to_lowercase().as_str() {
                "compressor" | "hp" => Some(RustDutyCycleComponent::Compressor),
                "backupelement" | "backup" | "er" => Some(RustDutyCycleComponent::BackupElement),
                _ => {
                    return Err(PyValueError::new_err(format!(
                        "unsupported DutyCycleComponent `{s}`"
                    )));
                }
            });
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_delay_constructs_correct_signal() {
        let sig = PyControlSignal::event_delay(30.0).unwrap();
        assert!(matches!(
            sig.signal,
            ControlSignal::EventDelay { delay_s: 30.0 }
        ));
    }

    // --- constructor validation: non-negative ---

    #[test]
    fn power_setpoint_accepts_negative_discharge() {
        // Signed per the core contract: negative = discharge.
        let sig = PyControlSignal::power_setpoint(-1000.0, None, None, None, None)
            .expect("negative watts are a discharge command");
        assert!(matches!(
            sig.signal,
            ControlSignal::PowerSetpoint {
                active_power_w: -1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None
            }
        ));
    }

    #[test]
    fn power_setpoint_accepts_zero_and_positive() {
        assert!(PyControlSignal::power_setpoint(0.0, None, None, None, None).is_ok());
        assert!(PyControlSignal::power_setpoint(1000.0, None, None, None, None).is_ok());
    }

    #[test]
    fn ideal_capacity_rejects_negative() {
        assert!(PyControlSignal::ideal_capacity(-1.0).is_err());
    }

    #[test]
    fn ideal_capacity_accepts_zero_and_positive() {
        assert!(PyControlSignal::ideal_capacity(0.0).is_ok());
        assert!(PyControlSignal::ideal_capacity(5000.0).is_ok());
    }

    #[test]
    fn power_limit_rejects_negative() {
        assert!(PyControlSignal::power_limit(-1.0, None, None).is_err());
    }

    #[test]
    fn power_limit_accepts_zero_and_positive() {
        assert!(PyControlSignal::power_limit(0.0, None, None).is_ok());
        assert!(PyControlSignal::power_limit(5000.0, None, None).is_ok());
    }

    #[test]
    fn ev_drive_rejects_negative_energy() {
        assert!(PyControlSignal::ev_drive(-1.0, None).is_err());
    }

    #[test]
    fn ev_drive_accepts_zero_and_positive() {
        assert!(PyControlSignal::ev_drive(0.0, None).is_ok());
        assert!(PyControlSignal::ev_drive(5.0e6, None).is_ok());
    }

    #[test]
    fn ev_away_charge_rejects_negative_power() {
        assert!(PyControlSignal::ev_away_charge(-1.0, None).is_err());
    }

    #[test]
    fn ev_away_charge_accepts_zero_and_positive() {
        assert!(PyControlSignal::ev_away_charge(0.0, None).is_ok());
        assert!(PyControlSignal::ev_away_charge(11_500.0, None).is_ok());
    }

    // --- constructor validation: fraction [0, 1] ---

    #[test]
    fn load_fraction_rejects_out_of_range() {
        assert!(PyControlSignal::load_fraction(-0.1).is_err());
        assert!(PyControlSignal::load_fraction(1.1).is_err());
    }

    #[test]
    fn load_fraction_accepts_boundaries() {
        assert!(PyControlSignal::load_fraction(0.0).is_ok());
        assert!(PyControlSignal::load_fraction(1.0).is_ok());
        assert!(PyControlSignal::load_fraction(0.75).is_ok());
    }

    #[test]
    fn usage_multiplier_rejects_negative_and_non_finite() {
        for bad in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                PyControlSignal::usage_multiplier(bad).is_err(),
                "multiplier {bad} must be rejected"
            );
        }
    }

    #[test]
    fn usage_multiplier_accepts_zero_above_one_and_canonicalizes_negative_zero() {
        for ok in [0.0, 0.5, 1.0, 2.0] {
            assert!(PyControlSignal::usage_multiplier(ok).is_ok());
        }
        let sig = PyControlSignal::usage_multiplier(-0.0).unwrap();
        match sig.signal {
            ControlSignal::UsageMultiplier { multiplier } => {
                assert_eq!(multiplier.to_bits(), 0.0_f64.to_bits());
            }
            other => panic!("unexpected signal: {other:?}"),
        }
    }

    #[test]
    fn duty_cycle_rejects_out_of_range_fraction() {
        assert!(PyControlSignal::duty_cycle(-0.1, None, None).is_err());
        assert!(PyControlSignal::duty_cycle(1.5, None, None).is_err());
    }

    #[test]
    fn duty_cycle_accepts_boundaries() {
        assert!(PyControlSignal::duty_cycle(0.0, None, None).is_ok());
        assert!(PyControlSignal::duty_cycle(1.0, None, None).is_ok());
        assert!(PyControlSignal::duty_cycle(0.5, Some(300.0), None).is_ok());
    }

    #[test]
    fn max_capacity_fraction_rejects_out_of_range() {
        assert!(PyControlSignal::max_capacity_fraction(-0.1).is_err());
        assert!(PyControlSignal::max_capacity_fraction(1.1).is_err());
    }

    #[test]
    fn max_capacity_fraction_accepts_boundaries() {
        assert!(PyControlSignal::max_capacity_fraction(0.0).is_ok());
        assert!(PyControlSignal::max_capacity_fraction(1.0).is_ok());
    }

    // --- constructor validation: SOC [0, 1] ---

    #[test]
    fn soc_target_rejects_out_of_range() {
        assert!(PyControlSignal::soc_target(-0.1, None, None).is_err());
        assert!(PyControlSignal::soc_target(1.1, None, None).is_err());
        assert!(PyControlSignal::soc_target(0.5, Some(-0.1), None).is_err());
        assert!(PyControlSignal::soc_target(0.5, None, Some(1.1)).is_err());
    }

    #[test]
    fn soc_target_accepts_boundaries() {
        assert!(PyControlSignal::soc_target(0.0, None, None).is_ok());
        assert!(PyControlSignal::soc_target(1.0, None, None).is_ok());
        assert!(PyControlSignal::soc_target(0.8, Some(0.2), Some(1.0)).is_ok());
    }

    #[test]
    fn ev_set_ready_by_rejects_out_of_range_soc() {
        assert!(PyControlSignal::ev_set_ready_by(7.0, -0.1).is_err());
        assert!(PyControlSignal::ev_set_ready_by(7.0, 1.1).is_err());
    }

    #[test]
    fn ev_set_ready_by_accepts_boundaries() {
        assert!(PyControlSignal::ev_set_ready_by(7.0, 0.0).is_ok());
        assert!(PyControlSignal::ev_set_ready_by(7.0, 1.0).is_ok());
        assert!(PyControlSignal::ev_set_ready_by(7.0, 0.85).is_ok());
    }

    // --- constructor validation: percent [0, 100] ---

    #[test]
    fn curtailment_percent_rejects_out_of_range() {
        assert!(PyControlSignal::curtailment_percent(-1.0).is_err());
        assert!(PyControlSignal::curtailment_percent(100.1).is_err());
    }

    #[test]
    fn curtailment_percent_accepts_boundaries() {
        assert!(PyControlSignal::curtailment_percent(0.0).is_ok());
        assert!(PyControlSignal::curtailment_percent(100.0).is_ok());
        assert!(PyControlSignal::curtailment_percent(50.0).is_ok());
    }

    // --- from_dict validation ---

    fn test_requires_python<F>(f: F)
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
    fn from_dict_accepts_negative_discharge_power_setpoint() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "PowerSetpoint").unwrap();
            d.set_item("active_power_w", -1000.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_ok());
        });
    }

    #[test]
    fn from_dict_rejects_negative_max_power() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "PowerLimit").unwrap();
            d.set_item("max_power_w", -1.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_soc() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "SOCTarget").unwrap();
            d.set_item("target_soc", 1.5_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_duty_cycle() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "DutyCycle").unwrap();
            d.set_item("on_fraction", 1.5_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_load_fraction() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "LoadFraction").unwrap();
            d.set_item("fraction", -0.5_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_curtailment() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "CurtailmentPercent").unwrap();
            d.set_item("percent", 150.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_negative_capacity_w() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "IdealCapacity").unwrap();
            d.set_item("capacity_w", -1.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_negative_ev_drive() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "EvDrive").unwrap();
            d.set_item("energy_j", -1.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_round_trips_usage_multiplier_and_rejects_invalid_values() {
        test_requires_python(|py| {
            let cls = py.get_type::<PyControlSignal>();
            let d = PyDict::new(py);
            d.set_item("type", "UsageMultiplier").unwrap();
            d.set_item("multiplier", 2.5_f64).unwrap();
            let sig = PyControlSignal::from_dict(&cls, &d).unwrap();
            assert_eq!(
                sig.signal,
                ControlSignal::UsageMultiplier { multiplier: 2.5 }
            );
            let round_tripped = sig.to_dict(py).unwrap();
            let back = PyControlSignal::from_dict(&cls, &round_tripped).unwrap();
            assert_eq!(back.signal, sig.signal);

            for bad in [-0.1_f64, f64::NAN, f64::INFINITY] {
                let bad_dict = PyDict::new(py);
                bad_dict.set_item("type", "UsageMultiplier").unwrap();
                bad_dict.set_item("multiplier", bad).unwrap();
                assert!(
                    PyControlSignal::from_dict(&cls, &bad_dict).is_err(),
                    "from_dict must reject multiplier {bad}"
                );
            }
        });
    }

    #[test]
    fn from_dict_rejects_negative_ev_away_charge() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "EvAwayCharge").unwrap();
            d.set_item("power_w", -1.0_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_ev_target_soc() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "EvSetReadyBy").unwrap();
            d.set_item("departure_hour", 7.0_f64).unwrap();
            d.set_item("target_soc", 1.5_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_out_of_range_max_capacity_fraction() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "MaxCapacityFraction").unwrap();
            d.set_item("fraction", -0.5_f64).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_accepts_valid_boundary_values() {
        test_requires_python(|py| {
            let cls = py.get_type::<PyControlSignal>();
            let cases: [(&str, &[(&str, f64)]); 17] = [
                ("PowerSetpoint", &[("active_power_w", 0.0)]),
                ("PowerLimit", &[("max_power_w", 0.0)]),
                ("SOCTarget", &[("target_soc", 0.0)]),
                ("SOCTarget", &[("target_soc", 1.0)]),
                ("DutyCycle", &[("on_fraction", 0.0)]),
                ("DutyCycle", &[("on_fraction", 1.0)]),
                ("LoadFraction", &[("fraction", 0.0)]),
                ("LoadFraction", &[("fraction", 1.0)]),
                ("UsageMultiplier", &[("multiplier", 0.0)]),
                ("UsageMultiplier", &[("multiplier", 2.0)]),
                ("CurtailmentPercent", &[("percent", 0.0)]),
                ("CurtailmentPercent", &[("percent", 100.0)]),
                ("IdealCapacity", &[("capacity_w", 0.0)]),
                ("EvDrive", &[("energy_j", 0.0)]),
                ("EvAwayCharge", &[("power_w", 0.0)]),
                ("MaxCapacityFraction", &[("fraction", 0.0)]),
                ("MaxCapacityFraction", &[("fraction", 1.0)]),
            ];
            for (variant, fields) in cases {
                let d = PyDict::new(py);
                d.set_item("type", variant).unwrap();
                for &(k, v) in fields {
                    d.set_item(k, v).unwrap();
                }
                let result = PyControlSignal::from_dict(&cls, &d);
                assert!(
                    result.is_ok(),
                    "from_dict should accept {variant} with {fields:?}, got {result:?}"
                );
            }
        });
    }

    #[test]
    fn zone_scoped_dict_signals_round_trip_their_payloads() {
        test_requires_python(|py| {
            let cls = py.get_type::<PyControlSignal>();
            let check = |d: &Bound<'_, PyDict>, expected: ControlSignal| {
                let parsed = PyControlSignal::from_dict(&cls, d).expect("zone dict parses");
                assert_eq!(parsed.signal, expected);
                let round_tripped = parsed.to_dict(py).expect("zone dict serialises");
                let reparsed =
                    PyControlSignal::from_dict(&cls, &round_tripped).expect("round-trip parses");
                assert_eq!(reparsed.signal, expected);
            };

            let d = PyDict::new(py);
            d.set_item("type", "IdealCapacityForZone").unwrap();
            d.set_item("zone", 2i64).unwrap();
            d.set_item("capacity_w", 1500.0_f64).unwrap();
            d.set_item("degraded", true).unwrap();
            check(
                &d,
                ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone: ZoneId(2),
                    capacity_w: 1500.0,
                    degraded: true,
                }),
            );

            let d = PyDict::new(py);
            d.set_item("type", "ZoneThermalSetpoint").unwrap();
            d.set_item("zone", 3i64).unwrap();
            d.set_item("heating_setpoint_c", 20.0_f64).unwrap();
            d.set_item("cooling_setpoint_c", 24.0_f64).unwrap();
            d.set_item("deadband_c", 1.0_f64).unwrap();
            check(
                &d,
                ControlSignal::ZoneThermalSetpoint {
                    zone: ZoneId(3),
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: Some(24.0),
                    deadband_c: Some(1.0),
                },
            );

            let d = PyDict::new(py);
            d.set_item("type", "ZoneThermalSetpointDelta").unwrap();
            d.set_item("zone", 4i64).unwrap();
            d.set_item("heating_delta_c", 2.0_f64).unwrap();
            d.set_item("cooling_delta_c", -1.0_f64).unwrap();
            check(
                &d,
                ControlSignal::ZoneThermalSetpointDelta {
                    zone: ZoneId(4),
                    heating_delta_c: Some(2.0),
                    cooling_delta_c: Some(-1.0),
                },
            );

            let d = PyDict::new(py);
            d.set_item("type", "ZoneModeOverride").unwrap();
            d.set_item("zone", 5i64).unwrap();
            d.set_item("mode", "Heating").unwrap();
            check(
                &d,
                ControlSignal::ZoneModeOverride {
                    zone: ZoneId(5),
                    mode: Some(OperatingMode::Heating),
                },
            );

            let d = PyDict::new(py);
            d.set_item("type", "ZoneModeOverride").unwrap();
            d.set_item("zone", 5i64).unwrap();
            check(
                &d,
                ControlSignal::ZoneModeOverride {
                    zone: ZoneId(5),
                    mode: None,
                },
            );
        });
    }

    // --- NaN rejection: non-negative validators ---

    #[test]
    fn power_setpoint_rejects_nan() {
        assert!(PyControlSignal::power_setpoint(f64::NAN, None, None, None, None).is_err());
    }

    #[test]
    fn ideal_capacity_rejects_nan() {
        assert!(PyControlSignal::ideal_capacity(f64::NAN).is_err());
    }

    #[test]
    fn power_limit_rejects_nan() {
        assert!(PyControlSignal::power_limit(f64::NAN, None, None).is_err());
    }

    #[test]
    fn ev_drive_rejects_nan() {
        assert!(PyControlSignal::ev_drive(f64::NAN, None).is_err());
    }

    #[test]
    fn ev_away_charge_rejects_nan() {
        assert!(PyControlSignal::ev_away_charge(f64::NAN, None).is_err());
    }

    // --- NaN rejection: range validators [0, 1] ---

    #[test]
    fn load_fraction_rejects_nan() {
        assert!(PyControlSignal::load_fraction(f64::NAN).is_err());
    }

    #[test]
    fn duty_cycle_rejects_nan() {
        assert!(PyControlSignal::duty_cycle(f64::NAN, None, None).is_err());
    }

    #[test]
    fn soc_target_rejects_nan() {
        assert!(PyControlSignal::soc_target(f64::NAN, None, None).is_err());
        assert!(PyControlSignal::soc_target(0.5, Some(f64::NAN), None).is_err());
        assert!(PyControlSignal::soc_target(0.5, None, Some(f64::NAN)).is_err());
    }

    #[test]
    fn curtailment_percent_rejects_nan() {
        assert!(PyControlSignal::curtailment_percent(f64::NAN).is_err());
    }

    #[test]
    fn ev_set_ready_by_rejects_nan() {
        assert!(PyControlSignal::ev_set_ready_by(7.0, f64::NAN).is_err());
    }

    #[test]
    fn max_capacity_fraction_rejects_nan() {
        assert!(PyControlSignal::max_capacity_fraction(f64::NAN).is_err());
    }

    // --- NaN rejection: from_dict ---

    #[test]
    fn from_dict_rejects_nan_power_setpoint() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "PowerSetpoint").unwrap();
            d.set_item("active_power_w", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_nan_soc_target() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "SOCTarget").unwrap();
            d.set_item("target_soc", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_nan_duty_cycle() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "DutyCycle").unwrap();
            d.set_item("on_fraction", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_nan_ev_drive() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "EvDrive").unwrap();
            d.set_item("energy_j", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_nan_curtailment_percent() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "CurtailmentPercent").unwrap();
            d.set_item("percent", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }

    #[test]
    fn from_dict_rejects_nan_ideal_capacity() {
        test_requires_python(|py| {
            let d = PyDict::new(py);
            d.set_item("type", "IdealCapacity").unwrap();
            d.set_item("capacity_w", f64::NAN).unwrap();
            let cls = py.get_type::<PyControlSignal>();
            assert!(PyControlSignal::from_dict(&cls, &d).is_err());
        });
    }
}
