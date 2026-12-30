mod common;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_core::SimulationEngine;
use std::time::Duration;

fn bench_single_building(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let schedule_path = common::numbered_path(dir, "hares-bench-schedule", "csv");
    let weather_path = common::numbered_path(dir, "hares-bench-weather", "epw");
    common::write_schedule_csv(&schedule_path);
    common::write_weather_epw(&weather_path);

    let engine = SimulationEngine::new();
    let mut group = c.benchmark_group("single_building");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    for (label, duration) in [
        ("30_day", chrono::Duration::days(30)),
        ("1_year", chrono::Duration::days(365)),
    ] {
        for arm in common::PROFILE_ARMS {
            group.bench_with_input(
                BenchmarkId::from_parameter(arm.id(label)),
                &duration,
                |b, duration| {
                    b.iter(|| {
                        let cfg = common::build_dwelling_config(
                            dir,
                            1,
                            schedule_path.clone(),
                            weather_path.clone(),
                            common::repo_defaults_path(),
                            *duration,
                            arm.profile,
                        );
                        let _ = engine.run(cfg).expect("single building benchmark run");
                    });
                },
            );
        }
    }

    group.finish();
}

/// The dynamic-duct entry's bench: a synthetic dwelling with explicit duct
/// geometry and cold weather so the coupled dynamic duct model runs on every
/// HVAC step, asserted outside the timed region before measuring.
fn bench_dynamic_ducts(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let engine = SimulationEngine::new();
    let mut group = c.benchmark_group("dynamic_ducts");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    for arm in common::PROFILE_ARMS {
        let config = common::dynamic_duct_config(dir, chrono::Duration::days(30), arm.profile);
        common::assert_dynamic_ducts_active(&config, 24);
        group.bench_function(arm.id("30_day"), |b| {
            b.iter(|| {
                let _ = engine
                    .run(config.clone())
                    .expect("dynamic ducts benchmark run");
            });
        });
    }
    group.finish();
}

/// The destinations entry's bench: the output pipeline's share of a run
/// under the four destination shapes the measurement compares.
fn bench_output_destination(c: &mut Criterion) {
    let temp = tempfile::tempdir().expect("benchmark directory");
    let dir = temp.path();
    let schedule_path = common::numbered_path(dir, "hares-bench-schedule", "csv");
    let weather_path = common::numbered_path(dir, "hares-bench-weather", "epw");
    common::write_schedule_csv(&schedule_path);
    common::write_weather_epw(&weather_path);

    let engine = SimulationEngine::new();
    let mut group = c.benchmark_group("output_destination");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    for label in ["no_report", "memory", "csv", "parquet"] {
        for arm in common::PROFILE_ARMS {
            group.bench_function(arm.id(label), |b| {
                b.iter(|| {
                    let mut cfg = common::build_dwelling_config(
                        dir,
                        1,
                        schedule_path.clone(),
                        weather_path.clone(),
                        common::repo_defaults_path(),
                        chrono::Duration::days(30),
                        arm.profile,
                    );
                    cfg.settings.sim_config.reports = match label {
                        "no_report" => Vec::new(),
                        "memory" => vec![hares_input::ReportSpec {
                            name: "frame".to_string(),
                            selection: hares_input::Selection::Verbosity(2),
                            frequency: hares_input::Frequency::default(),
                            destination: hares_input::Destination::Memory,
                        }],
                        other => {
                            let ext = if other == "csv" { "csv" } else { "parquet" };
                            let path = common::numbered_path(dir, "hares-bench-report", ext);
                            let destination = if other == "csv" {
                                hares_input::Destination::Csv {
                                    path,
                                    overwrite: true,
                                }
                            } else {
                                hares_input::Destination::Parquet {
                                    path,
                                    overwrite: true,
                                }
                            };
                            vec![hares_input::ReportSpec {
                                name: "file".to_string(),
                                selection: hares_input::Selection::Verbosity(2),
                                frequency: hares_input::Frequency::default(),
                                destination,
                            }]
                        }
                    };
                    let _ = engine.run(cfg).expect("destination benchmark run");
                });
            });
        }
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_single_building,
    bench_output_destination,
    bench_dynamic_ducts
);
criterion_main!(benches);
