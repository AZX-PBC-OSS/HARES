//! A cloned borehole history must not change the next record's allocation
//! behavior: the benchmark clones a prepared model immediately before that
//! record, so spare storage capacity is part of the measured workload.

use hares_physics::borehole::{BoreholeConfig, BoreholeGFunctionModel};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocations_for(run: impl FnOnce()) -> u64 {
    let before = thread_allocations().expect("the test installs the counting allocator");
    run();
    thread_allocations()
        .expect("the test installs the counting allocator")
        .saturating_sub(before)
}

#[test]
fn borehole_clone_preserves_next_record_allocation_behavior() {
    for steps in [60usize, 8_760, 35_040] {
        let original = BoreholeGFunctionModel::new(BoreholeConfig::default());
        for step in 0..steps {
            original.record_heat_rate(1_000.0 + step as f64, 60.0);
        }
        let clone = original.clone();

        let original_allocations = allocations_for(|| original.record_heat_rate(2_000.0, 60.0));
        let clone_allocations = allocations_for(|| clone.record_heat_rate(2_000.0, 60.0));

        assert_eq!(
            clone_allocations, original_allocations,
            "cloning the {steps}-step history changed the next record's allocations"
        );
    }
}
