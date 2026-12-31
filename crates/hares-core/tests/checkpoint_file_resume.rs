//! A run resumed from a checkpoint file continues bitwise as the run that
//! wrote it: the checkpoint's floats round-trip through the file exactly.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{DateTime, Duration};
use hares_core::{Dwelling, DwellingCheckpoint, DwellingConfig, SimulationConfig, StepResult};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Case {
    fixture: &'static str,
    start_time: &'static str,
    time_res_s: i64,
    checkpoint_step: usize,
}

fn dwelling(case: &Case) -> Dwelling {
    let fixture = project_root()
        .join("tests/fixtures/parity")
        .join(case.fixture);
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: DateTime::parse_from_rfc3339(case.start_time).expect("start time"),
                duration: Duration::days(7),
                time_res: Duration::seconds(case.time_res_s),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::default(),
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    })
    .unwrap_or_else(|err| panic!("assemble {}: {err}", case.fixture))
}

fn steps(dwelling: &mut Dwelling, count: usize) -> Vec<StepResult> {
    (0..count).map(|_| dwelling.step().expect("step")).collect()
}

fn assert_file_resume_is_continuous(case: &Case) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("checkpoint.json");

    let mut continuous = dwelling(case);
    steps(&mut continuous, case.checkpoint_step);
    continuous
        .save_checkpoint()
        .expect("checkpoint")
        .save(&path)
        .expect("write the checkpoint file");
    let after_continuous = steps(&mut continuous, 48);

    let mut resumed = dwelling(case);
    resumed
        .load_checkpoint(DwellingCheckpoint::load(&path).expect("read the checkpoint file"))
        .expect("restore");
    let after_resume = steps(&mut resumed, 48);

    assert!(
        after_resume == after_continuous,
        "{}: the run resumed from the file diverges from the continuous run at step {:?}",
        case.fixture,
        after_resume
            .iter()
            .zip(&after_continuous)
            .position(|(r, c)| r != c)
    );
}

#[test]
fn full_year_hourly_resumes_from_a_checkpoint_file_bitwise() {
    assert_file_resume_is_continuous(&Case {
        fixture: "cz2a_gas_furnace_ac_res_wh",
        start_time: "2023-01-01T00:00:00-07:00",
        time_res_s: 3600,
        checkpoint_step: 29,
    });
}

#[test]
fn weather_wrap_resumes_from_a_checkpoint_file_bitwise() {
    assert_file_resume_is_continuous(&Case {
        fixture: "cz4a_ashp_hpwh",
        start_time: "2023-12-30T00:00:00-07:00",
        time_res_s: 900,
        checkpoint_step: 191,
    });
}

#[test]
fn leap_year_february_resumes_from_a_checkpoint_file_bitwise() {
    assert_file_resume_is_continuous(&Case {
        fixture: "cz4a_ashp_hpwh",
        start_time: "2024-02-27T00:00:00-07:00",
        time_res_s: 900,
        checkpoint_step: 203,
    });
}
