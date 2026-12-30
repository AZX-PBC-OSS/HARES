//! Table-driven registry-level behavioral contract for HVAC controller
//! capabilities, remote demand-response addressability, simple-heating finite
//! demand-response expiration, and checkpoint round trips across all
//! thermostat-owning HVAC equipment classes.
//!
//! Per-class persisted-state corruption cases and checkpoint version pins stay
//! in each equipment module's unit tests where private checkpoint state types
//! live.

mod common;

use std::time::Duration;

use common::hvac::env_with_zone_temp;
use hares_equipment::sample_config::sample_config_for_class;
use hares_equipment::{
    CANONICAL_EQUIPMENT_NAMES, Equipment, EquipmentConfig, EquipmentRegistry,
    HvacControllerConnectivity, HvacControllerMetadata, HvacControllerUpdate, HvacControllerWiring,
    RemoteDrAddressability, ResolvedHvacController,
};
use hares_types::{
    ControlCapabilities, ControlSignal, DRLevel, EnvironmentState, HaresError, OperatingMode,
    PortSlots, telemetry_keys as tk,
};

#[derive(Clone, Copy)]
struct HvacClassSpec {
    class: &'static str,
    supports_remote_dr: bool,
    simple_heating_dr_timer: bool,
    cooling_unit: bool,
    multi_zone: bool,
    live_continuity: bool,
}

const THERMOSTAT_HVAC_CLASSES: &[HvacClassSpec] = &[
    HvacClassSpec {
        class: "Electric Baseboard",
        supports_remote_dr: true,
        simple_heating_dr_timer: true,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Electric Furnace",
        supports_remote_dr: true,
        simple_heating_dr_timer: true,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Gas Furnace",
        supports_remote_dr: true,
        simple_heating_dr_timer: true,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Electric Boiler",
        supports_remote_dr: true,
        simple_heating_dr_timer: true,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Gas Boiler",
        supports_remote_dr: true,
        simple_heating_dr_timer: true,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Air Conditioner",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Room AC",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Heat Pump Heater",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "ASHP Heater",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "MSHP Heater",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "GSHP Heater",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "WSHP Heater",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "ASHP Cooler",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "MSHP Cooler",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "GSHP Cooler",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "WSHP Cooler",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: true,
        multi_zone: false,
        live_continuity: true,
    },
    HvacClassSpec {
        class: "Multi Head Mini Split",
        supports_remote_dr: true,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: true,
        live_continuity: false,
    },
    HvacClassSpec {
        class: "Ideal HVAC",
        supports_remote_dr: false,
        simple_heating_dr_timer: false,
        cooling_unit: false,
        multi_zone: false,
        live_continuity: true,
    },
];

fn hvac_env(zone_temp_c: f64, cooling_unit: bool) -> EnvironmentState {
    let mut env = env_with_zone_temp(zone_temp_c);
    if cooling_unit {
        env.weather.outdoor_temp_c = 35.0;
        env.weather.outdoor_wet_bulb_c = 24.0;
    } else {
        env.weather.outdoor_temp_c = 5.0;
        env.weather.outdoor_wet_bulb_c = 3.0;
    }
    env
}

fn hvac_env_for(spec: &HvacClassSpec, zone_temp_c: f64) -> EnvironmentState {
    let mut env = hvac_env(zone_temp_c, spec.cooling_unit);
    if spec.multi_zone {
        env.zones.push(hares_types::ZoneState::new(
            hares_types::ZoneId(2),
            zone_temp_c,
            0.008,
            200.0,
        ));
    }
    env
}

fn hvac_config(class: &str, metadata: HvacControllerMetadata) -> EquipmentConfig {
    let mut cfg = sample_config_for_class(class)
        .unwrap_or_else(|| panic!("missing sample config for HVAC class '{class}'"));
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map
        .insert(hares_types::ZoneRecord::new(
            hares_types::ZoneId(1),
            "conditioned",
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ))
        .expect("unique zone record");
    if class == "Multi Head Mini Split" {
        zone_map
            .insert(hares_types::ZoneRecord::new(
                hares_types::ZoneId(2),
                "bedroom",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique bedroom zone record");
    }
    cfg.zone_map = Some(zone_map);
    cfg.hvac_controller = metadata;
    cfg
}

fn init_unit(
    registry: &EquipmentRegistry,
    class: &str,
    cfg: &EquipmentConfig,
    env: &EnvironmentState,
) -> Box<dyn Equipment> {
    let mut eq = registry
        .create(class, cfg.clone())
        .unwrap_or_else(|err| panic!("registry failed to create '{class}': {err}"));
    eq.init(cfg, env)
        .unwrap_or_else(|err| panic!("init failed for '{class}': {err}"));
    eq
}

fn step_unit(eq: &mut dyn Equipment, env: &EnvironmentState, secs: u64) {
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(env, Duration::from_secs(secs), &mut ports)
        .unwrap_or_else(|err| panic!("step failed for '{}': {err}", eq.descriptor().name));
}

#[test]
fn thermostat_hvac_classes_delegate_controller_init_prepare_apply_and_restore() {
    let registry = EquipmentRegistry::new();
    for spec in THERMOSTAT_HVAC_CLASSES {
        let env = hvac_env_for(spec, if spec.cooling_unit { 26.0 } else { 20.0 });
        let init_remote = if spec.supports_remote_dr {
            RemoteDrAddressability::Addressable
        } else {
            RemoteDrAddressability::NotAddressable
        };
        let init_metadata = HvacControllerMetadata::new(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: init_remote,
            },
            HvacControllerWiring::LowVoltage,
        );
        let cfg = hvac_config(spec.class, init_metadata);
        let mut eq = init_unit(&registry, spec.class, &cfg, &env);

        assert_eq!(
            eq.descriptor()
                .control_capabilities
                .contains(ControlCapabilities::DEMAND_RESPONSE),
            spec.supports_remote_dr,
            "{}: static DEMAND_RESPONSE capability",
            spec.class
        );
        assert_eq!(
            eq.hvac_controller(),
            Some(ResolvedHvacController::new(init_metadata, 1.0)),
            "{}: init must forward cfg.hvac_controller with default configured band",
            spec.class
        );

        let update = HvacControllerUpdate {
            smart_thermostat: Some(true),
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(2.0),
            remote_dr_addressable: Some(spec.supports_remote_dr),
        };
        let before_prepare_state = eq.save_state().unwrap();
        let setpoints_before = eq.thermostat_setpoint_state();
        let prepared = eq
            .prepare_hvac_controller_update(update)
            .unwrap_or_else(|err| panic!("{}: valid update must prepare: {err}", spec.class));
        assert_eq!(
            prepared.connectivity(),
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: init_remote,
            },
            "{}",
            spec.class
        );
        assert_eq!(
            prepared.wiring(),
            HvacControllerWiring::LineVoltage,
            "{}",
            spec.class
        );
        assert_eq!(prepared.deadband_precision_c(), 2.0, "{}", spec.class);
        assert_eq!(
            eq.hvac_controller(),
            Some(ResolvedHvacController::new(init_metadata, 1.0)),
            "{}: prepare must not mutate live controller",
            spec.class
        );
        assert_eq!(
            eq.save_state().unwrap(),
            before_prepare_state,
            "{}: prepare must not mutate persisted state",
            spec.class
        );

        assert!(
            eq.apply_hvac_controller(update)
                .unwrap_or_else(|err| panic!("{}: prepared update must apply: {err}", spec.class)),
            "{}: first apply must report a change",
            spec.class
        );
        assert_eq!(eq.hvac_controller(), Some(prepared), "{}", spec.class);
        assert_eq!(
            eq.thermostat_setpoint_state(),
            setpoints_before,
            "{}: controller mutation must never move setpoints",
            spec.class
        );
        assert!(
            !eq.apply_hvac_controller(update)
                .expect("repeating an identical update is a valid no-op"),
            "{}: repeating the update must report no change",
            spec.class
        );

        let err = eq
            .prepare_hvac_controller_update(HvacControllerUpdate::default())
            .expect_err("an empty controller update must be rejected");
        assert!(
            matches!(err, HaresError::Control(_)),
            "{}: {err:?}",
            spec.class
        );

        let saved = eq.save_state().unwrap();
        let default_cfg = hvac_config(spec.class, HvacControllerMetadata::default());
        let mut restored = init_unit(&registry, spec.class, &default_cfg, &env);
        restored
            .load_state(&saved)
            .unwrap_or_else(|err| panic!("{}: checkpoint load failed: {err}", spec.class));
        assert_eq!(
            restored.hvac_controller(),
            Some(prepared),
            "{}: checkpoint restore must preserve controller metadata and configured band",
            spec.class
        );
        assert_eq!(
            restored.save_state().unwrap(),
            saved,
            "{}: re-saved checkpoint must be byte-identical",
            spec.class
        );
    }

    // Every non-HVAC canonical equipment class (including Dehumidifier) must
    // report no HVAC controller.
    let hvac_names: std::collections::HashSet<&str> = THERMOSTAT_HVAC_CLASSES
        .iter()
        .map(|spec| spec.class)
        .collect();
    for &class in CANONICAL_EQUIPMENT_NAMES {
        if hvac_names.contains(class) {
            continue;
        }
        let Some(cfg) = sample_config_for_class(class) else {
            continue;
        };
        let Ok(eq) = registry.create(class, cfg) else {
            continue;
        };
        assert_eq!(
            eq.hvac_controller(),
            None,
            "non-thermostat class '{class}' must not expose an HVAC controller"
        );
    }
}

#[test]
fn dr_capable_hvac_classes_gate_active_curtailment_and_allow_releases_after_downgrade() {
    let registry = EquipmentRegistry::new();
    let active_finite = ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: Some(120.0),
    };
    let active_indefinite = ControlSignal::DemandResponse {
        level: DRLevel::High,
        duration_s: None,
    };
    let normal_release = ControlSignal::DemandResponse {
        level: DRLevel::Normal,
        duration_s: None,
    };
    let zero_duration_release = ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: Some(0.0),
    };

    for spec in THERMOSTAT_HVAC_CLASSES
        .iter()
        .filter(|spec| spec.supports_remote_dr)
    {
        let env = hvac_env_for(spec, if spec.cooling_unit { 27.0 } else { 18.0 });
        let cfg = hvac_config(spec.class, HvacControllerMetadata::default());
        let mut eq = init_unit(&registry, spec.class, &cfg, &env);

        eq.apply_control(&active_finite).unwrap_or_else(|err| {
            panic!("{}: default unspecified unit accepts DR: {err}", spec.class)
        });
        if spec.simple_heating_dr_timer {
            assert_eq!(
                eq.update_control(&env),
                OperatingMode::Off,
                "{}",
                spec.class
            );
        }

        eq.apply_hvac_controller(HvacControllerUpdate {
            smart_thermostat: Some(false),
            ..HvacControllerUpdate::default()
        })
        .unwrap_or_else(|err| panic!("{}: downgrade to conventional failed: {err}", spec.class));
        assert_eq!(
            eq.hvac_controller().unwrap().remote_dr_addressable(),
            Some(false),
            "{}",
            spec.class
        );

        for active in [&active_finite, &active_indefinite] {
            let err = eq
                .validate_signal(active)
                .expect_err("active curtailment must be rejected before dispatch");
            assert!(
                matches!(err, HaresError::Control(_)),
                "{}: {active:?} -> {err:?}",
                spec.class
            );
            let err = eq
                .apply_control(active)
                .expect_err("active curtailment must be rejected at apply");
            assert!(
                matches!(err, HaresError::Control(_)),
                "{}: {active:?} -> {err:?}",
                spec.class
            );
        }

        for release in [&normal_release, &zero_duration_release] {
            eq.validate_signal(release)
                .unwrap_or_else(|err| panic!("{}: release must validate: {err}", spec.class));
            eq.apply_control(release)
                .unwrap_or_else(|err| panic!("{}: release must apply: {err}", spec.class));
        }
        if spec.simple_heating_dr_timer {
            assert_eq!(
                eq.update_control(&env),
                OperatingMode::Heating,
                "{}: released simple heating unit returns to thermostat control",
                spec.class
            );
        }
    }
}

#[test]
fn simple_heating_classes_expire_finite_dr_and_release_zero_duration_immediately() {
    let registry = EquipmentRegistry::new();
    // Base thermostat calls for heat, while the High DR setback shifts it off.
    let env = hvac_env(18.5, false);

    for spec in THERMOSTAT_HVAC_CLASSES
        .iter()
        .filter(|spec| spec.simple_heating_dr_timer)
    {
        let cfg = hvac_config(spec.class, HvacControllerMetadata::default());
        let mut eq = init_unit(&registry, spec.class, &cfg, &env);
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(90.0),
        })
        .unwrap();
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::Off,
            "{}",
            spec.class
        );
        step_unit(eq.as_mut(), &env, 60);
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::Off,
            "{}: event remains active while timer has time left",
            spec.class
        );
        step_unit(eq.as_mut(), &env, 60);
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::Heating,
            "{}: event expires after its duration",
            spec.class
        );

        let mut immediate = init_unit(&registry, spec.class, &cfg, &env);
        immediate
            .apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::GridEmergency,
                duration_s: Some(0.0),
            })
            .unwrap();
        assert_eq!(
            immediate.update_control(&env),
            OperatingMode::Heating,
            "{}: zero duration releases immediately to Normal",
            spec.class
        );
    }
}

#[test]
fn checkpoint_round_trip_preserves_event_band_configured_band_and_dr_timer() {
    let registry = EquipmentRegistry::new();

    for spec in THERMOSTAT_HVAC_CLASSES {
        let neutral_env = hvac_env_for(spec, 22.0);
        // Zone temperature inside the 3.0 C event band (turn-on 17.6 C / 26.4 C)
        // but outside the 1.5 C configured band (turn-on 18.8 C / 25.2 C).
        let band_test_env = hvac_env_for(spec, if spec.cooling_unit { 25.8 } else { 18.0 });
        let deep_env = hvac_env_for(spec, if spec.cooling_unit { 28.0 } else { 17.0 });
        let cfg = hvac_config(spec.class, HvacControllerMetadata::default());

        let mut continuous = init_unit(&registry, spec.class, &cfg, &neutral_env);
        let event_signals: Vec<ControlSignal> = if spec.cooling_unit {
            vec![ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(3.0),
            }]
        } else if spec.multi_zone {
            [1u16, 2]
                .into_iter()
                .map(|zone| ControlSignal::ZoneThermalSetpoint {
                    zone: hares_types::ZoneId(zone),
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(3.0),
                })
                .collect()
        } else {
            vec![ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: Some(3.0),
            }]
        };
        for event_signal in &event_signals {
            continuous
                .apply_control(event_signal)
                .unwrap_or_else(|err| panic!("{}: event band must apply: {err}", spec.class));
        }

        let controller_update = HvacControllerUpdate {
            smart_thermostat: Some(true),
            line_voltage_controller: Some(true),
            deadband_precision_c: Some(1.5),
            remote_dr_addressable: Some(spec.supports_remote_dr),
        };
        continuous
            .apply_hvac_controller(controller_update)
            .unwrap_or_else(|err| {
                panic!(
                    "{}: controller update during event failed: {err}",
                    spec.class
                )
            });

        if spec.supports_remote_dr {
            continuous
                .apply_control(&ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: Some(120.0),
                })
                .unwrap();
        }
        if spec.simple_heating_dr_timer {
            assert_eq!(
                continuous.update_control(&neutral_env),
                OperatingMode::Off,
                "{}",
                spec.class
            );
            step_unit(continuous.as_mut(), &neutral_env, 30);
        }

        let saved = continuous.save_state().unwrap();

        let mut restored = init_unit(&registry, spec.class, &cfg, &neutral_env);
        restored.load_state(&saved).unwrap();
        assert_eq!(
            restored.hvac_controller(),
            continuous.hvac_controller(),
            "{}: controller metadata and configured band must round-trip",
            spec.class
        );
        assert_eq!(
            restored.hvac_controller().unwrap().deadband_precision_c(),
            1.5,
            "{}: configured band stays distinct from the active 3.0 C event band",
            spec.class
        );
        assert_eq!(restored.save_state().unwrap(), saved, "{}", spec.class);

        // Event band stays active across restore until thermal_release(),
        // after which the 1.5 C configured baseline takes effect.
        let mut event_band_restore = init_unit(&registry, spec.class, &cfg, &neutral_env);
        event_band_restore.load_state(&saved).unwrap();
        if spec.supports_remote_dr {
            event_band_restore
                .apply_control(&ControlSignal::DemandResponse {
                    level: DRLevel::Normal,
                    duration_s: None,
                })
                .unwrap();
        }
        let is_calling = |mode: OperatingMode| {
            if spec.cooling_unit {
                mode == OperatingMode::Cooling
            } else {
                matches!(
                    mode,
                    OperatingMode::Heating
                        | OperatingMode::HeatingHP
                        | OperatingMode::HeatingER
                        | OperatingMode::HeatingHPAndER
                )
            }
        };
        let mode_under_event = event_band_restore.update_control(&band_test_env);
        assert!(
            !is_calling(mode_under_event),
            "{}: checkpointed 3.0 C event band stays in force until release (got {mode_under_event:?})",
            spec.class
        );
        let releases: Vec<ControlSignal> = if spec.multi_zone {
            [1u16, 2]
                .into_iter()
                .map(|zone| ControlSignal::ZoneThermalSetpoint {
                    zone: hares_types::ZoneId(zone),
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .collect()
        } else {
            vec![ControlSignal::thermal_release()]
        };
        for release in &releases {
            event_band_restore.apply_control(release).unwrap();
        }
        let mode_after_release = event_band_restore.update_control(&band_test_env);
        assert!(
            is_calling(mode_after_release),
            "{}: thermal release restores the checkpointed 1.5 C configured band (got {mode_after_release:?})",
            spec.class
        );

        if spec.simple_heating_dr_timer {
            // Checkpointed finite DR timer continues counting down and expires.
            let mut timer_restore = init_unit(&registry, spec.class, &cfg, &neutral_env);
            timer_restore.load_state(&saved).unwrap();
            assert_eq!(
                timer_restore.update_control(&band_test_env),
                OperatingMode::Off,
                "{}: checkpointed DR event stays active before timer expires",
                spec.class
            );
            step_unit(timer_restore.as_mut(), &band_test_env, 90);
            assert_eq!(
                timer_restore.update_control(&deep_env),
                OperatingMode::Heating,
                "{}: checkpointed DR timer expires after remaining 90 s",
                spec.class
            );
        }
    }
}

#[test]
fn thermostat_hvac_classes_capture_and_apply_hvac_continuity_immediately() {
    let registry = EquipmentRegistry::new();
    let signal = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(20.0),
        cooling_setpoint_c: Some(26.0),
        deadband_c: Some(1.0),
    };
    for spec in THERMOSTAT_HVAC_CLASSES {
        let env = hvac_env_for(spec, if spec.cooling_unit { 27.0 } else { 18.0 });
        let cfg = hvac_config(spec.class, HvacControllerMetadata::default());
        let mut donor = init_unit(&registry, spec.class, &cfg, &env);
        if !spec.live_continuity {
            assert!(
                donor.capture_continuity_state().is_none(),
                "{}: v1 live replace fails closed, so no continuity state is captured",
                spec.class
            );
            continue;
        }
        donor
            .apply_control(&signal)
            .unwrap_or_else(|err| panic!("{}: donor setpoint signal rejected: {err}", spec.class));
        let donor_setpoints = donor
            .thermostat_setpoint_state()
            .expect("every thermostat HVAC class reports its setpoint state");

        let state = donor.capture_continuity_state().unwrap_or_else(|| {
            panic!(
                "{}: thermostat HVAC class must capture continuity",
                spec.class
            )
        });

        let mut replacement = init_unit(&registry, spec.class, &cfg, &env);
        replacement.update_control(&env);
        step_unit(replacement.as_mut(), &env, 900);
        replacement
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| {
                panic!(
                    "{}: compatible HVAC continuity must apply: {err}",
                    spec.class
                )
            });
        assert_eq!(
            replacement.core_output().state.operating_mode,
            Some(OperatingMode::Off),
            "{}: a previously running replacement publishes the reset immediate mode",
            spec.class
        );
        hares_types::validate_core_contract(
            replacement.descriptor(),
            replacement.core_output(),
            &mut Vec::new(),
        )
        .unwrap_or_else(|err| {
            panic!(
                "{}: reset immediate core output violates its contract: {err}",
                spec.class
            )
        });
        assert_eq!(
            replacement.thermostat_setpoint_state(),
            Some(donor_setpoints),
            "{}: setpoints and event band transfer",
            spec.class
        );
        let mut fresh_replacement = init_unit(&registry, spec.class, &cfg, &env);
        fresh_replacement
            .apply_continuity_state(&state)
            .expect("continuity also applies to a freshly initialized replacement");
        hares_types::validate_core_contract(
            fresh_replacement.descriptor(),
            fresh_replacement.core_output(),
            &mut Vec::new(),
        )
        .unwrap_or_else(|err| {
            panic!(
                "{}: fresh replacement's reset core output violates its contract: {err}",
                spec.class
            )
        });
        for (key, value) in replacement.telemetry().iter() {
            assert!(
                value.is_finite(),
                "{}: immediate continuity telemetry {key} must be finite, got {value}",
                spec.class
            );
        }
        let expected_setpoint_c = if spec.cooling_unit {
            donor_setpoints.effective_cooling_c()
        } else {
            donor_setpoints.effective_heating_c()
        };
        assert_eq!(
            replacement.core_output().state.setpoint_c,
            expected_setpoint_c,
            "{}: reset immediate core output carries the transferred active setpoint",
            spec.class
        );
        for (key, expected) in [
            (tk::OPERATING_MODE, OperatingMode::Off.as_code()),
            (tk::DUTY_CYCLE, 0.0),
            (tk::PART_LOAD_FACTOR, 1.0),
            (tk::TIME_AT_CURRENT_SPEED_S, 0.0),
            (tk::STARTUP_MULTIPLIER, 1.0),
            (tk::TIME_SINCE_START_MIN, 0.0),
            (tk::MODE_DURATION_S, 0.0),
            (tk::ELECTRIC_KW, 0.0),
        ] {
            if let Some(actual) = replacement.telemetry().get(key) {
                assert_eq!(
                    actual, expected,
                    "{}: immediate continuity telemetry {key} must publish its reset baseline",
                    spec.class
                );
            }
        }

        let foreign = hares_equipment::EquipmentContinuityState::WaterHeater(
            hares_equipment::WaterHeaterContinuityState {
                mean_tank_temp_c: 50.0,
                draw_source_state: None,
                mains_source_state: None,
                appliance_draw_source_state: None,
            },
        );
        let err = replacement
            .apply_continuity_state(&foreign)
            .expect_err("a water-heater state cannot apply to an HVAC unit");
        assert!(
            err.to_string().contains("water heater")
                && err.to_string().contains("does not support"),
            "{}: cross-domain rejection names the domain: {err}",
            spec.class
        );
    }
}

#[test]
fn preserved_hvac_reused_candidate_resets_sticky_mode_override() {
    let registry = EquipmentRegistry::new();
    let mut failures = Vec::new();
    for (class, cooling_unit) in [
        ("Electric Furnace", false),
        ("Electric Baseboard", false),
        ("Electric Boiler", false),
        ("Air Conditioner", true),
        ("ASHP Heater", false),
    ] {
        let env = hvac_env(if cooling_unit { 29.0 } else { 15.0 }, cooling_unit);
        let cfg = hvac_config(class, HvacControllerMetadata::default());

        let mut donor = init_unit(&registry, class, &cfg, &env);
        donor.update_control(&env);
        step_unit(donor.as_mut(), &env, 60);
        let state = donor
            .capture_continuity_state()
            .unwrap_or_else(|| panic!("{class}: donor must capture continuity"));

        let mut fresh = init_unit(&registry, class, &cfg, &env);
        fresh
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: fresh preserve failed: {err}"));
        fresh.update_control(&env);
        let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
        fresh
            .step(&env, Duration::from_secs(60), &mut fresh_ports)
            .unwrap_or_else(|err| panic!("{class}: fresh step failed: {err}"));
        let fresh_gain = fresh_ports.thermal[0].sensible_gain_w.abs();
        assert!(
            fresh_gain > 100.0,
            "{class}: precondition: fresh Preserve replacement must deliver thermal output, got {fresh_gain} W"
        );

        let mut reused = init_unit(&registry, class, &cfg, &env);
        reused
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap_or_else(|err| panic!("{class}: mode override failed: {err}"));
        reused.update_control(&env);
        let mut prior_ports = PortSlots::from_declarations(reused.ports());
        reused
            .step(&env, Duration::from_secs(60), &mut prior_ports)
            .unwrap_or_else(|err| panic!("{class}: prior step failed: {err}"));
        assert_eq!(
            prior_ports.thermal[0].sensible_gain_w, 0.0,
            "{class}: precondition: sticky ModeOverride::Off holds prior run off"
        );

        reused
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: reused preserve failed: {err}"));
        reused.update_control(&env);
        let mut reused_ports = PortSlots::from_declarations(reused.ports());
        reused
            .step(&env, Duration::from_secs(60), &mut reused_ports)
            .unwrap_or_else(|err| panic!("{class}: reused step failed: {err}"));
        let reused_gain = reused_ports.thermal[0].sensible_gain_w.abs();
        if reused_gain <= 100.0 {
            failures.push(format!("{class}: delivered {reused_gain} W"));
        }
    }
    assert!(
        failures.is_empty(),
        "preserved replacements must clear sticky ModeOverride::Off from prior run: {}",
        failures.join("; ")
    );
}

#[test]
fn preserved_hvac_keeps_static_provenance_telemetry_across_reuse() {
    let registry = EquipmentRegistry::new();
    let heat_pump_keys: &[&str] = &[
        tk::HP_LOCKOUT_TEMP_C,
        tk::ER_LOCKOUT_TEMP_C,
        tk::ER_SETPOINT_OFFSET_C,
        tk::ER_HARD_LOCKOUT_TIME_S,
        tk::ER_SOFT_LOCKOUT_TIME_S,
        tk::BACKUP_CAPACITY_W,
        tk::BACKUP_EIR,
        tk::MIN_COMPRESSOR_FRACTION,
        tk::BIQUADRATIC_CURVE_SOURCE,
    ];
    let cases: &[(&str, &[&str])] = &[
        ("Gas Boiler", &[tk::BOILER_CP_USED_J_KG_K]),
        ("Electric Boiler", &[tk::BOILER_CP_USED_J_KG_K]),
        ("Electric Furnace", &[tk::SUPPLY_AIR_TEMP_C]),
        ("Gas Furnace", &[tk::SUPPLY_AIR_TEMP_C]),
        ("ASHP Heater", heat_pump_keys),
        ("MSHP Heater", heat_pump_keys),
    ];
    for &(class, static_keys) in cases {
        let env = hvac_env(15.0, false);
        let cfg = hvac_config(class, HvacControllerMetadata::default());
        let donor = init_unit(&registry, class, &cfg, &env);
        let state = donor
            .capture_continuity_state()
            .unwrap_or_else(|| panic!("{class}: donor must capture continuity"));

        let mut reused = init_unit(&registry, class, &cfg, &env);
        reused
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap_or_else(|err| panic!("{class}: prior-run mode override failed: {err}"));
        reused.update_control(&env);
        step_unit(reused.as_mut(), &env, 60);
        let before: Vec<(&str, Option<f64>)> = static_keys
            .iter()
            .map(|&key| (key, reused.telemetry().get(key)))
            .collect();
        for &(key, value) in &before {
            assert!(
                value.is_some(),
                "{class}: precondition: static channel {key} must be registered"
            );
        }

        reused
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: reused preserve failed: {err}"));
        for &(key, value) in &before {
            assert_eq!(
                reused.telemetry().get(key),
                value,
                "{class}: static/provenance channel {key} must survive reused-candidate reset unchanged"
            );
        }
    }
}

#[cfg(feature = "observe")]
#[test]
fn preserved_hvac_keeps_cooler_static_diagnostics_across_reuse() {
    let registry = EquipmentRegistry::new();
    let class = "Air Conditioner";
    let env = hvac_env(29.0, true);
    let base_cfg = hvac_config(class, HvacControllerMetadata::default());
    let mut typed = base_cfg
        .typed::<hares_equipment::CentralAirConditionerConfig>()
        .expect("typed central air conditioner config");
    typed.stage_shrs = Some(vec![0.75]);
    let mut cfg = EquipmentConfig::from_typed(base_cfg.name.clone(), class.to_string(), typed)
        .expect("typed central air conditioner config");
    cfg.zone_map = base_cfg.zone_map;
    cfg.hvac_controller = base_cfg.hvac_controller;
    let donor = init_unit(&registry, class, &cfg, &env);
    let state = donor
        .capture_continuity_state()
        .unwrap_or_else(|| panic!("{class}: donor must capture continuity"));

    let mut reused = init_unit(&registry, class, &cfg, &env);
    reused.update_control(&env);
    step_unit(reused.as_mut(), &env, 60);
    let keys = [
        "rated_shr",
        "rated_latent_w",
        "cooler_shr_stage_0",
        "cooler_ao_stage_0",
    ];
    let before: Vec<(&str, Option<f64>)> = keys
        .iter()
        .map(|&key| (key, reused.telemetry().get(key)))
        .collect();
    for &(key, value) in &before {
        assert!(
            value.is_some(),
            "{class}: precondition: static observe channel {key} must be registered"
        );
    }

    reused
        .apply_continuity_state(&state)
        .expect("reused preserve applies");
    for &(key, value) in &before {
        assert_eq!(
            reused.telemetry().get(key),
            value,
            "{class}: static observe channel {key} must survive reused-candidate reset unchanged"
        );
    }
}

#[test]
fn preserved_hvac_reused_candidate_resets_controls_dr_and_telemetry() {
    let registry = EquipmentRegistry::new();
    for (class, cooling_unit) in [("Air Conditioner", true), ("ASHP Heater", false)] {
        let env = hvac_env(if cooling_unit { 29.0 } else { 15.0 }, cooling_unit);
        let cfg = hvac_config(class, HvacControllerMetadata::default());

        let mut donor = init_unit(&registry, class, &cfg, &env);
        donor.update_control(&env);
        step_unit(donor.as_mut(), &env, 60);
        assert!(
            donor.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0) > 0.0,
            "{class}: precondition: donor step publishes a live draw"
        );
        let state = donor
            .capture_continuity_state()
            .unwrap_or_else(|| panic!("{class}: donor must capture continuity"));

        let mut fresh = init_unit(&registry, class, &cfg, &env);
        fresh
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: fresh preserve failed: {err}"));
        fresh.update_control(&env);
        let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
        fresh
            .step(&env, Duration::from_secs(60), &mut fresh_ports)
            .unwrap_or_else(|err| panic!("{class}: fresh step failed: {err}"));
        let fresh_gain = fresh_ports.thermal[0].sensible_gain_w.abs();
        assert!(
            fresh_gain > 100.0,
            "{class}: precondition: fresh Preserve replacement delivers output, got {fresh_gain} W"
        );

        let mut reused = init_unit(&registry, class, &cfg, &env);
        for (label, signal) in [
            (
                "ModeOverride::Off",
                ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                },
            ),
            (
                "DutyCycle",
                ControlSignal::DutyCycle {
                    on_fraction: 0.2,
                    period_s: Some(600.0),
                    component: None,
                },
            ),
            (
                "PowerLimit",
                ControlSignal::PowerLimit {
                    max_power_w: 10.0,
                    ramp_rate_w_per_s: None,
                },
            ),
            (
                "MaxCapacityFraction",
                ControlSignal::MaxCapacityFraction { fraction: 0.1 },
            ),
            (
                "DemandResponse",
                ControlSignal::DemandResponse {
                    level: DRLevel::Critical,
                    duration_s: None,
                },
            ),
        ] {
            reused
                .apply_control(&signal)
                .unwrap_or_else(|err| panic!("{class}: prior-run {label} failed: {err}"));
        }
        reused.update_control(&env);
        step_unit(reused.as_mut(), &env, 60);

        reused
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: reused preserve failed: {err}"));
        assert_eq!(
            reused.telemetry().get(tk::ELECTRIC_KW),
            Some(0.0),
            "{class}: stale electric draw must clear on reuse"
        );
        if cooling_unit {
            assert_eq!(
                reused.telemetry().get(tk::SENSIBLE_COOLING_W),
                Some(0.0),
                "{class}: stale sensible cooling must clear on reuse"
            );
            assert_eq!(
                reused.telemetry().get(tk::SHR),
                None,
                "{class}: a never-cooled reused candidate must not retain SHR"
            );
        } else {
            assert_eq!(
                reused.telemetry().get(tk::THERMAL_OUTPUT_W),
                Some(0.0),
                "{class}: stale thermal output must clear on reuse"
            );
        }
        assert_eq!(
            reused.telemetry().get(tk::COP),
            Some(0.0),
            "{class}: stale COP must clear on reuse"
        );
        assert_eq!(
            reused.telemetry().get(tk::MAX_CAPACITY_FRACTION),
            Some(1.0),
            "{class}: capacity-fraction cap must reset to its fresh baseline"
        );

        reused.update_control(&env);
        let mut reused_ports = PortSlots::from_declarations(reused.ports());
        reused
            .step(&env, Duration::from_secs(60), &mut reused_ports)
            .unwrap_or_else(|err| panic!("{class}: reused step failed: {err}"));
        let reused_gain = reused_ports.thermal[0].sensible_gain_w.abs();
        assert!(
            reused_gain > fresh_gain * 0.5,
            "{class}: reused candidate delivered {reused_gain} W after reset vs fresh {fresh_gain} W"
        );
    }
}

#[test]
fn preserved_hvac_reused_candidate_clears_prior_runtime_setpoint_and_deadband() {
    let registry = EquipmentRegistry::new();
    let class = "Electric Furnace";
    let cfg = hvac_config(class, HvacControllerMetadata::default());
    // Donor has its configured heating setpoint (21.0 C, hysteresis 1.0 C) and
    // no runtime override. At 20.2 C zone temp, a fresh unit heats because
    // 20.2 < 21.0 - 0.5, whereas a stale 3.0 C event deadband suppresses heat
    // because 20.2 > 21.0 - 1.5.
    let env = hvac_env(20.2, false);

    let donor = init_unit(&registry, class, &cfg, &env);
    let donor_sp = donor
        .thermostat_setpoint_state()
        .expect("furnace exposes thermostat setpoints");
    let donor_heating_c = donor_sp
        .effective_heating_c()
        .expect("furnace exposes effective heating setpoint");
    let state = donor
        .capture_continuity_state()
        .expect("donor captures continuity");

    // Pick a zone temperature strictly between the fresh heating turn-on
    // threshold (heating - configured_band) and the stale event-deadband
    // threshold (heating - stale_band) so a surviving stale event deadband
    // behaviourally suppresses transferred heat.
    let stale_band_c = 3.0;
    let probe_temp_c = donor_heating_c - 1.5;
    let probe_env = hvac_env(probe_temp_c, false);

    let mut fresh = init_unit(&registry, class, &cfg, &probe_env);
    fresh
        .apply_continuity_state(&state)
        .expect("fresh preserve applies");
    fresh.update_control(&probe_env);
    let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
    fresh
        .step(&probe_env, Duration::from_secs(60), &mut fresh_ports)
        .expect("fresh step");
    let fresh_gain = fresh_ports.thermal[0].sensible_gain_w;
    assert!(
        fresh_gain > 100.0,
        "precondition: fresh furnace must heat at {probe_temp_c} C vs {donor_heating_c} C setpoint, got {fresh_gain} W"
    );

    // Reused candidate previously held a runtime setpoint override that pushed
    // its unserved cooling axis and latched a 3.0 C event deadband.
    let mut reused = init_unit(&registry, class, &cfg, &probe_env);
    reused
        .apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(donor_heating_c + 4.0),
            cooling_setpoint_c: None,
            deadband_c: Some(stale_band_c),
        })
        .expect("prior runtime setpoint override");
    reused.update_control(&probe_env);
    step_unit(reused.as_mut(), &probe_env, 60);

    reused
        .apply_continuity_state(&state)
        .expect("reused preserve must succeed cleanly");
    assert_eq!(
        reused.telemetry().get(tk::RUNTIME_COOLING_SETPOINT_C),
        Some(0.0),
        "reused single-axis candidate must not carry a prior-life unserved cooling runtime setpoint"
    );
    assert_eq!(
        reused.thermostat_setpoint_state(),
        fresh.thermostat_setpoint_state(),
        "reused candidate thermostat state must match fresh candidate after preserve"
    );

    reused.update_control(&probe_env);
    let mut reused_ports = PortSlots::from_declarations(reused.ports());
    reused
        .step(&probe_env, Duration::from_secs(60), &mut reused_ports)
        .expect("reused step");
    let reused_gain = reused_ports.thermal[0].sensible_gain_w;
    assert!(
        reused_gain > 100.0,
        "reused candidate must deliver transferred heat ({fresh_gain} W) instead of suppressing it under a stale {stale_band_c} C deadband; got {reused_gain} W"
    );

    // Second unserved-axis case: a reused candidate whose prior runtime
    // cooling override sat below the donor's heating setpoint must not reject
    // the swap or retain that override.
    let mut reused_low_cool = init_unit(&registry, class, &cfg, &probe_env);
    reused_low_cool
        .apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(15.0),
            cooling_setpoint_c: Some(18.0),
            deadband_c: Some(2.5),
        })
        .expect("prior low cooling override");
    reused_low_cool
        .apply_continuity_state(&state)
        .expect("stale unserved-axis cooling override must not reject a valid preserve swap");
    assert_eq!(
        reused_low_cool
            .telemetry()
            .get(tk::RUNTIME_COOLING_SETPOINT_C),
        Some(0.0),
        "stale unserved-axis cooling runtime override must be cleared"
    );

    // The shared runtime merge must clear stale overrides and event deadbands
    // on both axes of a dual-axis candidate and on a cooling-axis candidate.
    for (class, cooling_probe) in [
        ("Ideal HVAC", false),
        ("Ideal HVAC", true),
        ("Air Conditioner", true),
    ] {
        let cfg = hvac_config(class, HvacControllerMetadata::default());
        let neutral_env = hvac_env(if cooling_probe { 24.0 } else { 20.0 }, cooling_probe);
        let donor = init_unit(&registry, class, &cfg, &neutral_env);
        let donor_sp = donor
            .thermostat_setpoint_state()
            .unwrap_or_else(|| panic!("{class}: exposes thermostat setpoints"));
        let donor_heating_c = donor_sp.effective_heating_c().unwrap_or(20.0);
        let donor_cooling_c = donor_sp.effective_cooling_c().unwrap_or(24.0);
        let axis_setpoint_c = if cooling_probe {
            donor_cooling_c
        } else {
            donor_heating_c
        };
        let state = donor
            .capture_continuity_state()
            .unwrap_or_else(|| panic!("{class}: donor captures continuity"));

        let stale_band_c = 3.0;
        let probe_temp_c = if cooling_probe {
            axis_setpoint_c + 1.6
        } else {
            axis_setpoint_c - 1.6
        };
        let probe_env = hvac_env(probe_temp_c, cooling_probe);

        let mut fresh = init_unit(&registry, class, &cfg, &probe_env);
        fresh
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: fresh preserve applies: {err}"));
        fresh.update_control(&probe_env);
        let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
        fresh
            .step(&probe_env, Duration::from_secs(60), &mut fresh_ports)
            .unwrap_or_else(|err| panic!("{class}: fresh probe step: {err}"));
        let fresh_gain = fresh_ports.thermal[0].sensible_gain_w;
        if cooling_probe {
            assert!(
                fresh_gain < -100.0,
                "{class}: precondition: fresh candidate must cool at {probe_temp_c} C vs {axis_setpoint_c} C setpoint, got {fresh_gain} W"
            );
        } else {
            assert!(
                fresh_gain > 100.0,
                "{class}: precondition: fresh candidate must heat at {probe_temp_c} C vs {axis_setpoint_c} C setpoint, got {fresh_gain} W"
            );
        }

        let mut reused = init_unit(&registry, class, &cfg, &probe_env);
        reused
            .apply_control(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(donor_heating_c + 4.0),
                cooling_setpoint_c: Some(donor_cooling_c + 4.0),
                deadband_c: Some(stale_band_c),
            })
            .unwrap_or_else(|err| panic!("{class}: prior runtime setpoint override: {err}"));
        reused.update_control(&probe_env);
        step_unit(reused.as_mut(), &probe_env, 60);

        reused
            .apply_continuity_state(&state)
            .unwrap_or_else(|err| panic!("{class}: reused preserve must succeed: {err}"));
        for key in [
            tk::RUNTIME_HEATING_SETPOINT_C,
            tk::RUNTIME_COOLING_SETPOINT_C,
        ] {
            assert_eq!(
                reused.telemetry().get(key),
                Some(0.0),
                "{class}: stale runtime override telemetry {key} must clear on preserve"
            );
        }
        assert_eq!(
            reused.thermostat_setpoint_state(),
            fresh.thermostat_setpoint_state(),
            "{class}: reused candidate thermostat state must match fresh candidate after preserve"
        );

        reused.update_control(&probe_env);
        let mut reused_ports = PortSlots::from_declarations(reused.ports());
        reused
            .step(&probe_env, Duration::from_secs(60), &mut reused_ports)
            .unwrap_or_else(|err| panic!("{class}: reused probe step: {err}"));
        let reused_gain = reused_ports.thermal[0].sensible_gain_w;
        if cooling_probe {
            assert!(
                reused_gain < -100.0,
                "{class}: reused candidate must cool instead of suppressing under a stale {stale_band_c} C deadband; got {reused_gain} W"
            );
        } else {
            assert!(
                reused_gain > 100.0,
                "{class}: reused candidate must heat instead of suppressing under a stale {stale_band_c} C deadband; got {reused_gain} W"
            );
        }
    }
}
