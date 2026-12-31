//! A home whose ACH50 infiltration needs its storey count fails without it.
//!
//! AIM-2's infiltration from ACH50 reads the number of conditioned floors
//! above grade, which OS-HPXML requires. A home without it is an error
//! naming the element, not a home assumed to be one storey.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn ach50_infiltration_without_floors_above_grade_is_an_error() {
    let xml = std::fs::read_to_string(project_root().join("data/examples/BEopt_example.xml"))
        .expect("BEopt example readable");
    let element = "<NumberofConditionedFloorsAboveGrade>1.0</NumberofConditionedFloorsAboveGrade>";
    assert!(xml.contains(element), "BEopt names its storeys");
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    std::fs::write(&hpxml_path, xml.replacen(element, "", 1)).expect("write HPXML");

    let start_time = FixedOffset::west_opt(7 * 3600)
        .expect("UTC-7")
        .with_ymd_and_hms(2023, 1, 15, 0, 0, 0)
        .single()
        .expect("start time");
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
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
                start_time,
                duration: Duration::hours(1),
                time_res: Duration::seconds(3600),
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
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    };
    let err = match Dwelling::from_config(config) {
        Err(err) => err,
        Ok(_) => panic!("a home without its storey count must not build"),
    };
    assert!(
        err.to_string()
            .contains("NumberofConditionedFloorsAboveGrade"),
        "the error must name the missing element, got: {err}"
    );
}
