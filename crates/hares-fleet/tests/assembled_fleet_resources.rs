//! Resource-lifetime coverage for the assembled fleet workflow: repeated
//! success, injected fragment read/write I/O error, budget-refusal, and
//! cancellation cycles return file descriptors, temporary files, writers and
//! dedicated worker threads to their post-warm-up baselines.
//!
//! The fleet's process-global worker-pool cache and the global Rayon pool are
//! process-lifetime: the warm-up cycle initialises them before the baseline
//! is taken, so only per-cycle owned resources are measured here.

mod common;

use std::fs;
use std::path::Path;

use arrow::record_batch::RecordBatch;
use hares_fleet::{
    Fleet, FleetError, FleetHomeRecord, FleetMergeOptions, FleetResultSink, FleetShardPlan,
    FleetSimulateOptions, FragmentPath, SteppableFleet, SteppableFleetOptions,
};

struct AbortingSink {
    aggregate_seen: bool,
    finish_seen: bool,
}

impl FleetResultSink for AbortingSink {
    fn on_home(&mut self, _home: FleetHomeRecord<'_>) -> hares_fleet::fleet::Result<()> {
        Err(FleetError::FleetSink {
            operation: "injected sink cancellation",
            source: Box::new(std::io::Error::other("cancelled")),
        })
    }

    fn on_aggregate(
        &mut self,
        _aggregate: &RecordBatch,
        _covered_weight: &RecordBatch,
    ) -> hares_fleet::fleet::Result<()> {
        self.aggregate_seen = true;
        Ok(())
    }

    fn finish(&mut self) -> hares_fleet::fleet::Result<()> {
        self.finish_seen = true;
        Ok(())
    }
}

fn run_cycle(cycle_root: &Path) {
    let configs = common::home_configs(2);
    let report = common::hourly_report();
    let work = cycle_root.join("work");
    if work.exists() {
        fs::remove_dir_all(&work).expect("previous cycle work directory cleanup");
    }
    fs::create_dir_all(&work).expect("cycle work directory");

    // Resident success: budgeted fleet with a dedicated pool, snapshot and
    // staged restore, then drop.
    let (mut steppable, errors) = SteppableFleet::from_configs_with_options(
        configs.clone(),
        SteppableFleetOptions::new()
            .with_threads(2)
            .with_memory_budget(common::budget(1_000_000_000)),
    )
    .expect("the budgeted resident fleet builds");
    assert!(errors.is_empty(), "every resident home builds: {errors:?}");
    let _ = steppable.step().expect("the resident step runs");
    let frame = steppable
        .snapshot_state(None)
        .expect("the resident snapshot captures");
    let _ = steppable.step().expect("the second resident step runs");
    steppable
        .restore_state(&frame, None)
        .expect("the resident snapshot restores");
    drop(steppable);

    // Resident budget refusal with a dedicated thread count: no pool or
    // partial fleet may remain.
    let error = SteppableFleet::from_configs_with_options(
        configs.clone(),
        SteppableFleetOptions::new()
            .with_threads(2)
            .with_memory_budget(common::tiny_budget()),
    )
    .expect_err("the tiny resident budget refuses");
    assert!(matches!(error, FleetError::MemoryBudgetExceeded { .. }));

    // Sharded fragment production and coordinator merge success.
    let fleet = Fleet::from_buildings(configs).expect("the fragment fleet constructs");
    let plan = FleetShardPlan::contiguous(2, 2).expect("the two-home shard plan");
    let fragments_root = work.join("fragments");
    fs::create_dir_all(&fragments_root).expect("fragments root directory");
    let mut fragments = Vec::new();
    for spec in plan.ranges() {
        let target = fragments_root.join(format!("shard-{}", spec.shard_index()));
        let sliced = fleet.shard(spec).expect("the shard slices the fleet");
        sliced
            .simulate_to_fragment(
                &report,
                &target,
                Some(spec.clone()),
                FleetSimulateOptions::new()
                    .with_chunk_size(common::chunk(1))
                    .with_memory_budget(common::budget(1_000_000_000)),
            )
            .expect("the shard publishes its fragment");
        assert_eq!(
            common::fragment_entries(&target),
            common::expected_fragment_files()
        );
        fragments.push(FragmentPath(target));
    }
    plan.merge_shards(
        &report,
        &fragments,
        FleetMergeOptions::new().with_memory_budget(common::budget(1_000_000_000)),
    )
    .expect("the coordinator merge succeeds");

    // Injected read I/O error: a listed fragment file disappears before the
    // merge opens it.
    fs::remove_file(fragments[0].0.join("values.arrow")).expect("remove values.arrow");
    let error = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("the missing fragment file fails the merge");
    assert!(matches!(error, FleetError::MalformedShardFragment { .. }));

    // Injected write I/O error: the fragment target lives under a regular
    // file, so creating its directory fails with an operating-system error.
    let blocked_parent = work.join("blocked-parent");
    fs::write(&blocked_parent, "not a directory").expect("blocking file");
    let blocked_target = blocked_parent.join("fragment");
    let error = fleet
        .simulate_to_fragment(&report, &blocked_target, None, FleetSimulateOptions::new())
        .expect_err("the unwritable fragment target fails");
    assert!(matches!(error, FleetError::FleetSink { .. }));
    assert!(!blocked_target.exists());

    // Budget refusal on fragment production: the created staging directory
    // is removed when the sink drops.
    let refused_target = work.join("budget-refused");
    let error = fleet
        .simulate_to_fragment(
            &report,
            &refused_target,
            None,
            FleetSimulateOptions::new().with_memory_budget(common::tiny_budget()),
        )
        .expect_err("the tiny fragment budget refuses");
    assert!(matches!(error, FleetError::MemoryBudgetExceeded { .. }));
    assert!(
        !refused_target.exists(),
        "the budget-cancelled fragment staging directory is cleaned up"
    );

    // Cancellation: a sink aborting on its first home cancels the run before
    // the aggregate or finish callbacks.
    let mut sink = AbortingSink {
        aggregate_seen: false,
        finish_seen: false,
    };
    let error = fleet
        .simulate_to_sink(&report, FleetSimulateOptions::new(), &mut sink)
        .expect_err("the aborting sink cancels the run");
    assert!(matches!(error, FleetError::FleetSink { .. }));
    assert!(!sink.aggregate_seen && !sink.finish_seen);

    fs::remove_dir_all(&work).expect("cycle work directory cleanup");
}

#[cfg(target_os = "linux")]
#[test]
fn repeated_assembled_cycles_return_fds_temps_and_dedicated_threads_to_baseline() {
    fn fd_count() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("proc fd directory")
            .count()
    }
    fn thread_count() -> usize {
        fs::read_dir("/proc/self/task")
            .expect("proc task directory")
            .count()
    }

    let temp = tempfile::tempdir().expect("resource cycle directory");
    let cycle_root = temp.path().join("cycles");
    fs::create_dir_all(&cycle_root).expect("cycles root");

    // Warm up lazy process-global initialisation (including the global Rayon
    // pool and cached fleet pools) before taking the baseline.
    run_cycle(&cycle_root);
    let baseline_fds = fd_count();
    let baseline_threads = thread_count();

    for _ in 0..3 {
        run_cycle(&cycle_root);
    }

    assert_eq!(
        fd_count(),
        baseline_fds,
        "file descriptors return to baseline after repeated assembled cycles"
    );
    assert_eq!(
        thread_count(),
        baseline_threads,
        "dedicated pool threads return to baseline after repeated assembled cycles"
    );
    assert_eq!(
        fs::read_dir(&cycle_root)
            .expect("cycles root reads")
            .count(),
        0,
        "no temporary files or incomplete fragments remain"
    );
}
