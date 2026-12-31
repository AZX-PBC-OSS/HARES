use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use hares_control::PriorityTier;
use hares_core::{Dwelling, DwellingConfig, StepResult};
use hares_input::SimulationConfig;
use hares_types::{ControlCapabilities, ControlSignal, EndUse, OperatingMode};

fn load_fixture(fixture_name: &str) -> Dwelling {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("../../tests/fixtures/parity");
    root.push(fixture_name);

    let config_path = root.join("config.toml");
    let config_contents =
        std::fs::read_to_string(&config_path).expect("fixture config.toml must be readable");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config.toml must parse");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config.toml must contain [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("simulation table must serialize");
    let mut sim_config =
        SimulationConfig::from_toml(&sim_toml).expect("simulation config must parse");
    sim_config.reports = Vec::new();
    let bldg_id = config_value
        .get("bldg_id")
        .and_then(|value| value.as_integer())
        .unwrap_or(1);

    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        ),
        settings: DwellingSettings::new(sim_config, None, bldg_id, None),
        zone_manifest: None,
    };

    Dwelling::from_config(config).expect("fixture dwelling must load")
}

fn first_heating_equipment_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_HEATING)
        .expect("fixture must contain a heating equipment")
        .descriptor()
        .name
        .clone()
}

fn first_heating_equipment_name_with_capability(
    dwelling: &Dwelling,
    capability: ControlCapabilities,
) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == EndUse::HVAC_HEATING
                && eq.descriptor().control_capabilities.contains(capability)
        })
        .expect("fixture must contain a heating equipment with the requested capability")
        .descriptor()
        .name
        .clone()
}

fn simulate_until_first_active_heating(
    fixture_name: &str,
    equipment_name: &str,
) -> (Vec<StepResult>, usize) {
    let mut dwelling = load_fixture(fixture_name);
    let mut steps = Vec::new();

    for step_idx in 0..96 {
        let step = dwelling.step().expect("fixture step must succeed");
        let active = step.hvac_heating_w > 1e-6;
        steps.push(step);
        if active {
            return (steps, step_idx);
        }
    }

    panic!("fixture must produce an active heating step within 96 minutes for {equipment_name}");
}

fn simulate_with_named_control(
    fixture_name: &str,
    target_step: usize,
    equipment_name: &str,
    signal: ControlSignal,
) -> Vec<StepResult> {
    let mut dwelling = load_fixture(fixture_name);
    let mut steps = Vec::new();

    for step_idx in 0..=target_step {
        if step_idx == target_step {
            dwelling
                .apply_control_validated(equipment_name, signal.clone(), None)
                .expect("control should validate");
        }
        steps.push(dwelling.step().expect("fixture step must succeed"));
    }

    steps
}

#[test]
fn named_mode_override_reaches_hvac_on_same_step() {
    let fixture = "cz4a_ashp_hpwh";
    let baseline_dwelling = load_fixture(fixture);
    let equipment_name = first_heating_equipment_name_with_capability(
        &baseline_dwelling,
        ControlCapabilities::MODE_OVERRIDE,
    );
    let (baseline, target_step) = simulate_until_first_active_heating(fixture, &equipment_name);
    let controlled = simulate_with_named_control(
        fixture,
        target_step,
        &equipment_name,
        ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        },
    );

    let baseline_heat = baseline[target_step].hvac_heating_w;
    let controlled_heat = controlled[target_step].hvac_heating_w;
    assert!(
        baseline_heat > 0.0,
        "baseline step must include active heating to validate same-step control wiring"
    );
    assert!(
        controlled_heat < baseline_heat * 0.2,
        "ModeOverride must suppress HVAC heating on the same step: baseline={baseline_heat:.6} W controlled={controlled_heat:.6} W step={target_step}"
    );
}

#[test]
fn named_thermal_setpoint_reaches_hvac_on_same_step() {
    let fixture = "cz2a_gas_furnace_ac_res_wh";
    let equipment_name = first_heating_equipment_name(&load_fixture(fixture));
    let (baseline, target_step) = simulate_until_first_active_heating(fixture, &equipment_name);
    let controlled = simulate_with_named_control(
        fixture,
        target_step,
        &equipment_name,
        // Set heating to a value well below any achievable indoor temperature
        // to guarantee suppression regardless of cold-start conditions.
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(-50.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );

    let baseline_heat = baseline[target_step].hvac_heating_w;
    let controlled_heat = controlled[target_step].hvac_heating_w;
    assert!(
        baseline_heat > 0.0,
        "baseline step must include active heating to validate same-step control wiring"
    );
    assert!(
        controlled_heat < baseline_heat * 0.2,
        "ThermalSetpoint must suppress HVAC heating on the same step: baseline={baseline_heat:.6} W controlled={controlled_heat:.6} W step={target_step}"
    );
}

#[test]
fn safety_priority_thermal_setpoint_overrides_user_override_in_same_step() {
    let fixture = "cz2a_gas_furnace_ac_res_wh";
    let equipment_name = first_heating_equipment_name(&load_fixture(fixture));
    let (baseline, target_step) = simulate_until_first_active_heating(fixture, &equipment_name);

    let mut dwelling = load_fixture(fixture);
    let mut steps = Vec::new();

    for step_idx in 0..=target_step {
        if step_idx == target_step {
            dwelling
                .apply_control_validated(
                    &equipment_name,
                    ControlSignal::ThermalSetpoint {
                        heating_setpoint_c: Some(50.0),
                        cooling_setpoint_c: None,
                        deadband_c: None,
                    },
                    Some(PriorityTier::Safety),
                )
                .expect("safety-priority control should validate");
            dwelling
                .apply_control_validated(
                    &equipment_name,
                    ControlSignal::ThermalSetpoint {
                        heating_setpoint_c: Some(-50.0),
                        cooling_setpoint_c: None,
                        deadband_c: None,
                    },
                    None,
                )
                .expect("user-override control should validate");
        }
        steps.push(dwelling.step().expect("fixture step must succeed"));
    }

    let baseline_heat = baseline[target_step].hvac_heating_w;
    let priority_heat = steps[target_step].hvac_heating_w;
    assert!(
        baseline_heat > 0.0,
        "baseline step must include active heating to validate priority arbitration"
    );
    assert!(
        priority_heat > baseline_heat * 0.2,
        "Safety-priority ThermalSetpoint must override UserOverride suppress signal: \
         baseline={baseline_heat:.6} W priority={priority_heat:.6} W step={target_step}"
    );
}

fn first_cooling_equipment_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .expect("fixture must contain a cooling equipment")
        .descriptor()
        .name
        .clone()
}

fn active_dr() -> ControlSignal {
    ControlSignal::DemandResponse {
        level: hares_types::DRLevel::GridEmergency,
        duration_s: Some(120.0),
    }
}

fn normal_release() -> ControlSignal {
    ControlSignal::DemandResponse {
        level: hares_types::DRLevel::Normal,
        duration_s: Some(0.0),
    }
}

fn downgrade_to_conventional(dwelling: &mut Dwelling, name: &str) {
    assert!(
        dwelling
            .update_hvac_controller(
                name,
                hares_types::HvacControllerUpdate {
                    smart_thermostat: Some(false),
                    ..hares_types::HvacControllerUpdate::default()
                },
            )
            .expect("the controller downgrade applies")
    );
    assert!(
        !dwelling
            .hvac_controller(name)
            .expect("lookup succeeds")
            .expect("the unit has a controller")
            .accepts_remote_dr()
    );
}

/// A downgraded unit rejects active DR through named validation and
/// validated dispatch, accepts an effective `Normal` release, and reports
/// the unvalidated named dispatch through the rejection gate and warning.
#[test]
fn downgraded_hvac_rejects_active_dr_and_accepts_normal_release() {
    let mut dwelling = load_fixture("cz2a_gas_furnace_ac_res_wh");
    let heater = first_heating_equipment_name(&dwelling);
    let active = active_dr();
    let release = normal_release();

    dwelling
        .apply_control_validated(&heater, active.clone(), None)
        .expect("the legacy unspecified unit accepts an active DR event");
    dwelling.step().expect("the DR step runs");
    downgrade_to_conventional(&mut dwelling, &heater);

    let err = dwelling
        .check_control(&heater, &active)
        .expect_err("named validation rejects active DR after the downgrade");
    assert!(
        matches!(err, hares_types::HaresError::Control(_)),
        "{err:?}"
    );
    let rejected_before = dwelling.health().rejected_control_signals;
    let err = dwelling
        .apply_control_validated(&heater, active.clone(), None)
        .expect_err("validated dispatch rejects active DR after the downgrade");
    assert!(
        matches!(err, hares_types::HaresError::Control(_)),
        "{err:?}"
    );
    assert_eq!(
        dwelling.health().rejected_control_signals,
        rejected_before,
        "a rejected validated signal never reaches the dispatcher"
    );

    dwelling
        .check_control(&heater, &release)
        .expect("an effective Normal release is accepted after a downgrade");
    dwelling
        .apply_control_validated(&heater, release, None)
        .expect("the Normal release queues on the downgraded unit");
    dwelling.step().expect("the release step runs");
    assert_eq!(dwelling.health().rejected_control_signals, rejected_before);

    let _ = dwelling.take_warnings();
    dwelling.apply_control(&heater, active);
    dwelling
        .step()
        .expect("the unvalidated named dispatch step runs");
    assert_eq!(
        dwelling.health().rejected_control_signals,
        rejected_before + 1,
        "the unvalidated ByName dispatch is recorded as rejected"
    );
    let warnings = dwelling.take_warnings();
    assert!(
        warnings.iter().any(|warning| {
            warning.source.as_ref() == "control"
                && warning.message.contains(&heater)
                && warning
                    .message
                    .contains("not remote demand-response addressable")
        }),
        "the rejected unvalidated dispatch carries a warning naming the unit: {warnings:?}"
    );
}

/// A compiled `ActionPlan`'s Phase-1 validation fails closed on active DR
/// against a downgraded unit before any signal queues or any state changes;
/// the same plan accepts an effective `Normal` release row.
#[test]
fn compiled_action_plan_rejects_active_dr_at_phase_one_atomically() {
    use std::collections::HashMap;

    let mut dwelling = load_fixture("cz2a_gas_furnace_ac_res_wh");
    let heater = first_heating_equipment_name(&dwelling);
    let cooler = first_cooling_equipment_name(&dwelling);
    downgrade_to_conventional(&mut dwelling, &heater);

    let layout = vec![
        (cooler.clone(), "heating_setpoint_c".to_string()),
        (heater.clone(), "level".to_string()),
    ];
    let signal_types: HashMap<String, String> = [
        (cooler.clone(), "ThermalSetpoint".to_string()),
        (heater.clone(), "DemandResponse".to_string()),
    ]
    .into_iter()
    .collect();
    let plan =
        hares_core::ActionPlan::compile(&layout, &signal_types, &[(-50.0, 80.0), (0.0, 4.0)])
            .expect("the action plan compiles");

    let before = serde_json::to_value(dwelling.save_checkpoint().expect("checkpoint saves"))
        .expect("checkpoint serializes");
    let mut prepared = hares_core::PreparedActionRow::new();
    let err = plan
        .validate_row(&dwelling, &[19.0, 4.0], &mut prepared)
        .expect_err("Phase 1 rejects active DR on the downgraded unit");
    match err {
        hares_core::ActionRowError::Dwelling { source } => {
            assert!(
                matches!(source, hares_types::HaresError::Control(_)),
                "{source:?}"
            );
        }
        other => panic!("expected a dwelling check failure, got {other:?}"),
    }
    let after = serde_json::to_value(dwelling.save_checkpoint().expect("checkpoint saves"))
        .expect("checkpoint serializes");
    assert_eq!(
        before, after,
        "a Phase-1 rejection mutates no dwelling state"
    );

    let clamped = plan
        .validate_row(&dwelling, &[19.0, 0.0], &mut prepared)
        .expect("the effective Normal release row validates after the downgrade");
    plan.apply_row(&mut dwelling, &prepared, clamped)
        .expect("the validated release row applies");
}
