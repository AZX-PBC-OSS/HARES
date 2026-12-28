//! Multi-zone blueprint behavior: identity.

use super::*;
use crate::multizone_fixture::*;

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

#[test]
fn one_zone_declarations_preserve_explicit_space_volume() {
    use hares_core::Dwelling;
    let mut config = cz2a_config(3600, 900, None);
    let xml = cz2a_xml_text()
        .replace(
            "<ConditionedBuildingVolume>9600.0</ConditionedBuildingVolume>",
            "",
        )
        .replace(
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
