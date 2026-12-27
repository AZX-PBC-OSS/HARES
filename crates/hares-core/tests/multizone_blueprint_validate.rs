//! Multi-zone blueprint and sidecar validation behavior: manifest parsing,
//! per-zone bindings, design-day/geometry overrides, and multi-zone paths.

mod common;

use common::{cz2a_config, project_root};
use hares_core::DwellingConfig;
use hares_input::{DefaultsSource, InputSource, WeatherInput};

/// The cz2a parity fixture's HPXML text, for tests that edit the document.
fn cz2a_xml_text() -> String {
    std::fs::read_to_string(
        project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    )
    .expect("the cz2a fixture reads")
}

/// The cz2a fixture with two gas furnaces (each serving `fraction` of the
/// heating load) sharing the heating axis, optionally naming the first as
/// primary.
fn cz2a_two_furnace_xml(fraction: &str, primary_first: bool) -> String {
    let base = cz2a_xml_text();
    let block_start = base.find("<HeatingSystem>").expect("heating system opens");
    let block_end = base
        .find("</HeatingSystem>")
        .expect("heating system closes")
        + "</HeatingSystem>".len();
    let block = &base[block_start..block_end];
    let first = block.replace(
        "<FractionHeatLoadServed>1.0</FractionHeatLoadServed>",
        &format!("<FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>"),
    );
    assert_ne!(first, block, "the furnace carries its fraction");
    let second = first.replace("id='HeatingSystem1'", "id='HeatingSystem2'");
    let xml = base.replace(block, &format!("{first}{second}"));
    if primary_first {
        xml.replace(
            "<HVACPlant>",
            "<HVACPlant><PrimarySystems><PrimaryHeatingSystem idref=\"HeatingSystem1\"/></PrimarySystems>",
        )
    } else {
        xml
    }
}

/// Two conditioned zones with both setpoints (so the fixture's unbound
/// HVACControl is superseded by the manifest) and the HVAC/fan systems bound.
fn two_conditioned_manifest(extra_hvac_bindings: &str) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "WholeVentilationFan"
zone_key = "living"
{extra_hvac_bindings}
"#
    )
}

/// A sidecar manifest splits the single-zone fixture into one conditioned
/// zone and one floating indoor room, with an explicit partition, doorway,
/// occupancy shares, and HVAC bindings.
fn multi_zone_manifest_config() -> DwellingConfig {
    let mut config = cz2a_config(4 * 3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<SystemIdentifier id='WholeVentilationFan'/>",
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 74.322432
volume_m3 = 181.227817
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 37.161216
volume_m3 = 90.613909

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = 12.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom-door"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.7

[[occupancy]]
zone_key = "sunroom"
share = 0.3
"#,
    )));
    config
}

#[test]
fn manifest_multi_zone_dwelling_steps_with_live_interzone_exchange() {
    use hares_core::Dwelling;
    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    assert_eq!(dwelling.resolved_model().zones.len(), 3);
    let living = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("living zone");
    assert_eq!(living.floor_area_m2, Some(74.322432));
    let mut saw_two_zone_temperatures = false;
    for _ in 0..8 {
        let step = dwelling.step().expect("multi-zone step runs");
        if step.zone_temperatures_c.len() >= 2 {
            saw_two_zone_temperatures = true;
            let (id_a, temp_a) = step.zone_temperatures_c[0];
            let (id_b, temp_b) = step.zone_temperatures_c[1];
            assert!(temp_a.is_finite() && temp_b.is_finite());
            assert_ne!(id_a, id_b);
        }
    }
    assert!(
        saw_two_zone_temperatures,
        "both modelled zones report temperatures"
    );
    let env = dwelling.latest_env();
    let living_temp = env
        .zones
        .iter()
        .find(|z| z.id.0 == 1)
        .unwrap()
        .temperature_c;
    let sunroom_temp = env
        .zones
        .iter()
        .find(|z| z.id.0 == 2)
        .unwrap()
        .temperature_c;
    assert!(
        (living_temp - sunroom_temp).abs() > 1e-6,
        "the floating room couples to the conditioned zone"
    );
}

#[test]
fn apportion_by_floor_area_materializes_explicit_load_and_occupancy_bindings() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(4 * 3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#,
    )));
    let mut dwelling =
        Dwelling::from_config(config).expect("the apportioned multi-zone dwelling builds");
    let names: Vec<String> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .map(|eq| eq.name.clone())
        .collect();
    assert_eq!(
        names.iter().filter(|name| name.starts_with("TV ")).count(),
        2,
        "area apportionment materializes explicit per-zone load instances: {names:?}"
    );
    let second = dwelling
        .resolved_model()
        .equipment
        .iter()
        .filter(|eq| eq.name.starts_with("TV "))
        .map(|eq| eq.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(second.len(), 2);
    let exterior: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().name == "Exterior Lighting")
        .collect();
    assert_eq!(exterior.len(), 1, "exterior lighting is never split");
    assert_eq!(
        exterior[0].descriptor().zone,
        None,
        "exterior lighting stays zoneless instead of becoming an indoor gain"
    );
    let step = dwelling.step().expect("the apportioned dwelling steps");
    assert_eq!(step.zone_temperatures_c.len(), 3);
}

#[test]
fn two_conditioned_zoneless_exterior_loads_skip_hvac_capacitance() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(4 * 3600, 900, None);
    let mut xml = cz2a_xml_text();
    let water_heater_start = xml
        .find("<WaterHeatingSystem>")
        .expect("the fixture's water heater opens");
    let water_heater_end = xml
        .find("</WaterHeatingSystem>")
        .expect("the fixture's water heater closes")
        + "</WaterHeatingSystem>".len();
    xml.replace_range(water_heater_start..water_heater_end, "");
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        two_conditioned_manifest(
            r#"
[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4
"#,
        )
        .replace(
            "schema_version = 1",
            "schema_version = 1\napportion_by_floor_area = true",
        ),
    )));

    let mut dwelling = Dwelling::from_config(config)
        .expect("two conditioned zones do not make exterior lighting request HVAC capacitance");
    assert!(
        dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Exterior Lighting")
            .is_some_and(|eq| eq.descriptor().zone.is_none()),
        "the assembled exterior light remains zoneless"
    );

    let mut spec = common::sample_equipment_spec(
        "Exterior Lighting",
        "Live Exterior Lighting",
        serde_json::json!({"annual_electric_j": 1_000_000.0}),
    );
    spec.parameters.remove("zone_id");
    dwelling
        .add_equipment_spec(spec)
        .expect("the live zoneless exterior load also skips HVAC capacitance");
    let added = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Exterior Lighting")
        .expect("the live exterior load joins the roster");
    assert_eq!(added.descriptor().zone, None);
    dwelling.step().expect("the enlarged roster steps");
}

/// Add a second whole-building fan to the two-zone HPXML fixture.
fn multi_zone_config_with_second_fan(second_fan: &str) -> DwellingConfig {
    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
        "</VentilationFan>",
        &format!("</VentilationFan>{second_fan}"),
    )));
    config
}

/// Run eight steps of a config and return the observable outputs compared by
/// the normalized one-zone equivalence checks.
fn run_observables(
    config: DwellingConfig,
) -> (
    Vec<hares_core::StepResult>,
    Option<hares_core::RunMetrics>,
    hares_core::ResolvedModel,
    Vec<arrow::record_batch::RecordBatch>,
) {
    use hares_core::Dwelling;
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let mut steps = Vec::new();
    for _ in 0..8 {
        steps.push(dwelling.step().expect("the step runs"));
    }
    let resolved = dwelling.resolved_model().clone();
    let run = dwelling.finish().expect("the run finishes");
    let batches = run
        .reports
        .iter()
        .flat_map(|report| report.batches().iter().cloned())
        .collect();
    (steps, run.metrics.clone(), resolved, batches)
}

fn assert_same_observables(
    label: &str,
    legacy: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
    candidate: &(
        Vec<hares_core::StepResult>,
        Option<hares_core::RunMetrics>,
        hares_core::ResolvedModel,
        Vec<arrow::record_batch::RecordBatch>,
    ),
) {
    assert_eq!(
        legacy.2.zones, candidate.2.zones,
        "{label}: resolved zone labels/geometry differ"
    );
    assert_eq!(
        legacy.2.equipment, candidate.2.equipment,
        "{label}: resolved capacities/parameters differ"
    );
    assert_eq!(
        legacy.2.boundaries, candidate.2.boundaries,
        "{label}: resolved boundaries differ"
    );
    assert_eq!(legacy.0, candidate.0, "{label}: step results differ");
    assert_eq!(legacy.1, candidate.1, "{label}: metrics differ");
    assert_eq!(legacy.3, candidate.3, "{label}: report batches differ");
}

#[test]
fn normalized_one_zone_hpxml_zones_and_manifest_match_legacy_bit_for_bit() {
    let base = cz2a_config(8 * 900, 900, None);
    let legacy_xml = std::fs::read_to_string(match &base.hpxml {
        InputSource::Path(path) => path,
        other => panic!("fixture is a path: {other:?}"),
    })
    .expect("fixture reads");

    let zones_xml = legacy_xml.replacen(
        "<Enclosure>",
        r#"<Zones>
        <Zone>
          <SystemIdentifier id="living"/>
          <ZoneName>Living</ZoneName>
          <ZoneType>conditioned</ZoneType>
          <Spaces>
            <Space>
              <SystemIdentifier id="SpaceLiving"/>
              <SpaceName>Living</SpaceName>
              <FloorArea>1200.0</FloorArea>
              <Volume>9600.0</Volume>
              <CeilingHeight>8.0</CeilingHeight>
            </Space>
          </Spaces>
        </Zone>
      </Zones>
      <Enclosure>"#,
        1,
    );
    assert_ne!(zones_xml, legacy_xml, "the fixture carries an Enclosure");
    let zones_xml = zones_xml
        .replace(
            "<SystemIdentifier id='HeatingSystem1'/>",
            "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='CoolingSystem1'/>",
            "<SystemIdentifier id='CoolingSystem1'/><AttachedToZone idref=\"living\"/>",
        );
    let mut zones_config = cz2a_config(8 * 900, 900, None);
    zones_config.hpxml = InputSource::Text(std::sync::Arc::from(zones_xml));
    let parsed_zones_building = match &zones_config.hpxml {
        InputSource::Text(text) => {
            hares_input::hpxml::parse_hpxml_str(text).expect("the one-zone <Zones> fixture parses")
        }
        other => panic!("fixture is text: {other:?}"),
    };
    assert!(!parsed_zones_building.is_multi_zone());
    assert_eq!(
        parsed_zones_building.zones[0].key.as_str(),
        "conditioned",
        "an equivalent one-zone declaration normalizes to the legacy key"
    );

    let mut manifest_config = cz2a_config(8 * 900, 900, None);
    manifest_config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 111.483648
volume_m3 = 271.84176

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"

[[zone_loads]]
load = "TV"
zone_key = "living"
"#,
    )));

    let legacy = run_observables(base);
    let zones = run_observables(zones_config);
    let manifest = run_observables(manifest_config);
    assert_same_observables("HPXML <Zones>/<Spaces>", &legacy, &zones);
    assert_same_observables("equivalent one-zone ZoneManifest", &legacy, &manifest);
}

fn synthetic_toml(manifest_prefix: &str) -> String {
    format!(
        r#"{manifest_prefix}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 14400
time_res = 3600
master_seed = 0
metrics = true

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"#
    )
}

#[test]
fn normalized_one_zone_manifest_applies_zone_setpoints() {
    use hares_core::Dwelling;
    let config = |heating_setpoint_c: f64| {
        let mut config = cz2a_config(8 * 900, 900, None);
        config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
            r#"
schema_version = 1

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
heating_setpoint_c = {heating_setpoint_c}
cooling_setpoint_c = 26.5
"#
        ))));
        config
    };
    let model = hares_core::DwellingBlueprint::from_config(config(19.25))
        .expect("the one-zone manifest builds")
        .validate()
        .expect("the one-zone manifest validates");
    let furnace = model
        .equipment
        .iter()
        .find(|equipment| equipment.name == "Gas Furnace")
        .expect("the furnace resolves");
    assert_eq!(
        furnace.heating_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 19.25 })
    );
    let cooling = model
        .equipment
        .iter()
        .find(|equipment| equipment.name == "Air Conditioner")
        .expect("the air conditioner resolves");
    assert_eq!(
        cooling.cooling_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 26.5 })
    );

    let run_heating = |heating_setpoint_c: f64| {
        let mut dwelling =
            Dwelling::from_config(config(heating_setpoint_c)).expect("the dwelling builds");
        for _ in 0..8 {
            dwelling.step().expect("the heating step runs");
        }
        dwelling.latest_env().zones[0].temperature_c
    };
    let lower_setpoint = run_heating(19.25);
    let higher_setpoint = run_heating(21.0);
    assert!(
        lower_setpoint < higher_setpoint - 1e-6,
        "the runtime furnace must follow the manifest setpoint: {lower_setpoint} vs {higher_setpoint}"
    );
}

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
fn manifest_rejects_ambiguous_flat_and_nested_zone_setpoints() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = manifest.replace(
        "heating_setpoint_c = 20.0",
        "heating_setpoint_c = 20.0\nsetpoints = { heating_c = 21.0 }",
    );
    assert_ne!(
        edited.as_str(),
        manifest.as_ref(),
        "the duplicate setpoint declaration landed"
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("ambiguous flat and nested setpoints must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("heating_setpoint_c")
            && message.contains("setpoints.heating_c")
            && message.contains("not both"),
        "the error names both conflicting declarations: {message}"
    );
}

#[test]
fn normalized_one_zone_synthetic_toml_matches_legacy_bit_for_bit() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_path = dir.path().join("legacy.toml");
    std::fs::write(&legacy_path, synthetic_toml("")).expect("write legacy toml");
    let manifest_path = dir.path().join("zones.toml");
    std::fs::write(
        &manifest_path,
        synthetic_toml(
            r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 48.0
volume_m3 = 129.6
"#,
        ),
    )
    .expect("write zones toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("synthetic dwelling builds");
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(dwelling.step().expect("synthetic step runs"));
        }
        let resolved = dwelling.resolved_model().clone();
        let run = dwelling.finish().expect("synthetic run finishes");
        (
            steps,
            run.metrics.clone(),
            resolved,
            run.reports
                .iter()
                .flat_map(|report| report.batches().iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let legacy = run(&legacy_path);
    let candidate = run(&manifest_path);
    assert_same_observables("one-zone SyntheticTomlConfig", &legacy, &candidate);
}

/// A manifest declaring one conditioned indoor zone plus one non-indoor
/// attic connected by a doorway, for the doorway multi-zone gate tests.
fn living_with_storage_attic_doorway_manifest(
    sizing_open_fraction: f64,
    occupancy: &str,
) -> String {
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 48.0
volume_m3 = 129.6
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "storage_attic"
kind = "attic"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0

[[doorways]]
connection_id = "living-attic-hatch"
zone_a = "living"
zone_b = "storage_attic"
width_m = 0.9
height_m = 2.1
open_fraction = 0.0
sizing_open_fraction = {sizing_open_fraction}

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"
{occupancy}
"#
    )
}

#[test]
fn single_indoor_zone_with_non_indoor_doorway_takes_the_multi_zone_paths() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let toml = |occupancy: &str| {
        let manifest = living_with_storage_attic_doorway_manifest(1.0, occupancy);
        synthetic_two_zone_toml(&manifest, "", "")
            .replace("occupants_present = false", "occupants_present = true")
    };
    let unbound_path = dir.path().join("unbound.toml");
    std::fs::write(&unbound_path, toml("")).expect("write unbound toml");
    let err = Dwelling::from_toml_config(&unbound_path)
        .err()
        .expect("the doorway makes the building multi-zone, so unassigned occupancy fails closed");
    assert!(
        err.to_string()
            .contains("explicit per-zone occupancy assignments"),
        "the error names the missing occupancy assignments: {err}"
    );

    let bound_path = dir.path().join("bound.toml");
    std::fs::write(
        &bound_path,
        toml("\n[[occupancy]]\nzone_key = \"living\"\nshare = 1.0"),
    )
    .expect("write bound toml");
    let mut dwelling = Dwelling::from_toml_config(&bound_path)
        .expect("the assigned single-indoor-zone doorway dwelling builds");
    assert!(
        dwelling
            .blueprint()
            .inputs()
            .hpxml
            .building()
            .is_multi_zone()
    );
    assert!(dwelling.thermal_solver().is_multi_zone());
    let model = dwelling.resolved_model();
    assert_eq!(model.zones.len(), 2);
    let doorway = model
        .doorways
        .iter()
        .find(|doorway| doorway.connection_id == "living-attic-hatch")
        .expect("the resolved model reports the doorway");
    assert_eq!(doorway.sizing_open_fraction, 1.0);
    for _ in 0..2 {
        dwelling.step().expect("the doorway-coupled step runs");
    }
}

#[test]
fn single_indoor_zone_with_non_indoor_doorway_uses_doorway_sizing_open_fraction() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let sized_capacity = |sizing_open_fraction: f64| {
        let manifest = living_with_storage_attic_doorway_manifest(sizing_open_fraction, "");
        let toml = synthetic_two_zone_toml(&manifest, "", "")
            .replace("heating_capacity_kbtu_h = 30.0\n", "");
        let path = dir
            .path()
            .join(format!("sized-{sizing_open_fraction}.toml"));
        std::fs::write(&path, toml).expect("write autosizing toml");
        let dwelling =
            Dwelling::from_toml_config(&path).expect("the autosized doorway dwelling builds");
        dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().equipment_type.as_ref() == "Ideal HVAC")
            .expect("the ideal HVAC is present")
            .resolved_parameters()
            .iter()
            .find(|parameter| parameter.name == "rated_capacity_w")
            .expect("the ideal HVAC publishes rated_capacity_w")
            .value
    };
    let closed = sized_capacity(0.0);
    let open = sized_capacity(1.0);
    assert!(
        closed.is_finite() && open.is_finite(),
        "the doorway-sized capacities must be finite: closed={closed}, open={open}"
    );
    assert!(
        (open - closed).abs() > 1e-6,
        "the resolved doorway sizing open fraction must drive the design-day load: \
         closed={closed} W, open={open} W"
    );
}

#[test]
fn synthetic_multi_zone_toml_partitions_and_doorways_step() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multizone.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 36.0
volume_m3 = 97.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.75

[[occupancy]]
zone_key = "sunroom"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 14400
time_res = 3600
master_seed = 0
metrics = true

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"#,
    )
    .expect("write multi-zone toml");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("synthetic multi-zone builds");
    assert_eq!(dwelling.resolved_model().zones.len(), 2);
    let mut exchange_seen = false;
    for _ in 0..4 {
        let step = dwelling.step().expect("multi-zone synthetic step runs");
        assert_eq!(step.zone_temperatures_c.len(), 2);
        if let Some(thermal) = dwelling.latest_env().domains.thermal.get()
            && thermal
                .interzone_exchanges
                .iter()
                .any(|exchange| exchange.connection_id == "living-sunroom")
        {
            exchange_seen = true;
        }
    }
    assert!(
        exchange_seen,
        "the doorway publishes its inter-zone exchange"
    );
    let living = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("living zone");
    let sunroom = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone");
    assert!(
        (living.temperature_c - sunroom.temperature_c).abs() > 1e-6,
        "the declared partition and doorway couple the zones"
    );
}

fn synthetic_two_zone_toml(
    manifest_before_tables: &str,
    ventilation_table: &str,
    boundaries: &str,
) -> String {
    format!(
        r#"{manifest_before_tables}
[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 7200
time_res = 3600
master_seed = 0

[schedule]
occupants_present = false

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.0
{ventilation_table}
{boundaries}
"#
    )
}

const TWO_ZONE_MANIFEST_ZONES: &str = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 36.0
volume_m3 = 97.2

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65
"#;

#[test]
fn multi_zone_unbound_hvac_and_zero_exterior_basis_leakage_fail_closed() {
    use hares_core::{Dwelling, DwellingBlueprint};
    // Two conditioned zones with no manifest hvac_bindings fail closed.
    let mut unbound_hvac = cz2a_config(3600, 900, None);
    unbound_hvac.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"
schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 200.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
[[zones]]
key = "bedroom"
conditioning = "conditioned"
floor_area_m2 = 37.161216
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0
"#,
    )));
    let err = DwellingBlueprint::from_config(unbound_hvac)
        .err()
        .expect("unbound multi-zone HVAC must fail closed");
    assert!(
        err.to_string().contains("explicit zone binding"),
        "the error names the missing binding: {err}"
    );

    // Positive leakage with no outdoor-facing envelope area fails closed.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("no_exposure.toml");
    std::fs::write(
        &path,
        synthetic_two_zone_toml(
            TWO_ZONE_MANIFEST_ZONES,
            "",
            r#"
[[boundaries]]
id = "wall-internal"
boundary_type = "Wall"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"

[[boundaries]]
id = "roof-internal"
boundary_type = "Roof"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"

[[boundaries]]
id = "floor-internal"
boundary_type = "Floor"
area_m2 = 10.0
interior_zone = "Conditioned"
exterior_zone = "Conditioned"
"#,
        )
        .replace("[infiltration]\nach = 0.0", "[infiltration]\nach = 0.5"),
    )
    .expect("write no-exposure toml");
    let err = Dwelling::from_toml_config(&path)
        .err()
        .expect("positive leakage with zero exterior exposure must fail closed");
    assert!(
        err.to_string().contains("outdoor-facing envelope area"),
        "the error names the zero exterior basis: {err}"
    );
}

#[test]
fn per_zone_scheduled_mechanical_ventilation_acts_on_the_declared_zone() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let manifest_with_vent = TWO_ZONE_MANIFEST_ZONES.replace(
        "volume_m3 = 32.4",
        "volume_m3 = 32.4\nventilation_schedule_column = \"ventilation_flow_m3_s\"",
    );
    let without_path = dir.path().join("without.toml");
    let with_path = dir.path().join("with.toml");
    std::fs::write(
        &without_path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write control toml");
    std::fs::write(
        &with_path,
        synthetic_two_zone_toml(&manifest_with_vent, &ventilation, ""),
    )
    .expect("write ventilated toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("dwelling builds");
        dwelling.step().expect("step runs");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let without = run(&without_path);
    let with = run(&with_path);
    assert!(
        (without - with).abs() > 1e-6,
        "the per-zone schedule changes the sunroom temperature: {without} vs {with}"
    );
}

#[test]
fn manifest_occupancy_shares_deposit_gains_in_their_declared_zones() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = |living_share: f64, sunroom_share: f64| {
        format!(
            "{}\n[[occupancy]]\nzone_key = \"living\"\nshare = {living_share}\n[[occupancy]]\nzone_key = \"sunroom\"\nshare = {sunroom_share}\n",
            TWO_ZONE_MANIFEST_ZONES
        )
    };
    let path = |name: &str, body: String| {
        let path = dir.path().join(name);
        let toml = synthetic_two_zone_toml(&body, "", "")
            .replace("occupants_present = false", "occupants_present = true");
        std::fs::write(&path, toml).expect("write toml");
        path
    };
    let living_only = path("living.toml", manifest(1.0, 0.0));
    let shared = path("shared.toml", manifest(0.5, 0.5));
    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("dwelling builds");
        dwelling.step().expect("step runs");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let living_only_temp = run(&living_only);
    let shared_temp = run(&shared);
    assert!(
        shared_temp > living_only_temp + 1e-6,
        "the sunroom occupancy share warms the sunroom: {living_only_temp} vs {shared_temp}"
    );
}

#[test]
fn manifest_zone_load_binding_routes_a_load_to_its_declared_zone() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = r#"schema_version = 1
internal_gains_w = 500.0
internal_gains_constant = true
internal_gains_sensible_fraction = 1.0

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 64.8

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 64.8

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "sunroom"
share = 0.5

[[zone_loads]]
load = "Plug Loads"
zone_key = "sunroom"
"#;
    let toml = format!(
        "{manifest}
[simulation]
start_time = \"2024-01-01T00:00:00-07:00\"
duration = 7200
time_res = 3600
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = \"IdealHVAC\"
fuel = \"electricity\"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"
    );
    let run = |target: &str| {
        let path = dir.path().join(format!("zone-load-{target}.toml"));
        let edited = toml.replace(
            "load = \"Plug Loads\"\nzone_key = \"sunroom\"",
            &format!("load = \"Plug Loads\"\nzone_key = \"{target}\""),
        );
        std::fs::write(&path, edited).expect("write toml");
        let mut dwelling = Dwelling::from_toml_config(&path).expect("zone-load dwelling builds");
        dwelling.step().expect("zone-load dwelling steps");
        dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id.0 == 2)
            .expect("sunroom zone")
            .temperature_c
    };
    let load_in_living = run("living");
    let load_in_sunroom = run("sunroom");
    assert!(
        load_in_sunroom > load_in_living + 1e-6,
        "moving the plug load into the sunroom must warm the sunroom: {load_in_living} vs {load_in_sunroom}"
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
fn conductive_door_link_must_connect_the_doorways_zones() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let Some(InputSource::Text(text)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    let edited = text.replace(
        "open_fraction = 1.0",
        "open_fraction = 1.0\ndoor_id = \"Door1\"",
    );
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(edited)));
    let err = Dwelling::from_config(config)
        .err()
        .expect("an exterior Door linked to an inter-zone doorway must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Door1") && message.contains("not the doorway's declared zones"),
        "the error names the mismatched door endpoints: {message}"
    );
}

#[test]
fn synthetic_toml_rejects_sidecar_only_floor_area_apportionment() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = TWO_ZONE_MANIFEST_ZONES.replace(
        "schema_version = 1",
        "schema_version = 1\napportion_by_floor_area = true",
    );
    let path = dir.path().join("synthetic-apportion.toml");
    std::fs::write(&path, synthetic_two_zone_toml(&manifest, "", "")).expect("write toml");
    let err = Dwelling::from_toml_config(&path)
        .err()
        .expect("SyntheticTomlConfig must reject apportion_by_floor_area");
    assert!(
        err.to_string().contains("HPXML ZoneManifest sidecar"),
        "the error names the supported surface: {err}"
    );
}

#[test]
fn sidecar_apportionment_rejects_an_already_multi_zone_source() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.hpxml =
        InputSource::Path(project_root().join("tests/fixtures/hpxml/zones_spaces_v42.xml"));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0

[[zones]]
key = "sunroom"
conditioning = "unconditioned"
floor_area_m2 = 20.0
volume_m3 = 50.0
"#,
    )));
    let err = Dwelling::from_config(config)
        .err()
        .expect("apportioning an already multi-zone source must fail closed");
    assert!(
        err.to_string().contains("single-zone HPXML source"),
        "the error names the single-zone source restriction: {err}"
    );
}

#[test]
fn apportionment_binds_single_instance_appliances_to_the_conditioned_host_regardless_of_manifest_order()
 {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
apportion_by_floor_area = true

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
floor_area_m2 = 37.161216
volume_m3 = 90.613909

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 74.322432
volume_m3 = 181.227817
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[partitions]]
zone_a = "living"
zone_b = "sunroom"
area_m2 = 8.0
r_value_m2_k_w = 0.65

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "living"

[[hvac_bindings]]
equipment = "CoolingSystem1"
zone_key = "living"
"#,
    )));
    let dwelling = Dwelling::from_config(config).expect("the apportioned dwelling builds");
    let model = dwelling.resolved_model();
    let living = model
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("zone 1 exists");
    assert_eq!(
        living.floor_area_m2,
        Some(74.322432),
        "zone 1 is the conditioned living zone even though the manifest lists sunroom first"
    );
    let water_heater = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == hares_types::EndUse::WATER_HEATING)
        .expect("the fixture carries a water heater");
    assert_eq!(
        water_heater.descriptor().zone,
        Some(hares_types::ZoneId(1)),
        "the single-instance water heater binds to the conditioned host, not the first manifest zone"
    );
}

#[test]
fn attached_non_primary_ventilation_fan_routes_to_declared_zone_and_unbound_fails_closed() {
    use hares_core::Dwelling;
    let run = |target: &str| {
        let mut config = multi_zone_manifest_config();
        let InputSource::Text(text) = &config.hpxml else {
            panic!("helper carries a text HPXML");
        };
        let xml = text.replace(
            "<AttachedToZone idref=\"living\"/>",
            &format!("<AttachedToZone idref=\"{target}\"/>"),
        );
        config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
        config
    };

    let config = run("sunroom");
    let mut dwelling = Dwelling::from_config(config).expect("attached sunroom fan builds");
    let rated_flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the attached fan registers its flow on the sunroom zone");
    assert!(
        rated_flow > 0.0,
        "the sunroom's registered ventilation flow is positive: {rated_flow}"
    );
    assert!(
        !dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .contains_key(&hares_types::ZoneId(1)),
        "the non-primary fan must not register flow on the primary zone"
    );
    for _ in 0..4 {
        dwelling.step().expect("the attached fan step runs");
    }
    let sunroom_with_fan = dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&hares_types::ZoneId(2))
            .copied(),
        Some(rated_flow),
        "the per-step flow propagation keeps targeting the declared zone"
    );

    let config = run("living");
    let mut living_fan = Dwelling::from_config(config).expect("attached living fan builds");
    for _ in 0..4 {
        living_fan.step().expect("the primary fan step runs");
    }
    let sunroom_without_fan = living_fan
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 2)
        .expect("sunroom zone")
        .temperature_c;
    assert!(
        (sunroom_with_fan - sunroom_without_fan).abs() > 1e-6,
        "routing the fan to the sunroom changes the sunroom temperature: {sunroom_with_fan} vs {sunroom_without_fan}"
    );

    // An unbound fan in a multi-zone building fails closed.
    let mut unbound = multi_zone_manifest_config();
    unbound.hpxml = InputSource::Path(
        project_root().join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml"),
    );
    let err = Dwelling::from_config(unbound)
        .err()
        .expect("an unbound multi-zone fan must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Ventilation Fan") && message.contains("explicit zone binding"),
        "the error names the unbound fan: {message}"
    );
}

#[test]
fn primary_zone_and_one_zone_scheduled_ventilation_keep_the_global_column_path() {
    use hares_core::Dwelling;
    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let with_primary = TWO_ZONE_MANIFEST_ZONES.replace(
        "volume_m3 = 97.2",
        "volume_m3 = 97.2\nventilation_schedule_column = \"ventilation_flow_m3_s\"",
    );
    let without_path = dir.path().join("without-primary.toml");
    let with_path = dir.path().join("with-primary.toml");
    std::fs::write(
        &without_path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write control toml");
    std::fs::write(
        &with_path,
        synthetic_two_zone_toml(&with_primary, &ventilation, ""),
    )
    .expect("write primary-ventilated toml");

    let run = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("primary scheduled vent builds");
        for _ in 0..2 {
            dwelling.step().expect("primary scheduled vent steps");
        }
        let temps: Vec<f64> = dwelling
            .latest_env()
            .zones
            .iter()
            .map(|zone| zone.temperature_c)
            .collect();
        let cols = dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_schedule_cols
            .clone();
        (temps, cols)
    };
    let (without_temps, without_cols) = run(&without_path);
    let (with_temps, with_cols) = run(&with_path);
    assert_eq!(
        with_temps, without_temps,
        "the primary zone's global-column declaration must deduplicate to the untouched legacy path"
    );
    assert!(
        with_cols.is_empty(),
        "the primary declaration does not add a duplicate per-zone schedule entry: {with_cols:?}"
    );
    assert!(without_cols.is_empty());

    let manifest = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 48.0
volume_m3 = 129.6
ventilation_schedule_column = "ventilation_flow_m3_s"
"#;
    let legacy_path = dir.path().join("legacy-vent.toml");
    let manifest_path = dir.path().join("normalized-vent.toml");
    std::fs::write(
        &legacy_path,
        format!("{}{}", synthetic_toml(""), ventilation),
    )
    .expect("write legacy scheduled-vent toml");
    std::fs::write(
        &manifest_path,
        format!("{}{}", synthetic_toml(manifest), ventilation),
    )
    .expect("write manifest scheduled-vent toml");
    let run_one = |path: &std::path::Path| {
        let mut dwelling = Dwelling::from_toml_config(path).expect("synthetic dwelling builds");
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(dwelling.step().expect("synthetic step runs"));
        }
        let resolved = dwelling.resolved_model().clone();
        let run = dwelling.finish().expect("synthetic run finishes");
        (
            steps,
            run.metrics.clone(),
            resolved,
            run.reports
                .iter()
                .flat_map(|report| report.batches().iter().cloned())
                .collect::<Vec<_>>(),
        )
    };
    let legacy = run_one(&legacy_path);
    let candidate = run_one(&manifest_path);
    assert_same_observables(
        "one-zone SyntheticTomlConfig scheduled ventilation",
        &legacy,
        &candidate,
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
fn one_zone_declarations_preserve_explicit_space_volume() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text().replace(
        "<Enclosure>",
        r#"<Zones>
  <Zone>
    <SystemIdentifier id="custom_living"/>
    <ZoneType>conditioned</ZoneType>
    <Spaces>
      <Space>
        <SystemIdentifier id="custom_space"/>
        <FloorArea units="m2">111.483648</FloorArea>
        <Volume units="m3">333.0</Volume>
      </Space>
    </Spaces>
  </Zone>
</Zones>
<Enclosure>"#,
    );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    let dwelling = Dwelling::from_config(config).expect("the one-zone declaration builds");
    let zone = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the conditioned zone resolves");
    assert_eq!(
        zone.volume_m3, 333.0,
        "the standard Space/Volume must not be replaced by the legacy building-average volume"
    );

    let mut manifest_config = cz2a_config(3600, 900, None);
    manifest_config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 333.0
"#,
    )));
    let dwelling =
        Dwelling::from_config(manifest_config).expect("the one-zone sidecar declaration builds");
    let zone = dwelling
        .resolved_model()
        .zones
        .iter()
        .find(|zone| zone.id.0 == 1)
        .expect("the sidecar conditioned zone resolves");
    assert_eq!(
        zone.volume_m3, 333.0,
        "sidecar identity normalization must preserve explicit volume too"
    );
}

#[test]
fn one_zone_manifest_preserves_attached_hpxml_zone_references() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text()
        .replace(
            "<SystemIdentifier id='HeatingSystem1'/>",
            "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='CoolingSystem1'/>",
            "<SystemIdentifier id='CoolingSystem1'/><AttachedToZone idref=\"living\"/>",
        )
        .replace(
            "<SystemIdentifier id='WholeVentilationFan'/>",
            "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
        );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
"#,
    )));
    let dwelling = Dwelling::from_config(config)
        .expect("one-zone normalization must preserve HPXML references to the manifest zone");
    let blueprint = dwelling.blueprint();
    let building = blueprint.inputs().hpxml.building();
    assert!(!building.is_multi_zone());
    assert_eq!(
        building.zones[0].key.as_str(),
        "conditioned",
        "the resolved building normalizes to the legacy conditioned key"
    );
    let manifest = blueprint
        .zone_manifest()
        .expect("the normalized manifest stays attached to the blueprint");
    assert_eq!(
        manifest.zones[0].key.as_str(),
        "conditioned",
        "the retained manifest normalizes with the building"
    );

    let mut dangling = cz2a_config(3600, 900, None);
    dangling.hpxml = InputSource::Text(std::sync::Arc::from(cz2a_xml_text().replace(
        "<SystemIdentifier id='HeatingSystem1'/>",
        "<SystemIdentifier id='HeatingSystem1'/><AttachedToZone idref=\"nowhere\"/>",
    )));
    dangling.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        r#"schema_version = 1
[[zones]]
key = "living"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
"#,
    )));
    let err = Dwelling::from_config(dangling)
        .err()
        .expect("an arbitrary dangling AttachedToZone must still fail closed");
    assert!(
        err.to_string().contains("matches no declared zone"),
        "the dangling reference names the unresolved id: {err}"
    );
}

#[test]
fn manifest_binds_a_ventilation_fan_to_a_floating_zone() {
    use hares_core::Dwelling;
    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replace(
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
        "<SystemIdentifier id='WholeVentilationFan'/>",
    )));
    let Some(InputSource::Text(manifest)) = &config.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(format!(
        "{manifest}\n[[hvac_bindings]]\nequipment = \"WholeVentilationFan\"\nzone_key = \"sunroom\"\n"
    ))));
    let dwelling = Dwelling::from_config(config).expect("a fan may serve a floating indoor zone");
    let flow = dwelling
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the sidecar routes the fan to the sunroom");
    assert!(flow > 0.0);

    let mut invalid = multi_zone_manifest_config();
    let Some(InputSource::Text(manifest)) = &invalid.zone_manifest else {
        panic!("helper carries a text manifest");
    };
    invalid.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(manifest.replace(
        "equipment = \"HeatingSystem1\"\nzone_key = \"living\"",
        "equipment = \"HeatingSystem1\"\nzone_key = \"sunroom\"",
    ))));
    let err = Dwelling::from_config(invalid)
        .err()
        .expect("space-conditioning equipment still requires a conditioned zone");
    assert!(
        err.to_string().contains("conditioned zone"),
        "the error names the conditioned-zone rule: {err}"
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

/// A secondary-zone ventilation fan's effective (schedule-scaled) flow is
/// runtime solver state; checkpoint restore must resume it instead of the
/// construction-time rated flow.
#[test]
fn secondary_zone_effective_ventilation_flow_survives_checkpoint_restore() {
    use hares_core::Dwelling;

    let mut config = multi_zone_manifest_config();
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    let xml = xml
        .replace(
            "<AttachedToZone idref=\"living\"/>",
            "<AttachedToZone idref=\"sunroom\"/>",
        )
        .replace(
            "<HoursInOperation>24.0</HoursInOperation>",
            "<HoursInOperation>8.0</HoursInOperation>",
        );
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml));

    let mut continuous = Dwelling::from_config(config.clone()).expect("continuous dwelling builds");
    continuous.step().expect("continuous step runs");
    let saved_flow = continuous
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the sunroom fan sets a secondary-zone effective flow");
    assert!(saved_flow > 0.0);

    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
    let mut restored = Dwelling::from_config(config).expect("restore target builds");
    let rated_flow = restored
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the restore target carries the rated flow before load");
    assert_ne!(
        rated_flow.to_bits(),
        saved_flow.to_bits(),
        "the test is non-vacuous only when the effective flow differs from the rated flow"
    );
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores");

    let restored_flow = restored
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&hares_types::ZoneId(2))
        .copied()
        .expect("the restored solver retains the secondary-zone entry");
    assert_eq!(
        restored_flow.to_bits(),
        saved_flow.to_bits(),
        "the scheduled effective flow must survive checkpoint restore bitwise"
    );

    let mut expected_steps = Vec::new();
    for _ in 0..3 {
        expected_steps.push(
            continuous
                .step()
                .expect("continuous post-restore step runs"),
        );
    }
    let mut actual_steps = Vec::new();
    for _ in 0..3 {
        actual_steps.push(restored.step().expect("restored post-restore step runs"));
    }
    assert_eq!(
        actual_steps, expected_steps,
        "subsequent step results must match the uninterrupted run"
    );
    let continuous_result = continuous.finish().expect("continuous run finishes");
    let restored_result = restored.finish().expect("restored run finishes");
    assert_eq!(
        restored_result.reports[0].batches(),
        continuous_result.reports[0].batches(),
        "subsequent frames must match the uninterrupted run"
    );
}

/// Every explicitly bound ventilation fan reaches its declared zone, not
/// just the first resolved fan in the roster.
#[test]
fn each_bound_ventilation_fan_reaches_its_declared_zone() {
    use hares_core::Dwelling;

    let first = hares_types::ZoneId(1);
    let second = hares_types::ZoneId(2);
    let one_fan = multi_zone_manifest_config();
    let two_fan = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SecondVentilationFan'/>
              <FanType>exhaust only</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let mut single = Dwelling::from_config(one_fan).expect("one-fan dwelling builds");
    let mut both = Dwelling::from_config(two_fan).expect("two-fan dwelling builds");
    let sunroom_flow = both
        .thermal_solver()
        .config()
        .ventilation
        .zone_flow_m3_s
        .get(&second)
        .copied()
        .expect("the second fan's sunroom flow reaches the solver");
    assert!(sunroom_flow > 0.0);
    assert_eq!(
        both.thermal_solver().config().ventilation_flow_m3_s,
        single.thermal_solver().config().ventilation_flow_m3_s,
        "the non-primary fan must not clobber the primary fan's scalar flow"
    );
    assert!(
        !single
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .contains_key(&second),
        "the one-fan control has no sunroom ventilation entry"
    );
    assert_eq!(
        both.thermal_solver().config().indoor_zone_id,
        first,
        "the primary zone fixture stays zone 1"
    );

    single.step().expect("one-fan step runs");
    both.step().expect("two-fan step runs");
    let single_sunroom = single
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == second)
        .expect("sunroom zone")
        .temperature_c;
    let both_sunroom = both
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == second)
        .expect("sunroom zone")
        .temperature_c;
    assert!(
        (both_sunroom - single_sunroom).abs() > 1e-6,
        "the second fan must couple live to its sunroom zone: {both_sunroom} vs {single_sunroom}"
    );
    assert!(
        both.thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&second)
            .is_some_and(|flow| *flow > 0.0),
        "the per-step propagation keeps the second fan's zone flow"
    );
}

#[test]
fn multi_zone_ventilation_rejects_mixed_fan_recovery_models() {
    let config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SunroomHrv'/>
              <FanType>heat recovery ventilator</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let err = hares_core::Dwelling::from_config(config)
        .err()
        .expect("mixed exhaust and HRV physics must not silently share one global recovery model");
    assert!(
        err.to_string().contains("ventilation fans") && err.to_string().contains("recovery"),
        "the rejection names the unsupported mixed recovery settings: {err}"
    );
}

#[test]
fn multi_zone_ventilation_rejects_multiple_heat_recovery_fans() {
    let mut config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SunroomHrv'/>
              <FanType>heat recovery ventilator</FanType>
              <RatedFlowRate>56.99</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="sunroom"/>
              <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>
              <FanPower>19.95</FanPower>
            </VentilationFan>"#,
    );
    let InputSource::Text(xml) = &config.hpxml else {
        panic!("helper carries a text HPXML");
    };
    config.hpxml = InputSource::Text(std::sync::Arc::from(xml.replacen(
        "<FanType>exhaust only</FanType>",
        "<FanType>heat recovery ventilator</FanType><SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>",
        1,
    )));

    let err = hares_core::Dwelling::from_config(config).err().expect(
        "two HRVs can diverge under bypass or defrost and cannot share global effectiveness",
    );
    assert!(
        err.to_string().contains("at most one heat-recovery fan"),
        "the rejection names the multi-zone heat-recovery limit: {err}"
    );
}

#[test]
fn multi_zone_ventilation_rejects_duplicate_zone_fans() {
    let config = multi_zone_config_with_second_fan(
        r#"<VentilationFan>
              <SystemIdentifier id='SecondLivingFan'/>
              <FanType>exhaust only</FanType>
              <RatedFlowRate>30.0</RatedFlowRate>
              <HoursInOperation>24.0</HoursInOperation>
              <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
              <AttachedToZone idref="living"/>
              <FanPower>10.0</FanPower>
            </VentilationFan>"#,
    );

    let err = hares_core::Dwelling::from_config(config)
        .err()
        .expect("two fans in one zone must not silently overwrite each other's flow");
    assert!(
        err.to_string().contains("both target zone 1"),
        "the rejection names the duplicated zone binding: {err}"
    );
}

/// Build an initialized live ventilation fan for the public roster
/// add/replace path.
fn live_ventilation_fan(
    dwelling: &hares_core::Dwelling,
    name: &str,
    zone: hares_types::ZoneId,
    ventilation_type: &str,
    sensible_effectiveness: Option<f64>,
) -> Box<dyn hares_equipment::Equipment> {
    use hares_equipment::{EquipmentConfig, EquipmentRegistry, VentilationConfig};

    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Ventilation Fan".to_string(),
        VentilationConfig {
            equipment_id: None,
            zone_id: Some(zone.0),
            flow_rate_m3_s: 0.03,
            fan_power_w: Some(20.0),
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness,
            latent_effectiveness: None,
            bypass_temp_min_c: None,
            bypass_temp_max_c: None,
            bypass_indoor_min_temp_c: None,
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: Some(ventilation_type.to_string()),
            balanced: Some(ventilation_type != "exhaust only"),
            hours_in_operation: None,
        },
    )
    .expect("the fan config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Ventilation Fan", config.clone())
        .expect("the fan constructs");
    equipment
        .init(&config, dwelling.latest_env())
        .expect("the fan initializes against the dwelling environment");
    equipment
}

#[test]
fn live_ventilation_fan_addition_rejects_duplicate_zone() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let before = dwelling.equipment().len();
    let fan = live_ventilation_fan(
        &dwelling,
        "SecondLivingFan",
        ZoneId(1),
        "exhaust only",
        None,
    );
    let err = dwelling
        .add_equipment(fan)
        .expect_err("a live second fan in one zone must be rejected like construction");
    assert!(
        err.to_string().contains("both target zone 1"),
        "the rejection names the duplicated zone binding: {err}"
    );
    assert_eq!(
        dwelling.equipment().len(),
        before,
        "a rejected fan addition leaves the roster unchanged"
    );
}

#[test]
fn live_ventilation_fan_replacement_excludes_evicted_and_checks_survivors() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let sunroom_fan =
        live_ventilation_fan(&dwelling, "SunroomFan", ZoneId(2), "exhaust only", None);
    dwelling
        .add_equipment(sunroom_fan)
        .expect("a compatible fan in another zone joins the live roster");

    let duplicate =
        live_ventilation_fan(&dwelling, &existing_name, ZoneId(2), "exhaust only", None);
    let err = match dwelling.replace_equipment(&existing_name, duplicate) {
        Ok(_) => panic!("a replacement targeting a surviving fan's zone must be rejected"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("both target zone 2"),
        "the rejection names the surviving duplicate zone: {err}"
    );

    let replacement =
        live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "exhaust only", None);
    let evicted = dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("replacing a fan in its own zone must not collide with the evicted fan");
    assert_eq!(evicted.descriptor().name, existing_name);
    let zones: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().zone)
        .collect();
    assert_eq!(zones, vec![Some(ZoneId(1)), Some(ZoneId(2))]);
}

#[test]
fn live_ventilation_fan_removal_clears_zone_flow() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let sunroom = ZoneId(2);
    let fan = live_ventilation_fan(&dwelling, "SunroomFan", sunroom, "exhaust only", None);
    dwelling
        .add_equipment(fan)
        .expect("a compatible secondary-zone fan joins");
    dwelling
        .step()
        .expect("the fan propagates its effective flow");
    assert!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .zone_flow_m3_s
            .get(&sunroom)
            .is_some_and(|flow| *flow > 0.0),
        "the live fan reaches the secondary zone before removal"
    );

    dwelling
        .remove_equipment("SunroomFan")
        .expect("the live fan leaves the roster");
    for step in 0..2 {
        assert!(
            !dwelling
                .thermal_solver()
                .config()
                .ventilation
                .zone_flow_m3_s
                .contains_key(&sunroom),
            "the removed fan leaves no active zone flow at boundary {step}"
        );
        if step == 0 {
            dwelling.step().expect("the dwelling steps without the fan");
        }
    }
}

#[test]
fn live_fan_removal_restores_the_balanced_no_fan_baseline() {
    use hares_core::Dwelling;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let fan_names: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .collect();
    assert!(
        !fan_names.is_empty(),
        "the fixture starts with a bound ventilation fan"
    );
    for name in fan_names {
        dwelling
            .remove_equipment(&name)
            .expect("the live fan leaves the roster");
    }

    let config = dwelling.thermal_solver().config();
    assert!(!config.ventilation.balanced);
    assert_eq!(
        config.ventilation.mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
        "removing the last fan restores the construction balanced baseline"
    );
    assert_eq!(config.ventilation.sensible_recovery_efficiency, 0.0);
    assert_eq!(config.ventilation.latent_recovery_efficiency, 0.0);
    assert_eq!(config.ventilation_flow_m3_s, 0.0);
    assert!(config.ventilation.zone_flow_m3_s.is_empty());
}

#[test]
fn live_fan_changes_reconcile_scheduled_flow_and_direction() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let dir = tempfile::tempdir().expect("tempdir");
    let schedule = std::iter::repeat_n("1.0", 24)
        .collect::<Vec<_>>()
        .join(", ");
    let ventilation = format!("\n[ventilation]\nflow_schedule_m3_s = [{schedule}]\n");
    let path = dir.path().join("scheduled-ventilation.toml");
    std::fs::write(
        &path,
        synthetic_two_zone_toml(TWO_ZONE_MANIFEST_ZONES, &ventilation, ""),
    )
    .expect("write scheduled ventilation toml");
    let ventilation_conductance = |dwelling: &mut Dwelling| -> f64 {
        dwelling.step().expect("the scheduled step runs");
        let gains = dwelling.thermal_solver().component_gains();
        let zone_temp = dwelling
            .latest_env()
            .zones
            .iter()
            .find(|zone| zone.id == ZoneId(1))
            .expect("the living zone is present")
            .temperature_c;
        let delta_t = dwelling.latest_env().weather.outdoor_temp_c - zone_temp;
        gains.ventilation_w / delta_t
    };

    let mut fan_free = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    assert_eq!(
        fan_free
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        "a nonzero scheduled flow starts with no declared mechanical direction"
    );
    let fan_free_conductance = ventilation_conductance(&mut fan_free);
    assert!(fan_free_conductance > 0.0);

    let mut dwelling = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    let fan = live_ventilation_fan(&dwelling, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    dwelling
        .add_equipment(fan)
        .expect("the HRV joins the live roster");
    assert_eq!(
        dwelling
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced
    );
    let live_conductance = ventilation_conductance(&mut dwelling);
    assert!(
        (live_conductance - 0.25 * fan_free_conductance).abs() <= 1e-9 * fan_free_conductance,
        "a 0.75-recovery HRV must leave 25% of the fan-free sensible ventilation conductance: \
         {live_conductance} vs {}",
        0.25 * fan_free_conductance
    );

    let mut fresh = Dwelling::from_toml_config(&path).expect("fresh scheduled dwelling builds");
    let fresh_fan = live_ventilation_fan(&fresh, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    fresh
        .add_equipment(fresh_fan)
        .expect("the fresh HRV joins the roster");
    let fresh_conductance = ventilation_conductance(&mut fresh);
    assert_eq!(
        live_conductance.to_bits(),
        fresh_conductance.to_bits(),
        "the live HRV addition must match a freshly built HRV dwelling"
    );

    let mut removed = Dwelling::from_toml_config(&path).expect("scheduled dwelling builds");
    let removed_fan = live_ventilation_fan(&removed, "LivingFan", ZoneId(1), "hrv", Some(0.75));
    removed
        .add_equipment(removed_fan)
        .expect("the removable HRV joins the roster");
    removed
        .remove_equipment("LivingFan")
        .expect("the live fan leaves the roster");
    assert_eq!(
        removed
            .thermal_solver()
            .config()
            .ventilation
            .mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
        "removing the last fan restores the scheduled-flow unknown baseline"
    );
    let removed_conductance = ventilation_conductance(&mut removed);
    assert_eq!(
        removed_conductance.to_bits(),
        fan_free_conductance.to_bits(),
        "removing the HRV restores 100% of the fan-free sensible ventilation conductance"
    );
}

#[test]
fn live_ventilation_fan_replacement_updates_the_thermal_recovery_model() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let replacement = live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "hrv", Some(0.75));
    dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("the only fan can change recovery type on replacement");

    let ventilation = &dwelling.thermal_solver().config().ventilation;
    assert!(
        ventilation.balanced,
        "the replacement HRV must enable the envelope's balanced recovery path"
    );
    assert_eq!(ventilation.sensible_recovery_efficiency, 0.75);
    assert_eq!(
        ventilation.mechanical_direction,
        hares_physics::duct_model::MechanicalVentilationDirection::Balanced
    );
}

#[test]
fn live_ventilation_fan_addition_enforces_shared_physics_and_single_recovery_core() {
    use hares_core::Dwelling;
    use hares_types::ZoneId;

    let mut dwelling =
        Dwelling::from_config(multi_zone_manifest_config()).expect("multi-zone dwelling builds");
    let existing_name = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.ventilation_roster_physics().is_some())
        .map(|equipment| equipment.descriptor().name.clone())
        .expect("the assembled dwelling carries the manifest-bound fan");
    let mixed = live_ventilation_fan(&dwelling, "SunroomHrv", ZoneId(2), "hrv", Some(0.75));
    let err = dwelling
        .add_equipment(mixed)
        .expect_err("mixing an exhaust fan and an HRV across zones must fail closed");
    assert!(
        err.to_string()
            .contains("must share one balanced, direction, and recovery configuration"),
        "the rejection names the shared-physics rule: {err}"
    );

    let replacement = live_ventilation_fan(&dwelling, &existing_name, ZoneId(1), "hrv", Some(0.75));
    dwelling
        .replace_equipment(&existing_name, replacement)
        .expect("replacing the only fan with an HRV must not collide with the evicted unit");
    let second_recovery =
        live_ventilation_fan(&dwelling, "SunroomHrv", ZoneId(2), "hrv", Some(0.75));
    let err = dwelling
        .add_equipment(second_recovery)
        .expect_err("a live second heat-recovery fan must fail closed");
    assert!(
        err.to_string().contains("at most one heat-recovery fan"),
        "the rejection names the single-recovery rule: {err}"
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

fn single_indoor_auxiliary_manifest() -> &'static str {
    r#"
schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 111.483648
volume_m3 = 271.84176
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "parking"
kind = "garage"
conditioning = "unconditioned"
floor_area_m2 = 111.483648
volume_m3 = 100.0

[[hvac_bindings]]
equipment = "HeatingSystem1"
zone_key = "parking"
"#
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
        Err(err)
            if err.to_string().contains("non-indoor")
                || err.to_string().contains("conditioned zone") => {}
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
