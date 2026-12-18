#![cfg(not(feature = "observe"))]
//! The two-phase restore's allocation assertions: the fleet's parallel
//! restore runs every home's `prepare_checkpoint_restore` and then, once
//! every home has staged, its `commit_prepared_restore` behind one barrier.
//! The commit's contract is that it moves, swaps and assigns only: every
//! allocation and derivation (the restored solvers, the rebuilt humidity and
//! shift-register maps, the filtered telemetry snapshots, the derived island
//! imbalance, the bucketed dispatch queues and the composed replay blockers)
//! happens in Phase 1, off to the side. The restored dispatcher must also
//! retain its construction capacity for the next caller-queued control.
//!
//! The counter is the workspace's shared counting allocator (the per-thread
//! call counter; deallocation does not decrement), installed by this test
//! binary alone. Each window between two reads covers one operation, so its
//! delta is that operation's exact allocation count, pinned at zero rather
//! than a threshold.

use std::sync::Arc;

use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
use hares_core::Dwelling;
use hares_equipment::DerUpdate;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    BusId, ControlSignal, EvConnectionState, OperatingMode, PriceSignal, telemetry_keys as tk,
};
use serde_json::json;

mod common;
use common::multi_der_names;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn commit_prepared_restore_allocates_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("restore-alloc.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 7331, 12_000, Some(0));

    let mut source = Dwelling::from_toml_config(&toml_path).expect("build source");
    for _ in 0..3 {
        source.step().expect("source step");
    }
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");

    let mut target = Dwelling::from_toml_config(&toml_path).expect("build target");
    target.step().expect("target step");
    target.set_grid_voltage(0.95).expect("voltage override");
    target.set_frequency(59.5).expect("frequency override");
    target.set_price_signal(PriceSignal {
        electricity_price: Some(0.2),
        export_price: Some(0.05),
        ghg_intensity: Some(0.4),
    });
    let runtime = target.save_runtime_state();
    let prepared = target
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .expect("prepare the restore");

    let before = thread_allocations().expect("the counting allocator is installed");
    target.commit_prepared_restore(prepared);
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the Phase-2 commit allocated {} times: it must move, swap and assign only, \
         with every allocation and derivation staged in Phase 1",
        after - before,
    );
}

fn dispatch_request() -> DispatchRequest {
    DispatchRequest {
        target: DispatchTarget::ByName(Arc::from("scheduled load")),
        signal: ControlSignal::PowerSetpoint {
            active_power_w: 100.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
        priority: PriorityTier::Schedule,
    }
}

/// Restoring empty pending queues must not throw away their construction
/// capacity: the first control queued after a restore reuses the same
/// dispatcher storage it would have had in the uninterrupted run.
#[test]
fn restored_empty_dispatch_queue_reuses_its_construction_capacity() {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join("restore-dispatch-alloc.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 7331, 12_000, Some(0));

    let mut source = Dwelling::from_toml_config(&toml_path).expect("build source");
    common::add_scheduled_load(
        &mut source,
        "scheduled load",
        100.0,
        BusId::MAIN,
        "Lighting",
    );
    source.step().expect("source step");
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");

    let mut target = Dwelling::from_toml_config(&toml_path).expect("build target");
    common::add_scheduled_load(
        &mut target,
        "scheduled load",
        100.0,
        BusId::MAIN,
        "Lighting",
    );
    target.queue_dispatch(dispatch_request());
    target.step().expect("drain the target's queue");
    let runtime = target.save_runtime_state();
    assert!(runtime.pending_dispatch.is_empty());
    let prepared = target
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .expect("prepare the restore");
    target.commit_prepared_restore(prepared);

    let request = dispatch_request();
    let before = thread_allocations().expect("the counting allocator is installed");
    target.queue_dispatch(request);
    let after = thread_allocations().expect("the counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "the first post-restore dispatch allocated {} times: the restored empty tier \
         must retain the construction-time queue capacity",
        after - before,
    );
}

fn multi_der_config(profile: &serde_json::Value) -> hares_core::DwellingConfig {
    common::cz6b_der_config(
        common::multi_der_simulation_config("2023-06-01T12:00:00-07:00", 3600, 900),
        Some(common::multi_der_overrides(profile)),
    )
}

fn updated_settings() -> hares_equipment::Der1547Settings {
    serde_json::from_value(json!({
        "category": "III",
        "volt_watt": {"open_loop_response_time_s": 0.0},
        "priority": "Watt",
    }))
    .expect("the replacement settings parse")
}

fn update_all_ders(dwelling: &mut Dwelling, names: &(String, String, String)) {
    let settings = updated_settings();
    for (name, capacity_va) in [(&names.0, 5200.0), (&names.1, 7200.0), (&names.2, 6600.0)] {
        assert!(
            dwelling
                .update_der(
                    name,
                    &DerUpdate {
                        inverter_capacity_va: Some(capacity_va),
                        der_1547: Some(Some(settings.clone())),
                    },
                )
                .expect("the combined DER update succeeds"),
            "{name}: the update changes state"
        );
    }
}

fn resolved_der_metadata(
    dwelling: &Dwelling,
) -> Vec<(
    String,
    Option<f64>,
    Option<hares_core::resolved::ResolvedDer1547>,
)> {
    dwelling
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| {
            (
                entry.name.clone(),
                entry.inverter_capacity_va,
                entry.der_1547,
            )
        })
        .collect()
}

fn live_der_metadata(
    dwelling: &Dwelling,
) -> Vec<(
    String,
    Option<f64>,
    Option<hares_core::resolved::ResolvedDer1547>,
)> {
    dwelling
        .equipment()
        .iter()
        .map(|eq| {
            (
                eq.descriptor().name.clone(),
                eq.inverter_capacity_va(),
                eq.resolved_der(),
            )
        })
        .collect()
}

fn equipment_blobs(dwelling: &Dwelling) -> Vec<Vec<u8>> {
    dwelling
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect()
}

/// The Phase-2 commit installs post-`update_der` DER metadata staged in
/// Phase 1 with zero allocations, and both the resolved read-back and the
/// live equipment report the checkpointed ratings and controllers.
#[test]
fn commit_prepared_restore_with_post_update_der_state_allocates_nothing() {
    let profile = common::der_voltage_profile(0.0);
    let config = multi_der_config(&profile);
    let mut source = Dwelling::from_config(config.clone()).expect("build source");
    for _ in 0..2 {
        source.step().expect("source step");
    }
    let names = multi_der_names(&source);
    update_all_ders(&mut source, &names);
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");
    assert_eq!(checkpoint.format_version, 35);
    assert_eq!(hares_core::CHECKPOINT_VERSION, 35);

    let expected_resolved = resolved_der_metadata(&source);
    let expected_live = live_der_metadata(&source);

    let mut target = Dwelling::from_config(config).expect("build target");
    target.step().expect("target step");
    let target_names = multi_der_names(&target);
    target
        .update_der(
            &target_names.0,
            &DerUpdate {
                inverter_capacity_va: Some(5555.0),
                der_1547: Some(Some(updated_settings())),
            },
        )
        .expect("the target takes a different live DER state");
    let target_parameters: Vec<_> = target
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();
    let runtime = target.save_runtime_state();
    let prepared = target
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .expect("prepare the restore");
    assert_ne!(
        resolved_der_metadata(&target),
        expected_resolved,
        "Phase 1 stages the metadata without applying it to the resolved model"
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    target.commit_prepared_restore(prepared);
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "the Phase-2 commit allocated {} times while installing the staged DER metadata",
        after - before,
    );
    assert_eq!(resolved_der_metadata(&target), expected_resolved);
    assert_eq!(live_der_metadata(&target), expected_live);
    let restored_parameters: Vec<_> = target
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();
    assert_eq!(
        restored_parameters, target_parameters,
        "the commit leaves the resolved parameters untouched"
    );
}

/// `load_checkpoint` restores post-`update_der` live ratings and controller
/// state and refreshes the resolved read-back from them, while a malformed
/// checkpoint is rejected before mutating the target's DER state.
#[test]
fn checkpoint_load_refreshes_post_update_der_metadata_atomically() {
    let profile = common::der_voltage_profile(0.0);
    let config = multi_der_config(&profile);
    let mut source = Dwelling::from_config(config.clone()).expect("build source");
    for _ in 0..2 {
        source.step().expect("source step");
    }
    let names = multi_der_names(&source);
    update_all_ders(&mut source, &names);
    source.step().expect("the updated controller steps");
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");
    let expected_blobs = equipment_blobs(&source);
    let expected_resolved = resolved_der_metadata(&source);

    let mut target = Dwelling::from_config(config).expect("build target");
    target.step().expect("target step");
    let target_names = multi_der_names(&target);
    target
        .update_der(
            &target_names.0,
            &DerUpdate {
                inverter_capacity_va: Some(5555.0),
                der_1547: Some(Some(updated_settings())),
            },
        )
        .expect("the target takes a different live DER state");

    target
        .load_checkpoint(checkpoint.clone())
        .expect("the checkpoint restores");
    assert_eq!(resolved_der_metadata(&target), expected_resolved);
    assert_eq!(live_der_metadata(&source), live_der_metadata(&target));
    assert_eq!(equipment_blobs(&target), expected_blobs);

    // A checkpoint whose equipment blob cannot load is rejected before the
    // target's DER state or resolved metadata moves.
    let pv_name = names.0.clone();
    let mut corrupt = checkpoint;
    corrupt
        .equipment_states
        .iter_mut()
        .find(|state| state.name == pv_name)
        .expect("the checkpoint carries PV state")
        .blob = vec![0xFF; 8];
    let blobs_before = equipment_blobs(&target);
    let resolved_before = target.resolved_model().clone();
    target
        .load_checkpoint(corrupt)
        .expect_err("the corrupt equipment blob refuses the restore");
    assert_eq!(target.resolved_model(), &resolved_before);
    assert_eq!(resolved_der_metadata(&target), expected_resolved);
    assert_eq!(equipment_blobs(&target), blobs_before);
}

/// A refused checkpoint restore must roll back live equipment telemetry, core
/// output, and operating mode bit-for-bit identically, even when between-step
/// controls put an EV off-home or disconnected a non-idle Battery (whose
/// persisted checkpoints normalize those outputs).
#[test]
fn failed_restore_rollback_preserves_live_ev_and_battery_published_state() {
    let profile = common::der_voltage_profile(0.0);
    let mut dwelling =
        common::build_multi_der_dwelling("2023-06-01T12:00:00-07:00", 3600, 900, &profile);
    let names = common::multi_der_names(&dwelling);
    let pv_name = names.0.clone();
    let bat_name = names.1.clone();
    let ev_name = names.2.clone();

    // Drive active power on both Battery (discharging from full SOC) and EV
    // (V2G export).
    dwelling
        .apply_control_validated(
            &bat_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the Battery setpoint is accepted");
    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the EV export setpoint is accepted");
    dwelling.step().expect("the active step runs");

    // Apply supported between-step disconnect controls on both EV and Battery;
    // their live published step outcomes remain in telemetry and core_output.
    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            },
            None,
        )
        .expect("the EV disconnects");
    dwelling
        .apply_control_validated(
            &bat_name,
            ControlSignal::GridConnect { connected: false },
            None,
        )
        .expect("the Battery disconnects");

    let live_snapshot =
        |dw: &Dwelling| -> Vec<(String, hares_types::Telemetry, hares_types::CoreOutput)> {
            dw.equipment()
                .iter()
                .map(|eq| {
                    (
                        eq.descriptor().name.clone(),
                        eq.telemetry().clone(),
                        eq.core_output().clone(),
                    )
                })
                .collect()
        };

    let before = live_snapshot(&dwelling);
    let ev_before = before.iter().find(|(n, _, _)| n == &ev_name).unwrap();
    assert_eq!(
        (
            ev_before.1.get(tk::ACTIVE_POWER_KW),
            ev_before.1.get(tk::V2L_ACTIVE),
            ev_before.1.get(tk::V2L_POWER_KW),
        ),
        (Some(-3000.0), Some(1.0), Some(3000.0)),
        "precondition: EV publishes its V2G export before the failed restore"
    );
    let bat_before = before.iter().find(|(n, _, _)| n == &bat_name).unwrap();
    assert!(
        bat_before.1.get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) < -1000.0,
        "precondition: Battery publishes its active discharge before the failed restore"
    );
    assert_eq!(
        bat_before.2.state.operating_mode,
        Some(OperatingMode::Discharging),
        "precondition: Battery core_output holds its active mode"
    );
    let vent_before = before
        .iter()
        .find(|(n, _, _)| n.contains("Ventilation"))
        .expect("precondition: Ventilation equipment present on roster");
    assert!(
        vent_before.1.get(tk::FAN_POWER_W).unwrap_or(0.0) > 0.0,
        "precondition: Ventilation fan is running before the failed restore"
    );

    // Corrupt PV's blob so Phase 1 fails and rolls back every equipment.
    let mut checkpoint = dwelling.save_checkpoint().expect("save");
    checkpoint
        .equipment_states
        .iter_mut()
        .find(|state| state.name == pv_name)
        .expect("PV state present")
        .blob = vec![0xFF; 8];
    dwelling
        .load_checkpoint(checkpoint)
        .expect_err("the corrupt checkpoint is refused");

    let after = live_snapshot(&dwelling);
    assert_eq!(
        after, before,
        "a refused restore must leave live telemetry and core_output unchanged across every equipment"
    );
}

/// A refused checkpoint restore preserves every equipment's live `core_output`
/// and telemetry across the full multi-DER roster (Ventilation, HVAC,
/// EventBasedLoad, WetAppliance, WaterHeater, PV, Battery, EV).
#[test]
fn refused_restore_preserves_every_equipment_core_output() {
    let profile = common::der_voltage_profile(0.0);
    let mut dwelling =
        common::build_multi_der_dwelling("2023-06-01T12:00:00-07:00", 3600, 900, &profile);
    let names = common::multi_der_names(&dwelling);
    let pv_name = names.0.clone();

    dwelling.step().expect("the step runs");

    let snapshot =
        |dw: &Dwelling| -> Vec<(String, hares_types::CoreOutput, hares_types::Telemetry)> {
            dw.equipment()
                .iter()
                .map(|eq| {
                    (
                        eq.descriptor().name.clone(),
                        eq.core_output().clone(),
                        eq.telemetry().clone(),
                    )
                })
                .collect()
        };
    let before = snapshot(&dwelling);
    assert!(
        before.len() > 3,
        "precondition: full dwelling includes non-DER equipment alongside DERs"
    );

    let mut checkpoint = dwelling.save_checkpoint().expect("save");
    checkpoint
        .equipment_states
        .iter_mut()
        .find(|state| state.name == pv_name)
        .expect("PV state present")
        .blob = vec![0xFF; 8];
    dwelling
        .load_checkpoint(checkpoint)
        .expect_err("the corrupt checkpoint is refused");

    let after = snapshot(&dwelling);
    assert_eq!(
        after, before,
        "refused restore must preserve every equipment's live core_output and telemetry"
    );
}
