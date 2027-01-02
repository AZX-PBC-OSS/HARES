//! Assembled end-to-end fleet workflow tests: binary dwelling checkpoints
//! through the staged thermal restore, budgeted resident fleet snapshots,
//! and budgeted sharded fragment production merged back to the single-process
//! unbudgeted reference.

mod common;

use hares_core::{CheckpointCodec, Dwelling, DwellingCheckpoint, SNAPSHOT_MAGIC};
use hares_fleet::{
    Fleet, FleetMergeOptions, FleetShardPlan, FleetSimulateOptions, FragmentPath, SteppableFleet,
    SteppableFleetOptions,
};

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

#[test]
fn binary_doorway_checkpoint_staged_restore_continues_bitwise() {
    let config = multizone_fixture::multizone_config(6, false, Vec::new());
    let mut source = Dwelling::from_config(config.clone()).expect("the doorway source builds");
    for _ in 0..3 {
        source.step().expect("the source doorway step succeeds");
    }
    let checkpoint = source
        .save_checkpoint()
        .expect("the doorway checkpoint saves");
    let binary = checkpoint
        .to_bytes_with_codec(CheckpointCodec::Postcard)
        .expect("the doorway binary frame encodes");
    assert!(binary.starts_with(&SNAPSHOT_MAGIC));
    let decoded = DwellingCheckpoint::from_bytes_auto(&binary).expect("the binary frame decodes");
    assert_eq!(decoded, checkpoint);

    let runtime = source.save_runtime_state();
    let mut target = Dwelling::from_config(config.clone()).expect("the doorway target builds");
    target.step().expect("the target diverges one step");
    let prepared = target
        .prepare_checkpoint_restore(&decoded, &runtime, None)
        .expect("the staged full restore prepares");
    target.commit_prepared_restore(prepared);
    for _ in 0..3 {
        let expected = source.step().expect("the source continuation succeeds");
        let actual = target
            .step()
            .expect("the restored target continuation succeeds");
        assert_eq!(
            common::step_bits(&actual),
            common::step_bits(&expected),
            "the staged thermal restore continues the doorway trajectory bitwise"
        );
    }

    let mut building_target =
        Dwelling::from_config(multizone_fixture::multizone_config(6, false, Vec::new()))
            .expect("the doorway building-state target builds");
    building_target
        .restore_building_state(&decoded)
        .expect("the staged building-state restore succeeds");
    building_target
        .step()
        .expect("the building-state-restored doorway home steps");
}

#[test]
fn budgeted_resident_snapshot_restore_matches_unbudgeted_trajectory_bitwise() {
    let configs = common::home_configs(2);
    let (mut budgeted, errors) = SteppableFleet::from_configs_with_options(
        configs.clone(),
        SteppableFleetOptions::new()
            .with_threads(2)
            .with_memory_budget(common::budget(1_000_000_000)),
    )
    .expect("the budgeted resident fleet builds");
    assert!(errors.is_empty(), "every budgeted home builds: {errors:?}");
    let (mut unbudgeted, errors) =
        SteppableFleet::from_configs(configs, 0).expect("the unbudgeted resident fleet builds");
    assert!(
        errors.is_empty(),
        "every unbudgeted home builds: {errors:?}"
    );

    let usage = budgeted.memory_usage();
    assert_eq!(usage.budget_bytes, Some(1_000_000_000));
    assert!(
        usage
            .accounted_bytes
            .saturating_add(usage.fixed_reserve_bytes)
            <= 1_000_000_000
    );

    let first_budgeted = common::step_batch_bits(budgeted.step().expect("the budgeted step runs"));
    let first_unbudgeted =
        common::step_batch_bits(unbudgeted.step().expect("the unbudgeted step runs"));
    assert_eq!(first_budgeted, first_unbudgeted);

    let frame = budgeted
        .snapshot_state(None)
        .expect("the budgeted fleet snapshot captures");
    assert!(frame.starts_with(b"HARESFS\0"));

    let forward_unbudgeted =
        common::step_batch_bits(unbudgeted.step().expect("the unbudgeted next step runs"));
    let forward_budgeted =
        common::step_batch_bits(budgeted.step().expect("the budgeted next step runs"));
    assert_eq!(forward_budgeted, forward_unbudgeted);

    budgeted
        .restore_state(&frame, None)
        .expect("the budgeted fleet restores");
    let replayed = common::step_batch_bits(budgeted.step().expect("the restored step runs"));
    assert_eq!(
        replayed, forward_unbudgeted,
        "the restored budgeted fleet replays the captured continuation bitwise"
    );
}

#[test]
fn budgeted_sharded_fragments_merge_to_the_unbudgeted_single_process_result() {
    let configs = common::home_configs(4);
    let report = common::hourly_report();
    let chunk = common::chunk(64);

    let reference_fleet =
        Fleet::from_buildings(configs.clone()).expect("the reference fleet constructs");
    let reference = reference_fleet
        .simulate(&report, 0, chunk)
        .expect("the unbudgeted single-process reference runs");

    let fleet = Fleet::from_buildings(configs).expect("the sharded producer fleet constructs");
    let plan = FleetShardPlan::contiguous(4, 2).expect("the contiguous shard plan");
    let temp = tempfile::tempdir().expect("assembled workflow directory");
    let mut fragments = Vec::new();
    for spec in plan.ranges() {
        let sliced = fleet.shard(spec).expect("the shard slices the fleet");
        let target = temp.path().join(format!("shard-{}", spec.shard_index()));
        let summary = sliced
            .simulate_to_fragment(
                &report,
                &target,
                Some(spec.clone()),
                FleetSimulateOptions::new()
                    .with_chunk_size(common::chunk(1))
                    .with_memory_budget(common::budget(1_000_000_000)),
            )
            .expect("the budgeted shard publishes its fragment");
        assert_eq!(summary.homes, spec.home_range().len());
        assert_eq!(
            common::fragment_entries(&target),
            common::expected_fragment_files(),
            "the published fragment contains only its canonical files"
        );
        fragments.push(FragmentPath(target));
    }

    let merged = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(common::budget(1_000_000_000)),
        )
        .expect("the budgeted coordinator merge succeeds");
    common::assert_merged_matches(&merged, &reference, "assembled budgeted sharded merge");
}
