//! The live spec-backed roster pipeline: every typed HVAC, water heater,
//! appliance, and DER/bridge spec class adds and replaces on a live dwelling
//! through the shared transactional preparation path, pre-step and after
//! stepping, with autosized capacities and atomically reverted failures.

mod common;

use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings, SimulationConfig,
};
use hares_equipment::water_heater::gas::GasWH;
use hares_equipment::water_heater::heat_pump_wh::HeatPumpWH;
use hares_equipment::water_heater::resistance::ResistanceWH;
use hares_equipment::{Equipment, StateTransferPolicy};
use hares_input::hpxml::building::{ZoneType, parse_building};
use hares_input::{DefaultsSource, EquipmentSpec, InputSource, WeatherInput};
use hares_types::{
    ControlCapabilities, ControlSignal, CoreCapabilities, DayFilter, DistributionKind, EndUse,
    EquipmentId, ExecutionStage, FuelType, HaresError, LoopId, OperatingMode, ScheduleSourceConfig,
    TimeWindow, ZoneId, telemetry_keys as tk,
};
use serde_json::{Value, json};

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

/// Every typed spec class the live pipeline serves. `Indirect Tank` joins
/// coupled to a live boiler's fluid loop; its uncoupled refusal contract owns
/// its own tests in `indirect_tank_loop_wiring.rs`.
const LIVE_SPEC_CLASSES: &[&str] = &[
    "Gas Furnace",
    "Electric Furnace",
    "Air Conditioner",
    "Room AC",
    "ASHP Heater",
    "ASHP Cooler",
    "MSHP Heater",
    "MSHP Cooler",
    "GSHP Heater",
    "GSHP Cooler",
    "Ideal HVAC",
    "Electric Baseboard",
    "Gas Boiler",
    "Electric Boiler",
    "Gas Water Heater",
    "Electric Resistance Water Heater",
    "Heat Pump Water Heater",
    "Tankless Water Heater",
    "Indirect Tank",
    "Cooking Range",
    "Clothes Dryer",
    "Battery",
    "PV",
    "EV",
    "Protocol Bridge",
];

const AUTOSIZABLE_CLASSES: &[(&str, &[&str])] = &[
    ("Gas Furnace", &["autosize_heating"]),
    ("Electric Furnace", &["autosize_heating"]),
    ("Air Conditioner", &["autosize_cooling"]),
    ("Room AC", &["autosize_cooling"]),
    ("ASHP Heater", &["autosize_heating"]),
    ("MSHP Heater", &["autosize_heating"]),
    ("ASHP Cooler", &["autosize_cooling"]),
    ("MSHP Cooler", &["autosize_cooling"]),
    ("GSHP Heater", &["autosize_heating"]),
    ("GSHP Cooler", &["autosize_cooling"]),
    ("Ideal HVAC", &["autosize_heating", "autosize_cooling"]),
    ("Electric Baseboard", &["autosize_heating"]),
    ("Gas Boiler", &["autosize_heating"]),
    ("Electric Boiler", &["autosize_heating"]),
    ("Gas Water Heater", &["autosize_water_heater"]),
    (
        "Electric Resistance Water Heater",
        &["autosize_water_heater"],
    ),
    ("Heat Pump Water Heater", &["autosize_water_heater"]),
    ("Tankless Water Heater", &["autosize_water_heater"]),
    ("Indirect Tank", &["autosize_water_heater"]),
];

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn base_fixture() -> PathBuf {
    project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml")
}

fn base_config_with(hpxml: &Path, duration: Duration, overrides: Option<Value>) -> DwellingConfig {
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
            },
            overrides,
            100,
            None,
        ),
    }
}

/// The base-dwelling overrides that zero the fixture's own heating and cooling
/// fractions so an autosized live unit at full fraction fits the aggregate.
fn autosize_fixture_overrides() -> Value {
    json!({
        "Gas Furnace": {"fraction_load_served": 0.0},
        "Air Conditioner": {"fraction_load_served": 0.0},
    })
}

fn equipment_identity(dwelling: &Dwelling) -> Vec<(String, EquipmentId)> {
    dwelling
        .equipment()
        .iter()
        .map(|eq| {
            let desc = eq.descriptor();
            (desc.name.clone(), desc.id)
        })
        .collect()
}

/// The declared fluid supply loop of the named equipment, excluding the
/// shared DHW demand loop.
fn supply_loop(dwelling: &Dwelling, name: &str) -> Option<LoopId> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .into_iter()
        .flat_map(|eq| eq.ports().iter().copied())
        .filter(|p| p.port_type == hares_types::PortType::Fluid)
        .filter_map(|p| p.loop_id)
        .find(|id| *id != hares_equipment::DHW_DEMAND_LOOP)
}

/// Build the matrix spec for `class`, coupling an `Indirect Tank` to the
/// live matrix boiler's fluid loop and carrying the class's autosize inputs.
fn matrix_case_spec(
    dwelling: &Dwelling,
    class: &str,
    instance: &str,
    autosized: bool,
) -> EquipmentSpec {
    let flags = AUTOSIZABLE_CLASSES
        .iter()
        .find(|(name, _)| *name == class)
        .map(|(_, flags)| *flags)
        .unwrap_or(&[]);
    let mut spec = if autosized {
        common::autosized_equipment_spec(class, instance, flags)
    } else {
        common::live_matrix_spec(class, instance)
    };
    if class == "Indirect Tank" {
        let boiler_loop = supply_loop(dwelling, "Matrix Boiler")
            .expect("the matrix indirect-tank fixture has a live boiler loop");
        spec.parameters
            .insert("boiler_loop_id".into(), json!(boiler_loop.0));
        spec.typed_overrides
            .insert("boiler_loop_id".into(), json!(boiler_loop.0));
        spec.parameters
            .insert("avg_water_draw_l_per_day".into(), json!(150.0));
        spec.typed_overrides
            .insert("avg_water_draw_l_per_day".into(), json!(150.0));
    }
    spec
}

/// Asserts an autosized unit reports a positive finite sized parameter: a
/// positive capacity for HVAC/water heaters that expose one, and a positive
/// tank volume for every storage water heater (the Indirect Tank's only
/// sized read-back).
fn assert_autosized_unit(class: &str, instance: &str, dwelling: &Dwelling) {
    let equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == instance)
        .unwrap_or_else(|| panic!("{class}: autosized unit is live"));
    let parameters = equipment.resolved_parameters();
    if class != "Indirect Tank" {
        let capacity = parameters
            .iter()
            .find(|parameter| parameter.name == "rated_capacity_w")
            .or_else(|| {
                parameters
                    .iter()
                    .find(|parameter| parameter.name == "heating_capacity_w")
            })
            .unwrap_or_else(|| panic!("{class}: autosized unit reports a capacity parameter"))
            .value;
        assert!(
            capacity > 0.0 && capacity.is_finite(),
            "{class}: autosized capacity must be positive and finite, got {capacity}"
        );
    }
    if matches!(
        class,
        "Gas Water Heater"
            | "Electric Resistance Water Heater"
            | "Heat Pump Water Heater"
            | "Indirect Tank"
    ) {
        let tank_volume = parameters
            .iter()
            .find(|parameter| parameter.name == "tank_volume_m3")
            .unwrap_or_else(|| panic!("{class}: autosized unit reports tank_volume_m3"))
            .value;
        assert!(
            tank_volume > 0.0 && tank_volume.is_finite(),
            "{class}: autosized tank volume must be positive and finite, got {tank_volume}"
        );
    }
}

#[test]
fn live_spec_matrix_covers_every_class_across_operation_phase_and_autosize_mode() {
    #[derive(Clone, Copy)]
    enum Op {
        Add,
        Replace,
    }
    #[derive(Clone, Copy)]
    enum Phase {
        PreStep,
        PostStep,
    }
    for phase in [Phase::PreStep, Phase::PostStep] {
        for op in [Op::Add, Op::Replace] {
            let phase_label = match phase {
                Phase::PreStep => "pre-step",
                Phase::PostStep => "post-step",
            };
            let op_label = match op {
                Op::Add => "add",
                Op::Replace => "replace",
            };
            for (i, class) in LIVE_SPEC_CLASSES.iter().enumerate() {
                let autosize_modes: &[bool] =
                    if AUTOSIZABLE_CLASSES.iter().any(|(name, _)| name == class) {
                        &[false, true]
                    } else {
                        &[false]
                    };
                for &autosized in autosize_modes {
                    let instance = format!(
                        "Matrix {phase_label} {op_label} {i} {}",
                        if autosized { "Auto" } else { "Fixed" }
                    );
                    let mode_label = if autosized { "autosized" } else { "fixed" };
                    let duration = match phase {
                        Phase::PreStep => Duration::hours(1),
                        Phase::PostStep => Duration::hours(2),
                    };
                    let overrides = autosized.then(autosize_fixture_overrides);
                    let config = base_config_with(&base_fixture(), duration, overrides);
                    let mut dwelling = Dwelling::from_config(config)
                        .unwrap_or_else(|err| panic!("{class}: base dwelling: {err}"));
                    if *class == "Indirect Tank" {
                        dwelling
                            .add_equipment_spec(common::live_matrix_spec(
                                "Electric Boiler",
                                "Matrix Boiler",
                            ))
                            .expect("the indirect-tank matrix fixture adds a live boiler");
                    }
                    if matches!(op, Op::Replace) {
                        dwelling
                            .add_equipment_spec(common::live_matrix_spec(
                                "Electric Baseboard",
                                "Target",
                            ))
                            .expect("the replacement matrix fixture adds its target");
                    }
                    if matches!(phase, Phase::PostStep) {
                        dwelling.step().unwrap_or_else(|err| {
                            panic!(
                                "{class} {mode_label} {phase_label} {op_label}: pre-op step: {err}"
                            )
                        });
                    }
                    let spec = matrix_case_spec(&dwelling, class, &instance, autosized);
                    match op {
                        Op::Add => dwelling.add_equipment_spec(spec).unwrap_or_else(|err| {
                            panic!("{class} {mode_label} {phase_label} add failed: {err}")
                        }),
                        Op::Replace => {
                            let old = dwelling
                                .replace_equipment_spec("Target", spec)
                                .unwrap_or_else(|err| {
                                    panic!(
                                        "{class} {mode_label} {phase_label} replace failed: {err}"
                                    )
                                });
                            assert_eq!(old.descriptor().name, "Target");
                            assert!(
                                !dwelling
                                    .equipment()
                                    .iter()
                                    .any(|eq| eq.descriptor().name == "Target"),
                                "{class} {mode_label} {phase_label}: evictee left the roster"
                            );
                        }
                    }
                    assert!(
                        dwelling
                            .equipment()
                            .iter()
                            .any(|eq| eq.descriptor().name == instance),
                        "{class} {mode_label} {phase_label} {op_label}: candidate is live"
                    );
                    assert!(
                        dwelling
                            .resolved_model()
                            .equipment
                            .iter()
                            .any(|entry| entry.name == instance),
                        "{class} {mode_label} {phase_label} {op_label}: resolved model carries the candidate"
                    );
                    if autosized {
                        assert_autosized_unit(class, &instance, &dwelling);
                    }
                    dwelling.step().unwrap_or_else(|err| {
                        panic!("{class} {mode_label} {phase_label} {op_label}: post-op step: {err}")
                    });
                }
            }
        }
    }
}

#[test]
fn pre_step_live_add_matches_blueprint_assembly_for_non_combustion_classes() {
    // Envelope infiltration depends on the assembly-time combustion population,
    // so the parity check compares classes whose addition does not change the
    // AIM-2 flue flag.
    for (i, class) in [
        "Electric Baseboard",
        "ASHP Cooler",
        "Electric Resistance Water Heater",
        "Cooking Range",
        "Clothes Dryer",
        "Protocol Bridge",
    ]
    .iter()
    .enumerate()
    {
        let instance = format!("Parity {i}");
        let spec = common::live_matrix_spec(class, &instance);
        let config = base_config_with(&base_fixture(), Duration::hours(6), None);
        let mut live = Dwelling::from_config(config.clone()).expect("live base");
        live.add_equipment_spec(spec.clone())
            .unwrap_or_else(|err| panic!("{class}: live add failed: {err}"));
        let mut builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builder");
        builder
            .add_equipment_spec(spec)
            .unwrap_or_else(|err| panic!("{class}: blueprint add failed: {err}"));
        let mut built = builder.build().expect("blueprint dwelling builds");

        let live_entry = live.resolved_model().equipment.last().expect("live entry");
        let built_entry = built
            .resolved_model()
            .equipment
            .last()
            .expect("built entry");
        assert_eq!(
            live_entry.parameters, built_entry.parameters,
            "{class}: resolved parameters match the blueprint assembly"
        );
        assert_eq!(
            live_entry.heating_setpoint, built_entry.heating_setpoint,
            "{class}: heating setpoint provenance matches"
        );
        assert_eq!(
            live_entry.cooling_setpoint, built_entry.cooling_setpoint,
            "{class}: cooling setpoint provenance matches"
        );
        assert_eq!(
            live_entry.hvac_controller, built_entry.hvac_controller,
            "{class}: controller metadata matches"
        );
        // Cross the fixture's first nonzero hot-water and appliance draws:
        // zero-only early rows cannot expose a missing derived schedule column.
        for step in 0..24 {
            let live_step = live
                .step()
                .unwrap_or_else(|err| panic!("{class}: live step {step}: {err}"));
            let built_step = built
                .step()
                .unwrap_or_else(|err| panic!("{class}: blueprint step {step}: {err}"));
            assert_eq!(
                live_step, built_step,
                "{class}: live pre-step add and blueprint assembly step identically"
            );
        }
    }
}

fn shared_appliance_config() -> (tempfile::TempDir, DwellingConfig) {
    let source = project_root().join("tests/fixtures/hpxml/ochre_samples/base-dhw-multiple.xml");
    let xml = std::fs::read_to_string(&source).expect("multi-water-heater fixture reads");
    let washer_id = "<SystemIdentifier id='ClothesWasher1'/>";
    let shared_xml = xml.replace(
        washer_id,
        "<SystemIdentifier id='ClothesWasher1'/>\n          <IsSharedAppliance>true</IsSharedAppliance>\n          <AttachedToHotWaterDistribution idref='HotWaterDistribution1'/>",
    );
    assert_ne!(shared_xml, xml, "the washer becomes a shared appliance");
    let dir = tempfile::tempdir().expect("temporary fixture directory");
    let hpxml = dir.path().join("shared-appliance.xml");
    std::fs::write(&hpxml, shared_xml).expect("shared-appliance fixture writes");
    let config = base_config_with(&hpxml, Duration::hours(1), None);
    (dir, config)
}

fn shared_washer_spec() -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec("Clothes Washer", "Clothes Washer", json!({}));
    spec.parameters.extend([
        ("daily_hot_water_m3".to_string(), json!(0.04)),
        ("is_shared_appliance".to_string(), json!(true)),
        ("attached_hot_water_distribution".to_string(), json!(true)),
    ]);
    spec
}

fn typed_data_mut(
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

fn set_appliance_source(config: &mut hares_equipment::EquipmentConfig, col_idx: usize) {
    let source = serde_json::to_value(hares_types::ScheduleSourceConfig::ColumnRef {
        col_idx,
        boundary: hares_types::BoundaryPolicy::Clamp,
    })
    .expect("the column source serializes");
    typed_data_mut(config).insert("appliance_draw_flow_rate_source".to_string(), source);
}

fn set_compressor_pair_id(config: &mut hares_equipment::EquipmentConfig, pair_id: String) {
    typed_data_mut(config).insert("compressor_pair_id".to_string(), json!(pair_id));
}

fn initialized_specless_water_heater(
    name: &str,
    appliance_idx: usize,
    equipment_id: Option<u32>,
    env: &hares_types::EnvironmentState,
) -> hares_equipment::water_heater::resistance::ResistanceWH {
    let spec = common::sample_equipment_spec(
        "Electric Resistance Water Heater",
        name,
        json!({
            "loop_id": null,
            "avg_water_draw_l_per_day": 150.0,
            "setpoint_c": 51.666666666666664,
            "fraction_dhw_load_served": 1.0
        }),
    );
    let mut config = spec
        .typed_config
        .expect("the water-heater sample carries a typed config");
    set_appliance_source(&mut config, appliance_idx);
    if let Some(id) = equipment_id {
        typed_data_mut(&mut config).insert("equipment_id".to_string(), json!(id));
    }
    let mut equipment =
        hares_equipment::water_heater::resistance::ResistanceWH::new(config.clone());
    hares_equipment::Equipment::init(&mut equipment, &config, env)
        .expect("the directly constructed water heater initializes");
    equipment
}

#[test]
fn water_heater_replacement_preserves_shared_appliance_apportionment() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Resistance Water Heater")
        .expect("the fixture carries a resistance water heater")
        .descriptor()
        .name
        .clone();
    let schedule = dwelling.environment.schedule();
    let original_names = schedule.column_names.clone();
    let original_idx = original_names
        .iter()
        .position(|name| {
            let name = name.to_lowercase();
            name.contains("appliance_hot_water_draw")
                && name.contains("electric_resistance_water_heater")
        })
        .expect("the original water heater has an appliance draw column");
    let expected = schedule.columns[original_idx].clone();

    let mut replacement = common::sample_equipment_spec(
        "Electric Resistance Water Heater",
        &target,
        json!({
            "loop_id": null,
            "avg_water_draw_l_per_day": 150.0,
            "setpoint_c": 51.666666666666664
        }),
    );
    replacement
        .parameters
        .insert("fraction_dhw_load_served".into(), json!(0.2));
    dwelling
        .replace_equipment_spec(&target, replacement)
        .expect("in-kind water-heater replacement succeeds");

    let schedule = dwelling.environment.schedule();
    let replacement_idx = schedule
        .column_names
        .iter()
        .enumerate()
        .find(|(_, name)| {
            !original_names.contains(name)
                && name.contains("appliance_hot_water_draw")
                && name.contains("electric_resistance_water_heater")
        })
        .map(|(idx, _)| idx)
        .expect("replacement receives its own appliance draw column");
    if schedule.columns[replacement_idx] != expected {
        let row = (0..expected.len())
            .find(|row| schedule.columns[replacement_idx].get(*row) != expected.get(*row))
            .expect("different columns have a differing row");
        panic!(
            "replacement changed the shared appliance draw at row {row}: original '{}' = {}, \
             replacement '{}' = {}",
            original_names[original_idx],
            expected.get(row),
            schedule.column_names[replacement_idx],
            schedule.columns[replacement_idx].get(row)
        );
    }
}

#[test]
fn water_heater_replacement_retires_evicted_derived_schedule_columns() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Resistance Water Heater")
        .expect("the fixture carries a resistance water heater")
        .descriptor()
        .name
        .clone();
    let initial_columns = dwelling.environment.schedule().columns.len();

    for replacement_index in 0..3 {
        let mut replacement = common::sample_equipment_spec(
            "Electric Resistance Water Heater",
            &target,
            json!({
                "loop_id": null,
                "avg_water_draw_l_per_day": 150.0,
                "setpoint_c": 51.0 + f64::from(replacement_index)
            }),
        );
        replacement
            .parameters
            .insert("fraction_dhw_load_served".into(), json!(0.2));
        dwelling
            .replace_equipment_spec(&target, replacement)
            .expect("an in-kind water-heater replacement succeeds");
        assert_eq!(
            dwelling.environment.schedule().columns.len(),
            initial_columns,
            "replacement {replacement_index} must reuse the evictee's derived slots rather than \
             retaining another schedule generation"
        );
    }
}

fn resstock_config() -> DwellingConfig {
    let root = project_root();
    let fixture = root.join("tests/fixtures/resstock/2025.1/bldg0000007");
    let mut config = base_config_with(&fixture.join("home.xml"), Duration::hours(1), None);
    config.schedule = Some(InputSource::Path(fixture.join("in.schedules.csv")));
    config.weather =
        WeatherInput::Path(root.join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"));
    config
}

fn live_power_load_spec(instance: &str, max_w: f64) -> EquipmentSpec {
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

#[test]
fn live_power_schedule_replacements_and_add_remove_cycles_reuse_derived_slots() {
    let mut dwelling = Dwelling::from_config(resstock_config()).expect("resstock dwelling builds");
    let baseline = dwelling.environment.schedule().columns.len();
    let baseline_names = dwelling.environment.schedule().column_names.clone();

    dwelling
        .add_equipment_spec(live_power_load_spec("Live Lighting", 1234.5))
        .expect("live power-scheduled lighting joins");
    assert_eq!(
        dwelling.environment.schedule().columns.len(),
        baseline + 1,
        "the live power load appends one derived schedule column"
    );
    let derived_name = dwelling
        .environment
        .schedule()
        .column_names
        .iter()
        .find(|name| {
            !baseline_names.contains(name) && name.starts_with("power_schedule_w_indoor_lighting")
        })
        .cloned()
        .expect("the live power load owns a new derived column");
    let derived_idx = dwelling.environment.schedule().column_index[&derived_name];

    for replacement_index in 0..3 {
        dwelling
            .replace_equipment_spec(
                "Live Lighting",
                live_power_load_spec(
                    "Live Lighting",
                    1500.25 + f64::from(replacement_index) * 73.5,
                ),
            )
            .expect("repeated live power-load replacement succeeds");
        let schedule = dwelling.environment.schedule();
        assert_eq!(
            schedule.columns.len(),
            baseline + 1,
            "power-load replacement {replacement_index} reuses its derived slot"
        );
        assert_eq!(
            schedule.column_index.get(&derived_name),
            Some(&derived_idx),
            "the derived column keeps its stable index across replacements"
        );
        assert!(
            schedule.columns[derived_idx]
                .iter()
                .any(|value| value > 0.0),
            "the reused derived column carries the replacement's resolved power"
        );
    }

    dwelling
        .remove_equipment("Live Lighting")
        .expect("the live power load is removed");
    assert_eq!(
        dwelling.environment.schedule().columns.len(),
        baseline,
        "removing the live power load releases its derived slot"
    );
    assert!(
        !dwelling
            .environment
            .schedule()
            .column_index
            .contains_key(&derived_name)
    );

    for cycle in 0..3 {
        let instance = format!("Cycle Lighting {cycle}");
        dwelling
            .add_equipment_spec(live_power_load_spec(&instance, 1900.0 + f64::from(cycle)))
            .expect("re-added live power load succeeds");
        assert_eq!(
            dwelling.environment.schedule().columns.len(),
            baseline + 1,
            "add cycle {cycle} reuses the freed derived slot instead of growing"
        );
        dwelling
            .remove_equipment(&instance)
            .expect("cycle power load is removed");
        assert_eq!(dwelling.environment.schedule().columns.len(), baseline);
    }
}

#[test]
fn removed_spec_equipment_readded_as_trait_object_keeps_its_power_schedule() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut re_added = Dwelling::from_config(config.clone()).expect("re-add dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut re_added, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Live Lighting", 1234.5))
            .expect("live power-scheduled lighting joins");
    }

    let removed = re_added
        .remove_equipment("Live Lighting")
        .expect("the live power load is removed");
    re_added
        .add_equipment(removed)
        .expect("the same equipment re-adds through the existing trait-object entrance");

    let power = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Live Lighting")
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the live lighting reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        re_added.step().expect("re-added dwelling steps");
        continuous.step().expect("continuous dwelling steps");
        let expected = power(&continuous);
        if expected > 0.0 {
            checked_nonzero_rows += 1;
        }
        assert_eq!(
            power(&re_added).to_bits(),
            expected.to_bits(),
            "remove/re-add preserves the lighting draw at step {step}"
        );
    }
    assert!(
        checked_nonzero_rows > 0,
        "the fixture crosses a nonzero lighting schedule row"
    );
}

#[test]
fn replaced_spec_equipment_readded_as_trait_object_relocates_its_schedule() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut live = Dwelling::from_config(config.clone()).expect("replacement dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut live, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Live Lighting", 1234.5))
            .expect("original power-scheduled lighting joins");
    }
    continuous
        .add_equipment_spec(live_power_load_spec("Replacement Lighting", 2000.5))
        .expect("continuous twin adds the replacement load as well");

    let evicted = live
        .replace_equipment_spec(
            "Live Lighting",
            live_power_load_spec("Replacement Lighting", 2000.5),
        )
        .expect("the replacement reuses the evicted derived slot");
    live.add_equipment(evicted)
        .expect("the returned original load rejoins under its own name");

    let power = |dwelling: &Dwelling, name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the power-scheduled lighting reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        live.step().expect("relocated dwelling steps");
        continuous.step().expect("continuous dwelling steps");
        for name in ["Live Lighting", "Replacement Lighting"] {
            let expected = power(&continuous, name);
            if expected > 0.0 {
                checked_nonzero_rows += 1;
            }
            assert_eq!(
                power(&live, name).to_bits(),
                expected.to_bits(),
                "{name} keeps its own resolved power at step {step}"
            );
        }
    }
    assert!(
        checked_nonzero_rows > 0,
        "the fixture crosses nonzero lighting schedule rows"
    );
}

#[test]
fn shared_power_schedule_survives_when_an_earlier_removed_load_rejoins() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut live = Dwelling::from_config(config.clone()).expect("replacement dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut live, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Shared Lighting A", 1234.5))
            .expect("the first power-scheduled lighting load joins");
    }

    let schedule_column = |dwelling: &Dwelling, name: &str| match dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .and_then(|eq| eq.expected_mean_power_w())
    {
        Some(hares_equipment::ExpectedMeanPower::ScheduleColumn { col_idx, .. }) => col_idx,
        other => panic!("{name} must publish its schedule column, got {other:?}"),
    };
    for dwelling in [&mut live, &mut continuous] {
        let shared_idx = schedule_column(dwelling, "Shared Lighting A");
        let mut second = live_power_load_spec("Shared Lighting B", 1234.5);
        second.parameters.extend([
            ("power_schedule_source".to_string(), json!("column")),
            ("power_schedule_col".to_string(), json!(shared_idx)),
        ]);
        dwelling
            .add_equipment_spec(second)
            .expect("a second load joins against the same derived schedule column");
    }
    assert_eq!(
        schedule_column(&live, "Shared Lighting A"),
        schedule_column(&live, "Shared Lighting B"),
        "the fixture must share one derived schedule column"
    );

    let removed_a = live
        .remove_equipment("Shared Lighting A")
        .expect("the first shared-schedule load is removed");
    let removed_b = live
        .remove_equipment("Shared Lighting B")
        .expect("the last live shared-schedule referrer is removed");
    drop(removed_b);
    live.add_equipment(removed_a)
        .expect("the earlier removed load rejoins with its schedule ownership");

    let power = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Shared Lighting A")
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the returned lighting reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        live.step().expect("returned shared-schedule load steps");
        continuous.step().expect("continuous dwelling steps");
        let expected = power(&continuous);
        if expected > 0.0 {
            checked_nonzero_rows += 1;
        }
        assert_eq!(
            power(&live).to_bits(),
            expected.to_bits(),
            "the returned load keeps its shared schedule at step {step}"
        );
    }
    assert!(
        checked_nonzero_rows > 0,
        "the fixture crosses a nonzero lighting schedule row"
    );
}

fn scheduled_load_on_column(
    name: &str,
    shared_idx: usize,
    env: &hares_types::EnvironmentState,
) -> hares_equipment::scheduled_load::ScheduledLoad {
    let mut raw = std::collections::HashMap::new();
    raw.insert("power_schedule_source".to_string(), "column".into());
    raw.insert("power_schedule_col".to_string(), (shared_idx as f64).into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config =
        hares_equipment::EquipmentConfig::raw(name.to_string(), "ScheduledLoad".to_string(), raw);
    let mut equipment = hares_equipment::scheduled_load::ScheduledLoad::new(
        config.clone(),
        hares_types::EndUse::LIGHTING,
        "Lighting",
    );
    hares_equipment::Equipment::init(&mut equipment, &config, env)
        .expect("the trait-object load initializes against the shared column");
    equipment
}

#[test]
fn removing_a_spec_load_preserves_a_trait_object_survivor_on_its_schedule_column() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut live = Dwelling::from_config(config.clone()).expect("live dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut live, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Shared Lighting", 1234.5))
            .expect("the spec-backed lighting load joins");
    }

    let shared_idx = match live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Shared Lighting")
        .and_then(|eq| eq.expected_mean_power_w())
    {
        Some(hares_equipment::ExpectedMeanPower::ScheduleColumn { col_idx, .. }) => col_idx,
        other => panic!("the spec load must publish its schedule column, got {other:?}"),
    };
    for dwelling in [&mut live, &mut continuous] {
        let equipment = scheduled_load_on_column(
            "Trait Object Survivor",
            shared_idx,
            &dwelling.latest_env().clone(),
        );
        dwelling
            .add_equipment(Box::new(equipment))
            .expect("the trait-object survivor joins without a retained spec");
    }

    let removed = live
        .remove_equipment("Shared Lighting")
        .expect("the spec-backed owner is removed");
    drop(removed);

    let survivor_power = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Trait Object Survivor")
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the trait-object survivor reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        live.step().expect("the surviving trait-object load steps");
        continuous.step().expect("the continuous twin steps");
        let expected = survivor_power(&continuous);
        if expected > 0.0 {
            checked_nonzero_rows += 1;
        }
        assert_eq!(
            survivor_power(&live).to_bits(),
            expected.to_bits(),
            "removing another load must not zero the survivor's shared schedule at step {step}"
        );
    }
    assert!(
        checked_nonzero_rows > 0,
        "the fixture crosses nonzero lighting schedule rows"
    );
}

#[test]
fn replacing_a_spec_load_with_a_trait_object_preserves_the_shared_schedule() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut live = Dwelling::from_config(config.clone()).expect("live dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut live, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Shared Lighting", 1234.5))
            .expect("the spec-backed lighting load joins");
    }
    let shared_idx = match live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Shared Lighting")
        .and_then(|eq| eq.expected_mean_power_w())
    {
        Some(hares_equipment::ExpectedMeanPower::ScheduleColumn { col_idx, .. }) => col_idx,
        other => panic!("the spec load must publish its schedule column, got {other:?}"),
    };
    let replacement =
        scheduled_load_on_column("Trait Replacement", shared_idx, &live.latest_env().clone());
    let evicted = live
        .replace_equipment("Shared Lighting", Box::new(replacement))
        .expect("the trait-object replacement takes the spec load's slot");
    drop(evicted);

    let power = |dwelling: &Dwelling, name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the compared load reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        live.step().expect("the trait-object replacement steps");
        continuous.step().expect("the continuous spec load steps");
        let expected = power(&continuous, "Shared Lighting");
        if expected > 0.0 {
            checked_nonzero_rows += 1;
        }
        assert_eq!(
            power(&live, "Trait Replacement").to_bits(),
            expected.to_bits(),
            "the replacement must retain the target's shared schedule at step {step}"
        );
    }
    assert!(checked_nonzero_rows > 0, "the fixture crosses nonzero rows");
}

#[test]
fn removed_spec_equipment_readded_through_replace_equipment_restores_power_schedule() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(6);
    let mut live = Dwelling::from_config(config.clone()).expect("replacement dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    for dwelling in [&mut live, &mut continuous] {
        dwelling
            .add_equipment_spec(live_power_load_spec("Live Lighting", 1234.5))
            .expect("live power-scheduled lighting joins");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Electric Baseboard",
                "Swap Target",
            ))
            .expect("swap target joins");
    }

    let removed = live
        .remove_equipment("Live Lighting")
        .expect("the live power load is removed");
    live.replace_equipment("Swap Target", removed)
        .expect("the returned load rejoins through replace_equipment");

    let power = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Live Lighting")
            .and_then(|eq| eq.telemetry().get(tk::ELECTRIC_KW))
            .expect("the live lighting reports electric power")
    };
    let mut checked_nonzero_rows = 0usize;
    for step in 0..24 {
        live.step().expect("replacement dwelling steps");
        continuous.step().expect("continuous dwelling steps");
        let expected = power(&continuous);
        if expected > 0.0 {
            checked_nonzero_rows += 1;
        }
        assert_eq!(
            power(&live).to_bits(),
            expected.to_bits(),
            "replace_equipment re-registration preserves the lighting draw at step {step}"
        );
    }
    assert!(
        checked_nonzero_rows > 0,
        "the fixture crosses a nonzero lighting schedule row"
    );
}

#[test]
fn replaced_water_heater_readded_as_trait_object_relocates_its_draw_columns() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(1);
    let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling builds");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling builds");
    let baseline_columns = dwelling.environment.schedule().columns.len();
    let water_heater_spec = |instance: &str, avg_draw_l_per_day: f64| {
        let mut spec = common::sample_equipment_spec(
            "Electric Resistance Water Heater",
            instance,
            json!({
                "loop_id": null,
                "avg_water_draw_l_per_day": avg_draw_l_per_day,
                "setpoint_c": 51.0,
            }),
        );
        spec.parameters
            .insert("fraction_dhw_load_served".into(), json!(1.0));
        spec
    };

    dwelling
        .add_equipment_spec(water_heater_spec("Live Water Heater", 150.0))
        .expect("the original water heater joins");
    continuous
        .add_equipment_spec(water_heater_spec("Replacement Water Heater", 300.0))
        .expect("continuous twin adds the replacement water heater");
    continuous
        .add_equipment_spec(water_heater_spec("Live Water Heater", 150.0))
        .expect("continuous twin adds the original water heater");
    let evicted = dwelling
        .replace_equipment_spec(
            "Live Water Heater",
            water_heater_spec("Replacement Water Heater", 300.0),
        )
        .expect("the replacement reuses the evicted water heater's columns");
    assert_eq!(
        dwelling.environment.schedule().columns.len(),
        baseline_columns + 2,
        "the replacement reuses both derived water-heater columns"
    );
    dwelling
        .add_equipment(evicted)
        .expect("the returned original water heater rejoins");

    let schedule = dwelling.environment.schedule();
    assert_eq!(
        schedule.columns.len(),
        baseline_columns + 4,
        "the returning water heater relocates its two detached columns"
    );
    let names = &schedule.column_names;
    let draw_columns = names
        .iter()
        .filter(|name| name.starts_with("hot_water_draw_kg_s_electric_resistance_water_heater"))
        .count();
    assert!(
        draw_columns >= 2,
        "both the replacement and the returning original retain draw columns"
    );
    let draw = |dwelling: &Dwelling, name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .map(|eq| {
                (
                    eq.telemetry()
                        .get(tk::DRAW_FLOW_RATE_KG_S)
                        .expect("water heater reports draw flow rate"),
                    eq.telemetry()
                        .get(tk::TANK_AVG_TEMP_C)
                        .expect("water heater reports tank temperature"),
                )
            })
            .expect("the water heater reports draw and tank temperature")
    };
    for step in 0..4 {
        dwelling.step().expect("relocated water heaters step");
        continuous.step().expect("continuous water heaters step");
        for name in ["Live Water Heater", "Replacement Water Heater"] {
            let (draw_after, temp_after) = draw(&dwelling, name);
            let (draw_expected, temp_expected) = draw(&continuous, name);
            assert_eq!(
                draw_after.to_bits(),
                draw_expected.to_bits(),
                "{name} keeps its own scheduled draw at step {step}"
            );
            assert_eq!(
                temp_after.to_bits(),
                temp_expected.to_bits(),
                "{name} keeps its tank temperature at step {step}"
            );
        }
    }
}

#[test]
fn detached_hvac_setpoint_schedule_relocates_and_drives_the_returned_unit() {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(1);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let schedule_len = dwelling.environment.schedule().len();
    dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(24.5, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the cooler has a dedicated setpoint column");
    let spec = common::live_matrix_spec("GSHP Cooler", "Detached GSHP Cooler");
    dwelling
        .add_equipment_spec(spec)
        .expect("the spec-backed cooler joins");
    let installed_idx = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Detached GSHP Cooler")
        .expect("the cooler is live")
        .schedule_column_indices();
    assert_eq!(installed_idx.len(), 1);
    let detached_idx = installed_idx[0];
    let detached_name = dwelling.environment.schedule().column_names[detached_idx].clone();

    let evicted = dwelling
        .replace_equipment_spec(
            "Detached GSHP Cooler",
            live_power_load_spec("Replacement Lighting", 2_000.5),
        )
        .expect("the replacement reuses the cooler's detached slot");
    let replacement = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Replacement Lighting")
        .expect("the replacement load is live");
    match replacement.expected_mean_power_w() {
        Some(hares_equipment::ExpectedMeanPower::ScheduleColumn { col_idx, .. }) => {
            assert_eq!(
                col_idx, detached_idx,
                "the replacement occupies the original setpoint slot"
            );
        }
        other => panic!("the replacement load must use its schedule column, got {other:?}"),
    }

    dwelling
        .add_equipment(evicted)
        .expect("the returned cooler rejoins at a relocated setpoint slot");
    let relocated_idx = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Detached GSHP Cooler")
        .expect("the returned cooler is live")
        .schedule_column_indices();
    assert_eq!(relocated_idx.len(), 1);
    assert_ne!(relocated_idx[0], detached_idx);
    assert_eq!(
        dwelling.environment.schedule().column_names[relocated_idx[0]],
        detached_name
    );

    dwelling.step().expect("the relocated cooler steps");
    let setpoints = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Detached GSHP Cooler")
        .expect("the stepped cooler is live")
        .thermostat_setpoint_state()
        .expect("the cooler reports its setpoint state");
    assert_eq!(
        setpoints.scheduled_cooling_c,
        Some(24.5),
        "the returned cooler reads its restored schedule rather than the replacement's slot"
    );
}

#[test]
fn live_water_heater_add_remove_cycles_release_derived_schedule_slots() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    let baseline = dwelling.environment.schedule().columns.len();
    for cycle in 0..3 {
        let instance = format!("Cycle Water Heater {cycle}");
        let mut addition = common::sample_equipment_spec(
            "Electric Resistance Water Heater",
            &instance,
            json!({
                "loop_id": null,
                "avg_water_draw_l_per_day": 150.0,
                "setpoint_c": 51.0
            }),
        );
        addition
            .parameters
            .insert("fraction_dhw_load_served".into(), json!(1.0));
        dwelling
            .add_equipment_spec(addition)
            .expect("cycle water heater joins");
        assert_eq!(
            dwelling.environment.schedule().columns.len(),
            baseline + 2,
            "cycle {cycle} adds its draw and appliance columns"
        );
        dwelling
            .remove_equipment(&instance)
            .expect("cycle water heater is removed");
        assert_eq!(
            dwelling.environment.schedule().columns.len(),
            baseline,
            "cycle {cycle} releases both derived slots"
        );
    }
}

#[test]
fn water_heater_addition_reapportions_shared_appliance_draws() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    assert_eq!(
        dwelling
            .equipment()
            .iter()
            .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::WATER_HEATING)
            .count(),
        6,
        "the shared-appliance fixture starts with six water heaters"
    );
    let schedule = dwelling.environment.schedule();
    let original_names = schedule.column_names.clone();
    let original_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw")
                && name.contains("electric_resistance_water_heater")
        })
        .expect("the original water heater has an appliance draw column");
    let original = schedule.columns[original_idx].clone();
    let washer_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_clothes_washer")
        .expect("the schedule carries the hot-water clothes-washer shape");
    let dishwasher_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_dishwasher")
        .expect("the schedule carries the hot-water dishwasher shape");
    let washer_shape = schedule.columns[washer_idx].clone();
    let dishwasher_shape = schedule.columns[dishwasher_idx].clone();

    let mut addition = common::sample_equipment_spec(
        "Electric Resistance Water Heater",
        "Seventh Water Heater",
        json!({
            "loop_id": null,
            "avg_water_draw_l_per_day": 150.0,
            "setpoint_c": 51.666666666666664
        }),
    );
    addition
        .parameters
        .insert("fraction_dhw_load_served".into(), json!(0.0));
    dwelling
        .add_equipment_spec(addition)
        .expect("a seventh water heater joins the shared-appliance home");

    let schedule = dwelling.environment.schedule();
    let mut checked_shared_washer_rows = 0usize;
    let mut checked_in_unit_dishwasher_rows = 0usize;
    for (row, (before, after)) in original
        .iter()
        .zip(schedule.columns[original_idx].iter())
        .enumerate()
    {
        let washer_raw = washer_shape.get(row);
        let dishwasher_raw = dishwasher_shape.get(row);
        if washer_raw == 0.0 && dishwasher_raw == 0.0 {
            assert_eq!(after.to_bits(), 0.0_f64.to_bits(), "zero row stays zero");
        } else if washer_raw == 0.0 {
            // The dishwasher is an in-unit appliance, so its share follows this
            // heater's fraction and does not move with the heater population.
            assert!(
                (after - before).abs() <= 1e-15 * before.abs().max(1e-15),
                "the in-unit dishwasher contribution must not scale with the water-heater \
                 population at row {row}: before={before}, after={after}"
            );
            checked_in_unit_dishwasher_rows += 1;
        } else if dishwasher_raw == 0.0 {
            // A shared-distribution appliance splits evenly across the water
            // heaters, so its component moves from 1/6 to 1/7.
            let expected = before * (6.0 / 7.0);
            assert!(
                (after - expected).abs() <= 1e-15 * expected.abs().max(1e-15),
                "the shared clothes-washer component must move from 1/6 to 1/7 at row {row}: \
                 before={before}, after={after}, expected={expected}"
            );
            checked_shared_washer_rows += 1;
        }
    }
    assert!(
        checked_shared_washer_rows > 0 && checked_in_unit_dishwasher_rows > 0,
        "the fixture exercises both mixed appliance components: shared rows={checked_shared_washer_rows},          in-unit rows={checked_in_unit_dishwasher_rows}"
    );

    let candidate_idx = schedule
        .column_names
        .iter()
        .enumerate()
        .find(|(idx, name)| {
            !original_names.contains(name)
                && name.contains("appliance_hot_water_draw")
                && name.contains("electric_resistance_water_heater")
                && *idx != original_idx
        })
        .map(|(idx, _)| idx)
        .expect("the added water heater receives its own appliance draw column");
    let candidate_column = &schedule.columns[candidate_idx];
    let survivor_column = &schedule.columns[original_idx];
    for row in 0..original.len() {
        let after = candidate_column.get(row);
        let washer_raw = washer_shape.get(row);
        if washer_raw == 0.0 {
            assert_eq!(
                after.to_bits(),
                0.0_f64.to_bits(),
                "the seventh heater has zero in-unit dishwasher share at row {row}"
            );
        } else if dishwasher_shape.get(row) == 0.0 {
            let expected = original.get(row) * (6.0 / 7.0);
            let tolerance = 1e-15 * expected.abs().max(1e-15);
            assert!(
                (after - expected).abs() <= tolerance,
                "the seventh heater draws the shared clothes-washer share (1/7) at row {row}: \
                 after={after}, expected={expected}"
            );
            assert_eq!(
                after.to_bits(),
                survivor_column.get(row).to_bits(),
                "both seventh and surviving heaters carry the same 1/7 shared component at row {row}"
            );
        }
    }
}

#[test]
fn water_heater_replacement_with_non_water_heater_reapportions_survivors() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Water Heater")
        .expect("the fixture carries a gas water heater")
        .descriptor()
        .name
        .clone();
    let schedule = dwelling.environment.schedule();
    let original_names = schedule.column_names.clone();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("the surviving heat-pump water heater has an appliance draw column");
    let survivor_before = schedule.columns[survivor_idx].clone();
    let washer_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_clothes_washer")
        .expect("the schedule carries the hot-water clothes-washer shape");
    let dishwasher_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_dishwasher")
        .expect("the schedule carries the hot-water dishwasher shape");
    let washer_shape = schedule.columns[washer_idx].clone();
    let dishwasher_shape = schedule.columns[dishwasher_idx].clone();

    let replacement = common::live_matrix_spec("Electric Baseboard", "Replacement Baseboard");
    dwelling
        .replace_equipment_spec(&target, replacement)
        .expect("a non-water-heater replacement evicts the gas water heater");

    let schedule = dwelling.environment.schedule();
    assert_eq!(
        schedule.columns.len(),
        original_names.len(),
        "the replacement does not append a water-heater draw column"
    );
    assert!(
        schedule
            .column_names
            .iter()
            .all(|name| name.is_empty() || original_names.contains(name)),
        "the replacement introduces no new water-heater draw column name"
    );
    let retired_gas_draw = original_names
        .iter()
        .find(|name| name.contains("hot_water_draw") && name.contains("gas_water_heater"))
        .expect("the evicted gas water heater had a derived draw column");
    assert!(
        !schedule.column_index.contains_key(retired_gas_draw),
        "the evicted gas water heater's derived column is retired from the name index"
    );
    let mut checked_shared_washer_rows = 0usize;
    let mut checked_in_unit_dishwasher_rows = 0usize;
    for (row, (before, after)) in survivor_before
        .iter()
        .zip(schedule.columns[survivor_idx].iter())
        .enumerate()
    {
        let washer_raw = washer_shape.get(row);
        let dishwasher_raw = dishwasher_shape.get(row);
        if washer_raw == 0.0 && dishwasher_raw == 0.0 {
            assert_eq!(after.to_bits(), 0.0_f64.to_bits(), "zero row stays zero");
        } else if washer_raw == 0.0 {
            assert!(
                (after - before).abs() <= 1e-15 * before.abs().max(1e-15),
                "the in-unit dishwasher contribution must not scale when a water heater leaves \
                 at row {row}: before={before}, after={after}"
            );
            checked_in_unit_dishwasher_rows += 1;
        } else if dishwasher_raw == 0.0 {
            let expected = before * (6.0 / 5.0);
            assert!(
                (after - expected).abs() <= 1e-15 * expected.abs().max(1e-15),
                "the shared clothes-washer component must move from 1/6 to 1/5 at row {row}: \
                 before={before}, after={after}, expected={expected}"
            );
            checked_shared_washer_rows += 1;
        }
    }
    assert!(
        checked_shared_washer_rows > 0 && checked_in_unit_dishwasher_rows > 0,
        "the removal direction exercises both mixed appliance components"
    );
}

#[test]
fn trait_object_water_heater_replacement_reapportions_survivors() {
    let (_dir, config) = shared_appliance_config();
    let mut live = Dwelling::from_config(config.clone()).expect("replacement dwelling builds");
    let mut expected = Dwelling::from_config(config).expect("remove/add dwelling builds");
    let target = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Water Heater")
        .expect("the fixture carries a gas water heater")
        .descriptor()
        .name
        .clone();
    let survivor_idx = live
        .environment
        .schedule()
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("the surviving heat-pump water heater has an appliance draw column");
    let before = live.environment.schedule().columns[survivor_idx].clone();
    let baseboard = common::live_matrix_spec("Electric Baseboard", "Replacement Baseboard");

    live.add_equipment_spec(baseboard.clone())
        .expect("the trait-object replacement is constructed through the spec entrance");
    let replacement = live
        .remove_equipment("Replacement Baseboard")
        .expect("the initialized baseboard is available for generic replacement");
    live.replace_equipment(&target, replacement)
        .expect("generic replacement evicts the spec-backed water heater");

    expected
        .remove_equipment(&target)
        .expect("the equivalent removal evicts the water heater");
    expected
        .add_equipment_spec(baseboard)
        .expect("the equivalent baseboard addition succeeds");

    let after = &live.environment.schedule().columns[survivor_idx];
    let correct = &expected.environment.schedule().columns[survivor_idx];
    assert_ne!(
        before, *correct,
        "the fixture requires a changed shared-appliance apportionment"
    );
    for (row, (actual, expected)) in after.iter().zip(correct.iter()).enumerate() {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "generic replacement matches remove/add apportionment at row {row}"
        );
    }
}

#[test]
fn wet_appliance_removal_and_addition_reconcile_shared_water_draw() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    let schedule = dwelling.environment.schedule();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("a surviving water heater has an appliance draw column");
    let survivor_before = schedule.columns[survivor_idx].clone();
    let washer_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_clothes_washer")
        .expect("the washer shape is present");
    let dishwasher_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_dishwasher")
        .expect("the dishwasher shape is present");
    let washer_shape = schedule.columns[washer_idx].clone();
    let dishwasher_shape = schedule.columns[dishwasher_idx].clone();

    dwelling
        .replace_equipment_spec(
            "Clothes Washer",
            common::live_matrix_spec("Electric Baseboard", "Replacement Baseboard"),
        )
        .expect("a non-appliance replacement evicts the clothes washer");

    let survivor_after = &dwelling.environment.schedule().columns[survivor_idx];
    let mut removed_draw_rows = 0usize;
    let mut preserved_dishwasher_rows = 0usize;
    for row in 0..survivor_before.len() {
        let before = survivor_before.get(row);
        let after = survivor_after.get(row);
        let washer = washer_shape.get(row);
        let dishwasher = dishwasher_shape.get(row);
        if washer > 0.0 && dishwasher == 0.0 {
            assert!(before > 0.0, "the fixture starts with shared washer draw");
            assert_eq!(
                after.to_bits(),
                0.0_f64.to_bits(),
                "evicting the washer removes its draw at row {row}: before={before}, after={after}"
            );
            removed_draw_rows += 1;
        } else if washer == 0.0 && dishwasher > 0.0 {
            assert_eq!(
                after.to_bits(),
                before.to_bits(),
                "the surviving in-unit dishwasher draw is unchanged at row {row}"
            );
            preserved_dishwasher_rows += 1;
        }
    }
    assert!(
        removed_draw_rows > 0 && preserved_dishwasher_rows > 0,
        "the fixture separates removed washer draw from surviving dishwasher draw"
    );

    dwelling
        .replace_equipment_spec(
            "Dishwasher",
            common::live_matrix_spec("Electric Baseboard", "Second Replacement Baseboard"),
        )
        .expect("a second non-appliance replacement evicts the dishwasher");
    let survivor_after = &dwelling.environment.schedule().columns[survivor_idx];
    for row in 0..survivor_after.len() {
        assert_eq!(
            survivor_after.get(row).to_bits(),
            0.0_f64.to_bits(),
            "removing the last wet appliance clears the surviving heater's draw at row {row}"
        );
    }

    dwelling
        .add_equipment_spec(shared_washer_spec())
        .expect("a shared washer can join after its predecessor was removed");
    let survivor_after = &dwelling.environment.schedule().columns[survivor_idx];
    assert!(
        (0..survivor_after.len()).any(|row| {
            washer_shape.get(row) > 0.0
                && dishwasher_shape.get(row) == 0.0
                && survivor_after.get(row) > 0.0
        }),
        "adding the shared washer back restores a positive draw on the surviving heater"
    );
}

#[test]
fn trait_object_water_heater_roster_changes_reapportion_shared_draws() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("shared-appliance dwelling builds");
    dwelling
        .step()
        .expect("the baseline step starts the live roster");
    let schedule = dwelling.environment.schedule();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("the assembled water heater has an appliance draw column");
    let before = schedule.columns[survivor_idx].clone();
    let washer_shape = schedule.columns[schedule.column_index["hot_water_clothes_washer"]].clone();
    let dishwasher_shape = schedule.columns[schedule.column_index["hot_water_dishwasher"]].clone();
    let previous_water_heaters = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
        .count();

    let trait_water_heater = |name: &str, env: &hares_types::EnvironmentState| {
        let spec = common::live_matrix_spec("Electric Resistance Water Heater", name);
        let config = spec
            .typed_config
            .expect("the water-heater sample carries a typed config");
        let mut equipment =
            hares_equipment::water_heater::resistance::ResistanceWH::new(config.clone());
        hares_equipment::Equipment::init(&mut equipment, &config, env)
            .expect("the trait-object water heater initializes");
        equipment
    };
    let equipment = trait_water_heater("Trait Object Water Heater", &dwelling.latest_env().clone());
    dwelling
        .add_equipment(Box::new(equipment))
        .expect("a specless water heater joins through the trait-object entrance");

    let assert_shared_draw = |actual: &hares_input::ScheduleColumn, scale: f64, operation: &str| {
        let mut checked_rows = 0usize;
        for row in 0..before.len() {
            let previous = before.get(row);
            if previous > 0.0 && washer_shape.get(row) > 0.0 && dishwasher_shape.get(row) == 0.0 {
                let expected = previous * scale;
                let actual = actual.get(row);
                assert!(
                    (actual - expected).abs() <= expected.abs().max(1.0) * 1e-12,
                    "{operation} at row {row}: before={previous}, expected={expected}, \
                         actual={actual}"
                );
                checked_rows += 1;
            }
        }
        assert!(checked_rows > 0, "the fixture has shared appliance draw");
    };
    let expected_scale = previous_water_heaters as f64 / (previous_water_heaters + 1) as f64;
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        expected_scale,
        "adding a trait-object heater reapportions the surviving shared draw",
    );

    dwelling
        .remove_equipment("Trait Object Water Heater")
        .expect("the specless water heater leaves again");
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        1.0,
        "removing the trait-object heater restores the prior apportionment",
    );

    let replacement = trait_water_heater(
        "Trait Replacement Water Heater",
        &dwelling.latest_env().clone(),
    );
    dwelling
        .replace_equipment("Gas Water Heater", Box::new(replacement))
        .expect("a specless replacement takes a spec-backed heater's slot");
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        1.0,
        "a spec-backed to trait-object replacement preserves the population",
    );

    let replacement = trait_water_heater(
        "Trait Water Heater For Non-Water Slot",
        &dwelling.latest_env().clone(),
    );
    dwelling
        .replace_equipment("Cooking Range", Box::new(replacement))
        .expect("a specless water heater takes a non-water slot");
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        expected_scale,
        "a trait-object water heater replacing non-water equipment grows the population",
    );
}

#[test]
fn trait_object_wet_appliance_roster_changes_reconcile_shared_draws() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling =
        Dwelling::from_config(config.clone()).expect("shared-appliance dwelling builds");
    dwelling
        .step()
        .expect("the baseline step starts the live roster");
    let survivor_idx = dwelling
        .environment
        .schedule()
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("a surviving water heater has an appliance draw column");
    let before = dwelling.environment.schedule().columns[survivor_idx].clone();
    let washer_shape = dwelling.environment.schedule().columns
        [dwelling.environment.schedule().column_index["hot_water_clothes_washer"]]
        .clone();
    let dishwasher_shape = dwelling.environment.schedule().columns
        [dwelling.environment.schedule().column_index["hot_water_dishwasher"]]
        .clone();

    let mut donor = Dwelling::from_config(config).expect("donor dwelling builds");
    let mut spec = shared_washer_spec();
    spec.instance_name = Some("Trait Object Washer".to_string());
    spec.parameters
        .insert("daily_hot_water_m3".to_string(), json!(0.08));
    donor
        .add_equipment_spec(spec)
        .expect("the donor's initialized wet appliance joins");
    let mut appliance = donor
        .remove_equipment("Trait Object Washer")
        .expect("the donor's wet appliance leaves with its schedule attachment");
    appliance
        .as_detached_equipment_mut()
        .expect("the donor returns a detached wrapper")
        .take_attachment();
    dwelling
        .replace_equipment("Clothes Washer", appliance)
        .expect("a specless wet appliance replaces the spec-backed washer");

    let assert_shared_draw = |actual: &hares_input::ScheduleColumn, scale: f64, operation: &str| {
        let mut checked_rows = 0usize;
        for row in 0..before.len() {
            let previous = before.get(row);
            if previous > 0.0 && washer_shape.get(row) > 0.0 && dishwasher_shape.get(row) == 0.0 {
                let expected = previous * scale;
                let actual = actual.get(row);
                assert!(
                    (actual - expected).abs() <= expected.abs().max(1.0) * 1e-12,
                    "{operation} at row {row}: before={previous}, expected={expected}, \
                     actual={actual}"
                );
                checked_rows += 1;
            }
        }
        assert!(checked_rows > 0, "the fixture has shared appliance draw");
    };
    // The HPXML fixture's original washer resolves to 0.0133417474 m³/day;
    // the donor's custom 0.08 m³/day must be used instead of blueprint defaults.
    let expected_scale = 0.08 / 0.013_341_747_409_386_258;
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        expected_scale,
        "replacing a spec-backed washer with a specless washer preserves the shared draw",
    );

    let appliance = dwelling
        .remove_equipment("Trait Object Washer")
        .expect("the specless wet appliance leaves again");
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        0.0,
        "removing a specless wet appliance removes its shared draw",
    );

    dwelling
        .add_equipment(appliance)
        .expect("the specless wet appliance rejoins through the trait-object entrance");
    assert_shared_draw(
        &dwelling.environment.schedule().columns[survivor_idx],
        expected_scale,
        "re-adding a specless wet appliance restores its shared draw",
    );
}

#[test]
fn wet_appliance_replacement_uses_the_candidate_shared_water_draw() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling =
        Dwelling::from_config(config.clone()).expect("shared-appliance dwelling builds");
    let schedule = dwelling.environment.schedule();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("a surviving water heater has an appliance draw column");
    let survivor_before = schedule.columns[survivor_idx].clone();
    let survivor_name = schedule.column_names[survivor_idx].clone();
    let washer_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_clothes_washer")
        .expect("the washer shape is present");
    let dishwasher_idx = schedule
        .column_names
        .iter()
        .position(|name| name == "hot_water_dishwasher")
        .expect("the dishwasher shape is present");
    let washer_shape = schedule.columns[washer_idx].clone();
    let dishwasher_shape = schedule.columns[dishwasher_idx].clone();

    let replacement = shared_washer_spec();
    dwelling
        .replace_equipment_spec("Clothes Washer", replacement.clone())
        .expect("an in-kind shared-appliance replacement succeeds");
    let mut builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builder");
    builder
        .remove_equipment("Clothes Washer")
        .expect("blueprint removes the original washer");
    builder
        .add_equipment_spec(replacement)
        .expect("blueprint accepts the replacement washer");
    let built = builder.build().expect("blueprint replacement builds");
    let built_idx = built
        .environment
        .schedule()
        .column_names
        .iter()
        .position(|name| *name == survivor_name)
        .expect("blueprint carries the same surviving heater column");
    let built_survivor = &built.environment.schedule().columns[built_idx];

    let survivor_after = &dwelling.environment.schedule().columns[survivor_idx];
    let mut checked_replacement_draw_rows = 0usize;
    let mut preserved_dishwasher_rows = 0usize;
    for row in 0..survivor_before.len() {
        let before = survivor_before.get(row);
        let after = survivor_after.get(row);
        let washer = washer_shape.get(row);
        let dishwasher = dishwasher_shape.get(row);
        if washer > 0.0 && dishwasher == 0.0 {
            assert!(before > 0.0, "the fixture starts with shared washer draw");
            assert!(
                after > 0.0,
                "the replacement's positive shared washer volume must reach the surviving \
                 heater at row {row}: before={before}, after={after}"
            );
            assert_eq!(
                after.to_bits(),
                built_survivor.get(row).to_bits(),
                "live and blueprint replacement apportion the candidate volume identically \
                 at row {row}"
            );
            checked_replacement_draw_rows += 1;
        } else if washer == 0.0 && dishwasher > 0.0 {
            assert_eq!(
                after.to_bits(),
                before.to_bits(),
                "the surviving in-unit dishwasher draw is unchanged at row {row}"
            );
            preserved_dishwasher_rows += 1;
        }
    }
    assert!(
        checked_replacement_draw_rows > 0 && preserved_dishwasher_rows > 0,
        "the fixture separates replacement washer draw from surviving dishwasher draw"
    );
}

#[test]
fn live_paired_heat_pump_replacement_matches_blueprint_shared_airflow() {
    let hpxml = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
    let mut config = base_config_with(&hpxml, Duration::hours(1), None);
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 12, 0, 0)
        .unwrap();
    config.settings.overrides = Some(json!({
        "ASHP Cooler": {"setpoint": {"cooling_setpoint_c": 10.0}}
    }));
    let mut live = Dwelling::from_config(config.clone()).expect("live heat-pump home builds");
    let pair_id = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "ASHP Cooler")
        .and_then(|eq| eq.compressor_pair_id())
        .expect("the fixture's cooler names its compressor pair")
        .to_string();
    let mut replacement = common::sample_equipment_spec(
        "ASHP Cooler",
        "ASHP Cooler",
        json!({
            "cooling_capacity_w": 1000.0,
            "fraction_cooling_load_served": 1.0
        }),
    );
    replacement.system_id = Some(pair_id);
    live.replace_equipment_spec("ASHP Cooler", replacement.clone())
        .expect("live paired cooler replacement succeeds");

    let mut builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builder");
    builder
        .remove_equipment("ASHP Cooler")
        .expect("blueprint removes the original cooler");
    builder
        .add_equipment_spec(replacement)
        .expect("blueprint accepts the paired replacement");
    let mut built = builder.build().expect("blueprint heat-pump home builds");
    for dwelling in [&live, &built] {
        assert_eq!(
            dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == "ASHP Cooler")
                .and_then(|eq| eq.hvac_load_fraction()),
            Some(1.0),
            "the replacement must serve its full cooling axis"
        );
    }

    live.step()
        .expect("the live replacement steps at full cooling");
    built
        .step()
        .expect("the blueprint replacement steps at full cooling");
    let fan = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "ASHP Cooler")
            .expect("the replacement cooler remains live")
            .telemetry()
            .get(tk::FAN_KW)
            .expect("the replacement publishes fan power")
    };
    assert!(
        fan(&live) > 0.0 && fan(&built) > 0.0,
        "the low cooling setpoint must exercise non-zero blower power: live={}, blueprint={}",
        fan(&live),
        fan(&built)
    );
    assert_eq!(
        fan(&live).to_bits(),
        fan(&built).to_bits(),
        "live replacement and blueprint assembly share the paired blower's design airflow: \
         live={} W, blueprint={} W",
        fan(&live) * 1000.0,
        fan(&built) * 1000.0
    );
}

#[test]
fn live_furnace_replacements_repair_and_release_central_ac_shared_airflow() {
    let home = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    let mut config = base_config_with(&home.join("building.xml"), Duration::hours(1), None);
    config.schedule = Some(InputSource::Path(home.join("schedule.csv")));
    config.weather = WeatherInput::Path(home.join("weather.epw"));
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 12, 0, 0)
        .unwrap();
    config.settings.overrides = Some(json!({
        "Air Conditioner": {"setpoint": {"cooling_setpoint_c": 10.0}}
    }));
    let mut live = Dwelling::from_config(config.clone()).expect("live furnace/ac home builds");
    let furnace_name = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("fixture carries a gas furnace")
        .descriptor()
        .name
        .clone();
    let distribution_idref = "AirDistributionSystem".to_string();
    let mut replacement = common::sample_equipment_spec(
        "Gas Furnace",
        &furnace_name,
        json!({
            "capacity_w": 60_000.0,
            "fraction_load_served": 1.0
        }),
    );
    replacement.distribution_system_idref = Some(distribution_idref);
    live.replace_equipment_spec(&furnace_name, replacement.clone())
        .expect("live furnace replacement succeeds");

    let mut builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("blueprint builder");
    builder
        .remove_equipment(&furnace_name)
        .expect("blueprint removes the original furnace");
    builder
        .add_equipment_spec(replacement)
        .expect("blueprint accepts the furnace replacement");
    let mut built = builder.build().expect("blueprint furnace/ac home builds");

    live.step()
        .expect("the live replacement steps at full cooling");
    built
        .step()
        .expect("the blueprint replacement steps at full cooling");
    let fan = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
            .expect("the paired central AC remains live")
            .telemetry()
            .get(tk::FAN_KW)
            .expect("the paired central AC publishes fan power")
    };
    assert!(
        fan(&live) > 0.0 && fan(&built) > 0.0,
        "the low cooling setpoint must exercise non-zero paired blower power: live={}, blueprint={}",
        fan(&live),
        fan(&built)
    );
    assert_eq!(
        fan(&live).to_bits(),
        fan(&built).to_bits(),
        "live furnace replacement and blueprint assembly share the paired central AC blower design \
         airflow: live={} W, blueprint={} W",
        fan(&live) * 1000.0,
        fan(&built) * 1000.0
    );

    let paired_airflow = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
        .and_then(|eq| eq.shared_design_airflow_m3_s())
        .expect("the paired AC reports its shared airflow");
    let baseboard = common::live_matrix_spec("Electric Baseboard", "Replacement Baseboard");
    live.replace_equipment_spec(&furnace_name, baseboard.clone())
        .expect("a non-forced-air replacement evicts the furnace");

    let mut unpaired_builder =
        DwellingBlueprintBuilder::from_config(config).expect("unpaired blueprint builder");
    unpaired_builder
        .remove_equipment(&furnace_name)
        .expect("blueprint removes the original furnace");
    unpaired_builder
        .add_equipment_spec(baseboard)
        .expect("blueprint accepts the baseboard");
    let unpaired = unpaired_builder.build().expect("unpaired blueprint builds");
    let unpaired_airflow = unpaired
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
        .and_then(|eq| eq.shared_design_airflow_m3_s())
        .expect("the unpaired AC reports its own airflow");
    assert!(
        paired_airflow > unpaired_airflow,
        "the oversized furnace must raise the shared airflow above the AC's own maximum"
    );
    let released_airflow = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
        .and_then(|eq| eq.shared_design_airflow_m3_s())
        .expect("the surviving AC reports its released airflow");
    assert_eq!(
        released_airflow.to_bits(),
        unpaired_airflow.to_bits(),
        "evicting the furnace reverts the surviving AC to blueprint-unpaired airflow"
    );
}

/// Asserts a failed live add leaves every observable roster, resolver, port,
/// schedule, warning, and checkpoint surface untouched and a subsequent step
/// identical to an untouched twin dwelling.
fn assert_failed_add_is_atomic(
    config: DwellingConfig,
    pre_steps: usize,
    spec: EquipmentSpec,
) -> HaresError {
    let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling builds");
    let mut twin = Dwelling::from_config(config).expect("twin builds");
    for _ in 0..pre_steps {
        dwelling.step().expect("dwelling pre-step");
        twin.step().expect("twin pre-step");
    }
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved_before = dwelling.resolved_model().clone();
    let ports_before = dwelling.ports.clone();
    let identity_before = equipment_identity(&dwelling);
    let schedule_columns_before = dwelling.environment.schedule().column_names.clone();
    let stage_tables_before: Vec<_> = identity_before
        .iter()
        .map(|(name, _)| dwelling.hvac_stage_table(name))
        .collect();

    let err = dwelling
        .add_equipment_spec(spec)
        .expect_err("the invalid live add must be rejected");
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. }),
        "failed add returns RejectedEquipment, got {err:?}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "failed add leaves the checkpointed dwelling bitwise unchanged"
    );
    assert_eq!(
        dwelling.resolved_model(),
        &resolved_before,
        "failed add leaves the resolved model untouched"
    );
    assert_eq!(
        dwelling.ports, ports_before,
        "failed add leaves ports untouched"
    );
    assert_eq!(
        equipment_identity(&dwelling),
        identity_before,
        "failed add leaves the roster and its ids untouched"
    );
    assert_eq!(
        dwelling.environment.schedule().column_names,
        schedule_columns_before,
        "failed add leaves the environment schedule untouched"
    );
    for ((name, _), before) in identity_before.iter().zip(stage_tables_before) {
        assert_eq!(
            dwelling.hvac_stage_table(name),
            before,
            "failed add leaves stage table '{name}' untouched"
        );
    }
    let dwelling_step = dwelling.step().expect("post-failure dwelling step");
    let twin_step = twin.step().expect("twin step");
    assert_eq!(
        dwelling_step, twin_step,
        "the dwelling steps identically to an untouched twin after a rejected add"
    );
    err
}

#[test]
fn failed_live_spec_adds_and_replaces_are_atomically_reverted() {
    let one_hour = || base_config_with(&base_fixture(), Duration::hours(2), None);

    // Duplicate display name.
    {
        let dwelling = Dwelling::from_config(one_hour()).expect("dwelling builds");
        let existing = dwelling.equipment()[0].descriptor().name.clone();
        let err = assert_failed_add_is_atomic(
            one_hour(),
            1,
            common::live_matrix_spec("Electric Baseboard", &existing),
        );
        assert!(
            err.to_string().contains("duplicate equipment name"),
            "duplicate name error names the collision: {err}"
        );
    }

    // Invalid DX configuration: autosize=true beside an absolute stage table.
    {
        let mut spec = common::sample_equipment_spec(
            "Air Conditioner",
            "Invalid DX",
            json!({
                "fraction_load_served": 0.0,
                "stage_capacities_w": [1000.0, 2000.0]
            }),
        );
        spec.parameters
            .insert("autosize_cooling".into(), json!(true));
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("autosize") && err.to_string().contains("stage"),
            "DX resolution error names the conflict: {err}"
        );
    }

    // Nonexistent zone.
    {
        let mut spec = common::live_matrix_spec("Electric Baseboard", "Bad Zone");
        spec.typed_overrides.insert("zone_id".into(), json!(99));
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("zone") || err.to_string().contains("zone_id"),
            "nonexistent zone error names the zone: {err}"
        );
    }

    // Failed init: a gas water heater with its efficiency explicitly unset.
    {
        let spec = common::sample_equipment_spec(
            "Gas Water Heater",
            "Efficiencyless WH",
            json!({
                "loop_id": null,
                "avg_water_draw_l_per_day": 150.0,
                "energy_factor": null
            }),
        );
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("efficiency"),
            "init failure names the missing efficiency: {err}"
        );
    }

    // Failed schedule injection: a power-mapped load with no determinable power.
    {
        let mut spec = common::sample_equipment_spec("Refrigerator", "Powerless Fridge", json!({}));
        spec.parameters.clear();
        spec.typed_overrides.clear();
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("power"),
            "schedule injection failure names the missing power: {err}"
        );
    }

    // Roster planning failure after init: an aggregate heating fraction above 1.
    {
        let mut spec = common::live_matrix_spec("Electric Baseboard", "Over Fraction");
        spec.typed_overrides
            .insert("fraction_load_served".into(), json!(1.0));
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("aggregate declared load fraction"),
            "roster plan failure names the aggregate: {err}"
        );
    }

    // Undeclared non-main electrical sub-bus after step 0.
    {
        let mut spec = common::live_matrix_spec("Electric Baseboard", "Undeclared Bus");
        spec.electrical_bus_id = Some(hares_types::BusId(2));
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("non-main electrical bus"),
            "sub-bus failure names the undeclared bus: {err}"
        );
    }

    // Conflicting fluid type on an existing live loop.
    {
        let dwelling = Dwelling::from_config(one_hour()).expect("dwelling builds");
        let loop_id = dwelling
            .fluid_solver
            .loop_types()
            .keys()
            .map(|id| id.0)
            .find(|&id| id > 0 && id != hares_equipment::DHW_DEMAND_LOOP.0)
            .expect("fixture declares a live supply fluid loop");
        let spec = common::sample_equipment_spec(
            "Gas Boiler",
            "Glycol Conflict",
            json!({
                "fraction_load_served": 0.0,
                "loop_id": loop_id,
                "fluid_type": "Glycol"
            }),
        );
        let err = assert_failed_add_is_atomic(one_hour(), 1, spec);
        assert!(
            err.to_string().contains("conflicting fluid") || err.to_string().contains("fluid type"),
            "fluid conflict error names the conflict: {err}"
        );
    }

    // Replace failures: unknown target, duplicate surviving name, and failed
    // candidate init all leave the dwelling and its original target untouched.
    {
        let config = one_hour();
        let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling");
        let mut twin = Dwelling::from_config(config).expect("twin");
        dwelling.step().expect("pre-step");
        twin.step().expect("twin pre-step");
        let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
        let resolved_before = dwelling.resolved_model().clone();

        let err = match dwelling.replace_equipment_spec(
            "Missing Target",
            common::live_matrix_spec("Electric Baseboard", "Unused"),
        ) {
            Ok(_) => panic!("unknown target must reject"),
            Err(err) => err,
        };
        assert!(
            matches!(err, HaresError::RejectedEquipment { .. })
                && err.to_string().contains("not found"),
            "unknown target is RejectedEquipment naming the target: {err}"
        );
        let target = dwelling.equipment()[0].descriptor().name.clone();
        let surviving = dwelling.equipment()[1].descriptor().name.clone();
        let err = match dwelling.replace_equipment_spec(
            &target,
            common::live_matrix_spec("Electric Baseboard", &surviving),
        ) {
            Ok(_) => panic!("duplicate surviving replacement must reject"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("duplicate equipment name"),
            "duplicate surviving replacement names the collision: {err}"
        );
        let mut bad_zone = common::live_matrix_spec("Electric Baseboard", "Replacement Zone");
        bad_zone.typed_overrides.insert("zone_id".into(), json!(99));
        let err = match dwelling.replace_equipment_spec(&target, bad_zone) {
            Ok(_) => panic!("bad-zone replacement must reject"),
            Err(err) => err,
        };
        assert!(matches!(err, HaresError::RejectedEquipment { .. }));

        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint_before,
            "failed replacements leave the checkpointed dwelling bitwise unchanged"
        );
        assert_eq!(
            dwelling.resolved_model(),
            &resolved_before,
            "failed replacements leave the resolved model untouched"
        );
        assert_eq!(
            dwelling.step().expect("post-failure step"),
            twin.step().expect("twin step"),
            "the dwelling steps identically to an untouched twin after rejected replacements"
        );
    }
}

#[test]
fn live_autosized_hvac_matches_blueprint_capacity_after_warmup_and_stepping() {
    let warmup = hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..Default::default()
    };
    let mut config = base_config_with(&base_fixture(), Duration::hours(6), None);
    config.settings.sim_config.warmup = hares_input::Warmup::Converge(warmup);

    type AutosizeParityCase<'a> = (&'a str, &'a str, &'a [&'a str], EndUse, &'a [&'a str]);
    let cases: &[AutosizeParityCase<'_>] = &[
        (
            "GSHP Heater",
            "Auto GSHP Heater",
            &["autosize_heating"],
            EndUse::HVAC_HEATING,
            &["rated_capacity_w"],
        ),
        (
            "GSHP Cooler",
            "Auto GSHP Cooler",
            &["autosize_cooling"],
            EndUse::HVAC_COOLING,
            &["rated_capacity_w"],
        ),
        (
            "ASHP Heater",
            "Auto ASHP Heater",
            &["autosize_heating", "autosize_backup"],
            EndUse::HVAC_HEATING,
            &["rated_capacity_w", "backup_capacity_w"],
        ),
    ];

    let parameter = |dwelling: &Dwelling, instance: &str, name: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == instance)
            .unwrap_or_else(|| panic!("{instance} must be live"))
            .resolved_parameters()
            .into_iter()
            .find(|param| param.name == name)
            .unwrap_or_else(|| panic!("{instance} must report {name}"))
            .value
    };
    let assert_parity = |live: &Dwelling,
                         blueprint: &Dwelling,
                         class: &str,
                         instance: &str,
                         names: &[&str],
                         phase: &str| {
        for &name in names {
            let actual = parameter(live, instance, name);
            let expected = parameter(blueprint, instance, name);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{class}: {phase} live autosized {name} must match blueprint assembly \
                     bitwise: live={actual}, blueprint={expected}"
            );
        }
    };

    for (class, instance, flags, end_use, parameter_names) in cases {
        let spec = common::autosized_equipment_spec(class, instance, flags);

        let mut builder =
            DwellingBlueprintBuilder::from_config(config.clone()).expect("blueprint builder");
        builder.remove_equipment_by_end_use(std::slice::from_ref(end_use));
        builder
            .add_equipment_spec(spec.clone())
            .expect("blueprint accepts autosized HVAC spec");
        let built = builder.build().expect("blueprint dwelling builds");

        let mut pre_step_live =
            Dwelling::from_config(config.clone()).expect("pre-step live dwelling builds");
        pre_step_live
            .remove_equipment_by_end_use(std::slice::from_ref(end_use))
            .expect("pre-step live clears existing HVAC");
        pre_step_live
            .add_equipment_spec(spec.clone())
            .expect("pre-step live accepts autosized HVAC spec");
        assert_parity(
            &pre_step_live,
            &built,
            class,
            instance,
            parameter_names,
            "pre-step (post-warmup)",
        );

        let mut post_step_live =
            Dwelling::from_config(config.clone()).expect("post-step live dwelling builds");
        post_step_live
            .remove_equipment_by_end_use(std::slice::from_ref(end_use))
            .expect("post-step live clears existing HVAC");
        for _ in 0..8 {
            post_step_live
                .step()
                .expect("live step advances thermal state");
        }
        post_step_live
            .add_equipment_spec(spec)
            .expect("post-step live accepts autosized HVAC spec");
        assert_parity(
            &post_step_live,
            &built,
            class,
            instance,
            parameter_names,
            "post-step",
        );
    }
}

#[test]
fn live_autosized_cooling_matches_blueprint_with_iterative_exterior_skins() {
    let warmup = hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..Default::default()
    };
    let mut config = base_config_with(&base_fixture(), Duration::hours(6), None);
    config.settings.sim_config.warmup = hares_input::Warmup::Converge(warmup);

    type CoolingCase<'a> = (&'a str, &'a str, &'a [&'a str]);
    let cases: &[CoolingCase<'_>] = &[
        ("GSHP Cooler", "Auto GSHP Cooler", &["autosize_cooling"]),
        (
            "Air Conditioner",
            "Auto Air Conditioner",
            &["autosize_cooling"],
        ),
        ("Room AC", "Auto Room AC", &["autosize_cooling"]),
    ];

    let rated_capacity = |dwelling: &Dwelling, instance: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == instance)
            .unwrap_or_else(|| panic!("{instance} must be live"))
            .resolved_parameters()
            .into_iter()
            .find(|parameter| parameter.name == "rated_capacity_w")
            .unwrap_or_else(|| panic!("{instance} must report rated_capacity_w"))
            .value
    };
    let assert_parity =
        |live: &Dwelling, blueprint: &Dwelling, class: &str, instance: &str, phase: &str| {
            let actual = rated_capacity(live, instance);
            let expected = rated_capacity(blueprint, instance);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{class}: {phase} live autosized rated_capacity_w must match blueprint assembly \
             bitwise: live={actual}, blueprint={expected}"
            );
        };

    for (class, instance, flags) in cases {
        let spec = common::autosized_equipment_spec(class, instance, flags);

        let mut builder =
            DwellingBlueprintBuilder::from_config(config.clone()).expect("blueprint builder");
        builder.remove_equipment_by_end_use(std::slice::from_ref(&EndUse::HVAC_COOLING));
        builder
            .add_equipment_spec(spec.clone())
            .expect("blueprint accepts autosized cooling spec");
        let built = builder.build().expect("blueprint dwelling builds");
        assert!(
            built
                .thermal_solver()
                .config()
                .exterior_surfaces
                .iter()
                .any(|surface| surface.rad_frac > 0.0),
            "{class}: fixture must configure at least one iterative exterior skin \
             (rad_frac > 0.0) so the design-day parity test exercises the skin warm start"
        );

        let mut pre_step_live =
            Dwelling::from_config(config.clone()).expect("pre-step live dwelling builds");
        pre_step_live
            .remove_equipment_by_end_use(std::slice::from_ref(&EndUse::HVAC_COOLING))
            .expect("pre-step live clears existing cooling HVAC");
        pre_step_live
            .add_equipment_spec(spec.clone())
            .expect("pre-step live accepts autosized cooling spec");
        assert_parity(
            &pre_step_live,
            &built,
            class,
            instance,
            "pre-step (post-warmup)",
        );

        let mut post_step_live =
            Dwelling::from_config(config.clone()).expect("post-step live dwelling builds");
        post_step_live
            .remove_equipment_by_end_use(std::slice::from_ref(&EndUse::HVAC_COOLING))
            .expect("post-step live clears existing cooling HVAC");
        for _ in 0..8 {
            post_step_live
                .step()
                .expect("live step advances thermal state");
        }
        post_step_live
            .add_equipment_spec(spec)
            .expect("post-step live accepts autosized cooling spec");
        assert_parity(&post_step_live, &built, class, instance, "post-step");
    }
}

#[test]
fn removing_or_trait_replacing_a_furnace_reverts_paired_ac_shared_airflow() {
    let home = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    let mut config = base_config_with(&home.join("building.xml"), Duration::hours(1), None);
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 12, 0, 0)
        .unwrap();

    let ac_airflow = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
            .and_then(|eq| eq.shared_design_airflow_m3_s())
            .expect("the paired AC reports its shared design airflow")
    };

    let baseline = Dwelling::from_config(config.clone()).expect("baseline dwelling builds");
    let furnace_name = baseline
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("fixture carries a gas furnace")
        .descriptor()
        .name
        .clone();
    let paired_airflow = ac_airflow(&baseline);

    let mut unpaired_builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("unpaired builder");
    unpaired_builder
        .remove_equipment(&furnace_name)
        .expect("blueprint removes the furnace");
    let unpaired = unpaired_builder.build().expect("unpaired blueprint builds");
    let expected_airflow = ac_airflow(&unpaired);
    assert!(
        paired_airflow > expected_airflow,
        "fixture furnace/AC pair must raise shared airflow above the AC's own maximum"
    );

    // 1. Direct removal via remove_equipment.
    let mut via_remove = Dwelling::from_config(config.clone()).expect("remove dwelling builds");
    via_remove
        .remove_equipment(&furnace_name)
        .expect("remove_equipment evicts the furnace");
    assert_eq!(
        ac_airflow(&via_remove).to_bits(),
        expected_airflow.to_bits(),
        "remove_equipment must revert surviving AC shared airflow: live={}, blueprint={}",
        ac_airflow(&via_remove),
        expected_airflow
    );

    // 2. End-use removal via remove_equipment_by_end_use.
    let mut via_end_use =
        Dwelling::from_config(config.clone()).expect("end-use remove dwelling builds");
    let removed = via_end_use
        .remove_equipment_by_end_use(&[EndUse::HVAC_HEATING])
        .expect("remove_equipment_by_end_use evicts the furnace");
    assert!(removed >= 1, "at least one heating unit must be removed");
    assert_eq!(
        ac_airflow(&via_end_use).to_bits(),
        expected_airflow.to_bits(),
        "remove_equipment_by_end_use must revert surviving AC shared airflow: live={}, blueprint={}",
        ac_airflow(&via_end_use),
        expected_airflow
    );

    // 3. Trait-object replacement via replace_equipment.
    let mut donor = Dwelling::from_config(config.clone()).expect("donor dwelling builds");
    donor
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Baseboard",
            "Trait Replacement Baseboard",
        ))
        .expect("donor accepts baseboard");
    let baseboard = donor
        .remove_equipment("Trait Replacement Baseboard")
        .expect("donor detaches baseboard");
    let mut via_trait_replace =
        Dwelling::from_config(config).expect("trait-replace dwelling builds");
    via_trait_replace
        .replace_equipment(&furnace_name, baseboard)
        .expect("trait-object replace_equipment replaces the furnace");
    assert_eq!(
        ac_airflow(&via_trait_replace).to_bits(),
        expected_airflow.to_bits(),
        "trait-object replace_equipment must revert surviving AC shared airflow: live={}, blueprint={}",
        ac_airflow(&via_trait_replace),
        expected_airflow
    );
}

#[test]
fn replacing_shared_washer_with_same_named_specless_uses_candidate_volume() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config.clone()).expect("receiver builds");
    let schedule = dwelling.environment.schedule();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("surviving HP water heater draw column");
    let before = schedule.columns[survivor_idx].clone();
    let washer_shape = schedule.columns[schedule.column_index["hot_water_clothes_washer"]].clone();
    let dishwasher_shape = schedule.columns[schedule.column_index["hot_water_dishwasher"]].clone();

    let mut donor = Dwelling::from_config(config).expect("donor builds");
    donor
        .remove_equipment("Clothes Washer")
        .expect("donor removes fixture washer");
    let mut custom_washer = shared_washer_spec();
    custom_washer
        .parameters
        .insert("daily_hot_water_m3".to_string(), json!(0.08));
    donor
        .add_equipment_spec(custom_washer)
        .expect("donor adds custom-volume washer");
    let mut appliance = donor
        .remove_equipment("Clothes Washer")
        .expect("donor returns detached washer");
    appliance
        .as_detached_equipment_mut()
        .expect("donor returns detached wrapper")
        .take_attachment();

    dwelling
        .replace_equipment("Clothes Washer", appliance)
        .expect("same-named specless washer replaces fixture washer");

    let after = &dwelling.environment.schedule().columns[survivor_idx];
    let baseline_daily_m3 = 0.013_341_747_409_386_258;
    let expected_scale = 0.08 / baseline_daily_m3;
    let mut checked = 0usize;
    for row in 0..before.len() {
        if before.get(row) > 0.0 && washer_shape.get(row) > 0.0 && dishwasher_shape.get(row) == 0.0
        {
            let expected = before.get(row) * expected_scale;
            let actual = after.get(row);
            assert!(
                (actual - expected).abs() <= expected.abs().max(1.0) * 1e-12,
                "shared draw must use candidate volume at row {row}: before={}, expected={expected}, actual={actual}",
                before.get(row)
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "fixture has shared washer-only draw rows");
}

#[test]
fn adding_second_shared_clothes_washer_aggregates_hot_water_draw() {
    let (_dir, config) = shared_appliance_config();
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let schedule = dwelling.environment.schedule();
    let survivor_idx = schedule
        .column_names
        .iter()
        .position(|name| {
            name.contains("appliance_hot_water_draw") && name.contains("heat_pump_water_heater")
        })
        .expect("surviving HP water heater draw column");
    let before = schedule.columns[survivor_idx].clone();
    let washer_shape = schedule.columns[schedule.column_index["hot_water_clothes_washer"]].clone();
    let dishwasher_shape = schedule.columns[schedule.column_index["hot_water_dishwasher"]].clone();

    let mut second = shared_washer_spec();
    second.instance_name = Some("Second Washer".to_string());
    second
        .parameters
        .insert("daily_hot_water_m3".to_string(), json!(0.08));
    dwelling
        .add_equipment_spec(second)
        .expect("second clothes washer joins");

    let after = &dwelling.environment.schedule().columns[survivor_idx];
    let baseline_daily_m3 = 0.013_341_747_409_386_258;
    let expected_scale = (baseline_daily_m3 + 0.08) / baseline_daily_m3;
    let mut checked = 0usize;
    for row in 0..before.len() {
        if before.get(row) > 0.0 && washer_shape.get(row) > 0.0 && dishwasher_shape.get(row) == 0.0
        {
            let expected = before.get(row) * expected_scale;
            let actual = after.get(row);
            assert!(
                (actual - expected).abs() <= expected.abs().max(1.0) * 1e-12,
                "second washer volume must aggregate into shared draw at row {row}: before={}, expected={expected}, actual={actual}",
                before.get(row)
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "fixture has shared washer-only draw rows");
}

#[test]
fn mid_run_autosized_water_heater_matches_blueprint_capacity() {
    let mut config = base_config_with(&base_fixture(), Duration::days(3), None);
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 12, 0, 0)
        .unwrap();
    let spec =
        common::autosized_equipment_spec("Gas Water Heater", "Auto WH", &["autosize_water_heater"]);
    let capacity = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Auto WH")
            .expect("Auto WH is live")
            .resolved_parameters()
            .into_iter()
            .find(|param| param.name == "heating_capacity_w")
            .expect("Auto WH reports heating_capacity_w")
            .value
    };

    let mut builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("blueprint builder");
    builder
        .add_equipment_spec(spec.clone())
        .expect("blueprint adds autosized water heater");
    let built = builder.build().expect("blueprint dwelling builds");
    let blueprint_capacity = capacity(&built);

    let mut live = Dwelling::from_config(config).expect("live dwelling builds");
    for _ in 0..100 {
        live.step().expect("step advances mains temperature");
    }
    live.add_equipment_spec(spec)
        .expect("mid-run live add of autosized water heater");
    let live_capacity = capacity(&live);

    assert_eq!(
        live_capacity.to_bits(),
        blueprint_capacity.to_bits(),
        "mid-run autosized water heater capacity must match blueprint assembly bitwise: \
         live={live_capacity}, blueprint={blueprint_capacity}"
    );
}

#[test]
fn detached_paired_unit_reverts_on_removal_and_repairs_on_rejoin() {
    let home = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    let config = base_config_with(&home.join("building.xml"), Duration::hours(1), None);
    let airflow = |dwelling: &Dwelling, class: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == class)
            .and_then(|eq| eq.shared_design_airflow_m3_s())
            .unwrap_or_else(|| panic!("the {class} reports its design airflow"))
    };

    let mut live = Dwelling::from_config(config.clone()).expect("paired dwelling builds");
    let furnace_name = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("fixture carries a gas furnace")
        .descriptor()
        .name
        .clone();
    let ac_name = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Air Conditioner")
        .expect("fixture carries an air conditioner")
        .descriptor()
        .name
        .clone();
    let paired_furnace = airflow(&live, "Gas Furnace");
    let paired_ac = airflow(&live, "Air Conditioner");

    let mut furnace_only_builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("furnace-only builder");
    furnace_only_builder
        .remove_equipment(&ac_name)
        .expect("blueprint removes the AC");
    let furnace_only = furnace_only_builder.build().expect("furnace-only builds");
    let standalone_furnace = airflow(&furnace_only, "Gas Furnace");

    let mut ac_only_builder =
        DwellingBlueprintBuilder::from_config(config).expect("AC-only builder");
    ac_only_builder
        .remove_equipment(&furnace_name)
        .expect("blueprint removes the furnace");
    let ac_only = ac_only_builder.build().expect("AC-only builds");
    let standalone_ac = airflow(&ac_only, "Air Conditioner");
    assert!(
        paired_ac > standalone_ac,
        "fixture pairing must raise the AC off its standalone airflow"
    );

    let detached = live
        .remove_equipment(&ac_name)
        .expect("remove returns the paired air conditioner");
    assert_eq!(
        airflow(&live, "Gas Furnace").to_bits(),
        standalone_furnace.to_bits(),
        "removing the AC leaves the surviving furnace on its standalone airflow"
    );
    assert_eq!(
        detached
            .shared_design_airflow_m3_s()
            .expect("the detached AC reports its airflow")
            .to_bits(),
        standalone_ac.to_bits(),
        "the returned AC's pair airflow must not travel with it"
    );

    live.add_equipment(detached)
        .expect("the detached AC rejoins through the trait entrance");
    assert_eq!(
        airflow(&live, "Air Conditioner").to_bits(),
        paired_ac.to_bits(),
        "rejoining the detached AC restores its paired airflow"
    );
    assert_eq!(
        airflow(&live, "Gas Furnace").to_bits(),
        paired_furnace.to_bits(),
        "the surviving furnace keeps the shared paired airflow"
    );
}

#[test]
fn explicit_design_airflow_is_preserved_across_roster_mutations() {
    let home = project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    let mut config = base_config_with(&home.join("building.xml"), Duration::hours(1), None);
    config.settings.overrides = Some(json!({
        "Gas Furnace": {"design_airflow_m3_s": 2.75},
        "Air Conditioner": {"design_airflow_m3_s": 1.25}
    }));
    let mut live = Dwelling::from_config(config).expect("explicit-airflow dwelling builds");
    let furnace_name = live
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("fixture carries a gas furnace")
        .descriptor()
        .name
        .clone();
    let airflow = |dwelling: &Dwelling, class: &str| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == class)
            .and_then(|eq| eq.shared_design_airflow_m3_s())
            .unwrap_or_else(|| panic!("the {class} reports its design airflow"))
    };
    assert_eq!(airflow(&live, "Gas Furnace"), 2.75);
    assert_eq!(airflow(&live, "Air Conditioner"), 1.25);

    let furnace = live
        .remove_equipment(&furnace_name)
        .expect("explicit-airflow furnace is removed");
    assert_eq!(
        airflow(&live, "Air Conditioner"),
        1.25,
        "a surviving unit keeps its explicit design airflow after its pair leaves"
    );
    assert_eq!(
        furnace
            .shared_design_airflow_m3_s()
            .expect("the evicted furnace reports its airflow"),
        2.75,
        "an evicted unit keeps its explicit design airflow"
    );
}

#[test]
fn pre_step_loop_retype_after_warmup_drops_stale_last_known_temps() {
    let hpxml = project_root().join("tests/fixtures/hpxml/ochre_samples/base-dhw-multiple.xml");
    let mut config = base_config_with(&hpxml, Duration::hours(24), None);
    let warmup = hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..Default::default()
    };
    config.settings.sim_config.warmup = hares_input::Warmup::Converge(warmup);

    let mut dwelling = Dwelling::from_config(config).expect("warm-up dwelling builds");
    let payload_before = dwelling.fluid_solver.snapshot_payload();
    assert!(
        !payload_before.is_empty(),
        "warm-up must leave last-known fluid loop temperatures at step 0"
    );
    let boiler_name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Boiler")
        .expect("fixture carries a gas boiler")
        .descriptor()
        .name
        .clone();
    let loop_id = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == boiler_name)
        .into_iter()
        .flat_map(|eq| eq.ports().iter().copied())
        .filter_map(|decl| decl.loop_id)
        .next()
        .expect("the boiler declares a loop");
    assert!(
        payload_before
            .as_chunks::<3>()
            .0
            .iter()
            .any(|chunk| chunk[0] == f64::from(loop_id.0)),
        "the boiler loop carries warm-up temperatures before the retype"
    );

    dwelling
        .remove_equipment("Indirect Tank")
        .expect("remove the other loop declarer");
    let spec = common::sample_equipment_spec(
        "Gas Boiler",
        &boiler_name,
        json!({
            "fraction_load_served": 0.0,
            "loop_id": loop_id.0,
            "fluid_type": "Glycol"
        }),
    );
    dwelling
        .replace_equipment_spec(&boiler_name, spec)
        .expect("re-typing replaces the boiler");
    assert_eq!(
        dwelling.fluid_solver.loop_fluid_type(loop_id),
        Some(hares_types::FluidType::Glycol)
    );
    assert!(
        !dwelling
            .fluid_solver
            .snapshot_payload()
            .as_chunks::<3>()
            .0
            .iter()
            .any(|chunk| chunk[0] == f64::from(loop_id.0)),
        "re-typed loop must not retain the previous fluid's last-known temperatures"
    );
}

#[test]
fn specless_water_heater_reconciles_when_a_second_washer_joins() {
    let (_dir, config) = shared_appliance_config();
    let mut receiver = Dwelling::from_config(config).expect("receiver builds");
    let source_values = receiver
        .environment
        .schedule()
        .column_names
        .iter()
        .position(|name| name.starts_with("appliance_hot_water_draw"))
        .map(|idx| receiver.environment.schedule().columns[idx].clone())
        .expect("an appliance draw column supplies the draw shape");
    let appliance_idx = receiver
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "specless_water_heater_appliance_draw",
            source_values,
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the specless heater receives its own derived source");
    let equipment = initialized_specless_water_heater(
        "Specless Water Heater",
        appliance_idx,
        None,
        &receiver.latest_env().clone(),
    );
    receiver
        .add_equipment(Box::new(equipment))
        .expect("the water heater joins without retained spec metadata");

    let before = receiver.environment.schedule().columns[appliance_idx].clone();
    let washer_shape = receiver.environment.schedule().columns
        [receiver.environment.schedule().column_index["hot_water_clothes_washer"]]
        .clone();
    let dishwasher_shape = receiver.environment.schedule().columns
        [receiver.environment.schedule().column_index["hot_water_dishwasher"]]
        .clone();

    let mut second_washer = shared_washer_spec();
    second_washer.instance_name = Some("Second Washer".to_string());
    second_washer
        .parameters
        .insert("daily_hot_water_m3".to_string(), json!(0.08));
    receiver
        .add_equipment_spec(second_washer)
        .expect("a second shared washer joins");

    let after = &receiver.environment.schedule().columns[appliance_idx];
    let baseline_daily_m3 = 0.013_341_747_409_386_258;
    let expected_scale = (baseline_daily_m3 + 0.08) / baseline_daily_m3;
    let mut checked = 0usize;
    for row in 0..before.len() {
        if before.get(row) > 0.0 && washer_shape.get(row) > 0.0 && dishwasher_shape.get(row) == 0.0
        {
            let expected = before.get(row) * expected_scale;
            let actual = after.get(row);
            assert!(
                (actual - expected).abs() <= expected.abs().max(1.0) * 1e-12,
                "specless heater must aggregate the second washer at row {row}: before={}, expected={expected}, actual={actual}",
                before.get(row)
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "fixture has shared washer-only draw rows");

    receiver
        .remove_equipment("Second Washer")
        .expect("the second shared washer leaves");
    let restored = &receiver.environment.schedule().columns[appliance_idx];
    for (row, (actual, expected)) in restored.iter().zip(before.iter()).enumerate() {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "specless heater must restore its pre-second-washer appliance draw at row {row}"
        );
    }
}

fn specless_water_heater_handoff_dwellings() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Dwelling,
    Dwelling,
    usize,
) {
    let (donor_dir, donor_config) = shared_appliance_config();
    let (receiver_dir, receiver_config) = shared_appliance_config();
    let mut donor = Dwelling::from_config(donor_config).expect("donor builds");
    let receiver = Dwelling::from_config(receiver_config).expect("receiver builds");
    let source_values = donor
        .environment
        .schedule()
        .column_names
        .iter()
        .position(|name| name.starts_with("appliance_hot_water_draw"))
        .map(|idx| donor.environment.schedule().columns[idx].clone())
        .expect("an appliance draw column supplies the draw shape");
    let appliance_idx = donor
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "specless_water_heater_appliance_draw",
            source_values,
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the donor heater receives its derived source");
    let equipment = initialized_specless_water_heater(
        "Specless Water Heater",
        appliance_idx,
        Some(1_000),
        &donor.latest_env().clone(),
    );
    donor
        .add_equipment(Box::new(equipment))
        .expect("the heater joins the donor");
    (donor_dir, receiver_dir, donor, receiver, appliance_idx)
}

fn assert_changed_layout_rejects_specless_water_heater(
    receiver: &mut Dwelling,
    equipment: Box<dyn hares_equipment::Equipment>,
    appliance_idx: usize,
    expectation: &str,
) {
    let schedule_len = receiver.environment.schedule().len();
    let unrelated_idx = receiver
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "unrelated_derived_column",
            hares_input::ScheduleColumn::constant(0.125, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the receiver has a different column in the donor's numeric slot");
    assert_eq!(unrelated_idx, appliance_idx);
    let before = receiver.environment.schedule().clone();

    let err = receiver.add_equipment(equipment).expect_err(expectation);
    assert!(
        err.to_string()
            .contains("cannot rejoin with its retained schedule sources"),
        "the rejection names the retained-source mismatch: {err}"
    );
    assert_eq!(receiver.environment.schedule(), &before);
    assert!(
        !receiver
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().name == "Specless Water Heater")
    );
}

#[test]
fn specless_water_heater_rejects_a_column_from_another_schedule_layout() {
    let (_donor_dir, _receiver_dir, mut donor, mut receiver, appliance_idx) =
        specless_water_heater_handoff_dwellings();
    let equipment = donor
        .remove_equipment("Specless Water Heater")
        .expect("the specless heater leaves the donor");
    donor
        .add_equipment(equipment)
        .expect("the same schedule layout accepts the returning heater");
    donor
        .add_equipment_spec(common::live_matrix_spec(
            "Electric Baseboard",
            "Replacement Baseboard",
        ))
        .expect("the replacement joins the donor");
    let replacement = donor
        .remove_equipment("Replacement Baseboard")
        .expect("the replacement leaves the donor");
    let equipment = donor
        .replace_equipment("Specless Water Heater", replacement)
        .expect("replacement also retains the specless heater's source identity");

    assert_changed_layout_rejects_specless_water_heater(
        &mut receiver,
        equipment,
        appliance_idx,
        "a donor schedule index must not rewrite an unrelated receiver column",
    );
}

#[test]
fn spec_backed_replacement_retains_specless_schedule_source_identity() {
    let (_donor_dir, _receiver_dir, mut donor, mut receiver, appliance_idx) =
        specless_water_heater_handoff_dwellings();
    let equipment = donor
        .replace_equipment_spec(
            "Specless Water Heater",
            common::live_matrix_spec("Electric Baseboard", "Replacement Baseboard"),
        )
        .expect("the spec-backed replacement returns the specless heater");
    donor
        .add_equipment(equipment)
        .expect("an unchanged schedule layout accepts the returned heater");
    let equipment = donor
        .replace_equipment_spec(
            "Specless Water Heater",
            common::live_matrix_spec("Electric Baseboard", "Second Replacement Baseboard"),
        )
        .expect("a second spec-backed replacement returns the heater again");

    assert_changed_layout_rejects_specless_water_heater(
        &mut receiver,
        equipment,
        appliance_idx,
        "a spec-backed replacement must retain the heater's source identity",
    );
}

fn specless_hvac_config(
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

#[test]
fn specless_hvac_setpoint_source_rejects_a_column_from_another_schedule_layout() {
    const CASES: &[(&str, &[&str])] = &[
        ("Gas Furnace", &["heating"]),
        ("Electric Furnace", &["heating"]),
        ("Electric Baseboard", &["heating"]),
        ("Gas Boiler", &["heating"]),
        ("Electric Boiler", &["heating"]),
        ("Air Conditioner", &["cooling"]),
        ("Room AC", &["cooling"]),
        ("ASHP Heater", &["heating"]),
        ("MSHP Heater", &["heating"]),
        ("GSHP Heater", &["heating"]),
        ("WSHP Heater", &["heating"]),
        ("ASHP Cooler", &["cooling"]),
        ("MSHP Cooler", &["cooling"]),
        ("GSHP Cooler", &["cooling"]),
        ("WSHP Cooler", &["cooling"]),
        ("Ideal HVAC", &["heating", "cooling"]),
    ];
    let hpxml = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
    let mut donor = Dwelling::from_config(base_config_with(&hpxml, Duration::hours(1), None))
        .expect("donor builds");
    let mut receiver = Dwelling::from_config(base_config_with(&hpxml, Duration::hours(1), None))
        .expect("receiver builds");
    let env = donor.latest_env().clone();

    for &(class, sides) in CASES {
        let instance = format!("Specless {class}");
        let class_key = class.replace(' ', "_").to_lowercase();
        let mut source_indices = Vec::with_capacity(sides.len());
        for side in sides {
            let schedule_len = donor.environment.schedule().len();
            let column_name = format!("specless_{class_key}_{side}_setpoint");
            let setpoint_c = if *side == "heating" { 21.0 } else { 24.0 };
            let index = donor
                .environment
                .schedule_mut()
                .append_derived_column_lazy(
                    &column_name,
                    hares_input::ScheduleColumn::constant(setpoint_c, schedule_len),
                    hares_input::ColumnAggregation::Mean,
                )
                .unwrap_or_else(|err| panic!("{class}: append {side} setpoint source: {err}"));
            source_indices.push((*side, index));
        }
        let config = specless_hvac_config(class, &instance, &source_indices);
        let mut equipment = hares_equipment::EquipmentRegistry::new()
            .create(class, config.clone())
            .unwrap_or_else(|err| panic!("{class}: directly constructed unit is created: {err}"));
        hares_equipment::Equipment::init(equipment.as_mut(), &config, &env)
            .unwrap_or_else(|err| panic!("{class}: directly constructed unit initializes: {err}"));
        donor
            .add_equipment(equipment)
            .unwrap_or_else(|err| panic!("{class}: specless unit joins the donor: {err}"));
        let equipment = donor
            .remove_equipment(&instance)
            .unwrap_or_else(|err| panic!("{class}: specless unit leaves the donor: {err}"));
        donor.add_equipment(equipment).unwrap_or_else(|err| {
            panic!("{class}: same schedule layout accepts the returning unit: {err}")
        });
        let equipment = donor
            .remove_equipment(&instance)
            .unwrap_or_else(|err| panic!("{class}: returning unit leaves the donor: {err}"));

        assert_eq!(
            receiver.environment.schedule().len(),
            donor.environment.schedule().len(),
            "{class}: both dwellings append the same schedule slots"
        );
        for &(side, index) in &source_indices {
            let schedule_len = receiver.environment.schedule().len();
            let unrelated_name = format!("unrelated_{class_key}_{side}_column");
            let unrelated_idx = receiver
                .environment
                .schedule_mut()
                .append_derived_column_lazy(
                    &unrelated_name,
                    hares_input::ScheduleColumn::constant(0.125, schedule_len),
                    hares_input::ColumnAggregation::Mean,
                )
                .unwrap_or_else(|err| {
                    panic!("{class}: receiver appends its unrelated column: {err}")
                });
            assert_eq!(
                unrelated_idx, index,
                "{class}: {side} setpoint slot matches the donor index"
            );
        }
        let before = receiver.environment.schedule().clone();

        let err = receiver.add_equipment(equipment).err().unwrap_or_else(|| {
            panic!("{class}: a specless HVAC setpoint source must retain its named identity")
        });
        assert!(
            err.to_string()
                .contains("cannot rejoin with its retained schedule sources"),
            "{class}: the rejection names the retained-source mismatch: {err}"
        );
        assert_eq!(
            receiver.environment.schedule(),
            &before,
            "{class}: a rejected handoff preserves the receiver schedule atomically"
        );
        assert!(
            !receiver
                .equipment()
                .iter()
                .any(|eq| eq.descriptor().name == instance),
            "{class}: a rejected unit is not in the receiver roster"
        );
    }
}

#[test]
fn specless_forced_air_replacement_repairs_shared_airflow() {
    let hpxml = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
    let config = base_config_with(&hpxml, Duration::hours(1), None);
    let cooler_airflow = |dwelling: &Dwelling| {
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().equipment_type.as_ref() == "ASHP Cooler")
            .and_then(|eq| eq.shared_design_airflow_m3_s())
            .expect("the paired cooler reports its shared design airflow")
    };
    let baseline = Dwelling::from_config(config.clone()).expect("baseline dwelling builds");
    let pair_id = baseline
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "ASHP Cooler")
        .and_then(|eq| eq.compressor_pair_id())
        .expect("the fixture's cooler names its compressor pair")
        .to_string();
    let spec = common::sample_equipment_spec(
        "ASHP Heater",
        "ASHP Heater",
        json!({
            "heating_capacity_w": 60_000.0,
            "fraction_heating_load_served": 1.0,
            "compressor_pair_id": pair_id
        }),
    );
    let mut unpaired_builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("unpaired builder");
    unpaired_builder
        .remove_equipment("ASHP Heater")
        .expect("blueprint removes the heater");
    let unpaired = unpaired_builder.build().expect("unpaired blueprint builds");
    let standalone_airflow = cooler_airflow(&unpaired);
    let mut paired_builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("paired builder");
    paired_builder
        .remove_equipment("ASHP Heater")
        .expect("blueprint removes the original heater");
    paired_builder
        .add_equipment_spec(spec.clone())
        .expect("blueprint accepts the paired replacement");
    let paired = paired_builder.build().expect("paired blueprint builds");
    let paired_airflow = cooler_airflow(&paired);
    assert!(
        paired_airflow > standalone_airflow,
        "the oversized heater must raise the shared cooler airflow above its own maximum"
    );

    let mut equipment_config = spec
        .typed_config
        .clone()
        .expect("the heat-pump sample carries a typed config");
    set_compressor_pair_id(&mut equipment_config, pair_id);
    typed_data_mut(&mut equipment_config).insert("heating_capacity_w".to_string(), json!(60_000.0));
    typed_data_mut(&mut equipment_config).insert("zone_id".to_string(), json!(1));
    let mut equipment = hares_equipment::EquipmentRegistry::new()
        .create("ASHP Heater", equipment_config.clone())
        .expect("the directly constructed heat pump is created");
    hares_equipment::Equipment::init(
        equipment.as_mut(),
        &equipment_config,
        &baseline.latest_env().clone(),
    )
    .expect("the directly constructed heat pump initializes");
    let mut sole_heater_builder =
        DwellingBlueprintBuilder::from_config(config.clone()).expect("sole-heater builder");
    sole_heater_builder
        .remove_equipment("ASHP Heater")
        .expect("blueprint removes the original heater");
    sole_heater_builder
        .remove_equipment("ASHP Cooler")
        .expect("blueprint removes the cooler");
    sole_heater_builder
        .add_equipment_spec(spec.clone())
        .expect("blueprint accepts the sole heater");
    let sole_heater = sole_heater_builder.build().expect("sole-heater builds");
    let standalone_heater_airflow = sole_heater
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "ASHP Heater")
        .and_then(|eq| eq.shared_design_airflow_m3_s())
        .expect("the standalone heater reports its own design airflow");

    let mut receiver = Dwelling::from_config(config).expect("receiver dwelling builds");
    receiver
        .replace_equipment("ASHP Heater", equipment)
        .expect("a specless forced-air replacement joins");

    assert_eq!(
        cooler_airflow(&receiver).to_bits(),
        paired_airflow.to_bits(),
        "specless replace-in-kind must re-pair the surviving cooler: live={}, paired={paired_airflow}, standalone={standalone_airflow}",
        cooler_airflow(&receiver)
    );

    let removed_cooler = receiver
        .remove_equipment("ASHP Cooler")
        .expect("the paired cooler leaves");
    let heater_airflow = receiver
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "ASHP Heater")
        .and_then(|eq| eq.shared_design_airflow_m3_s())
        .expect("the surviving specless heater reports its design airflow");
    assert_eq!(
        heater_airflow.to_bits(),
        standalone_heater_airflow.to_bits(),
        "removing the cooler must revert the surviving specless heater to its own airflow: \
         live={heater_airflow}, standalone={standalone_heater_airflow}"
    );
    assert_eq!(
        removed_cooler
            .shared_design_airflow_m3_s()
            .expect("the removed cooler reports its airflow")
            .to_bits(),
        standalone_airflow.to_bits(),
        "the removed cooler must leave with its standalone airflow"
    );
    receiver
        .add_equipment(removed_cooler)
        .expect("the detached cooler rejoins through the trait entrance");
    assert_eq!(
        cooler_airflow(&receiver).to_bits(),
        paired_airflow.to_bits(),
        "rejoining the cooler restores the shared paired airflow"
    );
}

/// Build a direct water-heater trait object for the generic replacement
/// entrance, applying typed JSON overrides and an optional draw schedule
/// source before `init`.
fn direct_water_heater(
    class: &str,
    name: &str,
    overrides: &[(&str, Value)],
    draw_source: Option<ScheduleSourceConfig>,
    env: &hares_types::EnvironmentState,
) -> Box<dyn Equipment> {
    let spec = common::sample_equipment_spec(class, name, json!({}));
    let mut config = spec
        .typed_config
        .expect("the water-heater sample carries a typed config");
    for (key, value) in overrides {
        typed_data_mut(&mut config).insert((*key).to_string(), value.clone());
    }
    if let Some(source) = draw_source {
        typed_data_mut(&mut config).insert(
            "draw_flow_rate_source".to_string(),
            serde_json::to_value(source).expect("the draw source serializes"),
        );
    }
    let mut equipment: Box<dyn Equipment> = match class {
        "Electric Resistance Water Heater" => Box::new(ResistanceWH::new(config.clone())),
        "Gas Water Heater" => Box::new(GasWH::new(config.clone())),
        "Heat Pump Water Heater" => Box::new(HeatPumpWH::new(config.clone())),
        other => panic!("unsupported direct water-heater class {other}"),
    };
    equipment
        .init(&config, env)
        .unwrap_or_else(|err| panic!("{class} '{name}' init failed: {err}"));
    equipment
}

fn constant_draw_source() -> ScheduleSourceConfig {
    ScheduleSourceConfig::DailyProfile {
        weekday: [0.02; 24],
        weekend: [0.02; 24],
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    }
}

fn noisy_draw_source() -> ScheduleSourceConfig {
    ScheduleSourceConfig::TimeWindows {
        windows: vec![TimeWindow::with_noise(
            DayFilter::Any,
            0,
            1440,
            0.02,
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 0.5,
            },
            Some(0.0),
            None,
        )],
        default: Some(0.02),
        seed: Some([7u8; 32]),
    }
}

fn equipment_by_name<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("equipment '{name}' is live"))
        .as_ref()
}

#[test]
fn water_heater_preserve_transfers_mean_temperature_across_node_counts_and_types() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Continuity WH");
    for (key, value) in [
        ("tank_nodes", json!(6)),
        ("initial_tank_temp_c", json!(58.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    dwelling
        .add_equipment_spec(donor)
        .expect("donor water heater joins");
    dwelling.step().expect("pre-replacement step 1");
    dwelling.step().expect("pre-replacement step 2");
    let donor_mean = equipment_by_name(&dwelling, "Continuity WH")
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("donor reports tank average temperature");

    let mut replacement = common::live_matrix_spec("Heat Pump Water Heater", "Continuity WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    let old = dwelling
        .replace_equipment_spec_with_options(
            "Continuity WH",
            replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("preserve replacement succeeds");
    assert_eq!(old.descriptor().name, "Continuity WH");

    let replaced = equipment_by_name(&dwelling, "Continuity WH");
    assert_eq!(
        replaced.descriptor().equipment_type.as_ref(),
        "Heat Pump Water Heater"
    );
    for node in 0..2 {
        let temperature = replaced
            .telemetry()
            .get(&tk::tank_node_key(node))
            .unwrap_or_else(|| panic!("replacement reports tank node {node}"));
        assert!(
            (temperature - donor_mean).abs() <= 1e-12,
            "replacement node {node} must be initialized to the donor mean: {temperature} vs {donor_mean}"
        );
    }
    assert!(
        (replaced
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("replacement reports tank average temperature")
            - donor_mean)
            .abs()
            <= 1e-12
    );

    dwelling.step().expect("post-replacement step");
    let replaced = equipment_by_name(&dwelling, "Continuity WH");
    let compressor_w = replaced
        .telemetry()
        .get(tk::COMPRESSOR_POWER_W)
        .unwrap_or(0.0);
    let backup_w = replaced
        .telemetry()
        .get(tk::BACKUP_ELEMENT_POWER_W)
        .unwrap_or(0.0);
    assert_eq!(compressor_w, 0.0, "no cold-start compressor recovery spike");
    assert_eq!(backup_w, 0.0, "no cold-start backup recovery spike");
    let tank_after = replaced
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("replacement reports tank average temperature");
    assert!(
        tank_after <= donor_mean,
        "a preserved hot tank must not jump hotter; got {tank_after} from {donor_mean}"
    );
}

#[test]
fn water_heater_preserve_warns_and_holds_heating_off_above_replacement_high_limit() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Hot WH");
    for (key, value) in [
        ("tank_nodes", json!(3)),
        ("initial_tank_temp_c", json!(70.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    dwelling.add_equipment_spec(donor).expect("hot donor joins");

    let mut replacement = common::live_matrix_spec("Electric Resistance Water Heater", "Hot WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(50.0)),
        ("max_tank_temp_c", json!(60.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    dwelling.take_warnings();
    dwelling
        .replace_equipment_spec_with_options("Hot WH", replacement, StateTransferPolicy::Preserve)
        .expect("preserve replacement succeeds");

    let warnings = dwelling.take_warnings();
    assert!(
        warnings.iter().any(|warning| {
            let text = warning.to_string();
            text.contains("Hot WH") && text.contains("high limit")
        }),
        "the over-limit replacement emits a structured warning naming the unit and limit: {warnings:?}"
    );
    let replaced = equipment_by_name(&dwelling, "Hot WH");
    for node in 0..2 {
        assert_eq!(
            replaced
                .telemetry()
                .get(&tk::tank_node_key(node))
                .expect("replacement node temperature")
                .to_bits(),
            70.0_f64.to_bits(),
            "node {node} stays verbatim above the high limit, never clamped"
        );
    }

    dwelling.step().expect("post-replacement step");
    let replaced = equipment_by_name(&dwelling, "Hot WH");
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::ELECTRIC_POWER_W)
            .unwrap_or(0.0),
        0.0,
        "the replacement high-limit cutout holds heating off"
    );
    let tank_after = replaced
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("replacement reports tank average temperature");
    assert!(
        tank_after > 60.0,
        "the stored thermal energy stays unclamped above the 60 C limit; got {tank_after}"
    );
}

#[test]
fn rejected_preserve_water_heater_invalid_temperature_leaves_dwelling_unchanged() {
    for bad_temp in [-1.0, 100.0] {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Bad WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(bad_temp)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(300.0)),
        ] {
            donor.typed_overrides.insert(key.into(), value);
        }
        dwelling.add_equipment_spec(donor).expect("donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let resolved = dwelling.resolved_model().clone();

        let mut replacement =
            common::live_matrix_spec("Electric Resistance Water Heater", "Bad WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(20.0)),
            ("setpoint_c", json!(50.0)),
            ("max_tank_temp_c", json!(80.0)),
        ] {
            replacement.typed_overrides.insert(key.into(), value);
        }
        let err = match dwelling.replace_equipment_spec_with_options(
            "Bad WH",
            replacement,
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("mean tank temperature {bad_temp} C must be rejected"),
            Err(err) => err,
        };
        assert!(
            matches!(err, HaresError::RejectedEquipment { .. })
                && err.to_string().contains("mean tank temperature"),
            "rejection names the invalid continuity temperature: {err}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint,
            "rejected preserve at {bad_temp} C leaves the dwelling bitwise unchanged"
        );
        assert_eq!(dwelling.resolved_model(), &resolved);
        assert_eq!(
            equipment_by_name(&dwelling, "Bad WH")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Resistance Water Heater"
        );
    }
}

#[test]
fn water_heater_preserve_rejects_unsupported_and_cross_domain_targets_atomically() {
    // Unsupported donor: a tankless heater has no stored tank state.
    {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Tankless Water Heater",
                "Tankless Target",
            ))
            .expect("tankless donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let err = match dwelling.replace_equipment_spec_with_options(
            "Tankless Target",
            common::live_matrix_spec("Electric Resistance Water Heater", "Tankless Target"),
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("preserve from a tankless donor must fail closed"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("does not support state continuity"),
            "unsupported donor rejection names the contract: {err}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint
        );
        assert_eq!(
            equipment_by_name(&dwelling, "Tankless Target")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Tankless Water Heater"
        );
    }

    // Cross-domain target: water-heater state cannot apply to an HVAC unit.
    {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Cross WH");
        donor
            .typed_overrides
            .insert("initial_tank_temp_c".into(), json!(55.0));
        dwelling.add_equipment_spec(donor).expect("donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let err = match dwelling.replace_equipment_spec_with_options(
            "Cross WH",
            common::live_matrix_spec("Gas Furnace", "Cross WH"),
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("a water-heater state must not apply to a furnace"),
            Err(err) => err,
        };
        let text = err.to_string();
        assert!(
            text.contains("water heater") && text.contains("does not support"),
            "cross-domain rejection names the mismatched state domain: {text}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint
        );
        assert_eq!(
            equipment_by_name(&dwelling, "Cross WH")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Resistance Water Heater"
        );
    }
}

#[test]
fn water_heater_preserve_continues_draw_schedule_cursor_through_trait_entrance() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut preserved = Dwelling::from_config(config.clone()).expect("preserved dwelling");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling");
    let donor_env = preserved.latest_env().clone();
    let overrides = |temperature_c: f64| {
        vec![
            ("tank_nodes", json!(4)),
            ("initial_tank_temp_c", json!(temperature_c)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ]
    };
    for dwelling in [&mut preserved, &mut continuous] {
        let cost = overrides(60.0);
        let refs: Vec<(&str, Value)> = cost
            .iter()
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        let donor = direct_water_heater(
            "Gas Water Heater",
            "Schedule WH",
            &refs,
            Some(noisy_draw_source()),
            &donor_env,
        );
        dwelling
            .add_equipment(donor)
            .expect("trait water heater joins");
        for _ in 0..3 {
            dwelling.step().expect("advance donor schedule cursor");
        }
    }
    let donor_mean = equipment_by_name(&preserved, "Schedule WH")
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("donor reports tank average temperature");

    let replacement_env = preserved.latest_env().clone();
    let refs: Vec<(&str, Value)> = overrides(20.0);
    let replacement = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &refs,
        Some(noisy_draw_source()),
        &replacement_env,
    );
    preserved
        .replace_equipment_with_options("Schedule WH", replacement, StateTransferPolicy::Preserve)
        .expect("preserve replacement through trait entrance");
    let replaced = equipment_by_name(&preserved, "Schedule WH");
    for node in 0..2 {
        let temperature = replaced
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("replacement node temperature");
        assert!(
            (temperature - donor_mean).abs() <= 1e-12,
            "replacement node {node} carries the donor mean: {temperature} vs {donor_mean}"
        );
    }

    preserved.step().expect("preserved heater steps");
    continuous.step().expect("continuous donor steps");
    let preserved_draw = equipment_by_name(&preserved, "Schedule WH")
        .telemetry()
        .get(tk::DRAW_FLOW_RATE_KG_S)
        .expect("preserved replacement draw flow");
    let continuous_draw = equipment_by_name(&continuous, "Schedule WH")
        .telemetry()
        .get(tk::DRAW_FLOW_RATE_KG_S)
        .expect("continuous donor draw flow");
    assert_eq!(
        preserved_draw.to_bits(),
        continuous_draw.to_bits(),
        "the replacement continues the donor's draw schedule cursor exactly"
    );

    // The default replacement policy stays Fresh: a same-shaped replacement
    // starts from its configured cold initial temperature, not the donor's.
    let fresh_env = preserved.latest_env().clone();
    let refs: Vec<(&str, Value)> = overrides(20.0);
    let fresh = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &refs,
        Some(noisy_draw_source()),
        &fresh_env,
    );
    preserved
        .replace_equipment("Schedule WH", fresh)
        .expect("default Fresh replacement succeeds");
    let fresh_replacement = equipment_by_name(&preserved, "Schedule WH");
    for node in 0..2 {
        let temperature = fresh_replacement
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("fresh replacement node temperature");
        assert!(
            (temperature - 20.0).abs() <= 1e-9,
            "default Fresh replacement node {node} starts configured cold, got {temperature}"
        );
    }
}

#[test]
fn water_heater_preserve_rejects_stateless_donor_for_stateful_replacement_schedule() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_env = dwelling.latest_env().clone();
    let donor_overrides = [
        ("initial_tank_temp_c", json!(60.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ];
    let donor = direct_water_heater(
        "Gas Water Heater",
        "Schedule WH",
        &donor_overrides,
        Some(constant_draw_source()),
        &donor_env,
    );
    dwelling
        .add_equipment(donor)
        .expect("stateless-schedule donor joins");
    dwelling.step().expect("donor steps before replacement");
    let before = dwelling.save_checkpoint().expect("checkpoint before");
    let replacement_overrides = [
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ];
    let replacement = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &replacement_overrides,
        Some(noisy_draw_source()),
        &dwelling.latest_env().clone(),
    );

    let err = match dwelling.replace_equipment_with_options(
        "Schedule WH",
        replacement,
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!(
            "a stateless donor must not silently reset a stateful replacement's draw schedule"
        ),
        Err(err) => err,
    };

    assert!(
        err.to_string().contains("stateless") && err.to_string().contains("stateful"),
        "the rejection names the schedule-state mismatch: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        before,
        "the incompatible replacement leaves the dwelling unchanged"
    );
}

#[test]
fn water_heater_fresh_option_matches_legacy_replacement() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut legacy = Dwelling::from_config(config.clone()).expect("legacy dwelling builds");
    let mut explicit = Dwelling::from_config(config).expect("explicit Fresh dwelling builds");
    for dwelling in [&mut legacy, &mut explicit] {
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Fresh WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(65.0)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ] {
            donor.typed_overrides.insert(key.into(), value);
        }
        dwelling.add_equipment_spec(donor).expect("donor joins");
        dwelling.step().expect("donor steps before replacement");
    }
    let replacement = || {
        let mut spec = common::live_matrix_spec("Gas Water Heater", "Fresh WH");
        for (key, value) in [
            ("tank_nodes", json!(2)),
            ("initial_tank_temp_c", json!(20.0)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    legacy
        .replace_equipment_spec("Fresh WH", replacement())
        .expect("legacy Fresh replacement succeeds");
    explicit
        .replace_equipment_spec_with_options("Fresh WH", replacement(), StateTransferPolicy::Fresh)
        .expect("explicit Fresh replacement succeeds");

    assert_eq!(
        explicit
            .save_checkpoint()
            .expect("explicit Fresh checkpoint"),
        legacy.save_checkpoint().expect("legacy Fresh checkpoint"),
        "explicit Fresh is identical to the legacy replacement"
    );
    assert_eq!(explicit.resolved_model(), legacy.resolved_model());
    assert_eq!(explicit.take_warnings(), legacy.take_warnings());
    legacy.step().expect("legacy replacement steps");
    explicit.step().expect("explicit Fresh replacement steps");
    assert_eq!(
        explicit
            .save_checkpoint()
            .expect("explicit Fresh step checkpoint"),
        legacy
            .save_checkpoint()
            .expect("legacy Fresh step checkpoint"),
        "the replacements remain identical after stepping"
    );
}

#[test]
fn water_heater_preserve_survives_detached_roster_handoff() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut donor_home = Dwelling::from_config(config.clone()).expect("donor dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Handoff WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(65.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    donor_home
        .add_equipment_spec(donor)
        .expect("donor joins its first dwelling");
    let detached = donor_home
        .remove_equipment("Handoff WH")
        .expect("donor leaves with its schedule attachment");

    let mut receiver = Dwelling::from_config(config).expect("receiving dwelling builds");
    receiver
        .add_equipment(detached)
        .expect("detached donor joins the receiver");
    let mut replacement = common::live_matrix_spec("Heat Pump Water Heater", "Handoff WH");
    for (key, value) in [
        ("tank_nodes", json!(3)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }

    receiver
        .replace_equipment_spec_with_options(
            "Handoff WH",
            replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the detached donor still supports continuity");

    let replacement = equipment_by_name(&receiver, "Handoff WH");
    for node in 0..3 {
        assert_eq!(
            replacement
                .telemetry()
                .get(&tk::tank_node_key(node))
                .expect("replacement node temperature")
                .to_bits(),
            65.0_f64.to_bits(),
            "detached roster handoff preserves node {node}"
        );
    }
}

#[test]
fn garage_sited_heat_pump_water_heater_preserve_keeps_host_zone_evaporator_coupling() {
    let garage_fixture =
        project_root().join("tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml");
    let xml = std::fs::read_to_string(&garage_fixture).expect("garage HPXML reads");
    let building = parse_building(&xml).expect("garage HPXML parses");
    let garage_idx = building
        .zones
        .iter()
        .position(|zone| zone.zone_type == ZoneType::Garage)
        .expect("the fixture models a garage zone");
    let garage = ZoneId(u16::try_from(garage_idx + 1).expect("zone index fits u16"));

    let mut config = base_config_with(&garage_fixture, Duration::hours(1), None);
    config.schedule = None;
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2024, 7, 15, 12, 0, 0)
        .single()
        .expect("valid July start");
    let mut dwelling = Dwelling::from_config(config).expect("garage dwelling builds");
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == EndUse::WATER_HEATING && eq.descriptor().zone == Some(garage)
        })
        .expect("the fixture's water heater is garage-sited")
        .descriptor()
        .name
        .clone();

    let mut replacement =
        common::sample_equipment_spec("Heat Pump Water Heater", &target, json!({}));
    for (key, value) in [
        ("zone_id", json!(garage.0)),
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(70.0)),
        ("max_tank_temp_c", json!(90.0)),
        ("min_ambient_temp_c", json!(0.0)),
        ("max_ambient_temp_c", json!(60.0)),
        ("backup_enable_offset_c", json!(50.0)),
        ("avg_water_draw_l_per_day", json!(150.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    dwelling
        .replace_equipment_spec_with_options(&target, replacement, StateTransferPolicy::Preserve)
        .expect("preserve garage HPWH replacement succeeds");

    let replaced = equipment_by_name(&dwelling, &target);
    assert_eq!(replaced.descriptor().zone, Some(garage));
    assert!(
        replaced.ports().iter().any(|port| {
            port.port_type == hares_types::PortType::Thermal && port.zone == Some(garage)
        }),
        "the garage-sited HPWH keeps its garage thermal port after preserve replacement"
    );

    dwelling.step().expect("garage HPWH steps");
    let replaced = equipment_by_name(&dwelling, &target);
    let extraction_w = replaced
        .telemetry()
        .get(tk::ZONE_HEAT_EXTRACTION_W)
        .expect("HPWH reports evaporator zone heat extraction");
    assert!(
        extraction_w > 0.0,
        "the preserved garage HPWH draws evaporator heat from its host zone, got {extraction_w} W"
    );
}

fn battery_spec(name: &str, overrides: &[(&str, Value)]) -> EquipmentSpec {
    let mut spec = common::live_matrix_spec("Battery", name);
    for (key, value) in overrides {
        spec.typed_overrides.insert((*key).into(), value.clone());
    }
    spec
}

fn electric_vehicle_spec(name: &str, overrides: &[(&str, Value)]) -> EquipmentSpec {
    let mut spec = common::live_matrix_spec("EV", name);
    spec.typed_overrides
        .insert("driver_mode".into(), json!("Manual"));
    for (key, value) in overrides {
        spec.typed_overrides.insert((*key).into(), value.clone());
    }
    spec
}

#[test]
fn battery_preserve_same_capacity_transfers_checkpoint_state_bit_stably() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Continuity Battery",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.6)),
                ("initial_cell_temp_c", json!(33.5)),
            ],
        ))
        .expect("battery donor joins");
    dwelling
        .apply_control_validated(
            "Continuity Battery",
            ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("battery accepts a charge setpoint");
    dwelling.step().expect("battery donor steps");
    let before = equipment_by_name(&dwelling, "Continuity Battery");
    assert_eq!(
        before.core_output().state.operating_mode,
        Some(OperatingMode::Charging),
        "the bit-stability case covers an actively charging donor"
    );
    let checkpoint_before = before.save_state().expect("donor checkpoint");
    let soc_before = before.telemetry().get(tk::SOC).expect("donor SOC");
    let temp_before = before
        .telemetry()
        .get(tk::CELL_TEMP_C)
        .expect("donor cell temperature");
    let energy_before = before.stored_energy_j().expect("donor stored energy");
    let fade_before = before
        .telemetry()
        .get(tk::CAPACITY_FADE_PCT)
        .expect("donor capacity fade");

    dwelling
        .replace_equipment_spec_with_options(
            "Continuity Battery",
            battery_spec(
                "Continuity Battery",
                &[
                    ("capacity_j", json!(capacity_j)),
                    ("initial_soc", json!(0.2)),
                    ("initial_cell_temp_c", json!(5.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("same-capacity battery preserve succeeds");

    let replaced = equipment_by_name(&dwelling, "Continuity Battery");
    assert_eq!(
        replaced.save_state().expect("replacement checkpoint"),
        checkpoint_before,
        "the active donor's complete checkpoint survives the real replacement entry point"
    );
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("soc").to_bits(),
        soc_before.to_bits(),
        "same-capacity preserve keeps the donor SOC bit-stable"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CELL_TEMP_C)
            .expect("cell temp")
            .to_bits(),
        temp_before.to_bits(),
        "same-capacity preserve keeps the donor cell temperature bit-stable"
    );
    assert_eq!(
        replaced.stored_energy_j().expect("stored energy").to_bits(),
        energy_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CAPACITY_FADE_PCT)
            .expect("capacity fade")
            .to_bits(),
        fade_before.to_bits()
    );
}

#[test]
fn battery_preserve_capacity_expansion_conserves_stored_joules() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j: f64 = 10.0 * 3.6e6;
    let new_capacity_j: f64 = 15.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Expanded Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
                ("initial_cell_temp_c", json!(33.5)),
            ],
        ))
        .expect("battery donor joins");
    let donor_energy_j = equipment_by_name(&dwelling, "Expanded Battery")
        .stored_energy_j()
        .expect("donor stored energy");
    assert_eq!(donor_energy_j.to_bits(), (0.5 * old_capacity_j).to_bits());

    dwelling
        .replace_equipment_spec_with_options(
            "Expanded Battery",
            battery_spec(
                "Expanded Battery",
                &[
                    ("capacity_j", json!(new_capacity_j)),
                    ("initial_soc", json!(0.4)),
                    ("max_charge_w", json!(6000.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("expanded battery preserve succeeds");

    let expected_energy_j = donor_energy_j + 0.4 * (new_capacity_j - old_capacity_j);
    let expected_soc = expected_energy_j / new_capacity_j;
    let replaced = equipment_by_name(&dwelling, "Expanded Battery");
    assert!(
        (replaced
            .stored_energy_j()
            .expect("replacement stored energy")
            - expected_energy_j)
            .abs()
            <= 1e-6,
        "expanded pack must conserve stored joules exactly: expected {expected_energy_j}, got {:?}",
        replaced.stored_energy_j()
    );
    assert!(
        (replaced.telemetry().get(tk::SOC).expect("SOC") - expected_soc).abs() <= 1e-12,
        "expanded pack SOC must be the conserved energy over the fresh nominal capacity"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CELL_TEMP_C)
            .expect("cell temp")
            .to_bits(),
        33.5_f64.to_bits(),
        "unset replacement cell temperature keeps the donor pack temperature"
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CAPACITY_FADE_PCT)
            .expect("capacity fade")
            .to_bits(),
        0.0_f64.to_bits(),
        "a capacity change anchors fresh degradation"
    );
}

#[test]
fn battery_preserve_feasible_shrink_conserves_stored_joules() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j = 10.0 * 3.6e6;
    let new_capacity_j = 8.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Feasible Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
            ],
        ))
        .expect("battery donor joins");
    let donor_energy_j = equipment_by_name(&dwelling, "Feasible Shrink Battery")
        .stored_energy_j()
        .expect("donor stored energy");

    dwelling
        .replace_equipment_spec_with_options(
            "Feasible Shrink Battery",
            battery_spec(
                "Feasible Shrink Battery",
                &[
                    ("capacity_j", json!(new_capacity_j)),
                    ("initial_soc", json!(0.4)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("feasible battery shrink preserves the pack");

    let replaced = equipment_by_name(&dwelling, "Feasible Shrink Battery");
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("SOC").to_bits(),
        0.625_f64.to_bits()
    );
    assert_eq!(
        replaced
            .stored_energy_j()
            .expect("replacement stored energy")
            .to_bits(),
        donor_energy_j.to_bits(),
        "a feasible shrink conserves every stored joule"
    );
}

#[test]
fn battery_preserve_infeasible_shrink_and_chemistry_change_fail_closed_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let old_capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.9)),
            ],
        ))
        .expect("battery donor joins");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();
    let donor_energy = equipment_by_name(&dwelling, "Shrink Battery")
        .stored_energy_j()
        .expect("donor stored energy");

    let err = match dwelling.replace_equipment_spec_with_options(
        "Shrink Battery",
        battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(8.0 * 3.6e6)),
                ("initial_soc", json!(0.5)),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("infeasible capacity shrink must fail closed"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        matches!(err, HaresError::RejectedEquipment { .. })
            && text.contains("SOC")
            && text.contains("bounds")
            && text.contains("refusing to clamp"),
        "rejection names the conserved SOC and bounds: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, "Shrink Battery")
            .stored_energy_j()
            .expect("stored energy")
            .to_bits(),
        donor_energy.to_bits()
    );

    let err = match dwelling.replace_equipment_spec_with_options(
        "Shrink Battery",
        battery_spec(
            "Shrink Battery",
            &[
                ("capacity_j", json!(old_capacity_j)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("lfp")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("battery chemistry change must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("chemistry"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
}

#[test]
fn ev_preserve_l1_to_l2_upgrade_transfers_state_and_adopts_l2_rating() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Continuity EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("charging_level", json!("L1")),
                ("max_charging_power_w", json!(1800.0)),
                ("charger_capacity_va", json!(1800.0)),
                ("initial_soc", json!(0.35)),
                ("battery_temp_c", json!(20.0)),
                ("heater_power_w", json!(0.0)),
            ],
        ))
        .expect("EV donor joins");
    dwelling.step().expect("EV donor steps");
    let before = equipment_by_name(&dwelling, "Continuity EV");
    let soc_before = before.telemetry().get(tk::SOC).expect("EV SOC");
    let temp_before = before
        .telemetry()
        .get(tk::BATTERY_TEMP_C)
        .expect("EV pack temperature");
    let connection_before = before
        .telemetry()
        .get(tk::CONNECTION_STATE)
        .expect("EV connection state");
    let energy_before = before.stored_energy_j().expect("EV stored energy");

    dwelling
        .replace_equipment_spec_with_options(
            "Continuity EV",
            electric_vehicle_spec(
                "Continuity EV",
                &[
                    ("capacity_j", json!(capacity_j)),
                    ("charging_level", json!("L2")),
                    ("max_charging_power_w", json!(7200.0)),
                    ("charger_capacity_va", json!(7200.0)),
                    ("initial_soc", json!(0.9)),
                    ("battery_temp_c", json!(5.0)),
                    ("heater_power_w", json!(0.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("L1 to L2 EV preserve succeeds");

    let replaced = equipment_by_name(&dwelling, "Continuity EV");
    assert_eq!(
        replaced.telemetry().get(tk::SOC).expect("SOC").to_bits(),
        soc_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::BATTERY_TEMP_C)
            .expect("pack temperature")
            .to_bits(),
        temp_before.to_bits()
    );
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::CONNECTION_STATE)
            .expect("connection state")
            .to_bits(),
        connection_before.to_bits()
    );
    assert_eq!(
        replaced.stored_energy_j().expect("stored energy").to_bits(),
        energy_before.to_bits()
    );
    assert_eq!(
        replaced.inverter_capacity_va(),
        Some(7200.0),
        "the replacement's L2 charger rating comes from its own config"
    );

    dwelling.step().expect("upgraded EV steps");
    let charge_kw = equipment_by_name(&dwelling, "Continuity EV")
        .telemetry()
        .get(tk::ACTIVE_POWER_KW)
        .expect("EV active power telemetry");
    assert!(
        charge_kw > 5.0,
        "the upgraded EVSE charges near the L2 rating immediately, got {charge_kw} kW"
    );
}

#[test]
fn ev_preserve_chemistry_change_and_infeasible_capacity_fail_closed_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.9)),
                ("chemistry", json!("nmc")),
            ],
        ))
        .expect("EV donor joins");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();
    let donor_energy = equipment_by_name(&dwelling, "Bad EV")
        .stored_energy_j()
        .expect("donor stored energy");

    let err = match dwelling.replace_equipment_spec_with_options(
        "Bad EV",
        electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(30.0 * 3.6e6)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("nmc")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("infeasible EV capacity shrink must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("SOC"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, "Bad EV")
            .stored_energy_j()
            .expect("stored energy")
            .to_bits(),
        donor_energy.to_bits()
    );

    let err = match dwelling.replace_equipment_spec_with_options(
        "Bad EV",
        electric_vehicle_spec(
            "Bad EV",
            &[
                ("capacity_j", json!(capacity_j)),
                ("initial_soc", json!(0.5)),
                ("chemistry", json!("lfp")),
            ],
        ),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("EV chemistry change must fail closed"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("chemistry"), "{err}");
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
}

fn gas_furnace_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("the fixture carries a gas furnace")
        .descriptor()
        .name
        .clone()
}

#[test]
fn hvac_preserve_transfers_thermostat_state_and_keeps_solvers_unchanged() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(25.0),
                deadband_c: Some(0.5),
            },
            None,
        )
        .expect("the thermostat event override is valid");
    for _ in 0..2 {
        dwelling.step().expect("donor steps before replacement");
    }
    let donor = equipment_by_name(&dwelling, &target);
    let donor_setpoints = donor
        .thermostat_setpoint_state()
        .expect("the furnace reports its thermostat state");
    assert_eq!(donor_setpoints.effective_heating_c(), Some(21.0));
    let thermal_before = dwelling.thermal_solver().state_vector().to_vec();
    let humidity_before = dwelling.humidity_solver.humidity_ratios.clone();
    let zones_before = dwelling.latest_env().zones.clone();

    let replacement = common::sample_equipment_spec(
        "ASHP Heater",
        &target,
        json!({
            "fraction_heating_load_served": 1.0,
            "fraction_cooling_load_served": 0.0,
        }),
    );
    dwelling
        .replace_equipment_spec_with_options(&target, replacement, StateTransferPolicy::Preserve)
        .expect("the HVAC preserve replacement succeeds");

    assert_eq!(
        dwelling.thermal_solver().state_vector().to_vec(),
        thermal_before,
        "HVAC replacement must not perturb ThermalSolver::x"
    );
    assert_eq!(
        dwelling.humidity_solver.humidity_ratios, humidity_before,
        "HVAC replacement must not perturb HumiditySolver::humidity_ratios"
    );
    assert_eq!(
        dwelling.latest_env().zones,
        zones_before,
        "HVAC replacement must not move the live zone state"
    );

    let replaced = equipment_by_name(&dwelling, &target);
    assert_eq!(replaced.descriptor().equipment_type.as_ref(), "ASHP Heater");
    assert_eq!(
        replaced.thermostat_setpoint_state(),
        Some(donor_setpoints),
        "the live thermostat setpoints and runtime event band transfer"
    );
    let telemetry = replaced.telemetry();
    for key in [
        tk::HEATING_SETPOINT_C,
        tk::COOLING_SETPOINT_C,
        tk::SCHEDULE_HEATING_SETPOINT_C,
        tk::SCHEDULE_COOLING_SETPOINT_C,
        tk::RUNTIME_HEATING_SETPOINT_C,
        tk::RUNTIME_COOLING_SETPOINT_C,
        tk::MIN_ON_TIME_S,
        tk::MIN_OFF_TIME_S,
        tk::MODE_DURATION_S,
        tk::TIME_SINCE_START_MIN,
        tk::STARTUP_MULTIPLIER,
        tk::DEFROST_ACCUMULATED_FROST_S,
    ] {
        let value = telemetry.get(key).expect("the replacement publishes {key}");
        assert!(
            value.is_finite(),
            "{key} must be finite immediately, got {value}"
        );
    }
    assert_eq!(
        telemetry.get(tk::HEATING_SETPOINT_C).unwrap().to_bits(),
        21.0_f64.to_bits(),
        "the replacement's immediate telemetry reflects the transferred setpoint"
    );
    assert_eq!(
        telemetry
            .get(tk::RUNTIME_HEATING_SETPOINT_C)
            .unwrap()
            .to_bits(),
        21.0_f64.to_bits()
    );
    assert_eq!(
        telemetry.get(tk::MODE_DURATION_S),
        Some(0.0),
        "the elapsed mode timer resets on the replacement"
    );
    assert_eq!(
        telemetry.get(tk::TIME_SINCE_START_MIN),
        Some(0.0),
        "the elapsed startup timer resets on the replacement"
    );
    assert_eq!(
        telemetry.get(tk::DEFROST_ACCUMULATED_FROST_S),
        Some(0.0),
        "the elapsed defrost timer resets on the replacement"
    );

    let step = dwelling
        .step()
        .expect("the preserved heat pump steps cleanly");
    assert!(
        step.zone_temperatures_c.iter().all(|(_, t)| t.is_finite()),
        "the post-replacement step remains finite"
    );
}

#[test]
fn hvac_preserve_rejects_runtime_event_band_incompatible_with_replacement_class_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = "Ideal Target";
    let mut donor = common::live_matrix_spec("Ideal HVAC", target);
    donor
        .typed_overrides
        .insert("deadband_c".into(), json!(1.0));
    dwelling
        .add_equipment_spec(donor)
        .expect("the ideal donor joins");
    dwelling
        .apply_control_validated(
            target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(26.0),
                deadband_c: Some(0.0),
            },
            None,
        )
        .expect("the ideal thermostat accepts a zero event band");
    dwelling
        .step()
        .expect("the ideal donor commits the event band");
    assert_eq!(
        equipment_by_name(&dwelling, target).thermostat_band_class(),
        Some(hares_types::ThermostatBandClass::Ideal)
    );
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();

    let err = match dwelling.replace_equipment_spec_with_options(
        target,
        common::live_matrix_spec("Gas Furnace", target),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a zero event band cannot transfer to a cycling thermostat"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("band") && text.contains("Cycling"),
        "the rejection names the incompatible band and replacement class: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint,
        "the rejected HVAC preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Ideal HVAC"
    );
}

#[test]
fn hvac_preserve_rejects_runtime_setpoint_gap_below_replacement_band_atomically() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let target = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &target,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(23.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the donor accepts its narrow runtime override");
    dwelling
        .step()
        .expect("the donor commits the runtime override");
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();

    let mut replacement = common::live_matrix_spec("Ideal HVAC", &target);
    replacement
        .typed_overrides
        .insert("deadband_c".into(), json!(2.0));
    let err = match dwelling.replace_equipment_spec_with_options(
        &target,
        replacement,
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a 1.0 C runtime gap cannot transfer to a 2.0 C ideal band"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("gap") && text.contains('2'),
        "the rejection names the required replacement separation: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint,
        "the rejected runtime setpoints leave the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
    assert_eq!(
        equipment_by_name(&dwelling, &target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Gas Furnace"
    );
}

fn dwelling_with_derived_cooling_setpoint(target: &str) -> Dwelling {
    let mut config = resstock_config();
    config.settings.sim_config.duration = Duration::hours(2);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let schedule_len = dwelling.environment.schedule().len();
    dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(24.5, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the donor has a derived cooling setpoint column");
    dwelling
        .add_equipment_spec(common::live_matrix_spec("GSHP Cooler", target))
        .expect("the donor cooler joins");
    dwelling.step().expect("the donor resolves its schedule");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );
    dwelling
}

#[test]
fn hvac_preserve_through_trait_entrance_retains_schedule_column() {
    let target = "Trait Preserved Schedule Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(target);
    let donor_provenance = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == target)
        .expect("donor resolved entry")
        .cooling_setpoint
        .clone();
    let config = specless_hvac_config("Air Conditioner", target, &[]);
    let mut replacement = hares_equipment::EquipmentRegistry::new()
        .create("Air Conditioner", config.clone())
        .expect("the trait-object replacement is created");
    hares_equipment::Equipment::init(replacement.as_mut(), &config, dwelling.latest_env())
        .expect("the trait-object replacement initializes");
    dwelling
        .replace_equipment_with_options(target, replacement, StateTransferPolicy::Preserve)
        .expect("the trait entrance preserves the donor schedule");

    let preserved_entry = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == target)
        .expect("preserved resolved entry");
    assert_eq!(
        preserved_entry.cooling_setpoint, donor_provenance,
        "trait-entrance Preserve must carry the donor's cooling setpoint provenance"
    );

    dwelling
        .step()
        .expect("the trait replacement reads the preserved schedule column");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );
}

#[test]
fn hvac_preserve_specless_detached_candidate_ignores_its_obsolete_schedule_layout() {
    let candidate = "Specless Detached Candidate";
    let donor = "Current Schedule Donor";
    let mut candidate_home =
        Dwelling::from_config(resstock_config()).expect("the candidate dwelling builds");
    let schedule_len = candidate_home.environment.schedule().len();
    let old_idx = candidate_home
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "obsolete_candidate_cooling_setpoint",
            hares_input::ScheduleColumn::constant(27.0, schedule_len),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("the candidate has its old schedule column");
    let config = specless_hvac_config("Air Conditioner", candidate, &[("cooling", old_idx)]);
    let mut equipment = hares_equipment::EquipmentRegistry::new()
        .create("Air Conditioner", config.clone())
        .expect("the specless candidate is created");
    hares_equipment::Equipment::init(equipment.as_mut(), &config, candidate_home.latest_env())
        .expect("the specless candidate initializes");
    candidate_home
        .add_equipment(equipment)
        .expect("the specless candidate joins its original dwelling");
    let detached = candidate_home
        .remove_equipment(candidate)
        .expect("the specless candidate detaches with its old schedule identity");

    let mut receiver = dwelling_with_derived_cooling_setpoint(donor);
    receiver
        .replace_equipment_with_options(donor, detached, StateTransferPolicy::Preserve)
        .expect("Preserve supersedes the candidate's obsolete schedule attachment");
    receiver
        .step()
        .expect("the reused candidate reads the current donor's schedule");
    assert_eq!(
        equipment_by_name(&receiver, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );

    let preserved_idx = equipment_by_name(&receiver, candidate).schedule_column_indices()[0];
    receiver
        .remove_equipment_by_end_use(&[EndUse::HVAC_COOLING])
        .expect("the specless preserved cooler leaves through bulk end-use removal");
    assert!(
        !receiver
            .environment
            .schedule()
            .is_managed_derived_column(preserved_idx),
        "bulk removal retires a specless preserved candidate's actual donor source"
    );
}

#[test]
fn hvac_preserve_partial_overlap_detached_candidate_keeps_both_schedules() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let n_steps = dwelling.environment.schedule().len();
    // Heating column first so it holds the lower free slot the donor's
    // cooling column later reuses.
    let heating_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "heating_setpoint",
            hares_input::ScheduleColumn::constant(18.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("candidate heating column");
    let cooling_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(23.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("candidate cooling column");
    assert_ne!(cooling_idx, heating_idx);

    let mut candidate_spec = common::live_matrix_spec("Ideal HVAC", "Cross Axis Candidate");
    let data = typed_data_mut(
        candidate_spec
            .typed_config
            .as_mut()
            .expect("the Ideal HVAC spec is typed"),
    );
    let setpoint = data
        .entry("setpoint".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("the setpoint block is an object");
    for (key, col_idx) in [
        ("heating_setpoint_source", heating_idx),
        ("cooling_setpoint_source", cooling_idx),
    ] {
        setpoint.insert(
            key.to_string(),
            serde_json::to_value(ScheduleSourceConfig::ColumnRef {
                col_idx,
                boundary: hares_types::BoundaryPolicy::Clamp,
            })
            .expect("the column source serializes"),
        );
    }
    dwelling
        .add_equipment_spec(candidate_spec)
        .expect("the dual-axis candidate joins");
    dwelling
        .step()
        .expect("the candidate resolves its schedules");

    let detached = dwelling
        .replace_equipment_spec(
            "Cross Axis Candidate",
            live_power_load_spec("Placeholder Load", 1_500.0),
        )
        .expect("the candidate detaches with both setpoint columns");

    // The donor's cooling column reuses the candidate's old heating slot, so
    // the returning candidate's heating column must relocate and be remapped.
    let donor_cooling_idx = dwelling
        .environment
        .schedule_mut()
        .append_derived_column_lazy(
            "cooling_setpoint",
            hares_input::ScheduleColumn::constant(25.0, n_steps),
            hares_input::ColumnAggregation::Mean,
        )
        .expect("donor cooling column");
    assert_eq!(
        donor_cooling_idx, heating_idx,
        "the donor column must occupy the candidate's old heating slot"
    );
    dwelling
        .add_equipment_spec(common::live_matrix_spec("GSHP Cooler", "Cross Axis Donor"))
        .expect("the cooling-only donor joins");
    dwelling.step().expect("the donor resolves its schedule");
    assert_eq!(
        equipment_by_name(&dwelling, "Cross Axis Donor")
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(25.0)
    );

    dwelling
        .replace_equipment_with_options("Cross Axis Donor", detached, StateTransferPolicy::Preserve)
        .expect("the detached dual-axis candidate accepts the cooling-only donor's continuity");
    dwelling.step().expect("the preserved candidate steps");

    let setpoints = equipment_by_name(&dwelling, "Cross Axis Candidate")
        .thermostat_setpoint_state()
        .expect("the candidate reports its setpoint state");
    assert_eq!(
        setpoints.scheduled_heating_c,
        Some(18.0),
        "the candidate must keep reading its restored heating schedule column"
    );
    assert_eq!(
        setpoints.scheduled_cooling_c,
        Some(25.0),
        "the candidate must read the donor's transferred cooling schedule column"
    );
}

#[test]
fn hvac_preserve_detached_candidate_keeps_live_schedule_through_later_handoffs() {
    let candidate = "Detached Candidate Cooler";
    let donor = "Current Donor Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(candidate);
    let donor_idx = equipment_by_name(&dwelling, candidate).schedule_column_indices()[0];
    let mut donor_spec = common::live_matrix_spec("Air Conditioner", donor);
    let source = serde_json::to_value(ScheduleSourceConfig::ColumnRef {
        col_idx: donor_idx,
        boundary: hares_types::BoundaryPolicy::Clamp,
    })
    .expect("the column source serializes");
    typed_data_mut(
        donor_spec
            .typed_config
            .as_mut()
            .expect("typed donor config"),
    )
    .get_mut("setpoint")
    .and_then(Value::as_object_mut)
    .expect("the donor config carries setpoints")
    .insert("cooling_setpoint_source".to_string(), source);
    let detached = dwelling
        .replace_equipment_spec(candidate, donor_spec)
        .expect("the candidate detaches with its derived schedule");
    assert_eq!(
        equipment_by_name(&dwelling, donor).schedule_column_indices(),
        vec![donor_idx]
    );

    dwelling
        .replace_equipment_with_options(donor, detached, StateTransferPolicy::Preserve)
        .expect("the detached candidate accepts the current donor's continuity");

    assert_eq!(
        equipment_by_name(&dwelling, candidate).schedule_column_indices(),
        vec![donor_idx],
        "the candidate's old attachment remap must not rewrite the donor's schedule reference"
    );
    dwelling
        .step()
        .expect("the reused candidate reads the current donor's schedule");
    assert_eq!(
        equipment_by_name(&dwelling, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5)
    );

    let evicted = dwelling
        .replace_equipment_spec(
            candidate,
            live_power_load_spec("Replacement Lighting", 2_000.5),
        )
        .expect("the reused candidate later leaves through the Fresh entrance");
    let mut receiver =
        Dwelling::from_config(resstock_config()).expect("the receiving dwelling builds");
    receiver
        .add_equipment(evicted)
        .expect("the evicted candidate carries its actual live schedule into another dwelling");
    receiver
        .step()
        .expect("the returned candidate resolves its restored schedule");
    assert_eq!(
        equipment_by_name(&receiver, candidate)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5),
        "the second-generation attachment follows the donor source installed by Preserve"
    );

    let preserved_idx = equipment_by_name(&receiver, candidate).schedule_column_indices()[0];
    receiver
        .remove_equipment_by_end_use(&[EndUse::HVAC_COOLING])
        .expect("the preserved cooler leaves through bulk end-use removal");
    assert!(
        !receiver
            .environment
            .schedule()
            .is_managed_derived_column(preserved_idx),
        "bulk removal retires the actual preserved source, not only the shadowed spec source"
    );
}

#[test]
fn hvac_preserve_retains_derived_setpoint_schedule_column() {
    let target = "Preserved Schedule Cooler";
    let mut dwelling = dwelling_with_derived_cooling_setpoint(target);

    dwelling
        .replace_equipment_spec_with_options(
            target,
            common::live_matrix_spec("Air Conditioner", target),
            StateTransferPolicy::Preserve,
        )
        .expect("the derived setpoint schedule transfers");

    dwelling
        .step()
        .expect("the replacement reads the preserved schedule column");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .thermostat_setpoint_state()
            .and_then(|state| state.scheduled_cooling_c),
        Some(24.5),
        "the replacement resolves the donor's derived column, not a retired or reused slot"
    );
}

fn appliance_dwelling() -> Dwelling {
    let config = base_config_with(&base_fixture(), Duration::hours(12), None);
    Dwelling::from_config(config).expect("the appliance fixture dwelling builds")
}

fn appliance_spec(
    class: &str,
    instance: &str,
    fuel: FuelType,
    active_power_w: f64,
    active_duration_s: f64,
    cooldown_duration_s: Option<f64>,
) -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec(class, instance, json!({}));
    spec.fuel_type = fuel;
    spec.parameters.clear();
    spec.parameters.insert("zone_id".into(), json!(1));
    spec.parameters.insert("fuel_type".into(), json!(fuel));
    spec.parameters
        .insert("event_window_source".into(), json!("constant"));
    spec.parameters
        .insert("event_probability_source".into(), json!("constant"));
    spec.parameters
        .insert("event_probability_constant".into(), json!(0.99));
    spec.parameters
        .insert("active_power_w".into(), json!(active_power_w));
    spec.parameters
        .insert("active_duration_s".into(), json!(active_duration_s));
    if let Some(cooldown_duration_s) = cooldown_duration_s {
        spec.parameters
            .insert("cooldown_duration_s".into(), json!(cooldown_duration_s));
    }
    spec.parameters
        .insert("sensible_gain_fraction".into(), json!(0.0));
    spec.parameters
        .insert("latent_gain_fraction".into(), json!(0.0));
    spec
}

fn cooking_range_spec(instance: &str, fuel: FuelType, active_power_w: f64) -> EquipmentSpec {
    appliance_spec(
        "Cooking Range",
        instance,
        fuel,
        active_power_w,
        3_600.0,
        Some(900.0),
    )
}

fn clothes_dryer_spec(instance: &str, fuel: FuelType, active_power_w: f64) -> EquipmentSpec {
    appliance_spec(
        "Clothes Dryer",
        instance,
        fuel,
        active_power_w,
        3_600.0,
        None,
    )
}

fn step_until_appliance_active(dwelling: &mut Dwelling, name: &str, telemetry_key: &str) {
    for _ in 0..120 {
        dwelling.step().expect("the appliance steps cleanly");
        let value = equipment_by_name(dwelling, name)
            .telemetry()
            .get(telemetry_key)
            .unwrap_or(0.0);
        if value > 0.0 {
            return;
        }
    }
    panic!("equipment '{name}' never entered an active cycle");
}

fn active_cooking_range_dwelling() -> Dwelling {
    let mut dwelling = appliance_dwelling();
    let target = "Cooking Range";
    dwelling
        .replace_equipment_spec(target, cooking_range_spec(target, FuelType::Gas, 1_500.0))
        .expect("the gas cooking range donor joins");
    step_until_appliance_active(&mut dwelling, target, tk::STATE);
    dwelling.step().expect("the active range advances a step");
    dwelling
}

fn active_clothes_dryer_dwelling() -> Dwelling {
    let mut dwelling = appliance_dwelling();
    let target = "Clothes Dryer";
    dwelling
        .replace_equipment_spec(target, clothes_dryer_spec(target, FuelType::Gas, 2_500.0))
        .expect("the gas clothes dryer donor joins");
    step_until_appliance_active(&mut dwelling, target, tk::CYCLE_PHASE);
    dwelling.step().expect("the active dryer advances a step");
    dwelling
}

#[test]
fn appliance_preserve_accepts_an_active_replay_range_through_dwelling() {
    let target = "Cooking Range";
    let mut config = base_config_with(&base_fixture(), Duration::hours(24), None);
    config.settings.sim_config.time_res = Duration::hours(1);
    let mut dwelling = Dwelling::from_config(config).expect("the replay-range dwelling builds");
    for _ in 0..24 {
        dwelling.step().expect("the replay range steps");
        if equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE)
            == Some(1.0)
        {
            break;
        }
    }
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the fixture reaches an active schedule-replay event"
    );
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the replay range publishes its RNG state");

    dwelling
        .replace_equipment_spec_with_options(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
            StateTransferPolicy::Preserve,
        )
        .expect("the replay row clock transfers even when it exceeds the stochastic duration");

    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(replacement.telemetry().get(tk::STATE), Some(1.0));
    assert_eq!(replacement.rng_stream_state(), Some(before_rng));
    dwelling
        .step()
        .expect("the replacement continues after the replay-state handoff");
}

#[test]
fn appliance_preserve_through_trait_entrance_transfers_range_cycle_and_rng() {
    let target = "Cooking Range";
    let mut dwelling = active_cooking_range_dwelling();
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the donor publishes its RNG state");
    let mut config = hares_equipment::sample_config::sample_config_for_class(target)
        .expect("the cooking-range sample config exists");
    config.name = target.to_string();
    let hares_equipment::ConfigPayload::Raw { data } = &mut config.payload else {
        panic!("the cooking-range sample uses raw parameters");
    };
    for key in [
        "event_power_w_series",
        "event_power_events",
        "event_schedule_len",
    ] {
        data.remove(key);
    }
    data.insert("zone_id".to_string(), 1.0.into());
    data.insert("fuel_type".to_string(), "electric".into());
    data.insert("event_window_source".to_string(), "constant".into());
    data.insert("event_probability_source".to_string(), "constant".into());
    data.insert("event_probability_constant".to_string(), 0.99.into());
    data.insert("active_power_w".to_string(), 1_800.0.into());
    data.insert("active_duration_s".to_string(), 3_600.0.into());
    data.insert("cooldown_duration_s".to_string(), 900.0.into());
    data.insert("sensible_gain_fraction".to_string(), 0.0.into());
    data.insert("latent_gain_fraction".to_string(), 0.0.into());
    config.rng_stream = Some(hares_types::rng::RngStream {
        seed: before_rng.seed,
        stream: before_rng.stream,
    });
    let mut replacement = hares_equipment::EquipmentRegistry::new()
        .create(target, config.clone())
        .expect("the trait-object replacement is created");
    hares_equipment::Equipment::init(
        replacement.as_mut(),
        &config,
        &dwelling.latest_env().clone(),
    )
    .expect("the trait-object replacement initializes");

    dwelling
        .replace_equipment_with_options(target, replacement, StateTransferPolicy::Preserve)
        .expect("the trait entrance preserves the active range");

    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(replacement.telemetry().get(tk::STATE), Some(1.0));
    assert_eq!(replacement.rng_stream_state(), Some(before_rng));
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "the trait entrance retains the complete same-duration cycle state"
    );
    dwelling
        .step()
        .expect("the trait-object replacement continues its cycle");
}

#[test]
fn appliance_preserve_transfers_gas_range_cycle_clock_and_rng_through_dwelling() {
    let target = "Cooking Range";
    let mut dwelling = active_cooking_range_dwelling();
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the range publishes its RNG stream state");
    assert!(
        before_rng.word_pos > 0,
        "the donor consumed stochastic start draws before the swap"
    );
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    assert_eq!(
        equipment_by_name(&dwelling, target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the donor is in its active phase"
    );

    let evicted = dwelling
        .replace_equipment_spec_with_options(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve transfers the gas range's active cycle to induction");
    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(
        replacement.telemetry().get(tk::STATE),
        Some(1.0),
        "the replacement immediately reports the preserved active phase"
    );
    assert_eq!(
        replacement.rng_stream_state(),
        Some(before_rng),
        "the donor's stochastic stream identity and word position carry across"
    );
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "same-duration range continuity is bit-stable for the whole runtime state"
    );
    assert_eq!(
        evicted.save_state().expect("evicted checkpoint"),
        before_state,
        "the evicted donor stays untouched"
    );
    dwelling
        .step()
        .expect("the preserved induction range continues its cycle");

    let mut fresh_dwelling = active_cooking_range_dwelling();
    let fresh_donor_state = equipment_by_name(&fresh_dwelling, target)
        .save_state()
        .expect("the fresh donor checkpoint saves");
    fresh_dwelling
        .replace_equipment_spec(
            target,
            cooking_range_spec(target, FuelType::Electric, 1_800.0),
        )
        .expect("the default Fresh replacement succeeds");
    let fresh = equipment_by_name(&fresh_dwelling, target);
    assert_eq!(
        fresh.telemetry().get(tk::STATE),
        Some(0.0),
        "Fresh keeps the replacement's freshly initialized Idle state"
    );
    assert_eq!(
        fresh.rng_stream_state().map(|state| state.word_pos),
        Some(0),
        "Fresh starts the replacement at the stream's step-0 position"
    );
    assert_ne!(
        fresh.save_state().expect("fresh replacement checkpoint"),
        fresh_donor_state,
        "Fresh drops the donor's active cycle and RNG progress"
    );
}

#[test]
fn appliance_preserve_transfers_gas_dryer_cycle_clock_and_rng_through_dwelling() {
    let target = "Clothes Dryer";
    let mut dwelling = active_clothes_dryer_dwelling();
    let before_rng = equipment_by_name(&dwelling, target)
        .rng_stream_state()
        .expect("the dryer publishes its RNG stream state");
    assert!(
        before_rng.word_pos > 0,
        "the donor consumed stochastic start draws before the swap"
    );
    let before_state = equipment_by_name(&dwelling, target)
        .save_state()
        .expect("the donor checkpoint saves");
    let before_phase = equipment_by_name(&dwelling, target)
        .telemetry()
        .get(tk::CYCLE_PHASE)
        .expect("the donor publishes its cycle phase");
    assert!(before_phase > 0.0, "the donor is in an active cycle phase");

    let evicted = dwelling
        .replace_equipment_spec_with_options(
            target,
            clothes_dryer_spec(target, FuelType::Electric, 1_000.0),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve transfers the gas dryer's cycle to a heat-pump dryer");
    let replacement = equipment_by_name(&dwelling, target);
    assert_eq!(
        replacement.telemetry().get(tk::CYCLE_PHASE),
        Some(before_phase),
        "the replacement immediately reports the preserved cycle phase"
    );
    assert_eq!(
        replacement.rng_stream_state(),
        Some(before_rng),
        "the donor's stochastic stream identity and word position carry across"
    );
    assert_eq!(
        replacement.save_state().expect("replacement checkpoint"),
        before_state,
        "same-duration dryer continuity is bit-stable for the whole runtime state"
    );
    assert_eq!(
        evicted.save_state().expect("evicted checkpoint"),
        before_state,
        "the evicted donor stays untouched"
    );
    dwelling
        .step()
        .expect("the preserved heat-pump dryer continues its cycle");

    let mut fresh_dwelling = active_clothes_dryer_dwelling();
    fresh_dwelling
        .replace_equipment_spec(
            target,
            clothes_dryer_spec(target, FuelType::Electric, 1_000.0),
        )
        .expect("the default Fresh replacement succeeds");
    let fresh = equipment_by_name(&fresh_dwelling, target);
    assert_eq!(
        fresh.telemetry().get(tk::CYCLE_PHASE),
        Some(0.0),
        "Fresh initializes the dryer idle"
    );
    assert_eq!(
        fresh.rng_stream_state().map(|state| state.word_pos),
        Some(0),
        "Fresh starts the replacement at the stream's step-0 position"
    );
}

#[test]
fn appliance_preserve_rejects_cross_appliance_swaps_atomically() {
    let range_target = "Cooking Range";
    let mut range = active_cooking_range_dwelling();
    let range_checkpoint = range.save_checkpoint().expect("range checkpoint before");
    let range_resolved = range.resolved_model().clone();
    let err = match range.replace_equipment_spec_with_options(
        range_target,
        clothes_dryer_spec(range_target, FuelType::Electric, 1_000.0),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a clothes dryer cannot preserve a cooking range's cycle"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("appliance") && text.contains("event-based load"),
        "the cross-appliance rejection names the incompatible donor family: {text}"
    );
    assert_eq!(
        range.save_checkpoint().expect("range checkpoint after"),
        range_checkpoint,
        "the rejected range-to-dryer preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(range.resolved_model(), &range_resolved);
    assert_eq!(
        equipment_by_name(&range, range_target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "EventBasedLoad"
    );

    let dryer_target = "Clothes Dryer";
    let mut dryer = active_clothes_dryer_dwelling();
    let dryer_checkpoint = dryer.save_checkpoint().expect("dryer checkpoint before");
    let dryer_resolved = dryer.resolved_model().clone();
    let err = match dryer.replace_equipment_spec_with_options(
        dryer_target,
        cooking_range_spec(dryer_target, FuelType::Electric, 1_800.0),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("a cooking range cannot preserve a clothes dryer's cycle"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("appliance") && text.contains("wet appliance"),
        "the cross-appliance rejection names the incompatible donor family: {text}"
    );
    assert_eq!(
        dryer.save_checkpoint().expect("dryer checkpoint after"),
        dryer_checkpoint,
        "the rejected dryer-to-range preserve leaves the dwelling bitwise unchanged"
    );
    assert_eq!(dryer.resolved_model(), &dryer_resolved);
    assert_eq!(
        equipment_by_name(&dryer, dryer_target)
            .descriptor()
            .equipment_type
            .as_ref(),
        "Clothes Dryer"
    );
}

fn portable_heater_spec(
    instance: &str,
    rated_power_w: f64,
    radiant_fraction: f64,
    initial_on: bool,
) -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec("Portable Heater", instance, json!({}));
    spec.parameters
        .insert("rated_power_w".into(), json!(rated_power_w));
    spec.parameters
        .insert("radiant_fraction".into(), json!(radiant_fraction));
    spec.parameters
        .insert("initial_on".into(), json!(initial_on));
    spec
}

/// A combined mid-run retrofit: an active cooking range and clothes dryer,
/// a water heater, a battery, and an EV all transfer state under Preserve; a
/// second EV and a portable resistance heater join mid-run; the portable
/// heater runs beside an active central furnace and open operable windows
/// while the metrics calculator closes the newly introduced end uses and keeps
/// the end-use sum equal to net energy.
#[test]
fn mid_run_preserved_retrofits_and_portable_heater_evolve_metrics_with_hvac_and_windows() {
    let mut config = base_config_with(
        &base_fixture(),
        Duration::hours(8),
        Some(json!({
            "natural_ventilation": {
                "mode": "forced_open",
                "open_fraction": 1.0,
                "close_on_hvac": false
            }
        })),
    );
    config.settings.sim_config.metrics = true;
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    let range_target = "Cooking Range";
    let mut range_donor = cooking_range_spec(range_target, FuelType::Gas, 1_500.0);
    range_donor
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec(range_target, range_donor)
        .expect("the gas cooking range joins");
    step_until_appliance_active(&mut dwelling, range_target, tk::STATE);
    dwelling.step().expect("the active range advances a step");

    let dryer_target = "Clothes Dryer";
    let mut dryer_donor = clothes_dryer_spec(dryer_target, FuelType::Gas, 2_500.0);
    dryer_donor
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec(dryer_target, dryer_donor)
        .expect("the gas clothes dryer joins");
    step_until_appliance_active(&mut dwelling, dryer_target, tk::CYCLE_PHASE);
    dwelling.step().expect("the active dryer advances a step");

    // The battery and EV join mid-run, introducing their end uses after
    // recording has started.
    let battery_capacity_j = 10.0 * 3.6e6;
    dwelling
        .add_equipment_spec(battery_spec(
            "Assembled Battery",
            &[
                ("capacity_j", json!(battery_capacity_j)),
                ("initial_soc", json!(0.6)),
                ("initial_cell_temp_c", json!(30.0)),
            ],
        ))
        .expect("the battery donor joins mid-run");
    let ev_capacity_j = 60.0 * 3.6e6;
    dwelling
        .add_equipment_spec(electric_vehicle_spec(
            "Assembled EV",
            &[
                ("capacity_j", json!(ev_capacity_j)),
                ("charging_level", json!("L1")),
                ("max_charging_power_w", json!(1_800.0)),
                ("charger_capacity_va", json!(1_800.0)),
                ("initial_soc", json!(0.35)),
                ("battery_temp_c", json!(20.0)),
                ("heater_power_w", json!(0.0)),
            ],
        ))
        .expect("the EV donor joins mid-run");
    for _ in 0..2 {
        dwelling.step().expect("the mid-run donors step");
    }

    let water_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
        .expect("the fixture carries a water heater")
        .descriptor()
        .name
        .clone();
    let water_heater_mean = equipment_by_name(&dwelling, &water_heater)
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("the donor water heater reports its mean temperature");
    let battery_energy_before = equipment_by_name(&dwelling, "Assembled Battery")
        .stored_energy_j()
        .expect("the donor battery reports stored energy");
    let ev_soc_before = equipment_by_name(&dwelling, "Assembled EV")
        .telemetry()
        .get(tk::SOC)
        .expect("the donor EV reports SOC");
    let ev_temp_before = equipment_by_name(&dwelling, "Assembled EV")
        .telemetry()
        .get(tk::BATTERY_TEMP_C)
        .expect("the donor EV reports pack temperature");
    let range_state_before = equipment_by_name(&dwelling, range_target)
        .telemetry()
        .get(tk::STATE)
        .expect("the active range reports its state");
    let dryer_phase_before = equipment_by_name(&dwelling, dryer_target)
        .telemetry()
        .get(tk::CYCLE_PHASE)
        .expect("the active dryer reports its cycle phase");
    assert_eq!(range_state_before, 1.0);
    assert!(dryer_phase_before > 0.0);

    let mut water_heater_replacement =
        common::live_matrix_spec("Heat Pump Water Heater", &water_heater);
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        water_heater_replacement
            .typed_overrides
            .insert(key.into(), value);
    }
    dwelling
        .replace_equipment_spec_with_options(
            &water_heater,
            water_heater_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the water-heater Preserve retrofit succeeds");
    for node in 0..2 {
        let temperature = equipment_by_name(&dwelling, &water_heater)
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("the replacement reports its tank nodes");
        assert!(
            (temperature - water_heater_mean).abs() <= 1e-12,
            "water-heater node {node} carries the donor mean: {temperature} vs {water_heater_mean}"
        );
    }

    let expanded_capacity_j = 15.0 * 3.6e6;
    dwelling
        .replace_equipment_spec_with_options(
            "Assembled Battery",
            battery_spec(
                "Assembled Battery",
                &[
                    ("capacity_j", json!(expanded_capacity_j)),
                    ("initial_soc", json!(0.4)),
                    ("initial_cell_temp_c", json!(5.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("the battery Preserve retrofit succeeds");
    let expected_battery_energy =
        battery_energy_before + 0.4 * (expanded_capacity_j - battery_capacity_j);
    let battery_energy_after = equipment_by_name(&dwelling, "Assembled Battery")
        .stored_energy_j()
        .expect("the replacement battery reports stored energy");
    assert!(
        (battery_energy_after - expected_battery_energy).abs() <= 1e-6,
        "the expanded battery conserves stored joules: expected {expected_battery_energy}, got {battery_energy_after}"
    );

    dwelling
        .replace_equipment_spec_with_options(
            "Assembled EV",
            electric_vehicle_spec(
                "Assembled EV",
                &[
                    ("capacity_j", json!(ev_capacity_j)),
                    ("charging_level", json!("L2")),
                    ("max_charging_power_w", json!(7_200.0)),
                    ("charger_capacity_va", json!(7_200.0)),
                    ("initial_soc", json!(0.9)),
                    ("battery_temp_c", json!(5.0)),
                    ("heater_power_w", json!(0.0)),
                ],
            ),
            StateTransferPolicy::Preserve,
        )
        .expect("the EV Preserve retrofit succeeds");
    let upgraded_ev = equipment_by_name(&dwelling, "Assembled EV");
    assert_eq!(
        upgraded_ev
            .telemetry()
            .get(tk::SOC)
            .expect("upgraded EV reports SOC")
            .to_bits(),
        ev_soc_before.to_bits()
    );
    assert_eq!(
        upgraded_ev
            .telemetry()
            .get(tk::BATTERY_TEMP_C)
            .expect("upgraded EV reports pack temperature")
            .to_bits(),
        ev_temp_before.to_bits()
    );
    assert_eq!(upgraded_ev.inverter_capacity_va(), Some(7_200.0));

    let mut range_replacement = cooking_range_spec(range_target, FuelType::Electric, 1_800.0);
    range_replacement
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec_with_options(
            range_target,
            range_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the appliance Preserve range retrofit succeeds");
    assert_eq!(
        equipment_by_name(&dwelling, range_target)
            .telemetry()
            .get(tk::STATE),
        Some(1.0),
        "the preserved range stays active immediately after the swap"
    );
    let mut dryer_replacement = clothes_dryer_spec(dryer_target, FuelType::Electric, 1_000.0);
    dryer_replacement
        .parameters
        .insert("active_duration_s".into(), json!(12.0 * 3600.0));
    dwelling
        .replace_equipment_spec_with_options(
            dryer_target,
            dryer_replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the appliance Preserve dryer retrofit succeeds");
    assert_eq!(
        equipment_by_name(&dwelling, dryer_target)
            .telemetry()
            .get(tk::CYCLE_PHASE),
        Some(dryer_phase_before),
        "the preserved dryer keeps its cycle phase immediately after the swap"
    );

    // A fresh EV joins after production has started; its automatic driver is
    // seeded from the joining equipment.
    dwelling
        .add_equipment_spec(common::live_matrix_spec("EV", "Joining EV"))
        .expect("the mid-run new EV joins");

    dwelling
        .add_equipment_spec(portable_heater_spec(
            "Assembled Portable",
            1_500.0,
            0.25,
            true,
        ))
        .expect("the portable heater joins mid-run");

    let furnace = gas_furnace_name(&dwelling);
    dwelling
        .apply_control_validated(
            &furnace,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(22.0),
                cooling_setpoint_c: Some(30.0),
                deadband_c: Some(0.5),
            },
            None,
        )
        .expect("the central heating override is valid");

    let mut saw_active_hvac = false;
    for step_index in 0..2 {
        let step = dwelling.step().expect("the concurrent roster steps");
        let portable = equipment_by_name(&dwelling, "Assembled Portable");
        assert_eq!(
            portable.telemetry().get(tk::ELECTRIC_KW),
            Some(1_500.0),
            "step {step_index}: the portable heater draws its rated power beside HVAC"
        );
        assert!(
            dwelling
                .thermal_solver()
                .last_prepared_natural_vent_flow_m3_s()
                > 0.0,
            "step {step_index}: the open operable windows stay open beside the portable heater"
        );
        saw_active_hvac |= step.hvac_heating_w > 0.0;
    }
    assert!(
        saw_active_hvac,
        "the central gas furnace runs concurrently with the portable heater and open windows"
    );
    let joining_ev = equipment_by_name(&dwelling, "Joining EV");
    assert_eq!(joining_ev.descriptor().equipment_type.as_ref(), "EV");
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .actor_telemetry
            .keys()
            .any(|name| name.starts_with("EvDriver:Joining EV")),
        "the mid-run new EV seeds its automatic driver actor"
    );

    let result = dwelling.simulate().expect("the assembled run finishes");
    let metrics = result.metrics.as_ref().expect("metrics were requested");
    let per_end_use = &metrics.total_energy_kwh.per_end_use;
    for end_use in ["battery", "ev", "plug_loads", "hvac_heating"] {
        assert!(
            per_end_use.contains_key(end_use),
            "the evolved metrics carry the '{end_use}' end use: {per_end_use:?}"
        );
    }
    let sum: f64 = per_end_use.values().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
        "the evolved end-use accounting closes: sum={sum}, net={net}"
    );
    assert!(
        metrics.efficiency.hvac_cooling_cop.is_none(),
        "the winter run has no cooling call and the portable heater must not invent one"
    );
}

#[test]
fn portable_heater_live_add_replace_checkpoint_and_preserve_contracts() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let spec = portable_heater_spec("Live Portable", 1500.0, 0.25, true);
    let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling builds");
    dwelling
        .add_equipment_spec(spec.clone())
        .expect("portable heater adds live");

    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("portable heater is live");
    let desc = heater.descriptor();
    assert_eq!(desc.equipment_type.as_ref(), "Portable Heater");
    assert_eq!(desc.end_use, EndUse::PLUG_LOADS);
    assert_eq!(desc.stage, ExecutionStage::Independent);
    assert_eq!(
        desc.core_capabilities,
        CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE | CoreCapabilities::HAS_MODE
    );
    assert!(!desc.core_capabilities.contains(CoreCapabilities::THERMAL));
    assert_eq!(
        desc.control_capabilities,
        ControlCapabilities::POWER_SETPOINT
            | ControlCapabilities::POWER_LIMIT
            | ControlCapabilities::LOAD_FRACTION
            | ControlCapabilities::MODE_OVERRIDE
    );
    assert!(heater.thermostat_axes().is_none());
    assert!(heater.hvac_load_fraction().is_none());
    assert!(heater.thermostat_band_class().is_none());
    assert!(!heater.preview_hvac_call(dwelling.latest_env()));
    let portable_id = desc.id;

    let step = dwelling.step().expect("live portable heater steps");
    assert!(step.net_electric_power_w >= 1500.0);
    let heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("portable heater is live");
    assert_eq!(
        heater.telemetry().get(tk::ELECTRIC_KW),
        Some(1500.0),
        "the portable heater draws its rated element at nominal voltage"
    );
    assert_eq!(
        heater.telemetry().get(tk::TOTAL_SENSIBLE_GAIN_W),
        Some(1500.0),
        "unity Joule heating equals the electrical input"
    );
    let core = dwelling
        .latest_env()
        .equipment_core
        .get(&portable_id)
        .expect("core output snapshot exists");
    assert_eq!(
        core.flows.electric_w,
        Some(hares_types::ElectricPower::Consumption(1500.0))
    );
    assert_eq!(core.state.operating_mode, Some(OperatingMode::Heating));
    assert_eq!(core.flows.reactive_power_var, Some(0.0));
    assert_eq!(core.flows.thermal_output_w, None);

    // Central heating setpoints are not a portable-heater control surface.
    let err = dwelling
        .apply_control_validated(
            "Live Portable",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect_err("portable heater must reject central thermal setpoints");
    assert!(
        matches!(err, HaresError::Control(_)) && err.to_string().contains("THERMAL_SETPOINT"),
        "rejection names the missing capability: {err}"
    );

    // Replace with a fresh portable-heater spec.
    let replacement = portable_heater_spec("Live Portable", 1000.0, 0.5, true);
    let evicted = dwelling
        .replace_equipment_spec("Live Portable", replacement.clone())
        .expect("portable heater replaces");
    assert_eq!(evicted.descriptor().name, "Live Portable");
    let new_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("replacement is live");
    let rated = new_heater
        .resolved_parameters()
        .into_iter()
        .find(|param| param.name == "rated_power_w")
        .expect("replacement reports rated power");
    assert_eq!(rated.value, 1000.0);
    let model_entry = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "Live Portable")
        .expect("resolved model carries the replacement");
    assert!(
        model_entry
            .parameters
            .iter()
            .any(|param| param.name == "rated_power_w" && param.value == 1000.0)
    );

    // Preserve is unsupported on the portable heater and must fail closed.
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint before");
    let preserve = match dwelling.replace_equipment_spec_with_options(
        "Live Portable",
        portable_heater_spec("Live Portable", 800.0, 0.0, false),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("Preserve on a portable heater must fail closed"),
        Err(err) => err,
    };
    assert!(
        preserve.to_string().contains("continuity") || preserve.to_string().contains("Portable"),
        "Preserve rejection names the unsupported continuity: {preserve}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "rejected Preserve leaves the dwelling bitwise unchanged"
    );

    // A live checkpoint restore continues bit-for-bit with the uninterrupted run.
    let build = || {
        let mut d = Dwelling::from_config(config.clone()).expect("dwelling builds");
        d.add_equipment_spec(spec.clone())
            .expect("portable heater adds live");
        d
    };
    let mut continuous = build();
    continuous.step().expect("pre-checkpoint step");
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    let mut restored = build();
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores into the same roster");
    let continuous_state = continuous
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("continuous portable")
        .save_state()
        .expect("continuous state saves");
    let restored_state = restored
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Portable")
        .expect("restored portable")
        .save_state()
        .expect("restored state saves");
    assert_eq!(
        restored_state, continuous_state,
        "restored elementary state blob matches the saved blob"
    );
    for step_index in 0..4 {
        let expected = continuous.step().expect("continuous steps");
        let actual = restored.step().expect("restored steps");
        assert_eq!(
            actual, expected,
            "restored portable-heater dwelling diverges at step {step_index}"
        );
    }
}

#[test]
fn ev_preserve_replacement_changing_charging_strategy_succeeds() {
    let low_soc = serde_json::to_string(&json!({
        "LowSoc": { "threshold": 0.6, "target_soc": 0.9 }
    }))
    .expect("LowSoc JSON");
    let immediate = serde_json::to_string(&json!({
        "Immediate": { "target_soc": 0.9 }
    }))
    .expect("Immediate JSON");
    let quick = serde_json::to_string(&json!({
        "QuickThenWait": { "partial_soc": 0.8 }
    }))
    .expect("QuickThenWait JSON");

    let make_ev = |dwelling: &Dwelling, strategy: &str, initial_soc: f64| -> Box<dyn Equipment> {
        let cfg: hares_equipment::ev::EvConfig = serde_json::from_value(json!({
            "capacity_j": 60.0 * 3.6e6,
            "max_charging_power_w": 7200.0,
            "initial_soc": initial_soc,
            "charging_strategy": strategy,
        }))
        .expect("EvConfig from JSON");
        let eq_cfg =
            hares_equipment::EquipmentConfig::from_typed("EV1".to_string(), "EV".to_string(), cfg)
                .expect("typed EV config");
        let mut ev = hares_equipment::ev::Ev::new(eq_cfg.clone());
        ev.init(&eq_cfg, dwelling.latest_env()).expect("EV init");
        Box::new(ev)
    };

    for (donor, replacement, initial_soc, expected_gate) in [
        (&low_soc, &immediate, 0.5, None),
        (&immediate, &low_soc, 0.5, None),
        // Both strategies have one gate, but the donor's closed 0.6 gate
        // must not hold the replacement inside its 0.75..0.8 hysteresis band.
        (&low_soc, &quick, 0.77, Some(1.0)),
    ] {
        let config = base_config_with(&base_fixture(), Duration::hours(2), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        dwelling
            .add_equipment(make_ev(&dwelling, donor, initial_soc))
            .expect("donor EV joins");
        dwelling.step().expect("EV steps");

        let replacement = make_ev(&dwelling, replacement, initial_soc);
        let result = dwelling.replace_equipment_with_options(
            "EV1",
            replacement,
            StateTransferPolicy::Preserve,
        );
        assert!(
            result.is_ok(),
            "Preserve EV replacement changing strategy must succeed in both gate-count \
             directions, got: {:?}",
            result.err().map(|e| e.to_string())
        );
        if let Some(expected) = expected_gate {
            let snapshot = dwelling.telemetry().expect("telemetry after replacement");
            assert_eq!(
                snapshot
                    .actor_telemetry
                    .get("EvDriver:EV1")
                    .and_then(|telemetry| telemetry.get("soc_gate_charging_allowed")),
                Some(&expected),
                "a same-gate-count strategy change must initialize the replacement's gate"
            );
        }
    }
}

#[test]
fn hvac_preserve_cooling_only_donor_keeps_replacement_heating_schedule_and_provenance() {
    let make_hvac_dwelling = || {
        let config = base_config_with(&base_fixture(), Duration::hours(2), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let n_steps = dwelling.environment.schedule().len();
        dwelling
            .environment
            .schedule_mut()
            .append_derived_column_lazy(
                "heating_setpoint",
                hares_input::ScheduleColumn::constant(18.0, n_steps),
                hares_input::ColumnAggregation::Mean,
            )
            .expect("heating setpoint column");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Air Conditioner",
                "CrossAxis HVAC",
            ))
            .expect("donor AC joins");
        dwelling.step().expect("donor AC steps");
        dwelling
    };

    let mut fresh = make_hvac_dwelling();
    let mut preserved = make_hvac_dwelling();

    fresh
        .replace_equipment_spec_with_options(
            "CrossAxis HVAC",
            common::live_matrix_spec("ASHP Heater", "CrossAxis HVAC"),
            StateTransferPolicy::Fresh,
        )
        .expect("fresh replacement");
    fresh.step().expect("fresh replacement steps");
    let fresh_heat = equipment_by_name(&fresh, "CrossAxis HVAC")
        .thermostat_setpoint_state()
        .and_then(|state| state.scheduled_heating_c);

    preserved
        .replace_equipment_spec_with_options(
            "CrossAxis HVAC",
            common::live_matrix_spec("ASHP Heater", "CrossAxis HVAC"),
            StateTransferPolicy::Preserve,
        )
        .expect("preserve replacement");
    preserved.step().expect("preserved replacement steps");
    let preserved_heat = equipment_by_name(&preserved, "CrossAxis HVAC")
        .thermostat_setpoint_state()
        .and_then(|state| state.scheduled_heating_c);

    assert_eq!(
        preserved_heat, fresh_heat,
        "a cooling-only donor has no heating schedule state to give; the replacement's own \
         configured heating setpoint schedule must survive (Fresh {fresh_heat:?}, Preserve \
         {preserved_heat:?})"
    );

    let fresh_entry = fresh
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "CrossAxis HVAC")
        .expect("fresh resolved entry");
    let preserved_entry = preserved
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "CrossAxis HVAC")
        .expect("preserved resolved entry");
    assert_eq!(
        preserved_entry.heating_setpoint, fresh_entry.heating_setpoint,
        "resolved provenance must report the replacement's live heating setpoint source"
    );
}

#[test]
fn preserve_renamed_ev_and_battery_replacements_retain_built_in_actor_state() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let ev_spec = |name: &str| {
        let mut spec = common::live_matrix_spec("EV", name);
        spec.typed_overrides
            .insert("capacity_j".into(), json!(60.0 * 3.6e6));
        spec.typed_overrides
            .insert("max_charging_power_w".into(), json!(7200.0));
        spec.typed_overrides
            .insert("initial_soc".into(), json!(0.5));
        spec
    };
    let bms_mode = serde_json::to_string(&json!({
        "SelfConsumption": {
            "min_soc": 0.1,
            "max_soc": 1.0,
            "solar_only_charging": false
        }
    }))
    .expect("SelfConsumption JSON");
    let bms_battery_spec = |name: &str| {
        battery_spec(
            name,
            &[
                ("capacity_j", json!(10.0 * 3.6e6)),
                ("initial_soc", json!(0.6)),
                ("bms_mode", json!(bms_mode)),
                ("min_dwell_steps", json!(4)),
            ],
        )
    };

    dwelling
        .add_equipment_spec(ev_spec("Donor EV"))
        .expect("EV joins");
    dwelling
        .add_equipment_spec(bms_battery_spec("Donor Bat"))
        .expect("Battery joins");
    dwelling.step().expect("donor actors step");

    let snapshot_before = dwelling.telemetry().expect("telemetry before");
    let ev_actor_before = snapshot_before
        .actor_telemetry
        .get("EvDriver:Donor EV")
        .expect("donor EV actor telemetry")
        .clone();
    let bms_actor_before = snapshot_before
        .actor_telemetry
        .get("BatteryManagementActor:Donor Bat")
        .expect("donor BMS actor telemetry")
        .clone();
    assert!(
        bms_actor_before.contains_key("bms_action"),
        "precondition: donor BMS recorded a live action before replacement"
    );

    dwelling
        .replace_equipment_spec_with_options(
            "Donor EV",
            ev_spec("Renamed EV"),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve rename of EV succeeds");
    dwelling
        .replace_equipment_spec_with_options(
            "Donor Bat",
            bms_battery_spec("Renamed Bat"),
            StateTransferPolicy::Preserve,
        )
        .expect("Preserve rename of Battery succeeds");

    let snapshot_after = dwelling.telemetry().expect("telemetry after");
    let ev_actor_after = snapshot_after
        .actor_telemetry
        .get("EvDriver:Renamed EV")
        .expect("renamed EV actor telemetry");
    let bms_actor_after = snapshot_after
        .actor_telemetry
        .get("BatteryManagementActor:Renamed Bat")
        .expect("renamed BMS actor telemetry");
    assert_eq!(
        ev_actor_after, &ev_actor_before,
        "a renamed Preserve EV replacement must take over the evicted EvDriver actor's state"
    );
    assert_eq!(
        bms_actor_after, &bms_actor_before,
        "a renamed Preserve Battery replacement must take over the evicted BMS actor's state"
    );
}

#[test]
fn ev_driver_preserve_capacity_change_uses_conserved_soc() {
    let ev_spec = |name: &str, capacity_j: f64, initial_soc: f64| {
        let mut spec = common::live_matrix_spec("EV", name);
        for (key, value) in [
            ("capacity_j", json!(capacity_j)),
            ("initial_soc", json!(initial_soc)),
            ("battery_temp_c", json!(20.0)),
            ("heater_power_w", json!(0.0)),
            (
                "charging_strategy",
                json!(r#"{"LowSoc":{"threshold":0.5,"target_soc":0.9}}"#),
            ),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_capacity = 30.0 * 3.6e6;
    dwelling
        .add_equipment_spec(ev_spec("EV1", donor_capacity, 0.7))
        .expect("donor EV joins");
    dwelling.step().expect("donor EV steps");

    dwelling
        .replace_equipment_spec_with_options(
            "EV1",
            ev_spec("EV1", 2.0 * donor_capacity, 0.9),
            StateTransferPolicy::Preserve,
        )
        .expect("preserve capacity-changing replacement");

    let soc_after = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV1")
        .expect("replacement EV present")
        .telemetry()
        .get(tk::SOC)
        .expect("replacement SOC");
    assert!(
        (soc_after - 0.35).abs() < 1e-6,
        "precondition: stored energy conserved to ~0.35, got {soc_after}"
    );

    dwelling.step().expect("post-replacement step");
    let power_kw = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV1")
        .expect("replacement EV present")
        .telemetry()
        .get(tk::ACTIVE_POWER_KW);
    let snap = dwelling.telemetry().expect("telemetry");
    let actor = snap
        .actor_telemetry
        .get("EvDriver:EV1")
        .expect("EV driver telemetry");
    assert_eq!(
        actor.get("soc_gate_charging_allowed"),
        Some(&1.0),
        "conserved SOC 0.35 is below the 0.5 LowSoc gate and must allow charging"
    );
    assert!(
        power_kw.unwrap_or(0.0) > 0.0,
        "the replacement EV at conserved SOC 0.35 must charge; got {power_kw:?} kW"
    );
}

#[test]
fn ev_driver_renamed_preserve_capacity_change_uses_conserved_soc() {
    let ev_spec = |name: &str, capacity_j: f64, initial_soc: f64| {
        let mut spec = common::live_matrix_spec("EV", name);
        for (key, value) in [
            ("capacity_j", json!(capacity_j)),
            ("initial_soc", json!(initial_soc)),
            ("battery_temp_c", json!(20.0)),
            ("heater_power_w", json!(0.0)),
            (
                "charging_strategy",
                json!(r#"{"LowSoc":{"threshold":0.5,"target_soc":0.9}}"#),
            ),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_capacity = 30.0 * 3.6e6;
    dwelling
        .add_equipment_spec(ev_spec("EV1", donor_capacity, 0.7))
        .expect("donor EV joins");
    dwelling.step().expect("donor EV steps");

    dwelling
        .replace_equipment_spec_with_options(
            "EV1",
            ev_spec("EV2", 2.0 * donor_capacity, 0.9),
            StateTransferPolicy::Preserve,
        )
        .expect("renamed preserve capacity-changing replacement");

    dwelling.step().expect("post-replacement step");
    let snap = dwelling.telemetry().expect("telemetry");
    let actor = snap
        .actor_telemetry
        .get("EvDriver:EV2")
        .expect("renamed EV driver telemetry");
    assert_eq!(
        actor.get("soc_gate_charging_allowed"),
        Some(&1.0),
        "a renamed capacity-changing Preserve swap must re-seed the driver from conserved SOC"
    );
}
