//! Zero-allocation proof for the compact 2D Kiva ground-domain hot loop.
//!
//! This file is a separate test binary because `#[global_allocator]` applies
//! to the whole binary.

mod kiva_2d_support;

use std::f64::consts::TAU;

use hares_physics::kiva_2d::{
    DailyWeather, FoundationFace, GradeForcing, GroundDomain2D, GroundDomain2DConfig,
    WeatherHistory, WeatherHistoryInitialization,
};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use kiva_2d_support::{
    SOIL_DIFFUSIVITY_M2_DAY, SOIL_K_W_M_K, basement_config, basement_with_boundaries,
    grade_forcing, radiative_cooling_annual_history, slab_config, slab_with_boundaries,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn kiva_adi_step_and_face_flux_update_allocate_nothing() {
    let config = GroundDomain2D::new(&hares_physics::kiva_2d::GroundDomain2DConfig::new(
        140.0,
        50.0,
        0.0,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    ))
    .expect("valid slab domain");
    let mut domain = config;
    let forcing = GradeForcing {
        outdoor_air_temp_c: 5.0,
        sky_temp_c: 0.0,
        global_horizontal_solar_w_m2: 250.0,
        local_wind_speed_m_s: 2.5,
    };
    let mut warmup = 0.0;
    for step in 0..8 {
        domain
            .set_face_flux_w(FoundationFace::Floor, 400.0 + step as f64)
            .expect("valid flux");
        warmup += domain
            .advance(3_600.0, &forcing)
            .expect("valid step")
            .net_boundary_energy_j;
    }
    std::hint::black_box(warmup);

    let before = thread_allocations().expect("counting allocator is installed");
    let mut sum = 0.0;
    for step in 0..200 {
        domain
            .set_face_flux_w(FoundationFace::Floor, 400.0 + step as f64)
            .expect("valid flux");
        sum += domain
            .advance(3_600.0, &forcing)
            .expect("valid step")
            .net_boundary_energy_j;
    }
    let after = thread_allocations().expect("counting allocator is installed");
    std::hint::black_box(sum);

    assert_eq!(
        after - before,
        0,
        "Kiva ADI stepping allocated {} times over 200 calls",
        after - before
    );
}

#[test]
fn kiva_prepared_and_committed_advance_allocate_nothing() {
    let config = basement_config(125.42, 45.72, 2.1336);
    let mut domain = GroundDomain2D::new(&config).expect("valid basement domain");
    let forcing = grade_forcing(5.0, 250.0, 2.5);
    let mut warmup = 0.0;
    for step in 0..8 {
        let prepared = domain
            .prepare_advance(
                3_600.0,
                Some(400.0 + step as f64),
                Some(150.0 + step as f64 * 10.0),
                &forcing,
            )
            .expect("valid preparation");
        warmup += domain.commit_advance(prepared).net_boundary_energy_j;
    }
    std::hint::black_box(warmup);

    let before = thread_allocations().expect("counting allocator is installed");
    let mut sum = 0.0;
    for step in 0..200 {
        let prepared = domain
            .prepare_advance(
                900.0,
                Some(300.0 + step as f64 * 25.0),
                Some(150.0 + step as f64 * 15.0),
                &forcing,
            )
            .expect("valid preparation");
        sum += domain.commit_advance(prepared).net_boundary_energy_j;
    }
    let after = thread_allocations().expect("counting allocator is installed");
    std::hint::black_box(sum);

    assert_eq!(
        after - before,
        0,
        "prepared and committed Kiva stepping allocated {} times over 200 calls",
        after - before
    );
}

#[test]
fn discarded_prepared_advance_recycles_grade_scratch_without_allocating() {
    let config = basement_config(125.42, 45.72, 2.1336);
    let mut domain = GroundDomain2D::new(&config).expect("valid basement domain");
    let forcing = grade_forcing(5.0, 250.0, 2.5);
    let mut warmup = 0.0;
    for step in 0..8 {
        let prepared = domain
            .prepare_advance(
                3_600.0,
                Some(400.0 + step as f64),
                Some(150.0 + step as f64 * 10.0),
                &forcing,
            )
            .expect("valid preparation");
        warmup += domain.commit_advance(prepared).net_boundary_energy_j;
    }
    std::hint::black_box(warmup);

    let before = thread_allocations().expect("counting allocator is installed");
    let mut sum = 0.0;
    for step in 0..100 {
        let discarded = domain
            .prepare_advance(
                900.0,
                Some(300.0 + step as f64 * 25.0),
                Some(150.0 + step as f64 * 15.0),
                &forcing,
            )
            .expect("valid discardable preparation");
        domain.discard_advance(discarded);
        let prepared = domain
            .prepare_advance(
                900.0,
                Some(300.0 + step as f64 * 25.0),
                Some(150.0 + step as f64 * 15.0),
                &forcing,
            )
            .expect("valid preparation after discard");
        sum += domain.commit_advance(prepared).net_boundary_energy_j;
    }
    let after = thread_allocations().expect("counting allocator is installed");
    std::hint::black_box(sum);

    assert_eq!(
        after - before,
        0,
        "prepare/discard/prepare/commit cycles allocated {} times over 100 calls; \
         discard must recycle the grade-scratch buffers",
        after - before
    );
}

#[test]
fn weather_history_initialization_reuses_one_banded_scratch_across_all_solves() {
    let config = GroundDomain2DConfig::new(
        125.42,
        45.72,
        2.1336,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    );
    let forcing = GradeForcing {
        outdoor_air_temp_c: 10.0,
        sky_temp_c: 5.0,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: 1.5,
    };
    let history_days: Vec<DailyWeather> = (1..=365)
        .map(|day| {
            let day_f = day as f64;
            let outdoor = 10.0 - 12.0 * libm::cos(TAU * (day_f - 35.0) / 365.0);
            DailyWeather {
                outdoor_air_temp_c: outdoor,
                sky_temp_c: outdoor - 5.0,
                local_wind_speed_m_s: 1.5 + 0.5 * libm::sin(TAU * day_f / 365.0),
            }
        })
        .collect();
    let history = WeatherHistory {
        days: &history_days,
    };
    let options = WeatherHistoryInitialization {
        start_day_of_year: 200.0,
        indoor_temperature_c: 22.0,
        floor_surface_resistance_m2_k_w: 0.17,
        wall_surface_resistance_m2_k_w: 0.13,
    };

    let mut steady_domain = basement_with_boundaries(&config, 22.0, 0.17, 0.13);
    let steady_before = thread_allocations().expect("counting allocator is installed");
    steady_domain
        .solve_steady_state(&forcing)
        .expect("valid steady solve");
    let steady_after = thread_allocations().expect("counting allocator is installed");
    let steady_allocs = steady_after - steady_before;

    let mut init_domain = GroundDomain2D::new(&config).expect("valid basement domain");
    let init_before = thread_allocations().expect("counting allocator is installed");
    let report = init_domain
        .initialize_from_weather_history(&history, options)
        .expect("valid weather-history initialization");
    let init_after = thread_allocations().expect("counting allocator is installed");
    let init_allocs = init_after - init_before;
    std::hint::black_box(report.outer_iterations);

    assert!(
        init_domain.memory_footprint_bytes() <= 8 * 1024,
        "banded scratch must stay local rather than inflating domain memory footprint ({} bytes)",
        init_domain.memory_footprint_bytes()
    );
    assert_eq!(
        init_allocs, steady_allocs,
        "initialize_from_weather_history runs 5 banded solves and must reuse one local scratch \
         ({steady_allocs} allocations for a single solve, got {init_allocs} across initialization)"
    );
}

#[test]
fn rescued_weather_history_initialization_reuses_scratch_without_allocating() {
    let config = slab_config(140.0, 50.0);
    let history_days = radiative_cooling_annual_history();
    let history = WeatherHistory {
        days: &history_days,
    };
    let options = WeatherHistoryInitialization {
        start_day_of_year: 1.0,
        indoor_temperature_c: 21.52929,
        floor_surface_resistance_m2_k_w: 0.17,
        wall_surface_resistance_m2_k_w: 0.17,
    };
    let forcing = grade_forcing(13.0, 0.0, 0.7);

    let mut steady_domain = slab_with_boundaries(&config, 21.52929, 0.17);
    let steady_before = thread_allocations().expect("counting allocator is installed");
    steady_domain
        .solve_steady_state(&forcing)
        .expect("valid steady solve");
    let steady_after = thread_allocations().expect("counting allocator is installed");
    let steady_allocs = steady_after - steady_before;

    let mut init_domain = GroundDomain2D::new(&config).expect("valid slab domain");
    let init_before = thread_allocations().expect("counting allocator is installed");
    let report = init_domain
        .initialize_from_weather_history(&history, options)
        .expect("rescued weather-history initialization");
    let init_after = thread_allocations().expect("counting allocator is installed");
    let init_allocs = init_after - init_before;
    std::hint::black_box(report.outer_iterations);

    assert!(
        report.outer_iterations > 500,
        "precondition: the pinch setpoint must require the rescue pass, got {} outer iterations",
        report.outer_iterations
    );
    assert!(
        init_domain.memory_footprint_bytes() <= 8 * 1024,
        "banded scratch must stay local rather than inflating domain memory footprint ({} bytes)",
        init_domain.memory_footprint_bytes()
    );
    assert_eq!(
        init_allocs, steady_allocs,
        "rescued initialize_from_weather_history must reuse one local scratch and allocate nothing \
         on retry ({steady_allocs} allocations for a single solve, got {init_allocs} across initialization)"
    );
}

#[test]
fn ground_domain_state_json_serialization_reuses_encoding_buffer_without_allocating() {
    let config = GroundDomain2DConfig::new(
        125.42,
        45.72,
        2.1336,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    );
    let domain = GroundDomain2D::new(&config).expect("valid basement domain");
    let state = domain.export_state();
    assert!(
        state.cell_temperatures_c.len() >= 100 && state.pending_interface_temperatures_c.len() == 2,
        "precondition: realistic basement ground state has active cells and two faces"
    );

    let mut buffer = Vec::with_capacity(4 * 1024);
    serde_json::to_writer(&mut buffer, &state).expect("warm-up JSON serialize");
    let expected = buffer.clone();
    buffer.clear();

    let before = thread_allocations().expect("counting allocator is installed");
    serde_json::to_writer(&mut buffer, &state).expect("steady-state JSON serialize");
    let after = thread_allocations().expect("counting allocator is installed");

    assert_eq!(
        buffer, expected,
        "repeated compact JSON serialization must emit identical wire bytes"
    );
    assert_eq!(
        after - before,
        0,
        "serializing GroundDomainState to JSON into a preallocated writer allocated {} times \
         after warm-up; expected 0 with a bounded reusable base64 encoding buffer",
        after - before
    );
}

#[test]
fn clone_shares_geometry_and_keeps_state_independent() {
    let config = GroundDomain2DConfig::new(
        125.419_104,
        45.72,
        2.1336,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    );
    let mut original = GroundDomain2D::new(&config).expect("valid basement domain");
    let forcing = GradeForcing {
        outdoor_air_temp_c: 5.0,
        sky_temp_c: 0.0,
        global_horizontal_solar_w_m2: 250.0,
        local_wind_speed_m_s: 2.5,
    };
    for step in 0..2 {
        original
            .set_face_flux_w(FoundationFace::Floor, 300.0 + step as f64 * 25.0)
            .expect("valid floor flux");
        original
            .set_face_flux_w(FoundationFace::Wall, 150.0 + step as f64 * 15.0)
            .expect("valid wall flux");
        original
            .advance(900.0, &forcing)
            .expect("valid warmup step");
    }

    let original_state = original.export_state();
    let original_footprint = original.memory_footprint_bytes();

    let before = thread_allocations().expect("counting allocator is installed");
    let mut cloned = original.clone();
    let after = thread_allocations().expect("counting allocator is installed");
    let clone_allocs = after - before;

    assert_eq!(
        cloned.memory_footprint_bytes(),
        original_footprint,
        "shared geometry must preserve reported domain memory footprint"
    );
    assert_eq!(
        cloned.export_state(),
        original_state,
        "cloned domain must start with bit-identical state"
    );

    // Mutate the clone via stepping and restore; the original must stay bit-identical.
    cloned
        .set_face_flux_w(FoundationFace::Floor, 950.0)
        .expect("valid perturbed floor flux");
    cloned
        .set_face_flux_w(FoundationFace::Wall, 420.0)
        .expect("valid perturbed wall flux");
    cloned.advance(900.0, &forcing).expect("valid clone step");
    assert_ne!(
        cloned.export_state(),
        original_state,
        "precondition: advancing the clone with perturbed fluxes changes its state"
    );
    assert_eq!(
        original.export_state(),
        original_state,
        "advancing the clone must not mutate the original domain"
    );

    let mut perturbed = original_state.clone();
    perturbed.cell_temperatures_c[0] += 5.0;
    perturbed.pending_interface_temperatures_c[0] += 3.0;
    cloned
        .restore_state(&perturbed)
        .expect("valid perturbed restore");
    assert_eq!(
        original.export_state(),
        original_state,
        "restoring the clone must not mutate the original domain"
    );

    // Restore the clone back to the original state and verify bit-identical stepping.
    cloned
        .restore_state(&original_state)
        .expect("restore clone to original state");
    for domain in [&mut original, &mut cloned] {
        domain
            .set_face_flux_w(FoundationFace::Floor, 375.0)
            .expect("valid floor flux");
        domain
            .set_face_flux_w(FoundationFace::Wall, 190.0)
            .expect("valid wall flux");
    }
    let original_outcome = original.advance(900.0, &forcing).expect("original step");
    let cloned_outcome = cloned.advance(900.0, &forcing).expect("cloned step");
    assert_eq!(
        cloned_outcome.net_boundary_energy_j.to_bits(),
        original_outcome.net_boundary_energy_j.to_bits(),
        "restored clone must produce bit-identical step energy"
    );
    assert_eq!(
        cloned.export_state(),
        original.export_state(),
        "restored clone must produce bit-identical exported state"
    );

    assert!(
        clone_allocs <= 14,
        "GroundDomain2D::clone() allocated {clone_allocs} times for a 2-face basement domain; \
         expected <= 14 state-only allocations once immutable geometry is shared via Arc"
    );
}
