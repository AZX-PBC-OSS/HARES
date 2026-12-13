//! Zero-allocation proof for the recovery effectiveness derivation.
//!
//! `derive_hrv_erv_effectiveness` runs once per ventilation fan while an HPXML
//! dwelling is resolved, and the psychrometric inverse runs inside it. Both are
//! pure stack computations, so a heap allocation would be a per-dwelling cost
//! with no benefit. This file must be a separate test binary because
//! `#[global_allocator]` applies to the whole binary.

use hares_physics::constants::CFM_TO_M3_S;
use hares_physics::ventilation::{
    SensibleRecoveryRating, TotalRecoveryRating, derive_hrv_erv_effectiveness,
};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn recovery_derivation_allocates_nothing_on_the_success_path() {
    let flow_m3_s = 110.0 * CFM_TO_M3_S;

    // Warm up anything lazy before the measured region.
    let warmup = derive_hrv_erv_effectiveness(
        SensibleRecoveryRating::Sre(0.72),
        Some(TotalRecoveryRating::Tre(0.48)),
        flow_m3_s,
        60.0,
    )
    .expect("the oracle inputs are valid");
    std::hint::black_box(warmup);

    let before = thread_allocations().expect("counting allocator is installed");
    for _ in 0..1_000 {
        let derived = derive_hrv_erv_effectiveness(
            SensibleRecoveryRating::Sre(0.72),
            Some(TotalRecoveryRating::Tre(0.48)),
            flow_m3_s,
            60.0,
        )
        .expect("the oracle inputs are valid");
        std::hint::black_box(derived);
    }
    let after = thread_allocations().expect("counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "recovery derivation allocated {} times over 1000 success-path calls",
        after - before
    );
}
