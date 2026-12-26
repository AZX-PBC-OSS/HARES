//! Criterion micro-benchmarks for the compact 2D Kiva ground domain: one
//! Peaceman-Rachford ADI update on a slab and a conditioned-basement geometry,
//! and the annual weather-history initialization.

use std::f64::consts::TAU;
use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use hares_physics::kiva_2d::{
    DailyWeather, FoundationFace, GradeForcing, GroundDomain2D, GroundDomain2DConfig,
    WeatherHistory, WeatherHistoryInitialization,
};

const STEP_DT_S: f64 = 3_600.0;
const BASEMENT_AREA_M2: f64 = 125.42;
const BASEMENT_PERIMETER_M: f64 = 45.72;
const BASEMENT_DEPTH_M: f64 = 2.1336;

fn slab_config() -> GroundDomain2DConfig {
    GroundDomain2DConfig::new(140.0, 50.0, 0.0, 1.5, 0.05, 10.0)
}

fn basement_config() -> GroundDomain2DConfig {
    GroundDomain2DConfig::new(
        BASEMENT_AREA_M2,
        BASEMENT_PERIMETER_M,
        BASEMENT_DEPTH_M,
        1.5,
        0.05,
        10.0,
    )
}

fn annual_history() -> Vec<DailyWeather> {
    (1..=365)
        .map(|day| {
            let day_f = day as f64;
            let seasonal = -12.0 * libm::cos(TAU * (day_f - 35.0) / 365.0);
            let outdoor = 10.0 + seasonal;
            DailyWeather {
                outdoor_air_temp_c: outdoor,
                sky_temp_c: outdoor - 5.0,
                local_wind_speed_m_s: 1.5 + 0.5 * libm::sin(TAU * day_f / 365.0),
            }
        })
        .collect()
}

fn bench_adi_step(c: &mut Criterion) {
    let mut group = c.benchmark_group("kiva_2d");

    let slab_config = slab_config();
    let mut slab = GroundDomain2D::new(&slab_config).expect("valid connected slab domain");
    slab.set_face_flux_w(FoundationFace::Floor, 500.0)
        .expect("valid floor flux");
    let forcing = GradeForcing {
        outdoor_air_temp_c: 5.0,
        sky_temp_c: 0.0,
        global_horizontal_solar_w_m2: 250.0,
        local_wind_speed_m_s: 2.5,
    };
    group.bench_function("adi_step", |b| {
        b.iter(|| {
            let outcome = slab
                .advance(black_box(STEP_DT_S), black_box(&forcing))
                .expect("valid ADI step");
            black_box(outcome.net_boundary_energy_j);
        });
    });

    let basement_config = basement_config();
    let mut basement =
        GroundDomain2D::new(&basement_config).expect("valid conditioned basement domain");
    basement
        .set_face_flux_w(FoundationFace::Floor, 500.0)
        .expect("valid floor flux");
    basement
        .set_face_flux_w(FoundationFace::Wall, -80.0)
        .expect("valid wall flux");
    group.bench_function("adi_step_basement", |b| {
        b.iter(|| {
            let outcome = basement
                .advance(black_box(STEP_DT_S), black_box(&forcing))
                .expect("valid ADI step");
            black_box(outcome.net_boundary_energy_j);
        });
    });

    let history_days = annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    let init_options = WeatherHistoryInitialization {
        start_day_of_year: 200.0,
        indoor_temperature_c: 22.0,
        floor_surface_resistance_m2_k_w: 0.17,
        wall_surface_resistance_m2_k_w: 0.13,
    };
    group.bench_function("init_weather_history", |b| {
        b.iter(|| {
            let mut domain =
                GroundDomain2D::new(&basement_config).expect("valid conditioned basement domain");
            let report = domain
                .initialize_from_weather_history(black_box(&history), black_box(init_options))
                .expect("valid weather-history initialization");
            black_box(report.outer_iterations);
        });
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = bench_adi_step
}
criterion_main!(benches);
