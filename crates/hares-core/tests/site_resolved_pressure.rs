//! Site-resolved barometric pressure through the dwelling build.
//!
//! A weather series whose pressure column was synthesized from elevation
//! (ResStock CSV, which carries no pressure column) must be evaluated at the
//! ISA standard pressure of the resolved site elevation, while a series with
//! an authoritative pressure column (EPW, synthetic) keeps it bitwise even
//! when the resolved elevation differs. These tests drive the real
//! `Dwelling::from_config` and `Dwelling::from_toml_config` entry points so
//! the composition is exercised rather than a hand-assembled graph.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration};
use hares_core::{
    Dwelling, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings, SimulationConfig,
};
use hares_input::{
    DefaultsSource, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedSchedule,
    ParsedWeather, PressureSource, SiteLocationOverride, WeatherInput,
};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn resstock_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0176227")
}

fn resstock_weather() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv")
}

fn sim_config(start_time: DateTime<chrono::FixedOffset>, time_res: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::hours(24),
        time_res: Duration::seconds(time_res),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The ResStock fixture dwelling at the given site elevation override.
fn resstock_dwelling(elevation_m: Option<f64>) -> Dwelling {
    let dir = resstock_dir();
    let mut config = sim_config(
        DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("start time"),
        900,
    );
    config.site_location = SiteLocationOverride {
        elevation_m,
        ..SiteLocationOverride::default()
    };
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(dir.join("home.xml")),
        schedule: Some(InputSource::Path(dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(resstock_weather()),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(config, None, 176_227, None),
        zone_manifest: None,
    })
    .expect("the dwelling builds")
}

/// A ResStock dwelling evaluates at the ISA pressure of its resolved site
/// elevation (Denver at 1609.344 m and a below-sea-level site at -86.0 m),
/// not the sea-level placeholder the shared parse carries, while the shared
/// raw series stays untouched at sea level and tagged elevation-derived. The
/// initial zone moisture matches the run's own step-0 outdoor humidity ratio
/// derived at that pressure.
#[test]
fn dwelling_evaluates_at_the_resolved_site_isa_pressure() {
    let sea_level = resstock_dwelling(Some(0.0));
    let sea_level_ratio = sea_level.latest_env().weather.outdoor_humidity_ratio;
    for (elevation_m, expected_kpa) in [(1609.344, 83.427_584_75), (-86.0, 102.362_404_05)] {
        let dwelling = resstock_dwelling(Some(elevation_m));
        let resolved_kpa = hares_physics::air_properties::standard_pressure_kpa(elevation_m);
        assert!(
            (resolved_kpa - expected_kpa).abs() < 1e-6,
            "the fixture's ISA pressure drifted: {resolved_kpa} vs {expected_kpa}"
        );

        let raw = dwelling
            .blueprint()
            .inputs()
            .weather
            .series()
            .expect("file weather");
        assert_eq!(raw.meta.pressure_source, PressureSource::ElevationDerived);
        assert_eq!(
            raw.meta.elevation_m.to_bits(),
            0.0f64.to_bits(),
            "the shared raw parse keeps its sea-level elevation"
        );
        let sea_level_kpa = hares_physics::air_properties::standard_pressure_kpa(0.0);
        assert!(
            raw.pressure_kpa
                .iter()
                .all(|&p| p.to_bits() == sea_level_kpa.to_bits()),
            "the shared raw parse keeps its sea-level placeholder pressure"
        );

        let env = dwelling.latest_env();
        assert_eq!(
            env.weather.pressure_kpa.to_bits(),
            resolved_kpa.to_bits(),
            "the run must evaluate at the resolved ISA pressure"
        );
        assert_eq!(
            env.zones[0].humidity_ratio.to_bits(),
            env.weather.outdoor_humidity_ratio.to_bits(),
            "initial zone moisture must match the run's step-0 outdoor humidity ratio"
        );

        // The same weather at sea level derives a different humidity ratio,
        // so the resolved pressure is what entered the derivation.
        assert_ne!(
            env.weather.outdoor_humidity_ratio.to_bits(),
            sea_level_ratio.to_bits(),
            "the resolved pressure must change the derived outdoor humidity ratio"
        );
    }
}

/// A caller's `SiteLocationOverride { elevation_m: Some(...) }` supersedes the
/// HPXML elevation: the default run uses the HPXML site's elevation, the
/// overridden run uses the caller's, and the two pressures differ.
#[test]
fn site_location_override_elevation_supersedes_hpxml() {
    let hpxml_default = resstock_dwelling(None);
    let overridden = resstock_dwelling(Some(1609.344));

    let raw_elevation_m = hpxml_default
        .blueprint()
        .inputs()
        .weather
        .series()
        .expect("file weather")
        .meta
        .elevation_m;
    assert_eq!(
        raw_elevation_m.to_bits(),
        0.0f64.to_bits(),
        "the raw parse is site-independent"
    );

    let default_kpa = hpxml_default.latest_env().weather.pressure_kpa;
    let overridden_kpa = overridden.latest_env().weather.pressure_kpa;
    let denver_kpa = hares_physics::air_properties::standard_pressure_kpa(1609.344);
    assert_eq!(overridden_kpa.to_bits(), denver_kpa.to_bits());
    assert_ne!(
        default_kpa.to_bits(),
        overridden_kpa.to_bits(),
        "the override must move the evaluated pressure off the HPXML elevation's value"
    );
}

/// A direct ResStock parse's location remains the fallback when a pre-parsed
/// blueprint's HPXML omits those site fields: the caller supplied a real site
/// to the parser, and no higher-precedence source replaces it.
#[test]
fn preparsed_direct_resstock_location_is_used_when_hpxml_omits_site_fields() {
    let elevation_m = 1609.344;
    let weather = hares_input::parse_weather_with_location(
        resstock_weather(),
        elevation_m,
        37.89,
        -121.24,
        -8.0,
    )
    .expect("the direct ResStock parse");
    let weather = Arc::new(ParsedWeather::from_series(weather));

    let hpxml_text = std::fs::read_to_string(resstock_dir().join("home.xml"))
        .expect("the fixture reads")
        .replacen("<Latitude>37.89</Latitude>", "", 1)
        .replacen("<Longitude>-121.24</Longitude>", "", 1)
        .replacen("<Elevation>26.2</Elevation>", "", 1)
        .replacen("<UTCOffset>-8.0</UTCOffset>", "", 1);
    for removed in [
        "<Latitude>37.89</Latitude>",
        "<Longitude>-121.24</Longitude>",
        "<Elevation>26.2</Elevation>",
        "<UTCOffset>-8.0</UTCOffset>",
    ] {
        assert!(!hpxml_text.contains(removed));
    }
    let hpxml = Arc::new(
        ParsedHpxml::parse(&InputSource::Text(hpxml_text.into())).expect("the HPXML parses"),
    );
    let schedule = Arc::new(
        ParsedSchedule::parse(
            &InputSource::Path(resstock_dir().join("in.schedules.csv")),
            Some(weather.meta()),
        )
        .expect("the schedule parses"),
    );
    let defaults = Arc::new(
        ParsedDefaults::parse(&DefaultsSource::directory(
            project_root().join("python/hares/defaults"),
        ))
        .expect("the defaults load"),
    );
    let inputs = ParsedInputs::from_handles(hpxml, Some(schedule), weather, defaults, None)
        .expect("the pre-parsed inputs assemble");
    let settings = DwellingSettings::new(
        sim_config(
            DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("start time"),
            900,
        ),
        None,
        176_227,
        None,
    );

    let dwelling = DwellingBlueprintBuilder::new(inputs, settings)
        .expect("the builder builds")
        .freeze()
        .expect("the blueprint freezes")
        .build()
        .expect("the dwelling builds");

    assert_eq!(
        dwelling.latest_env().weather.pressure_kpa.to_bits(),
        hares_physics::air_properties::standard_pressure_kpa(elevation_m).to_bits(),
        "the direct parse's elevation must survive when HPXML supplies none"
    );
    let resolved = dwelling.environment.weather_meta();
    assert_eq!(resolved.latitude, 37.89);
    assert_eq!(resolved.longitude, -121.24);
    assert_eq!(resolved.timezone_offset_h, -8.0);
}

/// An EPW series carries an authoritative pressure column: a
/// `SiteLocationOverride { elevation_m: Some(3000.0) }` changes the resolved
/// elevation but leaves the evaluated pressure bitwise equal to the run with
/// the HPXML elevation, and never equal to the ISA pressure at 3000 m.
#[test]
fn explicit_epw_pressure_survives_a_site_elevation_override() {
    let fixture = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let config_for = |elevation_m: Option<f64>| {
        let mut config = sim_config(
            DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("start"),
            900,
        );
        config.site_location = SiteLocationOverride {
            elevation_m,
            ..SiteLocationOverride::default()
        };
        DwellingConfig {
            hpxml: InputSource::Path(fixture.join("building.xml")),
            schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
            weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
            defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
            settings: DwellingSettings::new(config, None, 1, None),
            zone_manifest: None,
        }
    };

    let base = Dwelling::from_config(config_for(None)).expect("the base dwelling builds");
    let overridden =
        Dwelling::from_config(config_for(Some(3000.0))).expect("the overridden dwelling builds");

    assert_eq!(
        base.blueprint()
            .inputs()
            .weather
            .series()
            .expect("file weather")
            .meta
            .pressure_source,
        PressureSource::Explicit
    );
    assert_eq!(
        base.latest_env().weather.pressure_kpa.to_bits(),
        overridden.latest_env().weather.pressure_kpa.to_bits(),
        "an explicit pressure column must not move with the resolved elevation"
    );
    assert_ne!(
        overridden.latest_env().weather.pressure_kpa.to_bits(),
        hares_physics::air_properties::standard_pressure_kpa(3000.0).to_bits(),
        "the explicit EPW pressure must not be replaced by the ISA value"
    );
}

/// A synthetic TOML dwelling declares its own pressure explicitly: a
/// non-zero `simulation.site_location.elevation_m` changes the resolved
/// elevation but the run still evaluates at the configured pressure bitwise.
#[test]
fn synthetic_toml_pressure_is_explicit_at_non_zero_elevation() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("synthetic.toml");
    std::fs::write(&path, synthetic_toml(3000.0, 90.0)).expect("write the synthetic TOML");

    let dwelling = Dwelling::from_toml_config(&path).expect("the synthetic dwelling builds");
    assert_eq!(
        dwelling.latest_env().weather.pressure_kpa.to_bits(),
        90.0f64.to_bits(),
        "the configured pressure must survive a non-zero resolved elevation"
    );
    assert_ne!(
        dwelling.latest_env().weather.pressure_kpa.to_bits(),
        hares_physics::air_properties::standard_pressure_kpa(3000.0).to_bits(),
        "the synthetic pressure must not be replaced by the ISA value"
    );
}

/// A minimal synthetic TOML config at the given site elevation and explicit
/// weather pressure.
fn synthetic_toml(elevation_m: f64, pressure_kpa: f64) -> String {
    format!(
        r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 3600
duration = 3600
output_chunk_size = 1000
master_seed = 0

[simulation.site_location]
elevation_m = {elevation_m}

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = {pressure_kpa}

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#
    )
}
