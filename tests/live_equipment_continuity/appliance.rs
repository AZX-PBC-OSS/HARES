//! Event-based appliance cycle continuity across cooking ranges and clothes dryers.

use chrono::Duration;
use hares_core::Dwelling;
use hares_equipment::StateTransferPolicy;
use hares_types::{FuelType, telemetry_keys as tk};

use crate::helpers::{
    clothes_dryer_spec, cooking_range_spec, equipment_by_name, step_until_appliance_active,
};
use crate::live_equipment_fixture::{base_config_with, base_fixture};

fn appliance_dwelling() -> Dwelling {
    let config = base_config_with(&base_fixture(), Duration::hours(12), None);
    Dwelling::from_config(config).expect("the appliance fixture dwelling builds")
}

fn active_cooking_range_dwelling() -> Dwelling {
    let mut dwelling = appliance_dwelling();
    let target = "Cooking Range";
    dwelling
        .replace_equipment_spec(target, cooking_range_spec(target, FuelType::Gas, 1_500.0))
        .expect("the gas cooking range donor joins");
    step_until_appliance_active(&mut dwelling, target, tk::STATE);
    dwelling.step().expect("the active range advances a step");
    dwelling
}

fn active_clothes_dryer_dwelling() -> Dwelling {
    let mut dwelling = appliance_dwelling();
    let target = "Clothes Dryer";
    dwelling
        .replace_equipment_spec(target, clothes_dryer_spec(target, FuelType::Gas, 2_500.0))
        .expect("the gas clothes dryer donor joins");
    step_until_appliance_active(&mut dwelling, target, tk::CYCLE_PHASE);
    dwelling.step().expect("the active dryer advances a step");
    dwelling
}

#[test]
fn appliance_preserve_accepts_an_active_replay_range_through_dwelling() {
    let target = "Cooking Range";
    let mut config = base_config_with(&base_fixture(), Duration::hours(24), None);
    config.settings.sim_config.time_res = Duration::hours(1);
    let mut dwelling = Dwelling::from_config(config).expect("the replay-range dwelling builds");
    for _ in 0..24 {
        dwelling.step().expect("the replay range steps");
        if equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE)
            == Some(1.0)
        {
            break;
        }
    }
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the fixture reaches an active schedule-replay event"
    );
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the replay range publishes its RNG state");

    dwelling
        .replace_equipment_spec_with_options(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
            StateTransferPolicy::Preserve,
        )
        .expect("the replay row clock transfers even when it exceeds the stochastic duration");

    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(replacement.telemetry().get(tk::STATE), Some(1.0));
    assert_eq!(replacement.rng_stream_state(), Some(before_rng));
    dwelling
        .step()
        .expect("the replacement continues after the replay-state handoff");
}

#[test]
fn appliance_preserve_through_trait_entrance_transfers_range_cycle_and_rng() {
    let target = "Cooking Range";
    let mut dwelling = active_cooking_range_dwelling();
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the donor publishes its RNG state");
    let mut config = hares_equipment::sample_config::sample_config_for_class(target)
        .expect("the cooking-range sample config exists");
    config.name = target.to_string();
    let hares_equipment::ConfigPayload::Raw { data } = &mut config.payload else {
        panic!("the cooking-range sample uses raw parameters");
    };
    for key in [
        "event_power_w_series",
        "event_power_events",
        "event_schedule_len",
    ] {
        data.remove(key);
    }
    data.insert("zone_id".to_string(), 1.0.into());
    data.insert("fuel_type".to_string(), "electric".into());
    data.insert("event_window_source".to_string(), "constant".into());
    data.insert("event_probability_source".to_string(), "constant".into());
    data.insert("event_probability_constant".to_string(), 0.99.into());
    data.insert("active_power_w".to_string(), 1_800.0.into());
    data.insert("active_duration_s".to_string(), 3_600.0.into());
    data.insert("cooldown_duration_s".to_string(), 900.0.into());
    data.insert("sensible_gain_fraction".to_string(), 0.0.into());
    data.insert("latent_gain_fraction".to_string(), 0.0.into());
    config.rng_stream = Some(hares_types::rng::RngStream {
        seed: before_rng.seed,
        stream: before_rng.stream,
    });
    let mut replacement = hares_equipment::EquipmentRegistry::new()
        .create(target, config.clone())
        .expect("the trait-object replacement is created");
    hares_equipment::Equipment::init(
        replacement.as_mut(),
        &config,
        &dwelling.latest_env().clone(),
    )
    .expect("the trait-object replacement initializes");

    dwelling
        .replace_equipment_with_options(target, replacement, StateTransferPolicy::Preserve)
        .expect("the trait entrance preserves the active range");

    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(replacement.telemetry().get(tk::STATE), Some(1.0));
    assert_eq!(replacement.rng_stream_state(), Some(before_rng));
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "the trait entrance retains the complete same-duration cycle state"
    );
    dwelling
        .step()
        .expect("the trait-object replacement continues its cycle");
}

#[test]
fn appliance_preserve_transfers_gas_range_cycle_clock_and_rng_through_dwelling() {
    let target = "Cooking Range";
    let mut dwelling = active_cooking_range_dwelling();
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the range publishes its RNG stream state");
    assert!(
        before_rng.word_pos > 0,
        "the donor consumed stochastic start draws before the swap"
    );
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the donor is in its active phase"
    );

    let evicted = dwelling
        .replace_equipment_spec_with_options(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve transfers the gas range's active cycle to induction");
    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(
        replacement.telemetry().get(tk::STATE),
        Some(1.0),
        "the replacement immediately reports the preserved active phase"
    );
    assert_eq!(
        replacement.rng_stream_state(),
        Some(before_rng),
        "the donor's stochastic stream identity and word position carry across"
    );
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "same-duration range continuity is bit-stable for the whole runtime state"
    );
    assert_eq!(
        evicted.save_state().expect("evicted checkpoint"),
        before_state,
        "the evicted donor stays untouched"
    );
    dwelling
        .step()
        .expect("the preserved induction range continues its cycle");

    let mut fresh_dwelling = active_cooking_range_dwelling();
    let fresh_donor_state = equipment_by_name(&fresh_dwelling, target)
        .save_state()
        .expect("the fresh donor checkpoint saves");
    fresh_dwelling
        .replace_equipment_spec(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
        )
        .expect("the default Fresh replacement succeeds");
    let fresh = equipment_by_name(&fresh_dwelling, target);
    assert_eq!(
        fresh.telemetry().get(tk::STATE),
        Some(0.0),
        "Fresh keeps the replacement's freshly initialized Idle state"
    );
    assert_eq!(
        fresh.rng_stream_state().map(|state| state.word_pos),
        Some(0),
        "Fresh starts the replacement at the stream's step-0 position"
    );
    assert_ne!(
        fresh.save_state().expect("fresh replacement checkpoint"),
        fresh_donor_state,
        "Fresh drops the donor's active cycle and RNG progress"
    );
}

#[test]
fn appliance_preserve_transfers_gas_dryer_cycle_clock_and_rng_through_dwelling() {
    let target = "Clothes Dryer";
    let mut dwelling = active_clothes_dryer_dwelling();
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the dryer publishes its RNG stream state");
    assert!(
        before_rng.word_pos > 0,
        "the donor consumed stochastic start draws before the swap"
    );
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    let before_phase = equipment_by_name(&dwelling, target)
        .telemetry()
        .get(tk::CYCLE_PHASE)
        .expect("the donor publishes its cycle phase");
    assert!(before_phase > 0.0, "the donor is in an active cycle phase");

    let evicted = dwelling
        .replace_equipment_spec_with_options(
            target,
            clothes_dryer_spec(target, FuelType::Electric, 1_000.0),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve transfers the gas dryer's cycle to a heat-pump dryer");
    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(
        replacement.telemetry().get(tk::CYCLE_PHASE),
        Some(before_phase),
        "the replacement immediately reports the preserved cycle phase"
    );
    assert_eq!(
        replacement.rng_stream_state(),
        Some(before_rng),
        "the donor's stochastic stream identity and word position carry across"
    );
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "same-duration dryer continuity is bit-stable for the whole runtime state"
    );
    assert_eq!(
        evicted.save_state().expect("evicted checkpoint"),
        before_state,
        "the evicted donor stays untouched"
    );
    dwelling
        .step()
        .expect("the preserved heat-pump dryer continues its cycle");

    let mut fresh_dwelling = active_clothes_dryer_dwelling();
    fresh_dwelling
        .replace_equipment_spec(
            target,
            clothes_dryer_spec(target, FuelType::Electric, 1_000.0),
        )
        .expect("the default Fresh replacement succeeds");
    let fresh = equipment_by_name(&fresh_dwelling, target);
    assert_eq!(
        fresh.telemetry().get(tk::CYCLE_PHASE),
        Some(0.0),
        "Fresh initializes the dryer idle"
    );
    assert_eq!(
        fresh.rng_stream_state().map(|state| state.word_pos),
        Some(0),
        "Fresh starts the replacement at the stream's step-0 position"
    );
}

#[test]
fn appliance_preserve_rejects_cross_appliance_swaps_atomically() {
    let range_target = "Cooking Range";
    let mut range = active_cooking_range_dwelling();
    let range_checkpoint = range.save_checkpoint().expect("range checkpoint before");
    let range_resolved = range.resolved_model().clone();
    let err = match range.replace_equipment_spec_with_options(
        range_target,
        clothes_dryer_spec(range_target, FuelType::Electric, 1_000.0),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a clothes dryer cannot preserve a cooking range's cycle"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("appliance") && text.contains("event-based load"),
        "the cross-appliance rejection names the incompatible donor family: {text}"
    );
    assert_eq!(
        range.save_checkpoint().expect("range checkpoint after"),
        range_checkpoint,
        "the rejected range-to-dryer preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(range.resolved_model(), &range_resolved);
    assert_eq!(
        equipment_by_name(&range, range_target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "EventBasedLoad"
    );

    let dryer_target = "Clothes Dryer";
    let mut dryer = active_clothes_dryer_dwelling();
    let dryer_checkpoint = dryer.save_checkpoint().expect("dryer checkpoint before");
    let dryer_resolved = dryer.resolved_model().clone();
    let err = match dryer.replace_equipment_spec_with_options(
        dryer_target,
        cooking_range_spec(dryer_target, FuelType::Electric, 1_800.0),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a cooking range cannot preserve a clothes dryer's cycle"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("appliance") && text.contains("wet appliance"),
        "the cross-appliance rejection names the incompatible donor family: {text}"
    );
    assert_eq!(
        dryer.save_checkpoint().expect("dryer checkpoint after"),
        dryer_checkpoint,
        "the rejected dryer-to-range preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(dryer.resolved_model(), &dryer_resolved);
    assert_eq!(
        equipment_by_name(&dryer, dryer_target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Clothes Dryer"
    );
}
