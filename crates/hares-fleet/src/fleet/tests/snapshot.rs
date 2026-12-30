//! Behavioral tests for the fleet snapshot wire format and atomic restore:
//! full and subset round-trips, counterfactual twin parity, rollback,
//! poisoning, reseed determinism, and the fail-closed wire matrix.

use super::*;
use crate::FleetSnapshot;
use hares_core::ActorInterest;
use hares_equipment::DerUpdate;
use hares_types::AcrossHomes;
use serde_json::json;

fn build_fleet(dir: &Path, count: usize, n_threads: usize) -> SteppableFleet {
    build_fleet_with_overrides(dir, count, n_threads, None)
}

/// As [`build_fleet`], with each home's resistance water heater declaring an
/// explicit 230 V branch circuit that stays compatible with the default
/// 120/240 V service and rejects an incompatible restored service.
fn build_fleet_with_branch_circuits(dir: &Path, count: usize, n_threads: usize) -> SteppableFleet {
    build_fleet_with_overrides(
        dir,
        count,
        n_threads,
        Some(json!({
            "Electric Resistance Water Heater": {
                "element_priority_mode": "Simultaneous",
                "heating_capacity_w": 4500.0,
                "branch_circuit": {
                    "breaker_a": 16,
                    "voltage_v": 230.0,
                    "phase_count": 1,
                    "continuous_derate": 1.0
                }
            }
        })),
    )
}

fn build_fleet_with_overrides(
    dir: &Path,
    count: usize,
    n_threads: usize,
    overrides: Option<serde_json::Value>,
) -> SteppableFleet {
    build_fleet_with_profile_and_overrides(
        dir,
        count,
        n_threads,
        hares_input::PhysicsProfile::default(),
        overrides,
    )
}

fn build_fleet_with_profile_and_overrides(
    dir: &Path,
    count: usize,
    n_threads: usize,
    physics_profile: hares_input::PhysicsProfile,
    overrides: Option<serde_json::Value>,
) -> SteppableFleet {
    let mut configs = build_valid_configs(dir, count);
    // A checkpoint carries no file or callback state, so the fixture's
    // reports restore only from memory destinations.
    for config in &mut configs {
        for report in &mut config.settings.sim_config.reports {
            report.destination = hares_input::Destination::Memory;
        }
        config.settings.sim_config.physics_profile = physics_profile;
        config.settings.overrides = overrides.clone();
    }
    let (fleet, errors) =
        SteppableFleet::from_configs(configs, n_threads).expect("build steppable fleet");
    assert!(errors.is_empty(), "every fixture home builds");
    fleet
}

/// A stateful, interest-declaring actor whose per-step counter is published
/// and checkpointed: a restore that dropped its state diverges.
struct StepCounterActor {
    steps: u64,
    telemetry: Telemetry,
}

impl StepCounterActor {
    const NAME: &str = "snapshot_step_counter";
    const COLUMN: &str = "steps";

    const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::full(
        Self::COLUMN,
        Unit::Dimensionless,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Last,
        Sampling::InstantAtEnd,
        "the actor's per-step counter",
    )];

    fn new() -> Self {
        Self {
            steps: 0,
            telemetry: Telemetry::from_fields(Self::OUTPUT_VARIABLES),
        }
    }
}

impl Actor for StepCounterActor {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn interests(&self) -> &[ActorInterest] {
        &[ActorInterest::PriceSignalChange]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {
        self.steps += 1;
        self.telemetry.set(Self::COLUMN, self.steps as f64);
    }

    fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
        Ok(self.steps.to_le_bytes().to_vec())
    }

    fn load_state(&mut self, data: &[u8]) -> std::result::Result<(), HaresError> {
        let bytes: [u8; 8] = data.try_into().map_err(|_| {
            HaresError::Control("snapshot_step_counter state must be 8 bytes".to_string())
        })?;
        self.steps = u64::from_le_bytes(bytes);
        self.telemetry.set(Self::COLUMN, self.steps as f64);
        Ok(())
    }
}

/// An actor that records which threads execute its checkpoint hook.
struct SaveThreadActor {
    callers: Arc<Mutex<Vec<thread::ThreadId>>>,
}

impl Actor for SaveThreadActor {
    fn name(&self) -> &str {
        "snapshot_save_thread"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}

    fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
        self.callers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(thread::current().id());
        Ok(Vec::new())
    }
}

/// An actor that panics when its checkpoint state loads: the Phase-1 fault
/// the fleet's panic isolation and fatal latch exist for.
struct PanicOnLoadActor;

impl Actor for PanicOnLoadActor {
    fn name(&self) -> &str {
        "snapshot_panic_on_load"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}

    fn load_state(&mut self, _data: &[u8]) -> std::result::Result<(), HaresError> {
        panic!("snapshot_panic_on_load refuses every load");
    }
}

/// An actor that panics when its checkpoint state saves: exercises panic
/// isolation on `SteppableFleet::snapshot` / `snapshot_state`.
struct PanicOnSaveActor;

impl Actor for PanicOnSaveActor {
    fn name(&self) -> &str {
        "snapshot_panic_on_save"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}

    fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
        panic!("snapshot_panic_on_save refuses every save");
    }
}

/// An actor whose checkpoint load fails after `fail_after` successful
/// loads: `fail_after = 0` fails the first (checkpoint) load and its own
/// rollback reload, and `fail_after = 1` fails only the rollback reload of
/// the pre-call blob. These are the two rollback-failure faults the fleet's
/// fatal latch exists for.
struct FailOnLoadActor {
    loads: u32,
    fail_after: u32,
}

impl Actor for FailOnLoadActor {
    fn name(&self) -> &str {
        "snapshot_fail_on_load"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}

    fn load_state(&mut self, _data: &[u8]) -> std::result::Result<(), HaresError> {
        if self.loads >= self.fail_after {
            return Err(HaresError::Control(
                "snapshot_fail_on_load refuses the load".to_string(),
            ));
        }
        self.loads += 1;
        Ok(())
    }
}

fn add_step_counter(fleet: &mut SteppableFleet) {
    for dwelling in &mut fleet.dwellings {
        dwelling
            .add_actor(Box::new(StepCounterActor::new()))
            .expect("the counter actor registers");
    }
}

fn step_counter(fleet: &SteppableFleet, dwelling_index: usize) -> u64 {
    let checkpoint = fleet.dwellings[dwelling_index]
        .save_checkpoint()
        .expect("the counter dwelling checkpoints");
    let state = checkpoint
        .actor_states
        .iter()
        .find(|state| state.name == StepCounterActor::NAME)
        .expect("the counter actor has checkpoint state");
    u64::from_le_bytes(
        state
            .blob
            .as_slice()
            .try_into()
            .expect("the counter state is eight bytes"),
    )
}

fn queued_setpoint() -> ControlSignal {
    ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(15.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    }
}

// ---------------------------------------------------------------------------
// Full and subset round-trips.
// ---------------------------------------------------------------------------

#[test]
fn snapshot_capture_uses_the_fleet_step_pool() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 8, 2);
    let callers = Arc::new(Mutex::new(Vec::new()));
    for dwelling in &mut fleet.dwellings {
        dwelling
            .add_actor(Box::new(SaveThreadActor {
                callers: Arc::clone(&callers),
            }))
            .expect("the thread-recording actor registers");
    }
    callers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();

    let caller = thread::current().id();
    fleet.snapshot_state(None).expect("the snapshot encodes");
    let callers = callers.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(callers.len(), 8, "every actor checkpoints once");
    assert!(
        callers.iter().any(|thread_id| *thread_id != caller),
        "multi-home capture runs on the fleet's worker pool"
    );
}

#[test]
fn snapshot_capture_rejects_a_non_finite_price_instead_of_emitting_an_undecodable_frame() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);
    fleet
        .set_price_signal_all(PriceSignal {
            electricity_price: Some(f64::NAN),
            export_price: None,
            ghg_intensity: None,
        })
        .expect("the Rust price setter accepts the signal");

    assert!(matches!(
        fleet.snapshot(None),
        Err(FleetError::SnapshotCapture { index: 0, .. })
    ));
    assert!(matches!(
        fleet.snapshot_state(None),
        Err(FleetError::SnapshotCapture { index: 0, .. })
    ));
}

#[test]
fn full_snapshot_round_trips_metadata_and_restores_physics() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 2);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }
    let expected = checkpoints(&fleet);

    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");
    let snapshot = FleetSnapshot::from_bytes(&bytes).expect("the snapshot decodes");
    assert_eq!(snapshot.fleet_len(), 3);
    assert_eq!(snapshot.current_step(), 3);
    assert_eq!(snapshot.total_steps(), fleet.total_steps());
    assert_eq!(
        snapshot.time_res_s().to_bits(),
        fleet.time_res_s().to_bits()
    );
    assert!(snapshot.is_full());
    assert!(!snapshot.is_empty());
    assert_eq!(snapshot.len(), 3);
    assert_eq!(snapshot.indices().collect::<Vec<_>>(), vec![0, 1, 2]);

    for _ in 0..4 {
        fleet.step().expect("steps run past the snapshot");
    }
    assert_eq!(fleet.current_step(), 7);

    fleet
        .restore_state(&bytes, None)
        .expect("the snapshot restores");
    assert_eq!(fleet.current_step(), 3);
    assert_eq!(checkpoints(&fleet), expected);
}

// `set_thermal_invariant_failure_for_test` is `#[cfg(any(test, debug_assertions))]`
// gated, so the test compiles only where the hook exists (test builds with
// debug assertions on, not the release-derived bench profile).
#[cfg(debug_assertions)]
#[test]
fn snapshot_refuses_a_dwelling_clock_behind_the_fleet_after_a_step_error() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);
    fleet.dwellings[1].set_thermal_invariant_failure_for_test();

    let results = fleet.step().expect("one home's error is per-dwelling");
    assert!(results[0].is_ok());
    assert!(matches!(results[1], Err(SimError::Engine { .. })));
    assert_eq!(fleet.current_step(), 1);
    assert_eq!(
        fleet.dwellings[1]
            .save_checkpoint()
            .expect("the failed home still checkpoints")
            .timestep_index,
        0,
        "the refused step does not advance the dwelling clock"
    );

    let err = fleet
        .snapshot(None)
        .map(|_| ())
        .expect_err("a frame cannot carry disagreement with the fleet clock");
    assert!(
        matches!(err, FleetError::SnapshotCapture { index: 1, .. }),
        "got: {err:?}"
    );
    assert!(matches!(
        fleet.snapshot_state(None),
        Err(FleetError::SnapshotCapture { index: 1, .. })
    ));
}

#[test]
fn same_step_subset_restore_touches_only_the_selected_dwelling() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }

    let subset = fleet
        .snapshot_state(Some(&[1]))
        .expect("the subset encodes");
    let checkpoints_before = checkpoints(&fleet);

    // Dirty an unselected home and the selected home: the restore must reset
    // only the selected home's runtime sidecar and leave every checkpoint,
    // and the unselected home's override, untouched.
    fleet
        .set_grid_voltage(0, 1.1)
        .expect("an unselected home's override");
    fleet
        .set_grid_voltage(1, 1.3)
        .expect("the selected home's override");

    fleet
        .restore_state(&subset, None)
        .expect("the subset restores");

    assert_eq!(fleet.current_step(), 3, "a subset restore keeps the step");
    assert_eq!(
        fleet.dwellings[1]
            .save_runtime_state()
            .grid_voltage_override_pu,
        None,
        "the selected home's runtime sidecar is restored"
    );
    assert_eq!(
        fleet.dwellings[0]
            .save_runtime_state()
            .grid_voltage_override_pu,
        Some(1.1),
        "the unselected home's override is untouched"
    );
    assert_eq!(
        checkpoints(&fleet),
        checkpoints_before,
        "no dwelling's checkpoint changed"
    );
}

#[test]
fn stale_step_subset_restore_is_rejected_without_mutation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }
    let subset = fleet
        .snapshot_state(Some(&[1]))
        .expect("the subset encodes");

    for _ in 0..2 {
        fleet.step().expect("steps run past the subset step");
    }
    let before = fleet.snapshot_state(None).expect("the fleet snapshots");

    let err = fleet
        .restore_state(&subset, None)
        .expect_err("a stale-step subset restore is refused");
    assert!(
        matches!(err, FleetError::SnapshotMismatch { .. }),
        "got: {err:?}"
    );
    assert_eq!(
        fleet.snapshot_state(None).expect("the fleet snapshots"),
        before,
        "the refused subset restore changes nothing"
    );
}

#[test]
fn unsorted_subset_indices_are_canonicalized_in_ascending_wire_order() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);

    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let bytes = fleet
        .snapshot_state(Some(&[2, 0]))
        .expect("the unsorted subset encodes");
    let snapshot = FleetSnapshot::from_bytes(&bytes).expect("the subset decodes");
    assert_eq!(snapshot.indices().collect::<Vec<_>>(), vec![0, 2]);
    assert!(!snapshot.is_full());
    assert_eq!(snapshot.len(), 2);

    // The canonical frame restores both selected homes in place.
    fleet
        .restore_state(&bytes, None)
        .expect("the canonicalized subset restores");
    assert_eq!(fleet.current_step(), 2);
}

#[test]
fn unfinishing_a_finished_fleet_resumes_stepping() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 2);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }
    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");

    while !fleet.is_finished() {
        fleet.step().expect("steps run to the end");
    }
    assert!(fleet.is_finished());

    fleet
        .restore_state(&bytes, None)
        .expect("the snapshot un-finishes the fleet");
    assert!(!fleet.is_finished());
    assert_eq!(fleet.current_step(), 3);
    let results = fleet.step().expect("the restored fleet steps on");
    assert!(results.iter().all(std::result::Result::is_ok));
}

// ---------------------------------------------------------------------------
// Atomic rollback and fatal poisoning.
// ---------------------------------------------------------------------------

#[test]
fn atomic_rollback_on_corrupt_inner_payload_leaves_fleet_unchanged() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 2);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }

    let mut snapshot = fleet.snapshot(None).expect("the snapshot captures");
    // A valid-CRC frame whose inner payload is corrupt: the checkpoint
    // decodes, but its equipment blob cannot load, so Phase 1 fails for the
    // middle and last homes.
    for index in [1, 2] {
        snapshot.entries[index].checkpoint.equipment_states[0].blob = vec![0xFF; 6];
    }
    let frame = snapshot.to_bytes().expect("the corrupt frame encodes");

    let before = fleet.snapshot_state(None).expect("the fleet snapshots");
    let err = fleet
        .restore_state(&frame, None)
        .expect_err("the corrupt inner payload refuses the restore");
    let FleetError::RestoreFailed { index, bldg_id, .. } = err else {
        panic!("expected a typed restore failure, got: {err:?}");
    };
    assert_eq!(index, 1, "the lowest failing index is reported");
    assert_eq!(bldg_id, fleet.bldg_id(1).expect("the home exists"));
    assert_eq!(
        fleet.snapshot_state(None).expect("the fleet snapshots"),
        before,
        "a typed restore failure rolls the whole fleet back unchanged"
    );
}

#[test]
fn phase_one_panic_latches_fatal_and_fails_closed() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 2);

    fleet.dwellings[0]
        .add_actor(Box::new(PanicOnLoadActor))
        .expect("the panicking actor registers");

    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");
    let observation = fleet
        .observation_plan(&["total_power_w".to_string()])
        .expect("the batch layout compiles before the fleet is poisoned");
    let action_plan = ActionPlan::compile(
        &[("MELs".to_string(), "fraction".to_string())],
        &HashMap::from([("MELs".to_string(), "LoadFraction".to_string())]),
        &[(0.0, 1.0)],
    )
    .expect("the batch action plan compiles");

    let err = fleet
        .restore_state(&bytes, None)
        .expect_err("the panicking load poisons the fleet");
    assert!(
        matches!(err, FleetError::CorruptedFleet { .. }),
        "got: {err:?}"
    );

    // Read-only diagnostics stay accessible.
    assert_eq!(fleet.len(), 2);
    assert_eq!(fleet.current_step(), 2);
    assert!(fleet.total_steps() > 0);
    assert!(fleet.time_res_s() > 0.0);
    assert!(!fleet.is_finished());
    assert_eq!(fleet.bldg_ids().len(), 2);
    assert!(fleet.telemetry(0).is_ok());
    assert!(fleet.equipment_descriptors(0).is_ok());

    // Every mutating, stepping, snapshot and restore call fails closed.
    let corrupted = |err: FleetError| matches!(err, FleetError::CorruptedFleet { .. });
    assert!(corrupted(fleet.step().expect_err("step fails closed")));
    let mut results = Vec::new();
    assert!(corrupted(
        fleet
            .step_into(&mut results)
            .expect_err("step_into fails closed")
    ));
    assert!(corrupted(
        fleet
            .set_grid_voltage_all(1.0)
            .expect_err("voltage fails closed")
    ));
    assert!(corrupted(
        fleet
            .set_grid_voltage(0, 1.0)
            .expect_err("per-dwelling voltage fails closed")
    ));
    assert!(corrupted(
        fleet
            .set_grid_voltages(&[1.0, 1.0])
            .expect_err("batch voltages fail closed")
    ));
    assert!(corrupted(
        fleet
            .set_frequency_all(60.0)
            .expect_err("frequency fails closed")
    ));
    assert!(corrupted(
        fleet
            .set_frequency(0, 60.0)
            .expect_err("per-dwelling frequency fails closed")
    ));
    assert!(corrupted(
        fleet
            .set_price_signal_all(PriceSignal::default())
            .expect_err("set_price_signal_all fails closed")
    ));
    assert!(corrupted(
        fleet
            .update_price_signal_all(PriceSignal::default())
            .expect_err("update_price_signal_all fails closed")
    ));
    assert!(corrupted(
        fleet
            .apply_control(0, "grid", ControlSignal::thermal_release())
            .expect_err("apply_control fails closed")
    ));
    let before_batch = checkpoints(&fleet);
    let step_before_batch = fleet.current_step();
    let mut batch_rows = vec![0.25; fleet.len()];
    let mut batch_scratch = BatchStepScratch::default();
    assert!(corrupted(
        fleet
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut batch_rows,
                }],
                None,
                Some((&action_plan, &[0.0, 0.0])),
                &mut batch_scratch,
            )
            .expect_err("batch stepping fails closed before applying its action rows")
    ));
    assert_eq!(checkpoints(&fleet), before_batch);
    assert_eq!(fleet.current_step(), step_before_batch);
    assert!(batch_rows.iter().all(|&value| value == 0.25));
    assert!(batch_scratch.failures().is_empty());
    assert!(corrupted(
        fleet.snapshot(None).expect_err("snapshot fails closed")
    ));
    assert!(corrupted(
        fleet
            .observation_plan(&["total_power_w".to_string()])
            .expect_err("observation planning fails closed")
    ));
    assert!(corrupted(
        fleet
            .snapshot_state(None)
            .expect_err("snapshot_state fails closed")
    ));
    assert!(corrupted(
        fleet
            .restore_state(&bytes, None)
            .expect_err("restore_state fails closed")
    ));
    let snapshot = FleetSnapshot::from_bytes(&bytes).expect("the frame decodes standalone");
    assert!(corrupted(
        fleet
            .restore(snapshot, None)
            .expect_err("typed restore fails closed")
    ));
}

// ---------------------------------------------------------------------------
// Rollback-failure poisoning.
// ---------------------------------------------------------------------------

#[test]
fn failed_rollback_latches_fatal_and_fails_closed() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);

    // Dwelling 0 prepares but cannot roll back; dwelling 1 fails Phase 1, so
    // the typed-error path rolls dwelling 0 back and the rollback failure
    // must latch the fleet fatal.
    fleet.dwellings[0]
        .add_actor(Box::new(FailOnLoadActor {
            loads: 0,
            fail_after: 1,
        }))
        .expect("the rollback-failure actor registers");
    for _ in 0..2 {
        fleet.step().expect("steps run");
    }

    let mut snapshot = fleet.snapshot(None).expect("the snapshot captures");
    snapshot.entries[1].checkpoint.equipment_states[0].blob = vec![0xFF; 6];
    let frame = snapshot.to_bytes().expect("the frame encodes");

    let err = fleet
        .restore_state(&frame, None)
        .expect_err("the failed rollback poisons the fleet");
    let FleetError::CorruptedFleet { message } = err else {
        panic!("expected a corrupted fleet, got: {err:?}");
    };
    assert!(
        message.contains("index 1") && message.contains("rollback of dwelling 0"),
        "the fatal cause retains the prepare failure and the rollback failure: {message}"
    );
    assert!(
        matches!(
            fleet.snapshot_state(None),
            Err(FleetError::CorruptedFleet { .. })
        ),
        "the poisoned fleet refuses further snapshots"
    );
}

#[test]
fn internal_rollback_failure_latches_fatal_and_fails_closed() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);

    // Dwelling 0's checkpoint load fails and its own pre-call reload fails
    // too, so Phase 1 leaves it inconsistent: the fleet must treat that as
    // fatal rather than as a clean restore failure.
    fleet.dwellings[0]
        .add_actor(Box::new(FailOnLoadActor {
            loads: 0,
            fail_after: 0,
        }))
        .expect("the failing-load actor registers");
    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");

    let err = fleet
        .restore_state(&bytes, None)
        .expect_err("the inconsistent dwelling poisons the fleet");
    assert!(
        matches!(err, FleetError::CorruptedFleet { .. }),
        "got: {err:?}"
    );
    assert!(
        matches!(
            fleet.snapshot_state(None),
            Err(FleetError::CorruptedFleet { .. })
        ),
        "the poisoned fleet refuses further snapshots"
    );
}

// ---------------------------------------------------------------------------
// Reseed determinism.
// ---------------------------------------------------------------------------

#[test]
fn deterministic_reseed_matches_equal_seeds_and_diverges_distinct_seeds() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);

    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");
    let subset = fleet
        .snapshot_state(Some(&[1]))
        .expect("the subset snapshot encodes");

    let mut restored_seven = build_fleet(dir.path(), 2, 1);
    restored_seven
        .restore_state(&bytes, Some(7))
        .expect("the seeded restore loads");
    for _ in 0..3 {
        restored_seven.step().expect("steps run");
    }
    let seven_a = checkpoints(&restored_seven);

    restored_seven
        .restore_state(&bytes, Some(7))
        .expect("the same seed restores again");
    for _ in 0..3 {
        restored_seven.step().expect("steps run");
    }
    assert_eq!(
        checkpoints(&restored_seven),
        seven_a,
        "equal seeds produce identical trajectories"
    );

    let mut restored_eight = build_fleet(dir.path(), 2, 1);
    restored_eight
        .restore_state(&bytes, Some(8))
        .expect("the distinct seed restores");
    for _ in 0..3 {
        restored_eight.step().expect("steps run");
    }
    assert_ne!(
        checkpoints(&restored_eight),
        seven_a,
        "distinct seeds diverge"
    );

    // A subset restore reseeds only its selected dwelling. Rewind through
    // the full snapshot between branches so the subset remains at its valid
    // clock step and the unselected dwelling starts each branch identically.
    let mut subset_branch = |seed| {
        restored_seven
            .restore_state(&bytes, None)
            .expect("the full rewind resets the branch");
        restored_seven
            .restore_state(&subset, Some(seed))
            .expect("the seeded subset restore loads");
        for _ in 0..3 {
            restored_seven.step().expect("the subset branch steps");
        }
        checkpoints(&restored_seven)
    };
    let subset_seven_a = subset_branch(7);
    let subset_seven_b = subset_branch(7);
    assert_eq!(
        subset_seven_b, subset_seven_a,
        "equal seeds produce identical subset trajectories"
    );
    let subset_eight = subset_branch(8);
    assert_eq!(
        subset_eight[0], subset_seven_a[0],
        "the unselected dwelling is not reseeded"
    );
    assert_ne!(
        subset_eight[1], subset_seven_a[1],
        "a distinct subset seed diverges only in the selected dwelling"
    );
}

// ---------------------------------------------------------------------------
// Continuous counterfactual twin parity.
// ---------------------------------------------------------------------------

#[test]
fn counterfactual_twin_restore_matches_continuous_reference_bitwise() {
    for n_threads in [1usize, 2] {
        counterfactual_twin_parity(n_threads);
    }
}

fn counterfactual_twin_parity(n_threads: usize) {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut reference = build_fleet(dir.path(), 2, n_threads);
    let mut twin = build_fleet(dir.path(), 2, n_threads);
    add_step_counter(&mut reference);
    add_step_counter(&mut twin);

    let thermostat = thermostat_name(&reference, 0);

    // Non-default grid, frequency and price overrides ride both branches.
    for fleet in [&mut reference, &mut twin] {
        fleet
            .set_grid_voltage_all(1.05)
            .expect("an in-band voltage");
        fleet.set_frequency_all(59.8).expect("an in-band frequency");
        fleet
            .set_price_signal_all(PriceSignal {
                electricity_price: Some(0.21),
                export_price: Some(0.05),
                ghg_intensity: Some(120.0),
            })
            .expect("a finite price signal");
    }

    let snapshot_step = 5u64;
    for _ in 0..snapshot_step {
        reference.step().expect("the reference steps");
        twin.step().expect("the twin steps");
    }

    // A pre-snapshot queued control must survive the restore.
    for fleet in [&mut reference, &mut twin] {
        fleet
            .apply_control(0, &thermostat, queued_setpoint())
            .expect("the queued control lands");
        fleet
            .apply_control(1, &thermostat, queued_setpoint())
            .expect("the queued control lands");
    }

    let bytes = twin.snapshot_state(None).expect("the twin snapshots");
    let snapshot_counter = step_counter(&twin, 0);
    assert_eq!(
        snapshot_counter, 1,
        "the sparse actor runs for the initial price, not every step"
    );

    // Divergent Branch A: different overrides and controls, stepped on.
    twin.set_grid_voltage_all(1.2).expect("a divergent voltage");
    twin.set_frequency_all(60.4).expect("a divergent frequency");
    twin.set_price_signal_all(PriceSignal {
        electricity_price: Some(0.9),
        export_price: None,
        ghg_intensity: None,
    })
    .expect("a divergent price");
    for _ in 0..3 {
        twin.step().expect("the divergent branch steps");
    }
    assert!(
        step_counter(&twin, 0) > snapshot_counter,
        "the divergent price wakes the sparse actor on Branch A"
    );

    // Restored Branch B: back to the snapshot step, then stepped in lockstep
    // with the reference under the same controls.
    twin.restore_state(&bytes, None).expect("the twin restores");
    assert_eq!(twin.current_step(), snapshot_step);
    assert_eq!(
        step_counter(&twin, 0),
        snapshot_counter,
        "restore rewinds the sparse actor's decision state"
    );

    let end_step = 10u64;
    for _ in snapshot_step..end_step {
        for index in 0..reference.len() {
            reference
                .apply_control(index, &thermostat, queued_setpoint())
                .expect("the lockstep control lands");
            twin.apply_control(index, &thermostat, queued_setpoint())
                .expect("the lockstep control lands");
        }
        reference.step().expect("the reference steps");
        twin.step().expect("the restored twin steps");
    }

    assert_eq!(
        checkpoints(&twin),
        checkpoints(&reference),
        "the restored twin matches the continuous reference bitwise (n_threads={n_threads})"
    );
}

/// A queued `UsageMultiplier` survives the full `HARESFS\0` envelope's
/// postcard round-trip inside `FleetDwellingRuntimeState::pending_dispatch`
/// and applies on the restored branch exactly as on the continuous one.
#[test]
fn fleet_snapshot_round_trip_preserves_queued_usage_multiplier() {
    use hares_control::DispatchTarget;

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut reference = build_fleet(dir.path(), 2, 1);
    let mut twin = build_fleet(dir.path(), 2, 1);
    reference.step().expect("the reference steps");
    twin.step().expect("the twin steps");

    let signal = ControlSignal::UsageMultiplier { multiplier: 2.5 };
    for fleet in [&mut reference, &mut twin] {
        fleet
            .apply_control(0, "MELs", signal.clone())
            .expect("the queued usage multiplier lands");
    }

    let bytes = twin.snapshot_state(None).expect("the twin snapshots");
    FleetSnapshot::from_bytes(&bytes).expect("the frame decodes");

    // Diverge the twin before restoring, so the restore is the only path
    // that can put the pending dispatch back.
    twin.step().expect("the divergent branch steps");
    twin.restore_state(&bytes, None).expect("the twin restores");
    let runtime = twin.dwellings[0].save_runtime_state();
    assert!(
        runtime.pending_dispatch.iter().any(|request| {
            matches!(&request.target, DispatchTarget::ByName(name) if name.as_ref() == "MELs")
                && request.signal == signal
        }),
        "the decoded sidecar still queues the UsageMultiplier: {:?}",
        runtime.pending_dispatch
    );

    reference.step().expect("the reference steps");
    twin.step().expect("the restored twin steps");
    assert_eq!(
        checkpoints(&twin),
        checkpoints(&reference),
        "the restored branch applies the queued usage multiplier exactly as the reference"
    );
}

/// A fleet restore whose checkpoint electrical service conflicts with a
/// restored home's water-heater branch circuit fails closed and rolls every
/// prepared home back, leaving the fleet bit-for-bit unchanged.
#[test]
fn restore_rejects_service_conflicting_with_restored_water_heater_and_rolls_back_every_home() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet_with_branch_circuits(dir.path(), 2, 1);
    for _ in 0..2 {
        fleet.step().expect("the fleet steps");
    }
    let mut snapshot = fleet.snapshot(None).expect("the fleet snapshots");
    snapshot.entries[0].checkpoint.electrical.service =
        hares_types::ElectricalService::north_america_three_phase_208v().into();

    fleet.step().expect("the fleet diverges past the snapshot");
    let before_snapshot = fleet
        .snapshot_state(None)
        .expect("capture pre-restore state");
    let before_step = fleet.current_step();

    let err = fleet
        .restore(snapshot, None)
        .expect_err("the 230 V branch conflicts with the 208Y/120 V service in dwelling 0");
    match err {
        FleetError::RestoreFailed {
            index, ref source, ..
        } => {
            assert_eq!(index, 0);
            let msg = source.to_string();
            assert!(
                msg.contains("Electric Resistance Water Heater"),
                "fleet restore rejection must name the refusing water heater: {msg}"
            );
            assert!(
                msg.contains("voltage_v"),
                "fleet restore rejection must preserve the branch voltage cause: {msg}"
            );
        }
        other => panic!("expected RestoreFailed for dwelling 0, got {other:?}"),
    }
    assert_eq!(fleet.current_step(), before_step);
    assert_eq!(
        fleet
            .snapshot_state(None)
            .expect("capture post-rejection state"),
        before_snapshot,
        "the rejected restore rolls every prepared home back bit-for-bit"
    );
}

/// A mid-run panel upgrade on a twin fleet is rolled back by restoring the
/// pre-upgrade snapshot: the restored dwellings hold the pre-upgrade service
/// and headroom, and their future trajectory is bitwise the unmutated
/// reference fleet's.
#[test]
fn counterfactual_rollback_after_mid_run_panel_upgrade_matches_unmutated_twin() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut reference = build_fleet(dir.path(), 2, 1);
    let mut twin = build_fleet(dir.path(), 2, 1);

    let snapshot_step = 3u64;
    for _ in 0..snapshot_step {
        reference.step().expect("the reference steps");
        twin.step().expect("the twin steps");
    }
    let pre_upgrade_services: Vec<_> = twin
        .dwellings
        .iter()
        .map(Dwelling::electrical_service)
        .collect();
    let headroom_fields = vec![
        "panel_headroom_w".to_string(),
        "panel_headroom_va".to_string(),
    ];
    let headroom_plans: Vec<_> = twin
        .dwellings
        .iter()
        .map(|dwelling| {
            dwelling
                .observation_plan(&headroom_fields)
                .expect("headroom observation plan")
        })
        .collect();
    let observe_headroom = |fleet: &SteppableFleet, index: usize| {
        let mut values = [0.0_f64; 2];
        fleet.dwellings[index]
            .observe_into(&headroom_plans[index], &mut values)
            .expect("planned headroom observation");
        (values[0].to_bits(), values[1].to_bits())
    };
    let telemetry_headroom = |fleet: &SteppableFleet, index| {
        let telemetry = fleet.telemetry(index).expect("fleet telemetry");
        (
            telemetry.panel_headroom_w.to_bits(),
            telemetry.panel_headroom_va.to_bits(),
        )
    };
    let pre_upgrade_headroom: Vec<(u64, u64)> = (0..twin.len())
        .map(|index| telemetry_headroom(&twin, index))
        .collect();
    for (index, expected) in pre_upgrade_headroom.iter().enumerate() {
        assert_eq!(
            observe_headroom(&twin, index),
            *expected,
            "the prebuilt plan agrees with telemetry before the snapshot"
        );
    }
    let bytes = twin.snapshot_state(None).expect("the twin snapshots");

    for dwelling in &mut twin.dwellings {
        dwelling
            .upgrade_panel(200, Some(225))
            .expect("the mid-run panel upgrade applies");
    }
    for _ in 0..2 {
        twin.step().expect("the upgraded branch steps");
    }
    assert!(
        twin.dwellings
            .iter()
            .all(|dwelling| dwelling.electrical_service().main_breaker_a == Some(200)),
        "the divergent branch carries the upgraded service"
    );

    let upgraded_headroom: Vec<(u64, u64)> = (0..twin.len())
        .map(|index| telemetry_headroom(&twin, index))
        .collect();
    for (index, expected) in upgraded_headroom.iter().enumerate() {
        assert_eq!(
            observe_headroom(&twin, index),
            *expected,
            "the prebuilt plan reads the upgraded headroom before the snapshot"
        );
    }

    // A snapshot taken after the upgrade carries the upgraded service too.
    let upgraded_snapshot = twin
        .snapshot_state(None)
        .expect("the upgraded twin snapshots");
    for dwelling in &mut twin.dwellings {
        dwelling
            .upgrade_panel(300, Some(325))
            .expect("a second divergent upgrade applies");
    }
    twin.restore_state(&upgraded_snapshot, None)
        .expect("the upgraded snapshot restores");
    for (index, expected) in upgraded_headroom.iter().enumerate() {
        assert_eq!(
            twin.dwellings[index].electrical_service().main_breaker_a,
            Some(200),
            "restoring the post-upgrade snapshot keeps the upgraded service"
        );
        assert_eq!(
            telemetry_headroom(&twin, index),
            *expected,
            "telemetry restores the upgraded headroom on bits"
        );
        assert_eq!(
            observe_headroom(&twin, index),
            *expected,
            "the prebuilt plan restores the upgraded headroom on bits"
        );
    }

    twin.restore_state(&bytes, None)
        .expect("the pre-upgrade snapshot restores");
    assert_eq!(twin.current_step(), snapshot_step);
    for (index, service) in pre_upgrade_services.iter().enumerate() {
        assert_eq!(
            twin.dwellings[index].electrical_service(),
            *service,
            "dwelling {index} rewinds to its pre-upgrade electrical service"
        );
        assert_eq!(
            twin.dwellings[index].resolved_model().electrical_service,
            *service,
            "dwelling {index}'s resolved model rewinds with it"
        );
        let telemetry = twin.telemetry(index).expect("twin telemetry");
        assert_eq!(
            (
                telemetry.panel_headroom_w.to_bits(),
                telemetry.panel_headroom_va.to_bits()
            ),
            pre_upgrade_headroom[index],
            "dwelling {index}'s headroom matches the pre-upgrade snapshot on bits"
        );
        assert_eq!(
            observe_headroom(&twin, index),
            pre_upgrade_headroom[index],
            "dwelling {index}'s prebuilt plan matches the pre-upgrade snapshot on bits"
        );
    }

    for _ in snapshot_step..snapshot_step + 3 {
        reference.step().expect("the reference steps");
        twin.step().expect("the restored twin steps");
    }
    assert_eq!(
        checkpoints(&twin),
        checkpoints(&reference),
        "the restored twin matches the unmutated reference bitwise"
    );
}

// ---------------------------------------------------------------------------
// Fail-closed wire and selection matrix.
// ---------------------------------------------------------------------------

fn set_u16(frame: &mut [u8], offset: usize, value: u16) {
    frame[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn set_u32(frame: &mut [u8], offset: usize, value: u32) {
    frame[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_u64(frame: &mut [u8], offset: usize, value: u64) {
    frame[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn recompute_crc(frame: &mut [u8]) {
    let len = frame.len();
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI).checksum(&frame[..len - 4]);
    frame[len - 4..].copy_from_slice(&crc.to_le_bytes());
}

/// The slicing-by-16 frame checksum must emit exactly the CRC-32/ISCSI bits
/// of the default byte-wise table, so the wire checksum contract is unchanged.
#[test]
fn frame_checksum_matches_the_bytewise_crc32_iscsi_table() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 2, 1);
    fleet.step().expect("step fleet");
    let frame = sample_frame(&mut fleet);
    let body = &frame[..frame.len() - 4];
    let stored = u32::from_le_bytes(
        frame[frame.len() - 4..]
            .try_into()
            .expect("the frame ends with its 4-byte CRC trailer"),
    );
    let bytewise = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI).checksum(body);
    let slicing = crc::Crc::<u32, crc::Table<16>>::new(&crc::CRC_32_ISCSI).checksum(body);
    assert_eq!(
        slicing, bytewise,
        "slicing-by-16 CRC-32/ISCSI must match the byte-wise table bit for bit"
    );
    assert_eq!(
        stored, slicing,
        "the frame trailer must carry the CRC-32/ISCSI bits"
    );
}

fn sample_frame(fleet: &mut SteppableFleet) -> Vec<u8> {
    fleet
        .snapshot_state(None)
        .expect("the sample frame encodes")
}

#[test]
fn from_bytes_rejects_malformed_frames() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);
    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let valid = sample_frame(&mut fleet);

    assert!(matches!(
        FleetSnapshot::from_bytes(&valid[..40]),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 0xFF;
    assert!(matches!(
        FleetSnapshot::from_bytes(&bad_magic),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut bad_crc = valid.clone();
    let payload_byte = bad_crc.len() - 6;
    bad_crc[payload_byte] ^= 0xFF;
    assert!(matches!(
        FleetSnapshot::from_bytes(&bad_crc),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    for unsupported_version in [
        crate::fleet::snapshot::ENVELOPE_VERSION - 1,
        crate::fleet::snapshot::ENVELOPE_VERSION + 1,
    ] {
        let mut bad_envelope = valid.clone();
        set_u16(&mut bad_envelope, 8, unsupported_version);
        recompute_crc(&mut bad_envelope);
        assert!(matches!(
            FleetSnapshot::from_bytes(&bad_envelope),
            Err(FleetError::MalformedSnapshot { .. })
        ));
    }

    let mut bad_flags = valid.clone();
    set_u16(&mut bad_flags, 10, 1);
    recompute_crc(&mut bad_flags);
    assert!(matches!(
        FleetSnapshot::from_bytes(&bad_flags),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut bad_version = valid.clone();
    set_u32(&mut bad_version, 12, 999);
    recompute_crc(&mut bad_version);
    assert!(matches!(
        FleetSnapshot::from_bytes(&bad_version),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut trailing = valid.clone();
    let crc_at = trailing.len() - 4;
    trailing.insert(crc_at, 0xAB);
    recompute_crc(&mut trailing);
    assert!(matches!(
        FleetSnapshot::from_bytes(&trailing),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut overflow_len = valid.clone();
    set_u64(&mut overflow_len, 52 + 16, u64::MAX);
    recompute_crc(&mut overflow_len);
    assert!(matches!(
        FleetSnapshot::from_bytes(&overflow_len),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut non_ascending = valid.clone();
    set_u64(&mut non_ascending, 52 + 24, 0);
    recompute_crc(&mut non_ascending);
    assert!(matches!(
        FleetSnapshot::from_bytes(&non_ascending),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut out_of_range = valid.clone();
    set_u64(&mut out_of_range, 52, 99);
    recompute_crc(&mut out_of_range);
    assert!(matches!(
        FleetSnapshot::from_bytes(&out_of_range),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    let mut zero_entries = valid.clone();
    set_u32(&mut zero_entries, 48, 0);
    recompute_crc(&mut zero_entries);
    assert!(matches!(
        FleetSnapshot::from_bytes(&zero_entries),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    // The directory's bldg_id disagrees with the decoded payload's: the
    // standalone decode rejects it without a fleet to compare against.
    let mut payload_bldg = valid.clone();
    set_u64(&mut payload_bldg, 52 + 8, 999);
    recompute_crc(&mut payload_bldg);
    assert!(matches!(
        FleetSnapshot::from_bytes(&payload_bldg),
        Err(FleetError::MalformedSnapshot { .. })
    ));

    // Zero fleet_len is rejected before directory parsing.
    let mut zero_fleet_len = valid.clone();
    set_u64(&mut zero_fleet_len, 16, 0);
    recompute_crc(&mut zero_fleet_len);
    match FleetSnapshot::from_bytes(&zero_fleet_len) {
        Err(FleetError::MalformedSnapshot { message }) => {
            assert!(
                message.contains("fleet_len is 0"),
                "expected fleet_len == 0 detail, got: {message}"
            );
        }
        other => panic!("expected MalformedSnapshot for fleet_len == 0, got: {other:?}"),
    }

    // entry_count > fleet_len is rejected before directory parsing.
    let mut excess_entries = valid.clone();
    set_u64(&mut excess_entries, 16, 2);
    recompute_crc(&mut excess_entries);
    match FleetSnapshot::from_bytes(&excess_entries) {
        Err(FleetError::MalformedSnapshot { message }) => {
            assert!(
                message.contains("entry_count") && message.contains("exceeds fleet_len"),
                "expected entry_count > fleet_len detail, got: {message}"
            );
        }
        other => panic!("expected MalformedSnapshot for entry_count > fleet_len, got: {other:?}"),
    }

    // current_step > total_steps is rejected before directory parsing.
    let mut step_past_total = valid.clone();
    set_u64(&mut step_past_total, 24, fleet.total_steps() + 1);
    recompute_crc(&mut step_past_total);
    match FleetSnapshot::from_bytes(&step_past_total) {
        Err(FleetError::MalformedSnapshot { message }) => {
            assert!(
                message.contains("fleet_current_step") && message.contains("exceeds total_steps"),
                "expected current_step > total_steps detail, got: {message}"
            );
        }
        other => {
            panic!("expected MalformedSnapshot for current_step > total_steps, got: {other:?}")
        }
    }

    // Declared directory end exceeding the frame body is rejected without
    // panicking on an out-of-bounds slice.
    let mut short_directory = valid[..52 + 24 + 4].to_vec();
    set_u64(&mut short_directory, 16, 10);
    set_u32(&mut short_directory, 48, 10);
    recompute_crc(&mut short_directory);
    match FleetSnapshot::from_bytes(&short_directory) {
        Err(FleetError::MalformedSnapshot { message }) => {
            assert!(
                message.contains("directory needs") && message.contains("frame body is"),
                "expected directory_end > body.len() detail, got: {message}"
            );
        }
        other => {
            panic!("expected MalformedSnapshot for directory_end > body.len(), got: {other:?}")
        }
    }
}

#[test]
fn restore_state_rejects_fleet_metadata_mismatches() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);
    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let valid = sample_frame(&mut fleet);

    let mut wrong_fleet_len = valid.clone();
    set_u64(&mut wrong_fleet_len, 16, 4);
    recompute_crc(&mut wrong_fleet_len);
    assert!(matches!(
        fleet.restore_state(&wrong_fleet_len, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));

    let mut wrong_total = valid.clone();
    set_u64(&mut wrong_total, 32, 999);
    recompute_crc(&mut wrong_total);
    assert!(matches!(
        fleet.restore_state(&wrong_total, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));

    let mut wrong_time_res = valid.clone();
    set_u64(&mut wrong_time_res, 40, 7.5f64.to_bits());
    recompute_crc(&mut wrong_time_res);
    assert!(matches!(
        fleet.restore_state(&wrong_time_res, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));

    let mut wrong_bldg = valid.clone();
    set_u64(&mut wrong_bldg, 52 + 8, 424242);
    recompute_crc(&mut wrong_bldg);
    assert!(matches!(
        fleet.restore_state(&wrong_bldg, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));

    // A failed targeted dwelling refuses the restore before it starts.
    let failed_frame = valid.clone();
    fleet.dwellings[1].failed = true;
    assert!(matches!(
        fleet.restore_state(&failed_frame, None),
        Err(FleetError::SnapshotFailedDwelling { index: 1, .. })
    ));
}

#[test]
fn snapshot_selection_fails_closed() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 1);

    assert!(matches!(
        fleet.snapshot(Some(&[])),
        Err(FleetError::EmptySnapshotSelection)
    ));
    assert!(matches!(
        fleet.snapshot(Some(&[1, 1])),
        Err(FleetError::DuplicateSnapshotSelection { index: 1 })
    ));
    assert!(matches!(
        fleet.snapshot(Some(&[0, 3])),
        Err(FleetError::NoSuchHome { index: 3, len: 3 })
    ));

    fleet.dwellings[1].failed = true;
    assert!(matches!(
        fleet.snapshot(Some(&[1])),
        Err(FleetError::SnapshotFailedDwelling { index: 1, .. })
    ));
    assert!(matches!(
        fleet.snapshot(None),
        Err(FleetError::SnapshotFailedDwelling { index: 1, .. })
    ));
    assert!(
        fleet.snapshot(Some(&[0, 2])).is_ok(),
        "an unrelated failed dwelling does not block a healthy subset"
    );
}

// ---------------------------------------------------------------------------
// Snapshot capture panic isolation.
// ---------------------------------------------------------------------------

#[test]
fn snapshot_capture_isolates_panicking_component_and_keeps_fleet_usable() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 2);

    // Attach panicking save hooks to dwellings 1 and 2 so parallel capture
    // hits multiple panics and must report the lowest dwelling index
    // deterministically without poisoning the fleet.
    for index in [1, 2] {
        fleet.dwellings[index]
            .add_actor(Box::new(PanicOnSaveActor))
            .expect("the panicking save actor registers");
    }
    fleet.step().expect("steps run before capture");
    let expected_bldg_id = fleet.bldg_id(1).expect("dwelling 1 exists");

    let err = fleet
        .snapshot(None)
        .expect_err("panicking capture must return SnapshotCapture");
    match err {
        FleetError::SnapshotCapture {
            index,
            bldg_id,
            message,
        } => {
            assert_eq!(index, 1, "lowest panicking dwelling index is reported");
            assert_eq!(bldg_id, expected_bldg_id);
            assert!(
                message.contains("snapshot_panic_on_save"),
                "panic payload is preserved: {message}"
            );
        }
        other => panic!("expected SnapshotCapture, got: {other:?}"),
    }

    assert!(matches!(
        fleet.snapshot_state(None),
        Err(FleetError::SnapshotCapture { index: 1, .. })
    ));

    // Single-target serial capture path also isolates panics.
    assert!(matches!(
        fleet.snapshot(Some(&[1])),
        Err(FleetError::SnapshotCapture { index: 1, .. })
    ));

    // Capture is read-only, so the fleet remains unpoisoned and usable.
    let healthy = fleet
        .snapshot(Some(&[0]))
        .expect("unaffected subset captures cleanly");
    assert_eq!(healthy.indices().collect::<Vec<_>>(), vec![0]);
    fleet
        .snapshot_state(Some(&[0]))
        .expect("unaffected subset encodes cleanly");
    let results = fleet
        .step()
        .expect("fleet remains steppable after capture panic");
    assert!(results.iter().all(std::result::Result::is_ok));
}

// ---------------------------------------------------------------------------
// Public typed `SteppableFleet::snapshot` -> `SteppableFleet::restore`.
// ---------------------------------------------------------------------------

#[test]
fn typed_snapshot_restore_rewinds_full_fleet_and_restores_subset_in_place() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 2);

    for _ in 0..3 {
        fleet.step().expect("steps run");
    }
    let expected = checkpoints(&fleet);

    // Full-fleet typed capture, advance forward, then rewind via typed restore.
    let full = fleet.snapshot(None).expect("full typed snapshot captures");
    assert!(full.is_full());
    assert_eq!(full.current_step(), 3);

    for _ in 0..4 {
        fleet.step().expect("steps run past snapshot");
    }
    assert_eq!(fleet.current_step(), 7);
    assert_ne!(checkpoints(&fleet), expected);

    fleet
        .restore(full, None)
        .expect("typed full snapshot restores");
    assert_eq!(fleet.current_step(), 3);
    assert_eq!(
        checkpoints(&fleet),
        expected,
        "typed full restore reproduces checkpoints bitwise"
    );

    // Subset typed capture and same-step in-place restore.
    let subset = fleet
        .snapshot(Some(&[1]))
        .expect("subset typed snapshot captures");
    assert!(!subset.is_full());
    assert_eq!(subset.indices().collect::<Vec<_>>(), vec![1]);

    fleet
        .set_grid_voltage(0, 1.1)
        .expect("unselected home override");
    fleet
        .set_grid_voltage(1, 1.3)
        .expect("selected home override");

    fleet
        .restore(subset, None)
        .expect("typed subset snapshot restores in place");
    assert_eq!(fleet.current_step(), 3);
    assert_eq!(
        fleet.dwellings[1]
            .save_runtime_state()
            .grid_voltage_override_pu,
        None,
        "selected home sidecar is restored"
    );
    assert_eq!(
        fleet.dwellings[0]
            .save_runtime_state()
            .grid_voltage_override_pu,
        Some(1.1),
        "unselected home sidecar is untouched"
    );
    assert_eq!(checkpoints(&fleet), expected);
}

#[test]
fn typed_restore_rejects_incompatible_targets_without_mutation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 3, 2);
    for _ in 0..2 {
        fleet.step().expect("steps run");
    }
    let baseline = checkpoints(&fleet);

    // 1. Mismatched fleet length (metadata gate).
    let mut smaller = build_fleet(dir.path(), 2, 1);
    for _ in 0..2 {
        smaller.step().expect("smaller fleet steps");
    }
    let smaller_snapshot = smaller.snapshot(None).expect("smaller fleet snapshots");
    assert!(matches!(
        fleet.restore(smaller_snapshot, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));
    assert_eq!(checkpoints(&fleet), baseline);

    // 2. Wrong step on subset (metadata gate).
    let stale_subset = fleet.snapshot(Some(&[1])).expect("subset captures");
    fleet.step().expect("advance fleet past subset step");
    let after_step = checkpoints(&fleet);
    assert!(matches!(
        fleet.restore(stale_subset, None),
        Err(FleetError::SnapshotMismatch { .. })
    ));
    assert_eq!(checkpoints(&fleet), after_step);

    // 3. Same fleet_len/total_steps/time_res_s/current_step but foreign
    //    bldg_id: passes check_frame_metadata and fails in check_target.
    let mut foreign_configs = build_valid_configs(dir.path(), 3);
    for config in &mut foreign_configs {
        config.settings.bldg_id += 50_000;
        for report in &mut config.settings.sim_config.reports {
            report.destination = hares_input::Destination::Memory;
        }
    }
    let (mut foreign_fleet, errors) =
        SteppableFleet::from_configs(foreign_configs, 1).expect("build foreign fleet");
    assert!(errors.is_empty());
    for _ in 0..3 {
        foreign_fleet.step().expect("foreign fleet steps");
    }
    let foreign_snapshot = foreign_fleet
        .snapshot(None)
        .expect("foreign fleet snapshots");
    match fleet.restore(foreign_snapshot, None) {
        Err(FleetError::SnapshotMismatch { message }) => {
            assert!(
                message.contains("bldg_id"),
                "check_target must report bldg_id mismatch, got: {message}"
            );
        }
        other => panic!("expected SnapshotMismatch from check_target, got: {other:?}"),
    }
    assert_eq!(checkpoints(&fleet), after_step);

    // 4. Failed target dwelling: passes check_frame_metadata and fails in
    //    check_target with SnapshotFailedDwelling.
    let matching_snapshot = fleet
        .snapshot(None)
        .expect("capture matching snapshot before marking failed");
    fleet.dwellings[1].failed = true;
    assert!(matches!(
        fleet.restore(matching_snapshot, None),
        Err(FleetError::SnapshotFailedDwelling { index: 1, .. })
    ));
}

/// A fleet snapshot captured under one physics profile is refused by a fleet
/// configured with the other profile before any dwelling mutates, through
/// both the typed snapshot restore and the frame-byte restore.
#[test]
fn cross_profile_fleet_snapshot_restore_is_rejected_without_mutating_the_fleet() {
    use hares_input::PhysicsProfile;

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    for (source_profile, target_profile) in [
        (PhysicsProfile::Fast, PhysicsProfile::Accurate),
        (PhysicsProfile::Accurate, PhysicsProfile::Fast),
    ] {
        let label = format!("{source_profile}->{target_profile}");
        let mut source =
            build_fleet_with_profile_and_overrides(dir.path(), 2, 1, source_profile, None);
        let mut target =
            build_fleet_with_profile_and_overrides(dir.path(), 2, 1, target_profile, None);
        source.step().expect("source fleet steps");
        target.step().expect("target fleet steps");

        let snapshot = source.snapshot(None).expect("source fleet snapshots");
        assert!(
            snapshot
                .entries
                .iter()
                .all(|entry| entry.checkpoint.physics_profile == source_profile),
            "{label}: the snapshot carries the source profile"
        );
        let bytes = source
            .snapshot_state(None)
            .expect("source snapshot encodes");
        let before = target
            .snapshot_state(None)
            .expect("target snapshot before refusals");
        let before_step = target.current_step();

        let assert_profile_refusal = |err: FleetError, bldg_id: i64, path: &str| {
            let FleetError::RestoreFailed {
                index,
                bldg_id: failed_bldg_id,
                source,
            } = err
            else {
                panic!("{label}/{path}: expected RestoreFailed, got: {err:?}");
            };
            assert_eq!(index, 0, "{label}/{path}: lowest-index refusal");
            assert_eq!(
                failed_bldg_id, bldg_id,
                "{label}/{path}: refusal names the dwelling's bldg_id"
            );
            let HaresError::InvalidState(message) = source else {
                panic!("{label}/{path}: expected InvalidState, got: {source:?}");
            };
            assert!(
                message.contains(&format!("bldg_id {bldg_id}"))
                    && message.contains(&format!("'{source_profile}'"))
                    && message.contains(&format!("'{target_profile}'"))
                    && message.contains("save a new checkpoint"),
                "{label}/{path}: refusal must name bldg_id, both profiles, and remediation; \
                     got: {message}"
            );
        };

        let first_bldg_id = snapshot.entries[0].bldg_id;
        let err = target
            .restore_state(&bytes, None)
            .expect_err("cross-profile frame restore must fail");
        assert_profile_refusal(err, first_bldg_id, "restore_state");
        assert_eq!(
            target.current_step(),
            before_step,
            "{label}/restore_state: refused restore leaves the fleet clock unchanged"
        );
        assert_eq!(
            target
                .snapshot_state(None)
                .expect("target snapshot after restore_state refusal"),
            before,
            "{label}/restore_state: refused restore leaves every home unchanged"
        );

        let err = target
            .restore(snapshot, None)
            .expect_err("cross-profile typed restore must fail");
        assert_profile_refusal(err, first_bldg_id, "restore");
        assert_eq!(
            target.current_step(),
            before_step,
            "{label}/restore: refused restore leaves the fleet clock unchanged"
        );
        assert_eq!(
            target
                .snapshot_state(None)
                .expect("target snapshot after restore refusal"),
            before,
            "{label}/restore: refused restore leaves every home unchanged"
        );

        // The profile gate remains first when the same foreign payload also
        // carries invalid thermal and runtime state, including through the
        // frame decoder.
        let mut invalid_snapshot = source.snapshot(None).expect("foreign snapshot captures");
        invalid_snapshot.entries[0]
            .checkpoint
            .thermal
            .ground_domains
            .push(hares_envelope::GroundDomainSnapshot {
                domain_index: 0,
                faces: Vec::new(),
                state: hares_physics::kiva_2d::GroundDomainState {
                    cell_temperatures_c: vec![f64::NAN],
                    pending_interface_temperatures_c: Vec::new(),
                },
            });
        invalid_snapshot.entries[0]
            .runtime
            .published_grid
            .voltage_pu = f64::NAN;
        let invalid_bytes = invalid_snapshot
            .to_bytes()
            .expect("the invalid checkpoint and runtime payloads still have a valid frame");
        let err = target
            .restore_state(&invalid_bytes, None)
            .expect_err("profile refusal precedes frame-payload validation");
        assert_profile_refusal(
            err,
            first_bldg_id,
            "restore_state with invalid payload state",
        );
        let err = target
            .restore(invalid_snapshot, None)
            .expect_err("profile refusal precedes typed-payload validation");
        assert_profile_refusal(err, first_bldg_id, "restore with invalid payload state");
        assert_eq!(
            target
                .snapshot_state(None)
                .expect("target snapshot after invalid-payload refusals"),
            before,
            "{label}: combined profile/payload failures leave every home unchanged"
        );
    }
}

/// Same-profile frames with invalid nested checkpoint or runtime state remain
/// malformed-frame errors, and each failed restore leaves the target unchanged.
#[test]
fn restore_state_rejects_invalid_payloads_without_mutating_the_fleet() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut source = build_fleet(dir.path(), 1, 1);
    let mut target = build_fleet(dir.path(), 1, 1);
    source.step().expect("source fleet steps");
    target.step().expect("target fleet steps");
    let before = target.snapshot_state(None).expect("target snapshot before");

    let mut invalid = source.snapshot(None).expect("source snapshot captures");
    invalid.entries[0].checkpoint.thermal.ground_domains.push(
        hares_envelope::GroundDomainSnapshot {
            domain_index: 0,
            faces: Vec::new(),
            state: hares_physics::kiva_2d::GroundDomainState {
                cell_temperatures_c: vec![f64::NAN],
                pending_interface_temperatures_c: Vec::new(),
            },
        },
    );
    let bytes = invalid.to_bytes().expect("the invalid payload frames");

    let err = target
        .restore_state(&bytes, None)
        .expect_err("invalid nested checkpoint state must be rejected");
    let FleetError::MalformedSnapshot { message } = err else {
        panic!("expected MalformedSnapshot, got: {err:?}");
    };
    assert!(
        message.contains("checkpoint validation failed") && message.contains("cell_temperatures_c"),
        "the malformed-payload error names the invalid thermal field: {message}"
    );
    assert_eq!(
        target.snapshot_state(None).expect("target snapshot after"),
        before,
        "the rejected payload leaves the fleet unchanged"
    );

    let mut invalid_runtime = source.snapshot(None).expect("source snapshot captures");
    invalid_runtime.entries[0].runtime.published_grid.voltage_pu = f64::NAN;
    let bytes = invalid_runtime
        .to_bytes()
        .expect("the invalid runtime payload frames");
    let err = target
        .restore_state(&bytes, None)
        .expect_err("invalid nested runtime state must be rejected");
    let FleetError::MalformedSnapshot { message } = err else {
        panic!("expected MalformedSnapshot, got: {err:?}");
    };
    assert!(
        message.contains("runtime state validation failed") && message.contains("voltage_pu"),
        "the malformed-payload error names the invalid runtime field: {message}"
    );
    assert_eq!(
        target.snapshot_state(None).expect("target snapshot after"),
        before,
        "the rejected runtime payload leaves the fleet unchanged"
    );
}

// ---------------------------------------------------------------------------
// Sidecar and envelope schema fingerprint tripwire tied to `ENVELOPE_VERSION`.
// ---------------------------------------------------------------------------

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Traces every nested enum reachable from `FleetDwellingRuntimeState` so
/// `serde-reflection` records every variant and payload shape.
fn trace_runtime_sidecar_enums(
    tracer: &mut serde_reflection::Tracer,
) -> serde_reflection::Result<()> {
    tracer
        .trace_simple_type::<hares_types::OperatingMode>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::DutyCycleComponent>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::DRLevel>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::InverterPriority>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::IdealCapacityMode>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::EvConnectionState>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::ControlSignal>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_control::DispatchTarget>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_control::PriorityTier>()
        .map(|_| ())?;
    tracer
        .trace_simple_type::<hares_types::ReplayBlocker>()
        .map(|_| ())?;
    Ok(())
}

/// Canonical schema JSON for the fleet snapshot envelope structure
/// (`MAGIC`, `HEADER_LEN`, `DIRECTORY_ENTRY_LEN`, `CRC_LEN`, and
/// `FleetDwellingPayload`'s top-level struct shape) together with the
/// complete recursive schema of `FleetDwellingRuntimeState`.
///
/// Deliberately excludes `DwellingCheckpoint`'s internal fields (which are
/// pinned to `CHECKPOINT_VERSION` in `hares-core`) so a checkpoint-only bump
/// does not force an unrelated `ENVELOPE_VERSION` bump, while any change to
/// the envelope framing, payload wrapper, or runtime sidecar fails this pin.
fn fleet_envelope_and_sidecar_schema() -> String {
    // 1. Complete recursive schema of `FleetDwellingRuntimeState`.
    let mut sidecar_tracer =
        serde_reflection::Tracer::new(serde_reflection::TracerConfig::default());
    trace_runtime_sidecar_enums(&mut sidecar_tracer).expect("trace runtime sidecar enums");
    let (sidecar_root, _) = sidecar_tracer
        .trace_simple_type::<hares_core::FleetDwellingRuntimeState>()
        .expect("trace FleetDwellingRuntimeState");
    let sidecar_registry = sidecar_tracer
        .registry()
        .expect("FleetDwellingRuntimeState registry is complete");

    // 2. Top-level struct shape of `FleetDwellingPayload` alone.
    let mut payload_tracer =
        serde_reflection::Tracer::new(serde_reflection::TracerConfig::default());
    payload_tracer
        .trace_simple_type::<hares_core::WarmupOutcome>()
        .expect("trace WarmupOutcome");
    payload_tracer
        .trace_simple_type::<hares_core::WarmupCheck>()
        .expect("trace WarmupCheck");
    payload_tracer
        .trace_simple_type::<hares_types::ElectricPower>()
        .expect("trace ElectricPower");
    payload_tracer
        .trace_simple_type::<hares_types::FuelType>()
        .expect("trace FuelType");
    // The payload wraps the full checkpoint, whose physics profile field
    // nests the persisted two-variant profile enum.
    payload_tracer
        .trace_simple_type::<hares_input::PhysicsProfile>()
        .expect("trace PhysicsProfile");
    // The payload wraps the full checkpoint, whose electrical service nests
    // these classification enums; the tracer needs their variants to complete
    // the registry even though only the payload container is hashed below.
    payload_tracer
        .trace_simple_type::<hares_types::ServicePhase>()
        .expect("trace ServicePhase");
    payload_tracer
        .trace_simple_type::<hares_types::ElectricalStandard>()
        .expect("trace ElectricalStandard");
    payload_tracer
        .trace_simple_type::<hares_types::BusbarRule>()
        .expect("trace BusbarRule");
    // The thermal snapshot's explicit input lifecycle phase and ground-domain
    // face map.
    payload_tracer
        .trace_simple_type::<hares_envelope::ThermalInputPhase>()
        .expect("trace ThermalInputPhase");
    payload_tracer
        .trace_simple_type::<hares_envelope::FoundationFace>()
        .expect("trace FoundationFace");
    payload_tracer
        .trace_simple_type::<hares_physics::duct_model::MechanicalVentilationDirection>()
        .expect("trace MechanicalVentilationDirection");
    trace_runtime_sidecar_enums(&mut payload_tracer).expect("trace runtime sidecar enums");
    payload_tracer
        .trace_simple_type::<crate::fleet::snapshot::FleetDwellingPayload>()
        .expect("trace FleetDwellingPayload");
    let payload_registry = payload_tracer
        .registry()
        .expect("FleetDwellingPayload registry is complete");
    let payload_container = payload_registry
        .get("FleetDwellingPayload")
        .expect("FleetDwellingPayload is present in traced registry");

    serde_json::to_string(&(
        crate::fleet::snapshot::MAGIC,
        crate::fleet::snapshot::HEADER_LEN,
        crate::fleet::snapshot::DIRECTORY_ENTRY_LEN,
        crate::fleet::snapshot::CRC_LEN,
        payload_container,
        sidecar_root,
        sidecar_registry,
    ))
    .expect("serialize envelope and sidecar schema")
}

const PINNED_ENVELOPE_VERSION: u16 = 4;
const PINNED_RUNTIME_STATE_VERSION: u32 = 2;
const PINNED_ENVELOPE_SCHEMA_SHA256: &str =
    "cd35e99137c6c0b6a7cf8b1ca66e06c531dc81f8dce7950a52c082e06b33713d";

/// Pins the `HARESFS\0` envelope layout, `FleetDwellingPayload` field shape,
/// and `FleetDwellingRuntimeState` recursive serde schema to
/// `ENVELOPE_VERSION`. Any field addition, removal, rename, reorder, or
/// retype in the sidecar or envelope fails this test until
/// `ENVELOPE_VERSION` is bumped and its constants are re-pinned together
/// (independently of `CHECKPOINT_VERSION`). A sidecar change also bumps and
/// re-pins the standalone `RUNTIME_STATE_VERSION`.
#[test]
fn fleet_snapshot_envelope_and_sidecar_shape_is_pinned_to_its_version() {
    let schema = fleet_envelope_and_sidecar_schema();
    let fingerprint = sha256_hex(&schema);
    assert_eq!(
        fingerprint, PINNED_ENVELOPE_SCHEMA_SHA256,
        "the fleet snapshot envelope or runtime sidecar schema changed: bump \
         ENVELOPE_VERSION and re-pin PINNED_ENVELOPE_VERSION and \
         PINNED_ENVELOPE_SCHEMA_SHA256 together (do not bump CHECKPOINT_VERSION \
         for a sidecar-only change). If the sidecar changed, also bump \
         RUNTIME_STATE_VERSION and re-pin PINNED_RUNTIME_STATE_VERSION. Actual \
         fingerprint: {fingerprint}. Schema:\n{schema}"
    );
    assert_eq!(
        hares_core::RUNTIME_STATE_VERSION,
        PINNED_RUNTIME_STATE_VERSION,
        "RUNTIME_STATE_VERSION changed: re-pin PINNED_RUNTIME_STATE_VERSION for the new schema"
    );
    assert_eq!(
        crate::fleet::snapshot::ENVELOPE_VERSION,
        PINNED_ENVELOPE_VERSION,
        "ENVELOPE_VERSION changed: re-pin PINNED_ENVELOPE_SCHEMA_SHA256 for the new version"
    );
}

/// Proves the schema-tracing tripwire detects structural edits to a traced
/// sidecar/payload shape (added field, retyped field, reordered fields,
/// altered enum variant) without modifying `ENVELOPE_VERSION`.
#[test]
fn envelope_schema_tripwire_changes_when_traced_shape_changes() {
    fn fingerprint_of<E: serde::Deserialize<'static>, T: serde::Deserialize<'static>>() -> String {
        let mut tracer = serde_reflection::Tracer::new(serde_reflection::TracerConfig::default());
        tracer
            .trace_simple_type::<E>()
            .expect("trace synthetic schema enum");
        let (root, _) = tracer
            .trace_simple_type::<T>()
            .expect("trace synthetic schema type");
        let registry = tracer.registry().expect("synthetic registry is complete");
        let json = serde_json::to_string(&(root, registry)).expect("serialize schema");
        sha256_hex(&json)
    }

    mod baseline {
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "variants are traced by serde-reflection")]
        pub enum Mode {
            Idle,
            Active(f64),
        }

        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "fields are traced by serde-reflection")]
        pub struct SidecarShape {
            pub voltage_pu: Option<f64>,
            pub applied: bool,
            pub mode: Mode,
        }
    }
    mod added_field {
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "variants are traced by serde-reflection")]
        pub enum Mode {
            Idle,
            Active(f64),
        }

        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "fields are traced by serde-reflection")]
        pub struct SidecarShape {
            pub voltage_pu: Option<f64>,
            pub applied: bool,
            pub mode: Mode,
            pub extra_flag: bool,
        }
    }
    mod retyped_field {
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "variants are traced by serde-reflection")]
        pub enum Mode {
            Idle,
            Active(f64),
        }

        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "fields are traced by serde-reflection")]
        pub struct SidecarShape {
            pub voltage_pu: Option<f32>,
            pub applied: bool,
            pub mode: Mode,
        }
    }
    mod reordered_fields {
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "variants are traced by serde-reflection")]
        pub enum Mode {
            Idle,
            Active(f64),
        }

        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "fields are traced by serde-reflection")]
        pub struct SidecarShape {
            pub applied: bool,
            pub voltage_pu: Option<f64>,
            pub mode: Mode,
        }
    }
    mod altered_enum_variant {
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "variants are traced by serde-reflection")]
        pub enum Mode {
            Idle,
            Active(f64),
            Faulted,
        }

        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "fields are traced by serde-reflection")]
        pub struct SidecarShape {
            pub voltage_pu: Option<f64>,
            pub applied: bool,
            pub mode: Mode,
        }
    }

    let base_fp = fingerprint_of::<baseline::Mode, baseline::SidecarShape>();
    for (label, altered_fp) in [
        (
            "added field",
            fingerprint_of::<added_field::Mode, added_field::SidecarShape>(),
        ),
        (
            "retyped field",
            fingerprint_of::<retyped_field::Mode, retyped_field::SidecarShape>(),
        ),
        (
            "reordered fields",
            fingerprint_of::<reordered_fields::Mode, reordered_fields::SidecarShape>(),
        ),
        (
            "altered enum variant",
            fingerprint_of::<altered_enum_variant::Mode, altered_enum_variant::SidecarShape>(),
        ),
    ] {
        assert_ne!(
            base_fp, altered_fp,
            "the envelope schema fingerprint must change on {label}"
        );
    }
}

// ---------------------------------------------------------------------------
// Post-update DER state across the fleet snapshot envelope.
// ---------------------------------------------------------------------------

/// A fleet whose homes are the `cz6b_pv_battery_ev` fixture with PV, battery
/// and EV all configured for Category B voltage response and manual storage
/// dispatch, so live DER mutations and their resolved read-back are real.
pub(super) fn build_der_fleet(count: usize) -> SteppableFleet {
    let root = repo_root();
    let home = root.join("tests/fixtures/parity/cz6b_pv_battery_ev");
    let profile = json!({
        "category": "II",
        "volt_var": {"open_loop_response_time_s": 0.0},
        "volt_watt": {"open_loop_response_time_s": 0.0},
    });
    let overrides = json!({
        "PV": {"inverter_capacity_va": 5000.0, "der_1547": profile},
        "Battery": {
            "bms_mode": "\"Manual\"",
            "inverter_capacity_va": 7000.0,
            "der_1547": profile,
        },
        "Electric Vehicle": {
            "driver_mode": "Manual",
            "v2g_enabled": true,
            "v2g_max_discharge_w": 5000.0,
            "charger_capacity_va": 6500.0,
            "der_1547": profile,
        },
    });
    let sim_config = hares_input::SimulationConfig::from_toml(
        r#"
start_time = "2023-06-01T12:00:00-07:00"
duration = 3600
time_res = 900

[[reports]]
name = "frame"
selection = { verbosity = 0 }
destination = "memory"
"#,
    )
    .expect("the DER fleet simulation config parses");
    let configs = (0..count)
        .map(|idx| DwellingConfig {
            hpxml: InputSource::Path(home.join("building.xml")),
            schedule: Some(InputSource::Path(home.join("schedule.csv"))),
            weather: WeatherInput::Path(root.join("data/examples/USA_CO_Denver.epw")),
            defaults: DefaultsSource::directory(repo_defaults_path()),
            settings: DwellingSettings::new(
                sim_config.clone(),
                Some(overrides.clone()),
                idx as i64 + 1,
                None,
            ),
            zone_manifest: None,
        })
        .collect();
    let (fleet, errors) = SteppableFleet::from_configs(configs, 1).expect("the DER fleet builds");
    assert!(errors.is_empty(), "every DER fixture home builds");
    fleet
}

fn der_names(dwelling: &Dwelling) -> (String, String, String) {
    let find = |needle: &str| {
        dwelling
            .equipment()
            .iter()
            .map(|eq| eq.descriptor().name.clone())
            .find(|name| name.contains(needle))
            .unwrap_or_else(|| panic!("the fixture carries equipment named like '{needle}'"))
    };
    (find("PV"), find("Battery"), find("Vehicle"))
}

fn updated_der_profile(category: &str, priority: &str) -> hares_equipment::Der1547Settings {
    serde_json::from_value(json!({
        "category": category,
        "volt_watt": {"open_loop_response_time_s": 0.0},
        "priority": priority,
    }))
    .expect("the replacement DER profile parses")
}

fn update_der_bundle(
    dwelling: &mut Dwelling,
    capacities: (f64, f64, f64),
    settings: &hares_equipment::Der1547Settings,
) {
    let names = der_names(dwelling);
    for (name, capacity_va) in [
        (&names.0, capacities.0),
        (&names.1, capacities.1),
        (&names.2, capacities.2),
    ] {
        assert!(
            dwelling
                .update_der(
                    name,
                    &DerUpdate {
                        inverter_capacity_va: Some(capacity_va),
                        der_1547: Some(Some(settings.clone())),
                    },
                )
                .expect("the DER update succeeds"),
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

/// A fleet snapshot restore installs post-`update_der` live ratings and
/// controllers and refreshes each home's resolved DER metadata; a failed
/// restore rolls the whole fleet back with the resolved read-back intact.
#[test]
fn snapshot_restore_refreshes_post_update_der_metadata_and_rolls_back() {
    let _exclusive = exclusive();
    let mut fleet = build_der_fleet(2);
    fleet.step().expect("the fleet steps");

    let updated = updated_der_profile("III", "Watt");
    update_der_bundle(&mut fleet.dwellings[0], (5200.0, 7200.0, 6600.0), &updated);
    let expected_resolved: Vec<_> = fleet.dwellings.iter().map(resolved_der_metadata).collect();
    let expected_live: Vec<_> = fleet.dwellings.iter().map(live_der_metadata).collect();
    let expected_checkpoints = checkpoints(&fleet);
    let bytes = fleet.snapshot_state(None).expect("the snapshot encodes");

    // Diverge both homes from the captured DER state, then restore.
    let other = updated_der_profile("II", "Var");
    update_der_bundle(&mut fleet.dwellings[0], (5300.0, 7300.0, 6700.0), &other);
    update_der_bundle(&mut fleet.dwellings[1], (5400.0, 7400.0, 6800.0), &other);
    assert_ne!(
        resolved_der_metadata(&fleet.dwellings[0]),
        expected_resolved[0]
    );
    fleet
        .restore_state(&bytes, None)
        .expect("the snapshot restores");
    assert_eq!(checkpoints(&fleet), expected_checkpoints);
    for (idx, dwelling) in fleet.dwellings.iter().enumerate() {
        assert_eq!(
            resolved_der_metadata(dwelling),
            expected_resolved[idx],
            "dwelling {idx}: the resolved read-back follows the restored DER state"
        );
        assert_eq!(
            live_der_metadata(dwelling),
            expected_live[idx],
            "dwelling {idx}: the live equipment matches the restored DER state"
        );
        for (eq, entry) in dwelling
            .equipment()
            .iter()
            .zip(&dwelling.resolved_model().equipment)
        {
            assert_eq!(entry.inverter_capacity_va, eq.inverter_capacity_va());
            assert_eq!(entry.der_1547, eq.resolved_der());
        }
    }

    // A failed restore's Phase-1 component rollback leaves the mutated fleet,
    // including its DER state, resolved read-back, AND live published telemetry
    // / core output (even for an off-home EV and a non-idle disconnected
    // Battery whose persisted checkpoints normalize those fields), untouched.
    let mut corrupt = fleet.snapshot(None).expect("the snapshot captures");
    corrupt.entries[1].checkpoint.equipment_states[0].blob = vec![0xFF; 6];
    let corrupt_frame = corrupt.to_bytes().expect("the corrupt frame encodes");

    // Drive active power on dwelling 0's Battery and EV, then disconnect both
    // between steps so dwelling 0 succeeds Phase 1 and rolls back when
    // dwelling 1's corrupt blob fails.
    let bat_name_0 = fleet.dwellings[0]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type == "Battery")
        .expect("battery on roster")
        .descriptor()
        .name
        .clone();
    let ev_name_0 = fleet.dwellings[0]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type == "EV")
        .expect("EV on roster")
        .descriptor()
        .name
        .clone();
    fleet.dwellings[0]
        .apply_control_validated(
            &bat_name_0,
            ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("battery discharge setpoint");
    fleet.dwellings[0]
        .apply_control_validated(
            &ev_name_0,
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("EV export setpoint");
    fleet.step().expect("active fleet step");
    fleet.dwellings[0]
        .apply_control_validated(
            &ev_name_0,
            ControlSignal::EvPlugIn {
                state: hares_types::EvConnectionState::Disconnected,
            },
            None,
        )
        .expect("EV disconnect");
    fleet.dwellings[0]
        .apply_control_validated(
            &bat_name_0,
            ControlSignal::GridConnect { connected: false },
            None,
        )
        .expect("battery disconnect");

    update_der_bundle(&mut fleet.dwellings[0], (5500.0, 7500.0, 6900.0), &other);
    let live_all_published = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .map(|eq| {
                (
                    eq.descriptor().name.clone(),
                    eq.telemetry().clone(),
                    eq.core_output().clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before_checkpoints = checkpoints(&fleet);
    let before_resolved: Vec<_> = fleet.dwellings.iter().map(resolved_der_metadata).collect();
    let before_live: Vec<_> = fleet.dwellings.iter().map(live_der_metadata).collect();
    let before_published: Vec<_> = fleet.dwellings.iter().map(live_all_published).collect();
    // Precondition: dwelling 0's Battery is in Discharging mode and EV is in
    // Discharging mode with active flows even after their between-step
    // disconnect controls, and non-DER equipment is covered alongside DERs.
    assert!(
        before_published[0].len() > 3,
        "precondition: full roster includes non-DER equipment"
    );
    let bat0 = before_published[0]
        .iter()
        .find(|(name, _, _)| name == &bat_name_0)
        .unwrap();
    assert_eq!(
        bat0.2.state.operating_mode,
        Some(hares_types::OperatingMode::Discharging)
    );
    let ev0 = before_published[0]
        .iter()
        .find(|(name, _, _)| name == &ev_name_0)
        .unwrap();
    assert_eq!(
        ev0.2.state.operating_mode,
        Some(hares_types::OperatingMode::Discharging)
    );
    let err = fleet
        .restore_state(&corrupt_frame, None)
        .expect_err("the corrupt snapshot refuses the restore");
    let FleetError::RestoreFailed { index, .. } = err else {
        panic!("expected a typed restore failure, got: {err:?}");
    };
    assert_eq!(index, 1, "the corrupted home is named");
    assert_eq!(checkpoints(&fleet), before_checkpoints);
    for (idx, dwelling) in fleet.dwellings.iter().enumerate() {
        assert_eq!(
            resolved_der_metadata(dwelling),
            before_resolved[idx],
            "dwelling {idx}: Phase 1's staged metadata never leaks into a rolled-back restore"
        );
        assert_eq!(
            live_der_metadata(dwelling),
            before_live[idx],
            "dwelling {idx}: equipment state rolls back with the failed restore"
        );
        assert_eq!(
            live_all_published(dwelling),
            before_published[idx],
            "dwelling {idx}: every equipment's live telemetry and core output roll back losslessly"
        );
    }
}

/// Encoding a single-dwelling `base.xml` postcard snapshot frame must presize
/// the per-dwelling payload buffer instead of growing from empty via repeated
/// doubling reallocations (`postcard::to_allocvec`).
#[test]
fn single_dwelling_postcard_snapshot_to_bytes_avoids_payload_doubling_reallocations() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = build_fleet(dir.path(), 1, 1);
    for _ in 0..2 {
        fleet.step().expect("step fleet");
    }
    let snapshot = fleet.snapshot(None).expect("capture snapshot");

    let before = hares_types::alloc_count::thread_allocations()
        .expect("fleet unit-test binary installs CountingAllocator");
    let frame = snapshot.to_bytes().expect("encode snapshot frame");
    let after = hares_types::alloc_count::thread_allocations()
        .expect("fleet unit-test binary installs CountingAllocator");
    let allocs = after - before;

    let decoded = FleetSnapshot::from_bytes(&frame).expect("frame round-trips");
    assert_eq!(decoded.len(), 1);
    assert!(
        allocs <= 4,
        "FleetSnapshot::to_bytes for 1 dwelling made {allocs} allocations (frame={} bytes); \
         expected <= 4 with a presized payload buffer instead of postcard::to_allocvec doubling",
        frame.len()
    );
}

/// Representative larger OCHRE fixtures exceed the old 10 KiB fleet payload
/// floor; their snapshot frames must presize each dwelling's payload from the
/// checkpoint's capacity tier without payload-growth reallocations.
#[test]
fn single_dwelling_postcard_snapshot_for_larger_kiva_fixtures_avoids_payload_growth() {
    let _exclusive = exclusive();
    for fixture in [
        "base.xml",
        "base-pv.xml",
        "base-dhw-multiple.xml",
        "base-enclosure-garage.xml",
        "base-foundation-basement-garage.xml",
        "base-misc-loads-large-uncommon.xml",
        "base-hvac-multiple.xml",
    ] {
        let dir = tempdir().expect("temp dir");
        let homes = vec![roster_home(
            dir.path(),
            sample_fixtures().join(fixture),
            1,
            None,
        )];
        let mut fleet = steppable_roster(dir.path(), homes);
        for _ in 0..2 {
            fleet.step().expect("step fleet");
        }
        let snapshot = fleet.snapshot(None).expect("capture snapshot");

        let before = hares_types::alloc_count::thread_allocations()
            .expect("fleet unit-test binary installs CountingAllocator");
        let frame = snapshot.to_bytes().expect("encode snapshot frame");
        let after = hares_types::alloc_count::thread_allocations()
            .expect("fleet unit-test binary installs CountingAllocator");
        let allocs = after - before;

        let decoded = FleetSnapshot::from_bytes(&frame).expect("frame round-trips");
        assert_eq!(decoded.len(), 1);
        assert!(
            allocs <= 4,
            "{fixture}: FleetSnapshot::to_bytes for 1 dwelling made {allocs} allocations \
             (frame={} bytes); expected <= 4 with a payload buffer presized from the checkpoint's \
             capacity tier",
            frame.len()
        );
    }
}
