//! The sequential-allocation equipment contract.
//!
//! Every built-in HVAC class reports the load fraction and HPXML sequence rank
//! it was configured with, and the transient sequential-allocation mode forces
//! ideal-capacity control at a fine timestep so a multi-system group has one
//! timestep-invariant contract. The mode is never checkpointed: equipment
//! restore clears it, and the dwelling re-applies it at roster freeze and
//! after a checkpoint restore.

mod common;

use std::time::Duration;

use common::hvac::{env_with_timestep, ideal_hvac_config};
use hares_equipment::hvac::baseboard::ElectricBaseboard;
use hares_equipment::hvac::boiler::{ElectricBoiler, GasBoiler};
use hares_equipment::hvac::furnace::{ElectricFurnace, GasFurnace};
use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
use hares_equipment::{ConfigPayload, Equipment, EquipmentConfig, EquipmentRegistry};
use hares_types::{
    ControlSignal, FluidAccumulator, FluidType, HumidityAccumulator, LoopId, OperatingMode,
    PortSlots, ThermalAccumulator, ZoneId, ZoneMap,
};

/// Every built-in class whose `Equipment` implementation carries the
/// sequential-allocation hooks, with the fine-step environment that gives the
/// unit a thermostat call (the cooling classes need a warm zone, the heating
/// classes a cold one).
const HVAC_CLASSES: &[(&str, f64, f64)] = &[
    ("Air Conditioner", 30.0, 35.0),
    ("Room AC", 30.0, 35.0),
    ("ASHP Cooler", 30.0, 35.0),
    ("MSHP Cooler", 30.0, 35.0),
    ("GSHP Cooler", 30.0, 35.0),
    ("WSHP Cooler", 30.0, 35.0),
    ("ASHP Heater", 18.0, 8.0),
    ("MSHP Heater", 18.0, 8.0),
    ("GSHP Heater", 18.0, 8.0),
    ("WSHP Heater", 18.0, 8.0),
    ("Electric Furnace", 18.0, 8.0),
    ("Gas Furnace", 18.0, 8.0),
    ("Electric Boiler", 18.0, 8.0),
    ("Gas Boiler", 18.0, 8.0),
    ("Electric Baseboard", 18.0, 8.0),
    ("Ideal HVAC", 18.0, 8.0),
];

/// The class's sample config with the dwelling's conditioned-zone map and the
/// sequence rank this test assigns.
fn config_with_rank(class: &str, rank: Option<u32>) -> EquipmentConfig {
    let mut cfg = hares_equipment::sample_config::sample_config_for_class(class)
        .unwrap_or_else(|| panic!("no sample config for {class}"));
    let mut zone_map = ZoneMap::new();
    zone_map
        .insert(hares_types::ZoneRecord::new(
            ZoneId(1),
            "conditioned",
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ))
        .expect("unique zone record");
    cfg.zone_map = Some(zone_map);
    cfg.hvac_sequence_rank = rank;
    cfg
}

/// A fine-step environment with the class's call temperature and a
/// non-locking outdoor temperature.
fn env_for_class(zone_temp_c: f64, outdoor_temp_c: f64) -> hares_types::EnvironmentState {
    let mut env = env_with_timestep(zone_temp_c, 60);
    env.weather.outdoor_temp_c = outdoor_temp_c;
    env
}

/// The class's sample config with a non-default declared load fraction,
/// written into the typed payload the way the HPXML resolver would leave it.
fn config_with_fraction(class: &str, fraction: f64) -> EquipmentConfig {
    let mut cfg = config_with_rank(class, None);
    let ConfigPayload::Typed { data, .. } = &mut cfg.payload else {
        panic!("{class} sample config must carry a typed payload");
    };
    let key = if class == "Ideal HVAC" || class.ends_with("Heater") {
        "fraction_heating_load_served"
    } else if class.ends_with("Cooler") {
        "fraction_cooling_load_served"
    } else {
        "fraction_load_served"
    };
    data[key] = fraction.into();
    cfg
}

/// Every built-in HVAC class carries its configured HPXML sequence rank, and
/// `None` for programmatic equipment.
#[test]
fn every_hvac_class_reports_its_sequence_rank() {
    let registry = EquipmentRegistry::new();
    for &(class, _, _) in HVAC_CLASSES {
        for rank in [Some(0u32), Some(3), None] {
            let cfg = config_with_rank(class, rank);
            let mut eq = registry
                .create(class, cfg.clone())
                .unwrap_or_else(|err| panic!("{class} builds: {err}"));
            let env = env_for_class(20.0, 8.0);
            eq.init(&cfg, &env)
                .unwrap_or_else(|err| panic!("{class} init: {err}"));
            assert_eq!(
                eq.hvac_sequence_rank(),
                rank,
                "{class} must report the configured sequence rank"
            );
        }
    }
}

/// Every built-in HVAC class reports a static load fraction; the sample
/// configs declare the full served fraction, and a configured partial fraction
/// is read back unchanged.
#[test]
fn every_hvac_class_reports_its_load_fraction() {
    let registry = EquipmentRegistry::new();
    for &(class, _, _) in HVAC_CLASSES {
        let cfg = config_with_rank(class, None);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        let env = env_for_class(20.0, 8.0);
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));
        assert_eq!(
            eq.hvac_load_fraction(),
            Some(1.0),
            "{class} must report the full default load fraction"
        );
    }

    // Every wrapper must forward the configured value, not merely the default.
    for &(class, zone_temp_c, outdoor_temp_c) in HVAC_CLASSES {
        let cfg = config_with_fraction(class, 0.4);
        let env = env_for_class(zone_temp_c, outdoor_temp_c);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds with a partial fraction: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init with a partial fraction: {err}"));
        assert_eq!(eq.hvac_load_fraction(), Some(0.4), "{class}");
    }
}

/// The sequential-allocation mode forces ideal-capacity control at a fine
/// timestep for every class, and a checkpoint restore clears it.
#[test]
fn sequential_mode_forces_ideal_control_at_a_fine_timestep_and_restore_clears_it() {
    let registry = EquipmentRegistry::new();
    for &(class, zone_temp_c, outdoor_temp_c) in HVAC_CLASSES {
        let cfg = config_with_rank(class, None);
        let env = env_for_class(zone_temp_c, outdoor_temp_c);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));

        // Record the unit's own baseline (mini-split coolers are variable-speed
        // and already ideal; a single-speed unit is not).
        eq.prepare_control(&env);
        let baseline_ideal = eq.ideal_target().is_some();
        let baseline_state = eq.save_state().unwrap();

        eq.set_sequential_allocation_mode(true);
        eq.prepare_control(&env);
        assert!(
            eq.ideal_target().is_some(),
            "{class}: sequential-allocation mode must force ideal capacity at dt = 60 s"
        );

        eq.set_sequential_allocation_mode(false);
        eq.prepare_control(&env);
        assert_eq!(
            eq.ideal_target().is_some(),
            baseline_ideal,
            "{class}: disabling sequential-allocation mode must restore the configured baseline"
        );

        eq.set_sequential_allocation_mode(true);
        let saved = eq.save_state().unwrap();
        assert_eq!(
            saved, baseline_state,
            "{class}: sequential-allocation mode must not alter checkpoint bytes"
        );
        eq.load_state(&saved).unwrap();
        eq.prepare_control(&env);
        assert_eq!(
            eq.ideal_target().is_some(),
            baseline_ideal,
            "{class}: a checkpoint restore must clear the transient sequential mode and \
             return the unit to its configured baseline"
        );
    }
}

/// The simple-heating classes refuse checkpoints written before the runtime
/// fraction transition, naming the rejected and expected schema versions.
#[test]
fn simple_heating_classes_refuse_previous_checkpoint_versions() {
    let registry = EquipmentRegistry::new();
    for (class, current) in [
        (
            "Electric Furnace",
            <ElectricFurnace as Equipment>::checkpoint_version(),
        ),
        (
            "Gas Furnace",
            <GasFurnace as Equipment>::checkpoint_version(),
        ),
        (
            "Electric Boiler",
            <ElectricBoiler as Equipment>::checkpoint_version(),
        ),
        ("Gas Boiler", <GasBoiler as Equipment>::checkpoint_version()),
        (
            "Electric Baseboard",
            <ElectricBaseboard as Equipment>::checkpoint_version(),
        ),
    ] {
        let cfg = config_with_rank(class, None);
        let env = env_for_class(18.0, 8.0);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));
        let mut blob = eq.save_state().unwrap();
        assert_eq!(
            u32::from_le_bytes(blob[..4].try_into().unwrap()),
            current,
            "{class} must save its current checkpoint version"
        );

        let previous = current - 1;
        blob[..4].copy_from_slice(&previous.to_le_bytes());
        let mut restored = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} rebuilds: {err}"));
        restored
            .init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} re-init: {err}"));
        let err = restored
            .load_state(&blob)
            .expect_err("a previous checkpoint version must be rejected");
        let message = err.to_string();
        assert!(
            message.contains(&format!("blob={previous}"))
                && message.contains(&format!("expected={current}")),
            "{class} must name both checkpoint versions: {message}"
        );
    }
}

/// Re-initializing simple heating keeps the unified ideal-control routing
/// while re-reading the configured sequence rank.
#[test]
fn init_keeps_simple_heating_on_unified_ideal_control() {
    let cfg = config_with_rank("Electric Baseboard", Some(2));
    let env = env_for_class(18.0, 8.0);
    let mut eq = EquipmentRegistry::new()
        .create("Electric Baseboard", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.set_sequential_allocation_mode(true);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        eq.ideal_target().is_some(),
        "re-init must keep simple heating on ideal control at every timestep"
    );
    assert_eq!(eq.hvac_sequence_rank(), Some(2));
}

/// A zero load fraction suppresses the unit's call, and the sequential
/// planner reads `0.0` rather than the default.
#[test]
fn zero_fraction_is_reported_and_suppresses_the_call() {
    let cfg = config_with_fraction("Air Conditioner", 0.0);
    let env = env_for_class(30.0, 35.0);
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    assert_eq!(eq.hvac_load_fraction(), Some(0.0));
    assert!(
        !eq.preview_hvac_call(&env),
        "a zero-fraction unit must not call"
    );
}

/// Every built-in class declares its configured control law through the
/// `hvac_load_to_setpoint` contract at a fine timestep: the real HVAC classes
/// always run load-to-setpoint, the generic `Ideal HVAC` follows its
/// configured mode, and sequential allocation forces it on and restores the
/// configured baseline after disable or checkpoint restore.
#[test]
fn every_hvac_class_reports_its_load_to_setpoint_contract() {
    let registry = EquipmentRegistry::new();
    for &(class, zone_temp_c, outdoor_temp_c) in HVAC_CLASSES {
        let cfg = config_with_rank(class, None);
        let env = env_for_class(zone_temp_c, outdoor_temp_c);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));
        let expected = if class == "Ideal HVAC" {
            Some(false)
        } else {
            Some(true)
        };
        assert_eq!(
            eq.hvac_load_to_setpoint(60),
            expected,
            "{class} must report its configured control law at 60 s"
        );
    }

    for (mode, expected) in [
        (IdealCapacityModeConfig::Auto, Some(false)),
        (IdealCapacityModeConfig::On, Some(true)),
        (IdealCapacityModeConfig::Off, Some(false)),
    ] {
        let cfg = ideal_hvac_config("ideal_contract", mode);
        let env = env_for_class(18.0, 8.0);
        let mut eq = registry
            .create("Ideal HVAC", cfg.clone())
            .expect("Ideal HVAC builds");
        eq.init(&cfg, &env).expect("Ideal HVAC init");
        assert_eq!(
            eq.hvac_load_to_setpoint(60),
            expected,
            "Ideal HVAC {mode:?} at 60 s"
        );
    }

    let cfg = ideal_hvac_config("ideal_sequential", IdealCapacityModeConfig::Auto);
    let env = env_for_class(18.0, 8.0);
    let mut eq = registry
        .create("Ideal HVAC", cfg.clone())
        .expect("Ideal HVAC builds");
    eq.init(&cfg, &env).expect("Ideal HVAC init");
    assert_eq!(eq.hvac_load_to_setpoint(60), Some(false));
    eq.set_sequential_allocation_mode(true);
    assert_eq!(eq.hvac_load_to_setpoint(60), Some(true));
    eq.set_sequential_allocation_mode(false);
    assert_eq!(
        eq.hvac_load_to_setpoint(60),
        Some(false),
        "disabling sequential allocation restores the configured mode"
    );
    eq.set_sequential_allocation_mode(true);
    let saved = eq.save_state().expect("checkpoint saves");
    eq.load_state(&saved).expect("checkpoint restores");
    assert_eq!(
        eq.hvac_load_to_setpoint(60),
        Some(false),
        "a checkpoint restore clears the transient sequential-allocation override"
    );
}

/// The ideal-HVAC sample config's `Auto` mode does not engage at a fine step
/// on its own, so the sequential-mode assertion above is meaningful.
#[test]
fn ideal_hvac_auto_mode_does_not_engage_at_a_fine_timestep() {
    let cfg = ideal_hvac_config("ideal_auto_fine", IdealCapacityModeConfig::Auto);
    let env = env_for_class(18.0, 8.0);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(eq.ideal_target().is_none());
    eq.set_sequential_allocation_mode(true);
    eq.prepare_control(&env);
    assert!(eq.ideal_target().is_some());
}

fn fresh_hvac_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        fluid: vec![FluidAccumulator::new(LoopId(1), FluidType::Water)],
        ..PortSlots::default()
    }
}

/// A zero-fraction sequential group member holds `Standby` and delivers
/// nothing across every built-in HVAC class, even when its thermostat
/// cold-starts calling and the production sequential leg arms `IdealCapacity`
/// (zero or non-zero) and runs `refresh_ideal_capacity_staging`.
#[test]
fn zero_fraction_sequential_member_delivers_nothing_after_staging_refresh() {
    let registry = EquipmentRegistry::new();
    let mut failures = Vec::new();
    for &(class, _, outdoor_temp_c) in HVAC_CLASSES {
        let is_cooling =
            class == "Air Conditioner" || class == "Room AC" || class.ends_with("Cooler");
        let call_zone_temp = if is_cooling { 32.0 } else { 8.0 };
        let nonzero_request = if is_cooling { -3_000.0 } else { 3_000.0 };

        for request in [0.0, nonzero_request] {
            let cfg = config_with_fraction(class, 0.0);
            let env = env_for_class(call_zone_temp, outdoor_temp_c);
            let mut eq = registry
                .create(class, cfg.clone())
                .unwrap_or_else(|err| panic!("{class} builds: {err}"));
            eq.init(&cfg, &env)
                .unwrap_or_else(|err| panic!("{class} init: {err}"));
            assert_eq!(eq.hvac_load_fraction(), Some(0.0), "{class}");

            eq.prepare_control(&env);
            eq.set_sequential_allocation_mode(true);
            eq.prepare_control(&env);
            assert_eq!(
                eq.update_control(&env),
                OperatingMode::Standby,
                "{class}: a zero-fraction unit must hold Standby"
            );

            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request,
                degraded: false,
            })
            .unwrap_or_else(|err| panic!("{class} apply IdealCapacity({request}): {err}"));
            eq.refresh_ideal_capacity_staging(&env);

            let mut ports = fresh_hvac_ports();
            eq.step(&env, Duration::from_secs(60), &mut ports)
                .unwrap_or_else(|err| panic!("{class} step: {err}"));

            let sensible = ports.thermal[0].sensible_gain_w;
            let latent = ports.thermal[0].latent_gain_w;
            let electric = ports.electrical.net_active_w();
            if sensible != 0.0 || latent != 0.0 || electric != 0.0 {
                failures.push(format!(
                    "{class} (request={request}): sensible={sensible} W, latent={latent} W, electric={electric} W"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "zero-fraction sequential members delivered output or drew power:\n{}",
        failures.join("\n")
    );
}

/// An explicit zero `IdealCapacity` request in sequential mode holds off
/// thermal delivery across every built-in HVAC class, even when the unit
/// declares a positive `space_fraction` and its thermostat committed an active
/// call in `update_control`.
#[test]
fn zero_ideal_capacity_request_holds_off_every_sequential_hvac_class() {
    let registry = EquipmentRegistry::new();
    let mut failures = Vec::new();
    for &(class, zone_temp_c, outdoor_temp_c) in HVAC_CLASSES {
        let cfg = config_with_fraction(class, 0.4);
        let env = env_for_class(zone_temp_c, outdoor_temp_c);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));

        eq.set_sequential_allocation_mode(true);
        eq.prepare_control(&env);
        let committed_mode = eq.update_control(&env);
        assert!(
            !matches!(committed_mode, OperatingMode::Off | OperatingMode::Standby),
            "{class}: setup requires an active thermostat call before the zero request, got {committed_mode:?}"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .unwrap_or_else(|err| panic!("{class} apply IdealCapacity(0.0): {err}"));
        eq.refresh_ideal_capacity_staging(&env);

        let mut ports = fresh_hvac_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap_or_else(|err| panic!("{class} step: {err}"));

        let sensible = ports.thermal[0].sensible_gain_w;
        let latent = ports.thermal[0].latent_gain_w;
        if sensible != 0.0 || latent != 0.0 {
            failures.push(format!(
                "{class}: sensible={sensible} W, latent={latent} W after IdealCapacity(0.0)"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "sequential members delivered thermal output on an explicit zero IdealCapacity request:\n{}",
        failures.join("\n")
    );
}

/// An explicit zero request is authoritative even for a direct equipment
/// caller that does not run the sequential pipeline's staging refresh. The
/// loop pump must follow the suppressed compressor rather than the mode that
/// the earlier thermostat pass committed.
#[test]
fn zero_ideal_capacity_request_stops_loop_pump_without_staging_refresh() {
    let registry = EquipmentRegistry::new();
    for class in ["GSHP Heater", "WSHP Heater"] {
        let cfg = config_with_fraction(class, 0.4);
        let env = env_for_class(18.0, 8.0);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|err| panic!("{class} builds: {err}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|err| panic!("{class} init: {err}"));
        eq.set_sequential_allocation_mode(true);
        eq.prepare_control(&env);
        assert!(
            matches!(
                eq.update_control(&env),
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            ),
            "{class}: setup requires a committed compressor call"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .unwrap_or_else(|err| panic!("{class} apply IdealCapacity(0.0): {err}"));
        let mut ports = fresh_hvac_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap_or_else(|err| panic!("{class} step: {err}"));

        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "{class}: a zero request must deliver no heat"
        );
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "{class}: a zero request must not leave the loop pump running"
        );
    }
}

/// A variable-speed `Air Conditioner` with a real multi-stage ladder and a
/// nonzero blower, so an ideal request actually selects a bracket and draws
/// fan power.
fn variable_speed_cooler_config() -> EquipmentConfig {
    let mut cfg = config_with_fraction("Air Conditioner", 0.4);
    let ConfigPayload::Typed { data, .. } = &mut cfg.payload else {
        panic!("Air Conditioner sample config must carry a typed payload");
    };
    data["speed_control_mode"] = "VariableSpeedIdeal".into();
    data["number_of_speeds"] = 4.into();
    data["stage_capacities_w"] = serde_json::json!([2_000.0, 4_000.0, 6_000.0, 8_000.0]);
    data["fan_power_w"] = 200.0.into();
    cfg
}

/// A positive (heating-sign) `IdealCapacity` request on a variable-speed
/// cooler must hold the coil off: it must neither select a bracket and draw
/// fan power for a coil that clamps to zero delivery, nor re-arm the unit
/// after `refresh_ideal_capacity_staging`. Checked both on a direct step and
/// after the staging refresh the sequential leg runs.
#[test]
fn variable_speed_cooler_holds_off_on_positive_ideal_capacity_request() {
    let registry = EquipmentRegistry::new();
    let cfg = variable_speed_cooler_config();
    let env = env_for_class(30.0, 35.0);
    let mut eq = registry
        .create("Air Conditioner", cfg.clone())
        .expect("Air Conditioner builds");
    eq.init(&cfg, &env).expect("Air Conditioner init");
    eq.set_sequential_allocation_mode(true);

    for refresh in [false, true] {
        eq.prepare_control(&env);
        assert_eq!(
            eq.update_control(&env),
            OperatingMode::Cooling,
            "refresh={refresh}: the setup requires a committed cooling call"
        );
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 3_000.0,
            degraded: false,
        })
        .expect("positive IdealCapacity applies");
        if refresh {
            eq.refresh_ideal_capacity_staging(&env);
        }

        let mut ports = fresh_hvac_ports();
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step");
        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "refresh={refresh}: a positive ideal request must deliver no sensible cooling"
        );
        assert_eq!(
            ports.thermal[0].latent_gain_w, 0.0,
            "refresh={refresh}: a positive ideal request must deliver no latent cooling"
        );
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "refresh={refresh}: a positive ideal request must draw no electric power"
        );
    }
}
