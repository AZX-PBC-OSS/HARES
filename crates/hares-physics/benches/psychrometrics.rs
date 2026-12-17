//! Criterion microbenchmark for the psychrometric property kernels and
//! inversions.
//!
//! The exact `dew_point` and `wet_bulb_from_humidity_ratio` inversions now run
//! the shared safeguarded Newton kernel instead of `0.01 C` bisection, so this
//! benchmark measures the per-call cost of each psychrometric entry point at
//! representative indoor and outdoor conditions.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use hares_physics::psychrometrics::{
    dew_point, humidity_ratio_from_twb, relative_humidity, wet_bulb_from_humidity_ratio,
};

/// Representative dry-bulb [C] and humidity-ratio [kg/kg] pairs: mild indoor
/// air, typical cooling entering air, hot humid outdoor air, and cold dry
/// winter air.
const CONDITIONS: [(f64, f64); 4] = [(20.0, 0.0073), (26.0, 0.010), (35.0, 0.015), (-5.0, 0.001)];

/// Standard sea-level atmospheric pressure [Pa].
const PRESSURE_PA: f64 = 101_325.0;

fn bench_psychrometrics(c: &mut Criterion) {
    let mut group = c.benchmark_group("psychrometrics");
    for &(t_db_c, w) in &CONDITIONS {
        let label = format!("db_{t_db_c}_w_{w}");
        group.bench_function(BenchmarkId::new("dew_point", &label), |b| {
            b.iter(|| dew_point(black_box(w), black_box(PRESSURE_PA)));
        });
        group.bench_function(BenchmarkId::new("wet_bulb", &label), |b| {
            b.iter(|| {
                wet_bulb_from_humidity_ratio(
                    black_box(t_db_c),
                    black_box(w),
                    black_box(PRESSURE_PA),
                )
            });
        });
        // The wet-bulb solve runs once in the untimed setup, so the timed
        // routine measures only the forward psychrometer equation.
        let t_wb_c = wet_bulb_from_humidity_ratio(t_db_c, w, PRESSURE_PA);
        group.bench_function(BenchmarkId::new("humidity_ratio_from_twb", &label), |b| {
            b.iter(|| {
                humidity_ratio_from_twb(
                    black_box(t_db_c),
                    black_box(t_wb_c),
                    black_box(PRESSURE_PA),
                )
            });
        });
        group.bench_function(BenchmarkId::new("relative_humidity", &label), |b| {
            b.iter(|| relative_humidity(black_box(t_db_c), black_box(w), black_box(PRESSURE_PA)));
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_psychrometrics
}
criterion_main!(benches);
