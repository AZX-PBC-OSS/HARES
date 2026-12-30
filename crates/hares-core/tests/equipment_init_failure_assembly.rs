//! An equipment whose initialisation fails stops construction.
//!
//! Every resolved equipment must join the dwelling or the build fails: a
//! lighting, appliance, plug, or ventilation load the input declares must
//! never silently vanish from the energy totals and the zone gains because
//! its `init` rejected its config. The run errors naming the equipment and
//! the cause. The census pins that every checked-in HPXML fixture builds
//! holding one equipment per resolved spec.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, TimeZone};
use hares_core::dwelling::{DwellingBlueprint, DwellingBlueprintBuilder};
use hares_core::{Dwelling, DwellingConfig};
use serde_json::{Map, Value, json};

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

fn config(hpxml: &Path) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 1, 15, 10, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None, // No schedule file: the generated schedule is the test's condition.
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration: Duration::hours(24),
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
        zone_manifest: (hpxml.file_name().and_then(|name| name.to_str())
            == Some("multizone_multi_head_minisplit.xml"))
        .then(|| InputSource::Text(Arc::from(MULTI_HEAD_MANIFEST))),
    }
}

/// The zone manifest the multi-zone multi-head fixture needs for its explicit
/// zone conditioning and occupancy assignments.
const MULTI_HEAD_MANIFEST: &str = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4
"#;

/// An override payload setting one equipment's `sensible_gain_fraction`.
fn gain_fraction_override(equipment_name: &str, sensible_gain_fraction: f64) -> Value {
    let mut fields = Map::new();
    fields.insert(
        "sensible_gain_fraction".to_string(),
        json!(sensible_gain_fraction),
    );
    let mut root = Map::new();
    root.insert(equipment_name.to_string(), Value::Object(fields));
    Value::Object(root)
}

/// The first scheduled load the input resolves, named from the resolved
/// specs so the override lands on equipment the input declares, not a
/// hardcoded name. Scheduled-load specs carry the gain-fraction
/// parameters the HVAC, water-heating, EV, battery, and PV resolvers do
/// not inject.
fn first_scheduled_load_name(hpxml: &Path) -> String {
    resolved_specs(hpxml)
        .into_iter()
        .find(|spec| {
            spec.name != "Occupancy" && spec.parameters.contains_key("sensible_gain_fraction")
        })
        .unwrap_or_else(|| panic!("{} must resolve a scheduled load", hpxml.display()))
        .name
}

/// Every equipment spec the fixture resolves, through the same defaults and
/// resolution the production assembly reads, so an override key names
/// equipment the input actually declares.
fn resolved_specs(hpxml: &Path) -> Vec<hares_input::EquipmentSpec> {
    let building = hares_input::parse_hpxml(hpxml).expect("the fixture's HPXML must parse");
    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults load");
    let mut warnings = Vec::new();
    hares_input::hpxml::equipment::resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut warnings,
    )
    .expect("the fixture's equipment must resolve")
}

/// The first HVAC equipment the input resolves, named from the resolved
/// specs so the override lands on equipment the input declares.
fn first_hvac_name(hpxml: &Path) -> String {
    resolved_specs(hpxml)
        .into_iter()
        .find(|spec| {
            !spec.name.contains("Water Heater")
                && [
                    "Furnace",
                    "Boiler",
                    "Baseboard",
                    "Air Conditioner",
                    "Heater",
                    "Cooler",
                ]
                .iter()
                .any(|class| spec.name.contains(class))
        })
        .map(|spec| {
            spec.instance_name
                .clone()
                .unwrap_or_else(|| spec.name.clone())
        })
        .unwrap_or_else(|| panic!("{} must resolve an HVAC unit", hpxml.display()))
}

/// An HVAC unit whose override sets a malformed `zone_id` fails the BUILD
/// naming the equipment, key, and received value, rather than reading the
/// malformed zone as absent and falling back to the conditioned zone.
#[test]
fn malformed_zone_id_override_fails_assembly() {
    let hpxml = fixture("base.xml");
    let name = first_hvac_name(&hpxml);

    for (label, zone, received) in [("zero", json!(0), "0"), ("array", json!([1]), "[1]")] {
        let mut cfg = config(&hpxml);
        cfg.settings.overrides = Some(json!({ name.clone(): { "zone_id": zone } }));

        let err = Dwelling::from_config(cfg)
            .err()
            .expect("an override setting a malformed zone_id must fail construction");
        let message = err.to_string();
        assert!(
            message.contains(&name)
                && message.contains("zone_id")
                && message.contains(&format!("'{received}'")),
            "{label}: the error must name the equipment, key, and received value, got: {message}"
        );
    }
}

/// A scheduled load whose `init` fails must fail the BUILD, not skip the
/// equipment and run the dwelling short a load the input declares.
#[test]
fn equipment_init_failure_fails_assembly() {
    let load_name = first_scheduled_load_name(&fixture("base.xml"));

    let mut cfg = config(&fixture("base.xml"));
    // sensible 1.5 plus the declared latent fraction exceeds 1.0, which
    // the scheduled load's init rejects.
    cfg.settings.overrides = Some(gain_fraction_override(&load_name, 1.5));

    let err = Dwelling::from_config(cfg).err().unwrap_or_else(|| {
        panic!(
            "a scheduled load whose init failed ('{load_name}') must fail \
             construction, not skip the equipment and run the dwelling \
             short a declared load"
        )
    });

    let msg = err.to_string();
    assert!(
        msg.contains(load_name.as_str()),
        "the error must name the equipment whose init failed ('{load_name}'), got: {msg}"
    );
    assert!(
        msg.contains("sensible_gain_fraction"),
        "the error must name the init failure's cause, got: {msg}"
    );
}

/// Fixtures the strict HPXML parse rejects before any equipment resolves.
/// Their exclusion is explicit so a future non-building fixture fails
/// here by name instead of silently leaving the corpus; a fixture listed
/// here does not build at all, which no equipment init failure can hide
/// behind.
const NOT_BUILDING_FIXTURES: &[&str] = &["base-enclosure-windows-physical-properties.xml"];

/// A parser-only fixture exercising declared multi-zone geometry and
/// equipment binding. It deliberately omits the infiltration measurement,
/// facility type, and occupancy manifest assignments that assembly requires,
/// so it cannot build as a complete dwelling.
const PARSER_ONLY_FIXTURES: &[&str] = &["zones_spaces_v42.xml"];

/// The battery fixtures declare their control: `Manual`, the idle battery
/// the fixtures' OCHRE references model. The marker is the HPXML
/// `<Batteries>` container: vehicle batteries live under `<Vehicles>` and
/// resolve to EV equipment, which declares no stationary control. The
/// override names an equipment only when the input carries one, so a
/// corpus fixture without a battery carries no override.
fn corpus_overrides(fixture_path: &Path) -> Option<Value> {
    let xml = std::fs::read_to_string(fixture_path).ok()?;
    xml.contains("<Batteries>")
        .then(|| json!({ "Battery": { "bms_mode": "\"Manual\"" } }))
}

/// Every checked-in HPXML fixture path: the curated `hpxml/` tree (the
/// ochre samples plus the parser-dev fixture), every resstock `home.xml`,
/// and every parity case's `building.xml`.
fn checked_in_hpxml_fixtures() -> Vec<PathBuf> {
    fn walk_xml(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                walk_xml(&entry, out);
            } else if entry.extension().is_some_and(|ext| ext == "xml") {
                out.push(entry);
            }
        }
    }

    let mut fixtures: Vec<PathBuf> = Vec::new();
    // The curated `hpxml/` tree: every xml is an HPXML fixture.
    walk_xml(&project_root().join("tests/fixtures/hpxml"), &mut fixtures);
    // Resstock: only the per-building `home.xml` files (weather dirs hold
    // no xml, but filter anyway so a stray file cannot enter the corpus).
    let mut resstock: Vec<PathBuf> = Vec::new();
    walk_xml(
        &project_root().join("tests/fixtures/resstock"),
        &mut resstock,
    );
    fixtures.extend(
        resstock
            .into_iter()
            .filter(|path| path.file_name().is_some_and(|name| name == "home.xml")),
    );
    // Parity: each case directory's `building.xml`.
    let mut parity: Vec<PathBuf> = Vec::new();
    walk_xml(&project_root().join("tests/fixtures/parity"), &mut parity);
    fixtures.extend(
        parity
            .into_iter()
            .filter(|path| path.file_name().is_some_and(|name| name == "building.xml")),
    );
    fixtures
}

/// Every checked-in HPXML fixture that builds holds one equipment per
/// resolved spec: an init failure anywhere in a fixture's population is a
/// build failure, never a silent drop, so the dwelling's equipment list
/// must contain every spec the blueprint resolved for the whole fixture
/// corpus. The build may add zero-power equipment beyond the blueprint's
/// spec list (a Microwave column with no HPXML declaration injects a spec at
/// build time, the only auto-created case), so the pinned contract is
/// containment plus build success, not exact equality.
#[test]
fn every_fixture_builds_every_equipment() {
    let mut problems: Vec<String> = Vec::new();

    for fixture_path in checked_in_hpxml_fixtures() {
        let fixture_name = fixture_path
            .strip_prefix(project_root())
            .unwrap_or(&fixture_path)
            .display()
            .to_string();

        let mut cfg = config(&fixture_path);
        cfg.settings.overrides = corpus_overrides(&fixture_path);
        let builder = match DwellingBlueprintBuilder::from_config(cfg) {
            Ok(builder) => builder,
            Err(err) => {
                let not_building = fixture_path.file_name().is_some_and(|name| {
                    NOT_BUILDING_FIXTURES.contains(&name.to_string_lossy().as_ref())
                        || PARSER_ONLY_FIXTURES.contains(&name.to_string_lossy().as_ref())
                });
                if not_building {
                    continue;
                }
                problems.push(format!("{fixture_name}: blueprint failed to build: {err}"));
                continue;
            }
        };
        // equipment_names() already excludes the occupancy handled outside
        // the registry; every name it resolves must join the dwelling.
        let mut expected: Vec<String> = builder
            .equipment_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        expected.sort();

        match builder.build() {
            Ok(dwelling) => {
                let mut actual: Vec<String> = dwelling
                    .equipment()
                    .iter()
                    .map(|eq| eq.descriptor().name.clone())
                    .collect();
                actual.sort();
                let missing: Vec<&String> = expected
                    .iter()
                    .filter(|name| !actual.contains(name))
                    .collect();
                if !missing.is_empty() {
                    problems.push(format!(
                        "{fixture_name}: the dwelling is missing resolved \
                         specs {missing:?} (it holds {actual:?})"
                    ));
                }
            }
            Err(err) => {
                if fixture_path.file_name().is_some_and(|name| {
                    PARSER_ONLY_FIXTURES.contains(&name.to_string_lossy().as_ref())
                }) {
                    continue;
                }
                problems.push(format!(
                    "{fixture_name}: the dwelling failed to build: {err}"
                ));
            }
        }
    }

    assert!(
        problems.is_empty(),
        "the census found fixtures whose dwelling does not hold one \
         equipment per resolved spec:\n{}",
        problems.join("\n")
    );
}

/// Every ochre sample and ResStock home in the corpus, built under one
/// wildcard override.
fn wildcard_corpus() -> Vec<PathBuf> {
    let ochre_root = project_root().join("tests/fixtures/hpxml/ochre_samples");
    let corpus: Vec<PathBuf> = checked_in_hpxml_fixtures()
        .into_iter()
        .filter(|path| {
            path.starts_with(&ochre_root) || path.file_name().is_some_and(|name| name == "home.xml")
        })
        .filter(|path| {
            !path.file_name().is_some_and(|name| {
                NOT_BUILDING_FIXTURES.contains(&name.to_string_lossy().as_ref())
                    || PARSER_ONLY_FIXTURES.contains(&name.to_string_lossy().as_ref())
            })
        })
        .collect();
    assert!(
        corpus.len() >= 20,
        "the wildcard corpus walk found only {} fixtures",
        corpus.len()
    );
    corpus
}

/// A wildcard override applied to the whole corpus either builds the
/// dwelling or fails with the typed parameter error: a value a load reads
/// must never surface as an untyped error, a panic, or a silent skip, on
/// any checked-in ochre sample or ResStock home.
#[test]
fn a_wildcard_override_builds_every_corpus_fixture_or_fails_typed() {
    let mut untyped: Vec<String> = Vec::new();

    for fixture_path in wildcard_corpus() {
        let fixture_name = fixture_path
            .strip_prefix(project_root())
            .unwrap_or(&fixture_path)
            .display()
            .to_string();
        let mut cfg = config(&fixture_path);
        // The wildcard override plus the battery fixtures' declared
        // control, in one map.
        let mut override_map = json!({ "all": { "sensible_gain_fraction": 0.5 } });
        if let Some(battery) = corpus_overrides(&fixture_path)
            && let (Some(map), Some(battery_obj)) =
                (override_map.as_object_mut(), battery.as_object())
        {
            map.extend(battery_obj.clone());
        }
        cfg.settings.overrides = Some(override_map);
        let outcome = match DwellingBlueprint::from_config(cfg) {
            Ok(blueprint) => blueprint.build().map(|_| ()),
            Err(err) => Err(err),
        };
        if let Err(err) = outcome
            && !matches!(
                err,
                hares_types::HaresError::InvalidEquipmentParameter { .. }
            )
        {
            untyped.push(format!("{fixture_name}: {err}"));
        }
    }

    assert!(
        untyped.is_empty(),
        "a wildcard override the loads read must build the corpus or fail \
         only with the typed parameter error:\n{}",
        untyped.join("\n")
    );
}
