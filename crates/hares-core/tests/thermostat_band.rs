//! The thermostat band a `ThermalSetpoint` carries, at dwelling level: a
//! band below a thermostat's resolution never reaches the equipment, and a
//! band set by a named signal for an event is part of the resumable state
//! until the release restores the configured one.

use std::path::PathBuf;

use hares_core::Dwelling;
use hares_types::{ControlSignal, EndUse};

const STEPS_BEFORE_CHECKPOINT: usize = 30;
const STEPS_AFTER_CHECKPOINT: usize = 240;

fn s54_dwelling() -> Dwelling {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/bestest/s54_heat_pump.toml");
    Dwelling::from_toml_config_with_reports(&path, Some(Vec::new())).expect("build s54 dwelling")
}

/// One synthetic dwelling whose only conditioning unit is a dual-bound Ideal
/// HVAC over a constant outdoor temperature.
fn ideal_hvac_dwelling(
    outdoor_c: f64,
    heating_c: f64,
    cooling_c: f64,
    gains_w: f64,
) -> (tempfile::TempDir, Dwelling, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let gains = if gains_w > 0.0 {
        format!(
            "internal_gains_w = {gains_w}\ninternal_gains_constant = true\n\
             internal_gains_sensible_fraction = 1.0\n"
        )
    } else {
        String::new()
    };
    let body = format!(
        r#"building_id = 1

{gains}[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 3600
duration = 7200
warmup = "disabled"
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHvac"

[setpoints]
heating_c = {heating_c}
cooling_c = {cooling_c}

[weather]
outdoor_temp_c = {outdoor_c}
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
clear_sky_solar = false

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#
    );
    let path = dir.path().join("ideal_band.toml");
    std::fs::write(&path, body).expect("the TOML writes");
    let dwelling = Dwelling::from_toml_config(&path).expect("the ideal dwelling builds");
    let name = dwelling.equipment()[0].descriptor().name.clone();
    (dir, dwelling, name)
}

/// A zone inside its comfort band whose uncontrolled step would cross the
/// cooling bound is cooled to that bound instead of free-floating past it.
#[test]
fn ideal_hvac_cools_a_mid_band_step_crossing_the_cooling_bound() {
    let (_dir, mut dwelling, name) = ideal_hvac_dwelling(35.0, 20.0, 27.0, 3_000.0);
    dwelling
        .apply_control_validated(
            &name,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(15.0),
                cooling_setpoint_c: Some(28.0),
                deadband_c: None,
            },
            Some(hares_control::PriorityTier::Schedule),
        )
        .expect("the setpoint override queues");
    let step = dwelling.step().expect("the hot step runs");
    let zone_c = step.zone_temperatures_c[0].1;
    assert!(
        step.hvac_cooling_w > 100.0,
        "mid-band cooling crossing must deliver cooling, got {} W at {zone_c} C",
        step.hvac_cooling_w
    );
    assert!(
        (zone_c - 28.0).abs() < 0.05,
        "the cooled zone must land on the cooling bound 28 C, got {zone_c} C"
    );
}

/// Removing and re-adding a spec-backed dual-bound Ideal HVAC leaves it
/// wrapped in `DetachedEquipment`; the wrapper must keep forwarding
/// `ideal_band_targets` so the solver feedback path resolves the dual band
/// instead of falling back to the single-bound heating target.
#[test]
fn detached_ideal_hvac_preserves_dual_bound_comfort_band_through_solver_feedback() {
    let (_dir, mut dwelling, name) = ideal_hvac_dwelling(35.0, 20.0, 27.0, 3_000.0);
    let detached = dwelling
        .remove_equipment(&name)
        .expect("removing IdealHvac succeeds");
    assert!(
        detached.as_detached_equipment().is_some(),
        "removing a spec-backed unit returns a DetachedEquipment wrapper"
    );
    dwelling
        .add_equipment(detached)
        .expect("re-adding the detached IdealHvac succeeds");
    assert!(
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .expect("re-added IdealHvac is in the roster")
            .as_detached_equipment()
            .is_some(),
        "re-added unit stays wrapped in DetachedEquipment in the live roster"
    );

    dwelling
        .apply_control_validated(
            &name,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(15.0),
                cooling_setpoint_c: Some(28.0),
                deadband_c: None,
            },
            Some(hares_control::PriorityTier::Schedule),
        )
        .expect("the setpoint override queues");
    let step = dwelling.step().expect("the hot step runs");
    let zone_c = step.zone_temperatures_c[0].1;
    let readded = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .expect("re-added IdealHvac is in the roster");
    assert!(
        step.hvac_cooling_w > 100.0,
        "mid-band cooling crossing must deliver cooling, got {} W at {zone_c} C",
        step.hvac_cooling_w
    );
    assert!(
        (zone_c - 28.0).abs() < 0.05,
        "detached dual-band IdealHvac must land on the cooling bound 28 C rather than falling back to the 15 C heating target, got {zone_c} C"
    );
    assert_eq!(
        readded.ideal_band_targets(),
        Some((hares_types::ZoneId(1), 15.0, 28.0)),
        "detached IdealHvac must report both comfort-band bounds"
    );
}

/// A zone inside its comfort band whose uncontrolled step would cross the
/// heating bound is heated to that bound instead of free-floating below it.
#[test]
fn ideal_hvac_heats_a_mid_band_step_crossing_the_heating_bound() {
    let (_dir, mut dwelling, name) = ideal_hvac_dwelling(-20.0, 20.0, 27.0, 0.0);
    dwelling
        .apply_control_validated(
            &name,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(19.5),
                cooling_setpoint_c: Some(27.0),
                deadband_c: None,
            },
            Some(hares_control::PriorityTier::Schedule),
        )
        .expect("the setpoint override queues");
    let step = dwelling.step().expect("the cold step runs");
    let zone_c = step.zone_temperatures_c[0].1;
    assert!(
        step.hvac_heating_w > 100.0,
        "mid-band heating crossing must deliver heating, got {} W at {zone_c} C",
        step.hvac_heating_w
    );
    assert!(
        (zone_c - 19.5).abs() < 0.05,
        "the heated zone must land on the heating bound 19.5 C, got {zone_c} C"
    );
}

/// A zone inside its comfort band whose uncontrolled steps stay inside the
/// band delivers no HVAC capacity.
#[test]
fn ideal_hvac_free_floats_inside_the_comfort_band() {
    let (_dir, mut dwelling, _name) = ideal_hvac_dwelling(22.0, 10.0, 35.0, 0.0);
    for step_index in 0..2 {
        let step = dwelling.step().expect("the in-band step runs");
        let zone_c = step.zone_temperatures_c[0].1;
        assert_eq!(step.hvac_heating_w, 0.0, "step {step_index}");
        assert_eq!(step.hvac_cooling_w, 0.0, "step {step_index}");
        assert!(
            (10.0..=35.0).contains(&zone_c),
            "step {step_index}: the free-floating zone must stay inside the band, got {zone_c} C"
        );
    }
}

fn heating_equipment_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor())
        .find(|d| d.end_use == EndUse::HVAC_HEATING)
        .expect("s54 carries a heating unit")
        .name
        .clone()
}

/// A sub-band deadband is rejected at dispatch, counted and warned, before
/// it reaches the furnace, so the furnace keeps heating and the zone holds
/// its setpoint over twelve hours of -5 C weather.
#[test]
fn a_sub_band_deadband_is_rejected_and_the_furnace_keeps_heating() {
    let mut dwelling = s54_dwelling();
    let heater = heating_equipment_name(&dwelling);
    for _ in 0..STEPS_BEFORE_CHECKPOINT {
        dwelling.step().expect("step before the signal");
    }
    for deadband_c in [1e-17, 5e-324] {
        dwelling
            .apply_control_validated(
                &heater,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(deadband_c),
                },
                None,
            )
            .expect("the signal is queued; its bounds are checked at dispatch");
    }
    let mut lowest_zone_c = f64::INFINITY;
    for _ in 0..720 {
        let step = dwelling.step().expect("the furnace keeps stepping");
        for &(_, zone_c) in &step.zone_temperatures_c {
            lowest_zone_c = lowest_zone_c.min(zone_c);
        }
    }
    assert_eq!(dwelling.health().rejected_control_signals, 2);
    assert_eq!(dwelling.health().port_rollbacks, 0);
    assert!(
        lowest_zone_c > 15.0,
        "the zone must stay heated, fell to {lowest_zone_c} C"
    );
}

#[test]
fn restored_run_during_a_named_band_event_matches_the_continuous_run() {
    let mut continuous = s54_dwelling();
    let heater = heating_equipment_name(&continuous);
    for _ in 0..STEPS_BEFORE_CHECKPOINT {
        continuous.step().expect("step before the event");
    }
    continuous
        .apply_control_validated(
            &heater,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: Some(0.25),
            },
            None,
        )
        .expect("the named event is valid");
    continuous.step().expect("step with the event");
    let checkpoint = continuous.save_checkpoint().expect("save checkpoint");

    let mut restored = s54_dwelling();
    restored
        .load_checkpoint(checkpoint)
        .expect("restore checkpoint");

    for i in 0..STEPS_AFTER_CHECKPOINT {
        if i == STEPS_AFTER_CHECKPOINT / 2 {
            for dwelling in [&mut continuous, &mut restored] {
                dwelling
                    .apply_control_validated(&heater, ControlSignal::thermal_release(), None)
                    .expect("the release is valid");
            }
        }
        let a = continuous.step().expect("continuous step");
        let b = restored.step().expect("restored step");
        assert_eq!(
            a.zone_temperatures_c, b.zone_temperatures_c,
            "step {i}: zone temperatures diverge"
        );
        assert_eq!(
            a.hvac_heating_w.to_bits(),
            b.hvac_heating_w.to_bits(),
            "step {i}: hvac_heating_w diverges"
        );
    }
}

/// A live configured-band update while an explicit event band is active
/// preserves the event band until release and keeps stepping identical to an
/// unmutated twin, then restores the newly configured band on release.
#[test]
fn configured_band_update_preserves_the_active_event_band_until_release() {
    let mut updated = s54_dwelling();
    let mut twin = s54_dwelling();
    let heater = heating_equipment_name(&updated);
    for _ in 0..STEPS_BEFORE_CHECKPOINT {
        updated.step().expect("updated pre-event step");
        twin.step().expect("twin pre-event step");
    }
    for dwelling in [&mut updated, &mut twin] {
        dwelling
            .apply_control_validated(
                &heater,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: None,
                    deadband_c: Some(0.25),
                },
                None,
            )
            .expect("the explicit event band is valid");
        dwelling.step().expect("the event step commits");
    }

    assert!(
        updated
            .update_hvac_controller(
                &heater,
                hares_types::HvacControllerUpdate {
                    deadband_precision_c: Some(0.75),
                    ..hares_types::HvacControllerUpdate::default()
                },
            )
            .expect("the configured band update applies")
    );
    let controller = updated
        .hvac_controller(&heater)
        .expect("lookup succeeds")
        .expect("the heater has a controller");
    assert_eq!(controller.deadband_precision_c(), 0.75);
    assert_eq!(
        twin.hvac_controller(&heater)
            .expect("lookup succeeds")
            .expect("the heater has a controller")
            .deadband_precision_c(),
        1.0
    );

    for i in 0..30 {
        let a = updated.step().expect("updated event step");
        let b = twin.step().expect("twin event step");
        assert_eq!(
            a.zone_temperatures_c, b.zone_temperatures_c,
            "step {i}: active event band survived the configured update"
        );
        assert_eq!(
            a.hvac_heating_w.to_bits(),
            b.hvac_heating_w.to_bits(),
            "step {i}: hvac_heating_w differs"
        );
    }

    for dwelling in [&mut updated, &mut twin] {
        dwelling
            .apply_control_validated(&heater, ControlSignal::thermal_release(), None)
            .expect("the release is valid");
        dwelling.step().expect("the release step runs");
    }
    let controller = updated
        .hvac_controller(&heater)
        .expect("lookup succeeds")
        .expect("the heater has a controller");
    assert_eq!(controller.deadband_precision_c(), 0.75);
    let entry = updated
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == heater)
        .expect("the heater is in the resolved model");
    assert_eq!(entry.hvac_controller, Some(controller));
}
