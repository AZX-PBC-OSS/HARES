//! Behavioral tests for caller-specific snapshot and restore checkpoint
//! admission, its budget boundaries, and foreign-profile refusal precedence.

use super::*;
use crate::memory::{MemoryBudget, MemoryComponent};
use crate::{DwellingBuildError, FleetMemoryUsage, FleetSnapshot, SteppableFleetOptions};

fn memory_configs(
    dir: &Path,
    count: usize,
    profile: hares_input::PhysicsProfile,
) -> Vec<DwellingConfig> {
    let mut configs = build_valid_configs(dir, count);
    for config in &mut configs {
        for report in &mut config.settings.sim_config.reports {
            report.destination = hares_input::Destination::Memory;
        }
        config.settings.sim_config.physics_profile = profile;
    }
    configs
}

fn default_budget(max_bytes: u64) -> MemoryBudget {
    MemoryBudget::new(std::num::NonZeroU64::new(max_bytes).expect("nonzero max"))
}

fn fleet_with_budget(
    configs: Vec<DwellingConfig>,
    max_bytes: u64,
    n_threads: usize,
) -> crate::fleet::Result<(SteppableFleet, Vec<DwellingBuildError>)> {
    SteppableFleet::from_configs_with_options(
        configs,
        SteppableFleetOptions::new()
            .with_threads(n_threads)
            .with_memory_budget(default_budget(max_bytes)),
    )
}

fn expect_checkpoint_refusal<T: std::fmt::Debug>(result: crate::fleet::Result<T>) -> FleetError {
    match result {
        Err(err @ FleetError::MemoryBudgetExceeded { .. }) => err,
        other => panic!("expected MemoryBudgetExceeded, got {other:?}"),
    }
}

#[test]
fn fitting_budgeted_snapshot_and_restore_match_unbudgeted_steps() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 2, hares_input::PhysicsProfile::Accurate);

    let (mut unbudgeted, _) = SteppableFleet::from_configs(configs.clone(), 1).expect("unbudgeted");
    let (mut budgeted, _) = fleet_with_budget(configs, 1_000_000_000, 1).expect("budgeted");
    for _ in 0..2 {
        assert_eq!(
            budgeted.step().expect("step"),
            unbudgeted.step().expect("step")
        );
    }
    let unbudgeted_state = unbudgeted
        .snapshot_state(None)
        .expect("unbudgeted snapshot");
    let budgeted_state = budgeted.snapshot_state(None).expect("budgeted snapshot");
    // Budget metadata does not enter the HARESFS envelope: both frames carry
    // the pinned magic, and each fleet's capture is deterministic.
    assert!(unbudgeted_state.starts_with(b"HARESFS\0"));
    assert!(budgeted_state.starts_with(b"HARESFS\0"));
    assert_eq!(
        budgeted
            .snapshot_state(None)
            .expect("budgeted snapshot again"),
        budgeted_state
    );
    assert_eq!(
        unbudgeted
            .snapshot_state(None)
            .expect("unbudgeted snapshot again"),
        unbudgeted_state
    );
    let decoded_budgeted =
        FleetSnapshot::from_bytes(&budgeted_state).expect("decode budgeted frame");
    let decoded_unbudgeted =
        FleetSnapshot::from_bytes(&unbudgeted_state).expect("decode unbudgeted frame");
    assert_eq!(decoded_budgeted.fleet_len, decoded_unbudgeted.fleet_len);
    assert_eq!(
        decoded_budgeted.current_step,
        decoded_unbudgeted.current_step
    );
    assert_eq!(decoded_budgeted.total_steps, decoded_unbudgeted.total_steps);
    assert_eq!(decoded_budgeted.time_res_s, decoded_unbudgeted.time_res_s);
    assert_eq!(
        decoded_budgeted.entries.len(),
        decoded_unbudgeted.entries.len()
    );
    for (budgeted, unbudgeted) in decoded_budgeted
        .entries
        .iter()
        .zip(&decoded_unbudgeted.entries)
    {
        assert_eq!(budgeted.dwelling_index, unbudgeted.dwelling_index);
        assert_eq!(budgeted.bldg_id, unbudgeted.bldg_id);
        assert_eq!(budgeted.checkpoint, unbudgeted.checkpoint);
        assert_eq!(budgeted.runtime, unbudgeted.runtime);
    }

    let unbudgeted_after = unbudgeted.step().expect("unbudgeted step");
    let budgeted_after = budgeted.step().expect("budgeted step");
    assert_eq!(budgeted_after, unbudgeted_after);

    unbudgeted
        .restore_state(&unbudgeted_state, None)
        .expect("unbudgeted restore");
    budgeted
        .restore_state(&budgeted_state, None)
        .expect("budgeted restore");
    assert_eq!(
        budgeted.step().expect("restored budgeted step"),
        unbudgeted.step().expect("restored unbudgeted step")
    );
}

#[test]
fn direct_budgeted_encoding_preserves_the_existing_frame_bytes() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 2, hares_input::PhysicsProfile::Accurate);
    let (mut fleet, _) = SteppableFleet::from_configs(configs, 0).expect("fleet builds");
    fleet.step().expect("step");
    let snapshot = fleet.snapshot(None).expect("snapshot captures");

    let expected = snapshot.to_bytes().expect("existing encoder");
    let direct = snapshot.to_bytes_direct().expect("direct encoder");
    assert_eq!(direct, expected);
    assert!(
        direct.len() as u64
            <= crate::fleet::snapshot::estimated_snapshot_frame_bytes(&snapshot.entries)
    );

    let (mut budgeted, _) = fleet_with_budget(
        memory_configs(dir.path(), 2, hares_input::PhysicsProfile::Accurate),
        1_000_000_000,
        0,
    )
    .expect("budgeted fleet");
    budgeted.step().expect("budgeted step");
    let typed = budgeted.snapshot(None).expect("budgeted typed snapshot");
    let typed_frame = typed.to_bytes().expect("budgeted typed encoding");
    assert_eq!(
        typed_frame,
        budgeted
            .snapshot_state(None)
            .expect("budgeted byte encoding"),
        "the typed and byte-level budgeted paths use the same direct encoding"
    );
}

#[test]
fn snapshot_with_no_checkpoint_headroom_refuses_before_encoding_and_changes_nothing() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate);
    let (mut reference, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("reference");
    reference.step().expect("reference step");
    let usage: FleetMemoryUsage = reference.memory_usage();
    let (mut tight, _) = fleet_with_budget(configs, usage.accounted_bytes, 0).expect("tight");
    tight.step().expect("tight step");
    let expected_next = reference.step().expect("reference next step");

    let err = expect_checkpoint_refusal(tight.snapshot_state(None));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            accounted_bytes,
            attempted_bytes,
            fixed_reserve_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::Checkpoint);
            assert_eq!(home_index, None);
            assert_eq!(bldg_id, None);
            assert_eq!(homes_admitted, 1);
            assert_eq!(fixed_reserve_bytes, 0);
            assert_eq!(accounted_bytes, usage.accounted_bytes);
            assert!(attempted_bytes > accounted_bytes);
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(
        tight.step().expect("tight step after refusal"),
        expected_next
    );
}

#[test]
fn snapshot_estimates_are_caller_specific_and_python_copy_pays_one_more_frame() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate);
    let (mut reference, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("reference");
    let reference_usage = reference.memory_usage();
    let reference_snapshot = reference.snapshot(None).expect("reference snapshot");
    let frame_est =
        crate::fleet::snapshot::estimated_snapshot_frame_bytes(&reference_snapshot.entries);
    assert!(frame_est > 0);
    let reference_bytes = reference
        .snapshot_state(None)
        .expect("reference snapshot bytes");
    assert!(reference_bytes.len() as u64 <= frame_est);

    let max_bytes = reference_usage.accounted_bytes + 2 * frame_est;
    let (mut budgeted, _) = fleet_with_budget(configs.clone(), max_bytes, 0).expect("budgeted");
    let budgeted_bytes = budgeted
        .snapshot_state(None)
        .expect("rust snapshot admits its captured entries and encoded frame");
    assert!(budgeted_bytes.starts_with(b"HARESFS\0"));
    assert!(budgeted_bytes.len() as u64 <= frame_est);

    let err = expect_checkpoint_refusal(budgeted.snapshot_state_with_owned_copy(None));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            attempted_bytes,
            budget_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::Checkpoint);
            assert_eq!(budget_bytes, max_bytes);
            assert!(attempted_bytes > budget_bytes);
        }
        other => panic!("unexpected error: {other}"),
    }

    let (mut with_copy, _) =
        fleet_with_budget(configs, reference_usage.accounted_bytes + 3 * frame_est, 0)
            .expect("fleet with room for capture, frame and Python copy");
    with_copy
        .snapshot_state_with_owned_copy(None)
        .expect("the owned output copy fits beside capture and frame");
}

#[test]
fn snapshot_admission_charges_capture_and_encoded_frame_together() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate);
    let (mut reference, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("reference");
    let reference_usage = reference.memory_usage();
    let reference_snapshot = reference.snapshot(None).expect("reference snapshot");
    let frame = crate::fleet::snapshot::estimated_snapshot_frame_bytes(&reference_snapshot.entries);

    // The captured entries and the directly encoded output coexist. A budget
    // for only one of them must not admit the byte-level snapshot.
    let (mut budgeted, _) = fleet_with_budget(configs, reference_usage.accounted_bytes + frame, 0)
        .expect("budgeted fleet");
    let typed_err = expect_checkpoint_refusal(budgeted.snapshot(None));
    assert!(
        matches!(
            typed_err,
            FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::Checkpoint,
                ..
            }
        ),
        "typed capture must reserve its later direct encoding: {typed_err:?}"
    );

    let err = expect_checkpoint_refusal(budgeted.snapshot_state(None));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            attempted_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::Checkpoint);
            assert_eq!(attempted_bytes, reference_usage.accounted_bytes + 2 * frame);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn restore_refuses_checkpoint_before_decode_or_dwelling_mutation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate);
    let (mut reference, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("reference");
    reference.step().expect("reference step");
    let frame = reference.snapshot_state(None).expect("reference frame");
    let expected_next = reference.step().expect("reference next step");
    let usage = reference.memory_usage();

    let (mut tight, _) = fleet_with_budget(configs, usage.accounted_bytes, 0).expect("tight");
    tight.step().expect("tight step");
    let before_step = tight.current_step();
    let err = expect_checkpoint_refusal(tight.restore_state(&frame, None));
    match err {
        FleetError::MemoryBudgetExceeded { component, .. } => {
            assert_eq!(component, MemoryComponent::Checkpoint);
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(tight.current_step(), before_step, "clock unchanged");
    assert_eq!(tight.step().expect("tight next step"), expected_next);

    // The typed restore path refuses before apply_restore for the same
    // reason and also leaves the dwelling state untouched.
    let typed = FleetSnapshot::from_bytes(&frame).expect("typed snapshot");
    let (mut tight_typed, _) = fleet_with_budget(
        memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate),
        usage.accounted_bytes,
        0,
    )
    .expect("tight typed");
    tight_typed.step().expect("tight typed step");
    let err = expect_checkpoint_refusal(tight_typed.restore(typed, None));
    assert!(matches!(
        err,
        FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::Checkpoint,
            ..
        }
    ));
    assert_eq!(tight_typed.current_step(), before_step);
    assert_eq!(
        tight_typed.step().expect("tight typed next step"),
        expected_next
    );
}

#[test]
fn restore_fits_the_estimated_staging_and_preserves_parity() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate);
    let (mut reference, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("reference");
    reference.step().expect("reference step");
    let frame = reference.snapshot_state(None).expect("reference frame");
    let typed = FleetSnapshot::from_bytes(&frame).expect("typed snapshot");
    let restore_est = crate::fleet::snapshot::estimated_snapshot_restore_bytes(&typed.entries);
    let usage = reference.memory_usage();

    // Rebuild the reference state at its captured step to compare after restore.
    let (mut reference_at_one, _) =
        SteppableFleet::from_configs(configs.clone(), 0).expect("reference at one");
    reference_at_one.step().expect("reference at one step");
    let expected_after_restore = reference_at_one.step().expect("reference after restore");

    let (mut budgeted, _) =
        fleet_with_budget(configs, usage.accounted_bytes + restore_est, 0).expect("budgeted");
    budgeted.step().expect("budgeted step");
    budgeted
        .restore_state(&frame, None)
        .expect("estimated restore staging fits exactly");
    assert_eq!(
        budgeted.step().expect("budgeted after restore"),
        expected_after_restore
    );

    let (mut budgeted_typed, _) = fleet_with_budget(
        memory_configs(dir.path(), 1, hares_input::PhysicsProfile::Accurate),
        usage.accounted_bytes + restore_est,
        0,
    )
    .expect("budgeted typed");
    budgeted_typed.step().expect("budgeted typed step");
    budgeted_typed
        .restore(FleetSnapshot::from_bytes(&frame).expect("typed"), None)
        .expect("typed restore staging fits exactly");
    assert_eq!(
        budgeted_typed.step().expect("budgeted typed after restore"),
        expected_after_restore
    );
}

#[test]
fn foreign_profile_refusal_is_deferred_under_a_budget() {
    use hares_input::PhysicsProfile;

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let source_configs = memory_configs(dir.path(), 1, PhysicsProfile::Accurate);
    let target_configs = memory_configs(dir.path(), 1, PhysicsProfile::Fast);
    let (mut source, _) = SteppableFleet::from_configs(source_configs, 0).expect("source");
    source.step().expect("source step");
    let frame = source.snapshot_state(None).expect("source frame");
    let typed = FleetSnapshot::from_bytes(&frame).expect("typed frame");

    let (mut target, _) = fleet_with_budget(target_configs, 1_000_000_000, 0).expect("target");
    target.step().expect("target step");
    let before = target.snapshot_state(None).expect("target before");

    let assert_profile_refusal = |err: FleetError| match err {
        FleetError::RestoreFailed { source, .. } => match source {
            HaresError::InvalidState(message) => {
                assert!(message.contains("'accurate'"), "{message}");
                assert!(message.contains("'fast'"), "{message}");
                assert!(message.contains("save a new checkpoint"), "{message}");
            }
            other => panic!("expected InvalidState, got {other:?}"),
        },
        other => panic!("expected RestoreFailed, got {other:?}"),
    };
    assert_profile_refusal(
        target
            .restore_state(&frame, None)
            .expect_err("foreign frame restore refused"),
    );
    assert_profile_refusal(
        target
            .restore(typed, None)
            .expect_err("foreign typed restore refused"),
    );
    assert_eq!(
        target.snapshot_state(None).expect("target after"),
        before,
        "refused foreign-profile restore changes no dwelling"
    );

    // A budget that cannot admit the checkpoint transient refuses before
    // payload decode with the checkpoint component, not a malformed frame.
    let usage = source.memory_usage();
    let (mut tight, _) = fleet_with_budget(
        memory_configs(dir.path(), 1, PhysicsProfile::Fast),
        usage.accounted_bytes,
        0,
    )
    .expect("tight target");
    tight.step().expect("tight target step");
    let err = expect_checkpoint_refusal(tight.restore_state(&frame, None));
    assert!(matches!(
        err,
        FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::Checkpoint,
            ..
        }
    ));
}
