use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_equipment::EquipmentRegistry;
use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
use hares_equipment::hvac::cooling_config::DehumidifierConfig;
use hares_equipment::hvac::cooling_config::DehumidifierType;
use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::HpxmlError;
use hares_input::hpxml::building::parse_building;
use hares_input::hpxml::equipment::{EquipmentSpec, build_typed_spec, resolve_equipment};
use hares_input::hpxml::resolve_hvac::{DuctDseParams, rebuild_hvac_typed_config};
use hares_input::hpxml::validation::validate_hpxml_schema;
use hares_input::hpxml::{BoundaryType, parse_hpxml_str};
use hares_types::{
    EnvironmentState, FuelType, GridState, HumidityAccumulator, PortSlots, ThermalAccumulator,
    WeatherState, ZoneId, ZoneState, telemetry_keys as tk, validate_core_contract,
};
use serde_json::{Map, Value, json};

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/hpxml/ochre_samples")
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixture_root().join(name)).expect("fixture should be readable")
}

fn repo_defaults() -> DefaultsStore {
    let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .join("python/hares/defaults");
    DefaultsStore::load(&defaults_dir).expect("load defaults")
}

fn minimal_hpxml_with_systems(systems_xml: &str) -> String {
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
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      {systems_xml}
    </BuildingDetails>
  </Building>
</HPXML>"#
    )
}

#[test]
fn base_fixture_preserves_summary_fields_and_imperial_unit_defaults() {
    let building = parse_hpxml_str(&read_fixture("base.xml")).expect("base fixture should parse");

    assert_eq!(
        building.residential_facility_type.as_deref(),
        Some("single-family detached"),
        "fixture residential facility type should not be silently dropped"
    );
    assert_eq!(building.floors_above_grade, 1.0);

    let conditioned = building
        .zones
        .iter()
        .find(|zone| zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned())
        .expect("conditioned zone expected");
    let floor_area_m2 = conditioned
        .floor_area_m2
        .expect("conditioned area expected");
    let volume_m3 = building.conditioned_volume_m3;
    let ceiling_height_m = building.ceiling_height_m;

    let expected_floor_area_m2 = 2700.0 * 0.092_903_04;
    let expected_volume_m3 = 21600.0 * 0.028_316_846_592;
    let expected_ceiling_height_m = 8.0 * 0.3048;

    assert!(
        (floor_area_m2 - expected_floor_area_m2).abs() < 0.01,
        "Conditioned zone area should use HPXML/OCHRE imperial defaults; the \
         conditioned basement is merged into it, so the area is the full \
         ConditionedFloorArea (OS-HPXML geometry.rb:1704-1716)"
    );
    assert!(
        (volume_m3 - expected_volume_m3).abs() < 0.01,
        "ConditionedBuildingVolume without explicit units must use HPXML/OCHRE imperial default"
    );
    assert!(
        (ceiling_height_m - expected_ceiling_height_m).abs() < 0.01,
        "ceiling height derived from fixture should remain aligned with the 8 ft OCHRE sample"
    );
}

#[test]
fn windows_physical_properties_fixture_preserves_explicit_fields_without_synthetic_defaults() {
    let building = parse_building(&read_fixture(
        "base-enclosure-windows-physical-properties.xml",
    ))
    .expect("window fixture should parse");

    assert_eq!(
        building.windows.len(),
        4,
        "fixture coverage changed unexpectedly"
    );

    for window in &building.windows {
        assert!(
            window.u_factor_w_m2_k.is_none(),
            "window {} should not silently invent a U-factor when HPXML omitted it",
            window.id
        );
        assert!(
            window.shgc.is_none(),
            "window {} should not silently invent an SHGC when HPXML omitted it",
            window.id
        );
        assert!(
            (window.interior_shading_fraction - 0.70).abs() < f64::EPSILON,
            "window {} should preserve explicit summer shading coefficient",
            window.id
        );
        assert!(
            (window.winter_shading_fraction - 0.85).abs() < f64::EPSILON,
            "window {} should preserve explicit winter shading coefficient",
            window.id
        );
        assert!(
            (window.fraction_operable - 0.67).abs() < f64::EPSILON,
            "window {} should preserve explicit FractionOperable",
            window.id
        );
        assert_eq!(window.attached_to_wall_id.as_deref(), Some("Wall1"));
    }
}

#[test]
fn garage_basement_fixture_preserves_explicit_zone_adjacency() {
    let building = parse_hpxml_str(&read_fixture("base-foundation-basement-garage.xml"))
        .expect("garage fixture should parse");

    assert!(
        building
            .zones
            .iter()
            .any(|zone| zone.kind == hares_types::SpaceKind::Garage),
        "garage zone should be created from explicit garage adjacencies"
    );
    // The fixture's basement is declared conditioned: OS-HPXML merges it
    // into the conditioned space (geometry.rb `create_or_get_space`,
    // 1704-1716), so it builds no Foundation zone of its own.
    assert!(
        building
            .zones
            .iter()
            .all(|zone| zone.kind != hares_types::SpaceKind::Foundation),
        "a conditioned basement must merge into the conditioned space, not build \
         a separate unheated Foundation zone"
    );
    assert!(
        building.conditioned_foundation_merged,
        "the conditioned basement must be recorded as merged"
    );

    let wall_to_garage = building
        .boundaries
        .iter()
        .find(|boundary| {
            boundary.id == "Wall3" && matches!(boundary.boundary_type, BoundaryType::Wall)
        })
        .expect("Wall3 should exist in garage fixture");
    assert!(
        wall_to_garage.interior == hares_types::ZoneRef::modelled("conditioned"),
        "Wall3 interior adjacency (the conditioned basement) should map to the \
         conditioned zone it merged into"
    );
    assert!(
        wall_to_garage.exterior == hares_types::ZoneRef::modelled("garage"),
        "Wall3 exterior adjacency should stay mapped to garage rather than defaulting to outdoor"
    );
}

#[test]
fn missing_conditioned_floor_area_fails_schema_validation_instead_of_defaulting() {
    let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <NumberofConditionedFloors>2</NumberofConditionedFloors>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let err = validate_hpxml_schema(xml).expect_err("schema validation must fail");
    assert!(
        err.message.contains("ConditionedFloorArea"),
        "missing ConditionedFloorArea must fail loudly, got: {}",
        err.message
    );
}

#[test]
fn missing_hvac_type_tags_fail_resolution_instead_of_defaulting() {
    let cases = [
        (
            "heating",
            r#"<Systems><HVAC><HeatingSystem><HeatingSystemFuel>natural gas</HeatingSystemFuel></HeatingSystem></HVAC></Systems>"#,
            "HeatingSystemType",
        ),
        (
            "cooling",
            r#"<Systems><HVAC><CoolingSystem><CoolingSystemFuel>electricity</CoolingSystemFuel></CoolingSystem></HVAC></Systems>"#,
            "CoolingSystemType",
        ),
        (
            "heat pump",
            r#"<Systems><HVAC><HeatPump><HeatingCapacity>24000</HeatingCapacity></HeatPump></HVAC></Systems>"#,
            "HeatPumpType",
        ),
    ];

    for (label, systems_xml, missing_field) in cases {
        let xml = minimal_hpxml_with_systems(systems_xml);
        let building = parse_building(&xml).expect("minimal fixture should parse");
        let result = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        );
        // Every missing HVAC type tag fails resolution: an HVAC
        // system whose type the input does not state is an input defect,
        // not a system to skip. ResStock homes that encode "no central
        // HVAC" as an empty type tag are such input defects, to record.
        let err = result
            .expect_err("resolve_equipment must fail when required HVAC type tags are absent");
        let message = err.to_string();
        assert!(
            message.contains(missing_field) || message.contains("type"),
            "{label} case should mention {missing_field}, got: {message}"
        );
    }
}

#[test]
fn base_fixture_resolves_expected_typed_specs_with_repo_defaults() {
    let mut building =
        parse_hpxml_str(&read_fixture("base.xml")).expect("base fixture should parse");
    // OCHRE `base.xml` omits Site/Latitude and Site/Longitude; inject plausible
    // Denver, CO coordinates so the ASHRAE 152 duct-DSE computation can run
    // without triggering the no-silent-defaults guard.
    building.site.latitude_deg = Some(39.75);
    building.site.longitude_deg = Some(-104.99);
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &repo_defaults(),
        None,
        &mut Vec::new(),
    )
    .expect("base fixture equipment should resolve with repo defaults");

    let furnace = specs
        .iter()
        .find(|spec| spec.name == "Gas Furnace")
        .expect("gas furnace spec should exist");
    assert!(
        furnace.typed_config.is_some(),
        "Gas Furnace should resolve to a typed config rather than silently degrading to raw params"
    );

    let air_conditioner = specs
        .iter()
        .find(|spec| spec.name == "Air Conditioner")
        .expect("air conditioner spec should exist");
    assert!(
        air_conditioner.typed_config.is_some(),
        "Air Conditioner should resolve to a typed config rather than silently degrading to raw params"
    );

    let water_heater = specs
        .iter()
        .find(|spec| spec.name == "Electric Resistance Water Heater")
        .expect("water heater spec should exist");
    assert!(
        water_heater.typed_config.is_some(),
        "water heater should resolve to a typed config with defaults applied"
    );
}

// HPXML <Capacity> is in US liquid pints/day and must be converted to L/day
// using exactly 0.473176473 (1 US liquid pint = 0.473176473 L).
// The fixture has <Capacity>40.0</Capacity> → expected 40 × 0.473176473 = 18.92705892 L/day.
#[test]
fn dehumidifier_capacity_pints_to_liters_conversion_uses_correct_factor() {
    let mut building = parse_hpxml_str(&read_fixture("base-appliances-dehumidifier.xml"))
        .expect("dehumidifier fixture should parse");
    building.site.latitude_deg = Some(39.75);
    building.site.longitude_deg = Some(-104.99);

    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &repo_defaults(),
        None,
        &mut Vec::new(),
    )
    .expect("dehumidifier fixture equipment should resolve");

    let dehumidifier_spec = specs
        .iter()
        .find(|s| s.name == "Dehumidifier")
        .expect("Dehumidifier spec should be present in resolved equipment");

    let typed_config = dehumidifier_spec
        .typed_config
        .as_ref()
        .expect("Dehumidifier should resolve to a typed config");

    let cfg: DehumidifierConfig = typed_config
        .typed()
        .expect("typed config should downcast to DehumidifierConfig");

    // HPXML fixture has <Capacity>40.0</Capacity> (pints/day, per HPXML schema annotation).
    // Correct conversion: 40.0 × 0.473_176_473 = 18.92705892 L/day.
    // If the factor were accidentally changed (e.g. swapped with gallons: 3.785), this fails.
    let expected_l_day = 40.0 * 0.473_176_473;
    let actual_l_day = cfg
        .capacity_liters_per_day
        .expect("capacity_liters_per_day must be populated from HPXML Capacity");

    assert!(
        (actual_l_day - expected_l_day).abs() < 1e-6,
        "Dehumidifier capacity pints→liters conversion is wrong: \
         expected {expected_l_day:.6} L/day (40 pints × 0.473176473), got {actual_l_day:.6} L/day"
    );
}

#[test]
fn central_ac_seer_18_two_stage_populates_per_stage_data() {
    let systems_xml = r#"
    <Systems>
      <HVAC>
        <HVACPlant>
          <CoolingSystem>
            <SystemIdentifier id='AC1'/>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingSystemFuel>electricity</CoolingSystemFuel>
            <CoolingCapacity>36000.0</CoolingCapacity>
            <CompressorType>two stage</CompressorType>
            <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
            <AnnualCoolingEfficiency>
              <Units>SEER</Units>
              <Value>18.0</Value>
            </AnnualCoolingEfficiency>
            <SensibleHeatFraction>0.73</SensibleHeatFraction>
          </CoolingSystem>
        </HVACPlant>
        <HVACControl>
          <SystemIdentifier id='Ctrl1'/>
          <SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>
          <SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>
        </HVACControl>
      </HVAC>
    </Systems>"#;

    let xml = minimal_hpxml_with_systems(systems_xml);
    let mut building = parse_building(&xml).expect("AC fixture should parse");
    building.site.latitude_deg = Some(39.75);
    building.site.longitude_deg = Some(-104.99);

    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &repo_defaults(),
        None,
        &mut Vec::new(),
    )
    .expect("AC equipment should resolve");

    let ac_spec = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("Air Conditioner spec should be present");

    let typed_config = ac_spec
        .typed_config
        .as_ref()
        .expect("Air Conditioner should resolve to a typed config");

    let cfg: CentralAirConditionerConfig = typed_config
        .typed()
        .expect("typed config should downcast to CentralAirConditionerConfig");

    assert!(
        cfg.number_of_speeds > 1,
        "two-stage compressor should yield number_of_speeds > 1, got {}",
        cfg.number_of_speeds
    );

    let stage_caps = cfg
        .stage_capacities_w
        .as_ref()
        .expect("stage_capacities_w should be populated from CSV multi-speed parameters");
    assert_eq!(
        stage_caps.len(),
        cfg.number_of_speeds as usize,
        "stage_capacities_w length should match number_of_speeds"
    );
    assert!(
        stage_caps.iter().all(|&c| c > 0.0),
        "all per-stage capacities should be > 0"
    );
}

#[test]
fn central_ac_seer_22_fallback_4_speed_populates_per_stage_data() {
    // SEER > 21 without explicit CompressorType → fallback heuristic assigns
    // 4 speeds, and multi-speed CSV entries should populate per-stage data.
    let systems_xml = r#"
    <Systems>
      <HVAC>
        <HVACPlant>
          <CoolingSystem>
            <SystemIdentifier id='AC2'/>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingSystemFuel>electricity</CoolingSystemFuel>
            <CoolingCapacity>48000.0</CoolingCapacity>
            <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
            <AnnualCoolingEfficiency>
              <Units>SEER</Units>
              <Value>22.0</Value>
            </AnnualCoolingEfficiency>
            <SensibleHeatFraction>0.73</SensibleHeatFraction>
          </CoolingSystem>
        </HVACPlant>
        <HVACControl>
          <SystemIdentifier id='Ctrl2'/>
          <SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>
          <SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason>
        </HVACControl>
      </HVAC>
    </Systems>"#;

    let xml = minimal_hpxml_with_systems(systems_xml);
    let mut building = parse_building(&xml).expect("AC 4-speed fixture should parse");
    building.site.latitude_deg = Some(39.75);
    building.site.longitude_deg = Some(-104.99);

    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &repo_defaults(),
        None,
        &mut Vec::new(),
    )
    .expect("AC 4-speed equipment should resolve");

    let ac_spec = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("Air Conditioner spec should be present");

    let typed_config = ac_spec
        .typed_config
        .as_ref()
        .expect("Air Conditioner should resolve to a typed config");

    let cfg: CentralAirConditionerConfig = typed_config
        .typed()
        .expect("typed config should downcast to CentralAirConditionerConfig");

    assert_eq!(
        cfg.number_of_speeds, 4,
        "SEER 22 without CompressorType should fall back to 4 speeds"
    );

    let stage_caps = cfg
        .stage_capacities_w
        .as_ref()
        .expect("stage_capacities_w should be populated for 4-speed AC");
    assert_eq!(stage_caps.len(), 4);
    assert!(stage_caps.iter().all(|&c| c > 0.0));

    let stage_eirs = cfg
        .stage_eirs
        .as_ref()
        .expect("stage_eirs should be populated for 4-speed AC");
    assert_eq!(stage_eirs.len(), 4);
}

// ---------------------------------------------------------------------------
// Dehumidifier IEF conversion, HPXML resolution, and assembled end-to-end step
// ---------------------------------------------------------------------------

/// A conditioned-zone environment at a fixed dry-bulb temperature and relative
/// humidity, matching the runtime accessor's humidity-ratio convention.
fn dehumidifier_env(zone_id: ZoneId, temp_c: f64, rh: f64) -> EnvironmentState {
    let pressure_pa = 101_325.0;
    let p_sat = hares_physics::psychrometrics::saturation_pressure_pa(temp_c);
    let p_v = (rh * p_sat).clamp(0.0, p_sat * 0.9999);
    let humidity_ratio = if p_v > 0.0 {
        hares_physics::psychrometrics::EPSILON * p_v / (pressure_pa - p_v)
    } else {
        0.0
    };
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: zone_id,
            temperature_c: temp_c,
            humidity_ratio,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 30.0,
            outdoor_humidity_ratio: 0.012,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 20.0,
            sky_temp_c: 15.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            ..Default::default()
        },
        grid: GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: std::collections::HashMap::new(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .unwrap(),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn dehumidifier_appliance_xml(inner: &str) -> String {
    minimal_hpxml_with_systems(&format!("<Appliances>{inner}</Appliances>"))
}

/// Resolve the `Dehumidifier` spec from a real HPXML document.
fn resolve_dehumidifier_spec(xml: &str) -> Result<EquipmentSpec, HpxmlError> {
    let building = parse_hpxml_str(xml).expect("the HPXML fixture must parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )?;
    Ok(specs
        .into_iter()
        .find(|spec| spec.name == "Dehumidifier")
        .expect("the document must resolve a Dehumidifier spec"))
}

/// Drive a resolved dehumidifier through the real registry, control, and step
/// path, asserting the published core contract, and return the step's water
/// removal and implied energy factor (L/kWh).
fn step_resolved_dehumidifier(xml: &str, temp_c: f64, rh: f64) -> (f64, f64) {
    let spec = resolve_dehumidifier_spec(xml).expect("the dehumidifier must resolve");
    let cfg: DehumidifierConfig = spec
        .typed_config
        .as_ref()
        .expect("the spec must carry a typed config")
        .typed()
        .expect("the typed config must downcast");
    let zone_id = ZoneId(cfg.zone_id.expect("the resolved zone must be injected"));
    let ec = spec.typed_config.clone().expect("typed config");
    let env = dehumidifier_env(zone_id, temp_c, rh);

    let mut eq = EquipmentRegistry::new()
        .create("Dehumidifier", ec.clone())
        .expect("the registry must create a dehumidifier");
    eq.init(&ec, &env).expect("the dehumidifier must init");
    eq.update_control(&env);
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(zone_id)],
        humidity: vec![HumidityAccumulator::new(zone_id)],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("the dehumidifier must step");

    let mut warnings = Vec::new();
    validate_core_contract(eq.descriptor(), eq.core_output(), &mut warnings)
        .expect("the step's published core output must satisfy the contract");

    let water_l_day = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
    let power_w = eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
    (water_l_day, water_l_day / (power_w * 24.0 / 1000.0))
}

#[test]
fn hpxml_portable_ief_dehumidifier_converts_and_steps_end_to_end() {
    let xml = dehumidifier_appliance_xml(
        "<Dehumidifier>\
         <Type>portable</Type>\
         <Capacity>40</Capacity>\
         <IntegratedEnergyFactor>1.5</IntegratedEnergyFactor>\
         <DehumidistatSetpoint>50</DehumidistatSetpoint>\
         <FractionDehumidificationLoadServed>1.0</FractionDehumidificationLoadServed>\
         </Dehumidifier>",
    );
    let (water_l_day, implied_ef) =
        step_resolved_dehumidifier(&xml, (65.0 - 32.0) * 5.0 / 9.0, 0.60);
    assert!(
        (water_l_day - 40.0 * 0.473_176_473).abs() < 1e-9,
        "stepping at the 65 F IEF condition must recover the stated 40 pint/day capacity, got {water_l_day}"
    );
    assert!(
        (implied_ef - 1.5).abs() < 1e-9,
        "stepping at the 65 F IEF condition must recover the stated IEF, got {implied_ef}"
    );
}

#[test]
fn hpxml_whole_home_ief_dehumidifier_converts_and_steps_end_to_end() {
    let xml = dehumidifier_appliance_xml(
        "<Dehumidifier>\
         <Type>whole-home</Type>\
         <Capacity>40</Capacity>\
         <IntegratedEnergyFactor>1.5</IntegratedEnergyFactor>\
         <FractionDehumidificationLoadServed>1.0</FractionDehumidificationLoadServed>\
         </Dehumidifier>",
    );
    let (water_l_day, implied_ef) =
        step_resolved_dehumidifier(&xml, (73.0 - 32.0) * 5.0 / 9.0, 0.60);
    assert!(
        (water_l_day - 40.0 * 0.473_176_473).abs() < 1e-9,
        "stepping at the 73 F IEF condition must recover the stated capacity, got {water_l_day}"
    );
    assert!(
        (implied_ef - 1.5).abs() < 1e-9,
        "stepping at the 73 F IEF condition must recover the stated IEF, got {implied_ef}"
    );
}

#[test]
fn hpxml_explicit_ef_dehumidifier_without_type_steps_end_to_end() {
    for ratings in [
        "<EnergyFactor>1.8</EnergyFactor>",
        "<EnergyFactor>1.8</EnergyFactor><IntegratedEnergyFactor>3.0</IntegratedEnergyFactor>",
    ] {
        let xml = dehumidifier_appliance_xml(&format!(
            "<Dehumidifier>\
             <Capacity>40</Capacity>\
             {ratings}\
             <FractionDehumidificationLoadServed>1.0</FractionDehumidificationLoadServed>\
             </Dehumidifier>"
        ));
        let (water_l_day, implied_ef) =
            step_resolved_dehumidifier(&xml, (80.0 - 32.0) * 5.0 / 9.0, 0.60);
        let expected_water = 40.0 * 0.473_176_473 * 0.985_984_733_000;
        let expected_ef = 1.8 * 0.984_755_502_000;
        assert!(
            (water_l_day - expected_water).abs() < 1e-9,
            "an explicit-EF unit must keep its AHAM capacity scaled by the raw 80 F curve, got {water_l_day}"
        );
        assert!(
            (implied_ef - expected_ef).abs() < 1e-9,
            "an explicit EF must take precedence over IEF and scale by the raw 80 F curve, got {implied_ef}"
        );
    }
}

#[test]
fn hpxml_ief_without_type_fails_resolution() {
    let xml = dehumidifier_appliance_xml(
        "<Dehumidifier>\
         <Capacity>40</Capacity>\
         <IntegratedEnergyFactor>1.5</IntegratedEnergyFactor>\
         </Dehumidifier>",
    );
    let err = resolve_dehumidifier_spec(&xml)
        .expect_err("an IEF-only dehumidifier with no Type must fail resolution");
    assert!(
        matches!(
            err,
            HpxmlError::MissingField {
                path: "Dehumidifier/Type",
                ..
            }
        ),
        "expected MissingField naming Dehumidifier/Type, got: {err:?}"
    );
}

#[test]
fn hpxml_invalid_or_empty_dehumidifier_type_fails_resolution() {
    for type_element in ["<Type>desiccant</Type>", "<Type/>"] {
        let xml = dehumidifier_appliance_xml(&format!(
            "<Dehumidifier>\
             {type_element}\
             <Capacity>40</Capacity>\
             <EnergyFactor>1.8</EnergyFactor>\
             </Dehumidifier>"
        ));
        let err = resolve_dehumidifier_spec(&xml)
            .expect_err("an unrecognized or empty Dehumidifier/Type must fail resolution");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "Dehumidifier/Type",
                    ..
                }
            ),
            "expected InvalidField naming Dehumidifier/Type for {type_element}, got: {err:?}"
        );
    }
}

#[test]
fn hpxml_systems_hvac_dehumidifier_fails_resolution() {
    let xml = minimal_hpxml_with_systems(
        "<Systems><HVAC>\
         <Dehumidifier><Capacity>40</Capacity><EnergyFactor>1.8</EnergyFactor></Dehumidifier>\
         </HVAC></Systems>",
    );
    let building = parse_hpxml_str(&xml).expect("the fixture must parse");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("a Systems/HVAC/Dehumidifier must fail resolution");
    assert!(
        matches!(
            err,
            HpxmlError::InvalidField {
                path: "Systems/HVAC/Dehumidifier",
                ..
            }
        ),
        "expected InvalidField naming Systems/HVAC/Dehumidifier, got: {err:?}"
    );
}

#[test]
fn hpxml_dehumidifier_spec_survives_the_autosize_rebuild() {
    let xml = dehumidifier_appliance_xml(
        "<Dehumidifier>\
         <Type>portable</Type>\
         <Capacity>40</Capacity>\
         <IntegratedEnergyFactor>1.5</IntegratedEnergyFactor>\
         </Dehumidifier>",
    );
    let spec = resolve_dehumidifier_spec(&xml).expect("the dehumidifier must resolve");
    let rebuilt =
        rebuild_hvac_typed_config("Dehumidifier", &spec.parameters, &DuctDseParams::default())
            .expect("the autosize rebuild must preserve the dehumidifier");
    let cfg: DehumidifierConfig = rebuilt.typed().expect("the rebuilt config must downcast");
    assert_eq!(
        cfg.zone_id,
        Some(1),
        "the rebuild must preserve the resolved conditioned zone"
    );
    assert_eq!(
        cfg.dehumidifier_type,
        Some(DehumidifierType::Portable),
        "the rebuild must preserve the dehumidifier product class"
    );
}

#[test]
fn programmatic_dehumidifier_spec_preserves_all_fields_through_rebuild() {
    let expected = DehumidifierConfig {
        equipment_id: Some(42),
        zone_id: Some(2),
        capacity_liters_per_day: Some(35.0),
        energy_factor: Some(2.1),
        integrated_energy_factor: Some(1.6),
        dehumidifier_type: Some(DehumidifierType::WholeHome),
        fraction_served: Some(0.75),
        target_rh: Some(0.45),
        part_load_curve_coeffs: Some([0.85, 0.15, 0.0, 0.0]),
        plf_min: Some(0.80),
        off_cycle_parasitic_load_w: Some(6.5),
        min_operating_temp_c: Some(None),
        max_operating_temp_c: Some(Some(38.0)),
    };
    let spec = build_typed_spec(
        "Dehumidifier".to_string(),
        FuelType::Electric,
        expected.clone(),
        &DefaultsStore::empty(),
    )
    .expect("building a typed dehumidifier spec must succeed");

    let rebuilt =
        rebuild_hvac_typed_config("Dehumidifier", &spec.parameters, &DuctDseParams::default())
            .expect("rebuild must preserve all supported dehumidifier config fields");
    let actual: DehumidifierConfig = rebuilt.typed().expect("the rebuilt config must downcast");
    assert_eq!(
        actual, expected,
        "every DehumidifierConfig field must survive rebuild_hvac_typed_config intact"
    );

    // Explicit null on optional fields (other than the three-state operating
    // limits) preserves None semantics just like omitted keys.
    let mut null_params = Map::new();
    for key in [
        "equipment_id",
        "capacity_liters_per_day",
        "energy_factor",
        "integrated_energy_factor",
        "dehumidifier_type",
        "fraction_served",
        "target_rh",
        "part_load_curve_coeffs",
        "plf_min",
        "off_cycle_parasitic_load_w",
    ] {
        null_params.insert(key.to_string(), Value::Null);
    }
    let null_rebuilt =
        rebuild_hvac_typed_config("Dehumidifier", &null_params, &DuctDseParams::default())
            .expect("explicit null on optional dehumidifier fields must map to None");
    let null_cfg: DehumidifierConfig = null_rebuilt
        .typed()
        .expect("the rebuilt null config must downcast");
    assert_eq!(null_cfg.equipment_id, None);
    assert_eq!(null_cfg.part_load_curve_coeffs, None);
    assert_eq!(null_cfg.plf_min, None);
    assert_eq!(null_cfg.off_cycle_parasitic_load_w, None);
    assert_eq!(null_cfg.min_operating_temp_c, None);
    assert_eq!(null_cfg.max_operating_temp_c, None);
}

#[test]
fn dehumidifier_rebuild_rejects_malformed_field_values() {
    let bad_cases = [
        ("equipment_id", json!("not-an-int")),
        ("capacity_liters_per_day", json!("30")),
        ("energy_factor", json!(true)),
        ("integrated_energy_factor", json!([])),
        ("fraction_served", json!("half")),
        ("target_rh", json!("50")),
        ("part_load_curve_coeffs", json!([0.9, 0.1])),
        ("part_load_curve_coeffs", json!("linear")),
        ("plf_min", json!("0.8")),
        ("off_cycle_parasitic_load_w", json!("5.0")),
        ("min_operating_temp_c", json!("cold")),
        ("max_operating_temp_c", json!("hot")),
    ];

    for (key, bad_value) in bad_cases {
        let mut params = Map::new();
        params.insert(key.to_string(), bad_value);
        let err = rebuild_hvac_typed_config("Dehumidifier", &params, &DuctDseParams::default())
            .expect_err(&format!(
                "malformed dehumidifier rebuild parameter '{key}' must fail closed"
            ));
        let msg = err.to_string();
        assert!(
            matches!(err, HpxmlError::Parse(_)) && msg.contains(key),
            "expected Parse error naming '{key}', got: {err:?}"
        );
    }
}

#[test]
fn hpxml_dehumidifier_type_is_case_insensitive() {
    let xml = dehumidifier_appliance_xml(
        "<Dehumidifier>\
         <Type>Whole-Home</Type>\
         <Capacity>40</Capacity>\
         <IntegratedEnergyFactor>1.5</IntegratedEnergyFactor>\
         </Dehumidifier>",
    );
    let spec = resolve_dehumidifier_spec(&xml).expect("a mixed-case Type must resolve");
    let cfg: DehumidifierConfig = spec
        .typed_config
        .as_ref()
        .expect("the spec must carry a typed config")
        .typed()
        .expect("the typed config must downcast");
    assert_eq!(cfg.dehumidifier_type, Some(DehumidifierType::WholeHome));
}
