use super::*;

// ---------------------------------------------------------------------------
// HPXML v4.2 declared zones and spaces
// ---------------------------------------------------------------------------

fn zones_spaces_v42_xml() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/zones_spaces_v42.xml");
    std::fs::read_to_string(path).expect("zones/spaces fixture reads")
}

#[test]
fn declared_hpxml_zones_and_spaces_assemble_multi_zone_geometry() {
    use hares_types::{Conditioning, ZoneKey, ZoneRef};

    let building =
        hares_input::hpxml::parse_hpxml_str(&zones_spaces_v42_xml()).expect("declared zones parse");
    assert!(building.is_multi_zone());
    assert_eq!(building.zones.len(), 2);
    let living = building
        .zone_by_key(&ZoneKey::from("living"))
        .expect("living zone");
    assert_eq!(living.kind, SpaceKind::Indoor);
    assert_eq!(living.conditioning, Conditioning::Conditioned);
    assert_eq!(living.display_name.as_deref(), Some("Living"));
    assert_eq!(living.floor_area_m2, Some(40.0));
    assert_eq!(living.volume_m3, Some(100.0));
    let sunroom = building
        .zone_by_key(&ZoneKey::from("sunroom"))
        .expect("sunroom zone");
    assert_eq!(sunroom.conditioning, Conditioning::Unconditioned);
    assert_eq!(sunroom.floor_area_m2, Some(20.0));
    assert_eq!(sunroom.volume_m3, Some(50.0));

    let wall = building
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "WallLiving")
        .expect("living wall");
    assert_eq!(wall.interior, ZoneRef::modelled("living"));
    assert_eq!(wall.exterior, ZoneRef::Outdoor);
    let sunroom_wall = building
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "WallSunroom")
        .expect("sunroom wall");
    assert_eq!(sunroom_wall.interior, ZoneRef::modelled("sunroom"));

    let mut warnings = Vec::new();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut warnings,
    )
    .expect("the fixture equipment resolves");
    let heating = specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some("Heat1"))
        .expect("heating system spec");
    assert_eq!(
        heating.zone_key.as_ref().map(|key| key.as_str()),
        Some("living")
    );
    assert_eq!(
        heating.parameters.get("zone_id").and_then(|v| v.as_u64()),
        Some(1)
    );
}

#[test]
fn declared_zones_route_an_appliance_to_its_attached_zone() {
    fn with_refrigerator(xml: String, idref: &str) -> String {
        xml.replacen(
            "</Systems>",
            &format!(
                "</Systems>\n      <Appliances>\n        <Refrigerator>\n          <SystemIdentifier id=\"Fridge1\"/>\n          <AttachedToZone idref=\"{idref}\"/>\n          <RatedAnnualkWh>650.0</RatedAnnualkWh>\n          <PrimaryIndicator>true</PrimaryIndicator>\n        </Refrigerator>\n      </Appliances>"
            ),
            1,
        )
    }

    let building =
        hares_input::hpxml::parse_hpxml_str(&with_refrigerator(zones_spaces_v42_xml(), "living"))
            .expect("appliance binding parses");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the bound appliance resolves");
    let fridge = specs
        .iter()
        .find(|spec| spec.name == "Refrigerator")
        .expect("the refrigerator spec is produced");
    assert_eq!(
        fridge.zone_key.as_ref().map(|key| key.as_str()),
        Some("living")
    );
    assert_eq!(
        fridge.parameters.get("zone_id").and_then(|v| v.as_u64()),
        Some(1)
    );

    let with_legacy_attic = zones_spaces_v42_xml().replacen(
        "<Roofs>",
        r#"<Attics><Attic><SystemIdentifier id="Attic1"/><AtticType><Attic><Vented>true</Vented></Attic></AtticType><FloorArea units="m2">20</FloorArea></Attic></Attics><Roofs>"#,
        1,
    );

    for (xml, needle) in [
        (
            with_refrigerator(zones_spaces_v42_xml(), "MissingZone"),
            "matches no declared zone",
        ),
        (with_refrigerator(with_legacy_attic, "attic"), "indoor zone"),
    ] {
        let building =
            hares_input::hpxml::parse_hpxml_str(&xml).expect("the appliance binding still parses");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("an appliance attached to an unresolvable or non-indoor zone must fail closed");
        assert!(
            err.to_string().contains(needle),
            "the appliance binding error names '{needle}': {err}"
        );
    }
}

#[test]
fn declared_hpxml_zones_fail_closed_on_malformed_declarations() {
    let base = zones_spaces_v42_xml();
    let parse_err = |xml: &str, needle: &str| {
        let err =
            hares_input::hpxml::parse_hpxml_str(xml).expect_err("malformed declaration must fail");
        let text = err.to_string();
        assert!(text.contains(needle), "expected '{needle}' in: {text}");
    };

    parse_err(
        &base.replace("<ZoneType>conditioned</ZoneType>", ""),
        "ZoneType",
    );
    parse_err(
        &base.replace(
            r#"<AttachedToSpace idref="SpaceLiving"/>"#,
            r#"<AttachedToSpace idref="MissingSpace"/>"#,
        ),
        "MissingSpace",
    );
    parse_err(
        &base.replace(r#"id="sunroom""#, r#"id="living""#),
        "duplicated",
    );
    parse_err(
        &base.replace(
            r#"<ConditionedFloorArea units="m2">40</ConditionedFloorArea>"#,
            r#"<ConditionedFloorArea units="m2">60</ConditionedFloorArea>"#,
        ),
        "ConditionedFloorArea",
    );
    parse_err(
        &base.replace(
            "<ZoneType>conditioned</ZoneType>",
            "<ZoneType>unconditioned</ZoneType>",
        ),
        "ConditionedFloorArea",
    );
    parse_err(
        &base.replace(r#"<Volume units="m3">50</Volume>"#, ""),
        "Volume",
    );
    let duplicate_space_names = base
        .replace(
            "<SpaceName>Living</SpaceName>",
            "<SpaceName>Shared</SpaceName>",
        )
        .replace(
            "<SpaceName>Sunroom</SpaceName>",
            "<SpaceName>Shared</SpaceName>",
        )
        .replace(
            r#"<AttachedToSpace idref="SpaceLiving"/>"#,
            "<InteriorAdjacentTo>Shared</InteriorAdjacentTo>",
        );
    parse_err(&duplicate_space_names, "multiple declared zones");
}

#[test]
fn declared_hpxml_zones_reject_an_unbound_custom_hvac_control() {
    let xml = zones_spaces_v42_xml();
    // Remove only the control's binding, leaving the heating system bound.
    let marker = "<HVACControl>";
    let control_start = xml.find(marker).expect("control element");
    let control_end = control_start
        + xml[control_start..]
            .find("</HVACControl>")
            .expect("control close");
    let mut without_control_binding = xml[..control_start].to_string();
    without_control_binding.push_str(
        &xml[control_start..control_end].replace(r#"<AttachedToZone idref="living"/>"#, ""),
    );
    without_control_binding.push_str(&xml[control_end..]);
    let building =
        hares_input::hpxml::parse_hpxml_str(&without_control_binding).expect("parse succeeds");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("an unbound multi-zone control must fail closed");
    let text = err.to_string();
    assert!(
        text.contains("AttachedToZone") || text.contains("HVACControl"),
        "the error names the unbound control rule: {text}"
    );
}

#[test]
fn declared_zones_route_each_hvac_unit_and_control_to_its_own_zone() {
    let base = zones_spaces_v42_xml()
        .replace(
            "<ZoneType>unconditioned</ZoneType>",
            "<ZoneType>conditioned</ZoneType>",
        )
        .replace(
            r#"<ConditionedFloorArea units="m2">40</ConditionedFloorArea>"#,
            r#"<ConditionedFloorArea units="m2">60</ConditionedFloorArea>"#,
        )
        .replace(
            r#"<ConditionedBuildingVolume units="m3">100</ConditionedBuildingVolume>"#,
            r#"<ConditionedBuildingVolume units="m3">150</ConditionedBuildingVolume>"#,
        );
    let second_system = r#"
          <HeatingSystem>
            <SystemIdentifier id="Heat2"/>
            <AttachedToZone idref="sunroom"/>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingCapacity units="Btu/hr">20000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.90</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
"#;
    let second_control = r#"
          <HVACControl>
            <SystemIdentifier id="Control2"/>
            <AttachedToZone idref="sunroom"/>
            <SetpointTempHeatingSeason>75</SetpointTempHeatingSeason>
          </HVACControl>
"#;
    let xml = base.replacen(
        "</HVAC>",
        &format!("{second_system}{second_control}</HVAC>"),
        1,
    );
    let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("multi-system parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("both systems resolve");
    let heating1 = specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some("Heat1"))
        .expect("Heat1 spec");
    let heating2 = specs
        .iter()
        .find(|spec| spec.system_id.as_deref() == Some("Heat2"))
        .expect("Heat2 spec");
    assert_eq!(
        heating1.zone_key.as_ref().map(|key| key.as_str()),
        Some("living")
    );
    assert_eq!(
        heating2.zone_key.as_ref().map(|key| key.as_str()),
        Some("sunroom")
    );
    assert_eq!(heating1.parameters["zone_id"], 1);
    assert_eq!(heating2.parameters["zone_id"], 2);
    let source_setpoint = |spec: &hares_input::EquipmentSpec| -> f64 {
        let source = spec
            .parameters
            .get("heating_setpoint_source")
            .expect("per-zone control supplies heating_setpoint_source")
            .clone();
        let source: hares_types::ScheduleSourceConfig =
            serde_json::from_value(source).expect("source parses");
        match source {
            hares_types::ScheduleSourceConfig::DailyProfile { weekday, .. } => weekday[0],
            hares_types::ScheduleSourceConfig::Constant(value) => value,
            other => panic!("unexpected setpoint source: {other:?}"),
        }
    };
    let living_setpoint = source_setpoint(heating1);
    let sunroom_setpoint = source_setpoint(heating2);
    assert!(
        (living_setpoint - 20.0).abs() < 0.1,
        "living control setpoint 68F is 20C, got {living_setpoint}"
    );
    assert!(
        (sunroom_setpoint - 23.888_888_9).abs() < 0.01,
        "sunroom control setpoint 75F is 23.89C, got {sunroom_setpoint}"
    );
}

fn living_space_with_manual_j_inputs(xml: String) -> String {
    xml.replacen(
        "</Space>",
        r#"<extension>
  <ManualJInputs>
    <InternalLoadsSensible units="W">500.0</InternalLoadsSensible>
    <InternalLoadsLatent units="W">100.0</InternalLoadsLatent>
    <NumberofOccupants>2.0</NumberofOccupants>
  </ManualJInputs>
</extension>
</Space>"#,
        1,
    )
}

/// Per-space Manual J declarations must cover every conditioned space; a
/// partially declared home fails at the parser boundary.
#[test]
fn mixed_space_manual_j_inputs_fail_closed() {
    let xml = living_space_with_manual_j_inputs(
        zones_spaces_v42_xml()
            .replace(
                "<ZoneType>unconditioned</ZoneType>",
                "<ZoneType>conditioned</ZoneType>",
            )
            .replace(
                r#"<ConditionedFloorArea units="m2">40</ConditionedFloorArea>"#,
                r#"<ConditionedFloorArea units="m2">60</ConditionedFloorArea>"#,
            )
            .replace(
                r#"<ConditionedBuildingVolume units="m3">100</ConditionedBuildingVolume>"#,
                r#"<ConditionedBuildingVolume units="m3">150</ConditionedBuildingVolume>"#,
            ),
    );
    let err = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect_err("mixed per-space Manual J declarations must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Manual J") && message.contains("conditioned spaces"),
        "the parse error names the mixed Manual J declaration: {message}"
    );
}

/// Per-space Manual J declarations aggregate onto their owning zone with
/// power units converted to SI watts.
#[test]
fn space_manual_j_inputs_parse_into_zone_inputs() {
    let building = hares_input::hpxml::parse_hpxml_str(&living_space_with_manual_j_inputs(
        zones_spaces_v42_xml(),
    ))
    .expect("the space Manual J declaration parses");
    let (zone, inputs) = building
        .space_manual_j_inputs
        .first()
        .expect("the parsed building carries its space Manual J inputs");
    assert_eq!(zone.as_str(), "living");
    assert_eq!(inputs.sensible_w, Some(500.0));
    assert_eq!(inputs.latent_w, Some(100.0));
    assert_eq!(inputs.occupants, Some(2.0));
}

/// Whole-building Manual J declarations use HPXML's native Btu/h power unit
/// when `units` is absent and reach the building-level design-day fallback.
#[test]
fn building_manual_j_inputs_parse_native_power_units() {
    let xml = zones_spaces_v42_xml().replace(
        "</BuildingSummary>",
        r#"<extension>
  <HVACSizingControl>
    <ManualJInputs>
      <InternalLoadsSensible>4000.0</InternalLoadsSensible>
      <InternalLoadsLatent>200.0</InternalLoadsLatent>
      <NumberofOccupants>5.0</NumberofOccupants>
    </ManualJInputs>
  </HVACSizingControl>
</extension>
</BuildingSummary>"#,
    );
    let building = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect("the building-level Manual J declaration parses");
    let inputs = building.building_manual_j_inputs;
    assert_eq!(
        inputs.sensible_w,
        Some(hares_physics::units::power_btu_h_to_w(4000.0))
    );
    assert_eq!(
        inputs.latent_w,
        Some(hares_physics::units::power_btu_h_to_w(200.0))
    );
    assert_eq!(inputs.occupants, Some(5.0));
}

fn conditioned_space_duct() -> &'static str {
    r#"
        <HVACDistribution>
          <SystemIdentifier id="Dist1"/>
          <DistributionSystemType>
            <AirDistribution>
              <Ducts>
                <SystemIdentifier id="Duct1"/>
                <DuctType>supply</DuctType>
                <DuctLocation>conditioned space</DuctLocation>
                <FractionDuctArea>1.0</FractionDuctArea>
              </Ducts>
            </AirDistribution>
          </DistributionSystemType>
        </HVACDistribution>
    "#
}

#[test]
fn declared_v42_zones_with_conditioned_space_ducts_parse() {
    let xml = zones_spaces_v42_xml().replacen(
        "</HVAC>",
        &format!("{}</HVAC>", conditioned_space_duct()),
        1,
    );
    let building = hares_input::hpxml::parse_hpxml_str(&xml).unwrap_or_else(|err| {
        panic!("valid v4.2 declared-zones document with conditioned-space ducts must parse: {err}")
    });
    let living = building
        .zones
        .iter()
        .find(|zone| zone.key.as_str() == "living")
        .expect("the declared living zone is present");
    assert_eq!(living.duct_systems.len(), 1);
    assert_eq!(
        living.duct_systems[0].location,
        DuctLocation::InsideConditionedSpace
    );
    assert!(
        building
            .zones
            .iter()
            .filter(|zone| zone.key.as_str() != "living")
            .all(|zone| zone.duct_systems.is_empty()),
        "the conditioned-space duct must attach only to the unique conditioned zone"
    );
}

#[test]
fn conditioned_duct_location_ignores_same_named_unconditioned_zone() {
    let xml = zones_spaces_v42_xml()
        .replace(
            r#"<SystemIdentifier id="sunroom"/>"#,
            r#"<SystemIdentifier id="conditioned"/>"#,
        )
        .replace(r#"idref="sunroom""#, r#"idref="conditioned""#)
        .replacen(
            "</HVAC>",
            &format!("{}</HVAC>", conditioned_space_duct()),
            1,
        );
    let building = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect("a same-named unconditioned zone must not capture the conditioned duct");
    let living = building
        .zones
        .iter()
        .find(|zone| zone.key.as_str() == "living")
        .expect("the conditioned living zone is present");
    assert_eq!(living.duct_systems.len(), 1);
    let unconditioned = building
        .zones
        .iter()
        .find(|zone| zone.key.as_str() == "conditioned")
        .expect("the same-named unconditioned zone is present");
    assert!(unconditioned.duct_systems.is_empty());
}

#[test]
fn declared_v42_conditioned_duct_location_rejects_multiple_candidate_zones() {
    let xml = zones_spaces_v42_xml()
        .replace(
            "<ZoneType>unconditioned</ZoneType>",
            "<ZoneType>conditioned</ZoneType>",
        )
        .replace(
            r#"<ConditionedFloorArea units="m2">40</ConditionedFloorArea>"#,
            r#"<ConditionedFloorArea units="m2">60</ConditionedFloorArea>"#,
        )
        .replace(
            r#"<ConditionedBuildingVolume units="m3">100</ConditionedBuildingVolume>"#,
            r#"<ConditionedBuildingVolume units="m3">150</ConditionedBuildingVolume>"#,
        )
        .replacen(
            "</HVAC>",
            &format!("{}</HVAC>", conditioned_space_duct()),
            1,
        );
    let err = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect_err("an unqualified conditioned-space duct cannot choose between two zones");
    assert!(
        err.to_string()
            .contains("multiple modelled zones (living, sunroom)"),
        "the error must name both candidate zones: {err}"
    );
}

#[test]
fn single_zone_manual_j_inputs_follow_legacy_zone_key_normalization() {
    let mut xml = zones_spaces_v42_xml();
    let second_zone = xml
        .match_indices("<Zone>")
        .nth(1)
        .expect("the fixture has a second zone")
        .0;
    let zones_end = xml.find("</Zones>").expect("the zone list closes");
    xml.replace_range(second_zone..zones_end, "");
    xml = xml.replace(
        r#"          <Wall>
            <SystemIdentifier id="WallSunroom"/>
            <AttachedToSpace idref="SpaceSunroom"/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">20</Area>
            <Azimuth>90</Azimuth>
          </Wall>"#,
        "",
    );

    let building = hares_input::hpxml::parse_hpxml_str(&living_space_with_manual_j_inputs(xml))
        .expect("the one-zone Manual J declaration parses");
    assert_eq!(building.zones.len(), 1);
    assert_eq!(building.zones[0].key.as_str(), "conditioned");
    assert_eq!(
        building
            .space_manual_j_inputs
            .first()
            .map(|(key, _)| key.as_str()),
        Some("conditioned"),
        "single-zone normalization must remap the Manual J key with the zone key"
    );
}

#[test]
fn declared_zone_key_colliding_with_legacy_auxiliary_key_fails_closed() {
    let xml = zones_spaces_v42_xml()
        .replace(
            r#"<SystemIdentifier id="living"/>"#,
            r#"<SystemIdentifier id="attic"/>"#,
        )
        .replace(
            r#"<AttachedToZone idref="living"/>"#,
            r#"<AttachedToZone idref="attic"/>"#,
        );
    let attics = r#"<Attics><Attic><SystemIdentifier id="Attic1"/><AtticType><Attic><Vented>true</Vented></Attic></AtticType></Attic></Attics>"#;
    let xml = xml.replacen("<Roofs>", &format!("{attics}<Roofs>"), 1);
    let result = hares_input::hpxml::parse_hpxml_str(&xml);
    assert!(
        result.is_err(),
        "declared zone key colliding with the legacy auxiliary namespace must fail closed"
    );
}

#[test]
fn declared_space_rejects_contradictory_volume_and_ceiling_height() {
    let xml = zones_spaces_v42_xml().replace(
        r#"<CeilingHeight units="m">2.5</CeilingHeight>"#,
        r#"<CeilingHeight units="m">2.5</CeilingHeight><Volume units="m3">150</Volume>"#,
    );
    let err = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect_err("a space whose Volume contradicts FloorArea * CeilingHeight must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("Volume")
            && message.contains("CeilingHeight")
            && message.contains("inconsistent"),
        "the parse error names the contradictory geometry: {message}"
    );
}

#[test]
fn declared_zones_reject_contradictory_explicit_conditioned_building_volume() {
    let xml = zones_spaces_v42_xml().replace(
        r#"<ConditionedBuildingVolume units="m3">100</ConditionedBuildingVolume>"#,
        r#"<ConditionedBuildingVolume units="m3">150</ConditionedBuildingVolume>"#,
    );
    let err = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect_err("declared conditioned zone volume contradicting the building volume must fail");
    let message = err.to_string();
    assert!(
        message.contains("ConditionedBuildingVolume")
            && message.contains("conditioned zone volume"),
        "the parse error names the building volume mismatch: {message}"
    );
}
