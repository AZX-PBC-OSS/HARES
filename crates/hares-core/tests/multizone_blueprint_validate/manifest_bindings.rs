//! Multi-zone blueprint behavior: bindings.

use super::*;
use crate::multizone_fixture::*;

#[test]
fn manifest_binding_setpoints_override_zone_defaults_for_hvac_only() {
    use hares_core::DwellingBlueprint;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = manifest
        .replace(
            "[[hvac_bindings]]\nequipment = \"HeatingSystem1\"\nzone_key = \"living\"",
            "[[hvac_bindings]]\nequipment = \"HeatingSystem1\"\nzone_key = \"living\"\nheating_setpoint_c = 18.5",
        )
        .replace(
            "[[hvac_bindings]]\nequipment = \"CoolingSystem1\"\nzone_key = \"living\"",
            "[[hvac_bindings]]\nequipment = \"CoolingSystem1\"\nzone_key = \"living\"\ncooling_setpoint_c = 25.5",
        );
    assert_ne!(
        edited.as_str(),
        manifest.as_ref(),
        "both binding overrides landed"
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let model = DwellingBlueprint::from_config(config)
        .expect("the manifest-bound blueprint builds")
        .validate()
        .expect("the manifest-bound blueprint validates");
    let furnace = model
        .equipment
        .iter()
        .find(|entry| entry.name == "Gas Furnace")
        .expect("the furnace resolves");
    assert_eq!(
        furnace.heating_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 18.5 }),
        "the binding's heating setpoint must win over the zone default"
    );
    assert_eq!(
        furnace.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 27.0 }),
        "the unset cooling axis falls back to the zone default"
    );
    let ac = model
        .equipment
        .iter()
        .find(|entry| entry.name == "Air Conditioner")
        .expect("the air conditioner resolves");
    assert_eq!(
        ac.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 25.5 }),
        "the binding's cooling setpoint must win over the zone default"
    );
    for entry in model
        .equipment
        .iter()
        .filter(|entry| !matches!(entry.name.as_str(), "Gas Furnace" | "Air Conditioner"))
    {
        assert!(
            entry.heating_setpoint.is_none() && entry.cooling_setpoint.is_none(),
            "non-HVAC equipment '{}' must not carry HVAC setpoint metadata: {:?}",
            entry.name,
            (
                entry.heating_setpoint.as_ref(),
                entry.cooling_setpoint.as_ref()
            )
        );
    }
}

#[test]
fn manifest_binding_setpoints_reject_non_hvac_equipment() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let manifest = two_conditioned_manifest("").replace(
        "equipment = \"WholeVentilationFan\"\nzone_key = \"living\"",
        "equipment = \"WholeVentilationFan\"\nzone_key = \"living\"\nheating_setpoint_c = 20.0",
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("setpoints on a non-HVAC manifest binding must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("setpoints") && message.contains("non-HVAC"),
        "the error names the invalid setpoint binding: {message}"
    );
}

#[test]
fn manifest_without_zone_setpoints_does_not_discard_hpxml_control() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(text)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let without_setpoints = text
        .replace("heating_setpoint_c = 20.0\n", "")
        .replace("cooling_setpoint_c = 27.0\n", "");
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(without_setpoints)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("an unbound HVACControl without manifest setpoints must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("HVACControl") && message.contains("setpoints"),
        "the error names the unbound control and the missing manifest setpoints: {message}"
    );
}

#[test]
fn manifest_bound_hvac_keeps_its_zone_hpxml_control() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='HVACControl'/>",
        "<SystemIdentifier id='HVACControl'/><AttachedToZone idref=\"living\"/>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let manifest = two_conditioned_manifest("")
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        )
        .replace("heating_setpoint_c = 20.0\n", "")
        .replace("cooling_setpoint_c = 27.0\n", "")
        + "[[occupancy]]\nzone_key = \"living\"\nshare = 0.5\n[[occupancy]]\nzone_key = \"bedroom\"\nshare = 0.5\n";
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let dwelling = Dwelling::from_config(config).expect("the zone-bound control builds");
    let heating = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Gas Furnace")
        .and_then(|equipment| equipment.thermostat_setpoint_state())
        .expect("the furnace exposes its scheduled heating setpoint");
    assert!(
        (heating.scheduled_heating_c.expect("heating setpoint") - (65.0 - 32.0) * 5.0 / 9.0).abs()
            < 1e-9,
        "the deferred furnace must keep the living zone's HPXML heating profile: {heating:?}"
    );
    let cooling = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name == "Air Conditioner")
        .and_then(|equipment| equipment.thermostat_setpoint_state())
        .expect("the air conditioner exposes its scheduled cooling setpoint");
    assert!(
        (cooling.scheduled_cooling_c.expect("cooling setpoint") - (76.0 - 32.0) * 5.0 / 9.0).abs()
            < 1e-9,
        "the deferred cooler must keep the living zone's HPXML cooling profile: {cooling:?}"
    );
}

#[test]
fn manifest_bound_hvac_validates_aggregate_fractions_and_primary_designation() {
    use hares_core::Dwelling;
    let build_err = |xml: String, manifest: String| {
        let mut config = cz2a_config(3600, 900, None);
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
        config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
        Dwelling::from_config(config).err()
    };

    let extra = "[[hvac_bindings]]\nequipment = \"HeatingSystem2\"\nzone_key = \"living\"\n";
    let manifest = two_conditioned_manifest(extra);
    let err = build_err(cz2a_two_furnace_xml("0.6", true), manifest.clone())
        .expect("a 1.2 heating aggregate must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("1.2") && message.contains("FractionHeatLoadServed"),
        "the error names the over-served aggregate: {message}"
    );

    let err = build_err(cz2a_two_furnace_xml("0.4", false), manifest)
        .expect("two furnaces in one zone with no primary designation must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("PrimaryHeatingSystem") && message.contains("primary"),
        "the error names the missing per-zone primary designation: {message}"
    );
}

#[test]
fn multi_zone_dehumidifier_binds_and_dehumidifies_its_declared_zone() {
    use hares_core::{Dwelling, DwellingSettings};
    let root = project_root();
    let base_xml = std::fs::read_to_string(
        root.join("tests/fixtures/hpxml/ochre_samples/base-appliances-dehumidifier.xml"),
    )
    .expect("dehumidifier fixture reads");

    let manifest = |target: Option<&str>| {
        let dehumidifier_binding = target
            .map(|zone| {
                format!(
                    "\n[[hvac_bindings]]\nequipment = \"Dehumidifier1\"\nzone_key = \"{zone}\"\n"
                )
            })
            .unwrap_or_default();
        let apportion = if target.is_some() {
            "apportion_by_floor_area = true\n"
        } else {
            ""
        };
        format!(
            r#"schema_version = 1
{apportion}
[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 62.709552
volume_m3 = 152.9109715968
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 62.709552
volume_m3 = 152.9109715968
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[partitions]]
zone_a = "living"
zone_b = "study"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "WaterHeatingSystem1"
zone_key = "living"
{dehumidifier_binding}
[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "study"
share = 0.5
"#
        )
    };
    let config = |target: Option<&str>| DwellingConfig {
        hpxml: InputSource::Text(std::sync::Arc::from(base_xml.clone())),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("tests/fixtures/resstock/2025.1/weather/G4803030_2018.csv"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(
                r#"
start_time = "2018-06-01T00:00:00-05:00"
duration = 7200
time_res = 900
warmup = "disabled"
"#,
            )
            .expect("dehumidifier sim config parses"),
            Some(serde_json::json!({})),
            1,
            None,
        ),
        zone_manifest: Some(InputSource::Text(std::sync::Arc::from(manifest(target)))),
    };

    let run = |target: &str| {
        let mut dwelling =
            Dwelling::from_config(config(Some(target))).expect("dehumidifier dwelling builds");
        let dehumidifier = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().end_use == hares_types::EndUse::DEHUMIDIFIER)
            .unwrap_or_else(|| panic!("the dwelling carries a dehumidifier"));
        let zone = dehumidifier
            .descriptor()
            .zone
            .expect("the dehumidifier resolves its declared zone");
        let name = dehumidifier.descriptor().name.clone();
        let resolved = dwelling.resolved_model();
        let dehumidifier_entry = resolved
            .equipment
            .iter()
            .find(|entry| entry.name == name)
            .expect("the dehumidifier appears in the resolved model");
        assert_eq!(
            dehumidifier_entry.heating_setpoint, None,
            "a zone setpoint must not attach HVAC heating metadata to the dehumidifier"
        );
        assert_eq!(
            dehumidifier_entry.cooling_setpoint, None,
            "a zone setpoint must not attach HVAC cooling metadata to the dehumidifier"
        );
        let water_heater_entry = resolved
            .equipment
            .iter()
            .find(|entry| entry.end_use == hares_types::EndUse::WATER_HEATING)
            .expect("the fixture water heater appears in the resolved model");
        assert_eq!(
            water_heater_entry.heating_setpoint, None,
            "a zone setpoint must not attach HVAC heating metadata to a water heater"
        );
        assert_eq!(
            water_heater_entry.cooling_setpoint, None,
            "a zone setpoint must not attach HVAC cooling metadata to a water heater"
        );
        dwelling.apply_control(
            &name,
            hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Cooling,
            },
        );
        for _ in 0..8 {
            dwelling.step().expect("the dehumidifier step runs");
        }
        let w_living = dwelling
            .humidity_solver
            .humidity_ratio(hares_types::ZoneId(1));
        let w_study = dwelling
            .humidity_solver
            .humidity_ratio(hares_types::ZoneId(2));
        (zone, (w_living, w_study))
    };

    let (living_zone, (living_living, living_study)) = run("living");
    assert_eq!(living_zone, hares_types::ZoneId(1));
    let (study_zone, (study_living, study_study)) = run("study");
    assert_eq!(study_zone, hares_types::ZoneId(2));
    assert!(
        living_living < study_living - 1e-6,
        "the living-bound dehumidifier dries the living zone: {living_living} vs {study_living}"
    );
    assert!(
        study_study < living_study - 1e-6,
        "the study-bound dehumidifier dries the study zone: {study_study} vs {living_study}"
    );

    let err = Dwelling::from_config(config(None))
        .err()
        .expect("an unbound multi-zone dehumidifier must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Dehumidifier") && message.contains("explicit zone binding"),
        "the error names the unbound dehumidifier: {message}"
    );
}

#[test]
fn manifest_bindings_reject_ambiguous_and_duplicate_resolved_equipment() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_two_furnace_xml("0.4", true)));
    let manifest = two_conditioned_manifest("")
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        )
        .replace(
            "equipment = \"HeatingSystem1\"",
            "equipment = \"Gas Furnace\"",
        );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("a class name matching two furnaces is not an explicit equipment binding");
    assert!(
        err.to_string().contains("ambiguous"),
        "the error names the ambiguous binding: {err}"
    );

    let mut duplicate = cz2a_config(3600, 900, None);
    let manifest = two_conditioned_manifest(
        "[[hvac_bindings]]\nequipment = \"Gas Furnace\"\nzone_key = \"bedroom\"\n",
    )
    .replace(
        "schema_version = 1",
        "schema_version = 1\napportion_by_floor_area = true",
    );
    duplicate.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));
    let err = Dwelling::from_config(duplicate)
        .err()
        .expect("a system-id row and a class-name row must not rebind the same furnace");
    assert!(
        err.to_string().contains("duplicates a binding"),
        "the error names the duplicate resolved binding: {err}"
    );
}

/// Programmatic numeric-only same-zone systems must join the per-zone
/// aggregate and primary-designation validation instead of bypassing it.
#[test]
fn numeric_zone_bindings_join_per_zone_primary_validation() {
    use hares_core::DwellingBlueprintBuilder;
    use hares_types::ZoneKey;

    let mut config = cz2a_config(3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        two_conditioned_manifest(""),
    )));
    let mut builder =
        DwellingBlueprintBuilder::from_config(config).expect("the blueprint builder initializes");
    let bedroom_id = builder
        .building()
        .zone_index_by_key(&ZoneKey::from("bedroom"))
        .map(|index| u16::try_from(index + 1).expect("zone id fits u16"))
        .expect("the conditioned bedroom has a dense zone id");
    for name in ["Bedroom Baseboard A", "Bedroom Baseboard B"] {
        let mut spec = common::sample_equipment_spec(
            "Electric Baseboard",
            name,
            serde_json::json!({
                "zone_id": bedroom_id,
                "fraction_load_served": 0.5,
            }),
        );
        spec.parameters
            .insert("zone_id".to_string(), serde_json::json!(bedroom_id));
        spec.parameters
            .insert("fraction_load_served".to_string(), serde_json::json!(0.5));
        builder
            .add_equipment_spec(spec)
            .expect("the numeric zone binding is structurally valid");
    }
    let err = builder
        .build()
        .err()
        .expect("two same-zone systems without a primary designation must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("PrimaryHeatingSystem") && message.contains("primary"),
        "the error names the missing primary designation: {message}"
    );
}

#[test]
fn manifest_hvac_binding_to_auxiliary_zone_fails_closed_for_single_indoor_zone() {
    use hares_core::DwellingBlueprintBuilder;

    let mut config = cz2a_config(3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        single_indoor_auxiliary_manifest(),
    )));
    let result = DwellingBlueprintBuilder::from_config(config).map(|_| ());
    match result {
        Err(err) if err.to_string().contains("non-indoor zone 'parking'") => {}
        Err(err) => panic!("unexpected error: {err}"),
        Ok(_) => panic!("hvac_bindings targeting a garage zone was accepted"),
    }
}

#[test]
fn single_indoor_auxiliary_building_applies_attached_hpxml_control() {
    use hares_core::DwellingBlueprintBuilder;

    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_xml_text().replace(
        "<SystemIdentifier id='HVACControl'/>",
        "<SystemIdentifier id='HVACControl'/><AttachedToZone idref=\"living\"/>",
    )));
    let manifest = single_indoor_auxiliary_manifest()
        .replace("zone_key = \"parking\"", "zone_key = \"living\"")
        .replace("heating_setpoint_c = 20.0\n", "")
        .replace("cooling_setpoint_c = 27.0\n", "");
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest)));

    let mut builder = DwellingBlueprintBuilder::from_config(config)
        .expect("the attached control remains valid with one indoor and one auxiliary zone");
    let furnace = builder
        .remove_equipment("Gas Furnace")
        .expect("the resolved furnace spec is present");
    let source = furnace
        .parameters
        .get("heating_setpoint_source")
        .expect("the attached control supplies a heating profile")
        .clone();
    let source: hares_types::ScheduleSourceConfig =
        serde_json::from_value(source).expect("the heating profile deserializes");
    let hares_types::ScheduleSourceConfig::DailyProfile { weekday, .. } = source else {
        panic!("the attached HPXML control must produce a daily profile");
    };
    assert!(
        (weekday[0] - (65.0 - 32.0) * 5.0 / 9.0).abs() < 1e-9,
        "the furnace must use the living zone's attached HPXML control"
    );
}

#[test]
fn single_indoor_auxiliary_building_rejects_control_attached_to_auxiliary_zone() {
    use hares_core::DwellingBlueprintBuilder;

    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_xml_text().replace(
        "<SystemIdentifier id='HVACControl'/>",
        "<SystemIdentifier id='HVACControl'/><AttachedToZone idref=\"parking\"/>",
    )));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        single_indoor_auxiliary_manifest()
            .replace("zone_key = \"parking\"", "zone_key = \"living\""),
    )));

    let err = DwellingBlueprintBuilder::from_config(config)
        .err()
        .expect("an HVACControl attached to the garage must fail closed");
    assert!(
        err.to_string()
            .contains("controls bind to a conditioned indoor zone"),
        "the error names the control's invalid target: {err}"
    );
}

#[test]
fn zone_loads_hvac_binding_applies_the_same_hpxml_control_profile() {
    use hares_core::Dwelling;

    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='HVACControl'/>",
        "<SystemIdentifier id='HVACControl'/><AttachedToZone idref=\"living\"/>",
    );
    let manifest = |bindings: &str| {
        format!(
            r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_LIVING_AREA_M2}
volume_m3 = {CZ2A_LIVING_VOLUME_M3}

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = {CZ2A_BEDROOM_AREA_M2}
volume_m3 = {CZ2A_BEDROOM_VOLUME_M3}

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"
{bindings}
"#
        )
    };
    let hvac_bindings = r#"[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#;
    let zone_loads = r#"[[zone_loads]]
load = "HeatingSystem1"
zone_key = "living"

[[zone_loads]]
load = "CoolingSystem1"
zone_key = "living"
"#;
    let build = |bindings: &str| {
        let mut config = cz2a_config(3600, 900, None);
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml.clone()));
        config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest(bindings))));
        Dwelling::from_config(config).expect("the manifest binds its HVAC")
    };
    let bound = build(hvac_bindings);
    let loaded = build(zone_loads);
    assert_eq!(
        bound.resolved_model().equipment,
        loaded.resolved_model().equipment,
        "the same HVAC declaration in hvac_bindings or zone_loads must resolve identically"
    );
    for name in ["Gas Furnace", "Air Conditioner"] {
        let profile = |dwelling: &Dwelling| {
            dwelling
                .equipment()
                .iter()
                .find(|equipment| equipment.descriptor().name == name)
                .and_then(|equipment| equipment.thermostat_setpoint_state())
        };
        let bound_state = profile(&bound);
        let loaded_state = profile(&loaded);
        assert_eq!(
            bound_state, loaded_state,
            "{name}: zone_loads must apply the HPXML control profile like hvac_bindings"
        );
        assert!(
            bound_state.is_some(),
            "{name}: the HPXML control profile must be attached"
        );
    }
}

#[test]
fn conditioned_non_indoor_manifest_zone_fails_end_to_end() {
    use hares_core::Dwelling;

    let mut config = cz2a_config(3600, 900, None);
    config.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_xml_text()));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "conditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#,
    )));
    let err = Dwelling::from_config(config)
        .err()
        .expect("a conditioned non-indoor manifest zone must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("storage_attic")
            && message.contains("attic")
            && message.contains("indoor zones"),
        "the end-to-end rejection names the zone, kind, and indoor-only rule: {message}"
    );
}
