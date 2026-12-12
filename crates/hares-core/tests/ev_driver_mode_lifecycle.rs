//! End-to-end behavior of the config-backed `EvDriverMode` at the dwelling
//! level: a `Manual` EV assembles actorless so external `ControlSignal`
//! commands own the vehicle, roster changes never resurrect a built-in
//! `EvDriver:<name>`, and checkpoint restores fail closed when the actor
//! roster changed between save and load.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use hares_core::Dwelling;
use hares_equipment::config::ConfigValue;
use hares_equipment::ev::Ev;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{Equipment, EquipmentConfig, EvConfig};
use hares_tariff::ElectricTariff;
use hares_types::telemetry_keys as tk;
use hares_types::{ControlSignal, EndUse, EvConnectionState, EvDriverMode};

/// The test EV pack (60 kWh).
const EV_CAPACITY_J: f64 = 60.0 * 3.6e6;
/// The test dwelling's 15-minute step.
const DT_S: u64 = 900;

fn write_dwelling_toml(path: &Path, duration_s: u64) {
    let content = format!(
        r#"building_id = 9401

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = {DT_S}
duration = {duration_s}
output_chunk_size = 1000
master_seed = 0
warmup = "disabled"
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#
    );
    fs::write(path, content).expect("write synthetic TOML");
}

/// A dwelling with a 1.5 kW base load and one EV named `EV` in `mode`.
fn dwelling_with_ev(tag: &str, duration_s: u64, mode: EvDriverMode, initial_soc: f64) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_dwelling_toml(&toml_path, duration_s);
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
    add_base_load(&mut dwelling);
    add_ev(&mut dwelling, "EV", mode, initial_soc);
    dwelling
}

fn add_base_load(dwelling: &mut Dwelling) {
    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 1500.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Lighting");
    eq.init(&config, &env).expect("init ScheduledLoad");
    dwelling.add_equipment(Box::new(eq)).expect("add base load");
}

fn add_ev(dwelling: &mut Dwelling, name: &str, mode: EvDriverMode, initial_soc: f64) {
    let payload = serde_json::json!({
        "capacity_j": EV_CAPACITY_J,
        "charging_level": "L2",
        "max_charging_power_w": 7200.0,
        "initial_soc": initial_soc,
        "battery_temp_c": 20.0,
        "heater_power_w": 0.0,
        "v2l_enabled": true,
        "v2l_soc_reserve": 0.2,
        "v2l_max_discharge_w": 3000.0,
        "driver_mode": mode,
    });
    let cfg: EvConfig = serde_json::from_value(payload).expect("minimal EvConfig");
    let config = EquipmentConfig::from_typed(name.to_string(), "EV".to_string(), cfg)
        .expect("typed EV config");
    let env = dwelling.latest_env().clone();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).expect("init EV");
    dwelling.add_equipment(Box::new(ev)).expect("add EV");
}

fn ev_channel(dwelling: &Dwelling, channel: &str) -> f64 {
    dwelling
        .latest_env()
        .equipment_telemetry
        .get("EV")
        .and_then(|t| t.get(channel))
        .unwrap_or_else(|| panic!("the EV publishes '{channel}'"))
}

fn power_setpoint(active_power_w: f64) -> ControlSignal {
    ControlSignal::PowerSetpoint {
        active_power_w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    }
}

/// Canonical serialized checkpoint bytes: `Value`'s ordered maps remove
/// `HashMap` iteration noise while preserving numeric distinctions such as
/// signed zero that `PartialEq` on the checkpoint structs would erase.
fn canonical_checkpoint_bytes(dwelling: &Dwelling) -> Vec<u8> {
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");
    let value = serde_json::to_value(checkpoint).expect("checkpoint converts to JSON");
    serde_json::to_vec(&value).expect("canonical checkpoint serializes")
}

/// A `Manual` EV with no user actors registers no actor at all, so no
/// built-in `EvDriver:<name>` can exist. The check is both the roster
/// count and the published actor-telemetry keys, so a driver that failed
/// to publish telemetry cannot hide.
fn assert_no_built_in_driver(dwelling: &Dwelling) {
    assert_eq!(
        dwelling.actor_count(),
        0,
        "a Manual EV must assemble with no built-in driver actor"
    );
    let actors: Vec<String> = dwelling
        .telemetry()
        .expect("telemetry")
        .actor_telemetry
        .keys()
        .cloned()
        .collect();
    assert!(
        actors.is_empty(),
        "no actor may be registered for a Manual EV, got {actors:?}"
    );
}

/// A 48-hour horizon (192 fifteen-minute steps, no warm-up) with one
/// `Manual` EV: the external controller owns every phase (idle hold,
/// charge, V2L discharge, mobility, away charging), roster changes never
/// resurrect a built-in driver, and no control signal is rejected.
#[test]
fn manual_ev_48h_lifecycle_is_externally_controlled_and_driver_free() {
    let mut dwelling = dwelling_with_ev("manual-ev-48h", 48 * 3600, EvDriverMode::Manual, 0.5);
    assert_no_built_in_driver(&dwelling);

    // Phase 1 (6 h): a commanded 0 W hold keeps the pack idle.
    dwelling
        .apply_control_validated("EV", power_setpoint(0.0), None)
        .expect("the idle hold is accepted");
    for _ in 0..24 {
        dwelling.step().expect("idle step");
        assert_eq!(
            ev_channel(&dwelling, tk::ACTIVE_POWER_KW),
            0.0,
            "the commanded idle hold must draw 0 W"
        );
    }

    // A tariff attach rebuilds the built-in actors with the new prices; a
    // Manual EV has no seed to rebuild.
    dwelling
        .set_tariff(ElectricTariff::default(), chrono_tz::Etc::UTC)
        .expect("the tariff attaches");
    assert_no_built_in_driver(&dwelling);

    // Phase 2 (6 h): charge at 2 kW.
    dwelling
        .apply_control_validated("EV", power_setpoint(2000.0), None)
        .expect("the charge command is accepted");
    for _ in 0..24 {
        dwelling.step().expect("charge step");
        let power = ev_channel(&dwelling, tk::ACTIVE_POWER_KW);
        assert!(
            (power - 2000.0).abs() < 1e-6,
            "the pack charges at the commanded 2000 W, got {power} W"
        );
    }

    // A built-in-actor rebuild (as set_tariff runs) must not attach a
    // driver to the Manual EV.
    dwelling
        .auto_register_actors()
        .expect("the built-in rebuild succeeds");
    assert_no_built_in_driver(&dwelling);

    // Phase 3 (1 h): V2L discharge at 3 kW.
    let soc_before_discharge = ev_channel(&dwelling, tk::SOC);
    dwelling
        .apply_control_validated("EV", power_setpoint(-3000.0), None)
        .expect("the V2L command is accepted");
    for _ in 0..4 {
        dwelling.step().expect("V2L step");
        let power = ev_channel(&dwelling, tk::ACTIVE_POWER_KW);
        assert!(
            (power + 3000.0).abs() < 1e-6,
            "the pack exports at the commanded 3000 W V2L, got {power} W"
        );
    }
    assert!(
        ev_channel(&dwelling, tk::SOC) < soc_before_discharge,
        "V2L must drain the pack"
    );

    // reseed re-derives every recorded seeded actor; a Manual EV has none.
    dwelling.reseed(7).expect("reseed");
    assert_no_built_in_driver(&dwelling);

    // Phase 4: disconnect and drive. The single commanded debit lands
    // exactly once (no built-in driver double-depletes the pack).
    dwelling
        .apply_control_validated(
            "EV",
            ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            },
            None,
        )
        .expect("the disconnect is accepted");
    let soc_before_drive = ev_channel(&dwelling, tk::SOC);
    // The debit divides by the pack's live usable capacity (rated × SOH ×
    // the reversible temperature derate), which the EV publishes.
    let usable_capacity_j = ev_channel(&dwelling, tk::CAPACITY_KWH);
    let drive_j = 0.1 * usable_capacity_j;
    dwelling
        .apply_control_validated("EV", ControlSignal::EvDrive { energy_j: drive_j }, None)
        .expect("the drive command is accepted while disconnected");
    dwelling.step().expect("drive step");
    let expected_soc = soc_before_drive - drive_j / usable_capacity_j;
    assert!(
        (ev_channel(&dwelling, tk::SOC) - expected_soc).abs() < 1e-9,
        "the drive must debit the pack exactly once: expected {expected_soc}, got {}",
        ev_channel(&dwelling, tk::SOC)
    );
    assert_eq!(
        ev_channel(&dwelling, tk::CONNECTION_STATE),
        2.0,
        "the EV is Disconnected"
    );

    // The Disconnected state persists without re-plugging.
    for _ in 0..8 {
        dwelling.step().expect("disconnected step");
        assert_eq!(
            ev_channel(&dwelling, tk::CONNECTION_STATE),
            2.0,
            "a disconnected Manual EV must stay disconnected"
        );
        assert_eq!(
            ev_channel(&dwelling, tk::ACTIVE_POWER_KW),
            0.0,
            "a disconnected EV draws 0 W"
        );
    }

    // Phase 5 (2 h): away charging completes cleanly.
    dwelling
        .apply_control_validated(
            "EV",
            ControlSignal::EvPlugIn {
                state: EvConnectionState::AwayPluggedIn,
            },
            None,
        )
        .expect("the away plug-in is accepted");
    dwelling
        .apply_control_validated("EV", ControlSignal::EvAwayCharge { power_w: 6600.0 }, None)
        .expect("the away charge is accepted");
    for _ in 0..8 {
        dwelling.step().expect("away step");
        let power = ev_channel(&dwelling, tk::AWAY_CHARGE_POWER_KW);
        assert!(
            (power - 6600.0).abs() < 1e-6,
            "the away charger delivers the commanded 6600 W, got {power} W"
        );
    }

    // Run the horizon out to its full 48 hours: the away session continues
    // with no built-in driver to interfere.
    dwelling.simulate().expect("the 48h horizon completes");
    assert_eq!(
        dwelling
            .save_checkpoint()
            .expect("the completed run checkpoints")
            .timestep_index,
        48 * 3600 / DT_S,
        "the lifecycle must execute all 192 steps, not stop after its scripted phases"
    );
    assert_eq!(
        dwelling.health().rejected_control_signals,
        0,
        "every manual control signal must be accepted"
    );
    assert_no_built_in_driver(&dwelling);
}

/// A checkpoint written by an `Auto` EV dwelling carries the built-in
/// driver's state; restoring it into a `Manual` dwelling (zero actors)
/// must fail closed with an actor-count mismatch instead of silently
/// discarding the driver state. The mirror (`Manual` checkpoint into an
/// `Auto` dwelling) fails the same way.
#[test]
fn checkpoint_restore_fails_closed_when_the_ev_driver_mode_changed() {
    let mut auto = dwelling_with_ev("cp-auto-to-manual", 8 * 3600, EvDriverMode::Auto, 0.5);
    auto.step().expect("auto step");
    let auto_checkpoint = auto.save_checkpoint().expect("save the Auto checkpoint");

    let mut manual = dwelling_with_ev("cp-manual-target", 8 * 3600, EvDriverMode::Manual, 0.5);
    let manual_before = canonical_checkpoint_bytes(&manual);
    let err = manual
        .load_checkpoint(auto_checkpoint)
        .expect_err("an Auto checkpoint must not restore into a Manual dwelling");
    let message = err.to_string();
    assert!(
        message.contains(
            "checkpoint actor count mismatch: checkpoint has 1 actor states, dwelling has 0 actors"
        ),
        "the rejection must report both actor counts, got: {message}"
    );
    assert_eq!(
        canonical_checkpoint_bytes(&manual),
        manual_before,
        "an Auto -> Manual rejection must leave the target unchanged"
    );

    let mut manual_src = dwelling_with_ev("cp-manual-src", 8 * 3600, EvDriverMode::Manual, 0.5);
    manual_src.step().expect("manual step");
    let manual_checkpoint = manual_src
        .save_checkpoint()
        .expect("save the Manual checkpoint");

    let mut auto_target = dwelling_with_ev("cp-auto-target", 8 * 3600, EvDriverMode::Auto, 0.5);
    let auto_before = canonical_checkpoint_bytes(&auto_target);
    let err = auto_target
        .load_checkpoint(manual_checkpoint)
        .expect_err("a Manual checkpoint must not restore into an Auto dwelling");
    let message = err.to_string();
    assert!(
        message.contains(
            "checkpoint actor count mismatch: checkpoint has 0 actor states, dwelling has 1 actors"
        ),
        "the rejection must report both actor counts, got: {message}"
    );
    assert_eq!(
        canonical_checkpoint_bytes(&auto_target),
        auto_before,
        "a Manual -> Auto rejection must leave the target unchanged"
    );
}

/// A `Manual -> Manual` checkpoint restore continues the written run
/// bitwise: a dwelling resumed at step 6 reaches step 12 with exactly the
/// checkpoint a continuous run holds at step 12.
#[test]
fn manual_ev_checkpoint_round_trips_bitwise() {
    let mut continuous =
        dwelling_with_ev("cp-manual-continuous", 8 * 3600, EvDriverMode::Manual, 0.5);
    for _ in 0..12 {
        continuous.step().expect("continuous step");
    }

    let mut interrupted =
        dwelling_with_ev("cp-manual-interrupted", 8 * 3600, EvDriverMode::Manual, 0.5);
    for _ in 0..6 {
        interrupted.step().expect("pre-checkpoint step");
    }
    let checkpoint = interrupted.save_checkpoint().expect("save checkpoint");

    let mut resumed = dwelling_with_ev("cp-manual-resumed", 8 * 3600, EvDriverMode::Manual, 0.5);
    resumed
        .load_checkpoint(checkpoint)
        .expect("a Manual -> Manual restore is in contract");
    for _ in 0..6 {
        resumed.step().expect("post-restore step");
    }

    assert_eq!(
        canonical_checkpoint_bytes(&resumed),
        canonical_checkpoint_bytes(&continuous),
        "a Manual -> Manual restore must continue the written run bitwise"
    );
}
