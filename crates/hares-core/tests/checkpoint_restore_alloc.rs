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
use hares_core::{CheckpointCodec, Dwelling, SNAPSHOT_MIN_FRAME_LEN};
use hares_equipment::DerUpdate;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    BusId, ControlSignal, EvConnectionState, OperatingMode, PriceSignal, ZoneId,
    telemetry_keys as tk,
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
    assert_eq!(checkpoint.format_version, 45);
    assert_eq!(hares_core::CHECKPOINT_VERSION, 45);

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

const BASE_KIVA_SIM_TOML: &str = "start_time = \"2023-01-01T00:00:00-07:00\"\n\
     duration = 3600\n\
     time_res = 900\n\
     warmup = \"disabled\"\n";

fn kiva_fixture_config(hpxml: &str, simulation_toml: &str) -> hares_core::DwellingConfig {
    use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
    use std::path::PathBuf;

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sim_config =
        SimulationConfig::from_toml(simulation_toml).expect("the simulation config parses");
    hares_core::DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples").join(hpxml)),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: hares_core::DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    }
}

fn kiva_dwelling_config(simulation_toml: &str) -> hares_core::DwellingConfig {
    kiva_fixture_config("base.xml", simulation_toml)
}

fn base_kiva_dwelling_config() -> hares_core::DwellingConfig {
    kiva_dwelling_config(BASE_KIVA_SIM_TOML)
}

fn kiva_checkpoint(
    hpxml: &str,
    simulation_toml: &str,
    steps: usize,
) -> hares_core::DwellingCheckpoint {
    let mut dwelling = Dwelling::from_config(kiva_fixture_config(hpxml, simulation_toml))
        .unwrap_or_else(|err| panic!("{hpxml}: build failed: {err}"));
    for step in 0..steps {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("{hpxml}: step {step} failed: {err}"));
    }
    dwelling
        .save_checkpoint()
        .unwrap_or_else(|err| panic!("{hpxml}: save checkpoint failed: {err}"))
}

/// The Phase-2 commit of a checkpoint carrying a Kiva-coupled conditioned
/// basement's 2D ground domain state allocates nothing: the soil cell
/// temperatures, pending interface temperatures and face boundaries are
/// staged in Phase 1 and swapped in Phase 2, leaving the restored dwelling
/// able to continue the Kiva foundation state.
#[test]
fn commit_prepared_restore_with_kiva_ground_domains_allocates_nothing() {
    let mut source = Dwelling::from_config(base_kiva_dwelling_config()).expect("build source");
    assert_eq!(
        source.thermal_solver().config().ground_domains.len(),
        1,
        "the conditioned-basement source carries a Kiva domain"
    );
    assert!(
        source.thermal_solver().config().ground_domains[0]
            .domain
            .below_grade_depth_m
            > 0.0
    );
    for _ in 0..2 {
        source.step().expect("source step");
    }
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");
    assert_eq!(checkpoint.thermal.ground_domains.len(), 1);

    let mut target = Dwelling::from_config(base_kiva_dwelling_config()).expect("build target");
    target.step().expect("target step");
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
        "the Phase-2 Kiva commit allocated {} times",
        after - before
    );
    assert_eq!(
        target
            .thermal_solver()
            .ground_domain(0)
            .expect("domain")
            .export_state(),
        source
            .thermal_solver()
            .ground_domain(0)
            .expect("domain")
            .export_state(),
        "the committed restore installs the saved soil and interface state"
    );
}

/// Representative two-step OCHRE dwelling checkpoints: the compact
/// conditioned-basement `base.xml` at 19 KiB with the multi-zone, weather-tick,
/// window glass-node input, and interior-exchange fields, the fixtures that
/// cross that floor, and the large multi-equipment homes. Each codec must reserve its
/// payload-proportional capacity tier once instead of growing through doubling
/// reallocations, with 512-byte JSON tiers above the floor and 2 KiB postcard
/// tiers above its 10 KiB floor.
const KIVA_NO_REPORT_CAPACITY_CASES: &[(&str, usize, usize)] = &[
    ("base.xml", 19 * 1024, 10 * 1024),
    (
        "base-appliances-dehumidifier.xml",
        20 * 1024 + 512,
        10 * 1024,
    ),
    ("base-pv.xml", 22 * 1024, 12 * 1024),
    ("base-dhw-multiple.xml", 23 * 1024 + 512, 12 * 1024),
    ("base-enclosure-garage.xml", 23 * 1024 + 512, 12 * 1024),
    (
        "base-foundation-basement-garage.xml",
        23 * 1024 + 512,
        12 * 1024,
    ),
    ("base-misc-loads-large-uncommon.xml", 30 * 1024, 14 * 1024),
    ("base-hvac-multiple.xml", 48 * 1024, 28 * 1024),
];

#[test]
fn to_json_bytes_and_postcard_payload_size_representative_kiva_checkpoints_without_doubling() {
    for &(fixture, json_capacity, postcard_capacity) in KIVA_NO_REPORT_CAPACITY_CASES {
        let checkpoint = kiva_checkpoint(fixture, BASE_KIVA_SIM_TOML, 2);
        assert!(
            checkpoint.reports.is_empty(),
            "{fixture}: precondition: no configured reports"
        );

        let json = checkpoint
            .to_json_bytes()
            .expect("serialize checkpoint to JSON bytes");
        assert!(
            json.len() <= json_capacity,
            "{fixture}: JSON checkpoint ({} bytes) must fit its {json_capacity}-byte tier",
            json.len()
        );
        assert_eq!(
            json.capacity(),
            json_capacity,
            "{fixture}: to_json_bytes reserved {} bytes for a {}-byte checkpoint; expected the \
             {json_capacity}-byte capacity tier (single allocation, no doubling)",
            json.capacity(),
            json.len()
        );

        let postcard = checkpoint
            .to_postcard_payload()
            .expect("serialize checkpoint to postcard payload");
        assert!(
            postcard.len() <= postcard_capacity,
            "{fixture}: postcard payload ({} bytes) must fit its {postcard_capacity}-byte tier",
            postcard.len()
        );
        assert_eq!(
            postcard.capacity(),
            postcard_capacity,
            "{fixture}: to_postcard_payload reserved {} bytes for a {}-byte payload; expected the \
             {postcard_capacity}-byte capacity tier (single allocation, no doubling)",
            postcard.capacity(),
            postcard.len()
        );

        let binary = checkpoint
            .to_bytes_with_codec(CheckpointCodec::Postcard)
            .expect("serialize checkpoint to binary frame");
        assert_eq!(
            binary.len(),
            postcard.len() + SNAPSHOT_MIN_FRAME_LEN,
            "{fixture}: the binary frame carries the postcard payload plus header and CRC"
        );
        assert_eq!(
            checkpoint.estimated_binary_frame_len(),
            postcard_capacity + SNAPSHOT_MIN_FRAME_LEN,
            "{fixture}: the binary frame estimate reserves the postcard tier plus the frame"
        );
        assert_eq!(
            binary.capacity(),
            checkpoint.estimated_binary_frame_len(),
            "{fixture}: to_bytes_with_codec reserved {} bytes for a {}-byte frame; expected one \
             pre-sized allocation with no doubling",
            binary.capacity(),
            binary.len()
        );
    }
}

/// The benchmark-shape `base.xml` dwelling (1 day at 900 s steps, no reports)
/// stays in the compact 19 KiB JSON floor tier in one allocation.
#[test]
fn benchmark_shape_base_checkpoint_stays_in_compact_json_capacity() {
    const BENCHMARK_SIM_TOML: &str = "start_time = \"2023-01-01T00:00:00-07:00\"\n\
         duration = 7200\n\
         time_res = 900\n\
         warmup = \"disabled\"\n";
    let mut dwelling =
        Dwelling::from_config(kiva_dwelling_config(BENCHMARK_SIM_TOML)).expect("build benchmark");
    for step in 0..8 {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("benchmark step {step} failed: {err}"));
    }
    let checkpoint = dwelling
        .save_checkpoint()
        .expect("save benchmark checkpoint");
    assert!(
        checkpoint.reports.is_empty(),
        "precondition: benchmark-shape checkpoint carries no reports"
    );

    let json = checkpoint
        .to_json_bytes()
        .expect("serialize benchmark checkpoint to JSON bytes");
    assert!(
        json.len() <= 19 * 1024,
        "benchmark-shape JSON checkpoint ({} bytes) must fit the compact tier",
        json.len()
    );
    assert_eq!(
        json.capacity(),
        19 * 1024,
        "benchmark-shape JSON checkpoint reserved {} bytes for {} bytes; expected the compact \
         19 KiB floor without realloc",
        json.capacity(),
        json.len()
    );
}

/// `validate_for_json` succeeds without allocating, and JSON serialization
/// allocates only the returned output buffer after its reusable scratch is
/// warm.
#[test]
fn kiva_json_validation_allocates_nothing_and_serialization_allocates_only_the_output() {
    let mut dwelling = Dwelling::from_config(base_kiva_dwelling_config()).expect("build dwelling");
    for _ in 0..2 {
        dwelling.step().expect("step");
    }
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");
    let expected_json = checkpoint
        .to_json_bytes()
        .expect("warm-up JSON serialization");

    checkpoint
        .validate_for_json()
        .expect("warm-up validation succeeds");
    let before = thread_allocations().expect("the counting allocator is installed");
    checkpoint
        .validate_for_json()
        .expect("steady-state validation succeeds");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        0,
        "validate_for_json success path allocated {} times",
        after - before
    );

    let before = thread_allocations().expect("the counting allocator is installed");
    let json = checkpoint
        .to_json_bytes()
        .expect("steady-state JSON serialization");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "to_json_bytes allocated {} times after warm-up; expected only the output Vec",
        after - before
    );
    assert_eq!(
        json, expected_json,
        "steady-state JSON serialization must emit identical wire bytes"
    );

    let expected_binary = checkpoint
        .to_bytes_with_codec(CheckpointCodec::Postcard)
        .expect("warm-up binary frame serialization");
    let before = thread_allocations().expect("the counting allocator is installed");
    let binary = checkpoint
        .to_bytes_with_codec(CheckpointCodec::Postcard)
        .expect("steady-state binary frame serialization");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "binary frame serialization allocated {} times after warm-up; expected only the output Vec",
        after - before
    );
    assert_eq!(binary, expected_binary);
    assert_eq!(
        binary.capacity(),
        checkpoint.estimated_binary_frame_len(),
        "the steady-state binary frame reserved its estimate once"
    );
}

/// A recorded tick is part of the serialized payload, so both codecs must
/// include it when presizing their output buffers.
#[test]
fn tick_checkpoint_serialization_allocates_only_output_buffers() {
    let mut checkpoint = kiva_checkpoint("base-hvac-multiple.xml", BASE_KIVA_SIM_TOML, 2);
    checkpoint.last_external_weather = Some(
        hares_input::WeatherTick::new(
            1_700_000_000,
            12.345678901234567,
            0.1234567890123456,
            320.123_456_789_012_3,
            410.123_456_789_012_3,
            85.12345678901234,
            3.1234567890123456,
        )
        .with_pressure_kpa(98.76543210987654)
        .with_dew_point_c(-1.2345678901234567)
        .with_sky_temp_c(-15.234567890123456)
        .with_opaque_sky_cover(3.1234567890123456),
    );

    let expected_json = checkpoint
        .to_json_bytes()
        .expect("warm up JSON serialization");
    let expected_postcard = checkpoint
        .to_postcard_payload()
        .expect("warm up postcard serialization");

    let before = thread_allocations().expect("the counting allocator is installed");
    let json = checkpoint
        .to_json_bytes()
        .expect("serialize tick checkpoint to JSON");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "JSON serialization allocated {} times after warm-up; expected only the output Vec",
        after - before
    );
    assert_eq!(json, expected_json);

    let before = thread_allocations().expect("the counting allocator is installed");
    let postcard = checkpoint
        .to_postcard_payload()
        .expect("serialize tick checkpoint to postcard");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "postcard serialization allocated {} times after warm-up; expected only the output Vec",
        after - before
    );
    assert_eq!(postcard, expected_postcard);
}

/// Report-carrying checkpoints add row streams whose size varies with the
/// dwelling's report columns as well as its equipment; the same capacity tiers
/// must cover both codecs in one allocation. The tiers are measured on the
/// live tree after the two-sided StarMesh interior TARP projection and the
/// exact-T^4 interior longwave with dynamic ISO 15099 window convection
/// glass-node input columns.
const KIVA_REPORT_CAPACITY_CASES: &[(&str, usize, usize)] = &[
    ("base.xml", 20 * 1024 + 512, 10 * 1024),
    ("base-pv.xml", 23 * 1024, 12 * 1024),
    (
        "base-misc-loads-large-uncommon.xml",
        32 * 1024 + 512,
        16 * 1024,
    ),
    ("base-hvac-multiple.xml", 49 * 1024 + 512, 30 * 1024),
];

const BASE_KIVA_REPORT_TOML: &str = "start_time = \"2023-01-01T00:00:00-07:00\"\n\
     duration = 7200\n\
     time_res = 900\n\
     warmup = \"disabled\"\n\
     \n\
     [[reports]]\n\
     name = \"frame\"\n\
     selection = { verbosity = 0 }\n\
     destination = \"memory\"\n";

#[test]
fn to_json_bytes_and_postcard_payload_size_representative_report_checkpoints_without_doubling() {
    for &(fixture, json_capacity, postcard_capacity) in KIVA_REPORT_CAPACITY_CASES {
        let checkpoint = kiva_checkpoint(fixture, BASE_KIVA_REPORT_TOML, 8);
        assert_eq!(
            checkpoint.reports.len(),
            1,
            "{fixture}: precondition: the checkpoint carries the configured memory report"
        );

        let json = checkpoint
            .to_json_bytes()
            .expect("serialize checkpoint to JSON bytes");
        assert!(
            json.len() > 18 * 1024 + 512,
            "{fixture}: precondition: report-carrying checkpoint ({} bytes) exceeds the no-report \
             18.5 KiB floor",
            json.len()
        );
        assert!(
            json.len() <= json_capacity,
            "{fixture}: report JSON checkpoint ({} bytes) must fit its {json_capacity}-byte tier",
            json.len()
        );
        assert_eq!(
            json.capacity(),
            json_capacity,
            "{fixture}: to_json_bytes reserved {} bytes for a {}-byte report checkpoint; expected \
             the {json_capacity}-byte capacity tier (single allocation, no doubling)",
            json.capacity(),
            json.len()
        );

        let postcard = checkpoint
            .to_postcard_payload()
            .expect("serialize checkpoint to postcard payload");
        assert!(
            postcard.len() <= postcard_capacity,
            "{fixture}: report postcard payload ({} bytes) must fit its {postcard_capacity}-byte \
             tier",
            postcard.len()
        );
        assert_eq!(
            postcard.capacity(),
            postcard_capacity,
            "{fixture}: to_postcard_payload reserved {} bytes for a {}-byte report payload; \
             expected the {postcard_capacity}-byte capacity tier (single allocation, no doubling)",
            postcard.capacity(),
            postcard.len()
        );

        let binary = checkpoint
            .to_bytes_with_codec(CheckpointCodec::Postcard)
            .expect("serialize report checkpoint to binary frame");
        assert_eq!(
            binary.len(),
            postcard.len() + SNAPSHOT_MIN_FRAME_LEN,
            "{fixture}: the report binary frame carries the postcard payload plus header and CRC"
        );
        assert_eq!(
            checkpoint.estimated_binary_frame_len(),
            postcard_capacity + SNAPSHOT_MIN_FRAME_LEN,
            "{fixture}: the report binary frame estimate reserves the postcard tier plus the frame"
        );
        assert_eq!(
            binary.capacity(),
            checkpoint.estimated_binary_frame_len(),
            "{fixture}: to_bytes_with_codec reserved {} bytes for a {}-byte report frame; expected \
             one pre-sized allocation with no doubling",
            binary.capacity(),
            binary.len()
        );
    }
}

/// Validating a real Kiva-coupled dwelling's thermal snapshot allocates
/// nothing on the success path, and restoring from that checkpoint produces a
/// bit-identical continuation independent of the source dwelling.
#[test]
fn kiva_thermal_snapshot_validation_allocates_nothing_and_restore_matches_source() {
    let mut source = Dwelling::from_config(base_kiva_dwelling_config()).expect("build source");
    for _ in 0..2 {
        source.step().expect("source step");
    }
    let checkpoint = source.save_checkpoint().expect("save checkpoint");
    assert_eq!(
        checkpoint.thermal.ground_domains.len(),
        1,
        "precondition: base.xml carries one conditioned-basement Kiva domain"
    );
    assert_eq!(
        checkpoint.thermal.last_coupling.len(),
        2,
        "precondition: base.xml exercises two-column Woodbury validation"
    );

    let mut target = Dwelling::from_config(base_kiva_dwelling_config()).expect("build target");
    target.step().expect("target step");

    // Measure validate_snapshot on the real base.xml thermal snapshot.
    let before = thread_allocations().expect("the counting allocator is installed");
    target
        .thermal_solver()
        .validate_snapshot(&checkpoint.thermal)
        .expect("valid thermal snapshot must pass");
    let after = thread_allocations().expect("the counting allocator is installed");
    let validate_allocs = after - before;

    // Complete the two-phase restore and verify bit-identical continuation
    // against the uninterrupted source dwelling.
    let runtime = target.save_runtime_state();
    let prepared = target
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .expect("prepare restore");
    target.commit_prepared_restore(prepared);

    for step in 0..2 {
        source
            .step()
            .unwrap_or_else(|err| panic!("source post-checkpoint step {step} failed: {err}"));
        target
            .step()
            .unwrap_or_else(|err| panic!("target post-restore step {step} failed: {err}"));
        let mut target_temps: Vec<(hares_types::ZoneId, u64)> = target
            .thermal_solver()
            .zone_temperatures_c()
            .into_iter()
            .map(|(z, t)| (z, t.to_bits()))
            .collect();
        target_temps.sort_by_key(|&(z, _)| z);
        let mut source_temps: Vec<(hares_types::ZoneId, u64)> = source
            .thermal_solver()
            .zone_temperatures_c()
            .into_iter()
            .map(|(z, t)| (z, t.to_bits()))
            .collect();
        source_temps.sort_by_key(|&(z, _)| z);
        assert_eq!(
            target_temps, source_temps,
            "post-restore step {step}: zone temperatures must match source bit-for-bit"
        );
        assert_eq!(
            target
                .thermal_solver()
                .ground_domain(0)
                .expect("target domain 0")
                .export_state(),
            source
                .thermal_solver()
                .ground_domain(0)
                .expect("source domain 0")
                .export_state(),
            "post-restore step {step}: Kiva ground state must match source bit-for-bit"
        );
    }

    assert_eq!(
        validate_allocs,
        0,
        "ThermalSolver::validate_snapshot allocated {validate_allocs} times on base.xml \
         (ground_domains={}, interior_surface_temps={}, last_coupling={}); expected 0",
        checkpoint.thermal.ground_domains.len(),
        checkpoint.thermal.interior_surface_temps.len(),
        checkpoint.thermal.last_coupling.len()
    );
}

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

/// A multi-zone checkpoint carrying doorway mixing, a secondary-zone fan
/// flow, metrics, and a memory report still serializes in one allocation on
/// both codecs: the payload fits its reserved tier and the postcard capacity
/// equals the checkpoint's own initial tier.
#[test]
fn multi_zone_checkpoint_json_and_postcard_fit_their_reserved_tiers_in_one_allocation() {
    use multizone_fixture::{frame_report, multizone_config};

    let mut config = multizone_config(2, true, vec![frame_report(7)]);
    let hares_input::InputSource::Text(xml) = &config.hpxml else {
        panic!("the fixture carries text HPXML");
    };
    let second_fan = r#"<VentilationFan>
                  <SystemIdentifier id='SecondVentilationFan'/>
                  <FanType>exhaust only</FanType>
                  <RatedFlowRate>30.0</RatedFlowRate>
                  <HoursInOperation>24.0</HoursInOperation>
                  <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                  <AttachedToZone idref="sunroom"/>
                  <FanPower>10.0</FanPower>
                </VentilationFan>"#;
    let patched_xml = xml.replace(
        "</VentilationFans>",
        &format!("{second_fan}\n            </VentilationFans>"),
    );
    assert_ne!(
        patched_xml,
        xml.as_ref(),
        "the fixture carries VentilationFans"
    );
    config.hpxml = hares_input::InputSource::Text(Arc::from(patched_xml));

    let hares_input::InputSource::Text(manifest) = config
        .zone_manifest
        .as_ref()
        .expect("the fixture carries a manifest")
    else {
        panic!("the fixture manifest is inline text");
    };
    let patched_manifest = format!(
        "{manifest}\n[[hvac_bindings]]\nequipment = \"SecondVentilationFan\"\nzone_key = \"sunroom\"\n"
    );
    config.zone_manifest = Some(hares_input::InputSource::Text(Arc::from(patched_manifest)));

    let mut dwelling = Dwelling::from_config(config).expect("the multi-zone dwelling builds");
    for _ in 0..2 {
        dwelling.step().expect("the multi-zone dwelling steps");
    }
    let mut checkpoint = dwelling
        .save_checkpoint()
        .expect("the multi-zone checkpoint saves");
    checkpoint.health.warmup = hares_core::health::WarmupOutcome::Ran {
        days_run: 2,
        converged: false,
        residuals: Some(hares_core::health::WarmupResiduals {
            worst_zone: ZoneId(1),
            max_temperature_c: 0.1,
            min_temperature_c: 0.2,
            heating_load: 0.3,
            cooling_load: 0.4,
            failing_zones: vec![
                hares_core::health::WarmupZoneResiduals {
                    zone: ZoneId(1),
                    max_temperature_c: 0.1,
                    min_temperature_c: 0.2,
                    heating_load: 0.3,
                    cooling_load: 0.4,
                    failed_checks: vec![
                        hares_core::health::WarmupCheck::MaxTemperature,
                        hares_core::health::WarmupCheck::HeatingLoad,
                    ],
                },
                hares_core::health::WarmupZoneResiduals {
                    zone: ZoneId(2),
                    max_temperature_c: 0.5,
                    min_temperature_c: 0.6,
                    heating_load: 0.7,
                    cooling_load: 0.8,
                    failed_checks: vec![
                        hares_core::health::WarmupCheck::MinTemperature,
                        hares_core::health::WarmupCheck::CoolingLoad,
                    ],
                },
            ],
        }),
    };
    assert!(
        !checkpoint.thermal.last_mixing.is_empty(),
        "precondition: the open doorway records mixing state"
    );
    assert!(
        !checkpoint.thermal.zone_ventilation_flow_m3_s.is_empty(),
        "precondition: the secondary-zone fan records a per-zone flow"
    );
    let metrics = checkpoint
        .metrics
        .as_ref()
        .expect("precondition: the run requested metrics");
    assert!(!metrics.plan.zone_inputs.is_empty());
    assert!(!metrics.accumulators.zone_accumulators.is_empty());
    assert_eq!(
        checkpoint.reports.len(),
        1,
        "precondition: the checkpoint carries the configured memory report"
    );

    let warm_json = checkpoint
        .to_json_bytes()
        .expect("the multi-zone checkpoint serializes to JSON");
    assert!(
        warm_json.len() <= warm_json.capacity(),
        "JSON payload {} bytes must fit its reserved capacity {}",
        warm_json.len(),
        warm_json.capacity()
    );
    let before = thread_allocations().expect("the counting allocator is installed");
    let json = checkpoint
        .to_json_bytes()
        .expect("the multi-zone checkpoint serializes to JSON");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "JSON serialization allocated {} times; the reserved tier must need only the output buffer",
        after - before
    );
    assert_eq!(json, warm_json);
    assert!(
        json.len() <= json.capacity(),
        "JSON payload {} bytes must fit its reserved capacity {}",
        json.len(),
        json.capacity()
    );
    assert_eq!(json.capacity(), warm_json.capacity());

    let warm_postcard = checkpoint
        .to_postcard_payload()
        .expect("the multi-zone checkpoint serializes to postcard");
    assert!(
        warm_postcard.len() <= warm_postcard.capacity(),
        "postcard payload {} bytes must fit its reserved capacity {}",
        warm_postcard.len(),
        warm_postcard.capacity()
    );
    let before = thread_allocations().expect("the counting allocator is installed");
    let postcard = checkpoint
        .to_postcard_payload()
        .expect("the multi-zone checkpoint serializes to postcard");
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after - before,
        1,
        "postcard serialization allocated {} times; the reserved tier must need only the output buffer",
        after - before
    );
    assert_eq!(postcard, warm_postcard);
    assert!(
        postcard.len() <= postcard.capacity(),
        "postcard payload {} bytes must fit its reserved capacity {}",
        postcard.len(),
        postcard.capacity()
    );
    assert_eq!(
        postcard.capacity(),
        checkpoint.postcard_initial_capacity(0),
        "postcard serialization must reserve exactly the checkpoint's initial capacity tier"
    );
}
