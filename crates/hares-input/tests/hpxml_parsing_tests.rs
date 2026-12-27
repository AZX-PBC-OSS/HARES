//! Tests for HPXML parsing, validation, and equipment resolution.
//!
//! Covers:
//! 1. HVAC capacity BTU/h → W conversion and validation range
//! 2. Water heater setpoint °F → °C and Legionella warning
//! 3. EV from PlugLoad resolution
//! 4. Ventilation fan filtering
//! 5. EPW time gap validation via validate_cross_inputs
//! 6. XSD structural checks for missing elements
//! 7. Unit heuristic for area without units attribute
//! 8. Schedule step size i64→u32 overflow
//! 9. normalize_column_name dedup / import from schedule in validation
//! 10. Foundation warnings surface as structured parse warnings

use std::sync::Arc;

use chrono::{DateTime, Duration};

use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::DuctLocation;
use hares_input::hpxml::DuctType;
use hares_input::hpxml::HpxmlError;
use hares_input::hpxml::ZoneType;
use hares_input::hpxml::building::parse_building;
use hares_input::hpxml::equipment::resolve_equipment;
use hares_input::hpxml::infiltration_geometry::{
    exterior_leakage_fraction, foundation_top_m, infiltration_height_estimate_m, walls_top_m,
};
use hares_input::hpxml::parse_hpxml;
use hares_input::hpxml::validation::{
    validate_building_ranges, validate_cross_inputs, validate_epw_time_gaps, validate_hpxml_schema,
    validate_schedule_required_columns,
};
use hares_input::weather::{WeatherDstDates, WeatherMeta, WeatherTimeSeries};
use hares_input::{ScheduleColumn, ScheduleTimeSeries, ScheduleTimestampOrigin};
use hares_types::AmbientLocation;
use hares_types::SpaceKind;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn minimal_xml_with_systems(systems_xml: &str) -> String {
    format!(
        r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      {systems_xml}
    </BuildingDetails>
  </Building>
</HPXML>
"#
    )
}

fn empty_weather_meta() -> WeatherMeta {
    WeatherMeta {
        location: "Test".to_string(),
        latitude: 39.7,
        longitude: -105.0,
        timezone_offset_h: -7.0,
        elevation_m: 1600.0,
        wf_allows_leap_years: true,
        source_step_secs: 3600,
        record_label: hares_input::RecordLabel::IntervalEnd,
        stamp_convention: hares_input::StampConvention::Standard,
        data_period: hares_input::DataPeriod::complete_year(),
        has_embedded_location: false,
        station_wmo: None,
        dst_dates: WeatherDstDates::Absent,
        pressure_source: hares_input::PressureSource::Explicit,
    }
}

fn empty_weather_ts() -> WeatherTimeSeries {
    WeatherTimeSeries {
        meta: empty_weather_meta(),
        stamps: Vec::new(),
        dry_bulb_c: vec![20.0],
        dew_point_c: vec![10.0],
        rel_humidity_pct: vec![50.0],
        pressure_kpa: vec![101.0],
        ghi_w_m2: vec![0.0],
        dni_w_m2: vec![0.0],
        dhi_w_m2: vec![0.0],
        wind_speed_m_s: vec![3.0],
        wind_dir_deg: vec![180.0],
        opaque_sky_cover: vec![4.0],
        horizontal_infrared_w_m2: vec![300.0],
        sky_temp_c: vec![5.0],
        ground_temp_c: vec![10.0],
        liquid_precip_m: vec![0.0],
        surface_albedo: None,
        design_conditions: None,
    }
}

fn empty_schedule_ts() -> ScheduleTimeSeries {
    ScheduleTimeSeries {
        timestamps: Arc::new(vec![
            DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00").unwrap(),
            DateTime::parse_from_rfc3339("2021-01-01T01:00:00-07:00").unwrap(),
        ]),
        column_names: vec!["Load (kW)".to_string()],
        columns: vec![ScheduleColumn::from_values(vec![1.0, 2.0])],
        column_index: [("Load (kW)".to_string(), 0)].into_iter().collect(),
        source_step_secs: 3600,
        column_aggregations: vec![hares_input::schedule::ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    }
}

// ===========================================================================
// 1. HVAC capacity in watts
// ===========================================================================

#[test]
fn hvac_capacity_36000_btu_h_stored_as_approx_10550_w() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem><HeatingCapacity>36000.0</HeatingCapacity></HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let capacity_w = building.hvac_capacity_w.expect("capacity should be set");
    // 36000 BTU/h * 0.293_071_07 = 10550.56 W
    assert!(
        (capacity_w - 10_550.56).abs() < 1.0,
        "36000 BTU/h should be ~10550 W, got {capacity_w:.2}"
    );
}

#[test]
fn hvac_capacity_validation_range_lower_bound() {
    // 1 kBtu/h = 1000 BTU/h → 293.07 W → just inside [293, 58614]
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem><HeatingCapacity>1000</HeatingCapacity></HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let report = validate_building_ranges(&building);
    assert!(
        !report.errors.iter().any(|e| e.field == "HVACCapacity"),
        "1000 BTU/h (~293 W) should be within valid range"
    );
}

#[test]
fn hvac_capacity_below_lower_bound_produces_error() {
    // 500 BTU/h → 146.5 W → below 293 W minimum
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem><HeatingCapacity>500</HeatingCapacity></HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let report = validate_building_ranges(&building);
    assert!(
        report.errors.iter().any(|e| e.field == "HVACCapacity"),
        "500 BTU/h (~146 W) should be below minimum 293 W"
    );
}

#[test]
fn hvac_capacity_above_upper_bound_produces_error() {
    // 200001 BTU/h → ~58615 W → above 58614 W maximum
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem><HeatingCapacity>200001</HeatingCapacity></HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let report = validate_building_ranges(&building);
    assert!(
        report.errors.iter().any(|e| e.field == "HVACCapacity"),
        "200001 BTU/h (~58615 W) should exceed maximum 58614 W"
    );
}

#[test]
fn hvac_capacity_at_upper_bound_is_valid() {
    // 200 kBtu/h = 200000 BTU/h -> 58614.214 W, exactly the inclusive ceiling.
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem><HeatingCapacity>200000</HeatingCapacity></HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let capacity_w = building.hvac_capacity_w.unwrap();
    assert!(
        (capacity_w - 58_614.214).abs() < 1.0,
        "200000 BTU/h should be ~58614 W, got {capacity_w:.2}"
    );
    let report = validate_building_ranges(&building);
    assert!(
        !report.errors.iter().any(|e| e.field == "HVACCapacity"),
        "exactly 200 kBtu/h must be accepted at the inclusive ceiling: {report:?}"
    );
}

#[test]
fn water_heater_capacity_is_not_space_conditioning_capacity() {
    for capacity in [
        r#"<HeatingCapacity units="Btu/h">250000</HeatingCapacity>"#,
        r#"<HeatingCapacity units="W">18000</HeatingCapacity>"#,
    ] {
        let xml = minimal_xml_with_systems(&format!(
            r#"<Systems><WaterHeating><WaterHeatingSystem>
                 <SystemIdentifier id="WH1"/>{capacity}
               </WaterHeatingSystem></WaterHeating></Systems>"#
        ));
        let building = parse_building(&xml).expect("water-heater-only HPXML is valid");
        assert_eq!(
            building.hvac_capacity_w, None,
            "a water heater's capacity is not a space-conditioning capacity"
        );
        let report = validate_building_ranges(&building);
        assert!(
            !report.errors.iter().any(|e| e.field == "HVACCapacity"),
            "a heater-less building must not fail capacity validation: {report:?}"
        );
    }
}

#[test]
fn annual_cooling_efficiency_is_range_checked() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC><CoolingSystem>
             <SystemIdentifier id="Cool1"/>
             <AnnualCoolingEfficiency><Units>SEER2</Units><Value>55</Value></AnnualCoolingEfficiency>
           </CoolingSystem></HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("valid HPXML");
    assert_eq!(
        building.seer2,
        Some(55.0),
        "the standard AnnualCoolingEfficiency must populate the value the range check reads"
    );
    let report = validate_building_ranges(&building);
    assert!(
        report.errors.iter().any(|e| e.field == "SEER2"),
        "SEER2 = 55 must be rejected: {report:?}"
    );
}

#[test]
fn annual_efficiency_is_not_overwritten_by_legacy_direct_element() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC><CoolingSystem>
             <SystemIdentifier id="Cool1"/>
             <AnnualCoolingEfficiency><Units>SEER2</Units><Value>55</Value></AnnualCoolingEfficiency>
             <SEER2>15</SEER2>
           </CoolingSystem></HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("valid HPXML");
    assert_eq!(
        building.seer2,
        Some(55.0),
        "the standard annual element must take precedence over the legacy direct child"
    );
    let report = validate_building_ranges(&building);
    assert!(
        report.errors.iter().any(|e| e.field == "SEER2"),
        "validation must reject the standard rating, not the valid legacy fallback: {report:?}"
    );
}

#[test]
fn annual_heating_efficiency_projects_hspf2() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC><HeatPump>
             <SystemIdentifier id="HP1"/>
             <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>18</Value></AnnualHeatingEfficiency>
             <HSPF2>7</HSPF2>
           </HeatPump></HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("valid HPXML");
    assert_eq!(
        building.hspf2,
        Some(18.0),
        "the standard AnnualHeatingEfficiency must take precedence over the legacy HSPF2"
    );
    let report = validate_building_ranges(&building);
    assert!(
        !report.errors.iter().any(|e| e.field == "HSPF2"),
        "HSPF2 = 18 is in band: {report:?}"
    );
}

/// Efficiency syntax and unit errors fail during structural extraction through
/// the public parser, rather than being deferred or misreported as range errors.
#[test]
fn invalid_hvac_efficiency_fields_fail_the_public_parse() {
    let cooling_cases = [
        r#"<AnnualCoolingEfficiency><Units>SEER3</Units><Value>16</Value></AnnualCoolingEfficiency>"#,
        r#"<AnnualCoolingEfficiency><Units>SEER</Units><Value>NaN</Value></AnnualCoolingEfficiency>"#,
        r#"<AnnualCoolingEfficiency><Units>SEER</Units><Value>16</Value></AnnualCoolingEfficiency>
           <AnnualCoolingEfficiency><Units>SEER</Units><Value>17</Value></AnnualCoolingEfficiency>"#,
        r#"<SEER2>14</SEER2><SEER2>15</SEER2>"#,
    ];
    let mut documents: Vec<String> = cooling_cases
        .into_iter()
        .map(|inner| {
            minimal_xml_with_systems(&format!(
                r#"<Systems><HVAC><CoolingSystem><SystemIdentifier id="C1"/>
                     {inner}</CoolingSystem></HVAC></Systems>"#
            ))
        })
        .collect();
    documents.push(minimal_xml_with_systems(
        r#"<Systems><HVAC><HeatingSystem><SystemIdentifier id="H1"/>
             <AnnualHeatingEfficiency><Units>SEER</Units><Value>16</Value></AnnualHeatingEfficiency>
           </HeatingSystem></HVAC></Systems>"#,
    ));

    for xml in documents {
        let err = hares_input::hpxml::parse_hpxml_str(&xml)
            .expect_err("an invalid efficiency field must fail the public parse");
        assert!(
            matches!(err, hares_input::hpxml::HpxmlError::InvalidField { .. }),
            "the efficiency error variant must survive the public wiring: {err}"
        );
    }
}

// ===========================================================================
// 2. Water heater setpoint
// ===========================================================================

#[test]
fn water_heater_setpoint_125f_stored_as_51_67c() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <HotWaterTemperature units="F">125.0</HotWaterTemperature>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let setpoint_c = building
        .water_heater_setpoint_c
        .expect("setpoint should be set");
    // (125 - 32) * 5/9 = 51.667 °C
    assert!(
        (setpoint_c - 51.667).abs() < 0.01,
        "125°F should be ~51.67°C, got {setpoint_c:.3}"
    );
}

#[test]
fn water_heater_temperature_tag_is_not_matched_for_setpoint() {
    // The parser should only use HotWaterTemperature, not Temperature
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <Temperature>125.0</Temperature>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    // HotWaterTemperature is not present, so setpoint should be None
    // (Temperature is only a fallback in child_temperature_c for equipment resolution,
    // NOT for the building-level water_heater_setpoint_c which uses first_descendant("HotWaterTemperature"))
    assert!(
        building.water_heater_setpoint_c.is_none(),
        "Temperature tag should not be matched for building-level setpoint; \
         only HotWaterTemperature should be used"
    );
}

#[test]
fn legionella_warning_at_48c() {
    // 48°C is below the 49°C Legionella threshold → should produce a warning
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <HotWaterTemperature units="C">48.0</HotWaterTemperature>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let report = validate_building_ranges(&building);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.field == "WaterHeaterSetpoint" && w.message.contains("Legionella")),
        "48°C setpoint should trigger Legionella warning, warnings: {:?}",
        report.warnings
    );
}

#[test]
fn no_legionella_warning_at_49c() {
    // 49°C is at the threshold → should NOT produce a warning
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <HotWaterTemperature units="C">49.0</HotWaterTemperature>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let report = validate_building_ranges(&building);
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| w.field == "WaterHeaterSetpoint" && w.message.contains("Legionella")),
        "49°C setpoint should NOT trigger Legionella warning"
    );
}

// ===========================================================================
// 3. EV from PlugLoad
// ===========================================================================

#[test]
fn ev_plug_load_emits_ev_equipment_spec_with_correct_parameters() {
    let xml = minimal_xml_with_systems(
        r#"<MiscLoads>
            <PlugLoad>
                <PlugLoadType>electric vehicle charging</PlugLoadType>
                <Load><Units>kWh/year</Units><Value>1200</Value></Load>
            </PlugLoad>
        </MiscLoads>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let ev = specs
        .iter()
        .find(|s| s.name == "Electric Vehicle")
        .expect("should emit Electric Vehicle spec");

    let typed: hares_equipment::EvConfig = ev
        .typed_config
        .as_ref()
        .expect("EV spec should carry typed config")
        .typed()
        .expect("EV typed config");

    assert_eq!(typed.charging_level.as_deref(), Some("Level 2"));

    // kwh=1200 < 1500 → range 100 mi → capacity = 32.5 kWh, in J
    let battery_j = typed.capacity_j;
    assert!(
        (battery_j - 32.5 * 3.6e6).abs() < 0.1,
        "capacity_j for 100-mile EV should be ~1.17e8 J, got {battery_j:.2}"
    );
    assert!((typed.max_charging_power_w - 7200.0).abs() < 1e-9);
}

#[test]
fn ev_plug_load_large_kwh_emits_250_mile_range() {
    let xml = minimal_xml_with_systems(
        r#"<MiscLoads>
            <PlugLoad>
                <PlugLoadType>electric vehicle charging</PlugLoadType>
                <Load><Units>kWh/year</Units><Value>2000</Value></Load>
            </PlugLoad>
        </MiscLoads>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let ev = specs
        .iter()
        .find(|s| s.name == "Electric Vehicle")
        .expect("should emit Electric Vehicle spec");

    let typed: hares_equipment::EvConfig = ev
        .typed_config
        .as_ref()
        .expect("EV spec should carry typed config")
        .typed()
        .expect("EV typed config");

    // kwh=2000 >= 1500 → range 250 mi → capacity = 81.25 kWh, in J
    let battery_j = typed.capacity_j;
    assert!(
        (battery_j - 81.25 * 3.6e6).abs() < 0.1,
        "capacity_j for 250-mile EV should be ~2.925e8 J, got {battery_j:.2}"
    );
    assert!((typed.max_charging_power_w - 11500.0).abs() < 1e-9);
}

#[test]
fn ev_plug_load_not_emitted_as_scheduled_load() {
    let xml = minimal_xml_with_systems(
        r#"<MiscLoads>
            <PlugLoad>
                <PlugLoadType>electric vehicle charging</PlugLoadType>
                <Load><Units>kWh/year</Units><Value>1200</Value></Load>
            </PlugLoad>
        </MiscLoads>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    // Should NOT produce a ScheduledLoad/MELs entry
    assert!(
        !specs.iter().any(|s| s.name == "MELs"),
        "EV plug load should not produce a MELs entry"
    );
}

// ===========================================================================
// 4. Ventilation fan filtering
// ===========================================================================

#[test]
fn whole_building_ventilation_fan_is_emitted() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                <RatedFlowRate>72</RatedFlowRate>
                <FanPower>30</FanPower>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let fan = specs
        .iter()
        .find(|s| s.name == "Ventilation Fan")
        .expect("whole-building ventilation fan should be emitted");
    let typed: hares_equipment::VentilationConfig = fan
        .typed_config
        .as_ref()
        .expect("ventilation fan should carry typed config")
        .typed()
        .expect("ventilation typed config");
    let flow_m3_s = typed.flow_rate_m3_s;
    // 72 CFM × CFM_TO_M3_S
    assert!(
        (flow_m3_s - 72.0 * hares_physics::constants::CFM_TO_M3_S).abs() < 1e-9,
        "expected ~{:.6} m³/s, got {flow_m3_s}",
        72.0 * hares_physics::constants::CFM_TO_M3_S
    );
    assert_eq!(typed.fan_power_w, Some(30.0));
    assert_eq!(typed.sensible_effectiveness, None);
    assert_eq!(typed.ventilation_type.as_deref(), Some("hrv"));
}

#[test]
fn exhaust_fan_without_whole_building_flag_is_not_emitted() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <RatedFlowRate>50</RatedFlowRate>
                <FanPower>20</FanPower>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    assert!(
        !specs.iter().any(|s| s.name == "Ventilation Fan"),
        "exhaust fan without UsedForWholeBuildingVentilation should not be emitted"
    );
}

#[test]
fn seasonal_cooling_fan_is_emitted() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForSeasonalCoolingLoadReduction>true</UsedForSeasonalCoolingLoadReduction>
                <RatedFlowRate>100</RatedFlowRate>
                <FanPower>45</FanPower>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    assert!(
        specs.iter().any(|s| s.name == "Ventilation Fan"),
        "seasonal cooling fan should be emitted"
    );
}

#[test]
fn whole_house_fan_type_resolves_to_exhaust_fan_not_hrv() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                <FanType>whole house fan</FanType>
                <RatedFlowRate>200</RatedFlowRate>
                <FanPower>300</FanPower>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let fan = specs
        .iter()
        .find(|s| s.name == "Ventilation Fan")
        .expect("whole house fan should be emitted");
    let typed: hares_equipment::VentilationConfig = fan
        .typed_config
        .as_ref()
        .expect("ventilation fan should carry typed config")
        .typed()
        .expect("ventilation typed config");

    assert_eq!(
        typed.ventilation_type.as_deref(),
        Some("exhaust_fan"),
        "whole house fan must resolve to exhaust_fan, not hrv"
    );
    assert_eq!(typed.sensible_effectiveness, None);
}

/// Resolve the single whole-building ventilation fan a systems fragment
/// declares, through the real parse-and-resolve path.
fn resolved_ventilation_fan(systems_xml: &str) -> hares_equipment::VentilationConfig {
    let xml = minimal_xml_with_systems(systems_xml);
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");
    specs
        .iter()
        .find(|s| s.name == "Ventilation Fan")
        .expect("whole-building ventilation fan should be emitted")
        .typed_config
        .as_ref()
        .expect("ventilation fan should carry typed config")
        .typed()
        .expect("ventilation typed config")
}

#[test]
fn balanced_fan_type_resolves_to_balanced_with_zero_recovery() {
    let typed = resolved_ventilation_fan(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                <FanType>balanced</FanType>
                <RatedFlowRate>75</RatedFlowRate>
                <FanPower>75</FanPower>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    assert_eq!(typed.ventilation_type.as_deref(), Some("balanced"));
    assert_eq!(typed.balanced, Some(true));
    assert_eq!(typed.sensible_effectiveness, Some(0.0));
    assert_eq!(typed.latent_effectiveness, Some(0.0));
}

#[test]
fn adjusted_recovery_ratings_resolve_to_derived_effectiveness() {
    let typed = resolved_ventilation_fan(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                <FanType>energy recovery ventilator</FanType>
                <RatedFlowRate>110</RatedFlowRate>
                <FanPower>60</FanPower>
                <AdjustedSensibleRecoveryEfficiency>0.79</AdjustedSensibleRecoveryEfficiency>
                <AdjustedTotalRecoveryEfficiency>0.526</AdjustedTotalRecoveryEfficiency>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    assert_eq!(typed.ventilation_type.as_deref(), Some("erv"));
    let sensible = typed.sensible_effectiveness.expect("derived sensible");
    let latent = typed.latent_effectiveness.expect("derived latent");
    assert!(
        (sensible - 0.769_703_585_396_442_8).abs() < 1e-9,
        "got {sensible}"
    );
    assert!(
        (latent - 0.422_303_719_090_310_17).abs() < 1e-9,
        "got {latent}"
    );
}

#[test]
fn recovery_rating_on_an_exhaust_fan_is_rejected() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><MechanicalVentilation><VentilationFans>
            <VentilationFan>
                <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
                <FanType>exhaust only</FanType>
                <RatedFlowRate>50</RatedFlowRate>
                <SensibleRecoveryEfficiency>0.5</SensibleRecoveryEfficiency>
            </VentilationFan>
        </VentilationFans></MechanicalVentilation></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("a recovery rating on an exhaust fan must fail closed");
    assert!(
        matches!(err, HpxmlError::InvalidField { path, .. } if path == "SensibleRecoveryEfficiency"),
        "got {err:?}"
    );
}

// ===========================================================================
// 5. EPW time gap validation
// ===========================================================================

#[test]
fn validate_cross_inputs_calls_time_gap_check_when_timestamps_provided() {
    let xml = minimal_xml_with_systems("");
    let building = parse_building(&xml).expect("should parse");
    let weather = empty_weather_ts();
    let schedule = empty_schedule_ts();

    // Timestamps with a 2-hour gap
    let ts1 = DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00").unwrap();
    let ts2 = DateTime::parse_from_rfc3339("2021-01-01T02:00:01-07:00").unwrap(); // >2h gap

    let report = validate_cross_inputs(
        &building,
        &weather.meta,
        &weather,
        &schedule,
        &[],
        None,
        Some(&[ts1, ts2]),
    );

    assert!(
        report.errors.iter().any(|e| e.field == "EPWTimeGap"),
        "2h+ gap between timestamps should produce an EPWTimeGap error, errors: {:?}",
        report.errors
    );
}

#[test]
fn validate_cross_inputs_no_gap_check_when_no_timestamps() {
    let xml = minimal_xml_with_systems("");
    let building = parse_building(&xml).expect("should parse");
    let weather = empty_weather_ts();
    let schedule = empty_schedule_ts();

    let report = validate_cross_inputs(
        &building,
        &weather.meta,
        &weather,
        &schedule,
        &[],
        None,
        None, // no timestamps
    );

    assert!(
        !report.errors.iter().any(|e| e.field == "EPWTimeGap"),
        "no timestamps → no EPWTimeGap errors"
    );
}

#[test]
fn validate_cross_inputs_handles_the_latest_schedule_timestamp() {
    let xml = minimal_xml_with_systems("");
    let building = parse_building(&xml).expect("should parse");
    let weather = empty_weather_ts();
    let mut schedule = empty_schedule_ts();
    let offset = *schedule.timestamps[0].offset();
    let last = DateTime::<chrono::Utc>::MAX_UTC.with_timezone(&offset);
    schedule.timestamps = Arc::new(vec![last - Duration::hours(1), last]);
    schedule.timestamp_origin = ScheduleTimestampOrigin::ExplicitOffsetAware;

    let report = validate_cross_inputs(
        &building,
        &weather.meta,
        &weather,
        &schedule,
        &[],
        Some((last - Duration::minutes(30), last)),
        None,
    );

    assert!(
        !report.errors.iter().any(|e| e.field == "ScheduleCoverage"),
        "a mathematical schedule end beyond the timestamp range covers every representable run end: {:?}",
        report.errors
    );
}

#[test]
fn validate_cross_inputs_compares_naive_schedule_coverage_by_wall_clock() {
    let xml = minimal_xml_with_systems("");
    let building = parse_building(&xml).expect("should parse");
    let weather = empty_weather_ts();
    let mut schedule = empty_schedule_ts();
    schedule.timestamps = Arc::new(vec![
        DateTime::parse_from_rfc3339("2021-01-01T00:00:00Z").unwrap(),
        DateTime::parse_from_rfc3339("2021-01-01T01:00:00Z").unwrap(),
    ]);
    schedule.timestamp_origin = ScheduleTimestampOrigin::ExplicitLocalNaive;
    let start = DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00").unwrap();
    let end = DateTime::parse_from_rfc3339("2021-01-01T02:00:00-07:00").unwrap();

    let report = validate_cross_inputs(
        &building,
        &weather.meta,
        &weather,
        &schedule,
        &[],
        Some((start, end)),
        None,
    );

    assert!(
        !report.errors.iter().any(|e| e.field == "ScheduleCoverage"),
        "naive coverage ignores the storage offset's UTC shift: {:?}",
        report.errors
    );
}

#[test]
fn two_hour_gap_returns_error() {
    let ts1 = DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00").unwrap();
    let ts2 = DateTime::parse_from_rfc3339("2021-01-01T02:00:01-07:00").unwrap();

    let errors = validate_epw_time_gaps(&[ts1, ts2], Duration::hours(2));
    assert_eq!(errors.len(), 1, "should have exactly one gap error");
    assert_eq!(errors[0].field, "EPWTimeGap");
}

#[test]
fn exactly_two_hour_gap_is_ok() {
    let ts1 = DateTime::parse_from_rfc3339("2021-01-01T00:00:00-07:00").unwrap();
    let ts2 = DateTime::parse_from_rfc3339("2021-01-01T02:00:00-07:00").unwrap();

    let errors = validate_epw_time_gaps(&[ts1, ts2], Duration::hours(2));
    assert!(
        errors.is_empty(),
        "exactly 2h gap should be OK (not exceeding max)"
    );
}

// ===========================================================================
// 6. XSD structural checks
// ===========================================================================

#[test]
fn missing_building_summary_returns_error() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let err = validate_hpxml_schema(xml).expect_err("should fail");
    assert!(
        err.message.contains("BuildingSummary"),
        "error should mention BuildingSummary, got: {}",
        err.message
    );
}

#[test]
fn missing_enclosure_returns_error() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea>200</ConditionedFloorArea>
          <ConditionedBuildingVolume>1600</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let err = validate_hpxml_schema(xml).expect_err("should fail");
    assert!(
        err.message.contains("Enclosure"),
        "error should mention Enclosure, got: {}",
        err.message
    );
}

#[test]
fn missing_site_returns_error() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea>200</ConditionedFloorArea>
          <ConditionedBuildingVolume>1600</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let err = validate_hpxml_schema(xml).expect_err("should fail");
    assert!(
        err.message.contains("Site"),
        "error should mention Site, got: {}",
        err.message
    );
}

#[test]
fn missing_building_entirely_returns_error() {
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0"></HPXML>"#;
    let err = validate_hpxml_schema(xml).expect_err("should fail");
    assert!(
        err.message.contains("missing required path"),
        "error should mention missing required path, got: {}",
        err.message
    );
}

#[test]
fn complete_minimal_xml_passes_schema_check() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea>200</ConditionedFloorArea>
          <ConditionedBuildingVolume>1600</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    validate_hpxml_schema(xml).expect("minimal valid XML should pass schema check");
}

// ===========================================================================
// 7. Unit heuristic warnings (area > 1000 without units attribute)
// ===========================================================================

#[test]
fn area_above_1000_without_units_is_converted_as_ft2() {
    // When area > 1000 and no units attribute, the parser assumes ft² and converts.
    // 2000 ft² * 0.092_903_04 = 185.806 m²
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea>2000</ConditionedFloorArea>
          <ConditionedBuildingVolume>16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let building = parse_building(xml).expect("should parse");
    let conditioned = building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .expect("conditioned zone");
    let area_m2 = conditioned.floor_area_m2.expect("should have area");
    // 2000 ft² → 185.806 m²
    assert!(
        (area_m2 - 185.806).abs() < 0.1,
        "2000 without units should be treated as ft² → ~185.8 m², got {area_m2:.3}"
    );
}

#[test]
fn area_without_units_is_treated_as_ft2() {
    // HPXML uses imperial (ft²) by default when no units attribute is present.
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea>200</ConditionedFloorArea>
          <ConditionedBuildingVolume>1600</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let building = parse_building(xml).expect("should parse");
    let conditioned = building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .expect("conditioned zone");
    let area_m2 = conditioned.floor_area_m2.expect("should have area");
    // 200 ft² → 18.581 m²
    assert!(
        (area_m2 - 18.581).abs() < 0.01,
        "200 without units should be treated as ft² → ~18.58 m², got {area_m2:.3}"
    );
}

// ===========================================================================
// 8. Schedule step size i64→u32 overflow
// ===========================================================================

#[test]
fn schedule_step_size_exceeding_u32_max_returns_error() {
    use hares_input::schedule::parse_schedule_csv;
    use std::io::Write;

    // Create a CSV where the timestamps have a gap larger than u32::MAX seconds.
    // u32::MAX = 4_294_967_295 seconds ≈ 136 years
    // We create two rows ~137 years apart so the step exceeds u32::MAX.
    let csv = "timestamp,Load (kW)\n\
               2021-01-01T00:00:00-07:00,1.0\n\
               2158-01-01T00:00:00-07:00,2.0\n";

    let mut tmp = tempfile::NamedTempFile::new().expect("create temp file");
    write!(tmp, "{csv}").expect("write csv");

    let result = parse_schedule_csv(tmp.path(), &[], None, None);
    assert!(
        result.is_err(),
        "step size exceeding u32::MAX should return an error"
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("u32") || err_msg.contains("exceeds"),
        "error should mention u32 overflow, got: {err_msg}"
    );
}

// ===========================================================================
// 9. normalize_column_name dedup (import from schedule works in validation)
// ===========================================================================

#[test]
fn validation_uses_normalized_column_names_for_matching() {
    // Verify that validate_schedule_required_columns normalizes both
    // the schedule columns and the required columns for matching.
    // This proves there is no duplicate normalize_column_name -- the
    // validation module imports it from the schedule module.
    let schedule = ScheduleTimeSeries {
        timestamps: Arc::new(vec![]),
        column_names: vec!["Clothes  Washer   (kW)".to_string()],
        columns: vec![ScheduleColumn::from_values(vec![])],
        column_index: [("Clothes  Washer   (kW)".to_string(), 0)]
            .into_iter()
            .collect(),
        source_step_secs: 3600,
        column_aggregations: vec![hares_input::schedule::ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    };

    // Require with different spacing -- should still match after normalization
    let errors = validate_schedule_required_columns(&schedule, &["Clothes Washer (kW)"]);
    assert!(
        errors.is_empty(),
        "normalized column names should match despite spacing differences, errors: {errors:?}"
    );
}

#[test]
fn validation_detects_missing_column_even_with_spacing() {
    // Verify that a truly missing column is reported even when normalization is active
    let schedule = ScheduleTimeSeries {
        timestamps: Arc::new(vec![]),
        column_names: vec!["Clothes  Washer   (kW)".to_string()],
        columns: vec![ScheduleColumn::from_values(vec![])],
        column_index: [("Clothes  Washer   (kW)".to_string(), 0)]
            .into_iter()
            .collect(),
        source_step_secs: 3600,
        column_aggregations: vec![hares_input::schedule::ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    };

    let errors = validate_schedule_required_columns(&schedule, &["HVAC Heating (C)"]);
    assert_eq!(
        errors.len(),
        1,
        "missing column should be reported as error"
    );
}

// ===========================================================================
// Additional: Equipment resolution unit tests
// ===========================================================================

#[test]
fn hvac_capacity_equipment_resolution_honours_declared_units() {
    for (units, value, expected_w) in [
        ("W", "18000", 18_000.0),
        ("kW", "18", 18_000.0),
        ("kBtu/h", "18", 5_275.279_26),
        ("Btu/h", "18000", 5_275.279_26),
    ] {
        let xml = minimal_xml_with_systems(&format!(
            r#"<Systems><HVAC>
            <HeatingSystem>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingCapacity units="{units}">{value}</HeatingCapacity>
                <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
            </HeatingSystem>
        </HVAC></Systems>"#
        ));
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let furnace = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("should emit Gas Furnace");

        let cap_w = furnace.parameters["heating_capacity_w"]
            .as_f64()
            .expect("should have capacity");
        assert!(
            (cap_w - expected_w).abs() < 0.01,
            "HeatingCapacity units=\"{units}\" value={value} must resolve to {expected_w} W, got {cap_w}"
        );
    }
}

#[test]
fn invalid_capacity_readings_fail_at_the_owning_boundary() {
    let furnace = |capacity: &str| {
        format!(
            r#"<Systems><HVAC>
                <HeatingSystem>
                    <SystemIdentifier id="hs1"/>
                    <HeatingSystemType><Furnace/></HeatingSystemType>
                    <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                    {capacity}
                    <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
                </HeatingSystem>
            </HVAC></Systems>"#
        )
    };
    let water_heater = |capacity: &str| {
        format!(
            r#"<Systems><WaterHeating>
                <WaterHeatingSystem>
                    <SystemIdentifier id="wh1"/>
                    <FuelType>electricity</FuelType>
                    <WaterHeaterType>heat pump water heater</WaterHeaterType>
                    <TankVolume>50</TankVolume>
                    <UniformEnergyFactor>3.75</UniformEnergyFactor>
                    {capacity}
                </WaterHeatingSystem>
            </WaterHeating></Systems>"#
        )
    };

    // A space-conditioning capacity is scoped and validated at parse time:
    // the shared `Systems/HVAC` read fails fast before equipment resolution.
    for (systems, unknown_unit) in [
        (furnace("<HeatingCapacity>abc</HeatingCapacity>"), false),
        (furnace("<HeatingCapacity>NaN</HeatingCapacity>"), false),
        (
            furnace("<HeatingCapacity units=\"ton\">3</HeatingCapacity>"),
            true,
        ),
    ] {
        let err = parse_building(&minimal_xml_with_systems(&systems))
            .expect_err("an invalid HVAC capacity must fail the parse");
        if unknown_unit {
            assert!(
                matches!(
                    &err,
                    hares_input::hpxml::HpxmlError::UnrecognisedUnit { .. }
                ),
                "unknown capacity unit must retain its error variant: {err}"
            );
        } else {
            assert!(
                matches!(&err, hares_input::hpxml::HpxmlError::Parse(_)),
                "malformed capacity must retain its error variant: {err}"
            );
        }
    }

    // A water-heater capacity is read by the water-heater resolver, which
    // propagates the same errors to the caller.
    for (systems, unknown_unit) in [
        (
            water_heater("<HeatingCapacity>abc</HeatingCapacity>"),
            false,
        ),
        (
            water_heater("<HeatingCapacity>NaN</HeatingCapacity>"),
            false,
        ),
        (
            water_heater("<HeatingCapacity units=\"ton\">3</HeatingCapacity>"),
            true,
        ),
    ] {
        let building = parse_building(&minimal_xml_with_systems(&systems))
            .expect("the structural parse must preserve the invalid water-heater capacity");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("invalid capacity must reach the caller as an error");
        if unknown_unit {
            assert!(
                matches!(
                    &err,
                    hares_input::hpxml::HpxmlError::UnrecognisedUnit { .. }
                ),
                "unknown capacity unit must retain its error variant: {err}"
            );
        } else {
            assert!(
                matches!(&err, hares_input::hpxml::HpxmlError::Parse(_)),
                "malformed capacity must retain its error variant: {err}"
            );
        }
    }
}

#[test]
fn pilot_power_unknown_units_fail_public_equipment_resolution() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>storage water heater</WaterHeaterType>
                <TankVolume>40</TankVolume>
                <EnergyFactor>0.59</EnergyFactor>
                <HeatingCapacity>36000</HeatingCapacity>
                <PilotPower units="therms">600</PilotPower>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect("structural parsing must preserve PilotPower for equipment resolution");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("unknown PilotPower units must fail public equipment resolution");

    match err {
        hares_input::hpxml::HpxmlError::InvalidField {
            path,
            system_kind,
            system_id,
            value_received,
            ..
        } => {
            assert_eq!(path, "WaterHeatingSystem/PilotPower");
            assert_eq!(system_kind, "Water Heating System");
            assert_eq!(system_id, "wh1");
            assert_eq!(value_received, "therms");
        }
        other => panic!("expected InvalidField, got {other:?}"),
    }
}

#[test]
fn pilot_power_legacy_unit_attribute_resolves_through_public_equipment_resolution() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>storage water heater</WaterHeaterType>
                <TankVolume>40</TankVolume>
                <EnergyFactor>0.59</EnergyFactor>
                <HeatingCapacity>36000</HeatingCapacity>
                <PilotPower unit="W">500</PilotPower>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = hares_input::hpxml::parse_hpxml_str(&xml)
        .expect("structural parsing must preserve PilotPower with legacy unit attr");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("PilotPower with legacy unit=\"W\" must resolve cleanly");
    let wh = specs
        .iter()
        .find(|s| s.name == "Gas Water Heater")
        .expect("Gas Water Heater spec must be emitted");
    assert_eq!(
        wh.parameters.get("pilot_power_w").and_then(|v| v.as_f64()),
        Some(500.0),
        "legacy unit=\"W\" must resolve to 500 W rather than falling back to Btu/h"
    );
}

#[test]
fn water_heater_setpoint_equipment_resolution_stores_celsius() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <HotWaterTemperature>125.0</HotWaterTemperature>
                <FuelType>electricity</FuelType>
                <WaterHeaterType>storage water heater</WaterHeaterType>
                <EnergyFactor>0.95</EnergyFactor>
                <TankVolume>50</TankVolume>
            </WaterHeatingSystem>
        </WaterHeating></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let wh = specs
        .iter()
        .find(|s| s.name.contains("Water Heater"))
        .expect("should emit water heater");

    let setpoint_c = wh.parameters["setpoint_c"]
        .as_f64()
        .expect("should have setpoint_c");
    // (125 - 32) * 5/9 = 51.667
    assert!(
        (setpoint_c - 51.667).abs() < 0.01,
        "setpoint should be ~51.67°C, got {setpoint_c:.3}"
    );
}

// ===========================================================================
// Water-heating draw from the standard Systems/WaterHeating nesting
// ===========================================================================

/// The `base-pv-battery` sample declares a low-flow shower head and a 50 ft
/// `Standard` distribution under the standard `<Systems>/<WaterHeating>`
/// parent. Resolving it through the public entry point must read both into
/// the resolved draw.
#[test]
fn ochre_sample_low_flow_and_piping_length_reach_the_resolved_draw() {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml");
    let building = parse_hpxml(&fixture_path).expect("base-pv-battery should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed for base-pv-battery");

    let draw = specs
        .iter()
        .find(|s| s.name == "Electric Resistance Water Heater")
        .expect("the fixture's electric resistance water heater must resolve")
        .parameters
        .get("avg_water_draw_l_per_day")
        .and_then(serde_json::Value::as_f64)
        .expect("the resolved draw must be present");

    // 3 bedrooms, low-flow fixtures, no usage multiplier. The default piping
    // length follows the resolver's ft2 -> m2 -> ft2 round trip for the
    // fixture's 2700 ft2 over 2 conditioned floors.
    let area_ft2 =
        hares_physics::units::area_m2_to_ft2(hares_physics::units::area_ft2_to_m2(2700.0));
    let default_piping_length_m =
        hares_physics::units::length_ft_to_m(2.0 * (area_ft2 / 2.0).sqrt() + 20.0);
    let expected = hares_input::combined_daily_hot_water_l(
        3.0,
        hares_input::FixtureEfficiency::LowFlow,
        1.0,
        &hares_input::DistributionSystem::Standard {
            pipe_r_value: 0.0,
            piping_length_m: Some(hares_physics::units::length_ft_to_m(50.0)),
            default_piping_length_m,
        },
    );
    assert!(
        (draw - expected).abs() <= 1e-12 * expected,
        "base-pv-battery must resolve its low-flow 50 ft draw: {draw} vs {expected}"
    );
}

// ===========================================================================
// 10. PV inverter MaxPowerOutput (W) and HPXML PV defaults
// ===========================================================================

#[test]
fn pv_inverter_capacity_and_efficiency_resolve_to_hpxml_defaults() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><Photovoltaics>
            <PVSystem>
                <SystemIdentifier id='PV1'/>
                <MaxPowerOutput>6000.0</MaxPowerOutput>
                <ArrayTilt>20</ArrayTilt>
                <ArrayAzimuth>180</ArrayAzimuth>
                <ModuleType>Standard</ModuleType>
                <AttachedToInverter idref='Inv1'/>
            </PVSystem>
            <Inverter>
                <SystemIdentifier id='Inv1'/>
                <InverterEfficiency>0.97</InverterEfficiency>
                <MaxPowerOutput>5000.0</MaxPowerOutput>
            </Inverter>
        </Photovoltaics></Systems>"#,
    );

    let building = parse_building(&xml).expect("should parse");
    let defaults = DefaultsStore::default();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut Vec::new(),
    )
    .expect("should resolve equipment");

    let pv = specs
        .iter()
        .find(|s| s.name == "PV")
        .expect("should emit PV spec");

    let cap_w = pv.parameters["inverter_capacity_w"]
        .as_f64()
        .expect("inverter_capacity_w should be present");
    assert!(
        (cap_w - 5000.0).abs() < 1e-9,
        "5000 W inverter should be 5000 W, got {cap_w}"
    );

    let cfg: hares_equipment::PvConfig = pv
        .typed_config
        .as_ref()
        .expect("PV spec must carry a typed config")
        .typed()
        .expect("PV typed config");
    assert_eq!(cfg.capacity_w, 6000.0);
    assert_eq!(cfg.inverter_capacity_w, Some(5000.0));
    assert_eq!(cfg.inverter_efficiency, None);
    assert_eq!(
        cfg.inverter_model,
        Some(hares_equipment::PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.97,
            dc_ac_ratio: 1.10,
        })
    );
    assert_eq!(cfg.array_type.as_deref(), Some("RoofMounted"));
    assert_eq!(cfg.noct_c, None);
    assert_eq!(
        cfg.iam,
        Some(hares_equipment::PvIamConfig::Physical {
            n: 1.526,
            k_per_m: 4.0,
            thickness_m: 0.002,
        })
    );
}

// ===========================================================================
// Regression: ticket 037 — stud-geometry framing fraction includes only stud
// faces, omitting plates, headers, and corner assemblies.
//
// The bug: parse_framing_factor returns width_in / spacing_in (e.g.
// 1.5 / 16 = 0.094) when <StudSpacing> and <StudWidth> are present.
// The correct assembly-level framing fraction per ASHRAE HOF is ~0.23 for
// 2×4 at 16" OC, covering studs + plates + headers + corners.
//
// This test will FAIL until the stud-geometry branch is replaced with the
// assembly formula (see ticket 037).
// ===========================================================================

fn wall_xml_with_stud_geometry(spacing_in: f64, width_in: f64) -> String {
    format!(
        r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='Wall1'/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <WallType><WoodStud/></WallType>
            <Area units="ft2">240.0</Area>
            <StudSpacing>{spacing_in}</StudSpacing>
            <StudWidth>{width_in}</StudWidth>
            <Insulation>
              <SystemIdentifier id='Wall1Ins'/>
              <AssemblyEffectiveRValue>11.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#
    )
}

#[test]
fn stud_geometry_framing_fraction_2x4_16oc_includes_plates_and_headers() {
    // 2×4 at 16" OC standard framing: per ASHRAE HoF 2021 Ch. 27 Table 6,
    // the assembly-level framing fraction is ~0.23.
    // assembly_framing_factor(1.5, 16.0, 96.0) = 0.094 + 0.047 + 0.09 ≈ 0.231.
    let xml = wall_xml_with_stud_geometry(16.0, 1.5);
    let building = parse_building(&xml).expect("should parse");
    let wall = building
        .boundaries
        .iter()
        .find(|b| b.id == "Wall1")
        .expect("Wall1 should be present");
    let ff = wall
        .framing_factor
        .expect("framing_factor should be set from StudSpacing+StudWidth");

    assert!(
        (0.21..=0.25).contains(&ff),
        "2×4 at 16\" OC assembly framing fraction should be in [0.21, 0.25] per ASHRAE HOF \
         (studs + plates + headers + corners), got {ff:.4}",
    );
}

#[test]
fn stud_geometry_framing_fraction_2x4_24oc_advanced_framing() {
    // 2×4 at 24" OC advanced framing: per ASHRAE HoF 2021 Ch. 27 Table 6,
    // the assembly-level framing fraction is ~0.15 (single top plate,
    // 2-stud corners, insulated headers).
    // assembly_framing_factor(1.5, 24.0, 96.0) = 0.063 + 0.047 + 0.04 ≈ 0.150.
    let xml = wall_xml_with_stud_geometry(24.0, 1.5);
    let building = parse_building(&xml).expect("should parse");
    let wall = building
        .boundaries
        .iter()
        .find(|b| b.id == "Wall1")
        .expect("Wall1 should be present");
    let ff = wall
        .framing_factor
        .expect("framing_factor should be set from StudSpacing+StudWidth");

    assert!(
        (0.13..=0.17).contains(&ff),
        "2×4 at 24\" OC assembly framing fraction should be in [0.13, 0.17] per ASHRAE HOF \
         (advanced framing — studs + plates + headers), got {ff:.4}",
    );
}

// ===========================================================================
// Regression: ticket 051 — SteelFrame default uses softwood conductivity
//
// Defect: parse_framing_factor returns Some(0.25) for SteelFrame, which is
// then passed to parallel_path_conductivity(). That function mixes the
// framing factor with SOFTWOOD_CONDUCTIVITY_W_M_K (0.144 W/m·K) — a value
// appropriate for wood, not steel (~50 W/m·K). The result silently
// under-corrects the steel thermal bridge by orders of magnitude.
//
// Note: Defect 1 (WoodStud 0.25 → 0.23) is NOT a real defect. ASHRAE HoF
// Ch. 27 (F17/F21 Examples) gives framing = 0.21 + 0.04 = 0.25 for 16" OC.
// The existing 0.25 value is correct. This test therefore asserts the current
// WoodStud default is 0.25, not 0.23, as the ticket claims.
//
// These tests verify the fix for ticket 051 Defect 2 (SteelFrame must not
// return a wood-based default framing factor).
// ===========================================================================

fn wall_xml_with_construction_type(construction_type_element: &str) -> String {
    format!(
        r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='Wall1'/>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <WallType>{construction_type_element}</WallType>
            <Area units="ft2">240.0</Area>
            <Insulation>
              <SystemIdentifier id='Wall1Ins'/>
              <AssemblyEffectiveRValue>11.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>
"#
    )
}

#[test]
fn wood_stud_default_framing_factor_is_0_25_per_ashrae() {
    // ASHRAE HoF 2017/2021, Ch. 27 Examples: for 16" OC,
    // studs+plates+sills = 0.21, headers = 0.04 → total = 0.25.
    // Ticket 051 incorrectly claims this should be 0.23.
    let xml = wall_xml_with_construction_type("<WoodStud/>");
    let building = parse_building(&xml).expect("should parse");
    let wall = building
        .boundaries
        .iter()
        .find(|b| b.id == "Wall1")
        .expect("Wall1 should be present");
    let ff = wall
        .framing_factor
        .expect("WoodStud default should set framing_factor");

    assert!(
        (ff - 0.25).abs() < 1e-10,
        "WoodStud default framing factor should be 0.25 per ASHRAE HoF (16\" OC assembly), got {ff}"
    );
}

#[test]
fn steel_frame_default_returns_none_not_softwood() {
    // Regression for ticket 051 Defect 2: SteelFrame without explicit
    // <StudSpacing> and <StudWidth> must NOT return a framing factor.
    // ASHRAE HoF 2021 Ch. 27 requires the zone method for metal framing;
    // the parallel-path method with softwood conductivity (0.144 W/(m·K))
    // understates the steel thermal bridge by orders of magnitude.
    // Without stud geometry, the zone method cannot be applied, so we
    // return None. The boundary construction will error if the LUT does
    // not match this assembly.
    let xml = wall_xml_with_construction_type("<SteelFrame/>");
    let building = parse_building(&xml).expect("should parse");
    let wall = building
        .boundaries
        .iter()
        .find(|b| b.id == "Wall1")
        .expect("Wall1 should be present");

    assert_eq!(
        wall.framing_factor, None,
        "SteelFrame default must return None (not 0.25): the parallel-path method \
         with softwood conductivity is inappropriate for steel; <StudSpacing> and \
         <StudWidth> are required for the ASHRAE zone method"
    );
}

// ===========================================================================
// Regression suite: SEER silent-zero fallback misclassifies EER-only
// cooling systems.
//
// Root cause (now fixed): apply_default_hvac_speed_fallback used
// `.unwrap_or(0.0)` on the SEER Option<f64>.  When SEER is absent but EER
// is present (valid for room ACs and some legacy central units), the 0.0
// sentinel drove n_speeds=1 regardless of what the EER value implied, and
// the non-physical 0.0 could propagate downstream.  When both SEER and EER
// are absent the function now returns HpxmlError::MissingField instead of
// silently inserting single-speed.
// ===========================================================================

#[test]
fn eer_only_cooling_system_does_not_resolve_via_seer_zero_sentinel() {
    // Room AC rated at EER=10 — no SEER element present.
    // Before the fix: apply_default_hvac_speed_fallback falls through to
    // seer=0.0, inserts number_of_speeds=1 with no diagnostic.
    // After the fix: the resolver must derive the inference signal from EER,
    // NOT from the 0.0 sentinel, and number_of_speeds must still be 1 (EER-
    // rated room ACs are single-speed) but arrived at via the EER path.
    //
    // We verify the absence of the 0.0 sentinel by checking that the resolved
    // params carry a non-zero efficiency value and that number_of_speeds is
    // set to 1 through a legitimate code path (not via a silent 0.0 SEER).
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <CoolingSystem>
                <SystemIdentifier id='AC1'/>
                <CoolingSystemType>room air conditioner</CoolingSystemType>
                <CoolingCapacity>12000</CoolingCapacity>
                <AnnualCoolingEfficiency>
                    <Units>EER</Units>
                    <Value>10.0</Value>
                </AnnualCoolingEfficiency>
            </CoolingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed for EER-only room AC");

    let ac = specs
        .iter()
        .find(|s| s.name.contains("Room AC") || s.name.contains("Air Conditioner"))
        .expect("should emit a cooling system spec");

    // The efficiency stored in params must NOT be the 0.0 sentinel — the
    // resolver must have taken the EER path, not fallen back to SEER=0.0.
    let has_nonzero_seer = ac
        .parameters
        .get("efficiency_seer")
        .and_then(|v| v.as_f64())
        .map(|v| v > 0.0)
        .unwrap_or(false);
    let has_eer = ac
        .parameters
        .get("efficiency_eer")
        .or_else(|| ac.parameters.get("cooling_efficiency"))
        .and_then(|v| v.as_f64())
        .map(|v| v > 0.0)
        .unwrap_or(false);

    assert!(
        has_eer,
        "EER-only cooling system must carry a non-zero EER value in its resolved params"
    );
    assert!(
        !has_nonzero_seer,
        "EER-only room AC must not acquire a synthetic SEER value in params"
    );

    // EER=10 is below the 15-SEER threshold, so n_speeds=1 is correct.
    // For EER=10 the correct EER path and the old zero-sentinel path both
    // produce n_speeds=1, so the assertions above on EER presence / no SEER
    // are the primary guards; the speed count is a sanity check.
    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds must be set");
    assert_eq!(
        n_speeds, 1,
        "room AC with EER=10 should resolve to single-speed (1), got {n_speeds}"
    );
}

#[test]
fn high_eer_central_ac_without_seer_resolves_via_eer_not_zero_sentinel() {
    // Central AC with EER=17 and no SEER.  The 0.0-sentinel bug causes
    // n_speeds=1 (because 0.0 < 15). If the code correctly falls through to
    // EER and uses EER as the speed-inference input, the system should resolve
    // to 2-speed (15 < 17 ≤ 21).
    //
    // This is the "observable" case: both the mechanism AND the result differ
    // between the prior bug (n_speeds=1 via seer=0.0) and correct behaviour
    // (n_speeds=2 via eer=17).
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <CoolingSystem>
                <SystemIdentifier id='AC4'/>
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingCapacity>36000</CoolingCapacity>
                <AnnualCoolingEfficiency>
                    <Units>EER</Units>
                    <Value>17.0</Value>
                </AnnualCoolingEfficiency>
            </CoolingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("EER-only central AC should resolve without error");

    let ac = specs
        .iter()
        .find(|s| s.name.contains("Air Conditioner"))
        .expect("should emit cooling system spec");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds must be set");

    // EER=17 is in the range (15, 21] → 2-speed (same thresholds as SEER;
    // EER and SEER differ by ≤10-15% for typical residential equipment).
    assert_eq!(
        n_speeds, 2,
        "EER=17 (> 15 threshold) should infer 2-speed, got {n_speeds}"
    );
}

#[test]
fn cooling_system_missing_efficiency_produces_error() {
    // A CoolingSystem with no efficiency data at all must be rejected with
    // HpxmlError::MissingField — silently substituting 0.0 (the old bug)
    // would produce a non-physical efficiency and wrong speed inference.
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <CoolingSystem>
                <SystemIdentifier id='AC2'/>
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingCapacity>36000</CoolingCapacity>
                <!-- No AnnualCoolingEfficiency element at all -->
            </CoolingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse XML structure");
    let result = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    );

    let err = result.expect_err("a cooling system without efficiency data must be rejected");
    assert!(
        err.to_string().contains("CSPF"),
        "the missing-efficiency guidance must include CSPF: {err}"
    );
}

#[test]
fn seer_present_cooling_system_resolves_normally_regression() {
    // Regression guard: a CoolingSystem with SEER must resolve correctly.
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <CoolingSystem>
                <SystemIdentifier id='AC3'/>
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingCapacity>36000</CoolingCapacity>
                <AnnualCoolingEfficiency>
                    <Units>SEER</Units>
                    <Value>16.0</Value>
                </AnnualCoolingEfficiency>
            </CoolingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("SEER-present system must resolve without error");

    let ac = specs
        .iter()
        .find(|s| s.name.contains("Air Conditioner"))
        .expect("should emit cooling system spec");

    // SEER=16 is in the range (15, 21] → 2-speed
    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds must be set");
    assert_eq!(
        n_speeds, 2,
        "SEER=16 should resolve to 2-speed (15 < 16 ≤ 21), got {n_speeds}"
    );
}

#[test]
fn cfm25_duct_leakage_parse_resolve_pipeline_succeeds() {
    // HPXML with CFM25 duct leakage + an electric furnace.
    // Verifies the full parse → resolve pipeline succeeds with CFM25 input:
    // CFM25 is stored as raw value at parse time, equipment resolution
    // completes without error, and the resolved equipment has nonzero capacity.
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <Latitude>39.7</Latitude>
          <Longitude>-105.0</Longitude>
        </Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="HVACDist1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakCFM25"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>100</Value>
                    <Units>CFM25</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct"/>
                  <DuctType>supply</DuctType>
                  <DuctSurfaceArea units="m2">20</DuctSurfaceArea>
                  <DuctInsulationRValue units="m2K/W">0.5</DuctInsulationRValue>
                  <DuctLocation>conditioned space</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          <HeatingSystem>
            <SystemIdentifier id="ElecFurnace"/>
            <HeatingSystemType>ElectricResistance</HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity units="W">12000</HeatingCapacity>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>1.0</Value>
            </AnnualHeatingEfficiency>
            <FractionDHWLoadServed>0</FractionDHWLoadServed>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    use hares_input::hpxml::building::DuctType;

    let building = parse_building(xml).expect("should parse HPXML with CFM25 duct leakage");

    // Verify CFM25 is stored in the duct system struct.
    let supply = building
        .zones
        .iter()
        .flat_map(|z| &z.duct_systems)
        .find(|d| d.duct_type == DuctType::Supply)
        .expect("supply duct expected");
    assert_eq!(
        supply.leakage_fraction, None,
        "CFM25 unit must not set leakage_fraction at parse time"
    );
    assert_eq!(
        supply.leakage_cfm25,
        Some(100.0),
        "CFM25 raw value must be stored for deferred conversion"
    );

    // Resolve equipment — exercises the full parse → resolve pipeline.
    // CFM25 conversion to fraction happens inside compute_duct_config,
    // but DSE is skipped for ducts in conditioned space. The key
    // integration assertion is that equipment resolution does not error
    // when CFM25 duct leakage is present (the old bug caused silent
    // zeroing, not a crash, but verifying the full pipeline runs is
    // still a valid integration smoke test).
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("equipment resolution must succeed with CFM25 duct leakage");

    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    // ElectricResistance without duct distribution resolves to Electric Baseboard.
    let furnace = specs
        .iter()
        .find(|s| s.name == "Electric Baseboard")
        .unwrap_or_else(|| panic!("no Electric Baseboard in specs: {names:?}"));
    assert!(
        furnace
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            > 0.0,
        "resolved equipment must have nonzero heating capacity"
    );
}

#[test]
fn refrigerator_in_conditioned_basement_retains_gain_fractions() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">150</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">375</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Appliances>
        <Refrigerator>
          <SystemIdentifier id="Fridge1"/>
          <Location>basement - conditioned</Location>
          <RatedAnnualkWh>650.0</RatedAnnualkWh>
          <PrimaryIndicator>true</PrimaryIndicator>
        </Refrigerator>
      </Appliances>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
    let building = parse_building(xml).expect("HPXML should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed");

    let fridge = specs
        .iter()
        .find(|s| s.name == "Refrigerator")
        .expect("Refrigerator spec must be present");

    // Sensible gain fraction for a refrigerator in a conditioned basement
    // must not be zeroed. Default for Refrigerator is (1.0, 0.0).
    let sensible = fridge
        .parameters
        .get("sensible_gain_fraction")
        .and_then(|v| v.as_f64())
        .expect("sensible_gain_fraction must be present");
    let latent = fridge
        .parameters
        .get("latent_gain_fraction")
        .and_then(|v| v.as_f64())
        .expect("latent_gain_fraction must be present");

    assert!(
        sensible > 0.0,
        "Refrigerator in conditioned basement must have nonzero sensible_gain_fraction, got {sensible}"
    );
    assert!(
        (sensible - 1.0).abs() < f64::EPSILON,
        "Refrigerator default sensible_gain_fraction must be 1.0 in conditioned location, got {sensible}"
    );
    assert!(
        latent == 0.0,
        "Refrigerator default latent_gain_fraction must be 0.0, got {latent}"
    );
}

// ===========================================================================
// HPXML 3.x integration test: full parse → validate → resolve pipeline
// ===========================================================================

#[test]
fn hpxml_v3_parses_resolves_equipment_with_schema_warning() {
    let fixture_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hpxml-v3-minimal.xml");
    let xml = std::fs::read_to_string(&fixture_path).expect("3.x fixture should be readable");

    // Schema validation: 3.x must be accepted with a warning, not rejected.
    let warnings = validate_hpxml_schema(&xml).expect("3.x schema should be accepted");
    assert!(
        warnings.iter().any(|w| w.field == "schemaVersion"),
        "3.x fixture must produce a schemaVersion warning, got: {warnings:?}"
    );

    // Parse → building. Must not panic or error on 3.x element paths.
    let building = parse_building(&xml).expect("3.x fixture should parse");

    // Basic building properties.
    let conditioned = building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .expect("should have a conditioned zone");
    assert!(
        conditioned.floor_area_m2.is_some(),
        "conditioned zone should have floor area"
    );
    assert!(
        (conditioned.floor_area_m2.unwrap() - 200.0).abs() < 1.0,
        "floor area should be 200 m²"
    );
    assert!(
        (building.conditioned_volume_m3 - 500.0).abs() < 1.0,
        "conditioned volume should be 500 m³"
    );
    assert!(
        matches!(
            building.site.site_type,
            Some(hares_input::hpxml::SiteType::Suburban)
        ),
        "site type should be Suburban"
    );
    assert!(
        building.hvac_capacity_w.is_some(),
        "HVAC capacity should be parsed from 3.x fixture"
    );
    assert!(
        building.water_heater_setpoint_c.is_some(),
        "water heater setpoint should be parsed from 3.x fixture"
    );

    // Resolve equipment → heating, cooling, and water heater must all resolve.
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed for 3.x fixture");

    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"Gas Furnace"),
        "3.x fixture should resolve a heating system, got: {names:?}"
    );
    assert!(
        names.contains(&"Air Conditioner"),
        "3.x fixture should resolve a cooling system, got: {names:?}"
    );
    assert!(
        names.contains(&"Electric Resistance Water Heater"),
        "3.x fixture should resolve a water heater, got: {names:?}"
    );
}

// ---------------------------------------------------------------------------
// Pools/HotTubs parsing from OCHRE fixtures
// ---------------------------------------------------------------------------

/// Parse the OCHRE base-misc-usage-multiplier.xml fixture which contains
/// both a <Pools>/<Pool> element and a <HotTubs>/<HotTub> element. Verify
/// that pool pump, pool heater, spa pump, and spa heater specs are created
/// with the correct load values from the HPXML elements.
#[test]
fn pool_and_hot_tub_loads_parsed_from_ochre_fixture() {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("vendors/OCHRE/test/OS-HPXML Sample Files/base-misc-usage-multiplier.xml");
    let mut xml = std::fs::read_to_string(&fixture_path)
        .expect("base-misc-usage-multiplier fixture should be readable");

    // The fixture lacks <Latitude>/<Longitude> which are required for duct DSE
    // calculations in the HVAC resolution path. Inject them into the <Site>
    // element so the full resolve_equipment pipeline can run.
    xml = xml.replace(
        "<StateCode>CO</StateCode>",
        "<StateCode>CO</StateCode><Latitude>39.7</Latitude><Longitude>-105.0</Longitude>",
    );

    let building = parse_building(&xml).expect("fixture should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed for fixture");

    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();

    // Pool pump: 2700 kWh/year from <PoolPumps>/<PoolPump>/<Load>
    let pool_pump = specs
        .iter()
        .find(|s| s.name == "Pool Pump")
        .unwrap_or_else(|| {
            panic!("Pool Pump spec should be created from <Pools>/<Pool>, got: {names:?}")
        });
    assert_eq!(pool_pump.fuel_type, hares_types::FuelType::Electric);
    assert_eq!(
        pool_pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64()),
        Some(2700.0 * 3.6e6)
    );
    // Schedule extension should be parsed
    assert_eq!(
        pool_pump
            .parameters
            .get("usage_multiplier")
            .and_then(|v| v.as_f64()),
        Some(0.9)
    );
    assert!(
        pool_pump
            .parameters
            .contains_key("weekday_schedule_fractions"),
        "pool pump should have weekday schedule fractions from extension"
    );
    assert!(
        pool_pump.parameters.contains_key("month_multipliers"),
        "pool pump should have monthly multipliers from extension"
    );

    // Pool heater: 500 therm/year from <Heater>/<Load>
    // HPXML fixture has <Type>gas fired</Type> but the parser derives fuel
    // type from the load units — therm/year → Gas.
    let pool_heater = specs
        .iter()
        .find(|s| s.name == "Pool Heater")
        .unwrap_or_else(|| {
            panic!(
                "Pool Heater spec should be created from <Pools>/<Pool>/<Heater>, got: {names:?}"
            )
        });
    assert_eq!(pool_heater.fuel_type, hares_types::FuelType::Gas);
    assert_eq!(
        pool_heater
            .parameters
            .get("annual_gas_j")
            .and_then(|v| v.as_f64()),
        Some(500.0 * 105505600.0)
    );
    assert_eq!(
        pool_heater
            .parameters
            .get("usage_multiplier")
            .and_then(|v| v.as_f64()),
        Some(0.9)
    );

    // Spa pump: 1000 kWh/year from <HotTubs>/<HotTub>/<HotTubPumps>/<HotTubPump>/<Load>
    let spa_pump = specs
        .iter()
        .find(|s| s.name == "Spa Pump")
        .unwrap_or_else(|| {
            panic!("Spa Pump spec should be created from <HotTubs>/<HotTub>, got: {names:?}")
        });
    assert_eq!(spa_pump.fuel_type, hares_types::FuelType::Electric);
    assert_eq!(
        spa_pump
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64()),
        Some(1000.0 * 3.6e6)
    );

    // Spa heater: 1300 kWh/year from <HotTubs>/<HotTub>/<Heater>/<Load>
    let spa_heater = specs
        .iter()
        .find(|s| s.name == "Spa Heater")
        .unwrap_or_else(|| {
            panic!(
                "Spa Heater spec should be created from <HotTubs>/<HotTub>/<Heater>, got: {names:?}"
            )
        });
    assert_eq!(spa_heater.fuel_type, hares_types::FuelType::Electric);
    assert_eq!(
        spa_heater
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64()),
        Some(1300.0 * 3.6e6)
    );
}

// ===========================================================================
// HPXML 4.0 + BuildingSync integration test
// ===========================================================================

/// Parse an HPXML 4.0 document that declares a co-existing BuildingSync
/// namespace through the full parse → validate → resolve pipeline.
/// BuildingSync namespaces must not cause rejection at any layer.
#[test]
fn hpxml_v4_building_sync_parses_resolves_without_rejection() {
    let fixture_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/hpxml-v4-buildingsync.xml");
    let xml =
        std::fs::read_to_string(&fixture_path).expect("BuildingSync fixture should be readable");

    // Schema validation: must accept 4.0 + BuildingSync namespace without error.
    let warnings = validate_hpxml_schema(&xml)
        .expect("HPXML 4.0 with BuildingSync namespace must pass schema validation");
    assert!(
        warnings.is_empty() || warnings.iter().all(|w| w.field != "xmlns"),
        "BuildingSync namespace must not produce xmlns errors, got: {warnings:?}"
    );

    // Parse → building.
    let building = parse_building(&xml).expect("HPXML 4.0 + BuildingSync fixture should parse");

    // Verify basic building properties from the fixture.
    let conditioned = building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .expect("should have a conditioned zone");
    assert!(
        conditioned.floor_area_m2.is_some(),
        "conditioned zone should have floor area"
    );
    // 200 m² (explicit units="m2" in the fixture)
    assert!(
        (conditioned.floor_area_m2.unwrap() - 200.0).abs() < 0.05,
        "floor area should be ~200 m², got {:.3}",
        conditioned.floor_area_m2.unwrap()
    );
    assert!(
        building.conditioned_volume_m3 > 0.0,
        "conditioned volume should be parsed"
    );
    assert!(
        matches!(
            building.site.site_type,
            Some(hares_input::hpxml::SiteType::Suburban)
        ),
        "site type should be Suburban"
    );

    // HVAC capacity from <HeatingCapacity>36000.0 (BTU/h) → ~10550 W.
    assert!(
        building.hvac_capacity_w.is_some(),
        "HVAC capacity should be parsed"
    );
    let cap = building.hvac_capacity_w.unwrap();
    assert!(
        (cap - 10_550.56).abs() < 1.0,
        "36000 BTU/h → ~10550 W, got {cap:.2}"
    );

    // Water heater setpoint: 125 °F → ~51.67 °C.
    assert!(
        building.water_heater_setpoint_c.is_some(),
        "water heater setpoint should be parsed"
    );
    let sp = building.water_heater_setpoint_c.unwrap();
    assert!(
        (sp - 51.667).abs() < 0.01,
        "125 °F → ~51.67 °C, got {sp:.3}"
    );

    // Resolve equipment — the full pipeline must succeed.
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed for BuildingSync fixture");

    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"Gas Furnace"),
        "BuildingSync fixture should resolve a heating system, got: {names:?}"
    );
    assert!(
        names.contains(&"Air Conditioner"),
        "BuildingSync fixture should resolve a cooling system, got: {names:?}"
    );
    assert!(
        names.contains(&"Electric Resistance Water Heater"),
        "BuildingSync fixture should resolve a water heater, got: {names:?}"
    );
}

#[test]
fn resstock_2025_1_failing_buildings_parse_and_resolve() {
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/resstock/2025.1");
    let failing = [
        "bldg0352714",
        "bldg0162486",
        "bldg0019694",
        "bldg0527060",
        "bldg0101439",
    ];
    for name in &failing {
        let hpxml_path = base.join(name).join("home.xml");
        if !hpxml_path.exists() {
            eprintln!("  {name}: SKIP (fixture not present)");
            continue;
        }
        let building = match parse_hpxml(&hpxml_path) {
            Ok(b) => b,
            Err(e) => {
                panic!("{name}: HPXML parse failed: {e}");
            }
        };
        let specs = match resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        ) {
            Ok(s) => s,
            Err(e) => {
                panic!("{name}: equipment resolution failed: {e}");
            }
        };
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        eprintln!(
            "  {name}: OK — heating_sp={:?}, cooling_sp={:?}, equipment={names:?}",
            building
                .heating_weekday_setpoints_c
                .as_ref()
                .map(|v| &v[..3.min(v.len())]),
            building
                .cooling_weekday_setpoints_c
                .as_ref()
                .map(|v| &v[..3.min(v.len())]),
        );
    }
}

/// The committed ResStock fixture whose HPWH declares both capacities and a
/// hybrid operating mode maps each onto its true field: the compressor's
/// thermal output, the backup element's electric capacity, and the hybrid
/// control strategy. The file declares `<HeatingCapacity>6273</HeatingCapacity>`
/// and `<BackupHeatingCapacity>15355</BackupHeatingCapacity>` in the
/// HPXML-native Btu/h, so the resolved watts are the converted values.
#[test]
fn resstock_hpwh_capacities_and_operating_mode_map_to_their_fields() {
    let hpxml_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/resstock/2025.1/bldg0019694/home.xml");
    let building = parse_hpxml(&hpxml_path).expect("the fixture parses");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the fixture resolves");
    let hpwh = specs
        .iter()
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("the fixture has a heat pump water heater");
    let cfg: hares_equipment::HeatPumpWaterHeaterConfig = hpwh
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("heat pump water heater config");
    assert!(
        (cfg.compressor_power_w.expect("compressor capacity") - 1838.4348).abs() < 1e-3,
        "compressor capacity: {:?}",
        cfg.compressor_power_w
    );
    assert!(
        (cfg.backup_element_power_w.expect("backup capacity") - 4500.1063).abs() < 1e-3,
        "backup element capacity: {:?}",
        cfg.backup_element_power_w
    );
    assert_eq!(
        cfg.hp_only_mode,
        Some(false),
        "hybrid/auto must resolve to the hybrid control strategy"
    );
}

#[test]
fn gable_roof_without_pitch_not_classified_as_flat() {
    // When <Pitch> is absent for a gable roof with attic gable walls,
    // extract_roof_info() + infer_roof_shape() must NOT classify as Flat.
    let xml = r#"
<HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <LatLong>
            <Latitude>40.0</Latitude>
          </LatLong>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">8000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">600</Area>
            <Azimuth>180</Azimuth>
          </Roof>
        </Roofs>
        <Walls>
          <Wall>
            <SystemIdentifier id="GableS"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>180</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="GableN"/>
            <InteriorAdjacentTo>attic vented</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
            <Azimuth>0</Azimuth>
          </Wall>
          <Wall>
            <SystemIdentifier id="MainWall"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">200</Area>
            <Azimuth>180</Azimuth>
          </Wall>
        </Walls>
        <Floors>
          <Floor>
            <SystemIdentifier id="AtticFloor"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>attic vented</ExteriorAdjacentTo>
            <Area units="ft2">500</Area>
          </Floor>
        </Floors>
        <Attics>
          <Attic>
            <AtticType><Attic><Vented>true</Vented></Attic></AtticType>
          </Attic>
        </Attics>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("HPXML with gable roof should parse");

    // Verify the roof boundary has a non-zero tilt (default or inferred).
    let roof = building
        .boundaries
        .iter()
        .find(|b| b.id == "Roof1")
        .expect("roof expected");
    assert!(
        roof.tilt_deg.unwrap_or(0.0) > 1.0,
        "roof without Pitch should have tilt > 1° (not flat)"
    );

    // Extract roof info and verify shape classification.
    let (roof_info, wall_azimuths) = hares_input::pv_sizing::extract_roof_info(&building);
    let shape = hares_physics::pv_sizing::infer_roof_shape(
        &roof_info,
        Some("single-family detached"),
        Some(40.0),
        &wall_azimuths,
    );
    assert_ne!(
        shape,
        hares_physics::pv_sizing::RoofShape::Flat,
        "gable roof without Pitch must not classify as Flat; got {shape:?}"
    );
}

// ===========================================================================
// Regression: T-0136 — unrecognized fuel type must fail loudly
//
// Before the fix, parse_fuel() silently defaulted unrecognized fuel strings
// to FuelType::Electric. After the fix, an unrecognized FuelType in HPXML
// must produce an error during equipment resolution.
// ===========================================================================

#[test]
fn unrecognized_fuel_type_on_heating_system_returns_error() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>district heating</HeatingSystemFuel>
                <HeatingCapacity>36000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                    <Units>AFUE</Units>
                    <Value>0.80</Value>
                </AnnualHeatingEfficiency>
            </HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse XML structure");
    let result = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    );

    assert!(
        result.is_err(),
        "resolve_equipment must return Err for unrecognized FuelType 'district heating'"
    );
    let err = result.unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("unsupported FuelType"),
        "error message must name the unrecognized fuel, got: {msg}"
    );
}

#[test]
fn unrecognized_fuel_type_on_cooling_system_returns_error() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <CoolingSystem>
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingSystemFuel>solar</CoolingSystemFuel>
                <CoolingCapacity>36000</CoolingCapacity>
                <AnnualCoolingEfficiency>
                    <Units>SEER</Units>
                    <Value>14.0</Value>
                </AnnualCoolingEfficiency>
            </CoolingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse XML structure");
    let result = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    );

    assert!(
        result.is_err(),
        "resolve_equipment must return Err for unrecognized FuelType 'solar'"
    );
    let err = result.unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("unsupported FuelType"),
        "error message must name the unrecognized fuel, got: {msg}"
    );
}

#[test]
fn missing_fuel_on_heating_system_returns_error() {
    let xml = minimal_xml_with_systems(
        r#"<Systems><HVAC>
            <HeatingSystem>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingCapacity>36000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                    <Units>AFUE</Units>
                    <Value>0.80</Value>
                </AnnualHeatingEfficiency>
            </HeatingSystem>
        </HVAC></Systems>"#,
    );
    let building = parse_building(&xml).expect("should parse XML structure");
    let result = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    );
    assert!(
        result.is_err(),
        "resolve_equipment must return Err when HeatingSystemFuel is absent"
    );
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("FuelType is required"),
        "error message must name the missing field, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Water heaters in HPXML locations with no modeled zone (parse level)
// ---------------------------------------------------------------------------

/// Parse a vendored OS-HPXML sample and return the water heater spec's
/// `zone_type` and `zone_id` parameters.
fn wh_zone_params_from_vendored_sample(
    sample: &str,
) -> (Option<String>, Option<serde_json::Value>) {
    let spec = wh_spec_from_vendored_sample(sample, |xml| xml);
    (
        spec.parameters
            .get("zone_type")
            .and_then(|v| v.as_str().map(str::to_string)),
        spec.parameters.get("zone_id").cloned(),
    )
}

/// Parse a vendored OS-HPXML sample, after `edit` rewrites its XML, and
/// return the resolved water heater spec.
fn wh_spec_from_vendored_sample(
    sample: &str,
    edit: impl FnOnce(String) -> String,
) -> hares_input::EquipmentSpec {
    let (spec, _) = resolve_vendored_water_heater(sample, edit)
        .unwrap_or_else(|e| panic!("{sample} equipment should resolve: {e:?}"));
    spec
}

/// Parse a vendored OS-HPXML sample, after `edit` rewrites its XML, and
/// return its water heater spec and the resolution warnings.
fn resolve_vendored_water_heater(
    sample: &str,
    edit: impl FnOnce(String) -> String,
) -> Result<(hares_input::EquipmentSpec, Vec<hares_types::Warning>), hares_input::hpxml::HpxmlError>
{
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    let xml = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("{sample} fixture should be readable: {e}"));
    // The sample lacks <Latitude>/<Longitude>, required for duct DSE in the
    // HVAC resolution path; inject them as the pool test does.
    let xml = edit(xml.replacen(
        "</StateCode>",
        "</StateCode><Latitude>39.7</Latitude><Longitude>-105.0</Longitude>",
        1,
    ));
    let building = parse_building(&xml).unwrap_or_else(|e| panic!("{sample} should parse: {e:?}"));
    let mut warnings = Vec::new();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut warnings,
    )?;
    let spec = specs
        .into_iter()
        .find(|s| s.name.contains("Water Heater") || s.name == "Indirect Tank")
        .unwrap_or_else(|| panic!("{sample} should resolve a water heater"));
    Ok((spec, warnings))
}

/// Remove the water heater's own `<Location>` from an HPXML document.
fn without_water_heater_location(xml: String) -> String {
    let system = xml
        .find("<WaterHeatingSystem>")
        .expect("the sample has a water heater");
    let start = system
        + xml[system..]
            .find("<Location>")
            .expect("the water heater has a location");
    let end = start + xml[start..].find("</Location>").unwrap() + "</Location>".len();
    format!("{}{}", &xml[..start], &xml[end..])
}

/// A water heater with no `<Location>` takes the OS-HPXML v1.12.0 default
/// (defaults.rb `get_water_heater_location`): by IECC zone, the first of
/// its location hierarchy the building has surfaces in. The defaulted
/// location is recorded as a warning naming the unit.
#[test]
fn unlocated_water_heater_takes_the_os_hpxml_default_location() {
    for (sample, climate_zone, expected) in [
        // 4-8: unconditioned basement, conditioned basement, conditioned space.
        (
            "base-foundation-unconditioned-basement.xml",
            None,
            "basement - unconditioned",
        ),
        ("base.xml", None, "basement - conditioned"),
        // 1-3: garage, conditioned space.
        ("base-enclosure-garage.xml", Some("3A"), "garage"),
        ("base-location-miami-fl.xml", None, "conditioned space"),
        // No IECC zone: conditioned basement, unconditioned basement,
        // conditioned space.
        ("base.xml", Some(""), "basement - conditioned"),
    ] {
        let (spec, warnings) = resolve_vendored_water_heater(sample, |xml| {
            let xml = without_water_heater_location(xml);
            match climate_zone {
                None => xml,
                Some("") => {
                    let start = xml.find("<ClimateZone>").unwrap();
                    let end = start + xml[start..].find("</ClimateZone>").unwrap();
                    format!("{}{}", &xml[..start], &xml[end + "</ClimateZone>".len()..])
                }
                Some(zone) => xml.replacen(
                    "<ClimateZone>5B</ClimateZone>",
                    &format!("<ClimateZone>{zone}</ClimateZone>"),
                    1,
                ),
            }
        })
        .unwrap_or_else(|e| panic!("{sample}: an unlocated water heater must resolve: {e:?}"));
        assert_eq!(
            spec.parameters.get("zone_type").and_then(|v| v.as_str()),
            Some(expected),
            "{sample} (IECC {climate_zone:?}): defaulted location"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains(expected) && w.message.contains(&spec.name)),
            "{sample}: the defaulted location must be a warning naming the unit, got {warnings:?}"
        );
    }
}

/// Where a building has both basement kinds the hierarchy order decides:
/// IECC 4-8 picks the unconditioned basement first, no IECC zone picks the
/// conditioned basement first (defaults.rb:6104-6132). `base.xml` has a
/// conditioned basement; moving its rim joist to an unconditioned basement
/// gives it both.
#[test]
fn unlocated_water_heater_follows_the_hierarchy_order_between_basements() {
    let with_both_basements = |xml: String| {
        let xml = without_water_heater_location(xml);
        let rim = xml.find("<RimJoist>").expect("base.xml has a rim joist");
        let tag = "<InteriorAdjacentTo>basement - conditioned</InteriorAdjacentTo>";
        let at = rim
            + xml[rim..]
                .find(tag)
                .expect("the rim joist is in the basement");
        format!(
            "{}<InteriorAdjacentTo>basement - unconditioned</InteriorAdjacentTo>{}",
            &xml[..at],
            &xml[at + tag.len()..]
        )
    };
    for (climate_zone, expected) in [
        ("<ClimateZone>5B</ClimateZone>", "basement - unconditioned"),
        ("", "basement - conditioned"),
    ] {
        let (spec, _) = resolve_vendored_water_heater("base.xml", |xml| {
            with_both_basements(xml).replacen("<ClimateZone>5B</ClimateZone>", climate_zone, 1)
        })
        .unwrap_or_else(|e| panic!("IECC {climate_zone:?}: must resolve: {e:?}"));
        assert_eq!(
            spec.parameters.get("zone_type").and_then(|v| v.as_str()),
            Some(expected),
            "IECC {climate_zone:?}: defaulted location with both basements"
        );
    }
}

/// OS-HPXML fails on an IECC zone outside its table; so does HARES.
#[test]
fn unlocated_water_heater_rejects_an_unknown_iecc_zone() {
    resolve_vendored_water_heater("base.xml", |xml| {
        without_water_heater_location(xml).replacen(
            "<ClimateZone>5B</ClimateZone>",
            "<ClimateZone>9Z</ClimateZone>",
            1,
        )
    })
    .expect_err("an unknown IECC zone must fail the default");
}

/// The HPWH wall share is OCHRE's partition-wall split, which exists only
/// in the living zone; OS-HPXML puts every HPWH gain convectively into the
/// zone air. Parsing makes the value explicit per location: 0.5 for the
/// living space and its synonyms (conditioned space, conditioned), 0.0 for a
/// conditioned attic, garage, basement or any other zone.
#[test]
fn parse_hpwh_wall_heat_fraction_is_explicit_per_location() {
    for (location, expected) in [
        ("living space", 0.5),
        ("conditioned space", 0.5),
        ("conditioned", 0.5),
        ("basement - conditioned", 0.0),
        ("attic - conditioned", 0.0),
        ("garage - conditioned", 0.0),
    ] {
        let spec = wh_spec_from_vendored_sample("base-dhw-tank-heat-pump.xml", |xml| {
            xml.replacen(
                "<WaterHeaterType>heat pump water heater</WaterHeaterType>\n            <Location>living space</Location>",
                &format!(
                    "<WaterHeaterType>heat pump water heater</WaterHeaterType>\n            <Location>{location}</Location>"
                ),
                1,
            )
        });
        let typed: hares_equipment::HeatPumpWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("HPWH spec carries a typed config")
            .typed()
            .expect("HPWH typed config");
        assert_eq!(
            typed.zone_type.as_deref(),
            Some(location),
            "the location edit must reach the parsed water heater"
        );
        assert_eq!(
            typed.wall_heat_fraction,
            Some(expected),
            "{location}: wall_heat_fraction must be explicit"
        );
    }
}

fn assert_wh_parses_to_ambient_location(sample: &str, expected: AmbientLocation) {
    let (zone_type, zone_id) = wh_zone_params_from_vendored_sample(sample);
    // The config serializes an absent zone_id as `null`; the assert accepts
    // an absent key or a null and rejects any real zone number.
    assert!(
        zone_id.is_none() || zone_id == Some(serde_json::Value::Null),
        "{sample}: the water heater must not carry a zone_id, got {zone_id:?}"
    );
    let zone_type = zone_type.unwrap_or_else(|| panic!("{sample}: zone_type must be present"));
    assert_eq!(
        AmbientLocation::from_location(&zone_type),
        Some(expected),
        "{sample}: location '{zone_type}' must classify as {expected:?}"
    );
}

#[test]
fn parse_other_heated_space_wh_carries_ambient_location() {
    assert_wh_parses_to_ambient_location(
        "base-bldgtype-multifamily-adjacent-to-other-heated-space.xml",
        AmbientLocation::OtherHeatedSpace,
    );
}

#[test]
fn parse_multifamily_buffer_space_wh_carries_ambient_location() {
    assert_wh_parses_to_ambient_location(
        "base-bldgtype-multifamily-adjacent-to-multifamily-buffer-space.xml",
        AmbientLocation::OtherMultifamilyBufferSpace,
    );
}

#[test]
fn parse_non_freezing_space_wh_carries_ambient_location() {
    assert_wh_parses_to_ambient_location(
        "base-bldgtype-multifamily-adjacent-to-non-freezing-space.xml",
        AmbientLocation::OtherNonFreezingSpace,
    );
}

#[test]
fn parse_other_housing_unit_wh_carries_ambient_location() {
    assert_wh_parses_to_ambient_location(
        "base-bldgtype-multifamily-adjacent-to-other-housing-unit.xml",
        AmbientLocation::OtherHousingUnit,
    );
}

#[test]
fn parse_other_exterior_wh_carries_ambient_location() {
    assert_wh_parses_to_ambient_location(
        "base-dhw-tank-gas-outside.xml",
        AmbientLocation::OtherExterior,
    );
}

// ===========================================================================
// xsd:boolean parsing at every boolean element
// ===========================================================================

/// Every boolean element the parser reads goes through the one xs:boolean
/// reader: each of the twelve census sites parses `1` as true and `0` as
/// false through its own parse path, so a site that regresses to the old
/// case-insensitive `true`-only test fails here instead of only at the
/// single flue site.
#[test]
fn every_xsd_boolean_site_uses_the_xs_boolean_reader() {
    // (site, value) -> the XML system/enclosure fragment under test.
    let fragment = |site: usize, v: &str| match site {
        0 => format!(
            "<Enclosure><Walls /><extension><HasFlueOrChimneyInConditionedSpace>{v}</HasFlueOrChimneyInConditionedSpace></extension></Enclosure>"
        ),
        1 => format!(
            "<Enclosure><Walls /><Foundations><Foundation><SystemIdentifier id=\"F1\"/><FoundationType><Basement><Conditioned>{v}</Conditioned></Basement></FoundationType><FloorArea units=\"m2\">50</FloorArea></Foundation></Foundations></Enclosure>"
        ),
        2 => format!(
            "<Enclosure><Roofs><Roof><SystemIdentifier id=\"R1\"/><InteriorAdjacentTo>attic</InteriorAdjacentTo><ExteriorAdjacentTo>outside</ExteriorAdjacentTo><Area units=\"m2\">50</Area><RadiantBarrier>{v}</RadiantBarrier></Roof></Roofs></Enclosure>"
        ),
        3 => format!(
            "<Enclosure><Slabs><Slab><SystemIdentifier id=\"S1\"/><InteriorAdjacentTo>basement - unconditioned</InteriorAdjacentTo><ExteriorAdjacentTo>ground</ExteriorAdjacentTo><Area units=\"m2\">50</Area><UnderSlabInsulation><Layer><NominalRValue>10</NominalRValue><InsulationSpansEntireSlab>{v}</InsulationSpansEntireSlab></Layer></UnderSlabInsulation></Slab></Slabs></Enclosure>"
        ),
        4 => format!(
            "<Enclosure><Roofs><Roof><SystemIdentifier id=\"R1\"/><InteriorAdjacentTo>attic</InteriorAdjacentTo><ExteriorAdjacentTo>outside</ExteriorAdjacentTo><Area units=\"m2\">50</Area></Roof></Roofs><Attics><Attic><SystemIdentifier id=\"A1\"/><AttachedToRoof idref=\"R1\"/><AtticType><Attic><Vented>{v}</Vented></Attic></AtticType><FloorArea units=\"m2\">40</FloorArea></Attic></Attics></Enclosure>"
        ),
        5 => format!(
            "<Enclosure><Walls /><Foundations><Foundation><SystemIdentifier id=\"F1\"/><FoundationType><Crawlspace><Vented>{v}</Vented></Crawlspace></FoundationType><FloorArea units=\"m2\">30</FloorArea></Foundation></Foundations></Enclosure>"
        ),
        6 => format!(
            "<Appliances><ClothesDryer><FuelType>electricity</FuelType><Vented>{v}</Vented></ClothesDryer></Appliances>"
        ),
        7 => format!(
            "<Appliances><CookingRange><FuelType>electricity</FuelType><IsInduction>{v}</IsInduction></CookingRange></Appliances>"
        ),
        8 => format!(
            "<Appliances><Refrigerator><PrimaryIndicator>{v}</PrimaryIndicator></Refrigerator></Appliances>"
        ),
        9 => format!(
            "<MechanicalVentilation><VentilationFans><VentilationFan><UsedForWholeBuildingVentilation>{v}</UsedForWholeBuildingVentilation><RatedFlowRate>72</RatedFlowRate><FanPower>30</FanPower></VentilationFan></VentilationFans></MechanicalVentilation>"
        ),
        10 => format!(
            "<MechanicalVentilation><VentilationFans><VentilationFan><UsedForSeasonalCoolingLoadReduction>{v}</UsedForSeasonalCoolingLoadReduction><RatedFlowRate>72</RatedFlowRate><FanPower>30</FanPower></VentilationFan></VentilationFans></MechanicalVentilation>"
        ),
        11 => format!(
            "<WaterHeating><WaterFixture><LowFlow>{v}</LowFlow></WaterFixture><WaterHeatingSystem><WaterHeaterType>storage water heater</WaterHeaterType><FuelType>electricity</FuelType><EnergyFactor>0.95</EnergyFactor><TankVolume>50</TankVolume></WaterHeatingSystem></WaterHeating>"
        ),
        _ => unreachable!(),
    };

    // Enclosure fragments (sites 0-5) supply their own <Enclosure> content
    // and replace the minimal document's empty walls; appliance fragments
    // (sites 6-8) sit directly under BuildingDetails; the mechanical
    // ventilation and water-heating fragments (sites 9-11) are wrapped in
    // <Systems>.
    let doc = |site: usize, v: &str| {
        let body = fragment(site, v);
        if body.starts_with("<Enclosure>") {
            minimal_xml_with_systems("").replace("<Enclosure><Walls /></Enclosure>", &body)
        } else if (6..=8).contains(&site) {
            minimal_xml_with_systems(&body)
        } else {
            minimal_xml_with_systems(&format!("<Systems>{body}</Systems>"))
        }
    };

    let resolve = |xml: &str| -> Vec<hares_input::EquipmentSpec> {
        let building = parse_building(xml).expect("should parse");
        resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment should succeed")
    };

    let site_names = [
        "HasFlueOrChimneyInConditionedSpace",
        "Foundation/Basement/Conditioned",
        "Roof/RadiantBarrier",
        "UnderSlabInsulation InsulationSpansEntireSlab",
        "AtticType/Attic/Vented",
        "FoundationType/Crawlspace/Vented",
        "ClothesDryer/Vented",
        "CookingRange/IsInduction",
        "Refrigerator/PrimaryIndicator",
        "VentilationFan/UsedForWholeBuildingVentilation",
        "VentilationFan/UsedForSeasonalCoolingLoadReduction",
        "WaterFixture/LowFlow",
    ];

    for (site, name) in site_names.iter().enumerate() {
        let specs_true = resolve(&doc(site, "1"));
        let specs_false = resolve(&doc(site, "0"));

        match *name {
            "HasFlueOrChimneyInConditionedSpace" => {
                let building = parse_building(&doc(site, "1")).expect("should parse");
                assert_eq!(
                    building.has_flue_or_chimney,
                    Some(true),
                    "{name}: 1 must read as true"
                );
            }
            "Foundation/Basement/Conditioned" => {
                let b_true = parse_building(&doc(site, "1")).expect("should parse");
                let b_false = parse_building(&doc(site, "0")).expect("should parse");
                assert_eq!(
                    b_true.foundation_name.as_deref(),
                    Some("Finished Basement"),
                    "{name}: 1 must read as conditioned"
                );
                assert_eq!(
                    b_false.foundation_name.as_deref(),
                    Some("Unfinished Basement"),
                    "{name}: 0 must read as unconditioned"
                );
            }
            "Roof/RadiantBarrier" => {
                let read = |xml: &str| {
                    parse_building(xml)
                        .expect("should parse")
                        .boundaries
                        .iter()
                        .find(|b| {
                            b.boundary_type == hares_input::hpxml::building::BoundaryType::Roof
                        })
                        .expect("roof expected")
                        .has_radiant_barrier
                };
                assert!(read(&doc(site, "1")), "{name}: 1 must read as true");
                assert!(!read(&doc(site, "0")), "{name}: 0 must read as false");
            }
            "UnderSlabInsulation InsulationSpansEntireSlab" => {
                let read = |xml: &str| {
                    parse_building(xml)
                        .expect("should parse")
                        .boundaries
                        .iter()
                        .find(|b| {
                            b.boundary_type == hares_input::hpxml::building::BoundaryType::Slab
                        })
                        .expect("slab expected")
                        .insulation_details
                        .clone()
                        .expect("insulation details expected")
                };
                assert!(
                    read(&doc(site, "1")).contains("Whole Slab"),
                    "{name}: 1 must read as spanning the whole slab"
                );
                assert!(
                    read(&doc(site, "0")).contains("Exterior"),
                    "{name}: 0 must read as partial"
                );
            }
            "AtticType/Attic/Vented" | "FoundationType/Crawlspace/Vented" => {
                let read = |xml: &str| {
                    parse_building(xml)
                        .expect("should parse")
                        .zones
                        .iter()
                        .find(|z| matches!(z.kind, SpaceKind::Attic | SpaceKind::Foundation))
                        .expect("zone expected")
                        .vented
                };
                assert!(read(&doc(site, "1")), "{name}: 1 must read as vented");
                assert!(!read(&doc(site, "0")), "{name}: 0 must read as unvented");
            }
            "ClothesDryer/Vented" => {
                // The venting reaches the model through the dryer's split: a
                // vented dryer exhausts 0.85 of its input, leaving 0.135
                // sensible; an unvented one keeps 0.90 sensible.
                let read = |specs: &[hares_input::EquipmentSpec]| {
                    let sensible = specs
                        .iter()
                        .find(|s| s.name == "Clothes Dryer")
                        .expect("clothes dryer spec expected")
                        .parameters
                        .get("sensible_gain_fraction")
                        .and_then(serde_json::Value::as_f64)
                        .expect("sensible_gain_fraction expected");
                    (sensible - 0.135).abs() < 1e-12
                };
                assert!(read(&specs_true), "{name}: 1 must read as vented");
                assert!(!read(&specs_false), "{name}: 0 must read as unvented");
            }
            "CookingRange/IsInduction" => {
                let read = |specs: &[hares_input::EquipmentSpec]| {
                    specs
                        .iter()
                        .find(|s| s.name == "Cooking Range")
                        .expect("cooking range spec expected")
                        .parameters
                        .get("annual_electric_j")
                        .and_then(serde_json::Value::as_f64)
                        .expect("annual energy expected")
                };
                // Induction burners carry a 0.91 burner efficiency factor
                // against 1.0 for a standard range, so the annual kWh differ.
                assert!(
                    read(&specs_true) < read(&specs_false),
                    "{name}: 1 (induction) must use less energy than 0"
                );
            }
            "Refrigerator/PrimaryIndicator" => {
                let read = |specs: &[hares_input::EquipmentSpec]| {
                    specs
                        .iter()
                        .find(|s| s.name == "Refrigerator")
                        .expect("refrigerator spec expected")
                        .instance_name
                        .clone()
                };
                assert_eq!(
                    read(&specs_true),
                    None,
                    "{name}: 1 must read as the primary refrigerator"
                );
                assert_eq!(
                    read(&specs_false).as_deref(),
                    Some("Refrigerator (Secondary)"),
                    "{name}: 0 must read as a secondary refrigerator"
                );
            }
            "VentilationFan/UsedForWholeBuildingVentilation"
            | "VentilationFan/UsedForSeasonalCoolingLoadReduction" => {
                let emits = |specs: &[hares_input::EquipmentSpec]| {
                    specs.iter().any(|s| s.name == "Ventilation Fan")
                };
                assert!(emits(&specs_true), "{name}: 1 must emit the fan spec");
                assert!(!emits(&specs_false), "{name}: 0 must skip the fan spec");
            }
            "WaterFixture/LowFlow" => {
                let read = |specs: &[hares_input::EquipmentSpec]| {
                    specs
                        .iter()
                        .find(|s| s.name.contains("Water Heater"))
                        .expect("water heater spec expected")
                        .parameters
                        .get("avg_water_draw_l_per_day")
                        .and_then(serde_json::Value::as_f64)
                        .expect("draw expected")
                };
                let draw_true = read(&specs_true);
                let draw_false = read(&specs_false);
                // Low-flow fixtures use less hot water per day.
                assert!(
                    draw_true < draw_false,
                    "{name}: 1 (low flow) must draw less water than 0, got {draw_true} vs {draw_false}"
                );
            }
            other => unreachable!("uncovered boolean site: {other}"),
        }
    }
}

fn parse_vendored_sample(sample: &str) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    parse_hpxml(&path).unwrap_or_else(|e| panic!("{sample} should parse: {e:?}"))
}

fn zone_matches_type(zone: &hares_input::hpxml::Zone, zone_type: &ZoneType) -> bool {
    match zone_type {
        ZoneType::Conditioned => zone.kind == SpaceKind::Indoor && zone.is_conditioned(),
        ZoneType::Attic => zone.kind == SpaceKind::Attic,
        ZoneType::Garage => zone.kind == SpaceKind::Garage,
        ZoneType::Foundation => zone.kind == SpaceKind::Foundation,
        _ => false,
    }
}

fn zone_volume_m3(building: &hares_input::Building, zone_type: &ZoneType) -> Option<f64> {
    building
        .zones
        .iter()
        .find(|zone| zone_matches_type(zone, zone_type))
        .unwrap_or_else(|| panic!("no {zone_type:?} zone"))
        .volume_m3
}

/// A foundation or garage zone whose HPXML gives no floor area takes
/// OS-HPXML's volume: the slab area times the tallest foundation wall of
/// the location, or 8 ft for a garage without foundation walls
/// (geometry.rb `calculate_zone_volume`).
#[test]
fn zone_volume_follows_the_os_hpxml_default() {
    use hares_physics::units::{area_ft2_to_m2, length_ft_to_m};
    for (sample, zone_type, slab_ft2, height_ft) in [
        // Unconditioned basement: 1350 ft2 slab, 8 ft walls.
        (
            "base-foundation-unconditioned-basement-assembly-r.xml",
            ZoneType::Foundation,
            1350.0,
            8.0,
        ),
        // Unvented crawlspace: 1350 ft2 slab, 4 ft walls.
        (
            "base-foundation-unvented-crawlspace.xml",
            ZoneType::Foundation,
            1350.0,
            4.0,
        ),
        // Garage: 600 ft2 slab, no foundation walls, 8 ft assumed.
        ("base-enclosure-garage.xml", ZoneType::Garage, 600.0, 8.0),
    ] {
        let building = parse_vendored_sample(sample);
        let volume = zone_volume_m3(&building, &zone_type)
            .unwrap_or_else(|| panic!("{sample}: {zone_type:?} must have a volume"));
        let expected = area_ft2_to_m2(slab_ft2) * length_ft_to_m(height_ft);
        assert!(
            (volume - expected).abs() < 1e-9,
            "{sample}: {zone_type:?} volume {volume} m3, expected {expected} m3"
        );
    }
}

/// A conditioned basement merges into the conditioned space (OS-HPXML
/// geometry.rb `create_or_get_space`, 1704-1716): no Foundation zone, and
/// the conditioned zone's floor area is the full ConditionedFloorArea, the
/// basement's included (OCHRE hpxml.py:253).
#[test]
fn conditioned_basement_merges_into_the_conditioned_zone() {
    for (sample, cfa_ft2) in [
        ("base.xml", 2700.0),
        (
            "base-foundation-conditioned-basement-slab-insulation.xml",
            2700.0,
        ),
        ("base-foundation-conditioned-crawlspace.xml", 1350.0),
    ] {
        let building = parse_vendored_sample(sample);
        assert!(
            building
                .zones
                .iter()
                .all(|zone| zone.kind != SpaceKind::Foundation),
            "{sample}: a conditioned foundation must not build a separate (unheated) \
             Foundation zone",
        );
        assert!(
            building.conditioned_foundation_merged,
            "{sample}: the conditioned foundation must be recorded as merged",
        );
        let conditioned = building
            .zones
            .iter()
            .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
            .unwrap_or_else(|| panic!("{sample}: no conditioned zone"));
        assert_eq!(
            conditioned.floor_area_m2,
            Some(hares_physics::units::area_ft2_to_m2(cfa_ft2)),
            "{sample}: the merged conditioned zone's floor area is the full \
             ConditionedFloorArea"
        );
    }
}

/// A foundation or attic the HPXML declares but no surface touches (a
/// slab-on-grade foundation, a below-apartment attic) is no zone.
#[test]
fn declared_spaces_no_surface_touches_are_no_zones() {
    for (sample, zone_type) in [
        ("base-foundation-slab.xml", ZoneType::Foundation),
        ("base-atticroof-cathedral.xml", ZoneType::Attic),
    ] {
        let building = parse_vendored_sample(sample);
        assert!(
            building
                .zones
                .iter()
                .all(|zone| !zone_matches_type(zone, &zone_type)),
            "{sample}: no surface is adjacent to the {zone_type:?}, got {:?}",
            building.zones
        );
    }
}

/// `xml` with every `<element>...</element>` removed.
fn without_elements(xml: &str, element: &str) -> String {
    let (open, close) = (format!("<{element}>"), format!("</{element}>"));
    let mut out = xml.to_string();
    while let Some(start) = out.find(&open) {
        let end = start + out[start..].find(&close).expect("closed") + close.len();
        out.replace_range(start..end, "");
    }
    out
}

fn parse_edited_sample(sample: &str, edit: impl FnOnce(String) -> String) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files")
        .join(sample);
    let xml = edit(std::fs::read_to_string(&path).expect("sample readable"));
    hares_input::hpxml::parse_hpxml_str(&xml).unwrap_or_else(|e| panic!("{sample}: {e:?}"))
}

/// A crawlspace with no foundation walls is 3 ft high (geometry.rb
/// `calculate_zone_height`), recorded as a warning naming the location.
#[test]
fn crawlspace_without_walls_takes_the_assumed_three_feet() {
    let building = parse_edited_sample("base-foundation-vented-crawlspace.xml", |xml| {
        without_elements(&xml, "FoundationWall")
    });
    let expected =
        hares_physics::units::area_ft2_to_m2(1350.0) * hares_physics::units::length_ft_to_m(3.0);
    let volume = zone_volume_m3(&building, &ZoneType::Foundation).expect("crawlspace volume");
    assert!(
        (volume - expected).abs() < 1e-9,
        "{volume} m3, expected {expected} m3"
    );
    assert!(
        building
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("'crawlspace - vented'") && w.message.contains("3 ft")),
        "the assumed height must be a warning, got {:?}",
        building.parse_warnings
    );
}

/// The zone air temperature capacitance multiplier OS-HPXML v1.12 applies to
/// every zone is `AdvancedResearchFeatures/TemperatureCapacitanceMultiplier`,
/// 7 when absent (hpxml.rb:1051, defaults.rb:219-221).
#[test]
fn temperature_capacitance_multiplier_is_read_and_defaults_to_seven() {
    assert_eq!(
        parse_vendored_sample("base.xml").temperature_capacitance_multiplier,
        7.0
    );
    let given = parse_edited_sample("base.xml", |xml| {
        xml.replacen(
            "</SimulationControl>",
            "<AdvancedResearchFeatures><TemperatureCapacitanceMultiplier>3.5\
             </TemperatureCapacitanceMultiplier></AdvancedResearchFeatures></SimulationControl>",
            1,
        )
    });
    assert_eq!(given.temperature_capacitance_multiplier, 3.5);
}

/// The pre-v1.11 `SimulationControl/TemperatureCapacitanceMultiplier`, which
/// OS-HPXML v1.12 no longer reads, is ignored with a warning naming it.
#[test]
fn legacy_temperature_capacitance_multiplier_is_ignored_with_a_warning() {
    let building = parse_edited_sample(
        "base-simcontrol-temperature-capacitance-multiplier.xml",
        |xml| {
            xml.replace(
                ">7.0</TemperatureCapacitanceMultiplier>",
                ">2.0</TemperatureCapacitanceMultiplier>",
            )
        },
    );
    assert_eq!(building.temperature_capacitance_multiplier, 7.0);
    assert!(
        building.parse_warnings.iter().any(|w| w
            .message
            .contains("SimulationControl/TemperatureCapacitanceMultiplier")),
        "the ignored element must be a warning, got {:?}",
        building.parse_warnings
    );
}

/// A multiplier that is not a positive number is an error.
#[test]
fn non_positive_temperature_capacitance_multiplier_is_an_error() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files/base.xml");
    let xml = std::fs::read_to_string(path)
        .expect("sample readable")
        .replacen(
            "</SimulationControl>",
            "<AdvancedResearchFeatures><TemperatureCapacitanceMultiplier>0\
             </TemperatureCapacitanceMultiplier></AdvancedResearchFeatures></SimulationControl>",
            1,
        );
    let err = hares_input::hpxml::parse_hpxml_str(&xml).expect_err("zero multiplier");
    assert!(
        format!("{err}").contains("TemperatureCapacitanceMultiplier"),
        "{err}"
    );
}

fn attic_volume_and_height_m(building: &hares_input::Building) -> (f64, f64) {
    let attic = building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Attic)
        .expect("attic zone");
    (
        attic.volume_m3.expect("attic volume"),
        attic.height_m.expect("attic height"),
    )
}

fn assert_attic(building: &hares_input::Building, volume_ft3: f64, height_ft: f64) {
    let (volume, height) = attic_volume_and_height_m(building);
    let expected = hares_physics::units::volume_ft3_to_m3(volume_ft3);
    assert!(
        (volume - expected).abs() / expected < 1e-6,
        "{volume} m3, expected {expected} m3"
    );
    let expected_height = hares_physics::units::length_ft_to_m(height_ft);
    assert!(
        (height - expected_height).abs() / expected_height < 1e-6,
        "attic height {height} m, expected {expected_height} m"
    );
}

/// base.xml without its gable wall.
fn base_without_gable() -> hares_input::Building {
    parse_edited_sample("base.xml", |xml| {
        let start = xml
            .find("<Wall>\n            <SystemIdentifier id='Wall2'/>")
            .expect("Wall2");
        let end = start + xml[start..].find("</Wall>").expect("closed") + "</Wall>".len();
        format!("{}{}", &xml[..start], &xml[end..]).replace("<AttachedToWall idref='Wall2'/>", "")
    })
}

/// The two sides of the rectangle with area `area` and perimeter
/// `perimeter`.
fn rectangle_sides(area: f64, perimeter: f64) -> (f64, f64) {
    let half = perimeter / 2.0;
    let root = (half * half - 4.0 * area).sqrt();
    ((half - root) / 2.0, (half + root) / 2.0)
}

/// A gable attic, one whose walls to the outside are its two gable ends,
/// takes its geometric volume: half its footprint times its ridge rise,
/// rise = (span / 2) tan(pitch). base.xml: the 1509.3 ft2 roof at 6:12
/// covers a 1350 ft2 footprint, and 1200 ft2 of conditioned walls 8 ft high
/// give it a 150 ft perimeter, so a 30 x 45 ft rectangle; the 112.5 ft2
/// gable ends are the 30 ft span's triangles. Rise 7.5 ft, 5062.5 ft3.
#[test]
fn a_gable_attic_takes_its_geometric_volume() {
    let slope: f64 = 6.0 / 12.0;
    let footprint_ft2 = 1509.3 / (1.0 + slope * slope).sqrt();
    let (span_ft, _) = rectangle_sides(footprint_ft2, 1200.0 / 8.0);
    assert!((span_ft - 30.0).abs() < 1e-2, "span {span_ft} ft");
    let rise_ft = span_ft / 2.0 * slope;
    let ceiling_from_the_attic_side = parse_edited_sample("base.xml", |xml| {
        let from = "<ExteriorAdjacentTo>attic - unvented</ExteriorAdjacentTo>\n            <InteriorAdjacentTo>living space</InteriorAdjacentTo>\n            <FloorOrCeiling>";
        assert!(xml.contains(from), "base.xml's attic floor");
        xml.replacen(
            from,
            "<ExteriorAdjacentTo>living space</ExteriorAdjacentTo>\n            <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>\n            <FloorOrCeiling>",
            1,
        )
    });
    for building in [
        parse_vendored_sample("base.xml"),
        ceiling_from_the_attic_side,
    ] {
        assert_attic(&building, footprint_ft2 * rise_ft / 2.0, rise_ft);
    }
}

/// The gable walls choose the span but do not size the rise: BEopt's
/// 144.5 ft2 gable ends include the eave overhang, and sqrt(end area x
/// tan(pitch)) would raise its 30 ft span's 7.5 ft ridge to 8.5 ft. Its
/// 1200 ft2 footprint and 1120 ft2 of 8 ft walls make a 30 x 40 ft
/// rectangle; the gable triangles sit on the 30 ft sides: 4500 ft3.
#[test]
fn eaves_in_the_gable_walls_do_not_raise_the_attic() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data/examples/BEopt_example.xml");
    let building = parse_hpxml(&path).expect("BEopt example parses");
    let (span_ft, long_ft) = rectangle_sides(1200.0, 1120.0 / 8.0);
    assert!((span_ft - 30.0).abs() < 1e-9 && (long_ft - 40.0).abs() < 1e-9);
    assert_attic(&building, 1200.0 * 7.5 / 2.0, 7.5);
}

/// An attached unit's single outside gable wall is one gable end, not both:
/// its party-side twin is the attic wall the HPXML also lists, so the ends
/// sit on the party wall's side. base-bldgtype-attached.xml: 979.8 ft2 of
/// conditioned walls 8 ft high (685.9 outside, 293.9 the party wall) and a
/// 1006.2 ft2 roof at 6:12 make a 24.49 x 36.74 ft rectangle of 900 ft2;
/// the 168.7 ft2 wall is the 36.74 ft span's triangle (168.8 ft2), not the
/// 24.49 ft span's 75.0, which the ends of two equal 84.35 ft2 halves would
/// suggest. Rise 9.18 ft, 4133 ft3 (117 m3); the half-area reading gave
/// 78.0 m3 at a 6.12 ft rise. The 2stories and
/// infil-compartmentalization-test variants share the geometry (the same
/// 900 ft2 footprint and 61.24 ft half perimeter).
#[test]
fn an_attached_unit_s_gable_end_is_its_full_outside_wall() {
    let slope: f64 = 6.0 / 12.0;
    let footprint_ft2 = 1006.2 / (1.0 + slope * slope).sqrt();
    let (_, span_ft) = rectangle_sides(footprint_ft2, 979.8 / 8.0);
    assert!((span_ft - 36.74).abs() < 0.01, "span {span_ft} ft");
    let rise_ft = span_ft / 2.0 * slope;
    for sample in [
        "base-bldgtype-attached.xml",
        "base-bldgtype-attached-2stories.xml",
        "base-bldgtype-attached-infil-compartmentalization-test.xml",
    ] {
        let building = parse_vendored_sample(sample);
        assert_attic(&building, footprint_ft2 * rise_ft / 2.0, rise_ft);
    }
}

/// A gable attic whose span the HPXML does not determine is OS-HPXML's
/// square hip, with a warning naming why: an attic that also covers a
/// garage is not bounded by the conditioned walls, and without the number
/// of conditioned floors the area per floor is unknown.
#[test]
fn a_gable_attic_of_unknown_span_is_a_square_hip_with_a_warning() {
    let hip_volume_ft3 = |roof_area_ft2: f64| {
        let slope: f64 = 6.0 / 12.0;
        let footprint_ft2 = roof_area_ft2 / (1.0 + slope * slope).sqrt();
        footprint_ft2 * 0.5 * slope.atan().sin() * footprint_ft2.sqrt() / 3.0
    };
    let base_with = |from: &str, to: &str| {
        let (from, to) = (from.to_string(), to.to_string());
        parse_edited_sample("base.xml", move |xml| {
            assert!(xml.contains(&from), "base.xml holds '{from}'");
            xml.replacen(&from, &to, 1)
        })
    };
    let attic_floor = "<FloorType>\n              <WoodFrame/>\n            </FloorType>\n            <Area>1350.0</Area>";
    let cases = [
        (
            parse_vendored_sample("base-enclosure-garage.xml"),
            2180.2,
            "also lies over 'garage'",
        ),
        (
            base_with(
                "<NumberofConditionedFloors>2.0</NumberofConditionedFloors>",
                "",
            ),
            1509.3,
            "number of conditioned floors is not given",
        ),
        (
            base_with(attic_floor, &attic_floor.replace("1350.0", "1100.0")),
            1509.3,
            "do not match its roof footprint",
        ),
        // A larger lower floor, as under a smaller upper storey or beside a
        // one-storey wing: the walls would bound more than the attic.
        (
            base_with(
                "<ConditionedFloorArea>2700.0</ConditionedFloorArea>",
                "<ConditionedFloorArea>3500.0</ConditionedFloorArea>",
            ),
            1509.3,
            "per floor",
        ),
        (
            base_with(
                "<Area>1200.0</Area>\n            <Siding>wood siding</Siding>",
                "<Area>400.0</Area>\n            <Siding>wood siding</Siding>",
            ),
            1509.3,
            "do not enclose",
        ),
        // 1176 ft2 of 8 ft walls round a 1350 ft2 footprint: a 36 x 37.5 ft
        // rectangle, so near a square that 1 % less wall leaves no rectangle
        // at all. Its gable ends are made the 36 ft span's triangles, so only
        // the conditioning can reject it.
        (
            parse_edited_sample("base.xml", |xml| {
                let walls = "<Area>1200.0</Area>\n            <Siding>wood siding</Siding>";
                let gables = "<Area>225.0</Area>";
                assert!(
                    xml.contains(walls) && xml.contains(gables),
                    "base.xml walls"
                );
                xml.replacen(
                    walls,
                    "<Area>1176.0</Area>\n            <Siding>wood siding</Siding>",
                    1,
                )
                .replacen(gables, "<Area>324.0</Area>", 1)
            }),
            1509.3,
            "near a square",
        ),
        // Gable ends 0.89 times the 30 ft span's triangle: smaller than any
        // gable on that span, so the gable and storey walls disagree on it.
        (
            base_with("<Area>225.0</Area>", "<Area>200.0</Area>"),
            1509.3,
            "times the",
        ),
        // 1264 ft2 of 8 ft walls round the 1350 ft2 footprint: a 25 x 54 ft
        // rectangle. Gable ends of 160 ft2 are 2.05 times the 25 ft span's
        // 78.1 ft2 triangle (and nearer it than the 54 ft side's 364.5 ft2),
        // more than OS-HPXML's deepest 5 ft eaves make on 25 ft, 1.96.
        (
            parse_edited_sample("base.xml", |xml| {
                let walls = "<Area>1200.0</Area>\n            <Siding>wood siding</Siding>";
                assert!(xml.contains(walls) && xml.contains("<Area>225.0</Area>"));
                xml.replacen(
                    walls,
                    "<Area>1264.0</Area>\n            <Siding>wood siding</Siding>",
                    1,
                )
                .replacen("<Area>225.0</Area>", "<Area>320.0</Area>", 1)
            }),
            1509.3,
            "outside 0.98 to 1.96",
        ),
    ];
    for (building, roof_area_ft2, reason) in cases {
        let (volume, _) = attic_volume_and_height_m(&building);
        let expected = hares_physics::units::volume_ft3_to_m3(hip_volume_ft3(roof_area_ft2));
        assert!(
            (volume - expected).abs() / expected < 1e-6,
            "{volume} m3, expected the hip's {expected} m3"
        );
        assert!(
            building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("span cannot be determined")
                    && w.message.contains(reason)),
            "expected a warning naming '{reason}', got {:?}",
            building.parse_warnings
        );
    }
}

/// An attic whose HPXML does not show it is a gable is OS-HPXML's square
/// hip under its roofs: footprint = roof area / sqrt(1 + slope^2), height =
/// 0.5 sin(atan(slope)) sqrt(footprint), volume = footprint x height / 3
/// (geometry.rb:1325-1329, 1373-1393). base.xml without its gable wall has
/// no gable ends; with roofs of two pitches over gable walls the roof shape
/// is unknown, which is a warning.
#[test]
fn an_attic_not_shown_to_be_a_gable_is_a_square_hip() {
    let hip = |building: &hares_input::Building, roof_area_ft2: f64, slope: f64| {
        let footprint_ft2 = roof_area_ft2 / (1.0 + slope * slope).sqrt();
        let height_ft = 0.5 * slope.atan().sin() * footprint_ft2.sqrt();
        assert_attic(building, footprint_ft2 * height_ft / 3.0, height_ft);
    };
    hip(&base_without_gable(), 1509.3, 6.0 / 12.0);

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data/examples/BEopt_example.xml");
    let xml = std::fs::read_to_string(path)
        .expect("BEopt example readable")
        .replacen("<Pitch>6.0</Pitch>", "<Pitch>8.0</Pitch>", 1);
    let two_pitches = hares_input::hpxml::parse_hpxml_str(&xml).expect("parses");
    let slope = (6.0 + 8.0) / 2.0 / 12.0;
    hip(&two_pitches, 2.0 * 670.8204, slope);
    assert!(
        two_pitches
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("gable") && w.message.contains("hip")),
        "the unknown roof shape must be a warning, got {:?}",
        two_pitches.parse_warnings
    );
}

/// The foundation top above grade is the highest foundation wall top
/// (base.xml: 8 ft high, 7 ft below grade, so 1 ft), raised to a given
/// `UnitHeightAboveGrade` (3 ft), or 2 ft for a unit over open air with no
/// slab (base-foundation-ambient.xml); the walls top adds the 8 ft average
/// ceiling per conditioned floor above grade (geometry.rb:835-848,
/// defaults.rb:933-951).
#[test]
fn infiltration_heights_follow_the_foundation_and_the_floors() {
    let raised = parse_edited_sample("base.xml", |xml| {
        xml.replace(
            "<NumberofConditionedFloorsAboveGrade>",
            "<UnitHeightAboveGrade>3.0</UnitHeightAboveGrade>\n          \
             <NumberofConditionedFloorsAboveGrade>",
        )
    });
    for (building, foundation_top_ft) in [
        (parse_vendored_sample("base.xml"), 1.0),
        (raised, 3.0),
        (parse_vendored_sample("base-foundation-ambient.xml"), 2.0),
    ] {
        let foundation_top = foundation_top_m(&building).expect("foundation top");
        let expected_m = hares_physics::units::length_ft_to_m(foundation_top_ft);
        assert!(
            (foundation_top - expected_m).abs() < 1e-9,
            "foundation top {foundation_top} m, expected {expected_m} m"
        );
        let walls_top = walls_top_m(&building).expect("walls top");
        let walls_m = hares_physics::units::length_ft_to_m(foundation_top_ft + 8.0);
        assert!(
            (walls_top - walls_m).abs() < 1e-9,
            "walls top {walls_top} m, expected {walls_m} m"
        );
    }
}

/// The walls top derives from the number of conditioned floors above
/// grade, and the foundation top from each foundation wall's height and
/// depth: an input lacking one fails rather than taking an assumed value.
/// The parser requires the floor count, so a file without it fails there;
/// a foundation wall without its depth fails where the height is needed.
#[test]
fn infiltration_heights_without_their_inputs_error() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendors/OCHRE/test/OS-HPXML Sample Files/base.xml");
    let no_floors = without_elements(
        &std::fs::read_to_string(&path).expect("sample readable"),
        "NumberofConditionedFloorsAboveGrade",
    );
    let err =
        hares_input::hpxml::parse_hpxml_str(&no_floors).expect_err("no floor count must fail");
    assert!(
        format!("{err:?}").contains("NumberofConditionedFloorsAboveGrade"),
        "the error must name the element, got {err:?}"
    );
    let no_depth = parse_edited_sample("base.xml", |xml| without_elements(&xml, "DepthBelowGrade"));
    foundation_top_m(&no_depth).expect_err("no wall depth must fail");
}

/// A conditioned garage has no separate Garage zone, whether expressed via
/// `<Enclosure><Garages><Garage><GarageType><Conditioned>true</Conditioned>`
/// or via wall adjacency (`garage - conditioned`), but its lighting is still a
/// real load. Keep the garage schedule and energy, with the heat assigned
/// explicitly to the conditioned zone the garage merged into.
#[test]
fn conditioned_garage_lighting_is_preserved_in_the_conditioned_zone() {
    let base = minimal_xml_with_systems(
        "<Lighting><LightingGroup>\
         <Location>garage</Location>\
         <LightingType><LightEmittingDiode/></LightingType>\
         <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>\
         </LightingGroup></Lighting>",
    );
    let cases = [
        (
            "declared conditioned garage",
            base.replace(
                "<Enclosure><Walls /></Enclosure>",
                "<Enclosure><Walls /><Garages><Garage>\
                 <GarageType><Conditioned>true</Conditioned></GarageType>\
                 <FloorArea units='m2'>30</FloorArea></Garage></Garages></Enclosure>",
            ),
        ),
        (
            "wall-referenced conditioned garage",
            base.replace(
                "<Enclosure><Walls /></Enclosure>",
                "<Enclosure><Walls><Wall>\
                 <SystemIdentifier id='Wall1'/>\
                 <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\
                 <InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>\
                 <WallType><WoodStud/></WallType>\
                 <Area units='m2'>50.0</Area>\
                 <Insulation><SystemIdentifier id='Wall1Insulation'/>\
                 <AssemblyEffectiveRValue>4.0</AssemblyEffectiveRValue></Insulation>\
                 </Wall></Walls></Enclosure>",
            ),
        ),
    ];

    for (label, xml) in cases {
        let building =
            parse_building(&xml).unwrap_or_else(|e| panic!("{label}: parse failed: {e:?}"));
        assert!(
            !building.models_garage(),
            "{label}: must not build a separate Garage zone"
        );
        assert!(
            building.conditioned_garage_merged,
            "{label}: must record conditioned_garage_merged"
        );
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap_or_else(|e| panic!("{label}: equipment resolution failed: {e:?}"));
        let lighting = specs
            .iter()
            .find(|spec| spec.name == "Garage Lighting")
            .unwrap_or_else(|| panic!("{label}: Garage Lighting must not be dropped"));
        assert_eq!(
            lighting.parameters.get("zone_id").and_then(|v| v.as_u64()),
            Some(1),
            "{label}: garage lighting heat must land in the conditioned zone"
        );
        let annual_j = lighting
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .unwrap_or_else(|| panic!("{label}: garage lighting keeps its annual energy"));
        assert!(
            (annual_j - 60_000_000.0).abs() < 1e-6,
            "{label}: 100 kWh garage base at all-LED adjustment is 60 MJ, got {annual_j}"
        );
    }
}

/// When a dwelling models a separate unconditioned Garage zone alongside a
/// conditioned garage, `Garage Lighting` keeps routing to the Garage zone
/// (without an explicit conditioned `zone_id` override). When a dwelling has
/// neither a separate Garage zone nor a merged conditioned garage,
/// `Garage Lighting` is dropped.
#[test]
fn garage_lighting_routing_respects_unconditioned_and_absent_garages() {
    let base = minimal_xml_with_systems(
        "<Lighting><LightingGroup>\
         <Location>garage</Location>\
         <LightingType><LightEmittingDiode/></LightingType>\
         <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>\
         </LightingGroup></Lighting>",
    );

    // Coexisting conditioned + unconditioned garage: keep default Garage routing.
    let coexisting_xml = base.replace(
        "<Enclosure><Walls /></Enclosure>",
        "<Enclosure><Walls>\
         <Wall><SystemIdentifier id='Wall1'/>\
         <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\
         <InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>\
         <WallType><WoodStud/></WallType><Area units='m2'>40.0</Area></Wall>\
         <Wall><SystemIdentifier id='Wall2'/>\
         <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\
         <InteriorAdjacentTo>garage</InteriorAdjacentTo>\
         <WallType><WoodStud/></WallType><Area units='m2'>40.0</Area></Wall>\
         </Walls></Enclosure>",
    );
    let coexisting = parse_building(&coexisting_xml).expect("coexisting garages parse");
    assert!(coexisting.models_garage());
    assert!(coexisting.conditioned_garage_merged);
    let coexisting_specs = resolve_equipment(
        &coexisting,
        coexisting.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("coexisting garage equipment resolves");
    let lighting = coexisting_specs
        .iter()
        .find(|spec| spec.name == "Garage Lighting")
        .expect("Garage Lighting must survive when an unconditioned Garage zone exists");
    assert!(
        lighting.parameters.get("zone_id").is_none(),
        "coexisting unconditioned garage must keep default Garage-zone routing, got {:?}",
        lighting.parameters.get("zone_id")
    );

    // No garage at all: drop Garage Lighting.
    let no_garage = parse_building(&base).expect("no-garage building parses");
    assert!(!no_garage.models_garage());
    assert!(!no_garage.conditioned_garage_merged);
    let no_garage_specs = resolve_equipment(
        &no_garage,
        no_garage.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("no-garage equipment resolves");
    assert!(
        !no_garage_specs
            .iter()
            .any(|spec| spec.name == "Garage Lighting"),
        "Garage Lighting must be dropped when the building has no garage"
    );
}

/// The vendored conditioned-attic sample declares Attic1 as conditioned and
/// Attic2 as unvented. Attic1 merges into the conditioned space and must not
/// poison Attic2's `Vented` flag through the zone map's first-insertion rule.
#[test]
fn conditioned_attic_declaration_does_not_poison_an_unvented_sibling() {
    let building = parse_vendored_sample("base-atticroof-conditioned.xml");
    let attic = building
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Attic)
        .expect("Attic2 builds the one Attic zone");
    assert!(
        !attic.vented,
        "Attic2's <Vented>false</Vented> must survive Attic1's conditioned declaration"
    );
}

/// A conditioned attic or garage is part of the conditioned space for the
/// infiltration geometry: a floor bounding it to the outside is a thermal
/// boundary floor, so an ambient-foundation unit with no
/// `UnitHeightAboveGrade` takes OS-HPXML's 2 ft default. The same floor
/// labelled an unconditioned attic is no thermal boundary and takes none.
#[test]
fn conditioned_attic_and_garage_floors_are_thermal_boundaries() {
    let two_ft = hares_physics::units::length_ft_to_m(2.0);
    for (label, expected_m) in [
        ("attic - conditioned", two_ft),
        ("Attic - Conditioned", two_ft),
        ("garage - conditioned", two_ft),
        ("Garage - Conditioned", two_ft),
        ("attic - unvented", 0.0),
    ] {
        let building = parse_edited_sample("base-foundation-ambient.xml", |xml| {
            xml.replacen(
                "<InteriorAdjacentTo>living space</InteriorAdjacentTo>\n            \
                 <FloorOrCeiling>floor</FloorOrCeiling>",
                &format!(
                    "<InteriorAdjacentTo>{label}</InteriorAdjacentTo>\n            \
                     <FloorOrCeiling>floor</FloorOrCeiling>"
                ),
                1,
            )
        });
        let top = foundation_top_m(&building).expect("foundation top");
        assert!(
            (top - expected_m).abs() < 1e-9,
            "{label}: foundation top {top} m, expected {expected_m} m"
        );
    }
}

/// An infiltration-height document whose one foundation wall sits at the
/// given HPXML location.
fn infiltration_height_document(foundation_wall_location: &str) -> String {
    format!(
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id='Wall1'/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="m2">100</Area>
          </Wall>
        </Walls>
        <FoundationWalls>
          <FoundationWall>
            <SystemIdentifier id='FoundationWall1'/>
            <InteriorAdjacentTo>{foundation_wall_location}</InteriorAdjacentTo>
            <ExteriorAdjacentTo>ground</ExteriorAdjacentTo>
            <Area units="m2">20</Area>
            <Height units="m">3</Height>
            <DepthBelowGrade units="m">1</DepthBelowGrade>
          </FoundationWall>
        </FoundationWalls>
      </Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#
    )
}

/// The infiltration height treats a foundation wall in a conditioned garage
/// as one in the conditioned space, and one in an unconditioned garage as
/// outside the infiltration volume.
#[test]
fn infiltration_height_treats_a_conditioned_garage_as_conditioned_space() {
    let height = |location: &str| {
        let building = hares_input::hpxml::parse_hpxml_str(&infiltration_height_document(location))
            .unwrap_or_else(|e| panic!("{location}: {e:?}"));
        infiltration_height_estimate_m(&building).expect("infiltration height")
    };
    let conditioned = height("conditioned space");
    assert!(
        (height("garage - conditioned") - conditioned).abs() < 1e-12,
        "a conditioned garage foundation wall must count as conditioned space"
    );
    assert!(
        height("garage - unconditioned") < conditioned,
        "an unconditioned garage foundation wall is not in the infiltration volume"
    );
}

/// When an unvented sibling attic (`Attic2`) lies inside the infiltration
/// volume, `infiltration_height_estimate_m` adds the attic roof height over
/// `ZoneType::Attic` roofs. Labelling `Roof1` as `attic - conditioned` keeps
/// it in the conditioned space (matching `conditioned space`, so only `Roof2`
/// contributes), whereas labelling `Roof1` as `attic - unvented` pools both
/// roofs and strictly raises the estimated infiltration height. Conversely,
/// when only the conditioned attic (`Attic1`) is marked
/// `<WithinInfiltrationVolume>true</WithinInfiltrationVolume>`, no attic
/// height term is added at all.
#[test]
fn conditioned_attic_roof_does_not_inflate_infiltration_attic_height() {
    let sample = "base-atticroof-conditioned.xml";
    let roof = "<InteriorAdjacentTo>living space</InteriorAdjacentTo>";

    // Arm 1: Attic2 is inside the infiltration volume, so the attic roof
    // height term is active. Roof1 labelled `attic - conditioned` must not
    // join `ZoneType::Attic` roofs and inflate that term.
    let with_active_attic_and_roof_label = |label: &str| {
        parse_edited_sample(sample, |xml| {
            xml.replacen(
                "<WithinInfiltrationVolume>false</WithinInfiltrationVolume>",
                "<WithinInfiltrationVolume>true</WithinInfiltrationVolume>",
                1,
            )
            .replacen(
                roof,
                &format!("<InteriorAdjacentTo>{label}</InteriorAdjacentTo>"),
                1,
            )
        })
    };
    let conditioned_height =
        infiltration_height_estimate_m(&with_active_attic_and_roof_label("attic - conditioned"))
            .expect("conditioned attic infiltration height");
    let canonical_height =
        infiltration_height_estimate_m(&with_active_attic_and_roof_label("conditioned space"))
            .expect("canonical infiltration height");
    let unvented_height =
        infiltration_height_estimate_m(&with_active_attic_and_roof_label("attic - unvented"))
            .expect("unvented attic infiltration height");

    assert!(
        (conditioned_height - canonical_height).abs() < 1e-12,
        "attic - conditioned ({conditioned_height} m) must match conditioned space ({canonical_height} m)"
    );
    assert!(
        unvented_height > conditioned_height + 0.5,
        "pooling Roof1 into ZoneType::Attic must strictly increase the attic height term: \
         unvented={unvented_height} m vs conditioned={conditioned_height} m"
    );

    // Arm 2: With Attic2 excluded from the infiltration volume and Attic1
    // (conditioned) explicitly marked WithinInfiltrationVolume=true, no attic
    // height term is added (strictly below the active-unvented-attic height).
    let conditioned_only = parse_edited_sample(sample, |xml| {
        xml.replacen(
            "<AttachedToRoof idref='Roof1'/>",
            "<AttachedToRoof idref='Roof1'/>\n            \
             <WithinInfiltrationVolume>true</WithinInfiltrationVolume>",
            1,
        )
        .replacen(
            roof,
            "<InteriorAdjacentTo>attic - conditioned</InteriorAdjacentTo>",
            1,
        )
    });
    let conditioned_only_height =
        infiltration_height_estimate_m(&conditioned_only).expect("conditioned-only height");
    let expected_no_attic = conditioned_only.ceiling_height_m * 2.0
        + hares_physics::units::length_ft_to_m(0.5 + 1.0 + 9.0 / 12.0);
    assert!(
        (conditioned_only_height - expected_no_attic).abs() < 1e-12,
        "conditioned-only attic must add no attic height term: got {conditioned_only_height} m, \
         expected {expected_no_attic} m"
    );
    assert!(
        conditioned_height > conditioned_only_height + 0.5,
        "enabling Attic2 within infiltration volume must add a strictly positive attic height term"
    );
}

/// The exterior share of a unit-total leakage measurement: a given `Aext`;
/// for an attached unit without one, OS-HPXML's compartmentalization split
/// (test_defaults.rb `test_infiltration_compartmentalization_test_adjustment`
/// pins 0.840, and 0.817 with the unvented attic inside the infiltration
/// volume); 1 for a unit-exterior measurement.
#[test]
fn exterior_leakage_share_follows_os_hpxml() {
    let sample = "base-bldgtype-attached-infil-compartmentalization-test.xml";
    let with_aext = parse_edited_sample(sample, |xml| {
        xml.replace(
            "<InfiltrationVolume>14400.0</InfiltrationVolume>",
            "<InfiltrationVolume>14400.0</InfiltrationVolume>\n            \
             <extension><Aext>0.5</Aext></extension>",
        )
    });
    let attic_within = parse_edited_sample(sample, |xml| {
        xml.replace(
            "<WithinInfiltrationVolume>false</WithinInfiltrationVolume>",
            "<WithinInfiltrationVolume>true</WithinInfiltrationVolume>",
        )
    });
    for (building, expected) in [
        (parse_vendored_sample(sample), 0.84014),
        (attic_within, 0.81739),
        (with_aext, 0.5),
        (parse_vendored_sample("base-bldgtype-attached.xml"), 1.0),
        (parse_vendored_sample("base.xml"), 1.0),
    ] {
        let share = exterior_leakage_fraction(&building).expect("exterior share");
        assert!(
            (share - expected).abs() < 1e-12,
            "exterior leakage share {share}, expected {expected}"
        );
    }
}

/// Conditioned attic and garage surface labels take part in the
/// compartmentalization boundary exactly as the canonical conditioned-space
/// label does, rather than falling outside the infiltration volume.
#[test]
fn conditioned_surface_labels_preserve_compartmentalization() {
    let sample = "base-bldgtype-attached-infil-compartmentalization-test.xml";
    let share = |from: &str, to: &str, conditioned_attic: bool| {
        let building = parse_edited_sample(sample, |xml| {
            let xml = xml.replace(
                &format!("<InteriorAdjacentTo>{from}</InteriorAdjacentTo>"),
                &format!("<InteriorAdjacentTo>{to}</InteriorAdjacentTo>"),
            );
            let xml = xml.replace(
                &format!("<ExteriorAdjacentTo>{from}</ExteriorAdjacentTo>"),
                &format!("<ExteriorAdjacentTo>{to}</ExteriorAdjacentTo>"),
            );
            if conditioned_attic {
                xml.replace(
                    &format!("<DuctLocation>{from}</DuctLocation>"),
                    &format!("<DuctLocation>{to}</DuctLocation>"),
                )
                .replacen(
                    "<Vented>false</Vented>",
                    "<Conditioned>true</Conditioned>",
                    1,
                )
            } else {
                xml
            }
        });
        exterior_leakage_fraction(&building).expect("exterior leakage share")
    };
    for (from, to, conditioned_attic) in [
        ("attic - unvented", "attic - conditioned", true),
        ("living space", "garage - conditioned", false),
    ] {
        assert_eq!(
            share(from, to, conditioned_attic),
            share(from, "conditioned space", conditioned_attic),
            "{to} must match the canonical conditioned-space boundary"
        );
    }
}

/// OS-HPXML's default ConditionedBuildingVolume where its own tests pin it
/// (test_defaults.rb `test_infiltration_height_and_volume` and
/// `test_building_construction`): a cathedral ceiling raises the 8 ft
/// average ceiling under the roof (25300 ft3), a conditioned attic adds its
/// roof height (30816 ft3), a conditioned crawlspace adds its volume
/// (16200 ft3).
#[test]
fn default_conditioned_volume_matches_the_os_hpxml_tests() {
    for (sample, drop_average_ceiling, expected_ft3) in [
        ("base-atticroof-cathedral.xml", true, 25300.0),
        ("base-atticroof-conditioned.xml", true, 30816.0),
        ("base-foundation-conditioned-crawlspace.xml", false, 16200.0),
    ] {
        let building = parse_edited_sample(sample, |xml| {
            let xml = without_elements(&xml, "ConditionedBuildingVolume");
            if drop_average_ceiling {
                without_elements(&xml, "AverageCeilingHeight")
            } else {
                xml
            }
        });
        let volume_ft3 = hares_physics::units::volume_m3_to_ft3(building.conditioned_volume_m3);
        assert!(
            (volume_ft3 - expected_ft3).abs() / expected_ft3 < 1e-4,
            "{sample}: {volume_ft3} ft3, OS-HPXML {expected_ft3} ft3"
        );
    }
}

/// A vented crawlspace or attic with no VentilationRate takes OS-HPXML's
/// default SLA, 1/150 and 1/300 to six places (defaults.rb
/// `get_vented_crawl_sla`, `get_vented_attic_sla`), as a warning.
#[test]
fn vented_spaces_without_a_rate_take_the_os_hpxml_sla() {
    for (sample, zone_type, expected) in [
        (
            "base-foundation-vented-crawlspace.xml",
            ZoneType::Foundation,
            0.006667,
        ),
        ("base-atticroof-vented.xml", ZoneType::Attic, 0.003333),
    ] {
        let building = parse_edited_sample(sample, |xml| without_elements(&xml, "VentilationRate"));
        let zone = building
            .zones
            .iter()
            .find(|z| zone_matches_type(z, &zone_type))
            .expect("vented space");
        assert_eq!(zone.ventilation_sla, Some(expected), "{sample}");
        assert!(
            building
                .parse_warnings
                .iter()
                .any(|w| w.message.contains("VentilationRate")),
            "{sample}: the default must be a warning, got {:?}",
            building.parse_warnings
        );
    }
}

/// A roof over conditioned space with no Pitch cannot raise the default
/// ceiling; the volume falls to the flat 8 ft ceiling and the missing Pitch
/// is a warning naming the roof.
#[test]
fn default_ceiling_without_a_roof_pitch_is_a_warning() {
    let building = parse_edited_sample("base-atticroof-cathedral.xml", |xml| {
        let xml = without_elements(&xml, "ConditionedBuildingVolume");
        let xml = without_elements(&xml, "AverageCeilingHeight");
        without_elements(&xml, "Pitch")
    });
    let volume_ft3 = hares_physics::units::volume_m3_to_ft3(building.conditioned_volume_m3);
    assert!((volume_ft3 - 2700.0 * 8.0).abs() < 1e-3, "{volume_ft3} ft3");
    assert!(
        building
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("Roof1") && w.message.contains("no Pitch")),
        "the missing Pitch must be a warning, got {:?}",
        building.parse_warnings
    );
}

/// A file with no ConditionedBuildingVolume takes OS-HPXML's default, the
/// conditioned floor area times an 8 ft average ceiling (defaults.rb
/// `apply_building_construction`), recorded as a warning.
#[test]
fn missing_conditioned_volume_takes_the_os_hpxml_default() {
    let building = parse_vendored_sample("base-misc-defaults.xml");
    let expected = hares_physics::units::volume_ft3_to_m3(2700.0 * 8.0);
    let volume = building.conditioned_volume_m3;
    assert!(
        (volume - expected).abs() < 1e-6,
        "conditioned volume {volume} m3, expected {expected} m3"
    );
    assert!(
        building
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("ConditionedBuildingVolume")),
        "the default must be a warning, got {:?}",
        building.parse_warnings
    );
    // Ducts1 and Ducts2 declare no DuctLocation and no legacy Location. Each
    // is excluded with one warning in document order, and no zone is
    // fabricated to host it.
    let omitted: Vec<&str> = building
        .parse_warnings
        .iter()
        .filter(|w| w.message.starts_with("duct '"))
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(
        omitted.len(),
        2,
        "one omitted-location warning per duct: {omitted:?}"
    );
    assert!(omitted[0].contains("Ducts1") && omitted[0].contains("omits DuctLocation"));
    assert!(omitted[1].contains("Ducts2") && omitted[1].contains("omits DuctLocation"));
    assert!(
        building
            .zones
            .iter()
            .all(|zone| zone.duct_systems.is_empty()),
        "an omitted location must not fabricate a zone"
    );
}

/// A constant setpoint with a daily setback or setup takes it for
/// `TotalSetbackHoursperWeek / 7` hours from the start hour, every day
/// (OS-HPXML hvac.rb `get_hvac_setpoints`): 66 °F heating 23:00-06:00 and
/// 80 °F cooling 09:00-15:00 in base-hvac-setpoints-daily-setbacks.xml.
#[test]
fn constant_setpoints_carry_their_daily_setback() {
    let building = parse_vendored_sample("base-hvac-setpoints-daily-setbacks.xml");
    let f = hares_physics::units::temperature_f_to_c;
    let mut heating = [f(68.0); 24];
    for hour in [23, 0, 1, 2, 3, 4, 5] {
        heating[hour] = f(66.0);
    }
    let mut cooling = [f(78.0); 24];
    cooling[9..15].fill(f(80.0));
    for (label, setpoints, expected) in [
        (
            "heating weekday",
            &building.heating_weekday_setpoints_c,
            heating,
        ),
        (
            "heating weekend",
            &building.heating_weekend_setpoints_c,
            heating,
        ),
        (
            "cooling weekday",
            &building.cooling_weekday_setpoints_c,
            cooling,
        ),
        (
            "cooling weekend",
            &building.cooling_weekend_setpoints_c,
            cooling,
        ),
    ] {
        assert_eq!(
            setpoints.as_deref(),
            Some(&expected[..]),
            "{label} setpoints"
        );
    }
}

/// A setback with no weekly hours is an incomplete control, not a flat
/// setpoint.
#[test]
fn setback_without_hours_is_an_error() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../vendors/OCHRE/test/OS-HPXML Sample Files/base-hvac-setpoints-daily-setbacks.xml",
    );
    let xml = std::fs::read_to_string(path)
        .expect("sample readable")
        .replace(
            "<TotalSetbackHoursperWeekHeating>49</TotalSetbackHoursperWeekHeating>",
            "",
        );
    let err = hares_input::hpxml::parse_hpxml_str(&xml).expect_err("missing hours must fail");
    assert!(
        err.to_string().contains("TotalSetbackHoursperWeekHeating"),
        "got: {err}"
    );
}

/// The old synthetic extension element is refused: the synthetic path
/// writes `active_power_w` (SI); a document carrying the old kW spelling
/// fails the parse naming the element and `active_power_w`.
#[test]
fn hpxml_active_power_kw_extension_is_rejected() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <XMLTransactionalData>
    <XMLDocumentID>test</XMLDocumentID>
  </XMLTransactionalData>
  <Building>
    <BuildingID>test</BuildingID>
    <ProjectStatus><EventType>proposed workscope</EventType></ProjectStatus>
    <BuildingDetails>
      <BuildingSummary>
        <BuildingConstruction>
          <ResidentialFacilityType>single-family attached</ResidentialFacilityType>
          <NumberofConditionedFloors>1</NumberofConditionedFloors>
          <NumberofConditionedBedrooms>3</NumberofConditionedBedrooms>
          <ConditionedBuildingVolume>12000</ConditionedBuildingVolume>
        </BuildingConstruction>
      </BuildingSummary>
      <Appliances>
        <CookingRange>
          <SystemIdentifier id="range1"/>
          <Extension>
            <active_power_kw>1.5</active_power_kw>
          </Extension>
        </CookingRange>
      </Appliances>
    </BuildingDetails>
  </Building>
</HPXML>"#;
    let err =
        hares_input::hpxml::parse_hpxml_str(xml).expect_err("the old element fails the parse");
    assert!(
        err.to_string().contains("active_power_kw") && err.to_string().contains("active_power_w"),
        "the error must name the element and its replacement, got: {err}"
    );
}

// ===========================================================================
// 10. Foundation warnings surface as structured parse warnings
// ===========================================================================

#[test]
fn missing_foundations_group_is_a_structured_warning() {
    // `minimal_xml_with_systems` carries `<Enclosure><Walls /></Enclosure>`
    // and no `<Foundations>` or `<Slabs>` group, so the parser takes the
    // slab-on-grade default and reports it as a structured warning the
    // dwelling's warning log carries.
    let xml = minimal_xml_with_systems("");
    let building = parse_building(&xml).expect("parse");
    let warning = building
        .parse_warnings
        .iter()
        .find(|w| w.message.contains("no <Foundations> group"))
        .expect("the missing-<Foundations> warning must be a structured parse warning");
    assert_eq!(warning.source.as_ref(), "hpxml");
}

// ===========================================================================
// HPXML DuctLocation routing through real fixtures
// ===========================================================================

fn parse_ochre_sample(sample: &str) -> hares_input::Building {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples")
        .join(sample);
    parse_hpxml(&path).unwrap_or_else(|e| panic!("{sample} should parse: {e:?}"))
}

/// The resolved heating and cooling duct leakage fractions a fixture's
/// unconditioned ducts carry through the real parse-to-resolve path, with the
/// resolved equipment capacities that set the fan flows.
struct DuctLeakage {
    heating_supply: Option<f64>,
    heating_return: Option<f64>,
    heating_capacity_w: f64,
    cooling_supply: Option<f64>,
    cooling_return: Option<f64>,
    cooling_capacity_w: f64,
}

fn resolve_duct_leakage(building: &hares_input::Building) -> DuctLeakage {
    use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
    use hares_equipment::hvac::heating_config::GasFurnaceConfig;

    let specs = resolve_equipment(
        building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the building must resolve");
    let furnace = specs
        .iter()
        .find(|spec| spec.name == "Gas Furnace")
        .expect("the building must resolve a gas furnace");
    let furnace_cfg: GasFurnaceConfig = furnace
        .typed_config
        .as_ref()
        .expect("the gas furnace must carry a typed config")
        .typed()
        .expect("the gas furnace typed config must deserialize");
    let ac = specs
        .iter()
        .find(|spec| spec.name == "Air Conditioner")
        .expect("the building must resolve a central AC");
    let ac_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("the central AC must carry a typed config")
        .typed()
        .expect("the central AC typed config must deserialize");

    DuctLeakage {
        heating_supply: furnace_cfg.ducts.duct_supply_leakage_frac,
        heating_return: furnace_cfg.ducts.duct_return_leakage_frac,
        heating_capacity_w: furnace
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("the gas furnace must carry a resolved heating capacity"),
        cooling_supply: ac_cfg.duct.duct_supply_leakage_frac,
        cooling_return: ac_cfg.duct.duct_return_leakage_frac,
        cooling_capacity_w: ac
            .parameters
            .get("cooling_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("the central AC must carry a resolved cooling capacity"),
    }
}

/// The fan flow the ASHRAE 152 DSE path derives from a capacity at the given
/// nominal airflow (350 CFM/ton heating, 400 CFM/ton cooling).
fn fan_flow_cfm(capacity_w: f64, cfm_per_ton: f64) -> f64 {
    use hares_physics::constants::{CFM_TO_M3_S, W_PER_TON};
    capacity_w * (cfm_per_ton * CFM_TO_M3_S / W_PER_TON) / CFM_TO_M3_S
}

/// A copy of the building with every `CFM25` duct measurement replaced by the
/// equivalent dimensionless fraction for `fan_flow_cfm`, leaving the duct
/// geometry and routing untouched.
fn cfm25_as_direct_fraction(
    building: &hares_input::Building,
    fan_flow_cfm: f64,
) -> hares_input::Building {
    let mut equivalent = building.clone();
    for zone in &mut equivalent.zones {
        for duct in &mut zone.duct_systems {
            if let Some(cfm25) = duct.leakage_cfm25.take() {
                duct.leakage_fraction = Some(cfm25 / fan_flow_cfm);
            }
        }
    }
    equivalent
}

/// `living space` is HPXML's standard label for ducts in the conditioned
/// space. They attach to the conditioned zone with no duct warning, so they
/// are not routed to a fabricated zone and silently dropped.
#[test]
fn multifamily_living_space_ducts_attach_to_the_conditioned_zone() {
    let building = parse_ochre_sample("base-bldgtype-multifamily.xml");
    let conditioned = building
        .zones
        .iter()
        .find(|zone| zone.kind == SpaceKind::Indoor && zone.is_conditioned())
        .expect("conditioned zone");
    assert_eq!(conditioned.duct_systems.len(), 2, "Ducts1 and Ducts2");
    assert!(
        conditioned
            .duct_systems
            .iter()
            .all(|duct| duct.location == DuctLocation::InsideConditionedSpace),
        "living-space ducts must be inside conditioned space"
    );
    assert!(
        !building
            .parse_warnings
            .iter()
            .any(|w| w.message.starts_with("duct '")),
        "a conditioned-space duct needs no warning, got {:?}",
        building.parse_warnings
    );
}

/// `under slab` is a valid HPXML location with no modeled thermal zone: the
/// parser warns once per duct in document order and fabricates no zone.
#[test]
fn dehumidifier_under_slab_ducts_warn_in_document_order() {
    let building = parse_ochre_sample("base-appliances-dehumidifier.xml");
    assert!(
        building
            .zones
            .iter()
            .all(|zone| zone.duct_systems.is_empty()),
        "no zone may host an under-slab duct"
    );
    let warnings: Vec<&str> = building
        .parse_warnings
        .iter()
        .filter(|w| w.message.starts_with("duct '"))
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(warnings.len(), 2, "one warning per duct: {warnings:?}");
    assert!(
        warnings[0].contains("Ducts1") && warnings[0].contains("under slab"),
        "first warning: {}",
        warnings[0]
    );
    assert!(
        warnings[1].contains("Ducts2") && warnings[1].contains("under slab"),
        "second warning: {}",
        warnings[1]
    );
    assert!(
        building
            .parse_warnings
            .iter()
            .filter(|w| w.message.starts_with("duct '"))
            .all(|w| w.source.as_ref() == "hpxml"),
        "duct warnings must name the hpxml producer"
    );
}

/// A conditioned-space or nonthermal duct fixture resolves with no fabricated
/// duct zone: `duct_zone_id` is absent from both ducted HVAC equipment specs.
#[test]
fn conditioned_and_nonthermal_duct_fixtures_resolve_with_no_duct_zone() {
    for sample in [
        "base-bldgtype-multifamily.xml",
        "base-appliances-dehumidifier.xml",
    ] {
        let building = parse_ochre_sample(sample);
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap_or_else(|e| panic!("{sample} must resolve: {e:?}"));
        for equipment in ["Gas Furnace", "Air Conditioner"] {
            let spec = specs
                .iter()
                .find(|spec| spec.name == equipment)
                .unwrap_or_else(|| panic!("{sample}: {equipment} must resolve"));
            assert!(
                !spec.parameters.contains_key("duct_zone_id"),
                "{sample}: {equipment} must not carry a fabricated duct zone"
            );
        }
    }
}

/// The unconditioned-basement fixture's ducts deposit their ASHRAE 152 DSE
/// losses into the foundation zone, never the conditioned zone.
#[test]
fn unconditioned_basement_ducts_resolve_to_the_foundation_dse_zone() {
    use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
    use hares_equipment::hvac::heating_config::GasFurnaceConfig;

    // The fixture declares no site coordinates; the DSE needs them.
    let building = parse_edited_sample("base-foundation-unconditioned-basement.xml", |xml| {
        xml.replacen(
            "<SiteType>suburban</SiteType>",
            "<SiteType>suburban</SiteType><Latitude>40.0</Latitude>\
             <Longitude>-105.0</Longitude>",
            1,
        )
    });
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the unconditioned-basement fixture must resolve");

    // Zones sort conditioned, attic, foundation, so the foundation is zone 3.
    let furnace = specs
        .iter()
        .find(|spec| spec.name == "Gas Furnace")
        .expect("the fixture's gas furnace must resolve");
    let furnace_cfg: GasFurnaceConfig = furnace
        .typed_config
        .as_ref()
        .expect("the gas furnace must carry a typed config")
        .typed()
        .expect("the gas furnace typed config must deserialize");
    assert_eq!(
        furnace_cfg.ducts.duct_zone_id,
        Some(3),
        "conditioned=1, attic=2, foundation=3"
    );
    assert_eq!(
        furnace
            .parameters
            .get("duct_zone_type")
            .and_then(|v| v.as_str()),
        Some("basement_ins_ceiling")
    );
    assert!(
        furnace_cfg.ducts.dse_heat.is_none(),
        "HPXML resolves duct geometry rather than a precomputed static DSE"
    );
    assert!(
        furnace_cfg.ducts.duct_zone_type.as_deref() == Some("basement_ins_ceiling"),
        "the furnace carries the resolved basement duct zone type"
    );
    assert!(
        furnace_cfg.ducts.duct_supply_area_m2.is_some()
            && furnace_cfg.ducts.duct_return_area_m2.is_some(),
        "the furnace carries the resolved duct areas"
    );

    let ac = specs
        .iter()
        .find(|spec| spec.name == "Air Conditioner")
        .expect("the fixture's central AC must resolve");
    let ac_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("the central AC must carry a typed config")
        .typed()
        .expect("the central AC typed config must deserialize");
    assert_eq!(ac_cfg.duct.duct_zone_id, Some(3));
    assert_eq!(
        ac.parameters.get("duct_zone_type").and_then(|v| v.as_str()),
        Some("basement_ins_ceiling")
    );
    assert!(
        ac_cfg.duct.dse_cool.is_none(),
        "HPXML resolves duct geometry rather than a precomputed static DSE"
    );
    assert!(
        ac_cfg.duct.duct_zone_type.as_deref() == Some("basement_ins_ceiling"),
        "the central AC carries the resolved basement duct zone type"
    );
}

/// The unconditioned attic ducts in `base-pv-battery` declare their leakage as
/// `CFM25` (75 supply / 25 return). The real parse-to-resolve path must convert
/// each axis's CFM25 against its fan flow and match the equivalent direct
/// fraction.
#[test]
fn cfm25_unconditioned_ducts_match_the_equivalent_direct_fraction_leakage() {
    let building = parse_ochre_sample("base-pv-battery.xml");
    for (duct_type, expected_cfm25) in [(DuctType::Supply, 75.0), (DuctType::Return, 25.0)] {
        let actual = building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .find(|duct| duct.duct_type == duct_type)
            .and_then(|duct| duct.leakage_cfm25);
        assert_eq!(
            actual,
            Some(expected_cfm25),
            "the real fixture must preserve its {duct_type:?} CFM25 measurement"
        );
    }
    let cfm25_leakage = resolve_duct_leakage(&building);
    for (label, value) in [
        ("heating supply", cfm25_leakage.heating_supply),
        ("heating return", cfm25_leakage.heating_return),
        ("cooling supply", cfm25_leakage.cooling_supply),
        ("cooling return", cfm25_leakage.cooling_return),
    ] {
        let fraction = value.unwrap_or_else(|| panic!("{label}: CFM25 resolves to a fraction"));
        assert!(
            fraction.is_finite() && (0.0..1.0).contains(&fraction),
            "{label}: CFM25 must resolve to a real fraction, got {fraction}"
        );
    }

    // Heating and cooling use different fan flows (350 vs 400 CFM/ton), so the
    // equivalent direct fraction differs per axis.
    let heating_equivalent = cfm25_as_direct_fraction(
        &building,
        fan_flow_cfm(cfm25_leakage.heating_capacity_w, 350.0),
    );
    let cooling_equivalent = cfm25_as_direct_fraction(
        &building,
        fan_flow_cfm(cfm25_leakage.cooling_capacity_w, 400.0),
    );

    let heating_direct = resolve_duct_leakage(&heating_equivalent);
    let cooling_direct = resolve_duct_leakage(&cooling_equivalent);
    for (label, cfm25_value, direct_value) in [
        (
            "heating supply",
            cfm25_leakage.heating_supply,
            heating_direct.heating_supply,
        ),
        (
            "heating return",
            cfm25_leakage.heating_return,
            heating_direct.heating_return,
        ),
        (
            "cooling supply",
            cfm25_leakage.cooling_supply,
            cooling_direct.cooling_supply,
        ),
        (
            "cooling return",
            cfm25_leakage.cooling_return,
            cooling_direct.cooling_return,
        ),
    ] {
        let cfm25_value = cfm25_value.expect("CFM25 leakage resolves");
        let direct_value = direct_value.expect("direct leakage exists");
        assert!(
            (cfm25_value - direct_value).abs() < 1e-12,
            "{label}: CFM25 leakage ({cfm25_value}) must match the direct fraction ({direct_value})"
        );
    }
}

#[test]
fn explicit_slab_without_foundations_group_stays_warning_free() {
    // BEopt_example.xml declares its living-space slab explicitly and no
    // <Foundations> group: the slab-on-grade default is the document's own
    // declaration, so no foundation warning is due.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../data/examples/BEopt_example.xml");
    let building = parse_hpxml(&path).expect("BEopt example parses");
    assert!(building.foundation_name.is_none());
    assert!(
        !building
            .parse_warnings
            .iter()
            .any(|w| w.message.contains("no <Foundations> group")),
        "an explicit slab is not missing input, got {:?}",
        building.parse_warnings
    );
}

// ===========================================================================
// Per-AirDistribution multi-duct leakage apportionment
// ===========================================================================

fn duct_by_id<'a>(
    building: &'a hares_input::Building,
    id: &str,
) -> &'a hares_input::hpxml::DuctSystem {
    building
        .zones
        .iter()
        .flat_map(|zone| &zone.duct_systems)
        .find(|duct| duct.id == id)
        .unwrap_or_else(|| panic!("duct '{id}' expected"))
}

fn duct_warning_messages(building: &hares_input::Building) -> Vec<&str> {
    building
        .parse_warnings
        .iter()
        .filter(|warning| warning.message.starts_with("duct '"))
        .map(|warning| warning.message.as_str())
        .collect()
}

/// The real OS-HPXML samples apportion each `<AirDistribution>`'s per-side
/// leakage across its same-side child `<Ducts>`: an explicit-area pool splits
/// by effective area, a fraction-only pool by `FractionDuctArea`, and a
/// nonthermal sibling stays in the denominator before it is warned and
/// skipped.
#[test]
fn os_hpxml_samples_apportion_multi_duct_leakage() {
    let area = hares_physics::units::area_ft2_to_m2;

    // Explicit areas: supply 75 splits 112.5/37.5 across the attic and the
    // exterior wall; the return's single outside duct keeps the raw 25.
    let two_stories = parse_vendored_sample("base-enclosure-2stories.xml");
    assert_eq!(
        duct_by_id(&two_stories, "Ducts1").leakage_cfm25,
        Some(56.25)
    );
    assert_eq!(
        duct_by_id(&two_stories, "Ducts1").surface_area_m2,
        Some(area(112.5))
    );
    assert_eq!(duct_by_id(&two_stories, "Ducts2").leakage_cfm25, Some(25.0));
    assert_eq!(
        duct_by_id(&two_stories, "Ducts2").surface_area_m2,
        Some(area(37.5))
    );
    assert_eq!(
        duct_by_id(&two_stories, "Ducts4").leakage_cfm25,
        None,
        "the conditioned living-space sibling receives no share"
    );
    let warnings = duct_warning_messages(&two_stories);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("Ducts3") && warnings[0].contains("exterior wall"));

    // Fraction-only pool: the same shares from 0.75/0.25 fractions, with no
    // conductive area synthesized.
    let fractions = parse_vendored_sample("base-hvac-ducts-area-fractions.xml");
    assert_eq!(duct_by_id(&fractions, "Ducts1").leakage_cfm25, Some(56.25));
    assert_eq!(duct_by_id(&fractions, "Ducts1").surface_area_m2, None);
    assert_eq!(duct_by_id(&fractions, "Ducts2").leakage_cfm25, Some(25.0));
    assert_eq!(duct_by_id(&fractions, "Ducts2").surface_area_m2, None);
    let warnings = duct_warning_messages(&fractions);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("Ducts3") && warnings[0].contains("exterior wall"));

    // Multipliers scale the stored effective area: 150 * 0.5 and 50 * 1.5 are
    // both 75 ft2, and each single outside duct keeps its raw measurement.
    let multipliers = parse_vendored_sample("base-hvac-ducts-area-multipliers.xml");
    assert_eq!(duct_by_id(&multipliers, "Ducts1").leakage_cfm25, Some(75.0));
    assert!(
        (duct_by_id(&multipliers, "Ducts1").surface_area_m2.unwrap() - area(75.0)).abs() <= 1e-9,
        "150 ft2 * 0.5 must be 75 ft2"
    );
    assert_eq!(duct_by_id(&multipliers, "Ducts2").leakage_cfm25, Some(25.0));
    assert!(
        (duct_by_id(&multipliers, "Ducts2").surface_area_m2.unwrap() - area(75.0)).abs() <= 1e-9,
        "50 ft2 * 1.5 must be 75 ft2"
    );
    assert!(duct_warning_messages(&multipliers).is_empty());
}

/// Each `<AirDistribution>` in the multi-system sample apportions
/// independently: every distribution's attic supply keeps 37.5 of its 75 and
/// its attic return 12.5 of its 25, with the `outside` sibling warned and
/// skipped.
#[test]
fn os_hpxml_multiple_distributions_apportion_independently() {
    let building = parse_vendored_sample("base-hvac-multiple.xml");
    for (supply_id, return_id, outside_supply, outside_return) in [
        ("Ducts1", "Ducts3", "Ducts2", "Ducts4"),
        ("Ducts5", "Ducts7", "Ducts6", "Ducts8"),
        ("Ducts9", "Ducts11", "Ducts10", "Ducts12"),
        ("Ducts13", "Ducts15", "Ducts14", "Ducts16"),
    ] {
        assert_eq!(
            duct_by_id(&building, supply_id).leakage_cfm25,
            Some(37.5),
            "{supply_id}"
        );
        assert_eq!(
            duct_by_id(&building, return_id).leakage_cfm25,
            Some(12.5),
            "{return_id}"
        );
        assert!(
            building
                .zones
                .iter()
                .flat_map(|zone| &zone.duct_systems)
                .all(|duct| duct.id != outside_supply && duct.id != outside_return),
            "{outside_supply}/{outside_return} must be skipped"
        );
    }
    assert_eq!(
        duct_warning_messages(&building).len(),
        8,
        "one warning per outside duct"
    );
}

/// A same-zone unconditioned supply split 60/40 and an equivalent unsplit
/// duct conserve Percent and CFM25 leakage, conductive DSE inputs, and the
/// typed ASHRAE 152 heating DSE.
#[test]
fn split_same_zone_unconditioned_ducts_conserve_dse_inputs() {
    fn crawlspace_document(supply_ducts: &str, units: &str, value: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType><Latitude>40.0</Latitude>
          <Longitude>-105.0</Longitude></Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="m2">200</ConditionedFloorArea>
          <ConditionedBuildingVolume units="m3">500</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Foundations><Foundation><FloorArea units="ft2">1000</FloorArea></Foundation></Foundations>
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="HVACDist1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakSupply"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>{value}</Value>
                    <Units>{units}</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                {supply_ducts}
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          <HeatingSystem>
            <SystemIdentifier id="Furnace"/>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.92</Value></AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn crawlspace_duct(id: &str, area_ft2: f64) -> String {
        format!(
            "<Ducts><SystemIdentifier id=\"{id}\"/><DuctType>supply</DuctType>\
             <DuctInsulationRValue units=\"hr-ft2-F/BTU\">6</DuctInsulationRValue>\
             <DuctSurfaceArea units=\"ft2\">{area_ft2}</DuctSurfaceArea>\
             <DuctLocation>crawlspace - vented</DuctLocation></Ducts>"
        )
    }

    fn furnace_duct_inputs(xml: &str) -> (f64, f64, f64, f64, Option<u16>) {
        let building = parse_building(xml).expect("the document must parse");
        let supply_cfm25 = building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .filter(|duct| duct.duct_type == hares_input::hpxml::DuctType::Supply)
            .filter_map(|duct| duct.leakage_cfm25)
            .sum();
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("the document must resolve");
        let furnace = specs
            .iter()
            .find(|spec| spec.name == "Gas Furnace")
            .expect("the gas furnace must resolve");
        let config: hares_equipment::hvac::heating_config::GasFurnaceConfig = furnace
            .typed_config
            .as_ref()
            .expect("the gas furnace must have a typed config")
            .typed()
            .expect("the typed config must deserialize");
        (
            config
                .ducts
                .duct_supply_leakage_frac
                .expect("the unconditioned supply duct must resolve a leakage fraction"),
            supply_cfm25,
            config
                .ducts
                .duct_supply_area_m2
                .expect("the supply duct area must resolve"),
            config
                .ducts
                .duct_supply_r_m2_k_w
                .expect("the supply nominal R must resolve"),
            config.ducts.duct_zone_id,
        )
    }

    for (units, value, expected_cfm25) in [("Percent", "0.10", 0.0), ("CFM25", "100", 100.0)] {
        let unsplit = crawlspace_document(&crawlspace_duct("SupplyDuct", 100.0), units, value);
        let split = crawlspace_document(
            &format!(
                "{}{}",
                crawlspace_duct("SupplyDuctA", 60.0),
                crawlspace_duct("SupplyDuctB", 40.0)
            ),
            units,
            value,
        );

        let (unsplit_leakage, unsplit_cfm25, unsplit_area, unsplit_r, unsplit_zone) =
            furnace_duct_inputs(&unsplit);
        let (split_leakage, split_cfm25, split_area, split_r, split_zone) =
            furnace_duct_inputs(&split);
        if units == "Percent" {
            assert!(
                (unsplit_leakage - 0.10).abs() < 1e-12,
                "{units}: the unsplit control keeps 0.10, got {unsplit_leakage}"
            );
        } else {
            assert!(
                unsplit_leakage > 0.0 && unsplit_leakage < 1.0,
                "{units}: the unsplit control converts CFM25 to a real fraction, got                  {unsplit_leakage}"
            );
        }
        assert!(
            (unsplit_cfm25 - expected_cfm25).abs() < 1e-12,
            "{units}: the unsplit control keeps {expected_cfm25} CFM25, got {unsplit_cfm25}"
        );
        assert!(
            (split_leakage - unsplit_leakage).abs() < 1e-12,
            "{units}: split leakage {split_leakage} must equal unsplit {unsplit_leakage}"
        );
        assert!(
            (split_cfm25 - unsplit_cfm25).abs() < 1e-12,
            "{units}: split CFM25 {split_cfm25} must equal unsplit {unsplit_cfm25}"
        );
        assert!(
            (split_area - unsplit_area).abs() < 1e-12,
            "{units}: split area {split_area} must equal unsplit {unsplit_area}"
        );
        assert!(
            (split_r - unsplit_r).abs() < 1e-12,
            "{units}: split R {split_r} must equal unsplit {unsplit_r}"
        );
        assert_eq!(
            split_zone, unsplit_zone,
            "{units}: split ducts must route to the same unconditioned duct zone"
        );
    }
}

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
