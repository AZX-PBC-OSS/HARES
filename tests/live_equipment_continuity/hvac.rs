//! HVAC state continuity, runtime-band reconciliation, and schedule provenance.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::StateTransferPolicy;
use hares_types::{ControlSignal, EndUse, ScheduleSourceConfig, telemetry_keys as tk};
use serde_json::{Value, json};

use crate::common;
use crate::helpers::{equipment_by_name, gas_furnace_name};
use crate::live_equipment_fixture::{
    base_config_with, base_fixture, live_power_load_spec, resstock_config, specless_hvac_config,
    typed_data_mut,
};

#[test]
fn hvac_preserve_transfers_thermostat_state_and_keeps_solvers_unchanged() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(25.0),
                deadband_c: Some(0.5),
            },
            None,
        )
        .expect("the thermostat event override is valid");
    for _ in 0..2 {
        dwelling.step().expect("donor steps before replacement");
    }
    let donor = equipment_by_name(&dwelling, &target);
    let donor_setpoints = donor
        .thermostat_setpoint_state()
        .expect("the furnace reports its thermostat state");
    assert_eq!(donor_setpoints.effective_heating_c(), Some(21.0));
    let thermal_before = dwelling.thermal_solver().state_vector().to_vec();
    let humidity_before = dwelling.humidity_solver.humidity_ratios.clone();
    let zones_before = dwelling.latest_env().zones.clone();

    let replacement = common::sample_equipment_spec(
        "ASHP Heater",
        &target,
        json!({
            "fraction_heating_load_served": 1.0,
            "fraction_cooling_load_served": 0.0,
        }),
    );
    dwelling
        .replace_equipment_spec_with_options(&target, replacement, StateTransferPolicy::Preserve)
        .expect("the HVAC preserve replacement succeeds");

    assert_eq!(
        dwelling.thermal_solver().state_vector().to_vec(),
        thermal_before,
        "HVAC replacement must not perturb ThermalSolver::x"
    );
    assert_eq!(
        dwelling.humidity_solver.humidity_ratios, humidity_before,
        "HVAC replacement must not perturb HumiditySolver::humidity_ratios"
    );
    assert_eq!(
        dwelling.latest_env().zones,
        zones_before,
        "HVAC replacement must not move the live zone state"
    );

    let replaced = equipment_by_name(&dwelling, &target);
    assert_eq!(replaced.descriptor().equipment_type.as_ref(), "ASHP Heater");
    assert_eq!(
        replaced.thermostat_setpoint_state(),
        Some(donor_setpoints),
        "the live thermostat setpoints and runtime event band transfer"
    );
    let telemetry = replaced.telemetry();
    for key in [
        tk::HEATING_SETPOINT_C,
        tk::COOLING_SETPOINT_C,
        tk::SCHEDULE_HEATING_SETPOINT_C,
        tk::SCHEDULE_COOLING_SETPOINT_C,
        tk::RUNTIME_HEATING_SETPOINT_C,
        tk::RUNTIME_COOLING_SETPOINT_C,
        tk::MIN_ON_TIME_S,
        tk::MIN_OFF_TIME_S,
        tk::MODE_DURATION_S,
        tk::TIME_SINCE_START_MIN,
        tk::STARTUP_MULTIPLIER,
        tk::DEFROST_ACCUMULATED_FROST_S,
    ] {
        let value = telemetry.get(key).expect("the replacement publishes {key}");
        assert!(
            value.is_finite(),
            "{key} must be finite immediately, got {value}"
        );
    }
    assert_eq!(
        telemetry.get(tk::HEATING_SETPOINT_C).unwrap().to_bits(),
        21.0_f64.to_bits(),
        "the replacement's immediate telemetry reflects the transferred setpoint"
    );
    assert_eq!(
        telemetry
            .get(tk::RUNTIME_HEATING_SETPOINT_C)
            .unwrap()
            .to_bits(),
        21.0_f64.to_bits()
    );
    assert_eq!(
        telemetry.get(tk::MODE_DURATION_S),
        Some(0.0),
        "the elapsed mode timer resets on the replacement"
    );
    assert_eq!(
        telemetry.get(tk::TIME_SINCE_START_MIN),
        Some(0.0),
        "the elapsed startup timer resets on the replacement"
    );
    assert_eq!(
        telemetry.get(tk::DEFROST_ACCUMULATED_FROST_S),
        Some(0.0),
        "the elapsed defrost timer resets on the replacement"
    );

    let step = dwelling
        .step()
        .expect("the preserved heat pump steps cleanly");
    assert!(
        step.zone_temperatures_c.iter().all(|(_, t)| t.is_finite()),
        "the post-replacement step remains finite"
    );
}

#[test]
fn hvac_preserve_rejects_runtime_event_band_incompatible_with_replacement_class_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = "Ideal Target";
    let mut donor = common::live_matrix_spec("Ideal HVAC", target);
    donor
        .typed_overrides
        .insert("deadband_c".into(), json!(1.0));
    dwelling
        .add_equipment_spec(donor)
        .expect("the ideal donor joins");
    dwelling
        .apply_control_validated(
            target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: Some(0.0),
            },
            None,
        )
        .expect("the ideal thermostat accepts a zero event band");
    dwelling
        .step()
        .expect("the ideal donor commits the event band");
    assert_eq!(
        equipment_by_name(&dwelling, target).thermostat_band_class(),
        Some(hares_types::ThermostatBandClass::Ideal)
    );
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();

    let err = match dwelling.replace_equipment_spec_with_options(
        target,
        common::live_matrix_spec("Gas Furnace", target),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a zero event band cannot transfer to a cycling thermostat"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("band") && text.contains("Cycling"),
        "the rejection names the incompatible band and replacement class: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint,
        "the rejected HVAC preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Ideal HVAC"
    );
}

#[test]
fn hvac_preserve_rejects_runtime_setpoint_gap_below_replacement_band_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(23.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the donor accepts its narrow runtime override");
    dwelling
        .step()
        .expect("the donor commits the runtime override");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();

    let mut replacement = common::live_matrix_spec("Ideal HVAC", &target);
    replacement
        .typed_overrides
        .insert("deadband_c".into(), json!(2.0));
    let err = match dwelling.replace_equipment_spec_with_options(
        &target,
        replacement,
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a 1.0 C runtime gap cannot transfer to a 2.0 C ideal band"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("gap") && text.contains('2'),
        "the rejection names the required replacement separation: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint,
        "the rejected runtime setpoints leave the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, &target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Gas Furnace"
    );
}

fn dwelling_with_derived_cooling_setpoint(target: &str) -> Dwelling {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(2);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let schedule_len = dwelling.environment.schedule().len();
    dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(24.5, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the donor has a derived cooling setpoint column");
    dwelling
        .add_equipment_spec(common::live_matrix_spec("GSHP Cooler", target))
        .expect("the donor cooler joins");
    dwelling.step().expect("the donor resolves its schedule");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );
    dwelling
}

#[test]
fn hvac_preserve_through_trait_entrance_retains_schedule_column() {
    let target = "Trait Preserved Schedule Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(target);
    let donor_provenance = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == target)
        .expect("donor resolved entry")
        .cooling_setpoint
        .clone();
    let config = specless_hvac_config("Air Conditioner", target, &[]);
    let mut replacement = hares_equipment::EquipmentRegistry::new()
        .create("Air Conditioner", config.clone())
        .expect("the trait-object replacement is created");
    hares_equipment::Equipment::init(replacement.as_mut(), &config, dwelling.latest_env())
        .expect("the trait-object replacement initializes");
    dwelling
        .replace_equipment_with_options(target, replacement, StateTransferPolicy::Preserve)
        .expect("the trait entrance preserves the donor schedule");

    let preserved_entry = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == target)
        .expect("preserved resolved entry");
    assert_eq!(
        preserved_entry.cooling_setpoint, donor_provenance,
        "trait-entrance Preserve must carry the donor's cooling setpoint provenance"
    );

    dwelling
        .step()
        .expect("the trait replacement reads the preserved schedule column");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );
}

#[test]
fn hvac_preserve_specless_detached_candidate_ignores_its_obsolete_schedule_layout() {
    let candidate = "Specless Detached Candidate";
    let donor = "Current Schedule Donor";
    let mut candidate_home =
        Dwelling::from_config(resstock_config()).expect("the candidate dwelling builds");
    let schedule_len = candidate_home.environment.schedule().len();
    let old_idx = candidate_home
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "obsolete_candidate_cooling_setpoint",
            hares_input::ScheduleColumn::constant(27.0, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the candidate has its old schedule column");
    let config = specless_hvac_config("Air Conditioner", candidate, &[("cooling", old_idx)]);
    let mut equipment = hares_equipment::EquipmentRegistry::new()
        .create("Air Conditioner", config.clone())
        .expect("the specless candidate is created");
    hares_equipment::Equipment::init(equipment.as_mut(), &config, candidate_home.latest_env())
        .expect("the specless candidate initializes");
    candidate_home
        .add_equipment(equipment)
        .expect("the specless candidate joins its original dwelling");
    let detached = candidate_home
        .remove_equipment(candidate)
        .expect("the specless candidate detaches with its old schedule identity");

    let mut receiver = dwelling_with_derived_cooling_setpoint(donor);
    receiver
        .replace_equipment_with_options(donor, detached, StateTransferPolicy::Preserve)
        .expect("Preserve supersedes the candidate's obsolete schedule attachment");
    receiver
        .step()
        .expect("the reused candidate reads the current donor's schedule");
    assert_eq!(
        equipment_by_name(&receiver, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );

    let preserved_idx = equipment_by_name(&receiver, candidate).schedule_column_indices()[0];
    receiver
        .remove_equipment_by_end_use(&[EndUse::HVAC_COOLING])
        .expect("the specless preserved cooler leaves through bulk end-use removal");
    assert!(
        !receiver
            .environment
            .schedule()
            .is_managed_derived_column(preserved_idx),
        "bulk removal retires a specless preserved candidate's actual donor source"
    );
}

#[test]
fn hvac_preserve_partial_overlap_detached_candidate_keeps_both_schedules() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let n_steps = dwelling.environment.schedule().len();
    // Heating column first so it holds the lower free slot the donor's
    // cooling column later reuses.
    let heating_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "heating_setpoint",
            hares_input::ScheduleColumn::constant(18.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("candidate heating column");
    let cooling_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(23.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("candidate cooling column");
    assert_ne!(cooling_idx, heating_idx);

    let mut candidate_spec = common::live_matrix_spec("Ideal HVAC", "Cross Axis Candidate");
    let data = typed_data_mut(
        candidate_spec
            .typed_config
            .as_mut()
            .expect("the Ideal HVAC spec is typed"),
    );
    let setpoint = data
        .entry("setpoint".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("the setpoint block is an object");
    for (key, col_idx) in [
        ("heating_setpoint_source", heating_idx),
        ("cooling_setpoint_source", cooling_idx),
    ] {
        setpoint.insert(
            key.to_string(),
            serde_json::to_value(ScheduleSourceConfig::ColumnRef {
                col_idx,
                boundary: hares_types::BoundaryPolicy::Clamp,
            })
            .expect("the column source serializes"),
        );
    }
    dwelling
        .add_equipment_spec(candidate_spec)
        .expect("the dual-axis candidate joins");
    dwelling
        .step()
        .expect("the candidate resolves its schedules");

    let detached = dwelling
        .replace_equipment_spec(
            "Cross Axis Candidate",
            live_power_load_spec("Placeholder Load", 1_500.0),
        )
        .expect("the candidate detaches with both setpoint columns");

    // The donor's cooling column reuses the candidate's old heating slot, so
    // the returning candidate's heating column must relocate and be remapped.
    let donor_cooling_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(25.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("donor cooling column");
    assert_eq!(
        donor_cooling_idx, heating_idx,
        "the donor column must occupy the candidate's old heating slot"
    );
    dwelling
        .add_equipment_spec(common::live_matrix_spec("GSHP Cooler", "Cross Axis Donor"))
        .expect("the cooling-only donor joins");
    dwelling.step().expect("the donor resolves its schedule");
    assert_eq!(
        equipment_by_name(&dwelling, "Cross Axis Donor")
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(25.0)
    );

    dwelling
        .replace_equipment_with_options("Cross Axis Donor", detached, StateTransferPolicy::Preserve)
        .expect("the detached dual-axis candidate accepts the cooling-only donor's continuity");
    dwelling.step().expect("the preserved candidate steps");

    let setpoints = equipment_by_name(&dwelling, "Cross Axis Candidate")
        .thermostat_setpoint_state()
        .expect("the candidate reports its setpoint state");
    assert_eq!(
        setpoints.scheduled_heating_c,
        Some(18.0),
        "the candidate must keep reading its restored heating schedule column"
    );
    assert_eq!(
        setpoints.scheduled_cooling_c,
        Some(25.0),
        "the candidate must read the donor's transferred cooling schedule column"
    );
}

#[test]
fn hvac_preserve_detached_candidate_keeps_live_schedule_through_later_handoffs() {
    let candidate = "Detached Candidate Cooler";
    let donor = "Current Donor Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(candidate);
    let donor_idx = equipment_by_name(&dwelling, candidate).schedule_column_indices()[0];
    let mut donor_spec = common::live_matrix_spec("Air Conditioner", donor);
    let source = serde_json::to_value(ScheduleSourceConfig::ColumnRef {
        col_idx: donor_idx,
        boundary: hares_types::BoundaryPolicy::Clamp,
    })
    .expect("the column source serializes");
    typed_data_mut(
        donor_spec
            .typed_config
            .as_mut()
            .expect("typed donor config"),
    )
    .get_mut("setpoint")
    .and_then(Value::as_object_mut)
    .expect("the donor config carries setpoints")
    .insert("cooling_setpoint_source".to_string(), source);
    let detached = dwelling
        .replace_equipment_spec(candidate, donor_spec)
        .expect("the candidate detaches with its derived schedule");
    assert_eq!(
        equipment_by_name(&dwelling, donor).schedule_column_indices(),
        vec![donor_idx]
    );

    dwelling
        .replace_equipment_with_options(donor, detached, StateTransferPolicy::Preserve)
        .expect("the detached candidate accepts the current donor's continuity");

    assert_eq!(
        equipment_by_name(&dwelling, candidate).schedule_column_indices(),
        vec![donor_idx],
        "the candidate's old attachment remap must not rewrite the donor's schedule reference"
    );
    dwelling
        .step()
        .expect("the reused candidate reads the current donor's schedule");
    assert_eq!(
        equipment_by_name(&dwelling, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );

    let evicted = dwelling
        .replace_equipment_spec(
            candidate,
            live_power_load_spec("Replacement Lighting", 2_000.5),
        )
        .expect("the reused candidate later leaves through the Fresh entrance");
    let mut receiver =
        Dwelling::from_config(resstock_config()).expect("the receiving dwelling builds");
    receiver
        .add_equipment(evicted)
        .expect("the evicted candidate carries its actual live schedule into another dwelling");
    receiver
        .step()
        .expect("the returned candidate resolves its restored schedule");
    assert_eq!(
        equipment_by_name(&receiver, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5),
        "the second-generation attachment follows the donor source installed by Preserve"
    );

    let preserved_idx = equipment_by_name(&receiver, candidate).schedule_column_indices()[0];
    receiver
        .remove_equipment_by_end_use(&[EndUse::HVAC_COOLING])
        .expect("the preserved cooler leaves through bulk end-use removal");
    assert!(
        !receiver
            .environment
            .schedule()
            .is_managed_derived_column(preserved_idx),
        "bulk removal retires the actual preserved source, not only the shadowed spec source"
    );
}

#[test]
fn hvac_preserve_retains_derived_setpoint_schedule_column() {
    let target = "Preserved Schedule Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(target);

    dwelling
        .replace_equipment_spec_with_options(
            target,
            common::live_matrix_spec("Air Conditioner", target),
            StateTransferPolicy::Preserve,
        )
        .expect("the derived setpoint schedule transfers");

    dwelling
        .step()
        .expect("the replacement reads the preserved schedule column");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5),
        "the replacement resolves the donor's derived column, not a retired or reused slot"
    );
}

#[test]
fn hvac_preserve_cooling_only_donor_keeps_replacement_heating_schedule_and_provenance() {
    let make_hvac_dwelling = || {
        let config = base_config_with(&base_fixture(), Duration::hours(2), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let n_steps = dwelling.environment.schedule().len();
        dwelling
            .environment
            .schedule_mut()
            .append_derived_column_lazy(
                "heating_setpoint",
                hares_input::ScheduleColumn::constant(18.0, n_steps),
                hares_input::ColumnAggregation::Mean,
            )
            .expect("heating setpoint column");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Air Conditioner",
                "CrossAxis HVAC",
            ))
            .expect("donor AC joins");
        dwelling.step().expect("donor AC steps");
        dwelling
    };

    let mut fresh = make_hvac_dwelling();
    let mut preserved = make_hvac_dwelling();

    fresh
        .replace_equipment_spec_with_options(
            "CrossAxis HVAC",
            common::live_matrix_spec("ASHP Heater", "CrossAxis HVAC"),
            StateTransferPolicy::Fresh,
        )
        .expect("fresh replacement");
    fresh.step().expect("fresh replacement steps");
    let fresh_heat = equipment_by_name(&fresh, "CrossAxis HVAC")
        .thermostat_setpoint_state()
        .and_then(|state| state.scheduled_heating_c);

    preserved
        .replace_equipment_spec_with_options(
            "CrossAxis HVAC",
            common::live_matrix_spec("ASHP Heater", "CrossAxis HVAC"),
            StateTransferPolicy::Preserve,
        )
        .expect("preserve replacement");
    preserved.step().expect("preserved replacement steps");
    let preserved_heat = equipment_by_name(&preserved, "CrossAxis HVAC")
        .thermostat_setpoint_state()
        .and_then(|state| state.scheduled_heating_c);

    assert_eq!(
        preserved_heat, fresh_heat,
        "a cooling-only donor has no heating schedule state to give; the replacement's own \
         configured heating setpoint schedule must survive (Fresh {fresh_heat:?}, Preserve \
         {preserved_heat:?})"
    );

    let fresh_entry = fresh
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "CrossAxis HVAC")
        .expect("fresh resolved entry");
    let preserved_entry = preserved
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "CrossAxis HVAC")
        .expect("preserved resolved entry");
    assert_eq!(
        preserved_entry.heating_setpoint, fresh_entry.heating_setpoint,
        "resolved provenance must report the replacement's live heating setpoint source"
    );
}
