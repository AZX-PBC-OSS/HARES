#![allow(
    dead_code,
    reason = "shared helpers are compiled into each 2D Kiva test binary and each binary uses a subset"
)]

//! Shared helpers for the 2D Kiva ground-domain behavioural test suites.

use hares_physics::kiva_2d::{
    DailyWeather, FoundationFace, FoundationFaceBoundary, GradeForcing, GroundDomain2D,
    GroundDomain2DConfig,
};

pub const SOIL_K_W_M_K: f64 = 1.5;
pub const SOIL_DIFFUSIVITY_M2_DAY: f64 = 0.05;

pub fn slab_config(area_m2: f64, exposed_perimeter_m: f64) -> GroundDomain2DConfig {
    GroundDomain2DConfig::new(
        area_m2,
        exposed_perimeter_m,
        0.0,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    )
}

pub fn basement_config(
    area_m2: f64,
    exposed_perimeter_m: f64,
    below_grade_depth_m: f64,
) -> GroundDomain2DConfig {
    GroundDomain2DConfig::new(
        area_m2,
        exposed_perimeter_m,
        below_grade_depth_m,
        SOIL_K_W_M_K,
        SOIL_DIFFUSIVITY_M2_DAY,
        10.0,
    )
}

pub fn grade_forcing(outdoor_c: f64, solar_w_m2: f64, wind_m_s: f64) -> GradeForcing {
    GradeForcing {
        outdoor_air_temp_c: outdoor_c,
        sky_temp_c: outdoor_c,
        global_horizontal_solar_w_m2: solar_w_m2,
        local_wind_speed_m_s: wind_m_s,
    }
}

pub fn zero_solar_forcing(outdoor_c: f64, wind_m_s: f64) -> GradeForcing {
    GradeForcing {
        outdoor_air_temp_c: outdoor_c,
        sky_temp_c: outdoor_c,
        global_horizontal_solar_w_m2: 0.0,
        local_wind_speed_m_s: wind_m_s,
    }
}

/// Deterministic annual history with light wind and a 10 K sky-to-air drop.
/// Under zero solar this drives rough exterior grade across the TARP
/// natural-convection cusp at the grade cell-to-air crossing.
pub fn radiative_cooling_annual_history() -> Vec<DailyWeather> {
    (1..=365)
        .map(|day| {
            let day_f = day as f64;
            let outdoor = 20.0 - 8.0 * libm::cos(std::f64::consts::TAU * (day_f - 15.0) / 365.0);
            DailyWeather {
                outdoor_air_temp_c: outdoor,
                sky_temp_c: outdoor - 10.0,
                local_wind_speed_m_s: 0.7,
            }
        })
        .collect()
}

pub fn z_centers(depths: &[f64]) -> Vec<f64> {
    let mut centers = Vec::with_capacity(depths.len());
    let mut z = 0.0;
    for depth in depths {
        centers.push(z + 0.5 * depth);
        z += depth;
    }
    centers
}

pub fn slab_with_boundaries(
    config: &GroundDomain2DConfig,
    indoor_c: f64,
    floor_resistance: f64,
) -> GroundDomain2D {
    let mut domain = GroundDomain2D::new(config).expect("valid slab domain");
    domain
        .set_face_boundary(
            FoundationFace::Floor,
            FoundationFaceBoundary::Temperature {
                temperature_c: indoor_c,
                surface_resistance_m2_k_w: floor_resistance,
            },
        )
        .expect("floor boundary");
    domain
}

pub fn basement_with_boundaries(
    config: &GroundDomain2DConfig,
    indoor_c: f64,
    floor_resistance: f64,
    wall_resistance: f64,
) -> GroundDomain2D {
    let mut domain = GroundDomain2D::new(config).expect("valid basement domain");
    domain
        .set_face_boundary(
            FoundationFace::Floor,
            FoundationFaceBoundary::Temperature {
                temperature_c: indoor_c,
                surface_resistance_m2_k_w: floor_resistance,
            },
        )
        .expect("floor boundary");
    domain
        .set_face_boundary(
            FoundationFace::Wall,
            FoundationFaceBoundary::Temperature {
                temperature_c: indoor_c,
                surface_resistance_m2_k_w: wall_resistance,
            },
        )
        .expect("wall boundary");
    domain
}

#[track_caller]
pub fn assert_close(actual: f64, expected: f64, tolerance: f64, label: &str) {
    let delta = (actual - expected).abs();
    assert!(
        delta <= tolerance,
        "{label}: actual={actual}, expected={expected}, delta={delta}, tolerance={tolerance}"
    );
}
