//! Water heater and HVAC zone resolution at the dwelling boundary.
//!
//! Every water heater and HVAC unit runs in a zone it can name: an explicit
//! `zone_id`, the conditioned zone for HVAC, or (for water heaters) an HPXML
//! location with no modeled zone. A unit that names none fails `init`
//! instead of landing on the first zone, and a water heater in a location
//! with no modeled zone can join a dwelling that has already stepped.
//!
//! The same boundary decides where a ducted unit's losses land: an HPXML
//! duct zone resolved outside conditioned space receives the signed duct
//! loss, while ductless and conditioned-space systems deposit none. The
//! runtime cases drive real ResStock dwellings through `Dwelling::from_config`
//! and read the built system's own gains and metrics.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_equipment::{
    CentralAirConditionerConfig, ConfigPayload, DHW_DEMAND_LOOP, ElectricBaseboardConfig,
    ElectricFurnaceConfig, ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig,
    EquipmentRegistry, EquipmentTypedConfig, GasFurnaceConfig, HeatPumpCoolerConfig,
    HeatPumpHeaterConfig,
};
use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::building::parse_building;
use hares_input::hpxml::equipment::resolve_equipment;
use hares_types::{EndUse, EnvironmentState, LoopId, PortType, ZoneId};

mod common;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;
#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;
use tracing_capture::WarningCapture;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn floating_room_zone_id(dwelling: &Dwelling) -> ZoneId {
    dwelling
        .zone_labels()
        .entries()
        .iter()
        .find(|entry| entry.key.as_str() == "sunroom")
        .expect("the assembled fixture has a floating sunroom")
        .id
}

#[test]
fn multi_zone_hvac_spec_uses_a_numeric_zone_id_without_a_zone_key() {
    let config = multizone_fixture::multizone_config(1, false, Vec::new());
    let mut builder = hares_core::DwellingBlueprintBuilder::from_config(config)
        .expect("the multi-zone blueprint builder initializes");
    let bedroom_id = builder
        .building()
        .zone_index_by_key(&hares_types::ZoneKey::from("bedroom"))
        .map(|index| ZoneId((index + 1) as u16))
        .expect("the conditioned bedroom has a dense zone id");
    let mut spec = common::sample_equipment_spec(
        "Electric Baseboard",
        "Bedroom Baseboard",
        serde_json::json!({ "zone_id": bedroom_id.0, "fraction_load_served": 0.0 }),
    );
    // The bedroom already has one heating system; a second same-zone system
    // needs the required primary designation to pass per-zone validation.
    spec.primary_role = Some("heating".to_string());
    builder
        .add_equipment_spec(spec)
        .expect("the numeric zone binding is structurally valid");

    let dwelling = builder
        .build()
        .expect("an explicit numeric zone id binds without a manifest zone key");
    let zone = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Bedroom Baseboard")
        .and_then(|equipment| equipment.descriptor().zone);
    assert_eq!(zone, Some(bedroom_id));
}

#[test]
fn multi_zone_hvac_spec_cannot_target_a_floating_room_by_numeric_zone_id() {
    let config = multizone_fixture::multizone_config(1, false, Vec::new());
    let mut builder = hares_core::DwellingBlueprintBuilder::from_config(config)
        .expect("the multi-zone blueprint builder initializes");
    let floating_id = builder
        .building()
        .zone_index_by_key(&hares_types::ZoneKey::from("sunroom"))
        .map(|index| ZoneId((index + 1) as u16))
        .expect("the floating room has a dense zone id");
    let spec = common::sample_equipment_spec(
        "Electric Baseboard",
        "Sunroom Baseboard",
        serde_json::json!({ "zone_id": floating_id.0 }),
    );
    builder
        .add_equipment_spec(spec)
        .expect("the numeric zone binding is structurally valid");

    let err = match builder.build() {
        Ok(_) => panic!("HVAC must not serve an unconditioned floating room"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("unconditioned") && err.to_string().contains("Sunroom Baseboard"),
        "the rejection names the equipment and invalid zone conditioning: {err}"
    );
}

#[test]
fn multi_zone_added_hvac_cannot_target_a_floating_room() {
    let mut dwelling = multizone_fixture::multizone_dwelling(2, false, Vec::new());
    let floating_id = floating_room_zone_id(&dwelling);
    let config = EquipmentConfig::from_typed(
        "Added Sunroom Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            zone_id: Some(floating_id.0),
            capacity_w: 1_500.0,
            eir: 1.0,
            ..ElectricBaseboardConfig::default()
        },
    )
    .expect("the baseboard config is structurally valid");
    let mut equipment = EquipmentRegistry::new()
        .create("Electric Baseboard", config.clone())
        .expect("the baseboard constructs");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the floating zone exists in the environment");

    let err = dwelling
        .add_equipment(equipment)
        .expect_err("adding HVAC for an unconditioned floating room must fail closed");
    assert!(
        err.to_string().contains("unconditioned")
            && err.to_string().contains("Added Sunroom Baseboard"),
        "the rejection names the added equipment and invalid zone conditioning: {err}"
    );
}

fn bldg0000007_config() -> DwellingConfig {
    let fixture_dir = project_root().join("tests/fixtures/resstock/2025.1/bldg0000007");
    DwellingConfig {
        hpxml: InputSource::Path(fixture_dir.join("home.xml")),
        schedule: Some(InputSource::Path(fixture_dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"),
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
                start_time: FixedOffset::west_opt(10 * 3600)
                    .expect("UTC-10 offset is valid")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .unwrap(),
                duration: Duration::hours(2),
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
            None,
            100,
            None,
        ),
        zone_manifest: None,
    }
}

/// The supply loop of the fixture's own water heater, so an added heater can
/// join the live port table that already carries that loop's accumulator.
fn fixture_water_heater_loop(dwelling: &Dwelling) -> LoopId {
    dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == EndUse::WATER_HEATING)
        .flat_map(|eq| eq.ports().iter())
        .filter(|port| port.port_type == PortType::Fluid)
        .find_map(|port| port.loop_id.filter(|id| *id != DHW_DEMAND_LOOP))
        .expect("the fixture carries a storage water heater with a supply loop")
}

fn loop_water_heater(
    name: &str,
    loop_id: LoopId,
    zone_type: Option<&str>,
    env: &EnvironmentState,
) -> hares_types::Result<Box<dyn Equipment>> {
    let typed = ElectricResistanceWaterHeaterConfig {
        equipment_id: None,
        zone_id: None,
        loop_id: Some(loop_id.0),
        tank_volume_m3: None,
        tank_height_m: None,
        energy_factor: None,
        uniform_energy_factor: None,
        heating_capacity_w: Some(4_500.0),
        ua_w_per_k: None,
        setpoint_c: Some(52.0),
        deadband_c: None,
        max_tank_temp_c: None,
        initial_tank_temp_c: None,
        tank_nodes: None,
        avg_water_draw_l_per_day: None,
        draw_flow_rate_kg_s: None,
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        performance_adjustment: None,
        zone_type: zone_type.map(str::to_string),
        first_hour_rating_m3: None,
        element_power_w: None,
        max_setpoint_ramp_rate_c_per_min: None,
        element_priority_mode: None,
        jacket_r_value_m2_k_w: None,
        max_combined_power_w: None,
        fixture_delivery_temp_c: None,
        hot_draw_temp_c: None,
        branch_circuit: None,
    };
    let cfg = EquipmentConfig::from_typed(
        name.to_string(),
        "Resistance Water Heater".to_string(),
        typed,
    )?;
    let mut heater =
        EquipmentRegistry::new().create("Electric Resistance Water Heater", cfg.clone())?;
    heater.init(&cfg, env)?;
    Ok(heater)
}

/// A water heater in a location with no modeled zone declares no zone
/// port, so it joins a dwelling whose port table froze at its first step
/// and steps with it.
#[test]
fn ambient_water_heater_joins_after_stepping_has_begun() {
    for location in ["other heated space", "other housing unit"] {
        let mut dwelling = Dwelling::from_config(bldg0000007_config()).expect("dwelling builds");
        for _ in 0..3 {
            dwelling.step().expect("fixture steps");
        }
        let loop_id = fixture_water_heater_loop(&dwelling);
        let heater = loop_water_heater("Added WH", loop_id, Some(location), dwelling.latest_env())
            .unwrap_or_else(|err| panic!("{location}: added heater inits: {err}"));
        dwelling
            .add_equipment(heater)
            .unwrap_or_else(|err| panic!("{location}: add after step 3 must succeed: {err}"));
        dwelling.step().unwrap_or_else(|err| {
            panic!("{location}: the dwelling steps with the added heater: {err}")
        });
    }
}

/// A water heater that names neither a zone nor a location has no place to
/// run: init fails naming it, rather than placing it in the first zone.
#[test]
fn water_heater_without_zone_or_location_fails_init() {
    let dwelling = Dwelling::from_config(bldg0000007_config()).expect("dwelling builds");
    let loop_id = fixture_water_heater_loop(&dwelling);
    let err = loop_water_heater("Unplaced WH", loop_id, None, dwelling.latest_env())
        .err()
        .expect("no zone_id and no location must fail init");
    assert!(
        err.to_string().contains("Unplaced WH"),
        "the error must name the water heater, got: {err}"
    );
}

/// A malformed `zone_id` fails equipment `init` naming the key, the received
/// value, and the equipment on both payload kinds, instead of reading as
/// absent and falling back to the conditioned zone.
#[test]
fn malformed_zone_id_fails_equipment_init_on_both_payload_kinds() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let registry = EquipmentRegistry::new();

    let raw_cases: &[(&str, hares_equipment::config::ConfigValue, &str)] = &[
        (
            "zero",
            hares_equipment::config::ConfigValue::Float(0.0),
            "0",
        ),
        (
            "negative",
            hares_equipment::config::ConfigValue::Float(-1.0),
            "-1",
        ),
        (
            "fractional",
            hares_equipment::config::ConfigValue::Float(1.5),
            "1.5",
        ),
        (
            "beyond u16",
            hares_equipment::config::ConfigValue::Float(70_000.0),
            "70000",
        ),
        (
            "NaN",
            hares_equipment::config::ConfigValue::Float(f64::NAN),
            "NaN",
        ),
        (
            "infinite",
            hares_equipment::config::ConfigValue::Float(f64::INFINITY),
            "inf",
        ),
        (
            "text",
            hares_equipment::config::ConfigValue::Text("bad".to_string()),
            "Text(\"bad\")",
        ),
        (
            "bool",
            hares_equipment::config::ConfigValue::Bool(true),
            "Bool(true)",
        ),
        (
            "array",
            hares_equipment::config::ConfigValue::FloatArray(vec![1.0]),
            "FloatArray([1.0])",
        ),
    ];
    for (label, value, received) in raw_cases {
        let name = format!("Raw AC {label}");
        let raw = EquipmentConfig::raw(
            name.clone(),
            "Air Conditioner".to_string(),
            std::collections::HashMap::from([("zone_id".to_string(), value.clone())]),
        );
        let mut eq = registry
            .create("Air Conditioner", raw.clone())
            .expect("the raw AC constructs");
        let err = eq
            .init(&raw, &env)
            .expect_err("a raw malformed zone_id must fail init");
        let message = err.to_string();
        assert!(
            message.contains("zone_id")
                && message.contains(&name)
                && message.contains(&format!("'{received}'")),
            "raw {label}: the error must name the key, value, and equipment, got: {message}"
        );
    }

    let typed_cases: &[(&str, serde_json::Value)] = &[
        ("zero", serde_json::json!(0)),
        ("negative", serde_json::json!(-1)),
        ("fractional", serde_json::json!(1.5)),
        ("beyond u16", serde_json::json!(70_000)),
        ("string", serde_json::json!("bad")),
        ("bool", serde_json::json!(true)),
        ("array", serde_json::json!([1])),
        ("object", serde_json::json!({ "zone": 1 })),
    ];
    for (label, zone) in typed_cases {
        let name = format!("Typed AC {label}");
        let cfg = EquipmentConfig::with_payload(
            name.clone(),
            "Air Conditioner".to_string(),
            ConfigPayload::Typed {
                type_name: CentralAirConditionerConfig::equipment_type_name().to_string(),
                version: 1,
                data: serde_json::json!({ "zone_id": zone.clone() }),
            },
        );
        let mut eq = registry
            .create("Air Conditioner", cfg.clone())
            .expect("the typed AC constructs");
        let err = eq
            .init(&cfg, &env)
            .expect_err("typed malformed zone_id must fail init");
        let message = err.to_string();
        assert!(
            message.contains("zone_id")
                && message.contains(&name)
                && message.contains(&format!("'{zone}'")),
            "typed {label}: the error must name the key, value, and equipment, got: {message}"
        );
    }
}

/// Typed equipment that deserializes its config before resolving its served
/// zone must still report the malformed zone with the instance's context.
#[test]
fn malformed_typed_zone_id_keeps_context_through_heating_equipment_init() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let mut cfg = EquipmentConfig::from_typed(
        "Bedroom Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            zone_id: Some(1),
            capacity_w: 1_500.0,
            eir: 1.0,
            ..ElectricBaseboardConfig::default()
        },
    )
    .expect("the base typed config is valid");
    let ConfigPayload::Typed { data, .. } = &mut cfg.payload else {
        unreachable!("from_typed creates a typed payload")
    };
    data["zone_id"] = serde_json::json!("bad");

    let mut equipment = EquipmentRegistry::new()
        .create("Electric Baseboard", cfg.clone())
        .expect("the infallible constructor accepts the config");
    let err = equipment
        .init(&cfg, &env)
        .expect_err("a malformed typed zone_id must fail init");
    let message = err.to_string();
    assert!(
        message.contains("zone_id")
            && message.contains("Bedroom Baseboard")
            && message.contains("'\"bad\"'"),
        "the error must name the key, received value, and equipment instance, got: {message}"
    );
}

/// An integral JSON float is the same zone number as its integer spelling,
/// through the concrete typed schema as well as the shared zone parser.
#[test]
fn integral_float_typed_zone_id_is_accepted_through_equipment_init() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let mut cfg = EquipmentConfig::from_typed(
        "Bedroom Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            zone_id: Some(1),
            capacity_w: 1_500.0,
            eir: 1.0,
            ..ElectricBaseboardConfig::default()
        },
    )
    .expect("the base typed config is valid");
    let ConfigPayload::Typed { data, .. } = &mut cfg.payload else {
        unreachable!("from_typed creates a typed payload")
    };
    data["zone_id"] = serde_json::json!(1.0);

    let mut equipment = EquipmentRegistry::new()
        .create("Electric Baseboard", cfg.clone())
        .expect("the infallible constructor accepts the config");
    equipment
        .init(&cfg, &env)
        .expect("an integral JSON float zone remains valid through typed initialization");
}

/// Real infallible constructors across HVAC, ventilation, and water heating
/// warn when they leave a malformed zone unresolved, and init then rejects it.
#[test]
fn equipment_constructors_warn_on_malformed_zone_ids_before_init_rejects() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let registry = EquipmentRegistry::new();
    let subscriber = WarningCapture::new("malformed zone_id");
    let _guard = subscriber.install();
    let config = |class: &str, zone: Option<hares_equipment::config::ConfigValue>| {
        let data = zone
            .into_iter()
            .map(|zone| ("zone_id".to_string(), zone))
            .collect();
        EquipmentConfig::raw(class.to_string(), class.to_string(), data)
    };
    let warning_count = || subscriber.count();

    for (class, zone) in [
        ("Electric Baseboard", None),
        (
            "HRV",
            Some(hares_equipment::config::ConfigValue::Float(1.0)),
        ),
    ] {
        registry
            .create(class, config(class, zone))
            .expect("absent and valid zones construct without an error");
    }
    assert_eq!(
        warning_count(),
        0,
        "absent and valid zones need no constructor warning"
    );

    for class in [
        "Electric Baseboard",
        "HRV",
        "Electric Resistance Water Heater",
        "Tankless Water Heater",
    ] {
        let cfg = config(
            class,
            Some(hares_equipment::config::ConfigValue::Text(
                "bad".to_string(),
            )),
        );
        let before = warning_count();
        let mut equipment = registry
            .create(class, cfg.clone())
            .expect("the infallible constructor accepts a malformed zone");
        assert_eq!(
            warning_count(),
            before + 1,
            "{class}: its constructor must report the unresolved malformed zone"
        );
        let err = equipment
            .init(&cfg, &env)
            .expect_err("subsequent init must reject the malformed zone");
        let message = err.to_string();
        assert!(
            message.contains("zone_id")
                && message.contains(class)
                && message.contains("'Text(\"bad\")'"),
            "{class}: init must name the key, value, and equipment, got: {message}"
        );
    }

    let class = "Tankless Water Heater";
    let cfg = EquipmentConfig::with_payload(
        class.to_string(),
        class.to_string(),
        ConfigPayload::Typed {
            type_name: class.to_string(),
            version: 1,
            data: serde_json::json!({ "fuel_type": "Gas", "zone_id": "bad" }),
        },
    );
    let before = warning_count();
    let mut equipment = registry
        .create(class, cfg.clone())
        .expect("the tankless constructor accepts a malformed zone without panicking");
    assert_eq!(
        warning_count(),
        before + 1,
        "the tankless constructor must report the unresolved malformed zone"
    );
    let err = equipment
        .init(&cfg, &env)
        .expect_err("subsequent tankless init must reject the malformed zone");
    let message = err.to_string();
    assert!(
        message.contains("zone_id") && message.contains(class) && message.contains("'\"bad\"'"),
        "tankless init must name the key, value, and equipment, got: {message}"
    );
}

/// Malformed raw `duct_zone_id`/`basement_zone_id` keys and malformed nested
/// typed `duct.duct_zone_id`/`ducts.duct_zone_id` fields fail equipment `init`
/// naming the key, received value, and equipment, while schema-valid nested
/// typed duct zones (integer and integral float) route duct thermal losses to
/// the configured duct zone.
#[test]
fn malformed_duct_and_basement_zone_ids_fail_equipment_init() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let registry = EquipmentRegistry::new();

    for (key, name) in [
        ("duct_zone_id", "Duct AC"),
        ("basement_zone_id", "Basement AC"),
    ] {
        let cfg = EquipmentConfig::raw(
            name.to_string(),
            "Air Conditioner".to_string(),
            std::collections::HashMap::from([
                (
                    "zone_id".to_string(),
                    hares_equipment::config::ConfigValue::Float(1.0),
                ),
                (
                    key.to_string(),
                    hares_equipment::config::ConfigValue::Float(0.0),
                ),
            ]),
        );
        let mut eq = registry
            .create("Air Conditioner", cfg.clone())
            .expect("the AC constructs");
        let err = eq
            .init(&cfg, &env)
            .expect_err("a malformed raw zone id key must fail init");
        let message = err.to_string();
        assert!(
            message.contains(key) && message.contains(name) && message.contains("'0'"),
            "{key}: the error must name the key, value, and equipment, got: {message}"
        );
    }

    let typed_cases: Vec<(&str, &str, &str, serde_json::Value)> = vec![
        (
            "Air Conditioner",
            CentralAirConditionerConfig::equipment_type_name(),
            "duct",
            serde_json::json!({
                "zone_id": 1,
                "capacity_w": 10000.0,
                "eir": 0.25,
                "setpoint": {},
                "duct": {
                    "duct_zone_type": "attic_vented",
                    "duct_house_volume_m3": 500.0,
                    "duct_supply_leakage_frac": 0.05,
                    "duct_return_leakage_frac": 0.03,
                    "duct_supply_ua_w_k": 20.0,
                    "duct_return_ua_w_k": 10.0,
                    "duct_supply_area_m2": 20.0,
                    "duct_return_area_m2": 10.0,
                    "duct_supply_r_m2_k_w": 1.0,
                    "duct_return_r_m2_k_w": 1.0
                }
            }),
        ),
        (
            "ASHP Heater",
            HeatPumpHeaterConfig::equipment_type_name(),
            "duct",
            serde_json::json!({
                "zone_id": 1,
                "heating_capacity_w": 10000.0,
                "heating_eir": 0.35,
                "backup_capacity_w": 5000.0,
                "setpoint": {},
                "duct": {
                    "duct_zone_type": "attic_vented",
                    "duct_house_volume_m3": 500.0,
                    "duct_supply_leakage_frac": 0.05,
                    "duct_return_leakage_frac": 0.03,
                    "duct_supply_ua_w_k": 20.0,
                    "duct_return_ua_w_k": 10.0,
                    "duct_supply_area_m2": 20.0,
                    "duct_return_area_m2": 10.0,
                    "duct_supply_r_m2_k_w": 1.0,
                    "duct_return_r_m2_k_w": 1.0
                }
            }),
        ),
        (
            "ASHP Cooler",
            HeatPumpCoolerConfig::equipment_type_name(),
            "duct",
            serde_json::json!({
                "zone_id": 1,
                "cooling_capacity_w": 10000.0,
                "cooling_eir": 0.28,
                "setpoint": {},
                "duct": {
                    "duct_zone_type": "attic_vented",
                    "duct_house_volume_m3": 500.0,
                    "duct_supply_leakage_frac": 0.05,
                    "duct_return_leakage_frac": 0.03,
                    "duct_supply_ua_w_k": 20.0,
                    "duct_return_ua_w_k": 10.0,
                    "duct_supply_area_m2": 20.0,
                    "duct_return_area_m2": 10.0,
                    "duct_supply_r_m2_k_w": 1.0,
                    "duct_return_r_m2_k_w": 1.0
                }
            }),
        ),
        (
            "Gas Furnace",
            GasFurnaceConfig::equipment_type_name(),
            "ducts",
            serde_json::json!({
                "zone_id": 1,
                "capacity_w": 12000.0,
                "afue": 0.85,
                "setpoint": {},
                "ducts": {
                    "duct_zone_type": "attic_vented",
                    "duct_house_volume_m3": 500.0,
                    "duct_supply_leakage_frac": 0.05,
                    "duct_return_leakage_frac": 0.03,
                    "duct_supply_ua_w_k": 20.0,
                    "duct_return_ua_w_k": 10.0,
                    "duct_supply_area_m2": 20.0,
                    "duct_return_area_m2": 10.0,
                    "duct_supply_r_m2_k_w": 1.0,
                    "duct_return_r_m2_k_w": 1.0
                }
            }),
        ),
        (
            "Electric Furnace",
            ElectricFurnaceConfig::equipment_type_name(),
            "ducts",
            serde_json::json!({
                "zone_id": 1,
                "capacity_w": 12000.0,
                "eir": 1.0,
                "setpoint": {},
                "ducts": {
                    "duct_zone_type": "attic_vented",
                    "duct_house_volume_m3": 500.0,
                    "duct_supply_leakage_frac": 0.05,
                    "duct_return_leakage_frac": 0.03,
                    "duct_supply_ua_w_k": 20.0,
                    "duct_return_ua_w_k": 10.0,
                    "duct_supply_area_m2": 20.0,
                    "duct_return_area_m2": 10.0,
                    "duct_supply_r_m2_k_w": 1.0,
                    "duct_return_r_m2_k_w": 1.0
                }
            }),
        ),
    ];

    for (class, type_name, container, base) in &typed_cases {
        // Schema-valid nested duct_zone_id (integer and integral float) must
        // route duct losses to zone 2, evidenced by a zone-2 thermal port.
        for valid_zone in [serde_json::json!(2), serde_json::json!(2.0)] {
            let mut data = base.clone();
            data[container]["duct_zone_id"] = valid_zone.clone();
            let cfg = EquipmentConfig::with_payload(
                format!("Valid {class}"),
                (*class).to_string(),
                ConfigPayload::Typed {
                    type_name: (*type_name).to_string(),
                    version: 1,
                    data,
                },
            );
            let mut eq = registry
                .create(class, cfg.clone())
                .unwrap_or_else(|err| panic!("{class} constructs: {err}"));
            eq.init(&cfg, &env).unwrap_or_else(|err| {
                panic!("{class} with nested duct_zone_id={valid_zone} inits: {err}")
            });
            let has_zone_2_thermal_port = eq.ports().iter().any(|port| {
                port.port_type == PortType::Thermal && port.zone == Some(hares_types::ZoneId(2))
            });
            assert!(
                has_zone_2_thermal_port,
                "{class} with nested {container}.duct_zone_id={valid_zone} must route duct \
                 losses to zone 2; ports: {:?}",
                eq.ports()
            );
        }

        // Malformed or zero nested duct_zone_id must fail closed.
        for value in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(70_000),
            serde_json::json!("bad"),
            serde_json::json!(true),
            serde_json::json!([1]),
            serde_json::json!({ "zone": 1 }),
        ] {
            let name = format!("Typed {class}");
            let mut data = base.clone();
            data[container]["duct_zone_id"] = value.clone();
            let cfg = EquipmentConfig::with_payload(
                name.clone(),
                (*class).to_string(),
                ConfigPayload::Typed {
                    type_name: (*type_name).to_string(),
                    version: 1,
                    data,
                },
            );
            let mut eq = registry
                .create(class, cfg.clone())
                .expect("typed equipment constructs");
            let err = eq
                .init(&cfg, &env)
                .expect_err("a malformed nested duct_zone_id must fail init");
            let message = err.to_string();
            assert!(
                message.contains("duct_zone_id")
                    && message.contains(&name)
                    && message.contains(&format!("'{value}'")),
                "{class} {container}.duct_zone_id={value}: the error must name the key, value, \
                 and equipment, got: {message}"
            );
        }
    }
}

/// OS-HPXML samples covering every HPXML-reachable HVAC and water heater
/// class.
const ZONE_SWEEP_SAMPLES: &[&str] = &[
    "base.xml",
    "base-hvac-elec-resistance-only.xml",
    "base-hvac-boiler-gas-only.xml",
    "base-hvac-boiler-elec-only.xml",
    "base-hvac-furnace-elec-only.xml",
    "base-hvac-room-ac-only.xml",
    "base-hvac-air-to-air-heat-pump-1-speed.xml",
    "base-hvac-mini-split-heat-pump-ducted.xml",
    "base-hvac-autosize-ground-to-air-heat-pump-cooling-only.xml",
    "base-hvac-autosize-ground-to-air-heat-pump-heating-only.xml",
    "base-dhw-tank-gas.xml",
    "base-dhw-tank-heat-pump.xml",
    "base-dhw-tankless-electric.xml",
    "base-dhw-indirect.xml",
];

fn is_zoned_class(spec: &hares_input::EquipmentSpec) -> bool {
    let name = spec.name.as_str();
    name.contains("Furnace")
        || name.contains("Baseboard")
        || name.contains("Boiler")
        || name.contains("Heater")
        || name.contains("Cooler")
        || name.contains("Air Conditioner")
        || name == "Room AC"
        || name == "Indirect Tank"
}

/// Every HVAC and water heater class, configured with no zone_id and no
/// location and initialised outside a dwelling (no zone map), fails init
/// with an error naming the unit and its missing zone.
#[test]
fn hvac_and_water_heaters_without_a_zone_fail_init() {
    let env = Dwelling::from_config(bldg0000007_config())
        .expect("dwelling builds")
        .latest_env()
        .clone();
    let registry = EquipmentRegistry::new();
    let defaults =
        DefaultsStore::load(&project_root().join("python/hares/defaults")).expect("defaults load");
    let mut classes = std::collections::BTreeSet::new();
    for sample in ZONE_SWEEP_SAMPLES {
        let path = project_root()
            .join("vendors/OCHRE/test/OS-HPXML Sample Files")
            .join(sample);
        let xml = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("{sample} readable: {err}"))
            .replace(
                "<StateCode>CO</StateCode>",
                "<StateCode>CO</StateCode><Latitude>39.7</Latitude><Longitude>-105.0</Longitude>",
            );
        let building =
            parse_building(&xml).unwrap_or_else(|err| panic!("{sample} parses: {err:?}"));
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &defaults,
            None,
            &mut Vec::new(),
        )
        .unwrap_or_else(|err| panic!("{sample} resolves: {err:?}"));
        for spec in specs.iter().filter(|spec| is_zoned_class(spec)) {
            let mut cfg = spec
                .typed_config
                .clone()
                .unwrap_or_else(|| panic!("{sample}: {} carries a typed config", spec.name));
            if let ConfigPayload::Typed { data, .. } = &mut cfg.payload {
                data["zone_id"] = serde_json::Value::Null;
                if data.get("zone_type").is_some() {
                    data["zone_type"] = serde_json::Value::Null;
                }
                // The dwelling's loop allocator assigns every resolved
                // boiler's loop id before init; mirror it so the failure
                // under test is the missing zone, not the missing id.
                if data.get("loop_id").is_some() {
                    data["loop_id"] = serde_json::Value::Number(1.into());
                }
            }
            let mut eq = registry
                .create(&cfg.ochre_class, cfg.clone())
                .unwrap_or_else(|err| panic!("{sample}: {} constructs: {err}", spec.name));
            let err = eq
                .init(&cfg, &env)
                .err()
                .unwrap_or_else(|| panic!("{sample}: {} with no zone must fail init", spec.name));
            let message = err.to_string();
            assert!(
                message.contains(&cfg.name) && message.contains("zone"),
                "{sample}: {} must fail naming itself and its zone, got: {message}",
                spec.name
            );
            classes.insert(spec.name.clone());
        }
    }
    for class in [
        "Gas Furnace",
        "Electric Furnace",
        "Electric Baseboard",
        "Gas Boiler",
        "Electric Boiler",
        "Air Conditioner",
        "Room AC",
        "ASHP Heater",
        "ASHP Cooler",
        "MSHP Heater",
        "MSHP Cooler",
        "GSHP Heater",
        "GSHP Cooler",
        "Gas Water Heater",
        "Heat Pump Water Heater",
        "Tankless Water Heater",
        "Indirect Tank",
    ] {
        assert!(
            classes.contains(class),
            "the sweep must cover {class}; covered: {classes:?}"
        );
    }
}

/// Each HVAC unit's equivalent-battery maximum energy over the run, by unit
/// name, with the HVAC zone_ids cleared from the resolved specs when
/// `clear_zone_ids` is set, and the building's temperature capacitance
/// multiplier replaced by `multiplier` when given.
fn hvac_ebm_max_energy(clear_zone_ids: bool, multiplier: Option<f64>) -> Vec<(String, Vec<f64>)> {
    // A Connecticut home with a gas boiler, in January: the boiler heats.
    let fixture_dir = project_root().join("tests/fixtures/resstock/2025.1/bldg0000002");
    let mut config = bldg0000007_config();
    config.hpxml = InputSource::Path(fixture_dir.join("home.xml"));
    config.schedule = Some(InputSource::Path(fixture_dir.join("in.schedules.csv")));
    config.weather = WeatherInput::Path(
        project_root().join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"),
    );
    config.settings.sim_config.start_time = FixedOffset::west_opt(5 * 3600)
        .expect("UTC-5 offset is valid")
        .with_ymd_and_hms(2018, 1, 15, 0, 0, 0)
        .unwrap();
    // One-minute steps run the thermostat's on/off cycling rather than the
    // ideal-capacity hold of coarse steps, so the boiler enters its heating
    // mode, where the equivalent battery reports the zone's energy bounds.
    config.settings.sim_config.duration = Duration::hours(2);
    config.settings.sim_config.time_res = Duration::seconds(60);
    // The fixture states OS-HPXML's 7.0; a replaced multiplier goes into a
    // copy of its HPXML.
    let edited = tempfile::tempdir().expect("temp dir");
    if let Some(multiplier) = multiplier {
        let xml =
            std::fs::read_to_string(config.hpxml.path().expect("the config's HPXML is a path"))
                .expect("HPXML readable");
        let stated = "<TemperatureCapacitanceMultiplier>7.0</TemperatureCapacitanceMultiplier>";
        assert!(xml.contains(stated), "the fixture states its multiplier");
        config.hpxml = InputSource::Path(edited.path().join("home.xml"));
        std::fs::write(
            config.hpxml.path().expect("the edited config's HPXML is a path"),
            xml.replacen(
                stated,
                &format!("<TemperatureCapacitanceMultiplier>{multiplier}</TemperatureCapacitanceMultiplier>"),
                1,
            ),
        )
        .expect("write HPXML");
    }
    // The zone clearing rides the override channel: the HVAC equipment's
    // names resolved from the fixture (the standalone resolve reads the
    // same HPXML the build does), each typed config merging a null
    // zone_id, the descriptor's zone resolved from its declared zone.
    if clear_zone_ids {
        let building =
            hares_input::parse_hpxml(config.hpxml.path().expect("the config's HPXML is a path"))
                .expect("HPXML readable");
        let defaults =
            hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
                .expect("the defaults load");
        let mut warnings = Vec::new();
        let specs = hares_input::hpxml::equipment::resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &defaults,
            None,
            &mut warnings,
        )
        .expect("the fixture's equipment resolves");
        let mut overrides = serde_json::Map::new();
        for spec in specs.iter().filter(|spec| {
            !spec.name.contains("Water Heater")
                && [
                    "Heater",
                    "Cooler",
                    "Air Conditioner",
                    "Room AC",
                    "Furnace",
                    "Boiler",
                    "Baseboard",
                ]
                .iter()
                .any(|class| spec.name.contains(class))
        }) {
            overrides.insert(
                spec.instance_name
                    .clone()
                    .unwrap_or_else(|| spec.name.clone()),
                serde_json::json!({ "zone_id": serde_json::Value::Null }),
            );
        }
        assert!(
            !overrides.is_empty(),
            "the fixture must carry HVAC to clear"
        );
        config.settings.overrides = Some(serde_json::Value::Object(overrides));
    }
    let blueprint =
        hares_core::dwelling::DwellingBlueprintBuilder::from_config(config).expect("blueprint");
    let mut dwelling = blueprint.build().expect("dwelling builds");
    let units: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|eq| {
            let end_use = &eq.descriptor().end_use;
            *end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING
        })
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    let mut series: Vec<(String, Vec<f64>)> = units
        .iter()
        .map(|name| (name.clone(), Vec::new()))
        .collect();
    for _ in 0..120 {
        dwelling.step().expect("fixture steps");
        for (name, values) in &mut series {
            let eq = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == *name)
                .expect("unit stays in the dwelling");
            values.push(
                eq.telemetry()
                    .get(hares_types::telemetry_keys::EBM_MAX_ENERGY_KWH)
                    .expect("HVAC registers the equivalent-battery keys"),
            );
        }
    }
    series
}

/// An HVAC unit with no zone_id serves the conditioned zone, so the
/// dwelling hands it that zone's capacitance: its equivalent-battery energy
/// bounds equal those of the same unit naming the zone explicitly, and are
/// nonzero (a missing capacitance leaves them at 0).
#[test]
fn hvac_without_a_zone_id_takes_the_conditioned_zone_capacitance() {
    let explicit = hvac_ebm_max_energy(false, None);
    let implicit = hvac_ebm_max_energy(true, None);
    assert!(!explicit.is_empty(), "the fixture must carry HVAC");
    assert!(
        explicit
            .iter()
            .any(|(_, values)| values.iter().any(|v| *v > 0.0)),
        "a unit must reach a heating or cooling mode in the run, got {explicit:?}"
    );
    assert_eq!(
        implicit, explicit,
        "a unit with no zone_id must carry the conditioned zone's capacitance"
    );
}

/// The equivalent battery holds the conditioned zone's capacitance with its
/// temperature capacitance multiplier, the capacitance the thermal solver
/// integrates (OCHRE's reads the same, `ochre/Equipment/HVAC.py:625-640`):
/// a unit's largest maximum energy over the run at OS-HPXML's default 7 is
/// seven times its value at 1.
#[test]
fn the_equivalent_battery_holds_the_multiplied_zone_capacitance() {
    let peak = |series: &[(String, Vec<f64>)]| -> f64 {
        series
            .iter()
            .flat_map(|(_, values)| values.iter().copied())
            .fold(0.0, f64::max)
    };
    let at_one = peak(&hvac_ebm_max_energy(false, Some(1.0)));
    let at_default = peak(&hvac_ebm_max_energy(false, None));
    assert!(at_one > 0.0, "a unit must reach a heating or cooling mode");
    assert!(
        (at_default / at_one - 7.0).abs() < 1e-9,
        "{at_default} kWh at the default against {at_one} kWh at 1"
    );
}

/// A home whose HPXML has neither a ClimateZoneIECC nor a water heater
/// location takes its IECC zone from the weather station, as OS-HPXML
/// does, and the water heater default follows that zone: `base.xml` has a
/// conditioned basement, which IECC 5B picks, while IECC 1A has only
/// garage and conditioned space in its hierarchy.
#[test]
fn water_heater_default_follows_the_weather_station_climate_zone() {
    let sample = project_root().join("vendors/OCHRE/test/OS-HPXML Sample Files/base.xml");
    let xml = std::fs::read_to_string(&sample).expect("base.xml readable");
    let without = |xml: &str, open: &str, close: &str| {
        let start = xml.find(open).expect("element present");
        let end = start + xml[start..].find(close).expect("element closed") + close.len();
        format!("{}{}", &xml[..start], &xml[end..])
    };
    let xml = without(&xml, "<ClimateZoneIECC>", "</ClimateZoneIECC>");
    let system = xml
        .find("<WaterHeatingSystem>")
        .expect("base.xml has a water heater");
    let xml = format!(
        "{}{}",
        &xml[..system],
        without(&xml[system..], "<Location>", "</Location>")
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    std::fs::write(&hpxml_path, xml).expect("write edited HPXML");

    for (weather, zone, _expected) in [
        (
            "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw",
            "5B",
            "basement - conditioned",
        ),
        (
            "tests/fixtures/resstock/2024.2/weather/G1200860.epw",
            "1A",
            "conditioned space",
        ),
    ] {
        let mut config = bldg0000007_config();
        config.hpxml = InputSource::Path(hpxml_path.clone());
        config.schedule = None;
        config.weather = WeatherInput::Path(project_root().join(weather));
        let builder = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config)
            .unwrap_or_else(|err| panic!("{weather}: blueprint builds: {err}"));
        let warnings = builder
            .build()
            .unwrap_or_else(|err| panic!("{weather}: dwelling builds: {err}"))
            .take_warnings();
        assert!(
            warnings.iter().any(|w| w
                .message
                .contains(&format!("IECC zone {zone} derived from weather station"))),
            "{weather}: the derived zone must be a warning, got {warnings:?}"
        );
    }
}

/// The per-step observations of one real HPXML ducted-dwelling run, plus its
/// run-level duct-loss metric and any requested envelope-report columns.
struct DuctZoneObservations {
    /// The signed sensible total the thermal solver deposited into modeled
    /// unconditioned duct zones (the `DuctLoss` category) each step.
    duct_loss_w: Vec<f64>,
    /// The served conditioned zone's delivered heating (`HvacHeating`) and
    /// cooling (`HvacCooling`, negative) each step. `served_cooling_w` is the
    /// sensible net the zone receives; the coil's latent removal reaches the
    /// zone through the humidity port and is carried by
    /// `equipment_latent_cooling_w` below.
    served_heating_w: Vec<f64>,
    served_cooling_w: Vec<f64>,
    /// The ducted HVAC equipment's reported post-DSE thermal output each step.
    equipment_output_w: Vec<f64>,
    /// The ducted heating equipment's reported served-zone latent gain each
    /// step, complementing the sensible-only solver gain.
    equipment_heating_latent_w: Vec<f64>,
    /// The ducted HVAC equipment's reported post-DSE latent cooling each step
    /// (negative when cooling). This is the conditioned delivery after the
    /// duct zone's latent share, complementing the sensible-only solver gain.
    equipment_latent_cooling_w: Vec<f64>,
    /// The ducted HVAC equipment's live duct-infiltration sensible telemetry
    /// each step, summed over the heating and cooling equipment. A non-zero
    /// value proves the dynamic Tier-2 duct model is active.
    equipment_duct_infiltration_w: Vec<f64>,
    /// The run's `envelope_loads_kwh.duct_loss_kwh` (metrics were requested).
    envelope_duct_loss_kwh: f64,
    /// The unconditioned thermal port the built ducted HVAC declares.
    duct_zone_id: Option<ZoneId>,
    /// Equipment-port delivery into each modeled zone over the run.
    zone_delivered_wh: Vec<(ZoneId, f64)>,
    /// The Indoor net-sensible balance before any jacket-loss term. The
    /// garage-water-heater reporting case compares the emitted column against
    /// this direct-injection total.
    indoor_net_sensible_without_jacket_w: Vec<f64>,
    /// The solver's all-zone jacket-loss total each step.
    jacket_loss_w: Vec<f64>,
    /// The `"Duct Loss Heat Gain - Indoor (W)"` column, when the report
    /// verbosity emitted it.
    duct_loss_column_w: Option<Vec<f64>>,
    /// The `"Net Sensible Heat Gain - Indoor (W)"` column, when emitted.
    net_sensible_column_w: Option<Vec<f64>>,
}

/// Build one real ResStock dwelling, step it for `hours` at 1 h resolution,
/// and observe the signed duct-zone deposition, the served zone's delivery,
/// the ducted equipment's post-DSE output, the duct-loss metric, and the
/// requested envelope-report columns.
fn observe_duct_zone_run(
    bldg: &str,
    weather: &str,
    utc_offset_hours: i32,
    month: u32,
    day: u32,
    hours: i64,
    report_verbosity: Option<u8>,
) -> DuctZoneObservations {
    let fixture_dir = project_root()
        .join("tests/fixtures/resstock/2025.1")
        .join(bldg);
    let output_dir = report_verbosity.map(|_| tempfile::tempdir().expect("temp dir"));
    let csv_path = output_dir
        .as_ref()
        .map(|dir| dir.path().join("duct_zone_run.csv"));

    // The shared ResStock base config carries the defaults tree, the seed
    // and the output chunking; each case overrides its fixture, weather,
    // window and report.
    let mut config = bldg0000007_config();
    config.hpxml = InputSource::Path(fixture_dir.join("home.xml"));
    config.schedule = Some(InputSource::Path(fixture_dir.join("in.schedules.csv")));
    config.weather = WeatherInput::Path(
        project_root()
            .join("tests/fixtures/resstock/2025.1/weather")
            .join(weather),
    );
    config.settings.sim_config.start_time = FixedOffset::west_opt(utc_offset_hours * 3600)
        .expect("a valid UTC offset")
        .with_ymd_and_hms(2018, month, day, 0, 0, 0)
        .unwrap();
    config.settings.sim_config.duration = Duration::hours(hours);
    config.settings.sim_config.time_res = Duration::minutes(60);
    config.settings.sim_config.metrics = true;
    config.settings.sim_config.reports = report_verbosity
        .zip(csv_path.as_ref())
        .map(|(verbosity, path)| {
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(verbosity),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Csv {
                    path: path.clone(),
                    overwrite: false,
                },
            }]
        })
        .unwrap_or_default();

    let mut dwelling = Dwelling::from_config(config).expect("the fixture builds a dwelling");
    let duct_zone_id = dwelling
        .equipment()
        .iter()
        .filter(|eq| {
            let end_use = &eq.descriptor().end_use;
            *end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING
        })
        .flat_map(|eq| eq.ports().iter())
        .filter(|port| port.port_type == PortType::Thermal)
        .filter_map(|port| port.zone)
        .find(|zone| *zone != ZoneId(1));
    let mut observations = DuctZoneObservations {
        duct_loss_w: Vec::with_capacity(hours as usize),
        served_heating_w: Vec::with_capacity(hours as usize),
        served_cooling_w: Vec::with_capacity(hours as usize),
        equipment_output_w: Vec::with_capacity(hours as usize),
        equipment_heating_latent_w: Vec::with_capacity(hours as usize),
        equipment_latent_cooling_w: Vec::with_capacity(hours as usize),
        equipment_duct_infiltration_w: Vec::with_capacity(hours as usize),
        envelope_duct_loss_kwh: 0.0,
        duct_zone_id,
        zone_delivered_wh: Vec::new(),
        indoor_net_sensible_without_jacket_w: Vec::with_capacity(hours as usize),
        jacket_loss_w: Vec::with_capacity(hours as usize),
        duct_loss_column_w: None,
        net_sensible_column_w: None,
    };
    for _ in 0..hours {
        dwelling.step().expect("the fixture steps");
        let gains = dwelling.thermal_solver().component_gains();
        observations.duct_loss_w.push(gains.duct_loss_w);
        observations.indoor_net_sensible_without_jacket_w.push(
            gains.window_solar_w
                + gains.infiltration_w
                + gains.ventilation_w
                + gains.natural_ventilation_w
                + gains.internal_gain_w
                + gains.hvac_heating_w.max(0.0)
                + gains.hvac_cooling_w,
        );
        observations.jacket_loss_w.push(gains.jacket_loss_w);
        observations.served_heating_w.push(gains.hvac_heating_w);
        observations.served_cooling_w.push(gains.hvac_cooling_w);
        observations.equipment_output_w.push(
            dwelling
                .equipment()
                .iter()
                .filter(|eq| {
                    let end_use = &eq.descriptor().end_use;
                    *end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING
                })
                .filter_map(|eq| eq.core_output().flows.thermal_output_w)
                .sum(),
        );
        observations.equipment_heating_latent_w.push(
            dwelling
                .equipment()
                .iter()
                .filter(|eq| {
                    let end_use = &eq.descriptor().end_use;
                    *end_use == EndUse::HVAC_HEATING
                })
                .filter_map(|eq| {
                    eq.telemetry()
                        .get(hares_types::telemetry_keys::HEATING_LATENT_W)
                })
                .sum(),
        );
        observations.equipment_latent_cooling_w.push(
            dwelling
                .equipment()
                .iter()
                .filter(|eq| {
                    let end_use = &eq.descriptor().end_use;
                    *end_use == EndUse::HVAC_COOLING
                })
                .filter_map(|eq| eq.core_output().flows.latent_cooling_w)
                .sum(),
        );
        observations.equipment_duct_infiltration_w.push(
            dwelling
                .equipment()
                .iter()
                .filter(|eq| {
                    let end_use = &eq.descriptor().end_use;
                    *end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING
                })
                .filter_map(|eq| {
                    eq.telemetry()
                        .get(hares_types::telemetry_keys::DUCT_INFILTRATION_W)
                })
                .sum(),
        );
    }
    let result = dwelling.finish().expect("the fixture finishes");
    observations.envelope_duct_loss_kwh = result
        .metrics
        .as_ref()
        .and_then(|metrics| metrics.envelope_loads_kwh.as_ref())
        .expect("the run requested metrics and produced envelope loads")
        .duct_loss_kwh;
    observations.zone_delivered_wh = result
        .health
        .energy_closure
        .zones
        .iter()
        .map(|row| (row.zone, row.delivered_end_use_wh))
        .collect();
    if let Some(path) = &csv_path {
        observations.duct_loss_column_w = csv_column(path, "Duct Loss Heat Gain - Indoor (W)");
        observations.net_sensible_column_w =
            csv_column(path, "Net Sensible Heat Gain - Indoor (W)");
    }
    observations
}

/// One column's numeric values from a CSV report, by header name, or `None`
/// when the report's schema does not carry the column.
fn csv_column(path: &PathBuf, name: &str) -> Option<Vec<f64>> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_path(path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let index = reader
        .headers()
        .expect("the report carries a header")
        .iter()
        .position(|column| column == name)?;
    Some(
        reader
            .records()
            .map(|record| {
                record
                    .expect("the report row parses")
                    .get(index)
                    .and_then(|field| field.parse::<f64>().ok())
                    .unwrap_or_else(|| panic!("column '{name}' carries a numeric value"))
            })
            .collect(),
    )
}

/// HPXML-built ducted HVAC deposits signed duct losses into the modeled
/// unconditioned duct zone: the duct zone gains heat while the furnace or
/// heat pump heats and loses heat while it cools. Exercised on the real
/// ResStock furnace + central AC and air-source heat pump paths.
#[test]
fn unconditioned_duct_zone_receives_signed_duct_loss() {
    // Neither fixture has other equipment delivering heat into its duct
    // zone. That zone's metered delivery must therefore equal the aggregate
    // DuctLoss integral, not merely coexist with a nonzero total that could
    // have landed in the conditioned zone.
    let assert_duct_zone_delivery = |run: &DuctZoneObservations, label: &str| {
        let duct_zone = run
            .duct_zone_id
            .unwrap_or_else(|| panic!("{label}: the built HVAC declares no duct-zone port"));
        let expected_wh = run.duct_loss_w.iter().sum::<f64>();
        let actual_wh = run
            .zone_delivered_wh
            .iter()
            .find(|(zone, _)| *zone == duct_zone)
            .map(|(_, delivered)| *delivered)
            .unwrap_or_else(|| panic!("{label}: duct zone {duct_zone:?} has no delivery row"));
        assert!(
            (actual_wh - expected_wh).abs() <= 1e-9 * expected_wh.abs().max(1.0),
            "{label}: duct zone {duct_zone:?} received {actual_wh} Wh, but the signed \
             DuctLoss integral is {expected_wh} Wh; zone deliveries: {:?}",
            run.zone_delivered_wh
        );
    };

    // A gas furnace + central AC with ducts in a vented attic (Michigan).
    let winter = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 1, 15, 24, None);
    let summer = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 7, 15, 24, None);
    assert!(
        winter.duct_loss_w.iter().any(|w| *w > 1.0),
        "the attic duct zone must gain heat during the heating season, got {:?}",
        winter.duct_loss_w
    );
    assert!(
        summer.duct_loss_w.iter().any(|w| *w < -1.0),
        "the attic duct zone must lose heat during the cooling season, got {:?}",
        summer.duct_loss_w
    );
    assert_duct_zone_delivery(&winter, "furnace heating");
    assert_duct_zone_delivery(&summer, "central AC cooling");
    for (label, run) in [
        ("furnace heating", &winter),
        ("central AC cooling", &summer),
    ] {
        assert!(
            run.equipment_duct_infiltration_w
                .iter()
                .any(|w| w.abs() > 1e-9),
            "{label}: the single-zone HPXML dwelling must run the dynamic Tier-2 duct model \
             with live duct infiltration telemetry, got {:?}",
            run.equipment_duct_infiltration_w
        );
    }

    // An air-source heat pump with ducts in a vented crawlspace (Oregon).
    let ashp_winter =
        observe_duct_zone_run("bldg0442669", "G4100510_2018.csv", -8, 1, 15, 24, None);
    let ashp_summer =
        observe_duct_zone_run("bldg0442669", "G4100510_2018.csv", -8, 7, 15, 24, None);
    assert!(
        ashp_winter.duct_loss_w.iter().any(|w| *w > 1.0),
        "the crawlspace duct zone must gain heat during the heating season, got {:?}",
        ashp_winter.duct_loss_w
    );
    assert!(
        ashp_summer.duct_loss_w.iter().any(|w| *w < -1.0),
        "the crawlspace duct zone must lose heat during the cooling season, got {:?}",
        ashp_summer.duct_loss_w
    );
    assert_duct_zone_delivery(&ashp_winter, "ASHP heating");
    assert_duct_zone_delivery(&ashp_summer, "ASHP cooling");
    for (label, run) in [
        ("ASHP heating", &ashp_winter),
        ("ASHP cooling", &ashp_summer),
    ] {
        assert!(
            run.equipment_duct_infiltration_w
                .iter()
                .any(|w| w.abs() > 1e-9),
            "{label}: the single-zone HPXML heat pump must run the dynamic Tier-2 duct model \
             with live duct infiltration telemetry, got {:?}",
            run.equipment_duct_infiltration_w
        );
    }
}

/// The served conditioned zone receives the unit's reported net delivery,
/// while the modeled unconditioned duct zone receives the physical duct share.
/// The heating comparison includes the served-zone latent gain reported by the
/// heat pump heater, and the cooling comparison includes the coil's latent
/// removal, so both pin net sensible-plus-latent delivery at the tight bound.
#[test]
fn served_zone_receives_net_delivery() {
    // The air-source heat pump's heating split into the conditioned zone and
    // the crawlspace. Its heating telemetry carries the served latent gain the
    // sensible solver channel omits.
    let winter = observe_duct_zone_run("bldg0442669", "G4100510_2018.csv", -8, 1, 15, 24, None);
    let mut heating_steps = 0;
    let mut latent_heating_steps = 0;
    for ((duct, served), (output, latent)) in
        winter.duct_loss_w.iter().zip(&winter.served_heating_w).zip(
            winter
                .equipment_output_w
                .iter()
                .zip(&winter.equipment_heating_latent_w),
        )
    {
        if *duct <= 1.0 || *output <= 1.0 {
            continue;
        }
        let delivered = served + latent;
        assert!(
            (delivered - output).abs() <= 1e-6 * output.abs(),
            "the served zone's heating {served} W plus served latent {latent} W \
             must equal the unit's net output {output} W, not the full gross"
        );
        heating_steps += 1;
        latent_heating_steps += usize::from(latent.abs() > 1e-6);
    }
    assert!(
        heating_steps > 0,
        "the heating run must carry a duct-loss step"
    );
    assert!(
        latent_heating_steps > 0,
        "the compared heating steps must exercise the served latent term, not reduce to a \
         sensible-only assertion"
    );

    // The heat pump's cooling split into the conditioned zone and the
    // crawlspace: the served zone's sensible net plus the coil's latent
    // removal is the post-DSE delivery, and the duct zone carries the remainder.
    let summer = observe_duct_zone_run("bldg0442669", "G4100510_2018.csv", -8, 7, 15, 24, None);
    let mut cooling_steps = 0;
    let mut latent_cooling_steps = 0;
    for ((duct, served), (output, latent)) in
        summer.duct_loss_w.iter().zip(&summer.served_cooling_w).zip(
            summer
                .equipment_output_w
                .iter()
                .zip(&summer.equipment_latent_cooling_w),
        )
    {
        if *duct >= -1.0 || *output >= -1.0 {
            continue;
        }
        let delivered = served + latent;
        assert!(
            (delivered - output).abs() <= 1e-6 * output.abs(),
            "the served zone's cooling {served} W plus the coil's latent {latent} W \
             must equal the unit's post-DSE output {output} W, not the full gross"
        );
        cooling_steps += 1;
        latent_cooling_steps += usize::from(*latent < -1.0);
    }
    assert!(
        cooling_steps > 0,
        "the cooling run must carry a duct-loss step"
    );
    assert!(
        latent_cooling_steps > 0,
        "the compared cooling steps must exercise the latent term, not reduce to the old \
         sensible-only assertion"
    );
}

/// `envelope_loads_kwh.duct_loss_kwh` is the signed time-integral of the
/// "Duct Loss Heat Gain - Indoor (W)" producer: it matches the emitted column
/// at verbosity 6 and still accumulates the same producer surface at
/// verbosity 2, where the column is not emitted at all.
#[test]
fn duct_loss_metric_matches_the_signed_column_integral() {
    let verbose = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 1, 15, 24, Some(6));
    let column = verbose
        .duct_loss_column_w
        .as_ref()
        .expect("verbosity 6 emits the duct-loss column");
    // 1 h steps: kWh = Σ W · 1 h / 1000.
    let column_integral_kwh: f64 = column.iter().sum::<f64>() / 1000.0;
    assert!(
        column_integral_kwh > 0.0,
        "the heating run's duct-loss column must integrate positive, got {column_integral_kwh} kWh"
    );
    assert!(
        (verbose.envelope_duct_loss_kwh - column_integral_kwh).abs()
            <= 1e-9 * column_integral_kwh.abs(),
        "duct_loss_kwh {} must equal the emitted column's integral {column_integral_kwh} kWh",
        verbose.envelope_duct_loss_kwh
    );

    let cooling = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 7, 15, 24, Some(6));
    let cooling_column = cooling
        .duct_loss_column_w
        .as_ref()
        .expect("verbosity 6 emits the cooling duct-loss column");
    let cooling_integral_kwh: f64 = cooling_column.iter().sum::<f64>() / 1000.0;
    assert!(
        cooling_integral_kwh < 0.0,
        "the cooling run's duct-loss column must integrate negative, got {cooling_integral_kwh} kWh"
    );
    assert!(
        (cooling.envelope_duct_loss_kwh - cooling_integral_kwh).abs()
            <= 1e-9 * cooling_integral_kwh.abs(),
        "cooling duct_loss_kwh {} must preserve the emitted column's signed integral {cooling_integral_kwh} kWh",
        cooling.envelope_duct_loss_kwh
    );

    let terse = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 1, 15, 24, Some(2));
    assert!(
        terse.duct_loss_column_w.is_none(),
        "verbosity 2 must not emit the duct-loss column"
    );
    let solver_integral_kwh: f64 = terse.duct_loss_w.iter().sum::<f64>() / 1000.0;
    assert!(
        terse.envelope_duct_loss_kwh > 0.0,
        "the heating run's duct-loss metric must stay positive without the column"
    );
    assert!(
        (terse.envelope_duct_loss_kwh - solver_integral_kwh).abs()
            <= 1e-9 * solver_integral_kwh.abs(),
        "at verbosity 2 the metric {} must still equal the solver's signed duct-loss \
         integral {solver_integral_kwh} kWh",
        terse.envelope_duct_loss_kwh
    );
}

/// A garage water heater's jacket loss heats the garage, not the indoor zone.
/// The emitted Indoor net-sensible column therefore equals the indoor direct
/// injections without the solver's all-zone jacket-loss total.
#[test]
fn indoor_net_sensible_excludes_garage_water_heater_jacket_loss() {
    // This fixture's only jacket-loss producer is its garage water heater.
    let run = observe_duct_zone_run("bldg0000022", "G2600350_2018.csv", -5, 1, 15, 24, Some(5));
    let actual = run
        .net_sensible_column_w
        .as_ref()
        .expect("verbosity 5 emits the Indoor net-sensible column");
    let mut jacket_steps = 0;
    for ((actual, expected), jacket) in actual
        .iter()
        .zip(&run.indoor_net_sensible_without_jacket_w)
        .zip(&run.jacket_loss_w)
    {
        if *jacket <= 1.0 {
            continue;
        }
        jacket_steps += 1;
        assert!(
            (actual - expected).abs() <= 1e-9 * expected.abs().max(1.0),
            "Indoor net sensible {actual} W must exclude {jacket} W of garage jacket loss; \
             indoor direct injections are {expected} W"
        );
    }
    assert!(
        jacket_steps > 0,
        "the garage water heater must produce jacket loss during the run"
    );
}

/// Ductless and conditioned-space duct systems deposit no duct loss: a Room
/// AC (no duct configuration), a mini-split (ducts ignored), and an ASHP
/// whose only ducts sit inside conditioned space all leave the unconditioned
/// duct zones empty.
#[test]
fn ductless_and_conditioned_duct_systems_deposit_no_duct_loss() {
    for (label, bldg, weather, offset, month) in [
        ("Room AC", "bldg0000002", "G0900090_2018.csv", -5, 7),
        ("MSHP", "bldg0000006", "G1200860_2018.csv", -5, 7),
        (
            "conditioned-space ducts",
            "bldg0000004",
            "G4803030_2018.csv",
            -6,
            7,
        ),
    ] {
        let run = observe_duct_zone_run(bldg, weather, offset, month, 15, 24, None);
        assert!(
            run.served_heating_w.iter().any(|w| *w > 1.0)
                || run.served_cooling_w.iter().any(|w| *w < -1.0),
            "{label}: HVAC must operate during the run so the zero-duct-loss assertion is not \
             vacuous; heating={:?}, cooling={:?}",
            run.served_heating_w,
            run.served_cooling_w
        );
        assert!(
            run.duct_loss_w.iter().all(|w| *w == 0.0),
            "{label}: no unconditioned duct zone may receive DuctLoss, got {:?}",
            run.duct_loss_w
        );
        assert_eq!(
            run.envelope_duct_loss_kwh, 0.0,
            "{label}: the duct-loss metric must stay zero"
        );
    }
}

/// Active ducted HVAC units carrying an explicit per-season DSE override use
/// the Tier-1 outdoor-discard contract: the served zone receives the inverted
/// demand, the modeled duct zone receives zero, and the equipment reports the
/// discarded outdoor share on its own telemetry. Both the explicit override
/// and the unity control must pass per-equipment thermal consistency.
#[test]
fn explicit_dse_override_serves_solved_load_and_reports_outdoor_discard() {
    let run_with_override = |hpxml: PathBuf,
                             schedule: Option<PathBuf>,
                             weather: PathBuf,
                             offset_hours: i32,
                             month: u32,
                             equipment_name: &str,
                             overrides: serde_json::Value| {
        let mut config = bldg0000007_config();
        config.hpxml = InputSource::Path(hpxml);
        config.schedule = schedule.map(InputSource::Path);
        config.weather = WeatherInput::Path(weather);
        config.settings.sim_config.start_time = FixedOffset::west_opt(offset_hours * 3600)
            .expect("valid UTC offset")
            .with_ymd_and_hms(2018, month, 15, 0, 0, 0)
            .unwrap();
        config.settings.sim_config.duration = Duration::hours(12);
        config.settings.sim_config.time_res = Duration::minutes(60);
        config.settings.overrides = Some(overrides);

        let mut dwelling = Dwelling::from_config(config)
            .unwrap_or_else(|err| panic!("{equipment_name}: dwelling builds: {err}"));
        let mut served_w = Vec::with_capacity(12);
        let mut meter_w = Vec::with_capacity(12);
        let mut solver_duct_loss_w = Vec::with_capacity(12);
        let mut equip_duct_loss_w = Vec::with_capacity(12);
        for step in 0..12 {
            dwelling.step().unwrap_or_else(|err| {
                panic!("{equipment_name}: step {step} must pass validation: {err}")
            });
            let gains = dwelling.thermal_solver().component_gains();
            let unit = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == equipment_name)
                .unwrap_or_else(|| panic!("{equipment_name}: present in dwelling"));
            let is_cooling = unit.descriptor().end_use == EndUse::HVAC_COOLING;
            served_w.push(if is_cooling {
                gains.hvac_cooling_w
            } else {
                gains.hvac_heating_w
            });
            meter_w.push(
                unit.core_output()
                    .flows
                    .thermal_output_w
                    .unwrap_or_else(|| panic!("{equipment_name}: reports thermal_output_w")),
            );
            solver_duct_loss_w.push(gains.duct_loss_w);
            equip_duct_loss_w.push(
                unit.telemetry()
                    .get(hares_types::telemetry_keys::DUCT_LOSS_W)
                    .unwrap_or_else(|| panic!("{equipment_name}: reports DUCT_LOSS_W telemetry")),
            );
        }
        (served_w, meter_w, solver_duct_loss_w, equip_duct_loss_w)
    };

    let bldg22 = project_root().join("tests/fixtures/resstock/2025.1/bldg0000022");
    let bldg22_weather =
        project_root().join("tests/fixtures/resstock/2025.1/weather/G2600350_2018.csv");
    let bldg_ashp = project_root().join("tests/fixtures/resstock/2025.1/bldg0442669");
    let bldg_ashp_weather =
        project_root().join("tests/fixtures/resstock/2025.1/weather/G4100510_2018.csv");
    let elec_furnace_dir = tempfile::tempdir().expect("temp dir");
    let elec_furnace_hpxml = elec_furnace_dir.path().join("elec_furnace.xml");
    let elec_furnace_xml = std::fs::read_to_string(
        project_root()
            .join("vendors/OCHRE/test/OS-HPXML Sample Files/base-hvac-furnace-elec-only.xml"),
    )
    .expect("sample HPXML readable")
    .replace(
        "<StateCode>CO</StateCode>",
        "<StateCode>CO</StateCode><Latitude>39.7</Latitude><Longitude>-105.0</Longitude>",
    );
    std::fs::write(&elec_furnace_hpxml, elec_furnace_xml).expect("write temp HPXML");
    let denver_weather = project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");

    let cases = [
        (
            "Gas Furnace",
            bldg22.join("home.xml"),
            Some(bldg22.join("in.schedules.csv")),
            bldg22_weather.clone(),
            -5,
            1_u32,
            "ducts",
            "dse_heat",
            false,
        ),
        (
            "Air Conditioner",
            bldg22.join("home.xml"),
            Some(bldg22.join("in.schedules.csv")),
            bldg22_weather,
            -5,
            7_u32,
            "duct",
            "dse_cool",
            true,
        ),
        (
            "ASHP Heater",
            bldg_ashp.join("home.xml"),
            Some(bldg_ashp.join("in.schedules.csv")),
            bldg_ashp_weather,
            -8,
            1_u32,
            "duct",
            "dse_heat",
            false,
        ),
        (
            "Electric Furnace",
            elec_furnace_hpxml,
            None,
            denver_weather,
            -7,
            1_u32,
            "ducts",
            "dse_heat",
            false,
        ),
    ];

    for (name, hpxml, schedule, weather, offset, month, container, dse_key, is_cooling) in cases {
        let mut same_zone_override = serde_json::json!({
            name: { container: { dse_key: 0.8, "duct_zone_id": 1 } }
        });
        let mut unity_dse_override = serde_json::json!({
            name: { container: { dse_key: 1.0, "duct_zone_id": serde_json::Value::Null } }
        });
        if name == "Air Conditioner" {
            // Keep the cooling demand below the coil's nameplate so the test
            // isolates the DSE routing contract from capacity saturation.
            same_zone_override["Air Conditioner"]["capacity_w"] = serde_json::json!(20_000.0);
            unity_dse_override["Air Conditioner"]["capacity_w"] = serde_json::json!(20_000.0);
        }

        let (served, meter, solver_duct, equip_duct) = run_with_override(
            hpxml.clone(),
            schedule.clone(),
            weather.clone(),
            offset,
            month,
            name,
            same_zone_override,
        );
        let (baseline_served, baseline_meter, baseline_solver_duct, baseline_equip_duct) =
            run_with_override(
                hpxml,
                schedule,
                weather,
                offset,
                month,
                name,
                unity_dse_override,
            );

        let active_steps = served
            .iter()
            .filter(|w| if is_cooling { **w < -1.0 } else { **w > 1.0 })
            .count();
        assert!(
            active_steps > 0,
            "{name}: unit must operate during the run; served={served:?}"
        );
        for (step, (actual, baseline)) in served.iter().zip(&baseline_served).enumerate() {
            assert!(
                (actual - baseline).abs() <= 1e-7 * baseline.abs().max(1.0),
                "{name}: step {step}: explicit DSE 0.8 must serve the same solved load as DSE \
                 1.0, got {actual} vs {baseline}"
            );
        }
        for (step, (actual, baseline)) in meter.iter().zip(&baseline_meter).enumerate() {
            assert!(
                (actual - baseline).abs() <= 1e-7 * baseline.abs().max(1.0),
                "{name}: step {step}: explicit DSE 0.8 must meter the same net load as DSE 1.0, \
                 got {actual} vs {baseline}"
            );
        }
        // The solver's DuctLoss is the dwelling total, so another ducted
        // unit (the fixture's furnace) can contribute on steps this unit is
        // idle. Scope the assertion to the steps the targeted unit operates:
        // Tier-1 explicit DSE deposits zero into the modeled duct zone while
        // reporting its outdoor discard on the equipment telemetry, and the
        // DSE 1.0 control reports zero on both.
        for (step, ((served_w, solver_w), equip_w)) in
            served.iter().zip(&solver_duct).zip(&equip_duct).enumerate()
        {
            let operating = if is_cooling {
                *served_w < -1.0
            } else {
                *served_w > 1.0
            };
            if !operating {
                continue;
            }
            assert_eq!(
                *solver_w, 0.0,
                "{name}: step {step}: Tier-1 explicit DSE must record zero unconditioned \
                 DuctLoss while the unit operates, got {solver_w}"
            );
            assert!(
                *equip_w > 0.0,
                "{name}: step {step}: Tier-1 explicit DSE must report its outdoor discard on \
                 DUCT_LOSS_W telemetry, got {equip_w}"
            );
        }
        for step in 0..served.len() {
            let baseline_operating = if is_cooling {
                baseline_served[step] < -1.0
            } else {
                baseline_served[step] > 1.0
            };
            if !baseline_operating {
                continue;
            }
            assert_eq!(
                baseline_solver_duct[step], 0.0,
                "{name}: step {step}: unity DSE must record zero DuctLoss"
            );
            assert_eq!(
                baseline_equip_duct[step], 0.0,
                "{name}: step {step}: unity DSE must record zero DUCT_LOSS_W telemetry"
            );
        }
    }
}
