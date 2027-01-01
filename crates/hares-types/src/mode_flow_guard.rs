//! Mode-versus-flows consistency validation for [`validate_core_contract`].
//!
//! Ensures equipment operating mode is physically consistent with reported
//! energy flows: active modes need non-zero power, Off mode forbids non-zero
//! flows, thermal sign matches heating/cooling variants, and charge/discharge
//! direction agrees with electric power sign.

use crate::equipment::{CoreOutput, ElectricPower, EquipmentDescriptor, OperatingMode};

/// Reasons a mode/flow combination is physically inconsistent.
///
/// Returned by [`check_mode_flow_consistency`] as the first-found violation.
/// The caller converts the message into a [`crate::HaresError`] or logs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModeFlowViolation {
    pub message: String,
}

/// Checks that operating mode and reported flows are physically consistent.
///
/// Rules:
/// 1. Active-mode power guard — active mode (not Off/Standby) requires at
///    least one non-zero flow (electric, thermal, fuel, or reactive).
/// 2. Off-mode zero-flow guard — Off mode forbids non-zero flows.
/// 3. Thermal sign vs mode — positive thermal output requires a heating
///    variant; negative thermal output requires a cooling variant.
///    `On` and `Defrost` are exempt as generic/transitional modes.
/// 4. Charging/discharging direction — Charging must have net consumption;
///    Discharging must have net generation.
pub(crate) fn check_mode_flow_consistency(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
) -> Result<(), ModeFlowViolation> {
    let Some(mode) = co.state.operating_mode else {
        return Ok(());
    };

    // Rules 1 and 2 share one flow-presence test. Reactive power counts as
    // flow: an inverter exchanging vars at zero real power is genuinely active
    // (standby var support — IEEE 1547-2018 smart-inverter mode), the same
    // term Rule 2 already counts.
    if mode.is_active() || mode == OperatingMode::Off {
        let has_flow = co.flows.electric_w.as_ref().is_some_and(|p| !p.is_zero())
            || co.flows.thermal_output_w.is_some_and(|v| v != 0.0)
            || co
                .flows
                .fuel_w
                .as_ref()
                .is_some_and(|f| f.consumption_w > 0.0)
            || co.flows.reactive_power_var.is_some_and(|v| v != 0.0);
        if mode.is_active() && !has_flow {
            return Err(active_mode_zero_flows_violation(desc, co, mode));
        }
        if mode == OperatingMode::Off && has_flow {
            return Err(off_mode_with_flows_violation(desc, co));
        }
    }

    // Rule 3: thermal sign vs mode.
    if let Some(thermal) = co.flows.thermal_output_w {
        let exempt = matches!(mode, OperatingMode::On | OperatingMode::Defrost);
        if thermal > 0.0 && !mode.is_heating_variant() && !exempt {
            return Err(thermal_sign_violation(
                desc,
                mode,
                thermal,
                ThermalSign::Heating,
            ));
        }
        if thermal < 0.0 && !mode.is_cooling_variant() && !exempt {
            return Err(thermal_sign_violation(
                desc,
                mode,
                thermal,
                ThermalSign::Cooling,
            ));
        }
    }

    // Rule 4: charging/discharging direction.
    // Only applies to unidirectional Consumption/Generation — Bidirectional
    // can flow either way at any moment (e.g., battery with standby load).
    if let Some(electric) = co.flows.electric_w {
        let violation = match (mode, &electric) {
            (OperatingMode::Charging, ElectricPower::Generation(kw)) if *kw > 0.0 => {
                Some(ChargeDirection::ChargingWithGeneration)
            }
            (OperatingMode::Discharging, ElectricPower::Consumption(kw)) if *kw > 0.0 => {
                Some(ChargeDirection::DischargingWithConsumption)
            }
            _ => None,
        };
        if let Some(direction) = violation {
            return Err(charge_direction_violation(desc, electric, direction));
        }
    }

    Ok(())
}

#[cold]
#[inline(never)]
fn active_mode_zero_flows_violation(
    desc: &EquipmentDescriptor,
    co: &CoreOutput,
    mode: OperatingMode,
) -> ModeFlowViolation {
    let caps = desc.core_capabilities;
    ModeFlowViolation {
        message: format!(
            "core_output contract violation for '{}' ({:?}): \
             operating_mode={mode:?} (active) with zero flows \
             (electric={:?}, thermal={:?}, fuel={:?})",
            desc.name, caps, co.flows.electric_w, co.flows.thermal_output_w, co.flows.fuel_w,
        ),
    }
}

#[cold]
#[inline(never)]
fn off_mode_with_flows_violation(desc: &EquipmentDescriptor, co: &CoreOutput) -> ModeFlowViolation {
    let caps = desc.core_capabilities;
    ModeFlowViolation {
        message: format!(
            "core_output contract violation for '{}' ({:?}): \
             operating_mode=Off with non-zero flows \
             (electric={:?}, thermal={:?}, fuel={:?}, reactive={:?})",
            desc.name,
            caps,
            co.flows.electric_w,
            co.flows.thermal_output_w,
            co.flows.fuel_w,
            co.flows.reactive_power_var,
        ),
    }
}

enum ThermalSign {
    Heating,
    Cooling,
}

#[cold]
#[inline(never)]
fn thermal_sign_violation(
    desc: &EquipmentDescriptor,
    mode: OperatingMode,
    thermal: f64,
    sign: ThermalSign,
) -> ModeFlowViolation {
    let caps = desc.core_capabilities;
    let message = match sign {
        ThermalSign::Heating => format!(
            "core_output contract violation for '{}' ({:?}): \
             thermal_output_w={thermal} > 0 (heating) but operating_mode={mode:?} \
             is not a heating variant",
            desc.name, caps,
        ),
        ThermalSign::Cooling => format!(
            "core_output contract violation for '{}' ({:?}): \
             thermal_output_w={thermal} < 0 (cooling) but operating_mode={mode:?} \
             is not a cooling variant",
            desc.name, caps,
        ),
    };
    ModeFlowViolation { message }
}

enum ChargeDirection {
    ChargingWithGeneration,
    DischargingWithConsumption,
}

#[cold]
#[inline(never)]
fn charge_direction_violation(
    desc: &EquipmentDescriptor,
    electric: ElectricPower,
    direction: ChargeDirection,
) -> ModeFlowViolation {
    let caps = desc.core_capabilities;
    let reason = match direction {
        ChargeDirection::ChargingWithGeneration => "operating_mode=Charging with net generation",
        ChargeDirection::DischargingWithConsumption => {
            "operating_mode=Discharging with net consumption"
        }
    };
    ModeFlowViolation {
        message: format!(
            "core_output contract violation for '{}' ({:?}): \
             {reason} ({electric:?})",
            desc.name, caps,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::{
        ControlCapabilities, CoreCapabilities, CoreFlows, CoreState, EndUse, EquipmentId,
        ExecutionStage, FuelType,
    };

    fn descriptor(name: &str, caps: CoreCapabilities) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(31),
            name: name.to_string(),
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("Test"),
            zone: None,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::empty(),
            core_capabilities: caps,
            telemetry_fields: vec![],
            zone_type: None,
        }
    }

    fn output(
        mode: Option<OperatingMode>,
        electric_w: Option<ElectricPower>,
        thermal_output_w: Option<f64>,
    ) -> CoreOutput {
        CoreOutput {
            flows: CoreFlows {
                electric_w,
                thermal_output_w,
                ..Default::default()
            },
            state: CoreState {
                operating_mode: mode,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn mode_flow_rules_report_exact_messages() {
        let caps = CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_MODE;
        let desc = descriptor("Mode Flow", caps);
        let prefix = format!("core_output contract violation for 'Mode Flow' ({caps:?}): ");

        let cases = [
            (
                output(
                    Some(OperatingMode::Heating),
                    Some(ElectricPower::Consumption(0.0)),
                    Some(0.0),
                ),
                "operating_mode=Heating (active) with zero flows \
                 (electric=Some(Consumption(0.0)), thermal=Some(0.0), fuel=None)",
            ),
            (
                CoreOutput {
                    flows: CoreFlows {
                        electric_w: Some(ElectricPower::Consumption(1.0)),
                        thermal_output_w: Some(0.0),
                        reactive_power_var: Some(0.0),
                        ..Default::default()
                    },
                    state: CoreState {
                        operating_mode: Some(OperatingMode::Off),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                "operating_mode=Off with non-zero flows \
                 (electric=Some(Consumption(1.0)), thermal=Some(0.0), fuel=None, \
                 reactive=Some(0.0))",
            ),
            (
                output(
                    Some(OperatingMode::Cooling),
                    Some(ElectricPower::Consumption(0.0)),
                    Some(1000.0),
                ),
                "thermal_output_w=1000 > 0 (heating) but operating_mode=Cooling is not a \
                 heating variant",
            ),
            (
                output(
                    Some(OperatingMode::Heating),
                    Some(ElectricPower::Consumption(0.0)),
                    Some(-500.0),
                ),
                "thermal_output_w=-500 < 0 (cooling) but operating_mode=Heating is not a \
                 cooling variant",
            ),
            (
                output(
                    Some(OperatingMode::Charging),
                    Some(ElectricPower::Generation(1.5)),
                    None,
                ),
                "operating_mode=Charging with net generation (Generation(1.5))",
            ),
            (
                output(
                    Some(OperatingMode::Discharging),
                    Some(ElectricPower::Consumption(2.0)),
                    None,
                ),
                "operating_mode=Discharging with net consumption (Consumption(2.0))",
            ),
        ];

        for (co, suffix) in cases {
            let err = check_mode_flow_consistency(&desc, &co)
                .expect_err("inconsistent mode and flows must be rejected");
            assert_eq!(err.message, format!("{prefix}{suffix}"));
        }
    }

    #[test]
    fn no_operating_mode_skips_every_mode_flow_rule() {
        let desc = descriptor(
            "No Mode",
            CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
        );
        let co = output(None, None, Some(1000.0));
        check_mode_flow_consistency(&desc, &co)
            .expect("no operating mode leaves the mode-flow rules inapplicable");
    }
}
