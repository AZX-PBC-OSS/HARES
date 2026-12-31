//! `resample_weather`: the engine's own per-step weather channels,
//! exposed as rows. The acceptance: the exposed channels match the run's
//! internal series bitwise, at both a sub-hourly and an hourly
//! resolution.

use std::path::PathBuf;

use arrow::array::{Array, Float64Array, RecordBatch, TimestampMillisecondArray};
use arrow::compute::concat_batches;
use chrono::{DateTime, Duration};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, SimulationConfig, resample_weather};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn canonical_weather() -> PathBuf {
    project_root().join("data/examples/USA_CO_Denver.epw")
}

fn config(time_res: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("valid start time"),
        duration: Duration::hours(48),
        time_res: Duration::seconds(time_res),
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
    }
}

fn report_config(time_res: i64, weather_columns: &[&str]) -> SimulationConfig {
    let mut config = config(time_res);
    config.reports = vec![hares_input::ReportSpec {
        name: "weather".to_string(),
        selection: hares_input::Selection::Named(
            weather_columns.iter().map(|c| c.to_string()).collect(),
        ),
        frequency: hares_input::Frequency::Timestep,
        destination: hares_input::Destination::Memory,
    }];
    config
}

/// The run's resolved site location, the resolution the build itself
/// runs (the building's site against the weather header and the
/// config's override).
fn resolved_site() -> hares_input::SiteLocation {
    let building =
        hares_input::parse_hpxml(&fixture_dir().join("building.xml")).expect("the fixture parses");
    let weather = hares_input::parse_weather(canonical_weather()).expect("the weather parses");
    hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &hares_input::SiteLocationOverride::default(),
    )
}

/// The weather variables' catalogue names, in the order
/// `resample_weather` returns them.
const WEATHER_VARIABLES: [&str; 10] = [
    "Outdoor Dry Bulb (C)",
    "Outdoor Humidity Ratio (kg/kg)",
    "Outdoor Pressure (kPa)",
    "Wind Speed (m/s)",
    "Sky Temperature (C)",
    "GHI (W/m2)",
    "DNI (W/m2)",
    "DHI (W/m2)",
    "Temperature - Ground (C)",
    "Hot Water Mains Temperature (C)",
];

fn column_values(batch: &RecordBatch, name: &str) -> Vec<u64> {
    let column = batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("the batch carries '{name}'"));
    let floats = column
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a weather channel is f64");
    floats
        .iter()
        .map(|value| value.expect("no null weather channel").to_bits())
        .collect()
}

fn time_values(batch: &RecordBatch) -> Vec<i64> {
    let column = batch
        .column_by_name("Time")
        .expect("the batch carries Time");
    let stamps = column
        .as_any()
        .downcast_ref::<TimestampMillisecondArray>()
        .expect("Time is a millisecond timestamp");
    stamps
        .iter()
        .map(|value| value.expect("no null time"))
        .collect()
}

fn run_batches(config: &SimulationConfig) -> RecordBatch {
    run_batches_with(
        config,
        &fixture_dir().join("building.xml"),
        &fixture_dir().join("schedule.csv"),
        &canonical_weather(),
    )
}

/// Runs one dwelling over the given fixture files and returns its
/// concatenated memory frames.
fn run_batches_with(
    config: &SimulationConfig,
    hpxml: &std::path::Path,
    schedule: &std::path::Path,
    weather: &std::path::Path,
) -> RecordBatch {
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: hares_input::InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(hares_input::InputSource::Path(schedule.to_path_buf())),
        weather: hares_input::WeatherInput::Path(weather.to_path_buf()),
        defaults: hares_input::DefaultsSource::directory(
            project_root().join("python/hares/defaults"),
        ),
        settings: DwellingSettings::new(config.clone(), None, 1, None),
        zone_manifest: None,
    })
    .expect("the dwelling builds");
    let result = dwelling.simulate().expect("the run completes");
    let batches = result.reports[0].batches();
    assert!(!batches.is_empty(), "the run's report retains batches");
    concat_batches(&batches[0].schema(), batches).expect("the batches concatenate")
}

/// The 2025.1 ResStock fixture: an elevation-derived CSV weather whose
/// pressure resolves from the HPXML site elevation.
fn resstock_fixture() -> (PathBuf, PathBuf, PathBuf) {
    let dir = project_root().join("tests/fixtures/resstock/2025.1/bldg0176227");
    (
        dir.join("home.xml"),
        dir.join("in.schedules.csv"),
        project_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
    )
}

/// The resolved site of a fixture pair under a location override, the same
/// resolution the build runs.
fn resolved_site_for(
    hpxml: &std::path::Path,
    weather: &std::path::Path,
    override_location: &hares_input::SiteLocationOverride,
) -> hares_input::SiteLocation {
    let building = hares_input::parse_hpxml(hpxml).expect("the fixture parses");
    let weather = hares_input::parse_weather(weather).expect("the weather parses");
    hares_input::resolve_site_location(&building.site, &weather.meta, override_location)
}

/// A one-day ResStock run config at the given step, the fixture's 2018
/// weather year.
fn resstock_config(time_res: i64) -> SimulationConfig {
    let mut config = report_config(time_res, &WEATHER_VARIABLES);
    config.start_time =
        DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("valid start time");
    config.duration = Duration::hours(24);
    config
}

/// `resample_weather` with the run's own weather input, site and config
/// returns columns equal on bits to the run's internal weather series, at
/// 900 s and at 3600 s.
#[test]
fn resample_weather_equals_run_weather_columns_at_900_and_3600() {
    let site = resolved_site();
    for time_res in [900, 3600] {
        let run = run_batches(&report_config(time_res, &WEATHER_VARIABLES));
        let batch = resample_weather(
            &hares_input::WeatherInput::Path(canonical_weather()),
            &site,
            &config(time_res),
        )
        .expect("the resample completes");

        // The row counts agree: one row per step of the configured
        // horizon.
        assert_eq!(batch.num_rows(), run.num_rows(), "one row per step");
        assert_eq!(batch.num_columns(), WEATHER_VARIABLES.len() + 1);

        // The Time column: the run's own step times.
        assert_eq!(
            time_values(&batch),
            time_values(&run),
            "Time at {time_res} s"
        );

        // Every channel: equal on bits.
        for name in WEATHER_VARIABLES {
            assert_eq!(
                column_values(&batch, name),
                column_values(&run, name),
                "'{name}' at {time_res} s: the exposed channel equals the run's series on bits"
            );
        }
    }
}

/// The exposed columns' order and names: `Time` first, then the weather
/// channels in the catalogue's order.
#[test]
fn resample_weather_columns_are_the_catalogue_names_in_order() {
    let site = resolved_site();
    let batch = resample_weather(
        &hares_input::WeatherInput::Path(canonical_weather()),
        &site,
        &config(3600),
    )
    .expect("the resample completes");
    let schema = batch.schema();
    let mut names = vec!["Time".to_string()];
    names.extend(WEATHER_VARIABLES.iter().map(|n| n.to_string()));
    assert_eq!(
        schema
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect::<Vec<_>>(),
        names
    );
}

/// A ResStock dwelling's exposed weather columns match its internal series
/// bitwise at its resolved site elevation: the elevation-derived pressure and
/// the humidity ratio derived from it both move to the resolved ISA value,
/// not the sea-level placeholder the shared parse carries.
#[test]
fn resample_weather_matches_resstock_dwelling_at_resolved_elevation() {
    let (hpxml, schedule, weather) = resstock_fixture();
    let site = resolved_site_for(
        &hpxml,
        &weather,
        &hares_input::SiteLocationOverride::default(),
    );
    let elevation_m = site.elevation_m;
    let resolved_kpa = hares_physics::air_properties::standard_pressure_kpa(elevation_m);
    assert_ne!(
        resolved_kpa.to_bits(),
        hares_physics::air_properties::standard_pressure_kpa(0.0).to_bits(),
        "the fixture elevation must move the pressure off the sea-level placeholder"
    );

    let config = resstock_config(900);
    let run = run_batches_with(&config, &hpxml, &schedule, &weather);
    let batch = resample_weather(&hares_input::WeatherInput::Path(weather), &site, &config)
        .expect("the resample completes");

    assert_eq!(batch.num_rows(), run.num_rows(), "one row per step");
    for name in WEATHER_VARIABLES {
        assert_eq!(
            column_values(&batch, name),
            column_values(&run, name),
            "'{name}': the exposed channel equals the run's series on bits"
        );
    }
    assert!(
        column_values(&batch, "Outdoor Pressure (kPa)")
            .iter()
            .all(|&bits| bits == resolved_kpa.to_bits()),
        "every pressure row is the resolved ISA pressure, never the placeholder"
    );
}

/// An unphysical resolved site elevation fails the resample closed, with the
/// cause naming the elevation rather than returning a plausible pressure.
#[test]
fn resample_weather_rejects_unphysical_site_elevation() {
    let (hpxml, _schedule, weather) = resstock_fixture();
    let config = resstock_config(3600);
    let base = resolved_site_for(
        &hpxml,
        &weather,
        &hares_input::SiteLocationOverride::default(),
    );
    for elevation_m in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -500.1, 9000.1] {
        let site = hares_input::SiteLocation {
            elevation_m,
            ..base
        };
        let error = resample_weather(
            &hares_input::WeatherInput::Path(weather.clone()),
            &site,
            &config,
        )
        .expect_err("an unphysical elevation must fail the resample");
        assert!(
            error.to_string().contains(&elevation_m.to_string()),
            "the error must name the elevation {elevation_m}, got: {error}"
        );
    }
}

/// Non-finite or out-of-range latitude, longitude, and UTC offset fail the
/// resample closed, naming the offending field and value.
#[test]
fn resample_weather_rejects_unphysical_site_coordinates_and_utc_offset() {
    let (hpxml, _schedule, weather) = resstock_fixture();
    let config = resstock_config(3600);
    let base = resolved_site_for(
        &hpxml,
        &weather,
        &hares_input::SiteLocationOverride::default(),
    );

    let cases: [(&str, hares_input::SiteLocation, f64); 6] = [
        (
            "latitude",
            hares_input::SiteLocation {
                latitude_deg: -200.0,
                ..base
            },
            -200.0,
        ),
        (
            "latitude",
            hares_input::SiteLocation {
                latitude_deg: f64::NAN,
                ..base
            },
            f64::NAN,
        ),
        (
            "longitude",
            hares_input::SiteLocation {
                longitude_deg: 200.0,
                ..base
            },
            200.0,
        ),
        (
            "longitude",
            hares_input::SiteLocation {
                longitude_deg: f64::NAN,
                ..base
            },
            f64::NAN,
        ),
        (
            "UTC offset",
            hares_input::SiteLocation {
                utc_offset_h: 20.0,
                ..base
            },
            20.0,
        ),
        (
            "UTC offset",
            hares_input::SiteLocation {
                utc_offset_h: f64::NAN,
                ..base
            },
            f64::NAN,
        ),
    ];

    for (field, site, bad_value) in cases {
        let error = resample_weather(
            &hares_input::WeatherInput::Path(weather.clone()),
            &site,
            &config,
        )
        .expect_err("an unphysical site field must fail the resample");
        let message = error.to_string();
        assert!(
            message.contains(field),
            "the error must name {field}, got: {message}"
        );
        assert!(
            message.contains(&bad_value.to_string()),
            "the error must include {bad_value}, got: {message}"
        );
    }
}

/// A full-year one-second request resolves to lazy hourly blocks, but its
/// output batch exceeds 64 MiB and is refused before allocation.
#[test]
fn resample_weather_rejects_a_full_year_one_second_output_batch_over_64_mib() {
    let site = resolved_site();
    let mut cfg = config(1);
    cfg.duration = Duration::days(365);
    let error = resample_weather(
        &hares_input::WeatherInput::Path(canonical_weather()),
        &site,
        &cfg,
    )
    .expect_err("a full-year 1 s output batch exceeds 64 MiB");
    assert!(
        error.to_string().contains("64 MiB"),
        "the error names the output limit: {error}"
    );
}

/// The eager guard bounds the returned output batch, not the full
/// source-year grid: a two-day 1 s request over an hourly weather file
/// fits the 64 MiB output limit and succeeds.
#[test]
fn resample_weather_accepts_a_small_one_second_output_batch() {
    let site = resolved_site();
    let mut cfg = config(1);
    cfg.duration = Duration::hours(48);
    let batch = resample_weather(
        &hares_input::WeatherInput::Path(canonical_weather()),
        &site,
        &cfg,
    )
    .expect("a two-day 1 s output batch is under 64 MiB");
    assert_eq!(batch.num_rows(), 48 * 3600);
}

/// A typical-year horizon long enough to exceed the 64 MiB output payload
/// is rejected even when the source-year grid is small.
#[test]
fn resample_weather_rejects_an_eager_output_batch_over_64_mib() {
    let site = resolved_site();
    let mut cfg = config(900);
    cfg.duration = Duration::days(22 * 365);
    let error = resample_weather(
        &hares_input::WeatherInput::Path(canonical_weather()),
        &site,
        &cfg,
    )
    .expect_err("the 22-year 900 s output batch exceeds 64 MiB");
    assert!(
        error.to_string().contains("64 MiB"),
        "the error names the eager limit: {error}"
    );
}
