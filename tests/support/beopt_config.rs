//! Shared BEopt test configuration and path helpers.
//!
//! `#[path]`-included by the integration tests that drive the real BEopt
//! dwelling, so every consumer reads the same HPXML, schedule, weather, and
//! defaults files.
#![allow(dead_code)]

use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{DwellingConfig, DwellingSettings, SimulationConfig};
use hares_input::{DefaultsSource, InputSource, WeatherInput};

#[path = "denver_offset.rs"]
mod denver_offset;
#[path = "ochre_hold.rs"]
mod ochre_hold;

use denver_offset::denver_offset;
use ochre_hold::{HeldWeatherFiles, denver_hourly_epw};

pub fn examples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples")
}

pub fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Generates the OCHRE-held Denver weather the BEopt config reads at the
/// 1-minute step, returning the guard that removes its temporary file when
/// dropped and the file's path.
pub fn beopt_held_weather() -> (HeldWeatherFiles, PathBuf) {
    let mut held = HeldWeatherFiles::new().expect("held-weather temp dir");
    let path = held
        .path(&denver_hourly_epw(), 60)
        .expect("the 60 s OCHRE hold of the Denver weather generates")
        .to_path_buf();
    (held, path)
}

pub fn beopt_config(csv_path: PathBuf, weather_path: PathBuf) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(examples_dir().join("BEopt_example.xml")),
        schedule: Some(InputSource::Path(
            examples_dir().join("BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::Off,
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                // Denver local noon (UTC-7).
                start_time: denver_offset()
                    .with_ymd_and_hms(2019, 5, 5, 12, 0, 0)
                    .unwrap(),
                duration: Duration::hours(1),
                time_res: Duration::minutes(1),
                reports: vec![hares_input::ReportSpec {
                    name: "frame".to_string(),
                    selection: hares_input::Selection::Verbosity(6), // envelope component breakdown
                    frequency: hares_input::Frequency::default(),
                    destination: hares_input::Destination::Csv {
                        path: csv_path,
                        overwrite: false,
                    },
                }],
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 42,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}
