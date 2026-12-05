mod common;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_core::Dwelling;
use rayon::prelude::*;
use std::path::PathBuf;
use std::time::Duration;

fn bench_rl_step(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let mut group = c.benchmark_group("rl_step");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    // The synthetic fixture is written once, outside every timed and setup
    // region: each setup call constructs its dwelling from the already
    // written file, so no iteration pays a disk write and the timed closure
    // is unchanged. The fixture is read-only after this point.
    let single_path = common::numbered_path(dir, "hares-bench-rl-single", "toml");
    common::synthetic_toml_case(&single_path, 86_400);

    group.bench_function("dwelling_step_single", |b| {
        b.iter_batched(
            || {
                Dwelling::from_toml_config_with_reports(&single_path, Some(Vec::new()))
                    .expect("create dwelling")
            },
            |mut dwelling| {
                let _ = dwelling.step().expect("single dwelling step");
            },
            // A single dwelling is cheap to hold, but SmallInput batches
            // iters/10 of them in memory at once; LargeInput cuts the
            // batch to iters/1000, so a long sample cannot pre-allocate
            // thousands of full dwellings.
            criterion::BatchSize::LargeInput,
        );
    });

    for n in [10usize, 100usize] {
        // The vector's n fixtures are written once, outside setup; each
        // setup call constructs n fresh dwellings from them.
        let paths: Vec<PathBuf> = (0..n)
            .map(|idx| {
                let path = common::numbered_path(dir, &format!("hares-bench-rl-vec-{idx}"), "toml");
                common::synthetic_toml_case(&path, 86_400);
                path
            })
            .collect();
        // The 100-dwelling vector is a large input in its own right, so
        // its setup holds one batch at a time (PerIteration); the
        // 10-dwelling vector uses the reduced LargeInput batch.
        let batch_size = if n == 100 {
            criterion::BatchSize::PerIteration
        } else {
            criterion::BatchSize::LargeInput
        };
        group.bench_with_input(BenchmarkId::new("vec_dwelling_step", n), &n, |b, _n| {
            b.iter_batched(
                || {
                    paths
                        .iter()
                        .map(|path| {
                            Dwelling::from_toml_config_with_reports(path, Some(Vec::new()))
                                .expect("create vector dwelling")
                        })
                        .collect::<Vec<_>>()
                },
                |mut dwellings| {
                    dwellings.par_iter_mut().for_each(|dwelling| {
                        let _ = dwelling.step().expect("vector dwelling step");
                    });
                },
                batch_size,
            );
        });
    }

    group.finish();
}

criterion_group!(benches, bench_rl_step);
criterion_main!(benches);
