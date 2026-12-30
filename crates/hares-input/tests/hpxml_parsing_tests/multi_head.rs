//! HPXML `<HeatPump><extension><MultiHeadMiniSplit>` parsing, validation, and
//! legacy-fallback contracts.

use std::path::PathBuf;

use hares_equipment::{
    ConfigPayload, MultiHeadMiniSplitConfig, MultispeedOutdoorAxisConfig, OutdoorPerformanceModel,
};
use hares_input::hpxml::equipment::resolve_equipment;
use hares_input::hpxml::multi_head::{is_multi_head_mini_split, multi_head_spec_heads};
use hares_input::hpxml::parse_hpxml_str;
use hares_types::{Warning, ZoneKey};

fn defaults() -> hares_input::DefaultsStore {
    hares_input::DefaultsStore::load(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
    )
    .expect("shipped defaults load")
}

fn fixture_xml() -> String {
    std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("multi-head fixture reads")
}

fn resolve_with_warnings(
    xml: &str,
) -> Result<(Vec<hares_input::EquipmentSpec>, Vec<Warning>), String> {
    let building = parse_hpxml_str(xml).map_err(|err| err.to_string())?;
    let mut warnings = Vec::new();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults(),
        None,
        &mut warnings,
    )
    .map_err(|err| err.to_string())?;
    Ok((specs, warnings))
}

fn multi_head_spec(xml: &str) -> (hares_input::EquipmentSpec, Vec<Warning>) {
    let (specs, warnings) = resolve_with_warnings(xml).expect("multi-head XML resolves");
    let specs: Vec<_> = specs
        .into_iter()
        .filter(|spec| is_multi_head_mini_split(&spec.name))
        .collect();
    assert_eq!(specs.len(), 1, "exactly one composite spec resolves");
    (specs.into_iter().next().expect("one spec"), warnings)
}

fn typed_config(spec: &hares_input::EquipmentSpec) -> MultiHeadMiniSplitConfig {
    let config = spec.typed_config.as_ref().expect("a concrete typed config");
    let ConfigPayload::Typed {
        type_name, data, ..
    } = &config.payload
    else {
        panic!("typed payload");
    };
    assert_eq!(type_name, "Multi Head Mini Split");
    serde_json::from_value(data.clone()).expect("the payload deserializes to the typed config")
}

fn multispeed(config: &MultiHeadMiniSplitConfig, heating: bool) -> &MultispeedOutdoorAxisConfig {
    let axis = if heating {
        &config.heating
    } else {
        &config.cooling
    };
    match axis {
        OutdoorPerformanceModel::MultispeedStages(stages) => stages,
        OutdoorPerformanceModel::VrfSysCurve(_) => panic!("expected MultispeedStages"),
    }
}

#[test]
fn multi_head_hpxml_resolves_one_typed_canonical_spec() {
    let (spec, warnings) = multi_head_spec(&fixture_xml());
    assert_eq!(spec.name, "Multi Head Mini Split");
    assert_eq!(spec.system_id.as_deref(), Some("MultiHead1"));
    assert!(spec.zone_key.is_none());
    assert_eq!(
        spec.head_zone_keys,
        vec![ZoneKey::from("bedroom"), ZoneKey::from("living")],
        "head_zone_keys are canonically ordered by (ZoneId, head_id)"
    );
    let config = typed_config(&spec);
    assert_eq!(config.heads.len(), 2);
    assert_eq!(config.heads[0].head_id, "HeadBedroom");
    assert_eq!(config.heads[0].zone_key, ZoneKey::from("bedroom"));
    assert_eq!(config.heads[0].priority, Some(2));
    assert_eq!(config.heads[1].head_id, "HeadLiving");
    assert_eq!(config.heads[1].zone_key, ZoneKey::from("living"));
    assert_eq!(config.heads[1].priority, Some(1));
    assert!((config.heads[0].rated_shr - 0.8).abs() < 1e-12);
    assert!((config.heads[1].fan_power_w - 30.0).abs() < 1e-12);
    assert!((config.heads[0].fan_power_w - 25.0).abs() < 1e-12);
    assert_eq!(config.heads[0].fraction_heat_load_served, 1.0);
    assert_eq!(config.heads[0].fraction_cool_load_served, 1.0);
    assert!(
        (config.heads[0].heating_capacity_w - 10000.0 * 0.293_071_07).abs() < 1e-2,
        "head heating capacity converts Btu/h to W"
    );
    assert!(
        (config.heads[1].heating_capacity_w - 12000.0 * 0.293_071_07).abs() < 1e-2,
        "head heating capacity converts Btu/h to W"
    );
    assert!(config.heads[0].setpoint.heating_setpoint_source.is_some());
    assert!(config.heads[0].setpoint.cooling_setpoint_source.is_some());
    assert_eq!(
        config.mode_priority,
        hares_equipment::ModePriority::MasterZone {
            master_head_id: "HeadLiving".to_string()
        }
    );
    assert!((config.min_mode_switch_time_s - 300.0).abs() < 1e-12);
    assert_eq!(
        config.capacity_allocation_policy,
        hares_equipment::CapacityAllocationPolicy::WaterFilling
    );
    assert!((config.pan_heater_w - 150.0).abs() < 1e-12);
    assert!((config.piping_correction_factor_cooling - 0.98).abs() < 1e-12);
    assert!((config.piping_correction_factor_heating - 0.97).abs() < 1e-12);
    assert!(!config.autosize_cooling);
    assert!(!config.autosize_heating);
    let cooling = multispeed(&config, false);
    let heating = multispeed(&config, true);
    assert_eq!(cooling.stage_capacities_w.len(), 4);
    assert_eq!(cooling.stage_eirs.len(), 4);
    assert_eq!(heating.stage_capacities_w.len(), 4);
    assert_eq!(heating.stage_eirs.len(), 4);
    assert!(cooling.curves.is_some());
    assert!(heating.curves.is_some());
    assert_eq!(
        cooling.speed_control_mode,
        hares_equipment::hvac::SpeedControlMode::MultiSpeedInterpolated
    );
    assert_eq!(
        warnings.len(),
        2,
        "one consolidated proxy warning per outdoor axis: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.message.contains("cooling axis") && w.message.contains("proxy"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.message.contains("heating axis") && w.message.contains("proxy"))
    );
    let heads = multi_head_spec_heads(&spec).expect("head declarations read the typed payload");
    assert_eq!(heads.len(), 2);
    assert_eq!(heads[0].head_id, "HeadBedroom");
    assert_eq!(heads[1].head_id, "HeadLiving");
}

#[test]
fn multi_head_omitted_compressor_type_keeps_four_speed_variable_speed_resolution() {
    let explicit_xml = fixture_xml();
    let explicit = typed_config(&multi_head_spec(&explicit_xml).0);
    let omitted_xml = explicit_xml.replace("<CompressorType>variable speed</CompressorType>\n", "");
    assert_ne!(omitted_xml, explicit_xml);
    assert!(
        !omitted_xml.contains("<CompressorType>"),
        "the fixture's only CompressorType is removed"
    );
    let omitted = typed_config(&multi_head_spec(&omitted_xml).0);
    assert_eq!(
        omitted, explicit,
        "the omitted CompressorType falls back to the same 4-speed model"
    );
    assert_eq!(multispeed(&omitted, false).stage_capacities_w.len(), 4);
    assert_eq!(multispeed(&omitted, true).stage_capacities_w.len(), 4);
}

#[test]
fn multi_head_parent_shr_fallback_applies_when_head_omits_rated_shr() {
    let mut xml = fixture_xml();
    for head in ["HeadLiving", "HeadBedroom"] {
        let block_start = xml.find(&format!("<SystemIdentifier id=\"{head}\"/>"));
        assert!(block_start.is_some());
    }
    xml = xml.replace("<RatedSHR>0.8</RatedSHR>\n", "");
    let config = typed_config(&multi_head_spec(&xml).0);
    assert!((config.heads[0].rated_shr - 0.78).abs() < 1e-12);
    assert!((config.heads[1].rated_shr - 0.78).abs() < 1e-12);
}

#[test]
fn multi_head_omitted_capacities_defer_to_autosize_with_flags() {
    let mut xml = fixture_xml();
    xml = xml.replace(
        "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>\n",
        "",
    );
    xml = xml.replace(
        "<CoolingCapacity units=\"Btu/hr\">12000</CoolingCapacity>\n",
        "",
    );
    xml = xml.replace(
        "<CoolingCapacity units=\"Btu/hr\">10000</CoolingCapacity>\n",
        "",
    );
    // Keep heating capacities explicit on both heads; cooling is autosized, and
    // the cooling outdoor axis has no capacity either.
    let (spec, _warnings) = multi_head_spec(&xml);
    assert!(
        spec.typed_config.is_none(),
        "pending autosize has no concrete typed config yet"
    );
    assert_eq!(
        spec.parameters
            .get("autosize_cooling")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_ne!(
        spec.parameters
            .get("autosize_heating")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    let heads = multi_head_spec_heads(&spec).expect("pending raw heads are still readable");
    assert_eq!(heads.len(), 2);
    assert_eq!(heads[0].head_id, "HeadBedroom");
    let table = hares_input::multi_head_stage_table_from_spec(&spec)
        .expect("stage table extraction succeeds")
        .expect("composite has a stage table");
    assert!(table.cooling.autosize);
    assert!(!table.heating.autosize);
    assert!(table.cooling.stage_capacities_w.is_empty());
    assert_eq!(table.cooling.capacity_ratios.len(), 4);
    assert!(table.heads[0].cooling_capacity_w == 0.0);
    assert!(table.heads[0].heating_capacity_w > 0.0);
}

#[test]
fn multi_head_extension_absent_keeps_legacy_two_spec_resolution() {
    let mut xml = fixture_xml();
    let extension_start = xml.find("<extension>").expect("extension opens");
    let extension_end = xml.find("</extension>").expect("extension closes") + "</extension>".len();
    xml.replace_range(extension_start..extension_end, "");
    xml = xml.replace(
        "<SystemIdentifier id=\"MultiHead1\"/>",
        "<SystemIdentifier id=\"MultiHead1\"/>\n            <AttachedToZone idref=\"living\"/>",
    );
    let (specs, warnings) = resolve_with_warnings(&xml).expect("legacy heat pump resolves");
    let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    assert!(
        names.contains(&"MSHP Heater"),
        "legacy heater resolves: {names:?}"
    );
    assert!(
        names.contains(&"MSHP Cooler"),
        "legacy cooler resolves: {names:?}"
    );
    assert!(!names.contains(&"Multi Head Mini Split"));
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.message.contains("proxy")),
        "the legacy path resolves no multi-head proxy warning: {warnings:?}"
    );
    let (specs_again, _) = resolve_with_warnings(&xml).expect("resolves deterministically");
    assert_eq!(specs, specs_again, "legacy resolution is deterministic");
}

#[test]
fn multi_head_fail_closed_matrix_rejects_invalid_declarations() {
    let fixture = fixture_xml();
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "fewer than two heads",
            {
                let start = fixture.find("                  <IndoorHead>\n                    <SystemIdentifier id=\"HeadBedroom\"/>").expect("second head");
                let end = fixture[start..].find("</IndoorHead>").expect("second head close") + start + "</IndoorHead>".len();
                format!("{}{}", &fixture[..start], &fixture[end..])
            },
            "at least two indoor heads",
        ),
        (
            "duplicate head id",
            fixture.replace("<SystemIdentifier id=\"HeadBedroom\"/>", "<SystemIdentifier id=\"HeadLiving\"/>"),
            "duplicate indoor head id",
        ),
        (
            "duplicate head zone",
            fixture.replace(
                "<SystemIdentifier id=\"HeadBedroom\"/>\n                    <AttachedToZone idref=\"bedroom\"/>",
                "<SystemIdentifier id=\"HeadBedroom\"/>\n                    <AttachedToZone idref=\"living\"/>",
            ),
            "duplicate head zone",
        ),
        (
            "parent AttachedToZone conflict",
            fixture.replace(
                "<SystemIdentifier id=\"MultiHead1\"/>",
                "<SystemIdentifier id=\"MultiHead1\"/>\n            <AttachedToZone idref=\"living\"/>",
            ),
            "parent AttachedToZone conflicts",
        ),
        (
            "non-mini-split HeatPumpType",
            fixture.replace("<HeatPumpType>mini-split</HeatPumpType>", "<HeatPumpType>air-to-air</HeatPumpType>"),
            "requires HeatPumpType 'mini-split'",
        ),
        (
            "single stage CompressorType",
            fixture.replace("<CompressorType>variable speed</CompressorType>", "<CompressorType>single stage</CompressorType>"),
            "CompressorType 'variable speed'",
        ),
        (
            "two stage CompressorType",
            fixture.replace("<CompressorType>variable speed</CompressorType>", "<CompressorType>two stage</CompressorType>"),
            "CompressorType 'variable speed'",
        ),
        (
            "unknown CompressorType",
            fixture.replace("<CompressorType>variable speed</CompressorType>", "<CompressorType>inverter</CompressorType>"),
            "CompressorType 'variable speed'",
        ),
        (
            "partial heating fraction",
            fixture.replace("<FractionHeatLoadServed>1.0</FractionHeatLoadServed>", "<FractionHeatLoadServed>0.5</FractionHeatLoadServed>"),
            "v1 requires 1.0 on both axes",
        ),
        (
            "partial cooling fraction",
            fixture.replace("<FractionCoolLoadServed>1.0</FractionCoolLoadServed>", "<FractionCoolLoadServed>0.5</FractionCoolLoadServed>"),
            "v1 requires 1.0 on both axes",
        ),
        (
            "missing head AttachedToZone",
            fixture.replace(
                "<SystemIdentifier id=\"HeadBedroom\"/>\n                    <AttachedToZone idref=\"bedroom\"/>",
                "<SystemIdentifier id=\"HeadBedroom\"/>",
            ),
            "AttachedToZone",
        ),
        (
            "unknown head zone",
            fixture.replace(
                "<SystemIdentifier id=\"HeadBedroom\"/>\n                    <AttachedToZone idref=\"bedroom\"/>",
                "<SystemIdentifier id=\"HeadBedroom\"/>\n                    <AttachedToZone idref=\"garage\"/>",
            ),
            "matches no declared zone",
        ),
        (
            "unconditioned head zone",
            fixture.replace(
                "<SystemIdentifier id=\"bedroom\"/>\n          <ZoneName>Bedroom</ZoneName>\n          <ZoneType>conditioned</ZoneType>",
                "<SystemIdentifier id=\"bedroom\"/>\n          <ZoneName>Bedroom</ZoneName>\n          <ZoneType>unconditioned</ZoneType>",
            ),
            "zone",
        ),
        (
            "integrated backup heating",
            fixture.replace(
                "<CompressorType>variable speed</CompressorType>",
                "<CompressorType>variable speed</CompressorType>\n            <BackupSystemFuel>electricity</BackupSystemFuel>",
            ),
            "integrated backup heating",
        ),
        (
            "unknown ModePriority",
            fixture.replace("<ModePriority>MasterZone</ModePriority>", "<ModePriority>RoundRobin</ModePriority>"),
            "ModePriority",
        ),
        (
            "unknown CapacityAllocationPolicy",
            fixture.replace("<CapacityAllocationPolicy>WaterFilling</CapacityAllocationPolicy>", "<CapacityAllocationPolicy>RoundRobin</CapacityAllocationPolicy>"),
            "CapacityAllocationPolicy",
        ),
        (
            "negative PanHeaterWatts",
            fixture.replace("<PanHeaterWatts>150</PanHeaterWatts>", "<PanHeaterWatts>-1</PanHeaterWatts>"),
            "pan_heater_w",
        ),
        (
            "zero piping factor",
            fixture.replace("<PipingCorrectionFactorCooling>0.98</PipingCorrectionFactorCooling>", "<PipingCorrectionFactorCooling>0</PipingCorrectionFactorCooling>"),
            "piping_correction_factor_cooling",
        ),
        (
            "MasterHead missing under MasterZone",
            fixture.replace("<MasterHead idref=\"HeadLiving\"/>\n", ""),
            "requires a MasterHead",
        ),
        (
            "MasterHead present outside MasterZone",
            fixture.replace("<ModePriority>MasterZone</ModePriority>", "<ModePriority>LoadPriority</ModePriority>"),
            "MasterHead",
        ),
        (
            "MasterHead names unknown head",
            fixture.replace("<MasterHead idref=\"HeadLiving\"/>", "<MasterHead idref=\"HeadUnknown\"/>"),
            "names no indoor head",
        ),
        (
            "unknown extension child",
            fixture.replace("<IndoorHeads>", "<UnexpectedChild>1</UnexpectedChild>\n                <IndoorHeads>"),
            "unknown element <UnexpectedChild>",
        ),
        (
            "missing FanPowerWatts",
            fixture.replace("<FanPowerWatts>30</FanPowerWatts>", ""),
            "FanPowerWatts",
        ),
        (
            "missing RatedSHR without parent fallback",
            {
                let mut xml = fixture.replace("<RatedSHR>0.8</RatedSHR>\n", "");
                xml = xml.replace("<CoolingSensibleHeatFraction>0.78</CoolingSensibleHeatFraction>", "");
                xml
            },
            "RatedSHR",
        ),
    ];
    for (name, xml, needle) in cases {
        assert_ne!(xml, fixture, "{name}: mutation changed the document");
        let result = resolve_with_warnings(&xml);
        assert!(result.is_err(), "{name}: must fail closed, got {result:?}");
        let message = result.expect_err("error");
        assert!(
            message.contains(needle),
            "{name}: error should name {needle:?}, got: {message}"
        );
    }
}

#[test]
fn multi_head_cooling_system_extension_fails_closed() {
    let xml = super::minimal_xml_with_systems(
        r#"<Systems><HVAC><HVACPlant><CoolingSystem>
          <SystemIdentifier id="Cool1"/>
          <CoolingSystemType>mini-split</CoolingSystemType>
          <CoolingCapacity>12000</CoolingCapacity>
          <extension>
            <MultiHeadMiniSplit>
              <ModePriority>LoadPriority</ModePriority>
            </MultiHeadMiniSplit>
          </extension>
        </CoolingSystem></HVACPlant></HVAC></Systems>"#,
    );
    let building = parse_hpxml_str(&xml).expect("the document parses");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults(),
        None,
        &mut Vec::new(),
    )
    .expect_err("a CoolingSystem extension fails closed");
    let message = err.to_string();
    assert!(
        message.contains("CoolingSystem") && message.contains("MultiHeadMiniSplit"),
        "the rejection names the cooling system and extension: {message}"
    );
}

#[test]
fn multi_head_heating_system_extension_fails_closed() {
    let xml = super::minimal_xml_with_systems(
        r#"<Systems><HVAC><HVACPlant><HeatingSystem>
          <SystemIdentifier id="Heat1"/>
          <HeatingSystemType><Furnace/></HeatingSystemType>
          <HeatingSystemFuel>natural gas</HeatingSystemFuel>
          <HeatingCapacity>36000</HeatingCapacity>
          <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.8</Value></AnnualHeatingEfficiency>
          <extension>
            <MultiHeadMiniSplit>
              <ModePriority>LoadPriority</ModePriority>
            </MultiHeadMiniSplit>
          </extension>
        </HeatingSystem></HVACPlant></HVAC></Systems>"#,
    );
    let building = parse_hpxml_str(&xml).expect("the document parses");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults(),
        None,
        &mut Vec::new(),
    )
    .expect_err("a HeatingSystem extension fails closed");
    let message = err.to_string();
    assert!(
        message.contains("HeatingSystem") && message.contains("MultiHeadMiniSplit"),
        "the rejection names the heating system and extension: {message}"
    );
}

#[test]
fn apply_zone_hvac_control_profile_binds_each_head_and_rejects_missing_profile() {
    let base_xml = fixture_xml();
    let (spec, _) = multi_head_spec(&base_xml);
    let edited = base_xml
        .replace(
            "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>66</SetpointTempHeatingSeason>",
        )
        .replace(
            "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            "<SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>72</SetpointTempHeatingSeason>",
        );
    assert_ne!(edited, base_xml);
    let building = parse_hpxml_str(&edited).expect("edited building parses");
    let mut updated = spec.clone();
    hares_input::hpxml::apply_zone_hvac_control_profile(&building, &mut updated)
        .expect("each head receives its own zone profile");
    let config = typed_config(&updated);
    let bedroom_setpoint = config.heads[0]
        .setpoint
        .heating_setpoint_c
        .expect("bedroom head heating setpoint");
    let living_setpoint = config.heads[1]
        .setpoint
        .heating_setpoint_c
        .expect("living head heating setpoint");
    assert!((bedroom_setpoint - 22.222_222_222_222_22).abs() < 1e-9);
    assert!((living_setpoint - 18.888_888_888_888_89).abs() < 1e-9);

    let missing_profile = base_xml.replace(
        "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n",
        "",
    );
    assert_ne!(missing_profile, base_xml);
    let building = parse_hpxml_str(&missing_profile).expect("building parses");
    let mut updated = spec;
    let err = hares_input::hpxml::apply_zone_hvac_control_profile(&building, &mut updated)
        .expect_err("a multi-zone control set omitting a head zone fails closed");
    assert!(
        err.to_string().contains("head zone 'bedroom'")
            && err.to_string().contains("no explicit HVACControl profile"),
        "got: {err}"
    );
}

#[test]
fn multi_head_parent_system_id_accepts_primary_designation_without_primary_role() {
    let xml = fixture_xml()
        .replace(
            "<HVAC>\n          <HeatPump>",
            "<HVAC>\n          <HVACPlant><PrimarySystems><PrimaryHeatingSystem idref=\"MultiHead1\"/><PrimaryCoolingSystem idref=\"MultiHead1\"/></PrimarySystems>\n          <HeatPump>",
        )
        .replace(
            "</HeatPump>\n          <HVACControl>",
            "</HeatPump></HVACPlant>\n          <HVACControl>",
        );
    assert!(xml.contains("<PrimaryHeatingSystem idref=\"MultiHead1\"/>"));
    let (spec, _) = multi_head_spec(&xml);
    assert!(
        spec.primary_role.is_none(),
        "the composite is not marked as a single-axis primary system"
    );
}

#[test]
fn multi_head_equipment_metadata_is_declaration_order_independent() {
    let xml = fixture_xml().replace(
        "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
        "<SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>",
    );
    assert!(
        xml.contains("<SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>"),
        "the living control is inverted and produces reconciliation metadata"
    );
    let living_start = xml
        .find("                  <IndoorHead>\n                    <SystemIdentifier id=\"HeadLiving\"/>")
        .expect("living head opens first in the fixture");
    let bedroom_start = xml
        .find("                  <IndoorHead>\n                    <SystemIdentifier id=\"HeadBedroom\"/>")
        .expect("bedroom head follows living");
    let living_end = xml[living_start..]
        .find("</IndoorHead>")
        .map(|offset| living_start + offset + "</IndoorHead>".len())
        .expect("living head closes");
    let bedroom_end = xml[bedroom_start..]
        .find("</IndoorHead>")
        .map(|offset| bedroom_start + offset + "</IndoorHead>".len())
        .expect("bedroom head closes");
    let reordered = format!(
        "{}{}{}{}",
        &xml[..living_start],
        &xml[bedroom_start..bedroom_end],
        &xml[living_start..living_end],
        &xml[bedroom_end..]
    );

    assert_ne!(reordered, xml, "the head declaration order changed");
    let (living_declared_first, _) = multi_head_spec(&xml);
    let (bedroom_declared_first, _) = multi_head_spec(&reordered);
    let config = living_declared_first
        .typed_config
        .as_ref()
        .expect("typed config");
    let reconciled = config
        .setpoints_reconciled
        .as_ref()
        .expect("the canonical second head's inverted setpoints aggregate into equipment metadata");
    assert!(
        !reconciled.is_empty(),
        "the living head's reconciliation records survive aggregation"
    );
    assert!(
        living_declared_first
            .parameters
            .get("setpoints_reconciled")
            .is_some(),
        "the materialized parameters carry the aggregated reconciliation records"
    );
    assert_eq!(
        living_declared_first, bedroom_declared_first,
        "canonical head ordering also determines equipment-level control metadata"
    );
}

#[test]
fn multi_head_hpxml_spec_resolution_is_idempotent_and_has_no_hvac_stage_table() {
    let (mut spec, _) = multi_head_spec(&fixture_xml());
    let resolved_before = spec.clone();
    let mut warnings = Vec::new();
    hares_input::resolve_dx_spec_with_defaults(&mut spec, &defaults(), &mut warnings)
        .expect("an already-resolved HPXML spec resolves idempotently");
    assert!(
        warnings.is_empty(),
        "no second-resolution warning: {warnings:?}"
    );
    assert_eq!(
        spec, resolved_before,
        "the spec is not rewritten on a second pass"
    );
    assert!(
        hares_input::HvacStageTable::from_spec(&spec)
            .expect("stage extraction does not error")
            .is_none(),
        "the single-axis HvacStageTable is None for the composite"
    );
}

#[test]
fn multi_head_spec_heads_rejects_missing_typed_configuration() {
    let spec = hares_input::EquipmentSpec {
        name: "Multi Head Mini Split".to_string(),
        instance_name: None,
        fuel_type: hares_types::FuelType::Electric,
        parameters: serde_json::Map::new(),
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config: None,
        system_id: None,
        zone_key: None,
        head_zone_keys: vec![ZoneKey::from("living"), ZoneKey::from("bedroom")],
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
    let err = multi_head_spec_heads(&spec).expect_err("missing typed config fails closed");
    assert!(
        err.to_string()
            .contains("requires a resolved typed configuration"),
        "got: {err}"
    );
}

#[test]
fn multi_head_parent_partial_fractions_and_minimum_capacity_fail_closed() {
    let partial_heat = fixture_xml().replace(
        "<CompressorType>variable speed</CompressorType>",
        "<CompressorType>variable speed</CompressorType>\n            <FractionHeatLoadServed>0.8</FractionHeatLoadServed>",
    );
    let err = resolve_with_warnings(&partial_heat)
        .expect_err("a partial parent heating fraction is rejected");
    assert!(
        err.contains("FractionHeatLoadServed") && err.contains("MultiHeadMiniSplit"),
        "{err}"
    );

    let partial_cool = fixture_xml().replace(
        "<CompressorType>variable speed</CompressorType>",
        "<CompressorType>variable speed</CompressorType>\n            <FractionCoolLoadServed>0.7</FractionCoolLoadServed>",
    );
    let err = resolve_with_warnings(&partial_cool)
        .expect_err("a partial parent cooling fraction is rejected");
    assert!(
        err.contains("FractionCoolLoadServed") && err.contains("MultiHeadMiniSplit"),
        "{err}"
    );

    let min_capacity = fixture_xml().replace(
        "<CompressorType>variable speed</CompressorType>",
        "<CompressorType>variable speed</CompressorType>\n            <MinimumCapacity units=\"Btu/hr\">6000</MinimumCapacity>",
    );
    let err =
        resolve_with_warnings(&min_capacity).expect_err("a parent MinimumCapacity is rejected");
    assert!(err.contains("MinimumCapacity"), "{err}");

    let full_service = fixture_xml().replace(
        "<CompressorType>variable speed</CompressorType>",
        "<CompressorType>variable speed</CompressorType>\n            <FractionHeatLoadServed>1.0</FractionHeatLoadServed>\n            <FractionCoolLoadServed>1.0</FractionCoolLoadServed>",
    );
    multi_head_spec(&full_service);
}

#[test]
fn multi_head_conflicting_per_head_controller_declarations_fail_closed() {
    let conventional = "<ConnectedDevice>\n              <IsConnected>false</IsConnected>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>";
    let smart = "<ConnectedDevice>\n              <IsConnected>true</IsConnected>\n              <DemandResponseCapability>false</DemandResponseCapability>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>";
    let conflicting = fixture_xml()
        .replacen(
            "<SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            conventional,
            1,
        )
        .replacen(
            "<SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
            smart,
            1,
        );
    assert!(
        conflicting.contains("<IsConnected>false</IsConnected>")
            && conflicting.contains("<IsConnected>true</IsConnected>")
    );
    let err = resolve_with_warnings(&conflicting)
        .expect_err("conflicting per-head controllers must fail closed");
    assert!(
        err.contains("hvac_controller") && err.contains("conflicting"),
        "{err}"
    );
}

#[test]
fn multi_head_agreed_per_head_controller_metadata_reaches_the_composite() {
    let smart = "<ConnectedDevice>\n              <IsConnected>true</IsConnected>\n              <DemandResponseCapability>false</DemandResponseCapability>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>";
    let agreed = fixture_xml().replace(
        "<SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>",
        smart,
    );
    let (spec, _) = multi_head_spec(&agreed);
    let controller = spec
        .parameters
        .get("hvac_controller")
        .and_then(|value| {
            serde_json::from_value::<hares_types::HvacControllerMetadata>(value.clone()).ok()
        })
        .expect("the agreed controller metadata reaches the spec");
    assert_eq!(controller.remote_dr_addressable(), Some(false));
}

#[test]
fn multi_head_hpxml_defrost_model_policy_matches_air_source_policy() {
    use hares_equipment::hvac::heat_pump::constants::DEFAULT_DEFROST_TIME_FRACTION;
    use hares_equipment::{DefrostControl, DefrostStrategy};
    use hares_input::hpxml::DefrostModelType;

    let xml = fixture_xml();
    let resolve_with_model = |model: Option<DefrostModelType>| {
        let mut building = parse_hpxml_str(&xml).expect("fixture parses");
        building.defrost_model_type = model;
        let mut warnings = Vec::new();
        resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &defaults(),
            None,
            &mut warnings,
        )
    };

    for model in [None, Some(DefrostModelType::Standard)] {
        let specs = resolve_with_model(model).expect("standard/absent defrost model resolves");
        let spec = specs
            .iter()
            .find(|spec| is_multi_head_mini_split(&spec.name))
            .expect("composite spec");
        let config = typed_config(spec);
        assert_eq!(config.defrost.control, DefrostControl::Timed, "{model:?}");
        assert_eq!(
            config.defrost.strategy,
            DefrostStrategy::ReverseCycle,
            "{model:?}"
        );
        assert!(
            (config.defrost.defrost_time_fraction - DEFAULT_DEFROST_TIME_FRACTION).abs() < 1e-12,
            "{model:?}"
        );
        assert!(!config.defrost.defrost_discrete_cycle, "{model:?}");
    }

    let err = resolve_with_model(Some(DefrostModelType::Advanced))
        .expect_err("advanced defrost model must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("DefrostModelType 'advanced' is not implemented"),
        "expected the shared invalid-field message, got: {message}"
    );
}

#[test]
fn multi_head_hpxml_with_unbound_control_and_manifest_zone_setpoints_resolves() {
    let xml = fixture_xml();
    let living_control = "          <HVACControl>\n            <SystemIdentifier id=\"ControlLiving\"/>\n            <AttachedToZone idref=\"living\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    assert!(xml.contains(living_control));
    let bound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <AttachedToZone idref=\"bedroom\"/>\n            <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>78</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    let unbound_bedroom = "          <HVACControl>\n            <SystemIdentifier id=\"ControlBedroom\"/>\n            <ConnectedDevice>\n              <IsConnected>true</IsConnected>\n              <DemandResponseCapability>false</DemandResponseCapability>\n            </ConnectedDevice>\n            <SetpointTempHeatingSeason>80</SetpointTempHeatingSeason>\n            <SetpointTempCoolingSeason>75</SetpointTempCoolingSeason>\n          </HVACControl>\n";
    assert!(xml.contains(bound_bedroom));
    let unbound_xml = xml
        .replace(living_control, "")
        .replace(bound_bedroom, unbound_bedroom);
    assert_ne!(unbound_xml, xml, "the unbound control was installed");
    let manifest_toml = r#"schema_version = 1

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
"#;
    let manifest =
        hares_input::parse_zone_manifest_str(manifest_toml, "manifest").expect("manifest parses");
    let mut building = parse_hpxml_str(&unbound_xml).expect("xml parses");
    hares_input::apply_zone_manifest(&mut building, &manifest).expect("manifest overlay applies");
    let mut warnings = Vec::new();
    let result = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults(),
        None,
        &mut warnings,
    );
    let specs = result.expect(
        "an unbound legacy HVACControl replaced by manifest zone setpoints must resolve for HPXML multi-head",
    );
    let spec = specs
        .iter()
        .find(|spec| is_multi_head_mini_split(&spec.name))
        .expect("the HPXML composite spec resolves");
    assert!(
        spec.parameters.get("hvac_controller").is_none(),
        "the skipped unbound control's controller metadata must not leak into the composite: {:?}",
        spec.parameters.get("hvac_controller")
    );
    assert!(
        spec.parameters.get("setpoints_reconciled").is_none(),
        "the skipped unbound control's reconciliation metadata must not leak into the composite: {:?}",
        spec.parameters.get("setpoints_reconciled")
    );
    let config = spec.typed_config.as_ref().expect("typed config");
    assert_eq!(
        config.hvac_controller,
        hares_types::HvacControllerMetadata::default(),
        "the skipped unbound control must not declare the composite controller"
    );
    assert!(
        config.setpoints_reconciled.is_none(),
        "the skipped unbound control must not reconcile composite setpoints"
    );
}
