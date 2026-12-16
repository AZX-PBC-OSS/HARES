//! The sequential-allocation equipment contract.
//!
//! Every built-in HVAC class reports the load fraction and HPXML sequence rank
//! it was configured with, and the transient sequential-allocation mode forces
//! ideal-capacity control at a fine timestep so a multi-system group has one
//! timestep-invariant contract. The mode is never checkpointed: equipment
//! restore clears it, and the dwelling re-applies it at roster freeze and
//! after a checkpoint restore.

mod common;

use common::hvac::{env_with_timestep, ideal_hvac_config};
use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
use hares_equipment::{ConfigPayload, EquipmentConfig, EquipmentRegistry};
use hares_types::{ZoneId, ZoneMap, ZoneRole};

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
    zone_map.insert(ZoneRole::Indoor, ZoneId(1));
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
        ("Electric Furnace", 4),
        ("Gas Furnace", 4),
        ("Electric Boiler", 5),
        ("Gas Boiler", 5),
        ("Electric Baseboard", 3),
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

/// The ideal-HVAC mode toggle also survives a fresh `init` without a rank
/// leaking across: the mode is cleared on init and the rank re-read.
#[test]
fn init_clears_a_stale_sequential_mode() {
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
        eq.ideal_target().is_none(),
        "re-init must clear the transient sequential mode"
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
