//! Criterion benchmark for the borehole g-function model.
//!
//! Measures the combined per-step work of `record_heat_rate` and
//! `compute_entering_water_temp` over pre-populated load histories at
//! 60, 8,760, and 35,040 recorded steps for both a 60 s and a 3600 s
//! timestep. One template model per `(steps, dt_s)` is built once outside
//! `bench_function`, so the untimed setup clones an already-populated
//! history rather than rebuilding it on every batch; the timed routine
//! measures the steady-state record and convolution cost at the target
//! history size.

use std::f64::consts::TAU;
use std::hint::black_box;
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_physics::borehole::{BoreholeConfig, BoreholeGFunctionModel};
use hares_types::{EnvironmentState, GridState, WeatherState, ZoneId, ZoneState};

/// Step counts benchmarked: 60, 8,760, and 35,040 recorded steps, spanning
/// one hour to 24 days of simulated time at a 60 s timestep and 2.5 days to
/// four years at a 3600 s timestep, long enough to exercise every coalescing
/// level of the aggregated history.
const STEP_COUNTS: [usize; 3] = [60, 8_760, 35_040];

/// Timesteps benchmarked [s]: 1-minute and 1-hour simulation steps.
const TIMESTEPS_S: [f64; 2] = [60.0, 3_600.0];

/// Heat exchange amplitude of the synthetic diurnal load cycle [W].
const LOAD_AMPLITUDE_W: f64 = 5_000.0;

/// Diurnal load cycle: a 5 kW amplitude sinusoid over a 24 h period,
/// evaluated at the step's elapsed time so both timesteps exercise the same
/// physical profile. Alternating extraction and rejection also keeps the
/// history blocks distinct rather than trivially mergeable.
fn diurnal_load_w(step: usize, dt_s: f64) -> f64 {
    let period_s = 24.0 * 3600.0;
    LOAD_AMPLITUDE_W * (TAU * (step as f64 * dt_s) / period_s).sin()
}

/// Minimal environment state; `compute_entering_water_temp` reads only the
/// ground weather fields, so everything else holds representative defaults.
fn bench_environment() -> EnvironmentState {
    EnvironmentState {
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 21.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 15.0,
            ground_temp_c: 10.0,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 15.0,
            ground_phase_day: 35.0,
            day_of_year: 182.0,
            ..Default::default()
        },
        grid: GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        },
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: std::collections::HashMap::new(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::minutes(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn bench_record_and_ewt(c: &mut Criterion) {
    let mut group = c.benchmark_group("borehole");
    let env = bench_environment();

    for &steps in &STEP_COUNTS {
        for &dt_s in &TIMESTEPS_S {
            // The measured step's load is loop-invariant, so it is built here
            // rather than inside the timed routine: only record_heat_rate and
            // compute_entering_water_temp are measured.
            let load_w = diurnal_load_w(steps, dt_s);
            // The pre-populated template, built once per `(steps, dt_s)`
            // outside `bench_function`. The history's binary aggregation
            // makes the model's `Clone` O(log steps), so the untimed setup
            // copies it cheaply instead of re-recording every step on every
            // batch.
            let template = {
                let model = BoreholeGFunctionModel::new(BoreholeConfig::default());
                for step in 0..steps {
                    model.record_heat_rate(diurnal_load_w(step, dt_s), dt_s);
                }
                model
            };
            group.bench_function(
                BenchmarkId::new("record_and_ewt", format!("{steps}_steps_dt_{dt_s}s")),
                |b| {
                    b.iter_batched_ref(
                        // Untimed setup: clone the pre-populated template so
                        // the timed routine measures the steady-state cost at
                        // the target step count, never history construction.
                        || template.clone(),
                        // Each timed call borrows its own model, adds exactly
                        // one step, and excludes model destruction from the
                        // timing. Fixed 256-model batches keep each clone
                        // batch L2-resident (under 600 KB at 35,040 steps)
                        // while amortizing batch timer overhead on short
                        // histories.
                        |model| {
                            model.record_heat_rate(black_box(load_w), black_box(dt_s));
                            let ewt = model.compute_entering_water_temp(black_box(&env));
                            black_box(ewt);
                        },
                        BatchSize::NumIterations(256),
                    );
                },
            );
        }
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_record_and_ewt
}
criterion_main!(benches);
