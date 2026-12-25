//! Portable heater live add, replace, checkpoint, and reject-preserve contracts.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::StateTransferPolicy;
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, EndUse, ExecutionStage, HaresError,
    OperatingMode, telemetry_keys as tk,
};

use crate::helpers::portable_heater_spec;
use crate::live_equipment_fixture::{base_config_with, base_fixture};

#[test]
fn portable_heater_live_add_replace_checkpoint_and_preserve_contracts() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let spec = portable_heater_spec("Live Portable", 1500.0, 0.25, true);
    let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling builds");
    dwelling
        .add_equipment_spec(spec.clone())
        .expect("portable heater adds live");

    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("portable heater is live");
    let desc = heater.descriptor();
    assert_eq!(desc.equipment_type.as_ref(), "Portable Heater");
    assert_eq!(desc.end_use, EndUse::PLUG_LOADS);
    assert_eq!(desc.stage, ExecutionStage::Independent);
    assert_eq!(
        desc.core_capabilities,
        CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE | CoreCapabilities::HAS_MODE
    );
    assert!(!desc.core_capabilities.contains(CoreCapabilities::THERMAL));
    assert_eq!(
        desc.control_capabilities,
        ControlCapabilities::POWER_SETPOINT
            | ControlCapabilities::POWER_LIMIT
            | ControlCapabilities::LOAD_FRACTION
            | ControlCapabilities::MODE_OVERRIDE
    );
    assert!(heater.thermostat_axes().is_none());
    assert!(heater.hvac_load_fraction().is_none());
    assert!(heater.thermostat_band_class().is_none());
    assert!(!heater.preview_hvac_call(dwelling.latest_env()));
    let portable_id = desc.id;

    let step = dwelling.step().expect("live portable heater steps");
    assert!(step.net_electric_power_w >= 1500.0);
    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("portable heater is live");
    assert_eq!(
        heater.telemetry().get(tk::ELECTRIC_KW),
        Some(1500.0),
        "the portable heater draws its rated element at nominal voltage"
    );
    assert_eq!(
        heater.telemetry().get(tk::TOTAL_SENSIBLE_GAIN_W),
        Some(1500.0),
        "unity Joule heating equals the electrical input"
    );
    let core = dwelling
        .latest_env()
        .equipment_core
        .get(&portable_id)
        .expect("core output snapshot exists");
    assert_eq!(
        core.flows.electric_w,
        Some(hares_types::ElectricPower::Consumption(1500.0))
    );
    assert_eq!(core.state.operating_mode, Some(OperatingMode::Heating));
    assert_eq!(core.flows.reactive_power_var, Some(0.0));
    assert_eq!(core.flows.thermal_output_w, None);

    // Central heating setpoints are not a portable-heater control surface.
    let err = dwelling
        .apply_control_validated(
            "Live Portable",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect_err("portable heater must reject central thermal setpoints");
    assert!(
        matches!(err, HaresError::Control(_)) && err.to_string().contains("THERMAL_SETPOINT"),
        "rejection names the missing capability: {err}"
    );

    // Replace with a fresh portable-heater spec.
    let replacement = portable_heater_spec("Live Portable", 1000.0, 0.5, true);
    let evicted = dwelling
        .replace_equipment_spec("Live Portable", replacement.clone())
        .expect("portable heater replaces");
    assert_eq!(evicted.descriptor().name, "Live Portable");
    let new_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("replacement is live");
    let rated = new_heater
        .resolved_parameters()
        .into_iter()
        .find(|param| param.name == "rated_power_w")
        .expect("replacement reports rated power");
    assert_eq!(rated.value, 1000.0);
    let model_entry = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "Live Portable")
        .expect("resolved model carries the replacement");
    assert!(
        model_entry
            .parameters
            .iter()
            .any(|param| param.name == "rated_power_w" && param.value == 1000.0)
    );

    // Preserve is unsupported on the portable heater and must fail closed.
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let preserve = match dwelling.replace_equipment_spec_with_options(
        "Live Portable",
        portable_heater_spec("Live Portable", 800.0, 0.0, false),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("Preserve on a portable heater must fail closed"),
        Err(err) => err,
    };
    assert!(
        preserve.to_string().contains("continuity") || preserve.to_string().contains("Portable"),
        "Preserve rejection names the unsupported continuity: {preserve}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "rejected Preserve leaves the dwelling bitwise unchanged"
    );

    // A live checkpoint restore continues bit-for-bit with the uninterrupted run.
    let build = || {
        let mut d = Dwelling::from_config(config.clone()).expect("dwelling builds");
        d.add_equipment_spec(spec.clone())
            .expect("portable heater adds live");
        d
    };
    let mut continuous = build();
    continuous.step().expect("pre-checkpoint step");
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    let mut restored = build();
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores into the same roster");
    let continuous_state = continuous
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("continuous portable")
        .save_state()
        .expect("continuous state saves");
    let restored_state = restored
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("restored portable")
        .save_state()
        .expect("restored state saves");
    assert_eq!(
        restored_state, continuous_state,
        "restored elementary state blob matches the saved blob"
    );
    for step_index in 0..4 {
        let expected = continuous.step().expect("continuous steps");
        let actual = restored.step().expect("restored steps");
        assert_eq!(
            actual, expected,
            "restored portable-heater dwelling diverges at step {step_index}"
        );
    }
}
