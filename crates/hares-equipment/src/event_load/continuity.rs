//! Event-load and wet-appliance first-law continuity capture and application.
//!
//! Both stochastic appliance models preserve their active cycle clock, random
//! stream position, and event-schedule source positions across a replacement
//! that opted into [`StateTransferPolicy::Preserve`](crate::StateTransferPolicy).
//! Their cycle models differ, so the captured state names its model family and
//! a cross-appliance replacement fails closed before any live state mutates.
//!
//! The phase or cycle clock is transferred proportionally: when the donor and
//! replacement phase durations match, the donor's exact clock value carries
//! over bit-stably; when they differ, the donor's progress fraction maps onto
//! the replacement's phase duration. Non-finite or out-of-range donor clocks
//! are rejected before any state changes.

use hares_types::{CoreOutput, HaresError, telemetry_keys as tk};

use crate::continuity::{
    ApplianceContinuityState, EquipmentContinuityState, EventBasedLoadContinuityState,
    EventBasedLoadPhase, WetApplianceContinuityState, continuity_mismatch_error,
};
use crate::schedule_helpers::{
    capture_schedule_source_state, preflight_continuity_source, restore_continuity_source,
};

use super::{
    EventBasedLoad, EventLoadTelemetryCaches, EventPhase, StartDraws, WetAppliance,
    cycle_phase_ordinal, default_event_load_telemetry, default_wet_appliance_telemetry,
    phase_ordinal,
};

/// Captures an event-based load's phase clock, random-stream position, and
/// schedule source positions.
///
/// `None` when the load carries no initialized random stream, so a preserve
/// replacement from an uninitialized unit fails closed instead of inventing
/// one.
pub(super) fn capture_event_based_load(load: &EventBasedLoad) -> Option<EquipmentContinuityState> {
    let draws = load.start_draws.as_ref()?;
    let replay_driven = load.replay.is_active();
    let (phase, phase_duration_s) = match load.phase {
        EventPhase::Idle => (EventBasedLoadPhase::Idle, 0.0),
        EventPhase::Active => (
            EventBasedLoadPhase::Active,
            if replay_driven {
                // Replay owns the whole current schedule row, so its phase
                // duration is the row's clock rather than the stochastic
                // fallback's configured active duration.
                load.remaining_phase_s
            } else {
                load.active_duration_s
            },
        ),
        EventPhase::Cooldown => (EventBasedLoadPhase::Cooldown, load.cooldown_duration_s),
    };
    Some(EquipmentContinuityState::Appliance(
        ApplianceContinuityState::EventBasedLoad(EventBasedLoadContinuityState {
            equipment_class: load.equipment_class.clone(),
            phase,
            phase_duration_s,
            // Replay can retain the previous row's finite clock after becoming
            // idle, including in same-version checkpoints. Normalize that stale
            // clock, but preserve malformed values so apply rejects them rather
            // than sanitizing corruption into a valid idle transfer.
            remaining_phase_s: if phase == EventBasedLoadPhase::Idle
                && replay_driven
                && load.remaining_phase_s.is_finite()
                && load.remaining_phase_s >= 0.0
            {
                0.0
            } else {
                load.remaining_phase_s
            },
            replay_driven,
            rng_stream: draws.stream,
            rng_draws: draws.draws,
            event_window_source_state: capture_schedule_source_state(&load.event_window_source),
            event_probability_source_state: capture_schedule_source_state(
                &load.event_probability_source,
            ),
        }),
    ))
}

/// Captures a wet appliance's cycle clock, random-stream position, and
/// schedule source positions.
///
/// `None` when the appliance carries no initialized random stream, so a
/// preserve replacement from an uninitialized unit fails closed instead of
/// inventing one.
pub(super) fn capture_wet_appliance(appliance: &WetAppliance) -> Option<EquipmentContinuityState> {
    let draws = appliance.start_draws.as_ref()?;
    let phase_duration_s = if appliance.active {
        appliance
            .phases
            .get(appliance.phase_index)
            .map_or(f64::NAN, |phase| phase.duration_s)
    } else {
        0.0
    };
    Some(EquipmentContinuityState::Appliance(
        ApplianceContinuityState::WetAppliance(WetApplianceContinuityState {
            equipment_class: appliance.descriptor.equipment_type.to_string(),
            active: appliance.active,
            phase_index: appliance.phase_index,
            phase_duration_s,
            elapsed_in_phase_s: appliance.elapsed_in_phase_s,
            rng_stream: draws.stream,
            rng_draws: draws.draws,
            event_window_source_state: capture_schedule_source_state(
                &appliance.event_window_source,
            ),
            event_probability_source_state: capture_schedule_source_state(
                &appliance.event_probability_source,
            ),
        }),
    ))
}

/// Applies an appliance continuity state to an initialized event-based load.
///
/// Every validation and schedule-source restore runs on cloned state before
/// the load mutates, so a rejected state leaves the replacement untouched.
pub(super) fn apply_event_based_load(
    load: &mut EventBasedLoad,
    state: &EquipmentContinuityState,
) -> crate::Result<()> {
    let EquipmentContinuityState::Appliance(ApplianceContinuityState::EventBasedLoad(state)) =
        state
    else {
        return Err(appliance_mismatch_error(&load.descriptor, state));
    };
    let name = load.descriptor.name.as_str();
    require_equipment_class(name, &load.equipment_class, &state.equipment_class)?;
    let (phase, remaining_phase_s) = map_event_phase(load, state, name)?;
    let mut event_window_source = load.event_window_source.clone();
    let mut event_probability_source = load.event_probability_source.clone();
    preflight_continuity_source(name, &event_window_source, &state.event_window_source_state)?;
    preflight_continuity_source(
        name,
        &event_probability_source,
        &state.event_probability_source_state,
    )?;
    restore_continuity_source(
        name,
        &mut event_window_source,
        &state.event_window_source_state,
    )?;
    restore_continuity_source(
        name,
        &mut event_probability_source,
        &state.event_probability_source_state,
    )?;

    load.phase = phase;
    load.remaining_phase_s = remaining_phase_s;
    load.event_window_source = event_window_source;
    load.event_probability_source = event_probability_source;
    load.start_draws = Some(StartDraws::at(state.rng_stream, state.rng_draws));
    load.load_fraction = 1.0;
    load.runtime_usage_multiplier = 1.0;
    load.forced_mode = None;
    load.power_setpoint_override = None;
    load.delay_remaining_s = 0.0;
    load.replay.reset();
    load.telemetry = default_event_load_telemetry();
    load.telemetry.set(tk::STATE, phase_ordinal(phase));
    load.telemetry_caches = EventLoadTelemetryCaches::default();
    load.core_output = CoreOutput::default();
    Ok(())
}

/// Applies an appliance continuity state to an initialized wet appliance.
///
/// Every validation and schedule-source restore runs on cloned state before
/// the appliance mutates, so a rejected state leaves the replacement
/// untouched.
pub(super) fn apply_wet_appliance(
    appliance: &mut WetAppliance,
    state: &EquipmentContinuityState,
) -> crate::Result<()> {
    let EquipmentContinuityState::Appliance(ApplianceContinuityState::WetAppliance(state)) = state
    else {
        return Err(appliance_mismatch_error(&appliance.descriptor, state));
    };
    let name = appliance.descriptor.name.as_str();
    require_equipment_class(
        name,
        appliance.descriptor.equipment_type.as_ref(),
        &state.equipment_class,
    )?;
    let (active, phase_index, elapsed_in_phase_s) = map_wet_cycle_clock(appliance, state, name)?;
    let mut event_window_source = appliance.event_window_source.clone();
    let mut event_probability_source = appliance.event_probability_source.clone();
    preflight_continuity_source(name, &event_window_source, &state.event_window_source_state)?;
    preflight_continuity_source(
        name,
        &event_probability_source,
        &state.event_probability_source_state,
    )?;
    restore_continuity_source(
        name,
        &mut event_window_source,
        &state.event_window_source_state,
    )?;
    restore_continuity_source(
        name,
        &mut event_probability_source,
        &state.event_probability_source_state,
    )?;

    appliance.active = active;
    appliance.phase_index = phase_index;
    appliance.elapsed_in_phase_s = elapsed_in_phase_s;
    appliance.event_window_source = event_window_source;
    appliance.event_probability_source = event_probability_source;
    appliance.start_draws = Some(StartDraws::at(state.rng_stream, state.rng_draws));
    appliance.load_fraction = 1.0;
    appliance.runtime_usage_multiplier = 1.0;
    appliance.forced_mode = None;
    appliance.delay_remaining_s = 0.0;
    appliance.replay.reset();
    appliance.telemetry = default_wet_appliance_telemetry();
    appliance
        .telemetry
        .set(tk::CYCLE_PHASE, cycle_phase_ordinal(active, phase_index));
    appliance.telemetry_caches = EventLoadTelemetryCaches::default();
    appliance.core_output = CoreOutput::default();
    Ok(())
}

fn appliance_mismatch_error(
    descriptor: &hares_types::EquipmentDescriptor,
    state: &EquipmentContinuityState,
) -> HaresError {
    match state {
        EquipmentContinuityState::Appliance(appliance) => {
            let donor_family = match appliance {
                ApplianceContinuityState::EventBasedLoad(_) => "event-based load",
                ApplianceContinuityState::WetAppliance(_) => "wet appliance",
            };
            HaresError::Equipment(format!(
                "equipment '{}' ({}) does not support appliance state continuity from donor \
                 equipment class '{}' ({donor_family})",
                descriptor.name,
                descriptor.equipment_type,
                appliance.equipment_class()
            ))
        }
        other => continuity_mismatch_error(descriptor, other),
    }
}

fn require_equipment_class(
    equipment_name: &str,
    replacement_class: &str,
    donor_class: &str,
) -> crate::Result<()> {
    if replacement_class == donor_class {
        return Ok(());
    }
    Err(HaresError::Equipment(format!(
        "{equipment_name}: does not support appliance state continuity from equipment \
         class '{donor_class}'; the replacement is equipment class '{replacement_class}'"
    )))
}

fn map_event_phase(
    load: &EventBasedLoad,
    state: &EventBasedLoadContinuityState,
    equipment_name: &str,
) -> crate::Result<(EventPhase, f64)> {
    let remaining = state.remaining_phase_s;
    let duration = state.phase_duration_s;
    if !remaining.is_finite() || !duration.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance phase clock must be finite (remaining {remaining} s, \
             duration {duration} s)"
        )));
    }
    match state.phase {
        EventBasedLoadPhase::Idle => {
            if remaining != 0.0 || duration != 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{equipment_name}: idle appliance continuity cannot carry phase progress \
                     (remaining {remaining} s, duration {duration} s)"
                )));
            }
            Ok((EventPhase::Idle, 0.0))
        }
        EventBasedLoadPhase::Active => Ok((
            EventPhase::Active,
            map_phase_clock(
                equipment_name,
                "active",
                duration,
                remaining,
                if load.replay.is_active() && state.replay_driven {
                    // Two replay units share the simulation row, whose
                    // duration is the captured donor row duration. A
                    // stochastic donor instead maps onto the replacement's
                    // configured duration below.
                    duration
                } else {
                    load.active_duration_s
                },
            )?,
        )),
        EventBasedLoadPhase::Cooldown => {
            let mapped = map_phase_clock_optional(
                equipment_name,
                "cooldown",
                duration,
                remaining,
                load.cooldown_duration_s,
            )?;
            match mapped {
                Some(remaining) => Ok((EventPhase::Cooldown, remaining)),
                None => Ok((EventPhase::Idle, 0.0)),
            }
        }
    }
}

fn map_phase_clock(
    equipment_name: &str,
    phase_label: &str,
    donor_duration: f64,
    donor_remaining: f64,
    replacement_duration: f64,
) -> crate::Result<f64> {
    map_phase_clock_optional(
        equipment_name,
        phase_label,
        donor_duration,
        donor_remaining,
        replacement_duration,
    )?
    .ok_or_else(|| {
        HaresError::Equipment(format!(
            "{equipment_name}: appliance {phase_label} phase cannot map onto a zero-duration \
             replacement phase"
        ))
    })
}

fn map_phase_clock_optional(
    equipment_name: &str,
    phase_label: &str,
    donor_duration: f64,
    donor_remaining: f64,
    replacement_duration: f64,
) -> crate::Result<Option<f64>> {
    if donor_duration <= 0.0 || donor_remaining < 0.0 || donor_remaining > donor_duration {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance {phase_label} phase clock {donor_remaining} s is \
             outside [0, {donor_duration}] s"
        )));
    }
    let fraction = donor_remaining / donor_duration;
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance {phase_label} phase fraction {fraction} is not \
             finite or within [0, 1]"
        )));
    }
    if replacement_duration == donor_duration {
        return Ok(Some(donor_remaining));
    }
    if replacement_duration == 0.0 {
        return Ok(None);
    }
    let mapped = fraction * replacement_duration;
    if !mapped.is_finite() || mapped < 0.0 || mapped > replacement_duration {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance {phase_label} phase clock maps to {mapped} s, \
             outside [0, {replacement_duration}] s"
        )));
    }
    Ok(Some(mapped))
}

fn map_wet_cycle_clock(
    appliance: &WetAppliance,
    state: &WetApplianceContinuityState,
    equipment_name: &str,
) -> crate::Result<(bool, usize, f64)> {
    let elapsed = state.elapsed_in_phase_s;
    let donor_duration = state.phase_duration_s;
    if !elapsed.is_finite() || !donor_duration.is_finite() {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance cycle clock must be finite (elapsed {elapsed} s, \
             duration {donor_duration} s)"
        )));
    }
    if !state.active {
        if state.phase_index != 0 || elapsed != 0.0 || donor_duration != 0.0 {
            return Err(HaresError::Equipment(format!(
                "{equipment_name}: inactive appliance continuity cannot carry cycle progress \
                 (phase index {}, elapsed {elapsed} s, duration {donor_duration} s)",
                state.phase_index
            )));
        }
        return Ok((false, 0, 0.0));
    }
    let replacement_phase = appliance.phases.get(state.phase_index).ok_or_else(|| {
        HaresError::Equipment(format!(
            "{equipment_name}: appliance continuity phase index {} exceeds the replacement's \
             {} cycle phases",
            state.phase_index,
            appliance.phases.len()
        ))
    })?;
    if donor_duration <= 0.0 || elapsed < 0.0 || elapsed > donor_duration {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance cycle clock {elapsed} s is outside \
             [0, {donor_duration}] s"
        )));
    }
    let fraction = elapsed / donor_duration;
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance cycle fraction {fraction} is not finite or within \
             [0, 1]"
        )));
    }
    let mapped = if replacement_phase.duration_s == donor_duration {
        elapsed
    } else {
        fraction * replacement_phase.duration_s
    };
    if !mapped.is_finite() || mapped < 0.0 || mapped > replacement_phase.duration_s {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: appliance cycle clock maps to {mapped} s, outside \
             [0, {}] s",
            replacement_phase.duration_s
        )));
    }
    Ok((true, state.phase_index, mapped))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::rng::{RngStream, dwelling_seed};
    use hares_types::{
        BoundaryPolicy, DomainUpdate, EnvironmentState, GridState, PortSlots, SCHEDULE_DOMAIN_ID,
        ScheduleSource, ScheduleSourceState, WeatherState, ZoneId, ZoneState, telemetry_keys as tk,
    };

    use crate::{Equipment, EquipmentConfig, EquipmentContinuityState, EventBasedLoadPhase};

    use super::super::{EventBasedLoad, WetAppliance};

    fn env() -> EnvironmentState {
        let mut env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: Vec::new(),
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                ..Default::default()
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
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![0.0, 0.0]),
            interzone_exchanges: Vec::new(),
        });
        env
    }

    fn stream(name: &str) -> RngStream {
        RngStream::event_load(dwelling_seed(1234, 7), name)
    }

    fn event_config(
        name: &str,
        active_duration_s: f64,
        cooldown_duration_s: f64,
        probability: f64,
    ) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_source".to_string(), "constant".into());
        raw.insert("event_probability_source".to_string(), "constant".into());
        raw.insert("event_probability_constant".to_string(), probability.into());
        raw.insert("active_power_w".to_string(), 1500.0.into());
        raw.insert("active_duration_s".to_string(), active_duration_s.into());
        raw.insert(
            "cooldown_duration_s".to_string(),
            cooldown_duration_s.into(),
        );
        raw.insert("sensible_gain_fraction".to_string(), 0.4.into());
        raw.insert("latent_gain_fraction".to_string(), 0.1.into());
        EquipmentConfig::raw(name.to_string(), "Cooking Range".to_string(), raw)
            .with_rng_stream(stream(name))
    }

    fn replay_event_config(name: &str, active_duration_s: f64) -> EquipmentConfig {
        let mut config = event_config(name, active_duration_s, 900.0, 0.99);
        let crate::ConfigPayload::Raw { data } = &mut config.payload else {
            panic!("the event-load fixture uses raw parameters");
        };
        data.insert(
            "event_power_w_series".to_string(),
            vec![1_500.0, 0.0].into(),
        );
        config
    }

    fn wet_config(
        name: &str,
        class: &str,
        phases: &[(f64, f64)],
        probability: f64,
    ) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_source".to_string(), "constant".into());
        raw.insert("event_probability_source".to_string(), "constant".into());
        raw.insert("event_probability_constant".to_string(), probability.into());
        raw.insert("phase_len".to_string(), (phases.len() as f64).into());
        for (index, (power_w, duration_s)) in phases.iter().enumerate() {
            raw.insert(format!("phase_{index}_power_w"), (*power_w).into());
            raw.insert(format!("phase_{index}_duration_s"), (*duration_s).into());
        }
        raw.insert("n_units".to_string(), 1.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.4.into());
        raw.insert("latent_gain_fraction".to_string(), 0.1.into());
        EquipmentConfig::raw(name.to_string(), class.to_string(), raw).with_rng_stream(stream(name))
    }

    fn init_event(config: &EquipmentConfig, env: &EnvironmentState) -> EventBasedLoad {
        let mut load = EventBasedLoad::new(config.clone());
        load.init(config, env).expect("event load initializes");
        load
    }

    fn init_wet(
        config: &EquipmentConfig,
        class: &'static str,
        env: &EnvironmentState,
    ) -> WetAppliance {
        let mut appliance = WetAppliance::new(config.clone(), class);
        appliance
            .init(config, env)
            .expect("wet appliance initializes");
        appliance
    }

    fn step_event_for(load: &mut EventBasedLoad, env: &EnvironmentState, dt_s: u64) {
        let declarations = load.ports().to_vec();
        let mut ports = PortSlots::from_declarations(&declarations);
        load.step(env, Duration::from_secs(dt_s), &mut ports)
            .expect("event load steps");
    }

    fn step_event(load: &mut EventBasedLoad, env: &EnvironmentState) {
        step_event_for(load, env, 60);
    }

    fn step_wet(appliance: &mut WetAppliance, env: &EnvironmentState) {
        let declarations = appliance.ports().to_vec();
        let mut ports = PortSlots::from_declarations(&declarations);
        appliance
            .step(env, Duration::from_secs(60), &mut ports)
            .expect("wet appliance steps");
    }

    fn active_event_load(env: &EnvironmentState) -> EventBasedLoad {
        let config = event_config("Gas Range", 3_600.0, 900.0, 0.99);
        let mut load = init_event(&config, env);
        for _ in 0..400 {
            if load.phase == super::super::EventPhase::Active {
                break;
            }
            step_event(&mut load, env);
        }
        assert_eq!(
            load.phase,
            super::super::EventPhase::Active,
            "the deterministic fixture reaches an active event"
        );
        step_event(&mut load, env);
        step_event(&mut load, env);
        load
    }

    #[test]
    fn event_load_continuity_transfers_phase_clock_rng_and_schedule_cursor() {
        let env = env();
        let donor = active_event_load(&env);
        let donor_state = donor
            .capture_continuity_state()
            .expect("the donor captures continuity");
        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(state),
        ) = &donor_state
        else {
            panic!("expected event-based load continuity");
        };
        assert_eq!(state.phase, EventBasedLoadPhase::Active);
        assert_eq!(state.phase_duration_s, 3_600.0);
        assert!(state.remaining_phase_s > 0.0 && state.remaining_phase_s < 3_600.0);
        assert!(donor.rng_stream_state().is_some_and(|rng| rng.word_pos > 0));

        let replacement_config = event_config("Induction Range", 3_600.0, 900.0, 0.99);
        let mut replacement = init_event(&replacement_config, &env);
        replacement
            .apply_continuity_state(&donor_state)
            .expect("matching-duration event load continuity applies");

        assert_eq!(
            replacement.rng_stream_state(),
            donor.rng_stream_state(),
            "the donor's random stream and word position carry across"
        );
        assert_eq!(
            replacement.save_state().expect("replacement checkpoint"),
            donor.save_state().expect("donor checkpoint"),
            "same-duration continuity is bit-stable for the whole checkpointed state"
        );
        assert_eq!(
            replacement.telemetry().get(tk::STATE),
            donor.telemetry().get(tk::STATE),
            "the immediate telemetry snapshot reports the transferred phase"
        );

        let mut continuous_donor = active_event_load(&env);
        let mut replaced = replacement;
        for step in 0..20 {
            step_event(&mut continuous_donor, &env);
            step_event(&mut replaced, &env);
            assert_eq!(
                replaced.save_state().expect("replaced checkpoint"),
                continuous_donor
                    .save_state()
                    .expect("continuous donor checkpoint"),
                "step {step} of the replaced load matches the uninterrupted donor"
            );
        }
    }

    #[test]
    fn event_load_continuity_accepts_replay_clock_during_and_after_an_event() {
        let mut env = env();
        let mut donor = init_event(&replay_event_config("Gas Range", 900.0), &env);
        let mut replacement = init_event(&replay_event_config("Induction Range", 900.0), &env);

        env.schedule_row = Some(0);
        step_event_for(&mut donor, &env, 3_600);
        assert_eq!(donor.phase, super::super::EventPhase::Active);
        assert_eq!(donor.remaining_phase_s, 3_600.0);
        let active_state = donor
            .capture_continuity_state()
            .expect("the active replay donor captures continuity");
        replacement
            .apply_continuity_state(&active_state)
            .expect("a replay step clock is valid even when it exceeds the stochastic duration");
        assert_eq!(replacement.phase, super::super::EventPhase::Active);
        assert_eq!(
            replacement.remaining_phase_s.to_bits(),
            donor.remaining_phase_s.to_bits(),
            "a replay replacement keeps the donor's exact schedule-row clock"
        );

        env.schedule_row = Some(1);
        step_event_for(&mut donor, &env, 3_600);
        assert_eq!(donor.phase, super::super::EventPhase::Idle);
        assert_eq!(
            donor.remaining_phase_s, 3_600.0,
            "the replay fixture retains its previous row clock after the event"
        );
        let idle_state = donor
            .capture_continuity_state()
            .expect("the idle replay donor captures continuity");
        replacement
            .apply_continuity_state(&idle_state)
            .expect("an idle replay donor has no active phase clock to reject");
        assert_eq!(replacement.phase, super::super::EventPhase::Idle);
        assert_eq!(replacement.remaining_phase_s, 0.0);
        assert_eq!(replacement.telemetry().get(tk::STATE), Some(0.0));
    }

    #[test]
    fn event_load_continuity_scales_stochastic_clock_for_replay_replacement() {
        let env = env();
        let donor = active_event_load(&env);
        let donor_state = donor
            .capture_continuity_state()
            .expect("the stochastic donor captures continuity");
        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(state),
        ) = &donor_state
        else {
            panic!("expected event-based load continuity");
        };
        let expected_remaining = (state.remaining_phase_s / state.phase_duration_s) * 1_800.0;
        let mut replacement = init_event(&replay_event_config("Induction Range", 1_800.0), &env);

        replacement
            .apply_continuity_state(&donor_state)
            .expect("a stochastic donor maps onto the replay replacement's configured duration");

        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(mapped),
        ) = replacement
            .capture_continuity_state()
            .expect("the replacement captures continuity")
        else {
            panic!("expected event-based load continuity");
        };
        assert_eq!(
            mapped.remaining_phase_s.to_bits(),
            expected_remaining.to_bits()
        );
    }

    #[test]
    fn event_load_continuity_preserves_a_stateful_schedule_cursor() {
        let env = env();
        let mut donor = active_event_load(&env);
        let cursor_data: Arc<[f64]> = Arc::from([1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
        donor.event_window_source = ScheduleSource::Shared {
            data: Arc::clone(&cursor_data),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        step_event(&mut donor, &env);
        let expected_cursor = 1;
        assert_eq!(
            donor.event_window_source.capture_state(),
            ScheduleSourceState::Shared {
                cursor: expected_cursor
            }
        );
        let donor_state = donor
            .capture_continuity_state()
            .expect("donor captures the schedule cursor");

        let replacement_config = event_config("Induction Range", 3_600.0, 900.0, 0.99);
        let mut replacement = init_event(&replacement_config, &env);
        replacement.event_window_source = ScheduleSource::Shared {
            data: cursor_data,
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        replacement
            .apply_continuity_state(&donor_state)
            .expect("compatible stateful schedule source restores its cursor");
        assert_eq!(
            replacement.event_window_source.capture_state(),
            ScheduleSourceState::Shared {
                cursor: expected_cursor
            },
            "the donor's schedule cursor lands on the replacement source"
        );
    }

    #[test]
    fn event_load_continuity_maps_phase_clock_proportionally_across_durations() {
        let env = env();
        let donor = active_event_load(&env);
        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(state),
        ) = donor
            .capture_continuity_state()
            .expect("donor captures continuity")
        else {
            panic!("expected event-based load continuity");
        };
        let expected_remaining = (state.remaining_phase_s / state.phase_duration_s) * 1_800.0;

        let replacement_config = event_config("Induction Range", 1_800.0, 900.0, 0.99);
        let mut replacement = init_event(&replacement_config, &env);
        replacement
            .apply_continuity_state(&EquipmentContinuityState::Appliance(
                crate::continuity::ApplianceContinuityState::EventBasedLoad(state),
            ))
            .expect("proportional event load continuity applies");

        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(mapped),
        ) = replacement
            .capture_continuity_state()
            .expect("replacement captures continuity")
        else {
            panic!("expected event-based load continuity");
        };
        assert_eq!(mapped.phase, EventBasedLoadPhase::Active);
        assert_eq!(mapped.phase_duration_s, 1_800.0);
        assert_eq!(
            mapped.remaining_phase_s.to_bits(),
            expected_remaining.to_bits()
        );
    }

    #[test]
    fn event_load_continuity_maps_cooldown_onto_a_zero_cooldown_replacement() {
        let env = env();
        let mut donor = active_event_load(&env);
        donor.phase = super::super::EventPhase::Cooldown;
        donor.remaining_phase_s = 450.0;
        let donor_state = donor
            .capture_continuity_state()
            .expect("donor captures cooldown continuity");

        let replacement_config = event_config("Induction Range", 3_600.0, 0.0, 0.99);
        let mut replacement = init_event(&replacement_config, &env);
        replacement
            .apply_continuity_state(&donor_state)
            .expect("a cooldown with no replacement phase completes to Idle");
        assert_eq!(replacement.phase, super::super::EventPhase::Idle);
        assert_eq!(replacement.remaining_phase_s, 0.0);
    }

    #[test]
    fn event_load_continuity_rejects_invalid_clocks_and_cross_appliance_atomically() {
        let env = env();
        let donor = active_event_load(&env);
        let donor_state = donor
            .capture_continuity_state()
            .expect("donor captures continuity");
        let replacement_config = event_config("Induction Range", 3_600.0, 900.0, 0.99);
        let mut replacement = init_event(&replacement_config, &env);
        let before = replacement.save_state().expect("pre-attempt checkpoint");

        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::EventBasedLoad(valid),
        ) = donor_state.clone()
        else {
            panic!("expected event-based load continuity");
        };
        let mut bad_states = Vec::new();
        for (label, remaining, duration) in [
            ("nan remaining", f64::NAN, valid.phase_duration_s),
            ("infinite duration", valid.remaining_phase_s, f64::INFINITY),
            ("negative remaining", -1.0, valid.phase_duration_s),
            (
                "remaining past duration",
                valid.phase_duration_s + 1.0,
                valid.phase_duration_s,
            ),
            ("zero duration", 0.0, 0.0),
        ] {
            let mut invalid = valid.clone();
            invalid.remaining_phase_s = remaining;
            invalid.phase_duration_s = duration;
            bad_states.push((
                label,
                EquipmentContinuityState::Appliance(
                    crate::continuity::ApplianceContinuityState::EventBasedLoad(invalid),
                ),
            ));
        }
        let mut invalid_idle = valid.clone();
        invalid_idle.phase = EventBasedLoadPhase::Idle;
        invalid_idle.remaining_phase_s = 1.0;
        invalid_idle.phase_duration_s = 0.0;
        bad_states.push((
            "idle with phase progress",
            EquipmentContinuityState::Appliance(
                crate::continuity::ApplianceContinuityState::EventBasedLoad(invalid_idle),
            ),
        ));
        for (label, state) in bad_states {
            let err = replacement
                .apply_continuity_state(&state)
                .expect_err("invalid event-load clock is rejected");
            assert!(
                err.to_string().contains("appliance"),
                "{label}: rejection names the appliance clock: {err}"
            );
            assert_eq!(
                replacement.save_state().expect("post-rejection checkpoint"),
                before,
                "{label}: rejection leaves the replacement bitwise unchanged"
            );
        }

        let mut idle_replay = init_event(&replay_event_config("Replay Range", 900.0), &env);
        for remaining in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            idle_replay.remaining_phase_s = remaining;
            let state = idle_replay
                .capture_continuity_state()
                .expect("the corrupt replay donor still captures its state for validation");
            replacement
                .apply_continuity_state(&state)
                .expect_err("an invalid retained replay clock must not be normalized to idle");
            assert_eq!(
                replacement.save_state().expect("post-rejection checkpoint"),
                before,
                "invalid retained replay clock {remaining} leaves the replacement unchanged"
            );
        }

        let wet_state = init_wet(
            &wet_config("Gas Dryer", "Clothes Dryer", &[(1200.0, 3_600.0)], 0.99),
            "Clothes Dryer",
            &env,
        )
        .capture_continuity_state()
        .expect("wet donor captures continuity");
        let err = replacement
            .apply_continuity_state(&wet_state)
            .expect_err("a wet appliance state cannot apply to an event load");
        assert!(
            err.to_string().contains("appliance") && err.to_string().contains("wet appliance"),
            "cross-appliance rejection names both families: {err}"
        );
        assert_eq!(
            replacement.save_state().expect("post-rejection checkpoint"),
            before,
            "cross-appliance rejection leaves the replacement bitwise unchanged"
        );
    }

    #[test]
    fn event_load_continuity_rejects_another_appliance_class_and_transfers_idle_state() {
        let env = env();
        let donor_state = active_event_load(&env)
            .capture_continuity_state()
            .expect("the range donor captures continuity");

        let mut microwave_config = event_config("Microwave", 3_600.0, 900.0, 0.99);
        microwave_config.ochre_class = "Microwave".to_string();
        let mut microwave = init_event(&microwave_config, &env);
        let before = microwave.save_state().expect("pre-attempt checkpoint");
        let err = microwave
            .apply_continuity_state(&donor_state)
            .expect_err("a range cycle cannot transfer to a microwave");
        assert!(
            err.to_string().contains("Cooking Range") && err.to_string().contains("Microwave"),
            "the class-mismatch rejection names both equipment classes: {err}"
        );
        assert_eq!(
            microwave.save_state().expect("post-rejection checkpoint"),
            before,
            "the class-mismatch rejection leaves the replacement bitwise unchanged"
        );

        let idle_config = event_config("Induction Range", 3_600.0, 900.0, 0.99);
        let idle = init_event(&idle_config, &env);
        let idle_state = idle
            .capture_continuity_state()
            .expect("the idle donor captures continuity");
        let mut replacement = init_event(&idle_config, &env);
        replacement
            .apply_continuity_state(&idle_state)
            .expect("idle state applies");
        assert_eq!(replacement.phase, super::super::EventPhase::Idle);
        assert_eq!(replacement.remaining_phase_s, 0.0);
        assert_eq!(replacement.telemetry().get(tk::STATE), Some(0.0));
    }

    #[test]
    fn wet_appliance_continuity_transfers_cycle_clock_rng_and_cross_appliance_fails_closed() {
        let env = env();
        let donor_config = wet_config(
            "Gas Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut donor = init_wet(&donor_config, "Clothes Dryer", &env);
        for _ in 0..400 {
            if donor.active {
                break;
            }
            step_wet(&mut donor, &env);
        }
        assert!(donor.active, "the deterministic fixture starts a cycle");
        step_wet(&mut donor, &env);
        step_wet(&mut donor, &env);
        let donor_state = donor
            .capture_continuity_state()
            .expect("wet donor captures continuity");

        let replacement_config = wet_config(
            "Heat Pump Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut replacement = init_wet(&replacement_config, "Clothes Dryer", &env);
        replacement
            .apply_continuity_state(&donor_state)
            .expect("same-duration wet appliance continuity applies");
        assert_eq!(
            replacement.rng_stream_state(),
            donor.rng_stream_state(),
            "the wet appliance random stream and word position carry across"
        );
        assert_eq!(
            replacement.save_state().expect("replacement checkpoint"),
            donor.save_state().expect("donor checkpoint"),
            "same-duration wet-appliance continuity is bit-stable"
        );
        assert_eq!(
            replacement.telemetry().get(tk::CYCLE_PHASE),
            donor.telemetry().get(tk::CYCLE_PHASE),
            "the immediate telemetry snapshot reports the transferred cycle phase"
        );

        let other_class_config = wet_config(
            "Washer",
            "Clothes Washer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut other_class = init_wet(&other_class_config, "Clothes Washer", &env);
        let before = other_class.save_state().expect("pre-attempt checkpoint");
        let err = other_class
            .apply_continuity_state(&donor_state)
            .expect_err("a dryer cycle cannot transfer to a washer");
        assert!(
            err.to_string().contains("Clothes Dryer") && err.to_string().contains("Clothes Washer"),
            "cross-appliance rejection names both equipment types: {err}"
        );
        assert_eq!(
            other_class.save_state().expect("post-rejection checkpoint"),
            before,
            "cross-appliance rejection leaves the replacement bitwise unchanged"
        );

        let event_state = active_event_load(&env)
            .capture_continuity_state()
            .expect("event donor captures continuity");
        let err = other_class
            .apply_continuity_state(&event_state)
            .expect_err("an event-load state cannot apply to a wet appliance");
        assert!(
            err.to_string().contains("appliance") && err.to_string().contains("event-based load"),
            "cross-family rejection names the donor family: {err}"
        );
    }

    #[test]
    fn wet_appliance_continuity_rejects_invalid_cycle_clocks_atomically() {
        let env = env();
        let donor_config = wet_config(
            "Gas Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut donor = init_wet(&donor_config, "Clothes Dryer", &env);
        donor.active = true;
        donor.phase_index = 1;
        donor.elapsed_in_phase_s = 600.0;
        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::WetAppliance(valid),
        ) = donor
            .capture_continuity_state()
            .expect("the wet donor captures continuity")
        else {
            panic!("expected wet-appliance continuity");
        };
        let replacement_config = wet_config(
            "Heat Pump Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut replacement = init_wet(&replacement_config, "Clothes Dryer", &env);
        let before = replacement.save_state().expect("pre-attempt checkpoint");

        let mut invalid_states = Vec::new();
        for elapsed in [f64::NAN, -1.0, valid.phase_duration_s + 1.0] {
            let mut invalid = valid.clone();
            invalid.elapsed_in_phase_s = elapsed;
            invalid_states.push(invalid.clone());
            invalid.phase_duration_s = f64::INFINITY;
            invalid_states.push(invalid);
        }
        let mut invalid_phase = valid.clone();
        invalid_phase.phase_index = replacement.phases.len();
        invalid_states.push(invalid_phase);

        for invalid in invalid_states {
            let state = EquipmentContinuityState::Appliance(
                crate::continuity::ApplianceContinuityState::WetAppliance(invalid),
            );
            replacement
                .apply_continuity_state(&state)
                .expect_err("an invalid wet-appliance cycle state is rejected");
            assert_eq!(
                replacement.save_state().expect("post-rejection checkpoint"),
                before,
                "rejection leaves the replacement bitwise unchanged"
            );
        }
    }

    #[test]
    fn wet_appliance_continuity_maps_cycle_clock_proportionally() {
        let env = env();
        let donor_config = wet_config(
            "Gas Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 2_400.0)],
            0.99,
        );
        let mut donor = init_wet(&donor_config, "Clothes Dryer", &env);
        for _ in 0..400 {
            if donor.active {
                break;
            }
            step_wet(&mut donor, &env);
        }
        assert!(donor.active);
        donor.phase_index = 1;
        donor.elapsed_in_phase_s = 600.0;
        let donor_state = donor
            .capture_continuity_state()
            .expect("wet donor captures continuity");

        let replacement_config = wet_config(
            "Heat Pump Dryer",
            "Clothes Dryer",
            &[(500.0, 1_200.0), (1_200.0, 4_800.0)],
            0.99,
        );
        let mut replacement = init_wet(&replacement_config, "Clothes Dryer", &env);
        replacement
            .apply_continuity_state(&donor_state)
            .expect("proportional wet continuity applies");
        assert_eq!(replacement.phase_index, 1);
        assert_eq!(
            replacement.elapsed_in_phase_s.to_bits(),
            1_200.0_f64.to_bits()
        );

        let EquipmentContinuityState::Appliance(
            crate::continuity::ApplianceContinuityState::WetAppliance(mapped),
        ) = replacement
            .capture_continuity_state()
            .expect("replacement captures continuity")
        else {
            panic!("expected wet appliance continuity");
        };
        assert_eq!(mapped.phase_duration_s, 4_800.0);
        assert_eq!(mapped.elapsed_in_phase_s.to_bits(), 1_200.0_f64.to_bits());
    }

    #[test]
    fn reused_event_load_candidate_resets_prior_controls_and_output_on_preserve() {
        let env = env();

        // Active donor: step until active and capture continuity.
        let donor_cfg = event_config("Range", 3_600.0, 900.0, 0.99);
        let mut donor = init_event(&donor_cfg, &env);
        for _ in 0..400 {
            if donor.telemetry().get(tk::STATE) == Some(1.0) {
                break;
            }
            step_event(&mut donor, &env);
        }
        assert_eq!(donor.telemetry().get(tk::STATE), Some(1.0));
        let active_state = donor
            .capture_continuity_state()
            .expect("active donor captures continuity");

        // Fresh baseline receiving the active donor.
        let mut fresh = init_event(&donor_cfg, &env);
        fresh
            .apply_continuity_state(&active_state)
            .expect("fresh preserve applies");
        let fresh_post_preserve_core = fresh.core_output().clone();
        step_event(&mut fresh, &env);
        let fresh_power = fresh
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("fresh active power");
        assert!(
            fresh_power > 0.5,
            "precondition: fresh candidate continues active phase with live power, got {fresh_power} kW"
        );

        // Reused candidate carrying prior-life sticky controls (mode override,
        // load fraction, usage multiplier, event delay, power setpoint).
        let mut reused = init_event(&donor_cfg, &env);
        reused
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Off,
            })
            .expect("mode override");
        reused
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.25 })
            .expect("load fraction");
        reused
            .apply_control(&hares_types::ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("usage multiplier");
        reused
            .apply_control(&hares_types::ControlSignal::EventDelay { delay_s: 600.0 })
            .expect("event delay");
        reused
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 100.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("power setpoint");
        step_event(&mut reused, &env);
        // Re-apply per-step PowerSetpoint right before preserve to verify it
        // clears rather than leaking into the first replacement step.
        reused
            .apply_control(&hares_types::ControlSignal::PowerSetpoint {
                active_power_w: 100.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect("pending power setpoint");

        reused
            .apply_continuity_state(&active_state)
            .expect("reused preserve applies");
        assert_eq!(
            reused.core_output(),
            &fresh_post_preserve_core,
            "reused candidate core_output must match fresh baseline on preserve"
        );
        step_event(&mut reused, &env);
        assert_eq!(
            reused.telemetry().get(tk::STATE),
            Some(1.0),
            "reused candidate must continue the donor's active phase, not its stale ModeOverride::Off"
        );
        assert_eq!(
            reused.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(fresh_power),
            "reused candidate must match fresh baseline power without stale LoadFraction/UsageMultiplier/PowerSetpoint"
        );

        // A reused candidate carrying a prior EventDelay must not delay the
        // first event start from an idle donor state.
        let ready_cfg = event_config("Range", 3_600.0, 900.0, 1.0);
        let ready_donor = init_event(&ready_cfg, &env);
        let ready_state = ready_donor
            .capture_continuity_state()
            .expect("idle ready donor captures continuity");
        let mut fresh_ready = init_event(&ready_cfg, &env);
        fresh_ready
            .apply_continuity_state(&ready_state)
            .expect("fresh ready preserve applies");
        step_event(&mut fresh_ready, &env);
        let fresh_ready_power = fresh_ready
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("fresh ready active power");
        assert!(
            fresh_ready_power > 0.5,
            "precondition: the idle donor state starts an event on the next step, got {fresh_ready_power} kW"
        );

        let mut delayed_reused = init_event(&ready_cfg, &env);
        delayed_reused
            .apply_control(&hares_types::ControlSignal::EventDelay { delay_s: 600.0 })
            .expect("event delay");
        delayed_reused
            .apply_continuity_state(&ready_state)
            .expect("delayed reused preserve applies");
        step_event(&mut delayed_reused, &env);
        assert_eq!(
            delayed_reused.telemetry().get(tk::STATE),
            Some(1.0),
            "reused candidate must start the next event instead of honoring a stale EventDelay"
        );
        assert_eq!(
            delayed_reused.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(fresh_ready_power),
            "reused candidate must match fresh baseline power on next-step event start"
        );

        // Idle donor onto previously active candidate: immediate telemetry and
        // core_output must clear stale live draw.
        let idle_cfg = event_config("Range", 3_600.0, 900.0, 0.0);
        let idle = init_event(&idle_cfg, &env);
        let idle_state = idle
            .capture_continuity_state()
            .expect("idle donor captures continuity");
        let mut fresh_idle = init_event(&donor_cfg, &env);
        fresh_idle
            .apply_continuity_state(&idle_state)
            .expect("fresh idle preserve applies");
        let mut previously_active = init_event(&donor_cfg, &env);
        for _ in 0..400 {
            if previously_active.telemetry().get(tk::STATE) == Some(1.0) {
                break;
            }
            step_event(&mut previously_active, &env);
        }
        assert!(
            previously_active
                .telemetry()
                .get(tk::ACTIVE_POWER_KW)
                .unwrap_or(0.0)
                > 0.0
        );
        previously_active
            .apply_continuity_state(&idle_state)
            .expect("idle preserve applies");
        assert_eq!(
            previously_active.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(0.0),
            "immediate snapshot after Preserve must not retain the prior run's live draw"
        );
        assert_eq!(
            previously_active.core_output(),
            fresh_idle.core_output(),
            "immediate core_output after Preserve must match fresh baseline without prior live draw"
        );
    }

    #[test]
    fn reused_wet_appliance_candidate_resets_prior_controls_and_output_on_preserve() {
        let env = env();
        let phases = [(500.0, 1_200.0), (1_200.0, 2_400.0)];
        let donor_cfg = wet_config("Dryer", "Clothes Dryer", &phases, 0.99);
        let mut donor = init_wet(&donor_cfg, "Clothes Dryer", &env);
        for _ in 0..400 {
            if donor.active {
                break;
            }
            step_wet(&mut donor, &env);
        }
        assert!(donor.active);
        let active_state = donor
            .capture_continuity_state()
            .expect("active wet donor captures continuity");

        let mut fresh = init_wet(&donor_cfg, "Clothes Dryer", &env);
        fresh
            .apply_continuity_state(&active_state)
            .expect("fresh wet preserve applies");
        let fresh_post_preserve_core = fresh.core_output().clone();
        step_wet(&mut fresh, &env);
        let fresh_power = fresh
            .telemetry()
            .get(tk::ACTIVE_POWER_KW)
            .expect("fresh wet active power");
        assert!(
            fresh_power > 0.2,
            "precondition: fresh wet candidate continues active cycle, got {fresh_power} kW"
        );

        let mut reused = init_wet(&donor_cfg, "Clothes Dryer", &env);
        reused
            .apply_control(&hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Off,
            })
            .expect("mode override");
        reused
            .apply_control(&hares_types::ControlSignal::LoadFraction { fraction: 0.25 })
            .expect("load fraction");
        reused
            .apply_control(&hares_types::ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .expect("usage multiplier");
        reused
            .apply_control(&hares_types::ControlSignal::EventDelay { delay_s: 600.0 })
            .expect("event delay");
        step_wet(&mut reused, &env);

        reused
            .apply_continuity_state(&active_state)
            .expect("reused wet preserve applies");
        assert_eq!(
            reused.core_output(),
            &fresh_post_preserve_core,
            "reused wet appliance core_output must match fresh baseline on preserve"
        );
        step_wet(&mut reused, &env);
        assert!(
            reused.active,
            "reused wet appliance must continue donor active cycle, not its stale ModeOverride::Off"
        );
        assert_eq!(
            reused.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(fresh_power),
            "reused wet appliance must match fresh baseline draw without stale controls"
        );

        // Idle donor onto previously active wet appliance clears stale output.
        let idle_cfg = wet_config("Dryer", "Clothes Dryer", &phases, 0.0);
        let idle = init_wet(&idle_cfg, "Clothes Dryer", &env);
        let idle_state = idle
            .capture_continuity_state()
            .expect("idle wet donor captures continuity");
        let mut fresh_idle = init_wet(&donor_cfg, "Clothes Dryer", &env);
        fresh_idle
            .apply_continuity_state(&idle_state)
            .expect("fresh idle wet preserve applies");
        let mut previously_active = init_wet(&donor_cfg, "Clothes Dryer", &env);
        for _ in 0..400 {
            if previously_active.active {
                break;
            }
            step_wet(&mut previously_active, &env);
        }
        assert!(
            previously_active
                .telemetry()
                .get(tk::ACTIVE_POWER_KW)
                .unwrap_or(0.0)
                > 0.0
        );
        previously_active
            .apply_continuity_state(&idle_state)
            .expect("idle wet preserve applies");
        assert_eq!(
            previously_active.telemetry().get(tk::ACTIVE_POWER_KW),
            Some(0.0),
            "immediate wet snapshot after Preserve must not retain the prior run's live draw"
        );
        assert_eq!(
            previously_active.core_output(),
            fresh_idle.core_output(),
            "immediate wet core_output after Preserve must match fresh baseline without prior live draw"
        );
    }
}
