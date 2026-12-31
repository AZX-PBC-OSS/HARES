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
        if let Kiva2DError::NonFinite { field, value } = &error {
            assert_eq!(*field, expected_field);
            assert!(
                value.is_nan(),
                "non-finite {expected_field} must be reported with its NaN value"
            );
        } else {
            let message = error.to_string();
            assert!(
                message.contains(expected_field),
                "error {message} should name {expected_field}"
            );
        }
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
    match error {
        Kiva2DError::NonFiniteWeatherSample {
            index,
            field,
            value,
        } => {
            assert_eq!(index, 17);
            assert_eq!(field, "outdoor_air_temp_c");
            assert!(value.is_nan());
        }
        other => panic!("expected NonFiniteWeatherSample, got {other}"),
    }
    assert_eq!(domain.export_state(), initial_state);
}

#[test]
fn steady_state_solve_rejects_non_finite_forcing_atomically() {
    let config = slab_config(140.0, 50.0);
    let mut domain = slab_with_boundaries(&config, 22.0, 0.17);
    let before: Vec<u64> = domain
        .export_state()
        .cell_temperatures_c
        .iter()
        .map(|temperature| temperature.to_bits())
        .collect();
    let forcing = hares_physics::kiva_2d::GradeForcing {
        outdoor_air_temp_c: f64::NAN,
        sky_temp_c: 5.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 1.0,
    };
    let error = domain
        .solve_steady_state(&forcing)
        .expect_err("non-finite forcing must fail closed");
    match error {
        Kiva2DError::NonFinite { field, value } => {
            assert_eq!(field, "forcing.outdoor_air_temp_c");
            assert!(value.is_nan());
        }
        other => panic!("expected NonFinite, got {other}"),
    }
    let after: Vec<u64> = domain
        .export_state()
        .cell_temperatures_c
        .iter()
        .map(|temperature| temperature.to_bits())
        .collect();
    assert_eq!(
        after, before,
        "rejected non-finite forcing must leave temperatures bitwise unchanged"
    );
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

fn perimeter_grade_x_index(domain: &hares_physics::kiva_2d::GroundDomain2D) -> usize {
    let mut x_acc = 0.0;
    for (ix, &dx) in domain.x_cell_widths_m().iter().enumerate() {
        if x_acc + 1.0e-9 >= domain.characteristic_length_m() {
            return ix;
        }
        x_acc += dx;
    }
    panic!("domain mesh must contain an exterior grade column at x >= L_p");
}

fn initialize_slab_at(
    history: &WeatherHistory<'_>,
    indoor_c: f64,
) -> (
    hares_physics::kiva_2d::GroundDomain2D,
    hares_physics::kiva_2d::InitializationReport,
) {
    let config = slab_config(140.0, 50.0);
    let mut domain = hares_physics::kiva_2d::GroundDomain2D::new(&config).expect("valid slab");
    let report = domain
        .initialize_from_weather_history(
            history,
            WeatherHistoryInitialization {
                start_day_of_year: 1.0,
                indoor_temperature_c: indoor_c,
                floor_surface_resistance_m2_k_w: 0.17,
                wall_surface_resistance_m2_k_w: 0.17,
            },
        )
        .unwrap_or_else(|err| {
            panic!("weather-history initialization at indoor={indoor_c} C must converge: {err}")
        });
    (domain, report)
}

fn final_block_air_temperature_c(history_days: &[DailyWeather]) -> f64 {
    history_days[335..365]
        .iter()
        .map(|day| day.outdoor_air_temp_c)
        .sum::<f64>()
        / 30.0
}

#[test]
fn weather_history_initialization_converges_across_tarp_branch_switch_bottleneck() {
    // Radiative sky cooling (`sky < outdoor`) under light wind over rough
    // grade creates a non-monotonic TARP/DOE-2 cusp right below `T_air`. As
    // the indoor setpoint sweeps across the branch-switch threshold, the cool
    // neighbor sits on the reduced-convection branch (`T_grade < T_air`), the
    // warm neighbor sits on the enhanced-convection branch (`T_grade > T_air`),
    // and the interior pinch setpoint has a unique physical root on the
    // enhanced-convection branch just past the saddle-node fold.
    let history_days = radiative_cooling_annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    // Start day 1 runs four 30-day lead-in blocks covering days 246..=365; the
    // final block averages days 336..=365 (indices 335..365).
    let final_block_air_c = final_block_air_temperature_c(&history_days);

    let (cool_domain, _) = initialize_slab_at(&history, 21.528);
    let (warm_domain, _) = initialize_slab_at(&history, 21.531);
    let ix_p = perimeter_grade_x_index(&cool_domain);
    let cool_grade_c = cool_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    let warm_grade_c = warm_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    assert!(
        cool_grade_c < final_block_air_c && warm_grade_c > final_block_air_c,
        "bracket must straddle the TARP air-temperature crossing ({final_block_air_c} C): \
         cool={cool_grade_c} C, warm={warm_grade_c} C"
    );

    let (pinch_domain, pinch_report) = initialize_slab_at(&history, 21.52929);
    assert_eq!(pinch_report.mode, InitializationMode::WeatherHistory);
    assert_eq!(pinch_report.accelerated_steps, 4);

    let pinch_state = pinch_domain.export_state();
    assert!(
        pinch_state
            .cell_temperatures_c
            .iter()
            .all(|t| t.is_finite()),
        "initialized cell temperatures must all be finite"
    );
    let pinch_grade_c = pinch_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    assert!(
        pinch_grade_c > final_block_air_c && pinch_grade_c < warm_grade_c,
        "pinch setpoint must cross onto the physical enhanced-convection branch \
         between T_air ({final_block_air_c} C) and warm neighbor ({warm_grade_c} C), \
         got {pinch_grade_c} C"
    );

    let cool_floor_c = cool_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("cool floor temperature");
    let pinch_floor_c = pinch_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("pinch floor temperature");
    let warm_floor_c = warm_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("warm floor temperature");
    assert!(
        cool_floor_c < pinch_floor_c && pinch_floor_c < warm_floor_c,
        "initialized floor temperature must stay strictly bracketed by neighbors: \
         cool={cool_floor_c}, pinch={pinch_floor_c}, warm={warm_floor_c}"
    );

    let (repeat_domain, _) = initialize_slab_at(&history, 21.52929);
    assert_eq!(
        repeat_domain.export_state(),
        pinch_state,
        "initialization across the TARP branch switch must be deterministic"
    );
}

#[test]
fn steady_state_solve_converges_to_physical_equilibrium_across_tarp_branch_switch() {
    let config = slab_config(140.0, 50.0);
    let forcing = hares_physics::kiva_2d::GradeForcing {
        outdoor_air_temp_c: 13.0,
        sky_temp_c: 3.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 0.7,
    };

    let solve_at = |indoor_c: f64| {
        let mut domain = slab_with_boundaries(&config, indoor_c, 0.17);
        domain.solve_steady_state(&forcing).unwrap_or_else(|err| {
            panic!("steady-state solve at indoor={indoor_c} C failed: {err}")
        });
        domain
    };

    let assert_equilibrium = |label: &str, domain: &mut hares_physics::kiva_2d::GroundDomain2D| {
        let before = domain.export_state().cell_temperatures_c;
        let dt_s = 3600.0;
        let outcome = domain
            .advance(dt_s, &forcing)
            .expect("advance from converged steady state");
        let after = domain.export_state().cell_temperatures_c;
        let max_drift_k = before
            .iter()
            .zip(after.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_drift_k < 1.0e-7,
            "{label}: converged steady state drifted by {max_drift_k:.3e} K over one hour"
        );
        assert!(
            (outcome.net_boundary_energy_j / dt_s).abs() < 1.0e-5,
            "{label}: converged steady state must have near-zero net boundary heat rate, got {:.3e} W",
            outcome.net_boundary_energy_j / dt_s
        );
    };

    let cool = solve_at(25.5615);
    let mut warm = solve_at(25.5620);
    let ix_p = perimeter_grade_x_index(&cool);
    let cool_grade_c = cool.cell_temperature_c(ix_p, 0).expect("perimeter grade");
    let warm_grade_c = warm.cell_temperature_c(ix_p, 0).expect("perimeter grade");
    assert!(
        cool_grade_c < forcing.outdoor_air_temp_c && warm_grade_c > forcing.outdoor_air_temp_c,
        "steady-state bracket must straddle T_air={}: cool={cool_grade_c}, warm={warm_grade_c}",
        forcing.outdoor_air_temp_c
    );
    assert_equilibrium("warm bracket endpoint", &mut warm);

    let mut pinch = solve_at(25.56171);
    let pinch_grade_c = pinch.cell_temperature_c(ix_p, 0).expect("perimeter grade");
    assert!(
        pinch_grade_c > forcing.outdoor_air_temp_c && pinch_grade_c < warm_grade_c,
        "steady-state pinch solution must converge onto the enhanced-convection branch \
         between T_air={} and warm={warm_grade_c}, got {pinch_grade_c}",
        forcing.outdoor_air_temp_c
    );
    assert_equilibrium("pinch point", &mut pinch);
}

#[test]
fn weather_history_initialization_converges_across_tarp_oscillatory_picard_stall() {
    // On the enhanced-convection side just above `T_air` (`delta_T ~ +2e-4 K`),
    // `grade_boundary_newton_extra` clamps the large positive TARP derivative
    // to zero (Picard fallback). Near `s ~ -8`, damped Picard at `omega = 0.25`
    // alternates sign every iteration with `|1 + 0.25 s| ~ 0.99`, refreshing
    // the 0.1% stale threshold each step so `omega` never halves to the
    // contracting `0.125` regime.
    let history_days = radiative_cooling_annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    let final_block_air_c = final_block_air_temperature_c(&history_days);

    let (lo_domain, _) = initialize_slab_at(&history, 21.5350);
    let (hi_domain, _) = initialize_slab_at(&history, 21.5353);
    let ix_p = perimeter_grade_x_index(&lo_domain);
    let lo_grade_c = lo_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    let hi_grade_c = hi_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    assert!(
        lo_grade_c > final_block_air_c && hi_grade_c > lo_grade_c,
        "oscillatory stall bracket must lie on the enhanced-convection branch above T_air \
         ({final_block_air_c} C): lo={lo_grade_c} C, hi={hi_grade_c} C"
    );

    let (stall_domain, stall_report) = initialize_slab_at(&history, 21.53508);
    assert_eq!(stall_report.mode, InitializationMode::WeatherHistory);
    assert_eq!(stall_report.accelerated_steps, 4);

    let stall_state = stall_domain.export_state();
    assert!(
        stall_state
            .cell_temperatures_c
            .iter()
            .all(|t| t.is_finite()),
        "initialized cell temperatures must all be finite"
    );
    let stall_grade_c = stall_domain
        .cell_temperature_c(ix_p, 0)
        .expect("perimeter grade cell");
    assert!(
        stall_grade_c > lo_grade_c && stall_grade_c < hi_grade_c,
        "oscillatory-stall setpoint must converge smoothly inside its enhanced-branch bracket \
         ({lo_grade_c} C .. {hi_grade_c} C), got {stall_grade_c} C"
    );

    let lo_floor_c = lo_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("lo floor temperature");
    let stall_floor_c = stall_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("stall floor temperature");
    let hi_floor_c = hi_domain
        .face_temperature_c(FoundationFace::Floor)
        .expect("hi floor temperature");
    assert!(
        lo_floor_c < stall_floor_c && stall_floor_c < hi_floor_c,
        "initialized floor temperature must stay strictly bracketed: \
         lo={lo_floor_c}, stall={stall_floor_c}, hi={hi_floor_c}"
    );

    let (repeat_domain, _) = initialize_slab_at(&history, 21.53508);
    assert_eq!(
        repeat_domain.export_state(),
        stall_state,
        "oscillatory-stall recovery must be deterministic"
    );
}

struct WeatherHistorySweep {
    grade_offset_min: f64,
    grade_offset_max: f64,
    max_grade_jump: f64,
    max_floor_jump: f64,
    rescued: usize,
    max_iterations: usize,
}

fn sweep_weather_history_crossing(
    history: &WeatherHistory<'_>,
    air_c: f64,
    start_indoor_c: f64,
    spacing_c: f64,
    steps: usize,
) -> WeatherHistorySweep {
    let mut summary = WeatherHistorySweep {
        grade_offset_min: f64::INFINITY,
        grade_offset_max: f64::NEG_INFINITY,
        max_grade_jump: 0.0,
        max_floor_jump: 0.0,
        rescued: 0,
        max_iterations: 0,
    };
    let mut prev: Option<(f64, f64)> = None;
    for step in 0..=steps {
        let indoor_c = start_indoor_c + step as f64 * spacing_c;
        let (domain, report) = initialize_slab_at(history, indoor_c);
        let state = domain.export_state();
        assert!(
            state.cell_temperatures_c.iter().all(|t| t.is_finite()),
            "cell temperatures must be finite at indoor={indoor_c} C"
        );
        assert!(
            state
                .pending_interface_temperatures_c
                .iter()
                .all(|t| t.is_finite()),
            "pending interface temperatures must be finite at indoor={indoor_c} C"
        );
        let ix_p = perimeter_grade_x_index(&domain);
        let grade_c = domain
            .cell_temperature_c(ix_p, 0)
            .expect("perimeter grade cell");
        let floor_c = domain
            .face_temperature_c(FoundationFace::Floor)
            .expect("floor temperature");
        let offset = grade_c - air_c;
        summary.grade_offset_min = summary.grade_offset_min.min(offset);
        summary.grade_offset_max = summary.grade_offset_max.max(offset);
        if let Some((prev_grade, prev_floor)) = prev {
            summary.max_grade_jump = summary.max_grade_jump.max((grade_c - prev_grade).abs());
            summary.max_floor_jump = summary.max_floor_jump.max((floor_c - prev_floor).abs());
        }
        prev = Some((grade_c, floor_c));
        assert!(
            (5..=5 * 2 * 500).contains(&report.outer_iterations),
            "honest total outer iterations out of range at indoor={indoor_c} C: {}",
            report.outer_iterations
        );
        summary.max_iterations = summary.max_iterations.max(report.outer_iterations);
        if report.outer_iterations > 500 {
            summary.rescued += 1;
            let (repeat_domain, repeat_report) = initialize_slab_at(history, indoor_c);
            assert_eq!(repeat_report, report);
            assert_eq!(repeat_domain.export_state(), state);
        }
    }
    summary
}

#[test]
fn weather_history_initialization_converges_across_fold_band_sweep() {
    let history_days = radiative_cooling_annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    let air_c = final_block_air_temperature_c(&history_days);
    let sweep = sweep_weather_history_crossing(&history, air_c, 21.528, 1.0e-5, 300);
    assert!(
        sweep.grade_offset_min < 0.0 && sweep.grade_offset_max > 0.0,
        "fold sweep must cross the TARP air-temperature branch switch: \
         offsets [{:e}, {:e}]",
        sweep.grade_offset_min,
        sweep.grade_offset_max
    );
    assert!(
        sweep.grade_offset_min > -0.01 && sweep.grade_offset_max < 0.01,
        "every fold-sweep solution must stay near the TARP cusp: \
         offsets [{:e}, {:e}]",
        sweep.grade_offset_min,
        sweep.grade_offset_max
    );
    assert!(
        sweep.max_grade_jump < 5.0e-3 && sweep.max_floor_jump < 5.0e-4,
        "fold sweep must stay continuous without root hopping: \
         grade jump {:e}, floor jump {:e}",
        sweep.max_grade_jump,
        sweep.max_floor_jump
    );
    assert!(
        sweep.rescued > 0 && sweep.max_iterations > 500,
        "fold sweep must exercise rescued solves with honest dual-pass totals: \
         rescued={}, max_iterations={}",
        sweep.rescued,
        sweep.max_iterations
    );
}

#[test]
fn weather_history_initialization_converges_across_oscillation_band_sweep() {
    let history_days = radiative_cooling_annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    let air_c = final_block_air_temperature_c(&history_days);
    let sweep = sweep_weather_history_crossing(&history, air_c, 21.535, 1.0e-6, 300);
    assert!(
        sweep.grade_offset_min > 0.0 && sweep.grade_offset_max < 1.0e-2,
        "oscillation sweep must stay on the enhanced-convection branch above T_air: \
         offsets [{:e}, {:e}]",
        sweep.grade_offset_min,
        sweep.grade_offset_max
    );
    assert!(
        sweep.max_grade_jump < 1.0e-5 && sweep.max_floor_jump < 1.0e-4,
        "oscillation sweep must stay continuous without root hopping: \
         grade jump {:e}, floor jump {:e}",
        sweep.max_grade_jump,
        sweep.max_floor_jump
    );
    assert!(
        sweep.rescued > 0 && sweep.max_iterations > 500,
        "oscillation sweep must exercise rescued solves with honest dual-pass totals: \
         rescued={}, max_iterations={}",
        sweep.rescued,
        sweep.max_iterations
    );
}

#[test]
fn steady_state_solve_converges_across_fold_band_sweep() {
    let config = slab_config(140.0, 50.0);
    let forcing = hares_physics::kiva_2d::GradeForcing {
        outdoor_air_temp_c: 13.0,
        sky_temp_c: 3.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 0.7,
    };
    let mut grade_offset_min = f64::INFINITY;
    let mut grade_offset_max = f64::NEG_INFINITY;
    let mut max_grade_jump = 0.0_f64;
    let mut max_floor_jump = 0.0_f64;
    let mut max_drift = 0.0_f64;
    let mut max_heat_rate = 0.0_f64;
    let mut pinch_state = None;
    let mut pinch_indoor_c = 0.0_f64;
    let mut prev: Option<(f64, f64)> = None;
    for step in 0..=100 {
        let indoor_c = 25.5615 + step as f64 * 5.0e-6;
        let mut domain = slab_with_boundaries(&config, indoor_c, 0.17);
        domain.solve_steady_state(&forcing).unwrap_or_else(|err| {
            panic!("steady-state solve at indoor={indoor_c} C failed: {err}")
        });
        if step == 42 {
            // 25.5615 + 42 * 5e-6 = 25.56171 C, the base-failing pinch witness.
            pinch_state = Some(domain.export_state());
            pinch_indoor_c = indoor_c;
        }
        let ix_p = perimeter_grade_x_index(&domain);
        let grade_c = domain
            .cell_temperature_c(ix_p, 0)
            .expect("perimeter grade cell");
        let floor_c = domain
            .face_temperature_c(FoundationFace::Floor)
            .expect("floor temperature");
        let offset = grade_c - forcing.outdoor_air_temp_c;
        grade_offset_min = grade_offset_min.min(offset);
        grade_offset_max = grade_offset_max.max(offset);
        if let Some((prev_grade, prev_floor)) = prev {
            max_grade_jump = max_grade_jump.max((grade_c - prev_grade).abs());
            max_floor_jump = max_floor_jump.max((floor_c - prev_floor).abs());
        }
        prev = Some((grade_c, floor_c));

        let before = domain.export_state().cell_temperatures_c;
        let outcome = domain
            .advance(3600.0, &forcing)
            .expect("advance from steady state");
        let after = domain.export_state().cell_temperatures_c;
        let drift = before
            .iter()
            .zip(after.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        let heat_rate = (outcome.net_boundary_energy_j / 3600.0).abs();
        max_drift = max_drift.max(drift);
        max_heat_rate = max_heat_rate.max(heat_rate);
        assert!(drift < 1.0e-7, "drift {drift:e} at indoor={indoor_c} C");
        assert!(
            heat_rate < 1.0e-5,
            "heat rate {heat_rate:e} at indoor={indoor_c} C"
        );
    }
    assert!(
        grade_offset_min < 0.0 && grade_offset_max > 0.0,
        "steady fold sweep must cross the TARP air-temperature branch switch: \
         offsets [{grade_offset_min:e}, {grade_offset_max:e}]"
    );
    assert!(
        grade_offset_min > -0.01 && grade_offset_max < 0.01,
        "every steady-sweep solution must stay near the TARP cusp: \
         offsets [{grade_offset_min:e}, {grade_offset_max:e}]"
    );
    assert!(
        max_grade_jump < 5.0e-3 && max_floor_jump < 5.0e-4,
        "steady fold sweep must stay continuous without root hopping: \
         grade jump {max_grade_jump:e}, floor jump {max_floor_jump:e}"
    );
    assert!(
        max_drift < 1.0e-7 && max_heat_rate < 1.0e-5,
        "steady fold sweep equilibrium residual too large: drift {max_drift:e}, heat rate {max_heat_rate:e}"
    );
    let pinch_state = pinch_state.expect("steady fold sweep visits 25.56171 C");
    assert!((pinch_indoor_c - 25.56171).abs() < 1.0e-11);
    let mut repeat = slab_with_boundaries(&config, pinch_indoor_c, 0.17);
    repeat
        .solve_steady_state(&forcing)
        .expect("repeat pinch steady solve");
    assert_eq!(
        repeat.export_state(),
        pinch_state,
        "rescued steady-state solve must be deterministic"
    );
}
