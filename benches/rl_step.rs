mod common;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_core::{Dwelling, DwellingCheckpoint};
use rayon::prelude::*;
use std::time::Duration;

fn bench_rl_step(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let mut group = c.benchmark_group("rl_step");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    // The single-dwelling step registers both profile arms: each arm writes
    // its own explicitly profiled synthetic fixture, and each roster's
    // dwellings and step-0 checkpoints are built once, on the benchmark's
    // first sample, so an iteration pays only the checkpoint restore (outside
    // the timer) and the step itself, never a TOML construction or a dwelling
    // drop.
    for arm in common::PROFILE_ARMS {
        let fixture = common::numbered_path(
            dir,
            &format!("hares-bench-rl-single-{}", arm.profile),
            "toml",
        );
        common::synthetic_toml_case(&fixture, 86_400, arm.profile);

        let single_state: common::BenchState<(Vec<Dwelling>, Vec<DwellingCheckpoint>)> =
            common::BenchState::new();
        group.bench_function(arm.id("dwelling_step_single"), |b| {
            single_state.with(
                || {
                    let dwellings = vec![
                        Dwelling::from_toml_config_with_reports(&fixture, Some(Vec::new()))
                            .expect("create dwelling"),
                    ];
                    let checkpoints = common::save_checkpoints(&dwellings);
                    (dwellings, checkpoints)
                },
                |(dwellings, checkpoints)| {
                    b.iter_custom(|iters| {
                        common::measure_with_reset(
                            iters,
                            dwellings,
                            |dwellings| common::restore_checkpoints(dwellings, checkpoints),
                            |dwellings| {
                                let _ = dwellings[0].step().expect("single dwelling step");
                            },
                        )
                    })
                },
            );
        });
    }

    // The vector step is a single-run Fast arm: its criterion IDs keep the
    // historical unsuffixed shape.
    let fixture = common::numbered_path(dir, "hares-bench-rl-single-fast-vector", "toml");
    common::synthetic_toml_case(&fixture, 86_400, common::FAST_ARM.profile);
    for n in [10usize, 100usize] {
        let state: common::BenchState<(Vec<Dwelling>, Vec<DwellingCheckpoint>)> =
            common::BenchState::new();
        group.bench_with_input(BenchmarkId::new("vec_dwelling_step", n), &n, |b, _n| {
            state.with(
                || {
                    let dwellings: Vec<Dwelling> = (0..n)
                        .map(|_| {
                            Dwelling::from_toml_config_with_reports(&fixture, Some(Vec::new()))
                                .expect("create vector dwelling")
                        })
                        .collect();
                    let checkpoints = common::save_checkpoints(&dwellings);
                    (dwellings, checkpoints)
                },
                |(dwellings, checkpoints)| {
                    b.iter_custom(|iters| {
                        common::measure_with_reset(
                            iters,
                            dwellings,
                            |dwellings| common::restore_checkpoints(dwellings, checkpoints),
                            |dwellings| {
                                dwellings.par_iter_mut().for_each(|dwelling| {
                                    let _ = dwelling.step().expect("vector dwelling step");
                                });
                            },
                        )
                    })
                },
            );
        });
    }

    group.finish();
}

criterion_group!(benches, bench_rl_step);
criterion_main!(benches);
