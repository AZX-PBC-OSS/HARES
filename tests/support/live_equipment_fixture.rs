//! Shared live-dwelling fixture setup for the live spec and continuity suites.
//!
//! Both targets declare the crate's `common` and `denver_offset` helper
//! modules, so this module reuses them instead of loading a second copy.

use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::{DwellingConfig, DwellingSettings};
use hares_input::{DefaultsSource, EquipmentSpec, InputSource, SimulationConfig, WeatherInput};
use serde_json::{Value, json};

use crate::common;
use crate::denver_offset;

pub fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn base_fixture() -> PathBuf {
    project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml")
}

pub fn base_config_with(
    hpxml: &Path,
    duration: Duration,
    overrides: Option<Value>,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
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
                start_time: denver_offset::denver_offset()
                    .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
                    .unwrap(),
                duration,
                time_res: Duration::seconds(900),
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
            overrides,
            100,
            None,
        ),
        zone_manifest: None,
    }
}

pub fn typed_data_mut(
    config: &mut hares_equipment::EquipmentConfig,
) -> &mut serde_json::Map<String, Value> {
    let hares_equipment::ConfigPayload::Typed {
        data: Value::Object(data),
        ..
    } = &mut config.payload
    else {
        panic!("the equipment config is typed");
    };
    data
}

pub fn resstock_config() -> DwellingConfig {
    let root = project_root();
    let fixture = root.join("tests/fixtures/resstock/2025.1/bldg0000007");
    let mut config = base_config_with(&fixture.join("home.xml"), Duration::hours(1), None);
    config.schedule = Some(InputSource::Path(fixture.join("in.schedules.csv")));
    config.weather =
        WeatherInput::Path(root.join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"));
    config
}

pub fn live_power_load_spec(instance: &str, max_w: f64) -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec("Indoor Lighting", instance, json!({}));
    for key in [
        "power_schedule_source",
        "power_constant_w",
        "active_power_kw",
        "event_window_source",
    ] {
        spec.parameters.remove(key);
    }
    spec.parameters
        .insert("max_electric_power_w".into(), json!(max_w));
    spec
}

pub fn specless_hvac_config(
    class: &str,
    instance: &str,
    column_indices: &[(&str, usize)],
) -> hares_equipment::EquipmentConfig {
    let EquipmentSpec {
        typed_config,
        typed_overrides,
        ..
    } = common::live_matrix_spec(class, instance);
    let mut config = typed_config.expect("the HVAC sample carries a typed config");
    let data = typed_data_mut(&mut config);
    for (key, value) in typed_overrides {
        data.insert(key, value);
    }
    data.insert("zone_id".to_string(), json!(1));
    if matches!(class, "Gas Boiler" | "Electric Boiler") {
        data.insert("loop_id".to_string(), json!(99));
    }
    if matches!(class, "WSHP Heater" | "WSHP Cooler") {
        data.insert("fraction_heating_load_served".to_string(), json!(0.0));
        data.insert("fraction_cooling_load_served".to_string(), json!(0.0));
    }
    let setpoint = data
        .get_mut("setpoint")
        .and_then(Value::as_object_mut)
        .expect("the HVAC typed config carries a setpoint table");
    for &(side, index) in column_indices {
        let source = serde_json::to_value(hares_types::ScheduleSourceConfig::ColumnRef {
            col_idx: index,
            boundary: hares_types::BoundaryPolicy::Clamp,
        })
        .expect("the column source serializes");
        setpoint.insert(format!("{side}_setpoint_source"), source);
    }
    config
}
