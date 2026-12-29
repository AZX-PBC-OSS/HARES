//! Multi-head mini-split input assembly: blueprint validation, manifest
//! materialization, synthetic TOML, and the live add/replace gate.

mod common;

use std::sync::Arc;

use common::{cz2a_config, project_root};
use hares_core::{Dwelling, DwellingBlueprint, DwellingBlueprintBuilder, DwellingConfig};
use hares_input::{EquipmentSpec, InputSource};
use hares_types::{HaresError, ZoneId, ZoneKey};
use serde_json::json;

fn fixture_xml() -> String {
    std::fs::read_to_string(
        project_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("multi-head fixture reads")
}

fn occupancy_tables() -> &'static str {
    r#"[[zones]]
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
"#
}

fn manifest_with(extra: &str) -> String {
    format!("schema_version = 1\n\n{}{}", occupancy_tables(), extra)
}

fn manifest_mini_split(equipment: &str) -> String {
    format!(
        r#"[[mini_split_systems]]
equipment = "{equipment}"
[mini_split_systems.outdoor]
pan_heater_w = 120.0
[mini_split_systems.outdoor.cooling]
rating = {{ kind = "SEER2", value = 18.0 }}
rated_capacity_w = 8000.0
[mini_split_systems.outdoor.heating]
rating = {{ kind = "HSPF2", value = 9.0 }}
rated_capacity_w = 8000.0

[[mini_split_systems.heads]]
head_id = "h_liv"
zone_key = "living"
cooling_capacity_w = 3500.0
heating_capacity_w = 3600.0
rated_shr = 0.8
fan_power_w = 30.0

[[mini_split_systems.heads]]
head_id = "h_bed"
zone_key = "bedroom"
cooling_capacity_w = 2500.0
heating_capacity_w = 2600.0
rated_shr = 0.8
fan_power_w = 25.0
"#
    )
}

fn config_with_xml_and_manifest(xml: &str, manifest: Option<&str>) -> DwellingConfig {
    let mut config = cz2a_config(2 * 3600, 900, None);
    config.hpxml = InputSource::Text(Arc::from(xml));
    config.zone_manifest = manifest.map(|text| InputSource::Text(Arc::from(text)));
    config
}

fn valid_config() -> DwellingConfig {
    config_with_xml_and_manifest(&fixture_xml(), Some(&manifest_with("")))
}

fn unbound_control_xml() -> String {
    let xml = fixture_xml();
    let living_control = "          <HVACControl>\n            <SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    let bound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    let unbound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <ConnectedDevice>\n              <IsConnected>true</IsConnected>\n              <DemandResponseCapability>false</DemandResponseCapability>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>75</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    assert!(xml.contains(living_control));
    assert!(xml.contains(bound_bedroom));
    let unbound = xml
        .replace(living_control, "")
        .replace(bound_bedroom, unbound_bedroom);
    assert_ne!(unbound, xml, "the unbound control was installed");
    unbound
}

fn xml_without_heat_pump() -> String {
    let xml = fixture_xml();
    let start = xml.find("<HeatPump>").expect("heat pump opens");
    let end = xml.find("</HeatPump>").expect("heat pump closes") + "</HeatPump>".len();
    format!("{}{}", &xml[..start], &xml[end..])
}

#[test]
fn explicit_multi_head_blueprint_reports_pre_build_and_post_autosize_stage_tables() {
    let builder = DwellingBlueprintBuilder::from_config(valid_config())
        .expect("the explicit multi-head blueprint builds");
    let pre = builder
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("the builder exposes the pre-build summary");
    assert_eq!(pre.heads.len(), 2);
    assert_eq!(pre.heads[0].head_id, "HeadBedroom");
    assert_eq!(pre.heads[1].head_id, "HeadLiving");
    assert!(!pre.cooling.autosize);
    assert_eq!(pre.cooling.stage_capacities_w.len(), 4);
    assert_eq!(pre.cooling.capacity_ratios.last(), Some(&1.0));
    assert_eq!(pre.heating.stage_eirs.len(), 4);
    let blueprint = builder.freeze().expect("the blueprint freezes");
    assert_eq!(
        blueprint.multi_head_stage_table("Multi Head Mini Split"),
        Some(pre.clone())
    );
    assert!(
        blueprint.multi_head_stage_table("Gas Furnace").is_none(),
        "another class has no multi-head stage table"
    );
    let dwelling = blueprint.build().expect("the dwelling builds");
    let post = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("the dwelling exposes the post-autosize summary");
    assert_eq!(post, pre, "explicit capacities preserve the stage summary");
    assert!(dwelling.multi_head_stage_table("missing").is_none());
}

#[test]
fn autosized_multi_head_stage_table_reports_deferred_then_sized_capacities() {
    let mut xml = fixture_xml();
    xml = xml.replace(
        "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>\n",
        "",
    );
    xml = xml.replace(
        "<HeatingCapacity units=\"Btu/hr\">24000</HeatingCapacity>\n",
        "",
    );
    for block in [
        "                    <CoolingCapacity units=\"Btu/hr\">12000</CoolingCapacity>\n",
        "                    <HeatingCapacity units=\"Btu/hr\">12000</HeatingCapacity>\n",
        "                    <CoolingCapacity units=\"Btu/hr\">10000</CoolingCapacity>\n",
        "                    <HeatingCapacity units=\"Btu/hr\">10000</HeatingCapacity>\n",
    ] {
        assert!(xml.contains(block), "fixture carries {block:?}");
        xml = xml.replace(block, "");
    }
    let builder = DwellingBlueprintBuilder::from_config(config_with_xml_and_manifest(
        &xml,
        Some(&manifest_with("")),
    ))
    .expect("the pending-autosize blueprint builds");
    let pre = builder
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("pre-build summary exists while autosize is pending");
    assert!(pre.cooling.autosize && pre.heating.autosize);
    assert!(pre.cooling.stage_capacities_w.is_empty());
    assert!(pre.heating.stage_capacities_w.is_empty());
    assert_eq!(pre.cooling.capacity_ratios.len(), 4);
    assert_eq!(pre.heads[0].cooling_capacity_w, 0.0);
    let blueprint = builder.freeze().expect("freezes");
    let dwelling = blueprint
        .build()
        .expect("the dwelling autosizes and builds");
    let post = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("post-autosize summary exists");
    assert!(post.cooling.autosize && post.heating.autosize);
    assert_eq!(post.cooling.stage_capacities_w.len(), 4);
    assert_eq!(post.heating.stage_capacities_w.len(), 4);
    assert!(post.heads.iter().all(|head| head.heating_capacity_w > 0.0));
    assert!(post.heads.iter().all(|head| head.cooling_capacity_w > 0.0));
    let cooling_heads: f64 = post.heads.iter().map(|head| head.cooling_capacity_w).sum();
    let heating_heads: f64 = post.heads.iter().map(|head| head.heating_capacity_w).sum();
    let cooling_top = *post.cooling.stage_capacities_w.last().expect("top stage");
    let heating_top = *post.heating.stage_capacities_w.last().expect("top stage");
    assert!(
        (cooling_top - cooling_heads).abs() <= 1e-6,
        "SizeVRF terminal-sum sizing sets outdoor top stage to sum(head rated)/CR_design=1: {cooling_top} vs {cooling_heads}"
    );
    assert!(
        (heating_top - heating_heads).abs() <= 1e-6,
        "SizeVRF terminal-sum sizing sets heating outdoor top stage to sum(head rated)/CR_design=1: {heating_top} vs {heating_heads}"
    );
}

#[test]
fn multi_head_stage_table_preserves_autosize_provenance_under_overrides() {
    let xml = fixture_xml()
        .replace(
            "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>\n",
            "",
        )
        .replace(
            "<HeatingCapacity units=\"Btu/hr\">24000</HeatingCapacity>\n",
            "",
        );
    let mut config = config_with_xml_and_manifest(&xml, Some(&manifest_with("")));
    config.settings.overrides = Some(json!({
        "Multi Head Mini Split": {
            "autosize_cooling": false,
            "autosize_heating": false
        }
    }));
    let dwelling = Dwelling::from_config(config).expect("the autosized dwelling builds");
    let table = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("post-autosize summary exists");
    assert!(
        table.cooling.autosize && table.heating.autosize,
        "overrides cannot rewrite whether the build autosized each axis"
    );
}

#[test]
fn multi_head_stage_table_ignores_overrides_that_claim_autosizing() {
    let mut config = valid_config();
    config.settings.overrides = Some(json!({
        "Multi Head Mini Split": {
            "autosize_cooling": true,
            "autosize_heating": true
        }
    }));
    let dwelling = Dwelling::from_config(config).expect("the concrete dwelling builds");
    let table = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("post-build summary exists");
    assert!(
        !table.cooling.autosize && !table.heating.autosize,
        "overrides cannot claim the build autosized an axis given concrete capacities"
    );
}

#[test]
fn multi_head_autosized_outdoor_capacity_is_terminal_sum_without_piping_division() {
    let mut xml = fixture_xml();
    xml = xml.replace(
        "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>\n",
        "",
    );
    xml = xml.replace(
        "<HeatingCapacity units=\"Btu/hr\">24000</HeatingCapacity>\n",
        "",
    );
    let builder = DwellingBlueprintBuilder::from_config(config_with_xml_and_manifest(
        &xml,
        Some(&manifest_with("")),
    ))
    .expect("explicit-head, autosized-outdoor blueprint builds");
    let pre = builder
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("pre-build summary");
    assert!(pre.cooling.autosize && pre.heating.autosize);
    assert_eq!(pre.heads[0].cooling_capacity_w, 10000.0 * 0.293_071_07);
    assert!((pre.heads[1].cooling_capacity_w - 12000.0 * 0.293_071_07).abs() < 1e-2);
    assert!(pre.cooling.stage_capacities_w.is_empty());
    let dwelling = builder
        .freeze()
        .expect("freezes")
        .build()
        .expect("autosizes and builds");
    let post = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("post-autosize summary");
    assert!(post.cooling.autosize && post.heating.autosize);
    let cooling_heads: f64 = post.heads.iter().map(|h| h.cooling_capacity_w).sum();
    let heating_heads: f64 = post.heads.iter().map(|h| h.heating_capacity_w).sum();
    let cooling_top = *post.cooling.stage_capacities_w.last().expect("top stage");
    let heating_top = *post.heating.stage_capacities_w.last().expect("top stage");
    assert!((cooling_top - cooling_heads).abs() <= 1e-6);
    assert!((heating_top - heating_heads).abs() <= 1e-6);
    // The fixture sets piping factors 0.98/0.97; SizeVRF never divides by them.
    assert!((cooling_top - cooling_heads / 0.98).abs() > 1.0);
    assert!((heating_top - heating_heads / 0.97).abs() > 1.0);
}

#[test]
fn multi_head_explicit_outdoor_capacity_outside_the_combination_ratio_envelope_fails_closed() {
    let xml = fixture_xml()
        .replace(
            "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>",
            "<CoolingCapacity units=\"Btu/hr\">1200</CoolingCapacity>",
        )
        .replace(
            "<HeatingCapacity units=\"Btu/hr\">24000</HeatingCapacity>",
            "<HeatingCapacity units=\"Btu/hr\">1200</HeatingCapacity>",
        );
    let err = match DwellingBlueprint::from_config(config_with_xml_and_manifest(
        &xml,
        Some(&manifest_with("")),
    )) {
        Ok(_) => panic!("an out-of-envelope combination ratio fails closed"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("combination ratio") && message.contains("outside the supported"),
        "got: {message}"
    );
}

#[test]
fn multi_head_manifest_mini_split_materializes_from_hpxml_zones_and_builds() {
    let xml = xml_without_heat_pump();
    let manifest = manifest_with(&manifest_mini_split("MSHP-Manifest"));
    let builder =
        DwellingBlueprintBuilder::from_config(config_with_xml_and_manifest(&xml, Some(&manifest)))
            .expect("the manifest mini-split blueprint builds");
    let table = builder
        .multi_head_stage_table("MSHP-Manifest")
        .expect("the materialized system exposes a stage table");
    assert_eq!(table.heads.len(), 2);
    assert_eq!(table.heads[0].head_id, "h_bed");
    assert_eq!(table.heads[1].head_id, "h_liv");
    let blueprint = builder.freeze().expect("freezes");
    let dwelling = blueprint.build().expect("builds");
    assert!(dwelling.multi_head_stage_table("MSHP-Manifest").is_some());
    assert!(
        dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split"),
        "the materialized composite is assembled"
    );
}

#[test]
fn manifest_mini_split_heads_inherit_their_zone_setpoints() {
    let manifest = manifest_with(&manifest_mini_split("MSHP-Manifest"));
    let dwelling = Dwelling::from_config(config_with_xml_and_manifest(
        &xml_without_heat_pump(),
        Some(&manifest),
    ))
    .expect("the manifest mini-split dwelling builds");
    let composite = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .expect("the composite is assembled");

    assert_eq!(
        composite.per_zone_setpoints_c(ZoneId(1)),
        Some((20.0, 27.0)),
        "the bedroom head uses its manifest zone's setpoints"
    );
    assert_eq!(
        composite.per_zone_setpoints_c(ZoneId(2)),
        Some((20.0, 27.0)),
        "the living head uses its manifest zone's setpoints"
    );
}

#[test]
fn manifest_mini_split_heads_use_hpxml_zone_profiles_when_manifest_setpoints_are_absent() {
    let manifest = manifest_with(&manifest_mini_split("MSHP-Manifest"))
        .replace("heating_setpoint_c = 20.0\ncooling_setpoint_c = 27.0\n", "");
    let xml = xml_without_heat_pump()
        .replace(
            "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>66</SetpointTempHeatingSeason>",
        )
        .replace(
            "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>72</SetpointTempHeatingSeason>",
        );
    let dwelling = Dwelling::from_config(config_with_xml_and_manifest(&xml, Some(&manifest)))
        .expect("the manifest mini-split dwelling builds");
    let composite = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .expect("the composite is assembled");
    for (zone, label, heating_f) in [(ZoneId(1), "bedroom", 72.0), (ZoneId(2), "living", 66.0)] {
        let (heating, cooling) = composite
            .per_zone_setpoints_c(zone)
            .expect("the head reports its setpoints");
        assert!(
            (heating - (heating_f - 32.0) * 5.0 / 9.0).abs() < 1e-12,
            "the {label} HVACControl heating profile: {heating}"
        );
        assert!(
            (cooling - (78.0 - 32.0) * 5.0 / 9.0).abs() < 1e-12,
            "the {label} HVACControl cooling profile: {cooling}"
        );
    }
}

#[test]
fn multi_head_manifest_mini_split_duplicate_identity_and_composite_hvac_binding_fail_closed() {
    let duplicate = manifest_with(&manifest_mini_split("MultiHead1"));
    let err = match DwellingBlueprint::from_config(config_with_xml_and_manifest(
        &fixture_xml(),
        Some(&duplicate),
    )) {
        Ok(_) => panic!("a manifest entry duplicating the HPXML composite fails closed"),
        Err(err) => err,
    };
    assert!(
        err.to_string()
            .contains("duplicates an existing equipment identity"),
        "got: {err}"
    );

    let bound = manifest_with(&format!(
        "{}[[hvac_bindings]]\nequipment = \"MSHP-Manifest\"\nzone_key = \"bedroom\"\n",
        manifest_mini_split("MSHP-Manifest")
    ));
    let err = match DwellingBlueprint::from_config(config_with_xml_and_manifest(
        &xml_without_heat_pump(),
        Some(&bound),
    )) {
        Ok(_) => panic!("an hvac_bindings entry naming the composite fails closed"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("cannot bind a Multi Head Mini Split")
            && message.contains("[[mini_split_systems]]"),
        "got: {message}"
    );
}

#[test]
fn blueprint_from_config_rejects_missing_per_head_control_profile() {
    let xml = fixture_xml();
    let start = xml
        .find("          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>")
        .expect("bedroom control present");
    let end = xml[start..].find("</HVACControl>").expect("control closes")
        + start
        + "</HVACControl>".len();
    let xml = format!("{}{}", &xml[..start], &xml[end..]);
    let err = match DwellingBlueprint::from_config(config_with_xml_and_manifest(
        &xml,
        Some(&manifest_with("")),
    )) {
        Ok(_) => panic!("a multi-zone control set omitting a head zone fails closed"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("head zone 'bedroom'")
            && message.contains("no explicit HVACControl profile"),
        "got: {message}"
    );
}

fn baseboard_spec(zone_key: Option<&str>, head_zone_keys: Vec<ZoneKey>) -> EquipmentSpec {
    let mut parameters = serde_json::Map::new();
    parameters.insert("heating_capacity_w".to_string(), json!(1000.0));
    parameters.insert("eir".to_string(), json!(1.0));
    EquipmentSpec {
        name: "Electric Baseboard".to_string(),
        instance_name: Some("BaseboardFixture".to_string()),
        fuel_type: hares_types::FuelType::Electric,
        parameters,
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config: None,
        system_id: None,
        zone_key: zone_key.map(ZoneKey::from),
        head_zone_keys,
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
    }
}

#[test]
fn blueprint_freeze_rejects_misplaced_head_zone_keys_and_shared_head_zones() {
    let mut builder =
        DwellingBlueprintBuilder::from_config(valid_config()).expect("the base blueprint builds");
    builder
        .add_equipment_spec(baseboard_spec(
            Some("living"),
            vec![ZoneKey::from("bedroom")],
        ))
        .expect("the baseboard spec is accepted at add time");
    let err = match builder.freeze() {
        Ok(_) => panic!("head_zone_keys on another class fails closed at freeze"),
        Err(err) => err,
    };
    assert!(
        err.to_string()
            .contains("head_zone_keys is only supported on Multi Head Mini Split equipment"),
        "got: {err}"
    );

    let mut builder =
        DwellingBlueprintBuilder::from_config(valid_config()).expect("the base blueprint builds");
    builder
        .add_equipment_spec(baseboard_spec(Some("living"), Vec::new()))
        .expect("the baseboard spec is accepted at add time");
    let err = match builder.freeze() {
        Ok(_) => panic!("another conditioning system in a head zone fails closed at freeze"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains(
            "a Multi Head Mini Split head shares the zone with another conditioning system"
        ),
        "got: {err}"
    );
}

#[test]
fn dwelling_overrides_cannot_rebind_composite_heads_away_from_head_zone_keys() {
    let mut config = valid_config();
    config.settings.overrides = Some(json!({
        "Multi Head Mini Split": {
            "heads": [
                {
                    "head_id": "HeadBedroom",
                    "zone_key": "living",
                    "heating_capacity_w": 3000.0,
                    "cooling_capacity_w": 3000.0,
                    "rated_shr": 0.8,
                    "fan_power_w": 25.0
                },
                {
                    "head_id": "HeadLiving",
                    "zone_key": "bedroom",
                    "heating_capacity_w": 3000.0,
                    "cooling_capacity_w": 3000.0,
                    "rated_shr": 0.8,
                    "fan_power_w": 30.0
                }
            ]
        }
    }));

    let err = match Dwelling::from_config(config) {
        Ok(_) => panic!("an override that disagrees with head_zone_keys fails closed"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("head_zone_keys"),
        "the mismatch names the declared binding: {err}"
    );
}

#[test]
fn blueprint_add_rejects_scalar_binding_and_missing_typed_config_on_composite() {
    let mut builder =
        DwellingBlueprintBuilder::from_config(valid_config()).expect("the base blueprint builds");
    let valid_spec = builder
        .remove_equipment("Multi Head Mini Split")
        .expect("the composite can be removed before adding the invalid specs");
    let mut scalar = valid_spec.clone();
    scalar.zone_key = Some(ZoneKey::from("living"));
    let err = builder
        .add_equipment_spec(scalar)
        .expect_err("a scalar zone binding on the composite fails closed");
    assert!(
        err.to_string().contains("conflicting zone bindings")
            && err.to_string().contains("head_zone_keys"),
        "got: {err}"
    );

    let mut missing = valid_spec;
    missing.typed_config = None;
    missing.parameters.clear();
    let err = builder
        .add_equipment_spec(missing)
        .expect_err("a composite without a resolved head declaration fails closed");
    assert!(
        err.to_string().contains("Multi Head Mini Split"),
        "got: {err}"
    );
}

#[test]
fn live_spec_multi_head_add_replace_fails_closed_atomically_and_removal_succeeds() {
    let config = valid_config();
    let mut dwelling = Dwelling::from_config(config.clone()).expect("dwelling builds");
    let checkpoint_before = dwelling.save_checkpoint().expect("checkpoint");
    let resolved_before = dwelling.resolved_model().clone();
    let ports_before = dwelling.ports.clone();
    let warnings_before = dwelling.warnings.to_vec();
    let schedule_before = dwelling.environment.schedule().column_names.clone();
    let table_before = dwelling.multi_head_stage_table("Multi Head Mini Split");
    assert!(table_before.is_some());

    let candidate = EquipmentSpec {
        name: "Multi Head Mini Split".to_string(),
        instance_name: Some("LiveMultiHead".to_string()),
        fuel_type: hares_types::FuelType::Electric,
        parameters: serde_json::Map::new(),
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config: None,
        system_id: None,
        zone_key: None,
        head_zone_keys: vec![ZoneKey::from("bedroom"), ZoneKey::from("living")],
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
    };
    let err = dwelling
        .add_equipment_spec(candidate.clone())
        .expect_err("live add of a composite fails closed");
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "live composite add returns a typed Equipment error, got {err:?}"
    );
    assert!(
        err.to_string()
            .contains("live add/replace of a Multi Head Mini Split is not supported"),
        "got: {err}"
    );

    let err = match dwelling.replace_equipment_spec(
        "Multi Head Mini Split",
        baseboard_spec(Some("living"), Vec::new()),
    ) {
        Ok(_) => panic!("replacing an existing composite fails closed"),
        Err(err) => err,
    };
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "live composite replace returns a typed Equipment error, got {err:?}"
    );
    assert!(
        err.to_string().contains("'Multi Head Mini Split'"),
        "got: {err}"
    );

    let err = dwelling
        .add_equipment_spec(baseboard_spec(
            Some("living"),
            vec![ZoneKey::from("bedroom")],
        ))
        .expect_err("head_zone_keys on a non-composite live spec fail closed");
    assert!(
        err.to_string()
            .contains("head_zone_keys is only supported on Multi Head Mini Split equipment"),
        "got: {err}"
    );

    let mut too_few = candidate;
    too_few.head_zone_keys = vec![ZoneKey::from("living")];
    let err = dwelling
        .add_equipment_spec(too_few)
        .expect_err("a composite with fewer than two heads fails closed");
    assert!(err.to_string().contains("at least 2 heads"), "got: {err}");

    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint_before,
        "failed live composite operations leave the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved_before);
    assert_eq!(dwelling.ports, ports_before);
    assert_eq!(
        dwelling.environment.schedule().column_names,
        schedule_before
    );
    assert_eq!(
        dwelling.warnings.to_vec(),
        warnings_before,
        "no warning leaks"
    );
    assert_eq!(
        dwelling.multi_head_stage_table("Multi Head Mini Split"),
        table_before
    );

    dwelling
        .remove_equipment("Multi Head Mini Split")
        .expect("live removal of a composite succeeds");
    assert!(
        dwelling
            .multi_head_stage_table("Multi Head Mini Split")
            .is_none(),
        "removal drops the composite's stage table"
    );
    assert!(
        !dwelling
            .equipment()
            .iter()
            .any(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split"),
        "the composite leaves the roster"
    );
}

#[test]
fn blueprint_builder_add_equipment_spec_accepts_a_programmatic_composite() {
    let builder = DwellingBlueprintBuilder::from_config(config_with_xml_and_manifest(
        &xml_without_heat_pump(),
        Some(&manifest_with("")),
    ))
    .expect("the base blueprint builds");
    let mut builder = builder;
    let params = json!({
        "heads": [
            {
                "head_id": "h_bed",
                "zone_key": "bedroom",
                "heating_capacity_w": 2600.0,
                "cooling_capacity_w": 2500.0,
                "rated_shr": 0.8,
                "fan_power_w": 25.0
            },
            {
                "head_id": "h_liv",
                "zone_key": "living",
                "heating_capacity_w": 3600.0,
                "cooling_capacity_w": 3500.0,
                "rated_shr": 0.82,
                "fan_power_w": 30.0
            }
        ],
        "cooling": {
            "model": "multispeed_stages",
            "stage_capacities_w": [1500.0, 2500.0, 3500.0, 6000.0],
            "stage_eirs": [0.4, 0.36, 0.32, 0.3]
        },
        "heating": {
            "model": "multispeed_stages",
            "stage_capacities_w": [1600.0, 2600.0, 3600.0, 6200.0],
            "stage_eirs": [0.5, 0.48, 0.45, 0.42]
        }
    });
    let spec = EquipmentSpec {
        name: "Multi Head Mini Split".to_string(),
        instance_name: Some("Programmatic-MSH".to_string()),
        fuel_type: hares_types::FuelType::Electric,
        parameters: params.as_object().expect("object").clone(),
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config: None,
        system_id: None,
        zone_key: None,
        head_zone_keys: vec![ZoneKey::from("bedroom"), ZoneKey::from("living")],
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
    };
    builder
        .add_equipment_spec(spec)
        .expect("the builder accepts a programmatic composite");
    let table = builder
        .multi_head_stage_table("Programmatic-MSH")
        .expect("the builder exposes the added composite's stage table");
    assert_eq!(table.heads.len(), 2);
    assert_eq!(table.cooling.stage_capacities_w.len(), 4);
    let blueprint = builder
        .freeze()
        .expect("freeze validates the added composite");
    let dwelling = blueprint.build().expect("the added composite builds");
    assert!(
        dwelling
            .multi_head_stage_table("Programmatic-MSH")
            .is_some()
    );
}

#[test]
fn trait_object_multi_head_add_and_replace_fail_closed() {
    let mut dwelling = Dwelling::from_config(valid_config()).expect("dwelling builds");
    let composite = dwelling
        .remove_equipment("Multi Head Mini Split")
        .expect("live removal succeeds");
    let before_add = dwelling.save_checkpoint().expect("checkpoint before add");
    let err = dwelling
        .add_equipment(composite)
        .expect_err("trait-object live add of a composite fails closed");
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "live composite add returns Equipment, got {err:?}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after add"),
        before_add,
        "failed trait-object add leaves the dwelling unchanged"
    );

    let mut donor = Dwelling::from_config(valid_config()).expect("donor builds");
    let composite = donor
        .remove_equipment("Multi Head Mini Split")
        .expect("donor removal succeeds");
    let mut target = Dwelling::from_config(valid_config()).expect("target builds");
    let before_replace = target.save_checkpoint().expect("checkpoint before replace");
    let err = match target.replace_equipment("Multi Head Mini Split", composite) {
        Ok(_) => panic!("trait-object replacement of a composite fails closed"),
        Err(err) => err,
    };
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "live composite replacement returns Equipment, got {err:?}"
    );
    assert_eq!(
        target.save_checkpoint().expect("checkpoint after replace"),
        before_replace,
        "failed trait-object replacement leaves the dwelling unchanged"
    );

    let composite = target
        .remove_equipment("Multi Head Mini Split")
        .expect("target removal succeeds");
    target
        .add_equipment_spec(common::sample_equipment_spec("PV", "SurvivorPV", json!({})))
        .expect("a non-composite survivor can join after composite removal");
    let survivor = "SurvivorPV".to_string();
    let before_candidate_replace = target
        .save_checkpoint()
        .expect("checkpoint before candidate");
    let err = match target.replace_equipment(&survivor, composite) {
        Ok(_) => panic!("a composite candidate cannot replace other equipment"),
        Err(err) => err,
    };
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "a composite replacement candidate returns Equipment, got {err:?}"
    );
    assert_eq!(
        target
            .save_checkpoint()
            .expect("checkpoint after candidate"),
        before_candidate_replace,
        "rejecting a composite candidate leaves the surviving roster unchanged"
    );
}

#[test]
fn synthetic_toml_mini_split_systems_parse_and_build() {
    let toml = format!(
        r#"{base}

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 60.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 24.0
volume_m3 = 60.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4

{mini}"#,
        base = common::synthetic_dwelling_toml(9001, 7200, None)
            .trim_end()
            .replace("[simulation]", "[simulation]\nwarmup = \"disabled\"")
            .replace(
                "[schedule]",
                "[setpoints]\nheating_c = 20.0\ncooling_c = 27.0\n\n[schedule]",
            ),
        mini = r#"[[mini_split_systems]]
equipment = "MSHP-Synthetic"
[mini_split_systems.outdoor.cooling]
multispeed_stages = { stage_capacities_w = [2000.0, 3000.0, 4000.0, 5000.0], stage_eirs = [0.5, 0.4, 0.35, 0.3] }
[mini_split_systems.outdoor.heating]
multispeed_stages = { stage_capacities_w = [2200.0, 3200.0, 4200.0, 5200.0], stage_eirs = [0.6, 0.5, 0.45, 0.4] }

[[mini_split_systems.heads]]
head_id = "h_liv"
zone_key = "living"
cooling_capacity_w = 3500.0
heating_capacity_w = 3600.0
rated_shr = 0.8
fan_power_w = 30.0

[[mini_split_systems.heads]]
head_id = "h_bed"
zone_key = "bedroom"
cooling_capacity_w = 2500.0
heating_capacity_w = 2600.0
rated_shr = 0.8
fan_power_w = 25.0
"#,
    );
    let path = std::env::temp_dir().join(format!(
        "hares_multi_head_synthetic_{}.toml",
        std::process::id()
    ));
    std::fs::write(&path, &toml).expect("writes the synthetic TOML");
    let dwelling = Dwelling::from_toml_config(&path);
    let _ = std::fs::remove_file(&path);
    let dwelling = dwelling.expect("the synthetic multi-head dwelling builds");
    let table = dwelling
        .multi_head_stage_table("MSHP-Synthetic")
        .expect("the synthetic multi-head stage table is present");
    assert_eq!(table.heads.len(), 2);
    assert_eq!(table.heads[0].head_id, "h_bed");
    assert_eq!(table.heads[1].head_id, "h_liv");
}

#[test]
fn live_removal_of_multi_head_succeeds_after_recording_with_metrics_enabled() {
    let mut config = valid_config();
    config.settings.sim_config.metrics = true;
    let mut dwelling = Dwelling::from_config(config).expect("metrics-enabled dwelling builds");
    dwelling.step().expect("first recorded step succeeds");
    dwelling
        .remove_equipment("Multi Head Mini Split")
        .expect("removing an installed composite remains supported after recording starts");
    dwelling
        .step()
        .expect("stepping continues cleanly after live removal");
    let result = dwelling.finish().expect("finish produces final metrics");
    let metrics = result
        .metrics
        .as_ref()
        .expect("metrics remain available after removal");
    for key in ["living", "bedroom"] {
        let zone = &metrics.zone_metrics[key];
        assert!(zone.hvac_electric_kwh.is_some(), "{key} electric history");
        assert!(
            zone.hvac_heating_delivered_kwh.is_some(),
            "{key} delivered history"
        );
        assert!(zone.unmet_heating_kwh.is_some(), "{key} unmet history");
    }
    assert!(
        metrics
            .zone_metrics
            .values()
            .any(|zone| zone.hvac_electric_kwh.is_some_and(|kwh| kwh > 0.0)),
        "pre-removal multi-head electric energy is preserved, not reset to zero"
    );
}

#[test]
fn blueprint_resolves_manifest_replaced_empty_unbound_control_without_metadata_leak() {
    let manifest = manifest_with("");
    let blueprint = DwellingBlueprint::from_config(config_with_xml_and_manifest(
        &unbound_control_xml(),
        Some(&manifest),
    ))
    .expect("the blueprint builds when the manifest replaces an unbound HPXML control");
    assert!(
        blueprint
            .multi_head_stage_table("Multi Head Mini Split")
            .is_some(),
        "the blueprint resolves the HPXML composite under ManifestReplacedEmpty"
    );
    let dwelling = blueprint.build().expect("the dwelling builds");
    let composite = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .expect("composite assembled");
    for zone in [ZoneId(1), ZoneId(2)] {
        assert_eq!(
            composite.per_zone_setpoints_c(zone),
            Some((20.0, 27.0)),
            "zone {zone:?} uses the manifest zone setpoints replacing the skipped control"
        );
    }
    let controller = dwelling
        .hvac_controller("Multi Head Mini Split")
        .expect("the composite has controller metadata")
        .expect("the composite thermostat exposes controller metadata");
    assert_eq!(
        controller.metadata(),
        hares_types::HvacControllerMetadata::default(),
        "the skipped unbound control's controller metadata must not reach the composite"
    );
    assert!(
        dwelling
            .setpoints_reconciled()
            .get("Multi Head Mini Split")
            .is_some_and(Option::is_none),
        "the skipped unbound control must not contribute reconciliation metadata"
    );
}

#[test]
fn hpxml_multi_head_heads_receive_manifest_zone_setpoint_defaults() {
    // Bound HPXML controls declare 68/78 F (20.0/25.56 C), while the manifest
    // declares 20.0/27.0 C for both zones. Like single-head HVAC, the manifest
    // zone setpoints must reach every HPXML-declared composite head.
    let manifest = manifest_with("");
    let dwelling = Dwelling::from_config(config_with_xml_and_manifest(
        &fixture_xml(),
        Some(&manifest),
    ))
    .expect("dwelling with bound HPXML controls builds");
    let composite = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .expect("composite assembled");
    for zone in [ZoneId(1), ZoneId(2)] {
        assert_eq!(
            composite.per_zone_setpoints_c(zone),
            Some((20.0, 27.0)),
            "zone {zone:?} with bound HPXML controls should use manifest zone setpoints"
        );
    }

    // Without HPXML HVACControl elements, the manifest zone setpoints must
    // still reach every composite head rather than falling back to 20/24 C.
    let xml = fixture_xml();
    let start = xml.find("          <HVACControl>").expect("controls start");
    let end = xml.find("        </HVAC>").expect("HVAC close");
    let stripped = format!("{}{}", &xml[..start], &xml[end..]);
    let dwelling_no_ctrl =
        Dwelling::from_config(config_with_xml_and_manifest(&stripped, Some(&manifest)))
            .expect("dwelling without HPXML controls builds");
    let composite_no_ctrl = dwelling_no_ctrl
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .expect("composite assembled without HPXML controls");
    for zone in [ZoneId(1), ZoneId(2)] {
        assert_eq!(
            composite_no_ctrl.per_zone_setpoints_c(zone),
            Some((20.0, 27.0)),
            "zone {zone:?} without HPXML controls should use manifest zone setpoints"
        );
    }
}
