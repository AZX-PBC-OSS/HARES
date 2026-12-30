//! Assembly and every later roster change build the output schema through
//! the same roster planner, so equipment present at construction and the
//! same equipment removed and added back before the first step produce the
//! same schema: the same columns, each with the same field metadata
//! (including telemetry-unit provenance), and the same actor columns.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_types::EndUse;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config(csv_path: PathBuf) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .unwrap(),
        duration: Duration::hours(1),
        time_res: Duration::seconds(900),
        reports: vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(5),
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

/// An OCHRE sample HPXML fixture, paired with the standard BEopt example
/// schedule and Denver weather file every other ochre-sample test in this
/// crate uses.
fn ochre_dwelling(hpxml_name: &str, output_dir: &tempfile::TempDir) -> Dwelling {
    // The battery fixture declares its control (`Manual`: the battery
    // follows commands, which is this test's remove-and-re-add cycle);
    // the other fixtures carry no battery, and an override key naming no
    // equipment is an error.
    let overrides = (hpxml_name == "base-battery.xml")
        .then(|| serde_json::json!({ "Battery": { "bms_mode": "\"Manual\"" } }));
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("tests/fixtures/hpxml/ochre_samples")
                .join(hpxml_name),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(output_dir.path().join("out.csv")),
            overrides,
            100,
            None,
        ),
        zone_manifest: None,
    })
    .unwrap_or_else(|err| panic!("assemble {hpxml_name}: {err}"))
}

/// Every schema column by name, with its field metadata in a stable order
/// (Arrow keeps field metadata in a `HashMap`).
fn schema_columns(dwelling: &Dwelling) -> BTreeMap<String, BTreeMap<String, String>> {
    dwelling
        .recorders
        .first()
        .expect("the report's recorder exists")
        .schema()
        .fields()
        .iter()
        .map(|f| {
            let metadata: &HashMap<String, String> = f.metadata();
            (
                f.name().clone(),
                metadata
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        })
        .collect()
}

fn equipment_with_end_use(dwelling: &Dwelling, end_use: &EndUse) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|e| &e.descriptor().end_use == end_use)
        .unwrap_or_else(|| panic!("the fixture assembles {end_use:?} equipment"))
        .descriptor()
        .name
        .clone()
}

fn assert_removed_and_re_added_equipment_restores_the_assembled_schema(
    hpxml_name: &str,
    end_use: EndUse,
) {
    let output_dir = tempfile::tempdir().expect("tempdir");
    let mut dwelling = ochre_dwelling(hpxml_name, &output_dir);
    let name = equipment_with_end_use(&dwelling, &end_use);
    assert_remove_and_re_add_restores_the_assembled_schema(&mut dwelling, &name, hpxml_name);
}

/// Removes and re-adds the named equipment, asserting the schema returns to
/// exactly the assembled columns with their metadata. Shared by the fixture
/// cases and the hybrid battery, whose integrated DC array owns a synthetic
/// PV end-use column that must leave and return with it.
fn assert_remove_and_re_add_restores_the_assembled_schema(
    dwelling: &mut Dwelling,
    name: &str,
    context: &str,
) {
    let assembled = schema_columns(dwelling);
    assert!(
        assembled.keys().any(|column| column.starts_with(name)),
        "{context}: '{name}' owns no schema column, so the comparison would be vacuous"
    );

    let equipment = dwelling
        .remove_equipment(name)
        .unwrap_or_else(|err| panic!("{context}: remove '{name}': {err}"));
    dwelling
        .add_equipment(equipment)
        .unwrap_or_else(|err| panic!("{context}: re-add '{name}': {err}"));

    let re_added = schema_columns(dwelling);
    let missing: Vec<&String> = assembled
        .keys()
        .filter(|c| !re_added.contains_key(*c))
        .collect();
    let extra: Vec<&String> = re_added
        .keys()
        .filter(|c| !assembled.contains_key(*c))
        .collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{context}: re-adding '{name}' must restore exactly the assembled columns; \
         missing {missing:?}, extra {extra:?}"
    );
    for (column, metadata) in &assembled {
        assert_eq!(
            &re_added[column], metadata,
            "{context}: column '{column}' must carry the same metadata after '{name}' \
             is removed and added back"
        );
    }
}

#[test]
fn re_added_battery_restores_the_assembled_schema() {
    assert_removed_and_re_added_equipment_restores_the_assembled_schema(
        "base-battery.xml",
        EndUse::BATTERY,
    );
}

#[test]
fn re_added_pv_restores_the_assembled_schema() {
    assert_removed_and_re_added_equipment_restores_the_assembled_schema("base-pv.xml", EndUse::PV);
}

#[test]
fn re_added_water_heater_restores_the_assembled_schema() {
    assert_removed_and_re_added_equipment_restores_the_assembled_schema(
        "base.xml",
        EndUse::WATER_HEATING,
    );
}

#[test]
fn re_added_ev_restores_the_assembled_schema_and_its_driver_columns() {
    assert_removed_and_re_added_equipment_restores_the_assembled_schema(
        "base-misc-loads-large-uncommon.xml",
        EndUse::EV,
    );
}

/// The battery declares an `active_power_w` telemetry field in kW, so the
/// assembled Electric Power column carries the telemetry unit provenance:
/// the metadata the parity tests above compare is not empty.
#[test]
fn assembled_battery_power_column_carries_its_telemetry_unit_provenance() {
    let output_dir = tempfile::tempdir().expect("tempdir");
    let dwelling = ochre_dwelling("base-battery.xml", &output_dir);
    let name = equipment_with_end_use(&dwelling, &EndUse::BATTERY);
    let column = format!("{name} Electric Power (kW)");

    let columns = schema_columns(&dwelling);
    let metadata = columns
        .get(&column)
        .unwrap_or_else(|| panic!("the assembled schema has '{column}'"));
    assert_eq!(
        metadata.get("unit_source").map(String::as_str),
        Some("telemetry_field")
    );
}

/// The base-battery sample with a `dc_pv` override, so the battery is a
/// hybrid that owns the synthetic PV end-use aggregate.
fn hybrid_dwelling(output_dir: &tempfile::TempDir) -> Dwelling {
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base-battery.xml"),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(output_dir.path().join("hybrid.csv")),
            Some(serde_json::json!({
                "Battery": {
                    "bms_mode": {
                        "SelfConsumption": {
                            "min_soc": 0.1,
                            "max_soc": 0.95,
                            "solar_only_charging": false
                        }
                    },
                    "dc_pv": {
                        "capacity_w": 4000.0,
                        "tilt_deg": 20.0,
                        "azimuth_deg": 180.0
                    },
                    "inverter_ac_limit_w": 5000.0
                }
            })),
            100,
            None,
        ),
        zone_manifest: None,
    })
    .expect("assemble the hybrid dwelling")
}

/// A hybrid battery owns the PV end-use column for its integrated DC array;
/// removing and re-adding it must restore exactly the assembled schema, the
/// synthetic column included.
#[test]
fn re_added_hybrid_battery_restores_the_pv_end_use_column() {
    let output_dir = tempfile::tempdir().expect("tempdir");
    let mut dwelling = hybrid_dwelling(&output_dir);
    assert!(
        schema_columns(&dwelling).contains_key("PV End Use Electric Power (kW)"),
        "the hybrid battery must own the PV end-use column"
    );
    assert_remove_and_re_add_restores_the_assembled_schema(&mut dwelling, "Battery", "hybrid");
}
