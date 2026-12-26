//! Weather-history and explicitly approximate harmonic initialisation tests
//! for the compact 2D Kiva ground domain.

mod kiva_2d_support;

use std::f64::consts::TAU;

use hares_physics::ground::kusuda_achenbach_temp;
use hares_physics::kiva_2d::{
    DailyWeather, FoundationFace, FoundationFaceBoundary, HarmonicWeather, InitializationMode,
    Kiva2DError, WeatherHistory, WeatherHistoryInitialization,
};
use kiva_2d_support::*;

fn annual_history(offset_c: f64) -> Vec<DailyWeather> {
    (1..=365)
        .map(|day| {
            let day_f = day as f64;
            let seasonal = -12.0 * libm::cos(TAU * (day_f - 35.0) / 365.0);
            let outdoor = 10.0 + seasonal + offset_c;
            DailyWeather {
                outdoor_air_temp_c: outdoor,
                sky_temp_c: outdoor - 5.0,
                local_wind_speed_m_s: 1.5 + 0.5 * libm::sin(TAU * day_f / 365.0),
            }
        })
        .collect()
}

fn initialization_options(start_day: f64) -> WeatherHistoryInitialization {
    WeatherHistoryInitialization {
        start_day_of_year: start_day,
        indoor_temperature_c: 22.0,
        floor_surface_resistance_m2_k_w: 0.17,
        wall_surface_resistance_m2_k_w: 0.17,
    }
}

#[test]
fn weather_history_initialization_runs_annual_baseline_and_four_lead_in_steps() {
    let history_days = annual_history(0.0);
    let history = WeatherHistory {
        days: &history_days,
    };
    assert_eq!(history.day_count(), 365);
    assert!(history.is_annual());

    let config = slab_config(140.0, 50.0);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    let caller_boundary = FoundationFaceBoundary::Flux { heat_flow_w: 123.0 };
    domain
        .set_face_boundary(FoundationFace::Floor, caller_boundary)
        .expect("caller boundary");
    let report = domain
        .initialize_from_weather_history(&history, initialization_options(200.0))
        .expect("weather history initialization");
    assert_eq!(report.mode, InitializationMode::WeatherHistory);
    assert_eq!(report.steady_state_day_of_year, None);
    assert_eq!(report.accelerated_steps, 4);
    assert_eq!(
        domain
            .face_boundary(FoundationFace::Floor)
            .expect("floor boundary restored"),
        caller_boundary,
        "initialisation must restore the caller's face boundary"
    );
    let state = domain.export_state();
    assert!(
        state
            .cell_temperatures_c
            .iter()
            .all(|value| value.is_finite()),
        "initialised cell temperatures must be finite"
    );
    assert!(
        state
            .pending_interface_temperatures_c
            .iter()
            .all(|value| value.is_finite()),
        "initialised pending interface temperatures must be finite"
    );
    assert!(
        state
            .cell_temperatures_c
            .iter()
            .any(|value| (value - 10.0).abs() > 0.1),
        "weather-history warm-up must move the domain away from the uniform initial temperature"
    );
    assert!(
        domain.face_temperature_c(FoundationFace::Floor).unwrap() > 0.0,
        "20 degree indoor boundary and annual weather should keep the soil above 0 C"
    );

    let mut repeat = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    repeat
        .initialize_from_weather_history(&history, initialization_options(200.0))
        .expect("repeat initialization");
    assert_eq!(
        repeat.export_state(),
        state,
        "weather-history initialization must be deterministic"
    );

    let warmer_days = annual_history(5.0);
    let warmer_history = WeatherHistory { days: &warmer_days };
    let mut warmer = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    warmer
        .initialize_from_weather_history(&warmer_history, initialization_options(200.0))
        .expect("warmer initialization");
    let warmer_state = warmer.export_state();
    let mean = |temps: &[f64]| temps.iter().sum::<f64>() / temps.len() as f64;
    assert!(
        mean(&warmer_state.cell_temperatures_c) > mean(&state.cell_temperatures_c),
        "warmer weather history must raise the initialised soil temperatures"
    );
}

#[test]
fn weather_history_initialization_converges_within_bounded_outer_iterations() {
    let history_days = annual_history(0.0);
    let history = WeatherHistory {
        days: &history_days,
    };
    for config in [slab_config(140.0, 50.0), basement_config(140.0, 50.0, 2.4)] {
        let mut domain =
            hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
        let report = domain
            .initialize_from_weather_history(&history, initialization_options(200.0))
            .expect("annual initialization");
        assert!(
            (1..=30).contains(&report.outer_iterations),
            "annual initialization took {} outer iterations across five solves",
            report.outer_iterations
        );
    }

    // Low wind and strong radiative cooling draw the grade surface across
    // the air temperature, exercising the TARP natural-convection branch
    // switch during Newton convergence.
    let mut crossing_days = annual_history(0.0);
    for day in [80usize, 110, 140, 170] {
        crossing_days[day - 1] = DailyWeather {
            outdoor_air_temp_c: 5.0,
            sky_temp_c: -30.0,
            local_wind_speed_m_s: 0.05,
        };
    }
    let crossing_history = WeatherHistory {
        days: &crossing_days,
    };
    let config = basement_config(140.0, 50.0, 2.4);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    let report = domain
        .initialize_from_weather_history(&crossing_history, initialization_options(200.0))
        .expect("buoyancy-crossing initialization");
    assert!(
        (1..=30).contains(&report.outer_iterations),
        "buoyancy-crossing initialization took {} outer iterations across five solves",
        report.outer_iterations
    );
}

#[test]
fn weather_history_initialization_uses_separate_floor_and_wall_surface_resistance() {
    fn mean(temperatures: &[f64]) -> f64 {
        temperatures.iter().sum::<f64>() / temperatures.len() as f64
    }
    let history_days = annual_history(0.0);
    let history = WeatherHistory {
        days: &history_days,
    };
    let config = basement_config(140.0, 50.0, 2.4);
    let initialized_temperatures = |floor_r: f64, wall_r: f64| {
        let mut domain =
            hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid basement domain");
        domain
            .initialize_from_weather_history(
                &history,
                WeatherHistoryInitialization {
                    start_day_of_year: 1.0,
                    indoor_temperature_c: 22.0,
                    floor_surface_resistance_m2_k_w: floor_r,
                    wall_surface_resistance_m2_k_w: wall_r,
                },
            )
            .expect("weather history initialization");
        domain.export_state().cell_temperatures_c
    };

    let baseline = initialized_temperatures(0.17, 0.13);
    let insulated_floor = initialized_temperatures(2.0, 0.13);
    let insulated_wall = initialized_temperatures(0.17, 2.0);
    assert!(
        mean(&insulated_floor) < mean(&baseline),
        "a higher floor resistance reduces the indoor heat reaching the soil during warm-up"
    );
    assert!(
        mean(&insulated_wall) < mean(&baseline),
        "a higher wall resistance reduces the indoor heat reaching the soil during warm-up"
    );
    assert_ne!(
        insulated_floor, insulated_wall,
        "the floor and wall resistances act on their own faces during warm-up"
    );
}

#[test]
fn weather_history_initialization_uses_every_lead_in_block() {
    let history_days = annual_history(0.0);
    let config = slab_config(140.0, 50.0);
    let mut baseline = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    baseline
        .initialize_from_weather_history(
            &WeatherHistory {
                days: &history_days,
            },
            initialization_options(200.0),
        )
        .expect("baseline initialization");
    let baseline_state = baseline.export_state();

    let mean = |temperatures: &[f64]| temperatures.iter().sum::<f64>() / temperatures.len() as f64;
    let baseline_mean = mean(&baseline_state.cell_temperatures_c);
    for day in [95usize, 125, 155, 185] {
        let mut changed_days = history_days.clone();
        changed_days[day - 1].outdoor_air_temp_c += 8.0;
        changed_days[day - 1].sky_temp_c += 8.0;
        // Keep the annual-mean baseline effectively unchanged. Without this
        // compensation, the annual baseline alone would make this assertion
        // pass even when the target lead-in block was never applied.
        changed_days[249].outdoor_air_temp_c -= 8.0;
        changed_days[249].sky_temp_c -= 8.0;
        let mut changed = hares_physics::kiva_2d::GroundDomain2D::new(&config)
            .expect("valid changed-weather domain");
        changed
            .initialize_from_weather_history(
                &WeatherHistory {
                    days: &changed_days,
                },
                initialization_options(200.0),
            )
            .expect("changed-weather initialization");
        let changed_mean = mean(&changed.export_state().cell_temperatures_c);
        assert!(
            (changed_mean - baseline_mean).abs() > 1.0e-6,
            "weather in a lead-in block containing day {day} must affect the initialized soil state"
        );
    }
}

#[test]
fn weather_history_initialization_accepts_leap_year_history() {
    let mut days = annual_history(0.0);
    days.push(DailyWeather {
        outdoor_air_temp_c: 10.0,
        sky_temp_c: 5.0,
        local_wind_speed_m_s: 1.0,
    });
    let history = WeatherHistory { days: &days };
    assert!(history.is_annual());
    let config = basement_config(140.0, 50.0, 2.4);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    let report = domain
        .initialize_from_weather_history(&history, initialization_options(300.0))
        .expect("leap-year initialization");
    assert_eq!(report.mode, InitializationMode::WeatherHistory);
    assert_eq!(report.steady_state_day_of_year, None);
    assert_eq!(report.accelerated_steps, 4);
}

#[test]
fn weather_history_initialization_rejects_non_annual_and_invalid_inputs_atomically() {
    let config = slab_config(140.0, 50.0);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    let initial_state = domain.export_state();

    let short_days = annual_history(0.0)[..364].to_vec();
    let short_history = WeatherHistory { days: &short_days };
    assert!(!short_history.is_annual());
    let error = domain
        .initialize_from_weather_history(&short_history, initialization_options(200.0))
        .expect_err("non-annual history must fail closed");
    assert!(matches!(
        error,
        Kiva2DError::NonAnnualWeatherHistory { days: 364 }
    ));
    assert_eq!(
        domain.export_state(),
        initial_state,
        "rejected non-annual history must leave state unchanged"
    );

    let days = annual_history(0.0);
    let history = WeatherHistory { days: &days };
    for (options, expected_field) in [
        (initialization_options(0.0), "start_day_of_year"),
        (
            WeatherHistoryInitialization {
                start_day_of_year: 200.0,
                indoor_temperature_c: f64::NAN,
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: 0.17,
            },
            "indoor_temperature_c",
        ),
        (
            WeatherHistoryInitialization {
                start_day_of_year: 200.0,
                indoor_temperature_c: 22.0,
                floor_surface_resistance_m2_k_w: -0.1,
                wall_surface_resistance_m2_k_w: 0.17,
            },
            "floor_surface_resistance_m2_k_w",
        ),
        (
            WeatherHistoryInitialization {
                start_day_of_year: 200.0,
                indoor_temperature_c: 22.0,
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: f64::NAN,
            },
            "wall_surface_resistance_m2_k_w",
        ),
    ] {
        let error = domain
            .initialize_from_weather_history(&history, options)
            .expect_err("invalid options must fail closed");
        let message = error.to_string();
        assert!(
            message.contains(expected_field),
            "error {message} should name {expected_field}"
        );
        assert_eq!(domain.export_state(), initial_state);
    }

    let mut invalid_days = annual_history(0.0);
    invalid_days[17].local_wind_speed_m_s = -1.0;
    let invalid_history = WeatherHistory {
        days: &invalid_days,
    };
    let error = domain
        .initialize_from_weather_history(&invalid_history, initialization_options(200.0))
        .expect_err("negative wind sample must fail closed");
    assert!(matches!(
        error,
        Kiva2DError::NegativeWeatherSample { index: 17, .. }
    ));
    assert_eq!(domain.export_state(), initial_state);

    invalid_days[17].local_wind_speed_m_s = 1.0;
    invalid_days[17].outdoor_air_temp_c = f64::NAN;
    let invalid_history = WeatherHistory {
        days: &invalid_days,
    };
    let error = domain
        .initialize_from_weather_history(&invalid_history, initialization_options(200.0))
        .expect_err("non-finite weather sample must fail closed");
    assert!(matches!(
        error,
        Kiva2DError::NonFiniteWeatherSample { index: 17, .. }
    ));
    assert_eq!(domain.export_state(), initial_state);
}

#[test]
fn approximate_harmonic_fallback_is_labelled_and_matches_kusuda_profile() {
    let config = basement_config(140.0, 50.0, 2.4);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid domain");
    let initial_state = domain.export_state();
    let harmonic = HarmonicWeather {
        mean_ground_temp_c: 12.0,
        amplitude_c: 10.0,
        phase_day: 35.0,
        day_of_year: 180.0,
    };
    let report = domain
        .initialize_approximate_harmonic(&harmonic)
        .expect("approximate harmonic initialization");
    assert_eq!(report.mode, InitializationMode::ApproximateHarmonic);
    assert_eq!(report.steady_state_day_of_year, None);
    assert_eq!(report.accelerated_steps, 0);

    let zc = z_centers(domain.z_cell_depths_m());
    for (iz, &z_center) in zc.iter().enumerate().take(domain.nz()) {
        let expected = kusuda_achenbach_temp(
            z_center,
            harmonic.day_of_year,
            harmonic.mean_ground_temp_c,
            harmonic.amplitude_c,
            harmonic.phase_day,
            SOIL_DIFFUSIVITY_M2_DAY,
        );
        for ix in 0..domain.nx() {
            if let Some(actual) = domain.cell_temperature_c(ix, iz) {
                assert_close(
                    actual,
                    expected,
                    1.0e-12,
                    "approximate harmonic profile at active cell",
                );
            }
        }
    }
    assert!(
        domain
            .face_temperature_c(FoundationFace::Floor)
            .expect("floor interface")
            .is_finite()
    );
    assert!(
        domain
            .face_temperature_c(FoundationFace::Wall)
            .expect("wall interface")
            .is_finite()
    );

    let before_reject = domain.export_state();
    for (bad_harmonic, expected_fragment) in [
        (
            HarmonicWeather {
                amplitude_c: -1.0,
                ..harmonic
            },
            "amplitude_c",
        ),
        (
            HarmonicWeather {
                mean_ground_temp_c: f64::INFINITY,
                ..harmonic
            },
            "mean_ground_temp_c",
        ),
        (
            HarmonicWeather {
                day_of_year: 0.0,
                ..harmonic
            },
            "day_of_year",
        ),
    ] {
        let error = domain
            .initialize_approximate_harmonic(&bad_harmonic)
            .expect_err("invalid harmonic input must fail closed");
        assert!(error.to_string().contains(expected_fragment));
        assert_eq!(domain.export_state(), before_reject);
    }
    assert_ne!(
        before_reject, initial_state,
        "harmonic initialisation must replace the uniform profile"
    );
}

#[test]
fn weather_history_initialization_keeps_deep_soil_annual_and_seasonal_upper_layers() {
    struct Profile {
        all: f64,
        surface: f64,
        deep: f64,
        floor_face: f64,
    }

    fn profile(domain: &hares_physics::kiva_2d::GroundDomain2D) -> Profile {
        let mut all = Vec::new();
        let mut surface = Vec::new();
        let mut deep = Vec::new();
        let nx = domain.nx();
        let nz = domain.nz();
        for iz in 0..nz {
            for ix in 0..nx {
                if let Some(temperature) = domain.cell_temperature_c(ix, iz) {
                    all.push(temperature);
                    if iz == 0 && ix + 3 >= nx {
                        surface.push(temperature);
                    }
                    if iz >= nz - 3 {
                        deep.push(temperature);
                    }
                }
            }
        }
        let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
        Profile {
            all: mean(&all),
            surface: mean(&surface),
            deep: mean(&deep),
            floor_face: domain
                .face_temperature_c(FoundationFace::Floor)
                .expect("floor face temperature"),
        }
    }

    let history_days = annual_history(0.0);
    let history = WeatherHistory {
        days: &history_days,
    };
    let annual_mean_outdoor_c = history_days
        .iter()
        .map(|day| day.outdoor_air_temp_c)
        .sum::<f64>()
        / history_days.len() as f64;
    for config in [slab_config(140.0, 50.0), basement_config(140.0, 50.0, 2.4)] {
        let mut profiles = Vec::new();
        for start_day in [1.0, 121.0, 182.0, 209.0] {
            let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config)
                .expect("valid initialization domain");
            domain
                .initialize_from_weather_history(&history, initialization_options(start_day))
                .expect("weather-history initialization");
            profiles.push((start_day, profile(&domain)));
        }
        let winter = &profiles[0].1;
        let spring = &profiles[1].1;
        let summer = &profiles[2].1;
        let late_summer = &profiles[3].1;

        // The 40 m zero-flux deep column stays anchored to the annual mean
        // dry-bulb temperature for every start day instead of freezing to a
        // single stale day (the May/July-start cooling collapse).
        let deep_min = profiles
            .iter()
            .map(|(_, p)| p.deep)
            .fold(f64::INFINITY, f64::min);
        let deep_max = profiles
            .iter()
            .map(|(_, p)| p.deep)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            deep_max - deep_min < 1.5,
            "deep soil must not depend on the start day: min={deep_min}, max={deep_max}"
        );
        assert!(
            deep_min > annual_mean_outdoor_c - 2.0,
            "deep soil must stay near the annual mean dry-bulb {annual_mean_outdoor_c}, got {deep_min}"
        );

        // The lead-in steps follow the seasonal phase: spring and summer
        // starts warm the upper soil while winter stays coldest, and no start
        // collapses the domain toward frozen ground.
        assert!(
            spring.surface > winter.surface + 1.0,
            "spring far-field grade surface ({}) must be warmer than winter ({})",
            spring.surface,
            winter.surface
        );
        assert!(
            summer.surface > spring.surface + 2.0,
            "summer far-field grade surface ({}) must be warmer than spring ({})",
            summer.surface,
            spring.surface
        );
        assert!(
            late_summer.all > winter.all,
            "late-summer soil mean ({}) must stay above winter ({})",
            late_summer.all,
            winter.all
        );
        for (start_day, p) in &profiles {
            assert!(
                p.floor_face.is_finite() && p.floor_face > 0.0,
                "start day {start_day}: floor interface must stay finite and above freezing, got {}",
                p.floor_face
            );
            assert!(
                p.deep > 0.0,
                "start day {start_day}: deep soil must not freeze, got {}",
                p.deep
            );
        }
    }
}
