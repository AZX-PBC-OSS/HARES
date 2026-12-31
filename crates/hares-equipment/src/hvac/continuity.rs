//! HVAC thermostat setpoint and schedule continuity across live replacement.
//!
//! Every thermostat-owning HVAC unit (the cycling furnace, boiler, baseboard,
//! air-conditioner, heat-pump and cooler families, and [`IdealHvac`]) shares
//! one typed continuity contract: the live thermostat setpoints, resolved
//! schedule values, and setpoint schedule sources with their mutable positions
//! transfer verbatim on the axes both donor and replacement serve, while an
//! axis the donor does not serve keeps the replacement's configured
//! static/schedule state and resets its runtime override to `None` (the
//! replacement's configured state).
//! Every equipment-local elapsed timer (anti-short-cycle, defrost, startup,
//! lockout, speed staging) and the thermostat mode reset to the freshly
//! initialized state. Solver state lives
//! in the thermal and humidity solvers owned by the dwelling, so replacement
//! never touches it.
//!
//! Compatibility is checked before any replacement state mutates: a
//! transferred `runtime_setpoints` band must fit the replacement thermostat's
//! `ThermostatBandClass`, the transferred setpoint pair must preserve the
//! replacement's required minimum gap, and the transferred schedule literals
//! must satisfy the thermostat plausibility band.

use hares_types::{
    CoreCapabilities, CoreOutput, CorePerformance, CoreState, ElectricPower, EquipmentDescriptor,
    FuelPower, OperatingMode, ScheduleSource, Telemetry, ThermostatAxes, ThermostatAxis,
    telemetry_keys as tk,
};

use crate::hvac::thermostat::{
    RuntimeSetpointOverride, ScheduleSetpoints, ThermalSetpoints, ThermostatFsm,
};
use crate::{EquipmentContinuityState, HvacEquipment};

/// The validated thermostat continuity state of an HVAC unit.
///
/// The replacement keeps its own configured thermostat band, cycle-time
/// bounds (`min_on_time_s`, `min_off_time_s`), capacity ladder, duct
/// configuration, and equipment identity; only the live thermostat state
/// transfers, while the replacement's equipment-local timers, sticky
/// control/DR state, and operational telemetry reset to fresh baselines.
#[derive(Clone, Debug)]
pub struct HvacContinuityState {
    /// The thermostat axes the donor serves.
    pub served_axes: ThermostatAxes,
    /// The live static setpoint pair.
    pub static_setpoints: ThermalSetpoints,
    /// The resolved schedule setpoint pair at replacement time, when the donor
    /// carries a schedule.
    pub schedule_setpoints: Option<ScheduleSetpoints>,
    /// The active runtime control override (including any explicit event
    /// deadband), when one is in force.
    pub runtime_setpoints: Option<RuntimeSetpointOverride>,
    /// The donor's heating setpoint schedule source, carrying its definition
    /// and mutable position (cursor, draw count, RNG state).
    pub heating_setpoint_source: Option<ScheduleSource>,
    /// The donor's cooling setpoint schedule source, carrying its definition
    /// and mutable position.
    pub cooling_setpoint_source: Option<ScheduleSource>,
}

impl HvacContinuityState {
    /// The donor axes whose thermostat state transfers to a replacement whose
    /// thermostat serves `replacement_axes`: the intersection of the two.
    pub(super) fn transferred_axes(&self, replacement_axes: ThermostatAxes) -> (bool, bool) {
        (
            self.served_axes.serves(ThermostatAxis::Heating)
                && replacement_axes.serves(ThermostatAxis::Heating),
            self.served_axes.serves(ThermostatAxis::Cooling)
                && replacement_axes.serves(ThermostatAxis::Cooling),
        )
    }
}

impl PartialEq for HvacContinuityState {
    fn eq(&self, other: &Self) -> bool {
        self.served_axes == other.served_axes
            && self.static_setpoints == other.static_setpoints
            && self.schedule_setpoints == other.schedule_setpoints
            && self.runtime_setpoints == other.runtime_setpoints
            && schedule_sources_equal(
                self.heating_setpoint_source.as_ref(),
                other.heating_setpoint_source.as_ref(),
            )
            && schedule_sources_equal(
                self.cooling_setpoint_source.as_ref(),
                other.cooling_setpoint_source.as_ref(),
            )
    }
}

fn schedule_sources_equal(a: Option<&ScheduleSource>, b: Option<&ScheduleSource>) -> bool {
    if a != b {
        return false;
    }
    match (a, b) {
        (
            Some(ScheduleSource::Stochastic { rng: a, .. }),
            Some(ScheduleSource::Stochastic { rng: b, .. }),
        ) => a.get_word_pos() == b.get_word_pos(),
        (
            Some(ScheduleSource::TimeWindows { rng_state: a, .. }),
            Some(ScheduleSource::TimeWindows { rng_state: b, .. }),
        ) => {
            a.as_ref().map(|state| state.rng.get_word_pos())
                == b.as_ref().map(|state| state.rng.get_word_pos())
        }
        _ => true,
    }
}

/// Captures a thermostat's live setpoints, resolved schedule values, and
/// schedule sources with their mutable positions.
pub(super) fn capture(
    fsm: &ThermostatFsm,
    served_axes: ThermostatAxes,
) -> EquipmentContinuityState {
    EquipmentContinuityState::Hvac(HvacContinuityState {
        served_axes,
        static_setpoints: fsm.static_setpoints,
        schedule_setpoints: fsm.schedule_setpoints,
        runtime_setpoints: fsm.runtime_setpoints,
        heating_setpoint_source: fsm.heating_setpoint_source.clone(),
        cooling_setpoint_source: fsm.cooling_setpoint_source.clone(),
    })
}

/// The replacement that receives preserved HVAC continuity: a unit built on
/// the shared [`HvacEquipment`] core, or an owner that carries its thermostat
/// directly (for example [`IdealHvac`](super::ideal_hvac::IdealHvac)).
pub(super) enum ContinuityOwner<'a> {
    HvacEquipment(&'a mut HvacEquipment),
    Thermostat(&'a mut ThermostatFsm),
}

/// Applies captured HVAC continuity to a replacement and publishes its reset
/// immediate state as one ordered operation.
///
/// The order is part of the continuity contract:
/// 1. transfer the thermostat state and, for an [`HvacEquipment`] core, reset
///    its shared elapsed timers and control baseline;
/// 2. run `reset_class_state` to reset the owning class's equipment-local
///    fields after reading the transferred effective setpoints and return the
///    active core-output setpoint; it may also remove class-local telemetry
///    channels or adjust channels the generic publication preserves, while
///    present operational-channel writes are reset by the generic publish;
/// 3. publish the reset immediate core output;
/// 4. publish the reset immediate telemetry.
///
/// A rejected transfer returns before any class-local field or published
/// snapshot changes.
pub(super) fn apply_and_publish(
    owner: ContinuityOwner<'_>,
    state: &EquipmentContinuityState,
    descriptor: &EquipmentDescriptor,
    replacement_axes: ThermostatAxes,
    core_output: &mut CoreOutput,
    telemetry: &mut Telemetry,
    reset_class_state: impl FnOnce(&mut ThermostatFsm, &mut Telemetry) -> f64,
) -> crate::Result<()> {
    let fsm = match owner {
        ContinuityOwner::HvacEquipment(hvac) => {
            apply_thermostat(
                &mut hvac.thermostat_fsm,
                state,
                descriptor,
                replacement_axes,
            )?;
            hvac.reset_continuity_timers();
            &mut hvac.thermostat_fsm
        }
        ContinuityOwner::Thermostat(fsm) => {
            apply_thermostat(fsm, state, descriptor, replacement_axes)?;
            fsm
        }
    };
    let setpoint_c = reset_class_state(fsm, telemetry);
    publish_continuity_core_output(descriptor, core_output, Some(setpoint_c));
    publish_continuity_telemetry(telemetry, fsm);
    Ok(())
}

/// Applies captured HVAC continuity to an owner that carries its thermostat
/// directly (for example [`IdealHvac`](super::ideal_hvac::IdealHvac)).
pub(super) fn apply_thermostat(
    fsm: &mut ThermostatFsm,
    state: &EquipmentContinuityState,
    descriptor: &EquipmentDescriptor,
    replacement_axes: ThermostatAxes,
) -> crate::Result<()> {
    let EquipmentContinuityState::Hvac(state) = state else {
        return Err(crate::continuity::continuity_mismatch_error(
            descriptor, state,
        ));
    };
    let (transfer_heating, transfer_cooling) = state.transferred_axes(replacement_axes);
    let mut candidate = fsm.clone();
    if transfer_heating {
        candidate.heating_setpoint_source = state.heating_setpoint_source.clone();
    }
    if transfer_cooling {
        candidate.cooling_setpoint_source = state.cooling_setpoint_source.clone();
    }
    candidate.apply_preserved_continuity(state, replacement_axes)?;
    *fsm = candidate;
    Ok(())
}

/// Publishes the reset immediate core output without changing each flow's
/// declared shape: every present channel reports zero in its existing sign
/// convention, the mode is Off, and the transferred active setpoint remains
/// available to readers that require it. This also clears stale output when a
/// detached, previously running candidate is reused for a Preserve swap.
pub(super) fn publish_continuity_core_output(
    descriptor: &EquipmentDescriptor,
    output: &mut CoreOutput,
    setpoint_c: Option<f64>,
) {
    let capabilities = descriptor.core_capabilities;
    let mut flows = output.flows.none_delivered();
    if capabilities.contains(CoreCapabilities::ELECTRIC) && flows.electric_w.is_none() {
        flows.electric_w = Some(ElectricPower::Consumption(0.0));
    }
    if capabilities.contains(CoreCapabilities::REACTIVE) && flows.reactive_power_var.is_none() {
        flows.reactive_power_var = Some(0.0);
    }
    if capabilities.contains(CoreCapabilities::FUEL) && flows.fuel_w.is_none() {
        flows.fuel_w = Some(FuelPower {
            fuel_type: descriptor.fuel,
            consumption_w: 0.0,
        });
    }
    if capabilities.contains(CoreCapabilities::THERMAL) && flows.thermal_output_w.is_none() {
        flows.thermal_output_w = Some(0.0);
    }
    output.flows = flows;
    output.state = CoreState {
        operating_mode: capabilities
            .contains(CoreCapabilities::HAS_MODE)
            .then_some(OperatingMode::Off),
        soc: None,
        speed_index: capabilities
            .contains(CoreCapabilities::HAS_SPEED)
            .then_some(0),
        setpoint_c: capabilities
            .contains(CoreCapabilities::HAS_SETPOINT)
            .then_some(setpoint_c)
            .flatten(),
    };
    output.performance = CorePerformance::default();
}

/// The fresh baseline a continuable telemetry channel resets to on a reused
/// replacement candidate, or `None` for channels that carry static
/// configuration, provenance, or observe-gated diagnostics and must stay
/// untouched.
fn continuity_telemetry_baseline(key: &str) -> Option<f64> {
    if matches!(
        key,
        tk::BOILER_CP_USED_J_KG_K
            | tk::HP_LOCKOUT_TEMP_C
            | tk::ER_LOCKOUT_TEMP_C
            | tk::ER_SETPOINT_OFFSET_C
            | tk::ER_HARD_LOCKOUT_TIME_S
            | tk::ER_SOFT_LOCKOUT_TIME_S
            | tk::BACKUP_CAPACITY_W
            | tk::BACKUP_EIR
            | tk::MIN_COMPRESSOR_FRACTION
            | tk::BIQUADRATIC_CURVE_SOURCE
            | tk::SUPPLY_AIR_TEMP_C
            | "rated_shr"
            | "rated_latent_w"
    ) || key.starts_with("cooler_shr_stage_")
        || key.starts_with("cooler_ao_stage_")
    {
        return None;
    }
    Some(match key {
        tk::PART_LOAD_FACTOR
        | tk::STARTUP_MULTIPLIER
        | tk::DEFROST_CAPACITY_MULTIPLIER
        | tk::MAX_CAPACITY_FRACTION => 1.0,
        _ => 0.0,
    })
}

/// Publishes the transferred thermostat state and reset elapsed timers into
/// the replacement's immediate telemetry snapshot, resetting every operational
/// channel a reused candidate still carries from its prior run while preserving
/// static configuration, provenance, and observe-gated diagnostics. Every
/// written value is finite.
pub(super) fn publish_continuity_telemetry(telemetry: &mut Telemetry, fsm: &ThermostatFsm) {
    let present: Vec<String> = telemetry.keys().map(str::to_owned).collect();
    for key in present {
        if let Some(value) = continuity_telemetry_baseline(&key) {
            telemetry.set(&key, value);
        }
    }
    let effective = fsm.effective_setpoints();
    let scheduled = fsm
        .static_setpoints
        .with_schedule_override(fsm.schedule_setpoints);
    let (runtime_heating_c, runtime_cooling_c) =
        fsm.runtime_setpoints.map_or((0.0, 0.0), |runtime| {
            (
                runtime.heating_c.unwrap_or(0.0),
                runtime.cooling_c.unwrap_or(0.0),
            )
        });
    for (key, value) in [
        (tk::HEATING_SETPOINT_C, effective.heating_c),
        (tk::COOLING_SETPOINT_C, effective.cooling_c),
        (tk::SCHEDULE_HEATING_SETPOINT_C, scheduled.heating_c),
        (tk::SCHEDULE_COOLING_SETPOINT_C, scheduled.cooling_c),
        (tk::RUNTIME_HEATING_SETPOINT_C, runtime_heating_c),
        (tk::RUNTIME_COOLING_SETPOINT_C, runtime_cooling_c),
        (tk::MIN_ON_TIME_S, fsm.min_on_time_s),
        (tk::MIN_OFF_TIME_S, fsm.min_off_time_s),
        (tk::OPERATING_MODE, OperatingMode::Off.as_code()),
        (tk::DUTY_CYCLE, 0.0),
        (tk::PART_LOAD_RATIO, 0.0),
        (tk::PART_LOAD_FACTOR, 1.0),
        (tk::TIME_AT_CURRENT_SPEED_S, 0.0),
        (tk::MODE_DURATION_S, 0.0),
        (tk::STARTUP_MULTIPLIER, 1.0),
        (tk::TIME_SINCE_START_MIN, 0.0),
        (tk::STARTUP_TIMER_RESET_COUNT, 0.0),
        (tk::DEFROST_ACTIVE, 0.0),
        (tk::DEFROST_TIME_FRACTION, 0.0),
        (tk::DEFROST_ACCUMULATED_FROST_S, 0.0),
        (tk::DEFROST_ELAPSED_S, 0.0),
        (tk::DEFROST_CYCLE_STATE, 0.0),
        (tk::DEFROST_CAPACITY_MULTIPLIER, 1.0),
    ] {
        if telemetry.contains_key(key) {
            telemetry.set(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use hares_types::{
        EquipmentDescriptor, EquipmentId, HaresError, ScheduleSource, telemetry_keys as tk,
    };

    use hares_types::{
        EnvironmentState, GridState, ThermostatAxes, ThermostatAxis, UnavailablePeriodState,
        WeatherState, ZoneId, ZoneState,
    };

    use super::{
        ContinuityOwner, HvacContinuityState, apply_and_publish, apply_thermostat, capture,
        publish_continuity_telemetry,
    };
    use crate::EquipmentContinuityState;
    use crate::hvac::thermostat::{
        RuntimeSetpointOverride, ScheduleSetpoints, ThermalSetpoints, ThermostatConfig,
        ThermostatFsm, ThermostatMode,
    };
    use crate::hvac::{HvacEquipment, HvacEquipmentType};

    fn test_env() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.005,
                outdoor_wet_bulb_c: 3.0,
                outdoor_enthalpy_j_kg: 15_000.0,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: Vec::new(),
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 10.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00+00:00")
                .expect("timestamp"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn descriptor(name: &str) -> EquipmentDescriptor {
        EquipmentDescriptor {
            id: EquipmentId(1),
            name: name.to_string(),
            end_use: hares_types::EndUse::HVAC_HEATING,
            equipment_type: std::borrow::Cow::Borrowed("Gas Furnace"),
            zone: Some(hares_types::ZoneId(1)),
            fuel: hares_types::FuelType::Electric,
            stage: hares_types::ExecutionStage::Thermal,
            control_capabilities: hares_types::ControlCapabilities::empty(),
            core_capabilities: hares_types::CoreCapabilities::empty(),
            telemetry_fields: Vec::new(),
            zone_type: None,
        }
    }

    fn fsm() -> ThermostatFsm {
        let mut fsm = ThermostatFsm::new(ThermalSetpoints {
            heating_c: 20.0,
            cooling_c: 24.0,
        });
        fsm.thermostat = ThermostatConfig {
            hysteresis_c: 1.0,
            min_cycle_time_s: 60.0,
            ..ThermostatConfig::default()
        };
        fsm.validate_configuration(&test_env())
            .expect("configuration is valid");
        fsm.min_on_time_s = 120.0;
        fsm.min_off_time_s = 180.0;
        fsm
    }

    fn hvac_state(runtime_setpoints: Option<RuntimeSetpointOverride>) -> EquipmentContinuityState {
        EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::Both,
            static_setpoints: ThermalSetpoints {
                heating_c: 21.0,
                cooling_c: 26.0,
            },
            schedule_setpoints: Some(ScheduleSetpoints {
                heating_c: Some(22.0),
                cooling_c: Some(25.0),
                no_space_heating: false,
                no_space_cooling: false,
            }),
            runtime_setpoints,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        })
    }

    #[test]
    fn hvac_continuity_applies_setpoints_and_resets_thermostat_timers() {
        let mut replacement = fsm();
        replacement.mode = ThermostatMode::Heating;
        replacement.mode_start_at =
            Some(chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00+00:00").unwrap());
        replacement.last_mode_switch_at = replacement.mode_start_at;
        let state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(23.0),
            cooling_c: None,
            deadband_c: Some(0.5),
        }));
        apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::Both,
        )
        .expect("compatible state applies");

        assert_eq!(replacement.mode, ThermostatMode::Deadband);
        assert_eq!(replacement.mode_start_at, None);
        assert_eq!(replacement.last_mode_switch_at, None);
        assert_eq!(
            replacement.static_setpoints,
            ThermalSetpoints {
                heating_c: 21.0,
                cooling_c: 26.0
            }
        );
        assert_eq!(
            replacement.schedule_setpoints,
            Some(ScheduleSetpoints {
                heating_c: Some(22.0),
                cooling_c: Some(25.0),
                no_space_heating: false,
                no_space_cooling: false,
            })
        );
        assert_eq!(
            replacement.effective_setpoints(),
            ThermalSetpoints {
                heating_c: 23.0,
                cooling_c: 25.0
            }
        );
        assert_eq!(replacement.thermostat.hysteresis_c, 0.5);
        assert_eq!(replacement.min_on_time_s, 120.0);
        assert_eq!(replacement.min_off_time_s, 180.0);
        assert_eq!(replacement.configured_hysteresis_c(), 1.0);
    }

    #[test]
    fn hvac_continuity_reconciles_the_unserved_partner_for_a_single_axis_replacement() {
        let mut replacement = fsm();
        let state = EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::One(ThermostatAxis::Heating),
            static_setpoints: ThermalSetpoints {
                heating_c: 25.0,
                cooling_c: 24.0,
            },
            schedule_setpoints: None,
            runtime_setpoints: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        });
        apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::One(ThermostatAxis::Heating),
        )
        .expect("a heating-only replacement reconciles its unserved cooling partner");
        assert_eq!(replacement.effective_setpoints().heating_c, 25.0);
        assert_eq!(
            replacement.effective_setpoints().cooling_c,
            25.0,
            "the unserved default cooling partner moves to the configured minimum separation"
        );
    }

    #[test]
    fn hvac_continuity_reconciles_the_unserved_partner_against_the_effective_setpoint() {
        let mut replacement = fsm();
        let state = EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::One(ThermostatAxis::Heating),
            static_setpoints: ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            },
            schedule_setpoints: Some(ScheduleSetpoints {
                heating_c: Some(25.0),
                cooling_c: None,
                no_space_heating: false,
                no_space_cooling: false,
            }),
            runtime_setpoints: None,
            heating_setpoint_source: Some(ScheduleSource::Constant(25.0)),
            cooling_setpoint_source: None,
        });

        apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::One(ThermostatAxis::Heating),
        )
        .expect("the unserved partner reconciles against the scheduled heating setpoint");

        assert_eq!(replacement.effective_setpoints().heating_c, 25.0);
        assert_eq!(replacement.effective_setpoints().cooling_c, 25.0);

        let mut replacement = fsm();
        let state = EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::One(ThermostatAxis::Cooling),
            static_setpoints: ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            },
            schedule_setpoints: Some(ScheduleSetpoints {
                heating_c: None,
                cooling_c: Some(19.0),
                no_space_heating: false,
                no_space_cooling: false,
            }),
            runtime_setpoints: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: Some(ScheduleSource::Constant(19.0)),
        });

        apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::One(ThermostatAxis::Cooling),
        )
        .expect("the unserved partner reconciles against the scheduled cooling setpoint");

        assert_eq!(replacement.effective_setpoints().heating_c, 19.0);
        assert_eq!(replacement.effective_setpoints().cooling_c, 19.0);
    }

    #[test]
    fn hvac_continuity_rejects_event_band_outside_replacement_band_class() {
        let mut replacement = fsm();
        let state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(20.0),
            cooling_c: Some(26.0),
            deadband_c: Some(0.0),
        }));
        let before = replacement.clone();
        let err = apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Cycling"),
            ThermostatAxes::Both,
        )
        .expect_err("an ideal-only zero event band cannot apply to a cycling thermostat");
        assert!(
            matches!(err, HaresError::ThermostatBand { .. }),
            "unexpected error variant: {err:?}"
        );
        assert_eq!(
            replacement, before,
            "a rejected transfer leaves the FSM unchanged"
        );
    }

    #[test]
    fn hvac_continuity_accepts_same_band_class_and_ignores_unused_schedule_absence() {
        let mut replacement = fsm();
        let mut state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(24.0),
            cooling_c: Some(24.5),
            deadband_c: None,
        }));
        let EquipmentContinuityState::Hvac(ref mut hvac) = state else {
            unreachable!()
        };
        hvac.heating_setpoint_source = Some(ScheduleSource::Constant(21.0));
        assert!(
            apply_thermostat(
                &mut replacement,
                &state,
                &descriptor("Replacement"),
                ThermostatAxes::Both
            )
            .is_ok(),
            "union of heating and cooling schedule presence is compatible for stateless sources"
        );
        assert_eq!(replacement.effective_setpoints().heating_c, 24.0);
        assert_eq!(replacement.effective_setpoints().cooling_c, 24.5);
    }

    #[test]
    fn hvac_continuity_rejects_runtime_gap_below_replacement_minimum() {
        let mut replacement = fsm();
        replacement.thermostat.deadband_offset = 0.9;
        replacement
            .validate_configuration(&test_env())
            .expect("offset 0.9 is valid");
        let state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(24.0),
            cooling_c: Some(24.5),
            deadband_c: None,
        }));
        let before = replacement.clone();
        let err = apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::Both,
        )
        .expect_err("a 0.5 C runtime gap is below the replacement's 1.6 C minimum");
        assert!(
            err.to_string().contains("gap"),
            "rejection names the setpoint gap: {err}"
        );
        assert_eq!(
            replacement, before,
            "a rejected transfer leaves the FSM unchanged"
        );
    }

    #[test]
    fn hvac_continuity_transfers_schedule_source_definition_and_cursor() {
        let mut donor = fsm();
        donor.heating_setpoint_source = Some(hares_types::ScheduleSource::Shared {
            data: std::sync::Arc::from([20.0, 21.0, 22.0]),
            cursor: 2,
            boundary: hares_types::BoundaryPolicy::Clamp,
        });
        let state = capture(&donor, ThermostatAxes::Both);
        let EquipmentContinuityState::Hvac(ref hvac) = state else {
            unreachable!()
        };
        assert_eq!(
            hvac.heating_setpoint_source, donor.heating_setpoint_source,
            "capture carries the full source definition and cursor"
        );

        let mut replacement = fsm();
        replacement.heating_setpoint_source = Some(hares_types::ScheduleSource::Constant(18.0));
        apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::Both,
        )
        .expect("the donor schedule source applies");
        match &replacement.heating_setpoint_source {
            Some(hares_types::ScheduleSource::Shared {
                data,
                cursor,
                boundary,
            }) => {
                assert_eq!(data.as_ref(), [20.0, 21.0, 22.0]);
                assert_eq!(*cursor, 2);
                assert_eq!(*boundary, hares_types::BoundaryPolicy::Clamp);
            }
            other => panic!("the replacement keeps the donor's schedule source, got {other:?}"),
        }
    }

    #[test]
    fn hvac_continuity_preserves_stateful_schedule_rng_positions() {
        use rand::SeedableRng;

        let stochastic = |mean| hares_types::ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Gaussian { mean, std_dev: 0.1 },
            seed: [7_u8; 32],
            draw_count: 0,
            rng: rand_chacha::ChaCha8Rng::from_seed([7_u8; 32]),
            clamp_min: None,
            clamp_max: None,
        };
        let noisy = |value| {
            hares_types::ScheduleSource::noisy_time_windows(
                vec![hares_types::TimeWindow::with_noise(
                    hares_types::DayFilter::Any,
                    0,
                    1440,
                    value,
                    hares_types::DistributionKind::Gaussian {
                        mean: 0.0,
                        std_dev: 0.1,
                    },
                    None,
                    None,
                )],
                None,
                [3_u8; 32],
            )
        };
        for (heating, cooling) in [
            (stochastic(21.0), stochastic(24.0)),
            (noisy(21.0), noisy(24.0)),
        ] {
            let mut donor = fsm();
            donor.heating_setpoint_source = Some(heating);
            donor.cooling_setpoint_source = Some(cooling);
            let mut env = test_env();
            donor
                .resolve_profile_setpoints(&env)
                .expect("the donor advances its schedules before capture");
            let state = capture(&donor, ThermostatAxes::Both);
            let mut replacement = fsm();
            apply_thermostat(
                &mut replacement,
                &state,
                &descriptor("Replacement"),
                ThermostatAxes::Both,
            )
            .expect("stateful schedules apply");

            env.current_time += chrono::Duration::seconds(60);
            donor
                .resolve_profile_setpoints(&env)
                .expect("the donor draws next");
            replacement
                .resolve_profile_setpoints(&env)
                .expect("the replacement draws next");

            assert_eq!(
                replacement.schedule_setpoints, donor.schedule_setpoints,
                "the replacement's next draws continue the donor's RNG streams exactly"
            );
            assert_eq!(
                capture(&replacement, ThermostatAxes::Both),
                capture(&donor, ThermostatAxes::Both)
            );
        }
    }

    #[test]
    fn hvac_continuity_rejects_non_finite_schedule_literals_atomically() {
        let mut replacement = fsm();
        let before = replacement.clone();
        let state = EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::Both,
            static_setpoints: ThermalSetpoints {
                heating_c: 20.0,
                cooling_c: 24.0,
            },
            schedule_setpoints: None,
            runtime_setpoints: None,
            heating_setpoint_source: Some(hares_types::ScheduleSource::Constant(f64::NAN)),
            cooling_setpoint_source: None,
        });
        let err = apply_thermostat(
            &mut replacement,
            &state,
            &descriptor("Replacement"),
            ThermostatAxes::Both,
        )
        .expect_err("a non-finite schedule literal must fail closed");
        assert!(
            err.to_string().contains("heating setpoint"),
            "rejection names the offending schedule literal: {err}"
        );
        assert_eq!(
            replacement, before,
            "a rejected schedule transfer leaves the FSM unchanged"
        );
    }

    #[test]
    fn continuity_telemetry_reset_preserves_static_provenance_channels() {
        let fsm = fsm();
        let mut telemetry = hares_types::Telemetry::with_capacity(24);
        let static_channels = [
            (tk::BOILER_CP_USED_J_KG_K, 4186.0),
            (tk::HP_LOCKOUT_TEMP_C, -17.78),
            (tk::ER_LOCKOUT_TEMP_C, 4.44),
            (tk::ER_SETPOINT_OFFSET_C, 0.0),
            (tk::ER_HARD_LOCKOUT_TIME_S, 300.0),
            (tk::ER_SOFT_LOCKOUT_TIME_S, 600.0),
            (tk::BACKUP_CAPACITY_W, 10_000.0),
            (tk::BACKUP_EIR, 1.0),
            (tk::MIN_COMPRESSOR_FRACTION, 0.2),
            (tk::BIQUADRATIC_CURVE_SOURCE, 1.0),
            (tk::SUPPLY_AIR_TEMP_C, 48.9),
            ("rated_shr", 0.75),
            ("rated_latent_w", 2_000.0),
            ("cooler_shr_stage_0", 0.8),
            ("cooler_ao_stage_0", 1.2),
        ];
        for &(key, value) in &static_channels {
            telemetry.insert(key, value);
        }
        telemetry.insert(tk::ELECTRIC_KW, 3.0);
        telemetry.insert(tk::PART_LOAD_FACTOR, 0.4);

        publish_continuity_telemetry(&mut telemetry, &fsm);

        for &(key, value) in &static_channels {
            assert_eq!(
                telemetry.get(key),
                Some(value),
                "static/provenance channel {key} must stay untouched by the reused-candidate reset"
            );
        }
        assert_eq!(telemetry.get(tk::ELECTRIC_KW), Some(0.0));
        assert_eq!(telemetry.get(tk::PART_LOAD_FACTOR), Some(1.0));
    }

    #[test]
    fn continuity_sequence_resets_shared_core_and_publishes_in_fixed_order() {
        use hares_types::{
            CoreCapabilities, CoreFlows, CoreOutput, CorePerformance, CoreState, ElectricPower,
            EquipmentDescriptor, EquipmentId, FuelType, OperatingMode, Telemetry,
        };

        let mut hvac = HvacEquipment::new(HvacEquipmentType::Baseboard, ZoneId(1));
        hvac.thermostat_fsm = fsm();
        hvac.config.speed_control_mode = crate::hvac::SpeedControlMode::TwoSpeedSetpoint;
        hvac.config.low_speed_capacity_fraction = 0.5;
        hvac.set_disabled_speeds(&[false, true]);
        hvac.runtime.duty_cycle = 0.8;
        hvac.runtime.plf_state = 0.4;
        hvac.runtime.startup.time_since_start_min = 4.5;
        hvac.runtime.startup.was_on = true;
        hvac.runtime.startup.reset_count = 7;
        hvac.runtime.last_speed_index = 1;
        hvac.runtime.last_speed_frac = 0.75;
        hvac.runtime.time_at_current_speed_s = 300.0;
        hvac.runtime.prev_zone_temp_c = Some(19.0);
        hvac.runtime.dr_setpoint_offset_c = 1.5;
        hvac.runtime.ideal_capacity_request_w = Some(0.0);
        hvac.runtime.heating_capacity_fractions = vec![0.5];
        hvac.runtime.cooling_capacity_fractions = vec![0.5];
        hvac.control.max_capacity_fraction = 0.3;
        hvac.force_ideal_capacity = true;
        hvac.control_forced_off = true;

        let descriptor = EquipmentDescriptor {
            id: EquipmentId(1),
            name: "Replacement".to_string(),
            end_use: hares_types::EndUse::HVAC_HEATING,
            equipment_type: std::borrow::Cow::Borrowed("Electric Baseboard"),
            zone: Some(ZoneId(1)),
            fuel: FuelType::Electric,
            stage: hares_types::ExecutionStage::Thermal,
            control_capabilities: hares_types::ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::HAS_SPEED
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: Vec::new(),
            zone_type: None,
        };
        let mut core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(900.0)),
                thermal_output_w: Some(500.0),
                ..CoreFlows::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Heating),
                speed_index: Some(1),
                setpoint_c: Some(99.0),
                soc: None,
            },
            performance: CorePerformance {
                cop: Some(2.0),
                main_power_w: Some(100.0),
            },
        };
        let mut telemetry = Telemetry::with_capacity(24);
        for (key, value) in [
            (tk::ELECTRIC_KW, 3.0),
            (tk::DUTY_CYCLE, 0.8),
            (tk::PART_LOAD_FACTOR, 0.4),
            (tk::TIME_AT_CURRENT_SPEED_S, 300.0),
            (tk::STARTUP_MULTIPLIER, 0.7),
            (tk::TIME_SINCE_START_MIN, 4.5),
            (tk::MODE_DURATION_S, 120.0),
            (tk::OPERATING_MODE, OperatingMode::Heating.as_code()),
            (tk::HEATING_SETPOINT_C, 19.0),
            (tk::MIN_ON_TIME_S, 30.0),
            (tk::SUPPLY_AIR_TEMP_C, 48.9),
        ] {
            telemetry.insert(key, value);
        }
        let state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(23.0),
            cooling_c: None,
            deadband_c: Some(0.5),
        }));

        apply_and_publish(
            ContinuityOwner::HvacEquipment(&mut hvac),
            &state,
            &descriptor,
            ThermostatAxes::One(ThermostatAxis::Heating),
            &mut core_output,
            &mut telemetry,
            |fsm, telemetry| {
                assert_eq!(
                    fsm.effective_setpoints().heating_c,
                    23.0,
                    "the class-local reset observes the transferred setpoint"
                );
                telemetry.set(tk::PART_LOAD_FACTOR, 0.25);
                23.0
            },
        )
        .expect("compatible continuity applies");

        assert_eq!(hvac.thermostat_fsm.mode, ThermostatMode::Deadband);
        assert_eq!(hvac.runtime.duty_cycle, 0.0);
        assert_eq!(hvac.runtime.plf_state, 1.0);
        assert_eq!(hvac.runtime.startup.time_since_start_min, 0.0);
        assert!(!hvac.runtime.startup.was_on);
        assert_eq!(hvac.runtime.startup.reset_count, 0);
        assert_eq!(hvac.runtime.last_speed_index, 0);
        assert_eq!(hvac.runtime.last_speed_frac, 0.0);
        assert_eq!(hvac.runtime.time_at_current_speed_s, 0.0);
        assert_eq!(hvac.runtime.prev_zone_temp_c, None);
        assert_eq!(hvac.runtime.dr_setpoint_offset_c, 0.0);
        assert!(hvac.runtime.ideal_capacity_request_w.is_none());
        assert!(hvac.runtime.heating_capacity_fractions.is_empty());
        assert!(hvac.runtime.cooling_capacity_fractions.is_empty());
        assert_eq!(hvac.control.max_capacity_fraction, 1.0);
        assert!(
            hvac.control
                .disabled_speeds
                .iter()
                .all(|disabled| !disabled)
        );
        assert!(!hvac.force_ideal_capacity);
        assert!(!hvac.control_forced_off);

        assert_eq!(core_output.state.operating_mode, Some(OperatingMode::Off));
        assert_eq!(core_output.state.speed_index, Some(0));
        assert_eq!(core_output.state.setpoint_c, Some(23.0));
        assert_eq!(
            core_output.flows.electric_w,
            Some(ElectricPower::Consumption(0.0))
        );
        assert_eq!(core_output.flows.thermal_output_w, Some(0.0));
        assert_eq!(core_output.performance, CorePerformance::default());

        for (key, expected) in [
            (tk::ELECTRIC_KW, 0.0),
            (tk::DUTY_CYCLE, 0.0),
            (tk::PART_LOAD_FACTOR, 1.0),
            (tk::TIME_AT_CURRENT_SPEED_S, 0.0),
            (tk::STARTUP_MULTIPLIER, 1.0),
            (tk::TIME_SINCE_START_MIN, 0.0),
            (tk::MODE_DURATION_S, 0.0),
            (tk::OPERATING_MODE, OperatingMode::Off.as_code()),
            (tk::HEATING_SETPOINT_C, 23.0),
            (tk::MIN_ON_TIME_S, 120.0),
            (tk::SUPPLY_AIR_TEMP_C, 48.9),
        ] {
            assert_eq!(
                telemetry.get(key),
                Some(expected),
                "telemetry channel {key} must publish its reset value after the class reset"
            );
        }
    }

    #[test]
    fn continuity_sequence_rejection_leaves_owner_and_publications_untouched() {
        use hares_types::{CoreOutput, Telemetry};

        let mut hvac = HvacEquipment::new(HvacEquipmentType::Baseboard, ZoneId(1));
        hvac.thermostat_fsm = fsm();
        hvac.runtime.duty_cycle = 0.8;
        hvac.control.max_capacity_fraction = 0.3;
        let before_hvac = hvac.clone();
        let mut core_output = CoreOutput::default();
        core_output.state.setpoint_c = Some(19.0);
        let before_core_output = core_output.clone();
        let mut telemetry = Telemetry::with_capacity(1);
        telemetry.insert(tk::ELECTRIC_KW, 3.0);
        let before_telemetry = telemetry.clone();
        let invalid_state = hvac_state(Some(RuntimeSetpointOverride {
            heating_c: Some(20.0),
            cooling_c: Some(26.0),
            deadband_c: Some(0.0),
        }));

        let err = apply_and_publish(
            ContinuityOwner::HvacEquipment(&mut hvac),
            &invalid_state,
            &descriptor("Cycling replacement"),
            ThermostatAxes::Both,
            &mut core_output,
            &mut telemetry,
            |_, telemetry| {
                telemetry.set(tk::ELECTRIC_KW, 99.0);
                20.0
            },
        )
        .expect_err("an ideal-only event band cannot apply to a cycling replacement");

        assert!(matches!(err, HaresError::ThermostatBand { .. }));
        assert_eq!(hvac, before_hvac);
        assert_eq!(core_output, before_core_output);
        assert_eq!(telemetry, before_telemetry);
    }

    #[test]
    fn continuity_sequence_publishes_for_a_thermostat_only_owner() {
        use hares_types::{
            CoreCapabilities, CoreFlows, CoreOutput, CorePerformance, CoreState, ElectricPower,
            EquipmentDescriptor, EquipmentId, FuelType, OperatingMode, Telemetry,
        };

        let mut replacement = fsm();
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(1),
            name: "Replacement".to_string(),
            end_use: hares_types::EndUse::HVAC_HEATING,
            equipment_type: std::borrow::Cow::Borrowed("Ideal HVAC"),
            zone: Some(ZoneId(1)),
            fuel: FuelType::Electric,
            stage: hares_types::ExecutionStage::Thermal,
            control_capabilities: hares_types::ControlCapabilities::empty(),
            core_capabilities: CoreCapabilities::ELECTRIC
                | CoreCapabilities::HAS_MODE
                | CoreCapabilities::HAS_SETPOINT,
            telemetry_fields: Vec::new(),
            zone_type: None,
        };
        let mut core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(500.0)),
                ..CoreFlows::default()
            },
            state: CoreState {
                operating_mode: Some(OperatingMode::Cooling),
                speed_index: None,
                setpoint_c: Some(99.0),
                soc: None,
            },
            performance: CorePerformance {
                cop: Some(2.0),
                main_power_w: Some(100.0),
            },
        };
        let mut telemetry = Telemetry::with_capacity(16);
        for (key, value) in [
            (tk::ELECTRIC_KW, 3.0),
            (tk::OPERATING_MODE, OperatingMode::Cooling.as_code()),
            (tk::HEATING_SETPOINT_C, 18.0),
            (tk::MIN_ON_TIME_S, 30.0),
        ] {
            telemetry.insert(key, value);
        }
        let state = EquipmentContinuityState::Hvac(HvacContinuityState {
            served_axes: ThermostatAxes::Both,
            static_setpoints: ThermalSetpoints {
                heating_c: 21.0,
                cooling_c: 26.0,
            },
            schedule_setpoints: None,
            runtime_setpoints: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        });

        apply_and_publish(
            ContinuityOwner::Thermostat(&mut replacement),
            &state,
            &descriptor,
            ThermostatAxes::Both,
            &mut core_output,
            &mut telemetry,
            |fsm, _| {
                assert_eq!(fsm.effective_setpoints().cooling_c, 26.0);
                fsm.effective_setpoints().heating_c
            },
        )
        .expect("compatible continuity applies");

        assert_eq!(replacement.effective_setpoints().heating_c, 21.0);
        assert_eq!(core_output.state.operating_mode, Some(OperatingMode::Off));
        assert_eq!(core_output.state.setpoint_c, Some(21.0));
        assert_eq!(
            core_output.flows.electric_w,
            Some(ElectricPower::Consumption(0.0))
        );
        assert_eq!(telemetry.get(tk::ELECTRIC_KW), Some(0.0));
        assert_eq!(
            telemetry.get(tk::OPERATING_MODE),
            Some(OperatingMode::Off.as_code())
        );
        assert_eq!(telemetry.get(tk::HEATING_SETPOINT_C), Some(21.0));
        assert_eq!(telemetry.get(tk::MIN_ON_TIME_S), Some(120.0));
    }

    #[test]
    fn hvac_continuity_publishes_finite_immediate_telemetry() {
        let fsm = fsm();
        let mut telemetry = hares_types::Telemetry::with_capacity(24);
        for key in [
            tk::HEATING_SETPOINT_C,
            tk::COOLING_SETPOINT_C,
            tk::SCHEDULE_HEATING_SETPOINT_C,
            tk::SCHEDULE_COOLING_SETPOINT_C,
            tk::RUNTIME_HEATING_SETPOINT_C,
            tk::RUNTIME_COOLING_SETPOINT_C,
            tk::MIN_ON_TIME_S,
            tk::MIN_OFF_TIME_S,
            tk::OPERATING_MODE,
            tk::DUTY_CYCLE,
            tk::PART_LOAD_RATIO,
            tk::PART_LOAD_FACTOR,
            tk::TIME_AT_CURRENT_SPEED_S,
            tk::MODE_DURATION_S,
            tk::STARTUP_MULTIPLIER,
            tk::TIME_SINCE_START_MIN,
            tk::STARTUP_TIMER_RESET_COUNT,
            tk::DEFROST_ACTIVE,
            tk::DEFROST_TIME_FRACTION,
            tk::DEFROST_ACCUMULATED_FROST_S,
            tk::DEFROST_ELAPSED_S,
            tk::DEFROST_CYCLE_STATE,
            tk::DEFROST_CAPACITY_MULTIPLIER,
        ] {
            telemetry.insert(key, 0.0);
        }
        publish_continuity_telemetry(&mut telemetry, &fsm);
        for key in [
            tk::HEATING_SETPOINT_C,
            tk::COOLING_SETPOINT_C,
            tk::MIN_ON_TIME_S,
            tk::MIN_OFF_TIME_S,
            tk::STARTUP_MULTIPLIER,
            tk::TIME_SINCE_START_MIN,
        ] {
            let value = telemetry.get(key).expect("key present");
            assert!(value.is_finite(), "{key} must be finite, got {value}");
        }
        assert_eq!(telemetry.get(tk::MIN_ON_TIME_S), Some(120.0));
        assert_eq!(telemetry.get(tk::MIN_OFF_TIME_S), Some(180.0));
        assert_eq!(telemetry.get(tk::STARTUP_MULTIPLIER), Some(1.0));
        assert_eq!(telemetry.get(tk::TIME_SINCE_START_MIN), Some(0.0));
        assert_eq!(telemetry.get(tk::MODE_DURATION_S), Some(0.0));
    }
}
