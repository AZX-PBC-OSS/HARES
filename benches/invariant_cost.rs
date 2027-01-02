//! The per-step equipment enforcement bench: what the enforcement block
//! costs per step. Per equipment per step the pipeline captures the
//! pre-step rollback ports and, on the step's success, runs the
//! core-output contract check, the port/core electrical consistency check,
//! and the per-equipment thermal consistency check; the block is
//! unconditional in every build profile (the checks
//! compile and run in release too, warm-up included). The bench steps the
//! two shared fixtures with the block on (the default, the untouched
//! path) and off (`set_step_validation_enabled`, the measurement
//! instrument whose witness runs before anything is timed). The arms are
//! separate Criterion benchmarks at the group's 10-sample minimum, not
//! paired samples, so the difference between their median estimates
//! describes the block's per-step cost and the off arm is the comparison
//! the number is read against.
//!
//! The two rosters bound the cost's shape the way the checkpoint bench's
//! do: the synthetic TOML dwelling (one zone, one furnace, 60 s steps) is
//! the single-equipment floor, and the HPXML base.xml fixture at the
//! fleet shape (900 s steps, no own reports) is the eight-equipment
//! roster the fleet and single_building benches run, so the block runs
//! eight times per step. Both rosters run constant weather, so the
//! march's samples step the same steady state and the arms' medians
//! compare like for like. The fixtures are written once, each roster's
//! dwelling and its step-0 checkpoint are built once, and every iteration
//! restores the checkpoint outside the timed region and marches the
//! dwelling from the run's first step, so every iteration times the same
//! stretch of the same fixture and no iteration meets the run's end.

mod common;

use std::time::Duration;

use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, criterion_group, criterion_main, measurement::WallTime,
};
use hares_core::Dwelling;

/// One roster's two arms: the block on (the default, the untouched path)
/// and off (`set_step_validation_enabled`), each from the roster's dwelling
/// restored to its step-0 checkpoint. The on and off arms run one after the
/// other per roster, each as its own Criterion benchmark with the group's
/// 10-sample minimum rather than paired samples. The dwelling and its
/// checkpoint are built once, on the first arm's first sample, so a filtered
/// run skips the roster's construction; each iteration restores the
/// checkpoint and sets the arm's validation flag outside the timer, so the
/// timed region is only the arm's march.
fn bench_arm<F: Fn() -> Dwelling>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    profile_arm: common::ProfileArm,
    size: &str,
    arm_steps: u64,
    build: F,
) {
    let state: common::BenchState<(Dwelling, Vec<_>)> = common::BenchState::new();
    for (validation_arm, enabled) in [("on", true), ("off", false)] {
        group.bench_function(BenchmarkId::new(validation_arm, profile_arm.id(size)), |b| {
            state.with(
                || {
                    let dwelling = build();
                    let checkpoints = common::save_checkpoints(std::slice::from_ref(&dwelling));
                    (dwelling, checkpoints)
                },
                |(dwelling, checkpoints)| {
                    b.iter_custom(|iters| {
                        common::measure_with_reset(
                            iters,
                            dwelling,
                            |dwelling| {
                                common::restore_checkpoints(
                                    std::slice::from_mut(dwelling),
                                    checkpoints,
                                );
                                dwelling.set_step_validation_enabled(enabled);
                            },
                            |dwelling| {
                                for _ in 0..arm_steps {
                                    dwelling.step().unwrap_or_else(|err| {
                                        panic!(
                                            "invariant_cost {validation_arm}/{size} ({}): the step runs: {err}",
                                            profile_arm.profile
                                        )
                                    });
                                }
                            },
                        )
                    })
                },
            );
        });
    }
}

fn bench_invariant_cost(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();

    // The instrument witness, once, outside the timed regions: the
    // enforcement block fails a violation's step in the default and
    // re-enabled states and runs it clean in the off state, for both
    // violation flavors. A bench whose comparison arm silently skipped
    // the block would measure nothing; the same assertions run in the
    // bench_construction suite at suite cost.
    let mut group = c.benchmark_group("invariant_cost");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    for profile_arm in common::PROFILE_ARMS {
        // The witness is run per profile arm, outside the timed regions.
        common::assert_validation_witness(dir, profile_arm.profile);

        // The fixtures are written once here, outside every timed and setup
        // region; each roster's dwelling and its step-0 checkpoint are built
        // once, on the roster's first sample, so an iteration pays only the
        // checkpoint restore (outside the timer) and the arm's march from the
        // run's first step.
        let small_path = common::invariant_cost_small_fixture(dir, profile_arm.profile);
        bench_arm(
            &mut group,
            profile_arm,
            "small",
            common::INVARIANT_COST_SMALL_ARM_STEPS,
            || common::invariant_cost_small_dwelling_at(&small_path),
        );
        let large_config = common::invariant_cost_large_config(dir, 1, profile_arm.profile);
        bench_arm(
            &mut group,
            profile_arm,
            "large",
            common::INVARIANT_COST_LARGE_ARM_STEPS,
            || {
                Dwelling::from_config(large_config.clone())
                    .expect("the invariant-cost bench's large dwelling builds")
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_invariant_cost);
criterion_main!(benches);
