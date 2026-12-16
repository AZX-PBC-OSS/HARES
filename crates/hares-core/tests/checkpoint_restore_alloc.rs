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
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{BusId, ControlSignal, PriceSignal};

mod common;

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
