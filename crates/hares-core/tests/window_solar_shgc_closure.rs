//! End-to-end ASHRAE/EnergyPlus SHGC closure through the real HPXML and
//! solver-builder path.
//!
//! A window's solar gain decomposes as `SHGC = τ + N_i · α_sol`, so the
//! through-glass flux plus the inward-flowing absorbed flux must equal
//! `area · SHGC · POA`. The absorbed share is read from the per-window solver
//! diagnostic; a second multiplication by `N_i` would drop part of it and
//! break the identity.
//!
//! The per-window diagnostic exists only under `debug_assertions` or the
//! `observe_detailed` feature, which is the project's test profile.

#![cfg(any(debug_assertions, feature = "observe_detailed"))]

use std::path::PathBuf;

use chrono::{DateTime, Duration};

use hares_core::{Dwelling, DwellingSettings, SimulationConfig};
use hares_physics::solar::OverhangGeometry;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a() -> PathBuf {
    repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn start_at(rfc3339: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(rfc3339).expect("start time")
}

fn sim_config(start_time: DateTime<chrono::FixedOffset>) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::days(1),
        time_res: Duration::seconds(900),
        reports: vec![],
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

fn cz4a_config(start_time: DateTime<chrono::FixedOffset>) -> hares_core::DwellingConfig {
    hares_core::DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.epw"),
        ),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(start_time),
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// Drives a summer and a winter day through the real builder and asserts the
/// per-window SHGC closure at every step:
///
///   transmitted_beam + transmitted_diffuse + absorbed_zone
///     == area · SHGC · (poa_beam + poa_diffuse)
///
/// with `absorbed_zone == area · (SHGC - τ) · POA`, the inward-flowing share
/// already carrying `N_i`. The diagnostic's seasonal `SHGC` selects the
/// matching transmittance, so both seasons exercise their own optics.
#[test]
fn window_solar_closes_shgc_through_the_real_builder() {
    for (label, start) in [
        ("summer", "2023-06-21T12:00:00-07:00"),
        ("winter", "2023-12-21T12:00:00-07:00"),
    ] {
        let mut dwelling =
            Dwelling::from_config(cz4a_config(start_at(start))).expect("the dwelling builds");
        // The window optics are fixed at construction; the per-step diagnostic
        // is the only changing surface.
        let props = dwelling.thermal_solver().config().window_properties.clone();
        let mut solar_steps = 0usize;
        let mut shaded_steps = 0usize;
        let mut shaded_dome_steps = 0usize;
        for step in 0..6 {
            dwelling.step().expect("the dwelling steps");
            let diag = dwelling
                .thermal_solver()
                .component_gains()
                .window_solar_diag
                .clone();
            assert!(
                !diag.is_empty(),
                "{label} step {step}: the fixture must register window diagnostics"
            );
            for d in &diag {
                let win = props.get(&d.surface_id).unwrap_or_else(|| {
                    panic!(
                        "{label} step {step}: diag surface {} has properties",
                        d.surface_id
                    )
                });
                let env = dwelling.latest_env();
                let irr = env
                    .weather
                    .solar_irradiance
                    .iter()
                    .find(|irr| irr.surface_id == d.surface_id)
                    .unwrap_or_else(|| {
                        panic!(
                            "{label} step {step}: surface {} has published irradiance",
                            d.surface_id
                        )
                    });
                // Compute the oracle from the environment's shaded POA, not
                // from the diagnostic's own POA fields. A second overhang
                // multiplication in the solver must break this closure.
                let poa = irr.direct_w_m2 * d.iam_beam
                    + (irr.diffuse_w_m2 + irr.reflected_w_m2) * d.iam_diffuse;
                let transmitted = d.transmitted_beam_w + d.transmitted_diffuse_w;
                let shgc_gain = win.area_m2 * d.shgc * poa;
                assert!(
                    (transmitted + d.absorbed_zone_w - shgc_gain).abs()
                        <= 1e-9 * shgc_gain.abs().max(1.0),
                    "{label} step {step} surface {}: transmitted {transmitted} + absorbed {} \
                     != area·SHGC·POA {shgc_gain}",
                    d.surface_id,
                    d.absorbed_zone_w,
                );

                // The diag's SHGC is the season's, and the absorbed share is
                // `(SHGC - τ)` with that season's transmittance.
                let (expected_shgc, tau) = if label == "winter" {
                    (win.winter_shgc, win.winter_transmittance)
                } else {
                    (win.shgc, win.transmittance)
                };
                assert!(
                    (d.shgc - expected_shgc).abs() < 1e-12,
                    "{label} step {step} surface {}: diag SHGC {} != seasonal {expected_shgc}",
                    d.surface_id,
                    d.shgc,
                );
                let expected_absorbed = win.area_m2 * (d.shgc - tau).max(0.0) * poa;
                assert!(
                    (d.absorbed_zone_w - expected_absorbed).abs()
                        <= 1e-9 * expected_absorbed.abs().max(1.0),
                    "{label} step {step} surface {}: absorbed {} != area·(SHGC - τ)·POA {}",
                    d.surface_id,
                    d.absorbed_zone_w,
                    expected_absorbed,
                );
                let expected_f_beam = win.overhang.map_or(1.0, |overhang| {
                    overhang.beam_sunlit_fraction(
                        env.weather.solar_altitude_deg,
                        win.azimuth_deg,
                        env.weather.solar_azimuth_deg,
                    )
                });
                assert_eq!(
                    d.f_beam.to_bits(),
                    expected_f_beam.to_bits(),
                    "{label} step {step} surface {}: the diagnostic reports the declared beam factor",
                    d.surface_id
                );
                assert_eq!(
                    d.f_sky_dome.to_bits(),
                    win.overhang
                        .map_or(1.0, OverhangGeometry::sky_dome_factor)
                        .to_bits(),
                    "{label} step {step} surface {}: the diagnostic reports the declared sky-dome factor",
                    d.surface_id
                );
                if poa > 0.0 {
                    solar_steps += 1;
                }
                // The fixture carries geometric overhangs, so the closure is
                // exercised under shading, not only unshaded: a double-scaled
                // overhang factor would break the identity above.
                if d.f_beam < 1.0 {
                    shaded_steps += 1;
                }
                if d.f_sky_dome < 1.0 {
                    shaded_dome_steps += 1;
                }
            }
        }
        assert!(
            solar_steps > 0,
            "{label}: the run must reach nonzero window irradiance, or the closure is vacuous"
        );
        assert!(
            shaded_steps > 0,
            "{label}: the run must shade a window through its overhang, or the \
             double-scaling check is vacuous"
        );
        assert!(
            shaded_dome_steps > 0,
            "{label}: the diagnostic must report a shrunk sky dome for an overhung window"
        );
    }
}
