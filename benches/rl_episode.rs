mod common;

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use hares_core::Dwelling;
use hares_input::PhysicsProfile;
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use rayon::prelude::*;

// ---------------------------------------------------------------------------
// Allocation tracking
// ---------------------------------------------------------------------------
// The bench installs the workspace's shared per-thread counting allocator.
// The parallel groups time uncounted; per-episode allocation counts come
// from the sequential counting pass in `bench_episode_vec`, which runs on
// the bench thread outside the timed loop and says so in its label.

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn alloc_snapshot() -> u64 {
    thread_allocations().expect("the bench installs the counting allocator")
}

/// Whether the sequential allocation-printing pass is requested
/// (`HARES_BENCH_PRINT_ALLOCS=1`). The pass steps a whole episode again on
/// the bench thread, so it is off unless asked for; the real allocation
/// regressions are gated by the dedicated allocation tests.
fn print_allocs_requested() -> bool {
    std::env::var("HARES_BENCH_PRINT_ALLOCS").as_deref() == Ok("1")
}

// ---------------------------------------------------------------------------
// Observation field sets
// ---------------------------------------------------------------------------
// Synthetic dwelling (furnace + electricity) produces zone "Indoor" and
// equipment "Electric Furnace" (canonical HPXML heating name).

const NARROW_FIELDS: &[&str] = &[
    "outdoor_temp",
    "zone_temp[Indoor]",
    "total_power_w",
    "equipment_power[Electric Furnace]",
    "setpoint_heat[Indoor]",
];

fn wide_fields() -> Vec<&'static str> {
    let base: &[&str] = &[
        "outdoor_temp",
        "outdoor_humidity_ratio",
        "total_power_w",
        "reactive_power_var",
        "zone_temp[Indoor]",
        "setpoint_heat[Indoor]",
        "setpoint_cool[Indoor]",
        "zone_energy_balance[Indoor]",
        "equipment_soc[Electric Furnace]",
        "equipment_power[Electric Furnace]",
    ];
    let mut fields = Vec::with_capacity(55);
    while fields.len() < 55 {
        fields.extend_from_slice(base);
    }
    fields.truncate(55);
    fields
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const EPISODE_96: usize = 96;
const EPISODE_8760: usize = 8760;

// The bench's synthetic fixture is the shared one (benches/common.rs); its
// one construction path is exercised by the bench_construction suite test.
// Each fixture is written once, outside every timed and setup region, so no
// iteration pays a disk write; `dwelling_at` constructs from the written
// file, the work the bench measures.
fn write_episode_fixture(
    dir: &Path,
    tag: &str,
    duration_s: i64,
    time_res_s: i64,
    profile: PhysicsProfile,
) -> PathBuf {
    let path = common::numbered_path(
        dir,
        &format!("hares-bench-rl-episode-{tag}-{}", profile),
        "toml",
    );
    std::fs::write(
        &path,
        common::synthetic_toml(duration_s, time_res_s, profile),
    )
    .expect("write TOML");
    path
}

fn dwelling_at(path: &Path) -> Dwelling {
    Dwelling::from_toml_config_with_reports(path, Some(Vec::new())).expect("create dwelling")
}

// ---------------------------------------------------------------------------
// Benchmarks
// ---------------------------------------------------------------------------

fn bench_rl_episode(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    bench_reset(c, dir);
    bench_observation_vec(c, dir);
    bench_episode_single(c, dir);
    bench_episode_vec(c, dir);
    bench_batch_step(c, dir);
    bench_rl_boundary(c, dir);
}

/// Benchmark: Dwelling construction (the "reset" path).
fn bench_reset(c: &mut Criterion, dir: &Path) {
    let mut group = c.benchmark_group("rl_episode/reset");
    group.sample_size(30);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    for arm in common::PROFILE_ARMS {
        let reset_fixture = write_episode_fixture(dir, "reset", 86_400, 60, arm.profile);
        group.bench_function(arm.id("from_toml_config"), |b| {
            b.iter(|| {
                black_box(
                    Dwelling::from_toml_config_with_reports(&reset_fixture, Some(Vec::new()))
                        .expect("create dwelling"),
                );
            });
        });
    }

    group.finish();
}

/// Benchmark: `to_observation_vec` with narrow (5) and wide (55) field sets.
fn bench_observation_vec(c: &mut Criterion, dir: &Path) {
    let mut group = c.benchmark_group("rl_episode/observation_vec");
    group.sample_size(40);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    // Profile-neutral observation microbench: the existing IDs stay the
    // single-run Fast arm.
    let observation_fixture =
        write_episode_fixture(dir, "observation", 86_400, 60, common::FAST_ARM.profile);
    let mut dwelling = dwelling_at(&observation_fixture);
    dwelling.step().expect("step");
    let telemetry = dwelling.telemetry().unwrap();

    group.bench_function("narrow_5_fields", |b| {
        b.iter(|| {
            black_box(
                telemetry
                    .observation_vec(
                        NARROW_FIELDS,
                        &mut hares_core::ObservationWarnOnce::default(),
                    )
                    .expect("obs"),
            )
        });
    });

    let wide = wide_fields();
    group.bench_function("wide_55_fields", |b| {
        b.iter(|| {
            black_box(
                telemetry
                    .observation_vec(&wide, &mut hares_core::ObservationWarnOnce::default())
                    .expect("obs"),
            )
        });
    });

    group.finish();
}

/// Benchmark: full episode lifecycle for a single dwelling.
///
/// Each episode: create dwelling → step N times (with telemetry + observation
/// after each step).  Measured at 96 steps (1 day / 15-min) and 8 760 steps
/// (1 year / 1-hour).
fn bench_episode_single(c: &mut Criterion, dir: &Path) {
    let mut group = c.benchmark_group("rl_episode/episode_single");
    group.throughput(Throughput::Elements(1));

    for &num_steps in &[EPISODE_96, EPISODE_8760] {
        let (time_res_s, duration_s, label) = if num_steps == EPISODE_96 {
            (900, 86_400, "96_steps")
        } else {
            // The episode's 8,760 steps are one year of hourly elements,
            // and the synthetic fixture's start is 2024-01-01: a leap
            // year. The typical-weather rule's Feb 29 skip removes the
            // interval's Feb 29 (86,400 s), so a 365-day duration holds
            // 8,736 steps and the episode's 8,760th step is past the
            // configured end (the run steps 8,736 times, then refuses:
            // "simulation already reached configured end"). The duration is
            // 366 days: with the skip, exactly 8,760 steps; without it,
            // 8,784, and the 8,760-step loop is inside the run either
            // way. The constants are the shared bench constants
            // (common::YEAR_EPISODE_*), the same shapes the
            // bench_construction suite's year witnesses run.
            (
                common::YEAR_EPISODE_TIME_RES_S,
                common::YEAR_EPISODE_DURATION_S,
                "8760_steps",
            )
        };

        let sample_size = 10;
        let warm_up = Duration::from_secs(2);
        let measure = if num_steps == EPISODE_96 {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(6)
        };
        group.sample_size(sample_size);
        group.warm_up_time(warm_up);
        group.measurement_time(measure);

        for arm in common::PROFILE_ARMS {
            let fixture = write_episode_fixture(dir, label, duration_s, time_res_s, arm.profile);
            let bench_id = arm.id(label);
            group.bench_function(bench_id.clone(), |b| {
                b.iter_custom(|iters| {
                    let before_alloc = alloc_snapshot();
                    let start = std::time::Instant::now();
                    for _ in 0..iters {
                        let mut dwelling = dwelling_at(&fixture);
                        for _ in 0..num_steps {
                            dwelling.step().expect("step");
                            let t = dwelling.telemetry().unwrap();
                            black_box(
                                t.observation_vec(
                                    NARROW_FIELDS,
                                    &mut hares_core::ObservationWarnOnce::default(),
                                )
                                .expect("obs"),
                            );
                        }
                    }
                    let elapsed = start.elapsed();
                    // The allocations-per-episode figure is a diagnostic, not a
                    // gate: the real allocation regressions are gated by the
                    // dedicated allocation tests, so it is off unless
                    // HARES_BENCH_PRINT_ALLOCS=1 asks for it and the timed
                    // closure carries no stderr write by default.
                    if print_allocs_requested() {
                        let allocs_per_episode =
                            (alloc_snapshot().saturating_sub(before_alloc)) / iters;
                        eprintln!(
                            "rl_episode/episode_single/{bench_id}: ~{allocs_per_episode} allocs/episode"
                        );
                    }
                    elapsed
                });
            });
        }
    }

    group.finish();
}

/// Benchmark: full episode lifecycle for a vector of dwellings.
///
/// Each episode: create N dwellings → step all N times (in parallel)
/// → collect observations from all.  The 16, 64 and 256 dwelling 96-step
/// episodes and the 16-dwelling year episode run on every PR; the
/// redundant multi-minute 64-dwelling and 256-dwelling year stress combos
/// are gated behind `HARES_BENCH_FULL_SCALE=1`.
///
/// Note: `to_observation_vec` is called once per dwelling after all steps complete
/// (not per-step). This measures episode-end observation overhead rather than
/// per-step observation cost. Contrast with `bench_episode_single` where observation
/// is collected at every step. Both are valid measurements for different RL workflows.
fn bench_episode_vec(c: &mut Criterion, dir: &Path) {
    let mut group = c.benchmark_group("rl_episode/episode_vec");

    // The 16, 64 and 256 dwelling 96-step episodes and the 16-dwelling
    // year episode run on every PR; the redundant multi-minute
    // 64-dwelling and 256-dwelling year stress combos are gated behind
    // HARES_BENCH_FULL_SCALE=1.
    let mut configs: Vec<(usize, i64, i64, &str)> = vec![
        (16, 900, 86_400, "16d_96s_15min"),
        (64, 900, 86_400, "64d_96s_15min"),
        (256, 900, 86_400, "256d_96s_15min"),
        // The 8760-step year episode: the 366-day duration (not 365) is
        // the boundary fix the single-episode bench's comment carries:
        // the leap-year start's Feb 29 is skipped under the typical
        // weather rule, so 365 days holds 8,736 steps and the 8,760th
        // step is past the configured end; 366 days holds exactly 8,760
        // with the skip and 8,784 without it. The constants are the
        // shared bench constants (common::YEAR_EPISODE_*).
        (
            16,
            common::YEAR_EPISODE_TIME_RES_S,
            common::YEAR_EPISODE_DURATION_S,
            "16d_8760s_1hr",
        ),
    ];
    if common::full_scale_requested() {
        configs.push((
            64,
            common::YEAR_EPISODE_TIME_RES_S,
            common::YEAR_EPISODE_DURATION_S,
            "64d_8760s_1hr",
        ));
        configs.push((
            256,
            common::YEAR_EPISODE_TIME_RES_S,
            common::YEAR_EPISODE_DURATION_S,
            "256d_8760s_1hr",
        ));
    }

    for &(num_dwellings, time_res_s, duration_s, label) in &configs {
        group.throughput(Throughput::Elements(num_dwellings as u64));
        group.sample_size(10);
        group.warm_up_time(Duration::from_secs(2));
        group.measurement_time(Duration::from_secs(5));

        let num_steps: usize = if duration_s == 86_400 {
            EPISODE_96
        } else {
            EPISODE_8760
        };
        for arm in common::PROFILE_ARMS {
            let fixture = write_episode_fixture(dir, label, duration_s, time_res_s, arm.profile);
            let bench_id = arm.id(label);

            // Per-thread counting cannot see allocations on rayon worker
            // threads, so the allocations-per-episode figure comes from a
            // separate counting pass that steps the same dwellings sequentially
            // with `iter_mut()` on the bench thread, outside the timed loop.
            // The 2.24M-step 256-dwelling year pass is minutes long, so it is
            // off unless HARES_BENCH_PRINT_ALLOCS=1 asks for it; the real
            // allocation regressions are gated by the dedicated allocation
            // tests, and the timed loop below stays parallel and uncounted.
            if print_allocs_requested() {
                let before_alloc = alloc_snapshot();
                let mut dwellings: Vec<Dwelling> =
                    (0..num_dwellings).map(|_| dwelling_at(&fixture)).collect();
                for _ in 0..num_steps {
                    dwellings.iter_mut().for_each(|dwelling| {
                        dwelling.step().expect("step");
                    });
                }
                for dwelling in &dwellings {
                    let t = dwelling.telemetry().unwrap();
                    black_box(
                        t.observation_vec(
                            NARROW_FIELDS,
                            &mut hares_core::ObservationWarnOnce::default(),
                        )
                        .expect("obs"),
                    );
                }
                let allocs_per_episode = alloc_snapshot().saturating_sub(before_alloc);
                eprintln!(
                    "rl_episode/episode_vec/{bench_id}: ~{allocs_per_episode} allocs/episode (counted on the sequential pass outside the timed loop)"
                );
            }

            group.bench_with_input(
                BenchmarkId::new("full_episode", bench_id),
                &label,
                |b, _label| {
                    b.iter_custom(|iters| {
                        let start = std::time::Instant::now();
                        for _ in 0..iters {
                            let mut dwellings: Vec<Dwelling> =
                                (0..num_dwellings).map(|_| dwelling_at(&fixture)).collect();
                            for _ in 0..num_steps {
                                dwellings.par_iter_mut().for_each(|dwelling| {
                                    dwelling.step().expect("step");
                                });
                            }
                            for dwelling in &dwellings {
                                let t = dwelling.telemetry().unwrap();
                                black_box(
                                    t.observation_vec(
                                        NARROW_FIELDS,
                                        &mut hares_core::ObservationWarnOnce::default(),
                                    )
                                    .expect("obs"),
                                );
                            }
                        }
                        start.elapsed()
                    });
                },
            );
        }
    }

    group.finish();
}

/// Benchmark: batch-step pattern (parallel step + observation) directly in Rust.
///
/// Mirrors what Python `batch_step_py()` does: each dwelling is stepped and its
/// observation vector collected in one parallel pass.  Benchmarked for 16, 64,
/// and 256 dwellings at a single timestep to isolate the batching overhead.
fn bench_batch_step(c: &mut Criterion, dir: &Path) {
    let mut group = c.benchmark_group("rl_episode/batch_step");

    let time_res_s = 900;
    let duration_s = 86_400;
    // Profile-neutral batch-step microbench: the existing IDs remain the
    // single-run Fast arm.
    let batch_fixture = write_episode_fixture(
        dir,
        "batch",
        duration_s,
        time_res_s,
        common::FAST_ARM.profile,
    );

    for &num_dwellings in &[16usize, 64, 256] {
        group.throughput(Throughput::Elements(num_dwellings as u64));
        group.sample_size(20);
        group.warm_up_time(Duration::from_secs(1));
        group.measurement_time(Duration::from_secs(3));

        // The dwellings and their step-0 checkpoints are built once per
        // benchmark, on its first sample; each iteration restores the
        // checkpoints before the timer starts, so the timed routine is the
        // parallel step plus observation from step 0, never a construction
        // or a dwelling drop.
        let state: common::BenchState<(Vec<Dwelling>, Vec<_>)> = common::BenchState::new();
        group.bench_with_input(
            BenchmarkId::new("step_and_observe", num_dwellings),
            &num_dwellings,
            |b, _num_dwellings| {
                state.with(
                    || {
                        let dwellings: Vec<Dwelling> = (0..num_dwellings)
                            .map(|_| dwelling_at(&batch_fixture))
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
                                        black_box(dwelling.step().expect("step"));
                                        let t = dwelling.telemetry().unwrap();
                                        black_box(
                                            t.observation_vec(
                                                NARROW_FIELDS,
                                                &mut hares_core::ObservationWarnOnce::default(),
                                            )
                                            .expect("obs"),
                                        );
                                    });
                                },
                            )
                        })
                    },
                );
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_rl_episode);
criterion_main!(benches);
/// The RL boundary: the path a policy runs. Each step applies one fixed
/// action through `apply_control` (a thermal setpoint on the furnace),
/// reads the observation through the frozen plan, and computes the
/// default reward (minus the step's net power in kW, converted once from
/// the step's watts), the per-step work the raw `Dwelling::step` benches
/// above exclude. 8 and 16 envs, a day's episode at the two RL time
/// resolutions (900 s and 60 s), the real observation width (the
/// narrow five-field set, no padded duplication); the throughput unit is
/// the env-step, so the published number is env-steps/s. The raw step
/// benches keep their own names as the engine-side baseline.
fn bench_rl_boundary(c: &mut Criterion, dir: &Path) {
    use hares_types::ControlSignal;

    let mut group = c.benchmark_group("rl_boundary");
    let signal = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: Some(2.0),
    };
    let fields: Vec<String> = NARROW_FIELDS.iter().map(|s| (*s).to_string()).collect();
    for &n_envs in &[8usize, 16] {
        for &(time_res_s, label, warm_up_s, measure_s) in &[
            (900i64, "res900s", 1u64, 4u64),
            (60i64, "res60s", 2u64, 6u64),
        ] {
            let n_steps = (86_400i64 / time_res_s) as usize;
            group.throughput(Throughput::Elements((n_envs * n_steps) as u64));
            group.sample_size(10);
            group.warm_up_time(Duration::from_secs(warm_up_s));
            group.measurement_time(Duration::from_secs(measure_s));

            for arm in common::PROFILE_ARMS {
                let boundary_fixture =
                    write_episode_fixture(dir, label, 86_400, time_res_s, arm.profile);

                // The envs, their frozen observation plans and their step-0
                // checkpoints are built once per benchmark, on its first
                // sample; each iteration restores the checkpoints before the
                // timer starts, so the timed routine is the full day's
                // fixed-policy loop from step 0, never a construction or a
                // drop.
                let state: common::BenchState<(Vec<Dwelling>, Vec<_>, Vec<_>)> =
                    common::BenchState::new();
                group.bench_function(
                    BenchmarkId::new("fixed_policy_day", arm.id(format!("{n_envs}envs_{label}"))),
                    |b| {
                        state.with(
                            || {
                                let dwellings: Vec<Dwelling> = (0..n_envs)
                                    .map(|_| dwelling_at(&boundary_fixture))
                                    .collect();
                                let plans: Vec<_> = dwellings
                                    .iter()
                                    .map(|dwelling| {
                                        dwelling
                                            .observation_plan(&fields)
                                            .expect("the narrow fields resolve")
                                    })
                                    .collect();
                                let checkpoints = common::save_checkpoints(&dwellings);
                                (dwellings, plans, checkpoints)
                            },
                            |state| {
                                b.iter_custom(|iters| {
                                    common::measure_with_reset(
                                        iters,
                                        state,
                                        |(dwellings, _plans, checkpoints)| {
                                            common::restore_checkpoints(dwellings, checkpoints)
                                        },
                                        |(dwellings, plans, _checkpoints)| {
                                            dwellings
                                                .par_iter_mut()
                                                .zip(plans.par_iter())
                                                .for_each(|(dwelling, plan)| {
                                                    let mut out =
                                                        vec![0.0_f64; NARROW_FIELDS.len()];
                                                    for _ in 0..n_steps {
                                                        dwelling.apply_control(
                                                            "Electric Furnace",
                                                            signal.clone(),
                                                        );
                                                        let step_result =
                                                            dwelling.step().expect("step");
                                                        dwelling
                                                            .observe_into(plan, &mut out)
                                                            .expect("observe");
                                                        // The default reward: minus the step's
                                                        // net electric power in kW, the same
                                                        // conversion the gym's applies.
                                                        black_box(
                                                            -step_result.net_electric_power_w
                                                                / 1000.0,
                                                        );
                                                    }
                                                });
                                        },
                                    )
                                })
                            },
                        );
                    },
                );
            }
        }
    }
    group.finish();
}
