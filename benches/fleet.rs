mod common;

#[path = "fleet_calibration.rs"]
mod fleet_calibration;
#[path = "fleet_scale.rs"]
mod fleet_scale;

use std::num::NonZeroUsize;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_fleet::{Fleet, FleetReport};
use hares_input::{Frequency, Selection};

fn fold_report(frequency: Frequency) -> FleetReport {
    FleetReport {
        selection: Selection::Verbosity(0),
        frequency,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn chunk(size: usize) -> NonZeroUsize {
    NonZeroUsize::new(size).expect("nonzero chunk size")
}

/// Whether the one-shot mode is requested: `HARES_FLEET_FOLD_ONCE` set to
/// `<chunk_size>/<homes>`.
fn one_shot_requested() -> bool {
    std::env::var("HARES_FLEET_FOLD_ONCE").is_ok()
}

/// The one-shot annual schedule mode (`HARES_FLEET_SCHEDULE_MODE`): `shared`
/// gives every home one schedule document (the parsed schedule and its
/// columns are shared by pointer across the fleet), `heterogeneous` gives
/// every home its own rotated schedule (nothing is shared). Unset keeps the
/// default one-shot: a 24-hour shared-schedule fold, unchanged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScheduleMode {
    Shared,
    Heterogeneous,
}

/// The requested one-shot schedule mode, or `None` when the variable is
/// unset (the unchanged default). An unrecognised value refuses the run
/// rather than measuring a silently different workload.
fn schedule_mode() -> Option<ScheduleMode> {
    match std::env::var("HARES_FLEET_SCHEDULE_MODE").ok().as_deref() {
        None => None,
        Some("shared") => Some(ScheduleMode::Shared),
        Some("heterogeneous") => Some(ScheduleMode::Heterogeneous),
        Some(other) => {
            panic!("HARES_FLEET_SCHEDULE_MODE must be `shared` or `heterogeneous`, got {other:?}")
        }
    }
}

/// The one-shot measurement mode (`HARES_FLEET_FOLD_ONCE` =
/// `<chunk_size>/<homes>`): one fleet run per fresh process, so the
/// process's high-water mark is that one workload's own, never another
/// benchmarking's inherited peak. Prints the folded home count, the run's
/// wall seconds and the `VmHWM` read from `/proc/self/status` at run end.
///
/// `HARES_FLEET_SCHEDULE_MODE=shared|heterogeneous` switches the workload
/// to one year at the fleet step: `shared` keeps every home on one schedule
/// document, `heterogeneous` gives each home its own rotated schedule. Unset
/// keeps the original 24-hour single-shared-schedule one-shot.
fn run_fleet_fold_once() {
    let request = std::env::var("HARES_FLEET_FOLD_ONCE").expect("checked above");
    let (chunk_size, homes) = request.split_once('/').expect("<chunk>/<homes>");
    let chunk_size: usize = chunk_size.parse().expect("chunk size parses");
    let homes: usize = homes.parse().expect("home count parses");
    let mode = schedule_mode();

    // The annual workload the schedule mode selects; unset keeps the 24-hour
    // one-shot.
    let duration = match mode {
        None => chrono::Duration::hours(24),
        Some(_) => chrono::Duration::days(365),
    };

    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let weather_path = common::numbered_path(dir, "hares-bench-fold-weather", "epw");
    common::write_weather_epw(&weather_path);
    // The shared schedule the default and `shared` modes give every home;
    // `heterogeneous` writes one rotated annual schedule per home instead.
    let shared_schedule = common::numbered_path(dir, "hares-bench-fold-schedule", "csv");
    match mode {
        None => common::write_schedule_csv(&shared_schedule),
        Some(ScheduleMode::Shared) => common::write_annual_schedule_csv(&shared_schedule, 0),
        Some(ScheduleMode::Heterogeneous) => {}
    }

    let configs = (0..homes)
        .map(|idx| {
            let schedule_path = match mode {
                Some(ScheduleMode::Heterogeneous) => {
                    let path = common::numbered_path(
                        dir,
                        &format!("hares-bench-fold-schedule-{idx}"),
                        "csv",
                    );
                    common::write_annual_schedule_csv(&path, idx);
                    path
                }
                None | Some(ScheduleMode::Shared) => shared_schedule.clone(),
            };
            // The one-shot diagnostic measures the unsuffixed Fast arm.
            let mut config = common::build_dwelling_config(
                dir,
                idx as i64 + 1,
                schedule_path,
                weather_path.clone(),
                common::repo_defaults_path(),
                duration,
                common::FAST_ARM.profile,
            );
            // The production fleet shape: the homes write no own files, so
            // the fleet report is the only report and the fold reads only
            // it.
            config.settings.sim_config.reports.clear();
            config.settings.sim_config.time_res = chrono::Duration::seconds(900);
            config
        })
        .collect::<Vec<_>>();
    let fleet = Fleet::from_buildings(configs).expect("no reserved report or shared destination");
    let started = std::time::Instant::now();
    let results = fleet.simulate(&fold_report(Frequency::Hourly), 8, chunk(chunk_size));
    let wall = started.elapsed();
    std::hint::black_box(&results);
    let folded = results.as_ref().map_or(0, |r| r.homes.len());
    let rss = match common::peak_rss_kb() {
        Some(kb) => format!("{kb} kB"),
        None => "unavailable".to_string(),
    };
    let mode_label = match mode {
        None => "",
        Some(ScheduleMode::Shared) => " (annual, schedule shared)",
        Some(ScheduleMode::Heterogeneous) => " (annual, schedule heterogeneous)",
    };
    println!(
        "fleet_fold_once: chunk {chunk_size}, {homes} homes{mode_label}: {folded} folded in {:.3} s, VmHWM {rss}",
        wall.as_secs_f64()
    );
}

fn bench_fleet(c: &mut Criterion) {
    if fleet_calibration::calibration_mode() {
        fleet_calibration::run_calibration_once();
        return;
    }
    if fleet_scale::scale_10k_mode() {
        fleet_scale::run_scale_once();
        return;
    }
    if one_shot_requested() {
        return;
    }
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let schedule_path = common::numbered_path(dir, "hares-bench-fleet-schedule", "csv");
    let weather_path = common::numbered_path(dir, "hares-bench-fleet-weather", "epw");
    common::write_schedule_csv(&schedule_path);
    common::write_weather_epw(&weather_path);

    let mut group = c.benchmark_group("fleet");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(5));

    for n in [10usize, 100usize] {
        for arm in common::PROFILE_ARMS {
            // The fleet is built once per size and profile, on the
            // benchmark's first sample, and `simulate` borrows it, so an
            // iteration times the fold alone. `measure_with_reset` drops the
            // returned fold result after the timer stops, so the fleet's drop
            // and the result's drop both stay out of the measurement and at
            // most one result is resident.
            let state: common::BenchState<Fleet> = common::BenchState::new();
            group.bench_with_input(
                BenchmarkId::new("simulate_dwellings", arm.id(n)),
                &n,
                |b, _n| {
                    state.with(
                        || {
                            let configs = (0..n)
                                .map(|idx| {
                                    common::build_dwelling_config(
                                        dir,
                                        idx as i64 + 1,
                                        schedule_path.clone(),
                                        weather_path.clone(),
                                        common::repo_defaults_path(),
                                        chrono::Duration::days(1),
                                        arm.profile,
                                    )
                                })
                                .collect::<Vec<_>>();
                            Fleet::from_buildings(configs)
                                .expect("no reserved report or shared destination")
                        },
                        |fleet| {
                            b.iter_custom(|iters| {
                                common::measure_with_reset(
                                    iters,
                                    fleet,
                                    |_fleet| {},
                                    |fleet| {
                                        fleet
                                            .simulate(&fold_report(Frequency::Hourly), 4, chunk(64))
                                            .expect("the fleet bench's simulate runs")
                                    },
                                )
                            })
                        },
                    );
                },
            );
        }
    }

    group.finish();
}

/// The streaming fold's wall shape: copies of the base fixture at 24 h
/// and 900 s steps, folded at the hour, one group per home count. The
/// 100 and 1,000 home sizes run on every PR; the 10,000 home stress size
/// is gated behind `HARES_BENCH_FULL_SCALE=1`. The fold's memory shape is
/// measured separately by the one-shot mode (`HARES_FLEET_FOLD_ONCE`):
/// one fleet run per fresh process, so the process's peak RSS (VmHWM) is
/// that one workload's own, never another benchmarking's inherited peak.
/// The chunk size rides the benchmark id (`chunk_64`, the Python default,
/// against `chunk_1000`, the one-chunk shape the parent commit's collect
/// ran), so the same fleet's two chunkings measure what each chunk's wait
/// for its slowest home costs.
fn bench_fleet_fold(c: &mut Criterion) {
    if fleet_calibration::calibration_mode() {
        fleet_calibration::run_calibration_once();
        return;
    }
    if fleet_scale::scale_10k_mode() {
        fleet_scale::run_scale_once();
        return;
    }
    if one_shot_requested() {
        run_fleet_fold_once();
        return;
    }
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let schedule_path = common::numbered_path(dir, "hares-bench-fold-schedule", "csv");
    let weather_path = common::numbered_path(dir, "hares-bench-fold-weather", "epw");
    common::write_schedule_csv(&schedule_path);
    common::write_weather_epw(&weather_path);

    let mut fleet_sizes = vec![100usize, 1000usize];
    if common::full_scale_requested() {
        fleet_sizes.push(10_000);
    }

    let mut group = c.benchmark_group("fleet_fold");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    for n in fleet_sizes {
        // The bounded section-6 profile set is the 100 and 1,000 home
        // sizes; the full-scale 10,000 stress size remains the single-run
        // Fast arm.
        let fast_only = [common::FAST_ARM];
        let arms: &[common::ProfileArm] = if n == 10_000 {
            &fast_only
        } else {
            &common::PROFILE_ARMS
        };
        for arm in arms {
            // The fleet is built once per size and profile, on the first
            // chunk's first sample; both chunkings borrow it, so an iteration
            // times the fold alone and `measure_with_reset` drops each
            // iteration's fold result after the timer stops (bounded
            // retention at 1,000 homes).
            let state: common::BenchState<Fleet> = common::BenchState::new();
            for (chunk_label, chunk_size) in [("chunk_64", 64usize), ("chunk_1000", 1000usize)] {
                group.bench_with_input(BenchmarkId::new(chunk_label, arm.id(n)), &n, |b, _n| {
                    state.with(
                        || {
                            let configs = (0..n)
                                .map(|idx| {
                                    let mut config = common::build_dwelling_config(
                                        dir,
                                        idx as i64 + 1,
                                        schedule_path.clone(),
                                        weather_path.clone(),
                                        common::repo_defaults_path(),
                                        chrono::Duration::hours(24),
                                        arm.profile,
                                    );
                                    // The production fleet shape: the homes
                                    // write no own files, so the fleet report
                                    // is the only report and the fold reads
                                    // only it.
                                    config.settings.sim_config.reports.clear();
                                    config.settings.sim_config.time_res =
                                        chrono::Duration::seconds(900);
                                    config
                                })
                                .collect::<Vec<_>>();
                            Fleet::from_buildings(configs)
                                .expect("no reserved report or shared destination")
                        },
                        |fleet| {
                            b.iter_custom(|iters| {
                                common::measure_with_reset(
                                    iters,
                                    fleet,
                                    |_fleet| {},
                                    |fleet| {
                                        fleet
                                            .simulate(
                                                &fold_report(Frequency::Hourly),
                                                8,
                                                chunk(chunk_size),
                                            )
                                            .expect("the fleet bench's simulate runs")
                                    },
                                )
                            })
                        },
                    );
                });
            }
        }
    }

    group.finish();
}

criterion_group!(benches, bench_fleet, bench_fleet_fold);
criterion_main!(benches);
