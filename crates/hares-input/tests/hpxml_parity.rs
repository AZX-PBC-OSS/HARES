//! OCHRE parity and regression tests for HPXML extraction, party surfaces,
//! partition mass, and zone lifecycle.
//!
//! Testable coverage against the current HARES implementation:
//! - number_of_speeds derivation from CompressorType (variable/single stage)
//! - number_of_speeds fallback from SEER rating when CompressorType is absent
//! - Duct parameter extraction (surface_area, leakage, r-value)
//! - fan_power_w_per_cfm storage for HVAC equipment
//! - Water heater UA derivation matches OCHRE for known EF inputs
//!
//! For each test, the OCHRE derivation logic is cited as a comment showing
//! the Python expression that produces the expected value.
//!
//! Tests for gaps that are NOT yet implemented describe what is missing in
//! the test comment.

use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
use hares_equipment::hvac::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};
use hares_equipment::hvac::heating_config::{GasBoilerConfig, GasFurnaceConfig};
use hares_equipment::{
    ElectricResistanceWaterHeaterConfig, Equipment, EquipmentConfig, EquipmentRegistry,
    GasWaterHeaterConfig, HeatPumpWaterHeaterConfig, IndirectTankConfig, TanklessWaterHeaterConfig,
};
use hares_equipment::{HvacCurveBoundsConfig, HvacCurveSetConfig, HvacStageCurvesConfig};
use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::PartitionWallFinish;
use hares_input::hpxml::building::{ZoneType, parse_building};
use hares_input::hpxml::equipment::resolve_equipment;
use hares_input::hpxml::resolve_hvac::{DuctDseParams, rebuild_hvac_typed_config};
use hares_types::telemetry_keys as tk;
use hares_types::{
    EnvironmentState, FuelType, GridState, HumidityAccumulator, PortSlots, ThermalAccumulator,
    WeatherState, ZoneId, ZoneState,
};
use hares_types::{SpaceKind, ZoneRef};
use serde_json::json;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn minimal_xml(systems_xml: &str) -> String {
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

fn resolve(xml: &str) -> Vec<hares_input::EquipmentSpec> {
    resolve_with_defaults(xml, &DefaultsStore::empty())
}

fn resolve_with_defaults(xml: &str, defaults: &DefaultsStore) -> Vec<hares_input::EquipmentSpec> {
    resolve_with_defaults_and_warnings(xml, defaults).0
}

fn resolve_with_defaults_and_warnings(
    xml: &str,
    defaults: &DefaultsStore,
) -> (Vec<hares_input::EquipmentSpec>, Vec<hares_types::Warning>) {
    let building = parse_building(xml).expect("should parse");
    let mut warnings = Vec::new();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        defaults,
        None,
        &mut warnings,
    )
    .expect("resolve_equipment should succeed");
    (specs, warnings)
}

fn repo_defaults() -> DefaultsStore {
    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python/hares/defaults");
    DefaultsStore::load(&defaults_dir).expect("load defaults")
}

fn parity_fixture_xml(fixture_name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures")
        .join("parity")
        .join(fixture_name)
        .join("building.xml");
    std::fs::read_to_string(path).expect("fixture building.xml should be readable")
}

fn collect_xml_fixtures(dir: &std::path::Path, fixtures: &mut Vec<std::path::PathBuf>) {
    let mut entries = std::fs::read_dir(dir)
        .expect("fixture directory should be readable")
        .map(|entry| {
            entry
                .expect("fixture directory entry should be readable")
                .path()
        })
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_xml_fixtures(&path, fixtures);
        } else if path.extension().is_some_and(|extension| extension == "xml") {
            fixtures.push(path);
        }
    }
}

fn make_env(zone_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: zone_temp_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c,
            outdoor_humidity_ratio: 0.005,
            outdoor_wet_bulb_c: outdoor_temp_c - 4.0,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: outdoor_temp_c,
            sky_temp_c: outdoor_temp_c - 3.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ..WeatherState::default()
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
        equipment_telemetry: HashMap::new(),
        equipment_core: HashMap::new(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: ChronoDuration::minutes(1),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn init_config(class: &str, cfg: &EquipmentConfig, env: &EnvironmentState) -> Box<dyn Equipment> {
    let registry = EquipmentRegistry::new();
    let mut eq = registry
        .create(class, cfg.clone())
        .expect("equipment should create");
    eq.init(cfg, env).expect("equipment should init");
    eq
}

fn init_equipment(spec: &hares_input::EquipmentSpec, env: &EnvironmentState) -> Box<dyn Equipment> {
    let cfg = spec.typed_config.as_ref().expect("typed config expected");
    init_config(&spec.name, cfg, env)
}

/// The resolved per-stage capacity-temperature coefficients from a typed
/// curve set, flattened in speed order.
fn typed_capacity_coefficients(
    curves: Option<&hares_equipment::HvacCurveSetConfig>,
    context: &str,
) -> Vec<f64> {
    curves
        .unwrap_or_else(|| panic!("{context}"))
        .stages
        .iter()
        .flat_map(|stage| stage.capacity_ft.expect("stage capacity_ft"))
        .collect()
}

/// The resolved per-stage part-load coefficients from a typed curve set,
/// flattened in speed order.
fn typed_plf_coefficients(
    curves: Option<&hares_equipment::HvacCurveSetConfig>,
    context: &str,
) -> Vec<f64> {
    curves
        .unwrap_or_else(|| panic!("{context}"))
        .stages
        .iter()
        .flat_map(|stage| stage.plf_fplr.expect("stage plf_fplr"))
        .collect()
}

// ---------------------------------------------------------------------------
// Test: CompressorType=variable speed → number_of_speeds=4
//
// OCHRE Dwelling.py / hpxml.py:
//   if compressor_type == 'variable speed': number_of_speeds = 4
// ---------------------------------------------------------------------------

#[test]
fn variable_speed_compressor_gives_four_speeds() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CompressorType>variable speed</CompressorType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>18</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds should be integer");
    assert_eq!(
        n_speeds, 4,
        "CompressorType=variable speed must give number_of_speeds=4 (OCHRE: variable speed → 4)"
    );
}

// ---------------------------------------------------------------------------
// Test: CompressorType=single stage → number_of_speeds=1
//
// OCHRE Dwelling.py / hpxml.py:
//   if compressor_type == 'single stage': number_of_speeds = 1
// ---------------------------------------------------------------------------

#[test]
fn single_stage_compressor_gives_one_speed() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CompressorType>single stage</CompressorType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>13</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds should be integer");
    assert_eq!(
        n_speeds, 1,
        "CompressorType=single stage must give number_of_speeds=1 (OCHRE: single stage → 1)"
    );
}

// ---------------------------------------------------------------------------
// Test: SEER-based speed fallback when CompressorType is absent
//
// HARES fallback (mirrors OCHRE's heuristic):
//   SEER > 21 → 4 speeds (variable)
//   SEER > 15 → 2 speeds (two-speed)
//   else      → 1 speed  (single-speed)
//
// apply_default_hvac_speed_fallback() reads the resolved "efficiency_seer"
// channel first, then falls back to "cooling_efficiency" when
// "cooling_efficiency_units" is "SEER".
// ---------------------------------------------------------------------------

#[test]
fn seer_above_21_without_compressor_type_gives_four_speeds() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>22</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds should be integer");
    assert_eq!(
        n_speeds, 4,
        "SEER=22 without CompressorType must fall back to 4 speeds (variable heuristic)"
    );
}

#[test]
fn seer_above_15_without_compressor_type_gives_two_speeds() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>16</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds should be integer");
    assert_eq!(
        n_speeds, 2,
        "SEER=16 without CompressorType must fall back to 2 speeds (two-speed heuristic)"
    );
}

#[test]
fn seer_at_or_below_15_without_compressor_type_gives_one_speed() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>15</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let n_speeds = ac.parameters["number_of_speeds"]
        .as_u64()
        .expect("number_of_speeds should be integer");
    assert_eq!(
        n_speeds, 1,
        "SEER=15 without CompressorType must fall back to 1 speed (single-speed heuristic)"
    );
}

// ---------------------------------------------------------------------------
// Test: fan_power_w_per_cfm is extracted and stored from HPXML extension
//
// OCHRE hpxml.py: fan_power_w_per_cfm = extension.FanPowerWattsPerCFM
// The ticket notes fan power should be SCALED by capacity (tons × rated_cfm_per_ton),
// but scaling happens at equipment init, not during extraction. This test verifies
// the raw per-CFM value is correctly stored.
// ---------------------------------------------------------------------------

#[test]
fn fan_power_w_per_cfm_extracted_from_cooling_system_extension() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CompressorType>single stage</CompressorType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>13</Value>
            </AnnualCoolingEfficiency>
            <extension>
                <FanPowerWattsPerCFM>0.5</FanPowerWattsPerCFM>
            </extension>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    let fan_w_per_cfm = ac
        .parameters
        .get("fan_power_w_per_cfm")
        .and_then(|v| v.as_f64())
        .expect("fan_power_w_per_cfm should be extracted");
    assert!(
        (fan_w_per_cfm - 0.5).abs() < 1e-9,
        "fan_power_w_per_cfm should be 0.5, got {fan_w_per_cfm}"
    );
}

#[test]
fn heat_pump_extension_install_quality_fields_are_extracted() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <CompressorType>single stage</CompressorType>
            <HeatingCapacity>36000</HeatingCapacity>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
            <extension>
                <AirflowDefectRatio>-0.25</AirflowDefectRatio>
                <ChargeDefectRatio>-0.10</ChargeDefectRatio>
                <HeatingAirflowCFM>1400</HeatingAirflowCFM>
                <CoolingAirflowCFM>1300</CoolingAirflowCFM>
            </extension>
        </HeatPump></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("should emit ASHP Heater");
    let cooler = specs
        .iter()
        .find(|s| s.name == "ASHP Cooler")
        .expect("should emit ASHP Cooler");

    assert_eq!(
        heater
            .parameters
            .get("airflow_defect_ratio")
            .and_then(|v| v.as_f64()),
        Some(-0.25)
    );
    assert_eq!(
        heater
            .parameters
            .get("charge_defect_ratio")
            .and_then(|v| v.as_f64()),
        Some(-0.10)
    );
    assert_eq!(
        heater
            .parameters
            .get("heating_airflow_cfm")
            .and_then(|v| v.as_f64()),
        Some(1400.0)
    );
    assert_eq!(
        cooler
            .parameters
            .get("cooling_airflow_cfm")
            .and_then(|v| v.as_f64()),
        Some(1300.0)
    );
}

// ---------------------------------------------------------------------------
// Test: duct parameters extracted (surface area, leakage, r-value)
//
// OCHRE Dwelling.py:
//   duct_surface_area = sum(duct.SurfaceArea for duct in ducts)
//   duct_leakage_fraction = duct.DuctLeakageValue (fractional)
//   duct_r_value = duct.DuctInsulationRValue
//
// HARES stores these as duct_supply_area_m2, duct_supply_leakage_frac, etc.
// The fixture below uses the HPXML 4.x HVACDistribution / AirDistribution /
// DuctLeakageMeasurement / Ducts structure that HARES now parses directly.
// ---------------------------------------------------------------------------

#[test]
fn duct_parameters_extracted_for_hvac_equipment() {
    // HPXML 4.x duct structure: HVACDistribution/DistributionSystemType/AirDistribution/Ducts
    // Reference: https://hpxml.nlr.gov/datadictionary/3.0.0/Building/BuildingDetails/Systems/HVAC/HVACDistribution
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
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
      <Enclosure>
        <Walls />
        <Attics><Attic>
          <SystemIdentifier id="attic1"/>
          <AtticType><Attic><Vented>false</Vented></Attic></AtticType>
        </Attic></Attics>
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <SystemIdentifier id="hvacd1"/>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="supply-leak"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.12</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="return-leak"/>
                  <DuctType>return</DuctType>
                  <DuctLeakage>
                    <Value>0.05</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="supply-duct"/>
                  <DuctType>supply</DuctType>
                  <DuctInsulationRValue>8.0</DuctInsulationRValue>
                  <DuctSurfaceArea>50.0</DuctSurfaceArea>
                  <DuctLocation>attic - unvented</DuctLocation>
                </Ducts>
                <Ducts>
                  <SystemIdentifier id="return-duct"/>
                  <DuctType>return</DuctType>
                  <DuctInsulationRValue>4.0</DuctInsulationRValue>
                  <DuctSurfaceArea>30.0</DuctSurfaceArea>
                  <DuctLocation>attic - unvented</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("should parse HPXML 4.x duct structure");

    // Ducts should be attached to an attic zone.
    let attic_ducts: Vec<_> = building
        .zones
        .iter()
        .flat_map(|z| &z.duct_systems)
        .collect();
    assert!(
        !attic_ducts.is_empty(),
        "at least one duct system should be parsed from HPXML 4.x AirDistribution/Ducts"
    );

    let supply = attic_ducts
        .iter()
        .find(|d| d.duct_type == hares_input::hpxml::DuctType::Supply)
        .expect("supply duct should be present");

    // R-8 imperial ≈ 1.41 m²·K/W RSI
    let r_si = supply
        .insulation_r_value_m2_k_w
        .expect("supply duct should have R-value");
    assert!(
        (r_si - 1.41).abs() < 0.05,
        "R-8 imperial should convert to ~1.41 m²·K/W RSI, got {r_si:.3}"
    );
    assert_eq!(supply.leakage_fraction, Some(0.12));

    let area_m2 = supply
        .surface_area_m2
        .expect("supply duct should have surface area");
    assert!(
        area_m2 > 0.0,
        "supply duct surface area must be > 0, got {area_m2}"
    );

    let return_duct = attic_ducts
        .iter()
        .find(|d| d.duct_type == hares_input::hpxml::DuctType::Return)
        .expect("return duct should be present");
    assert_eq!(return_duct.leakage_fraction, Some(0.05));
}

// ---------------------------------------------------------------------------
// Test: water heater UA from energy factor matches OCHRE's compute_ua()
//
// OCHRE hpxml.py calculate_ua():
//   For electric 50-gal EF=0.92:
//   q_load = 64.3 gal * 8.2938 lb/gal * 1.0007 Btu/lb·°F * (135 - 58) °F ≈ 41092 Btu/day
//   ua = q_load * (1/EF - 1) / ((T_setpoint - T_env) * 24)
//      = 41092 * (1/0.92 - 1) / ((135 - 67.5) * 24)
//      ≈ 2.206 Btu/hr·°F → 1.164 W/K
//
// This tests the internal water_heater_ua module via the public API.
// ---------------------------------------------------------------------------

#[test]
fn electric_water_heater_ua_from_ef_matches_ochre() {
    use hares_input::hpxml::water_heater_ua::{UaInputs, WhCategory, ua_from_energy_factor};

    let inputs = UaInputs {
        category: WhCategory::StorageElectric,
        energy_factor: Some(0.92),
        uniform_energy_factor: None,
        tank_volume_rated_gal: Some(50.0),
        recovery_efficiency: None,
        heating_capacity_btu_hr: None,
        first_hour_rating_gal: None,
    };

    let result = ua_from_energy_factor(&inputs)
        .expect("no error")
        .expect("should return Some");

    // OCHRE reference: ua ≈ 2.2057 Btu/hr·°F → 1.1636 W/K
    // Tolerance: 0.01 W/K (~0.9% relative)
    let expected_ua_w_per_k = 1.163_568_f64;
    assert!(
        (result.ua_w_per_k - expected_ua_w_per_k).abs() < 0.01,
        "electric WH EF=0.92 50-gal: ua={:.4} W/K, expected≈{expected_ua_w_per_k:.4}",
        result.ua_w_per_k
    );
}

#[test]
fn gas_furnace_typed_config_uses_afue_during_init() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatingSystem>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingCapacity>60000</HeatingCapacity>
            <AnnualHeatingEfficiency>
                <Units>AFUE</Units><Value>0.96</Value>
            </AnnualHeatingEfficiency>
        </HeatingSystem></HVAC></Systems>"#,
    );

    let spec = resolve(&xml)
        .into_iter()
        .find(|s| s.name == "Gas Furnace")
        .expect("gas furnace spec");
    let typed_cfg: GasFurnaceConfig = spec
        .typed_config
        .as_ref()
        .expect("typed gas furnace config")
        .typed()
        .expect("gas furnace typed config");
    assert!((typed_cfg.afue - 0.96).abs() < 1e-12);
    let env = make_env(18.0, 8.0);
    let mut eq = init_equipment(&spec, &env);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.update_control(&env);
    eq.step(&env, std::time::Duration::from_secs(60), &mut ports)
        .expect("step");

    let fuel_w = ports.fuel.get(FuelType::Gas);
    // The fan telemetry holds W (SI) now; the parent's kW × 1000 is gone.
    let fan_w = eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0);
    let gross_capacity_w = ports.thermal[0].sensible_gain_w - fan_w;
    let observed_afue = gross_capacity_w / fuel_w;
    assert!(
        (observed_afue - 0.96).abs() < 0.01,
        "gas furnace AFUE should round-trip through typed init, got {observed_afue:.4}"
    );
}

#[test]
fn central_ac_typed_config_uses_eir_during_init() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>16</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let spec = resolve(&xml)
        .into_iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("air conditioner spec");
    let typed_cfg: CentralAirConditionerConfig = spec
        .typed_config
        .as_ref()
        .expect("typed air conditioner config")
        .typed()
        .expect("air conditioner typed config");
    let expected_eir = 3.412_141_633_f64 / 16.0_f64;
    assert!((typed_cfg.eir - expected_eir).abs() < 1e-12);
    let env = make_env(26.0, 35.0);
    let mut eq = init_equipment(&spec, &env);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.update_control(&env);
    eq.step(&env, std::time::Duration::from_secs(60), &mut ports)
        .expect("step");

    assert!(eq.telemetry().get(tk::COP).unwrap_or(0.0) > 0.0);
    assert!(eq.telemetry().get(tk::COMPRESSOR_KW).unwrap_or(0.0) > 0.0);
}

#[test]
fn heat_pump_typed_config_for_mini_split_sets_four_speeds() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>mini-split</HeatPumpType>
            <HeatingCapacity>24000</HeatingCapacity>
            <CoolingCapacity>24000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.0</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>18.0</Value></AnnualCoolingEfficiency>
        </HeatPump></HVAC></Systems>"#,
    );

    let defaults = repo_defaults();
    let building = parse_building(&xml).expect("should parse");
    let resolved = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed");
    let cooler_spec = resolved
        .iter()
        .find(|s| s.name == "MSHP Cooler")
        .expect("MSHP cooler spec");
    let heater_spec = resolved
        .iter()
        .find(|s| s.name == "MSHP Heater")
        .expect("MSHP heater spec");

    let cooler_typed = cooler_spec.typed_config.as_ref().expect("typed hp config");
    let heater_typed = heater_spec.typed_config.as_ref().expect("typed hp config");
    let cooler_cfg: HeatPumpCoolerConfig = cooler_typed.typed().expect("cooler typed config");
    let heater_cfg: HeatPumpHeaterConfig = heater_typed.typed().expect("heater typed config");

    assert!(cooler_cfg.common.is_mini_split);
    assert_eq!(cooler_cfg.common.number_of_speeds, 4);
    assert!(heater_cfg.common.is_mini_split);
    assert_eq!(heater_cfg.common.number_of_speeds, 4);
}

/// The multi-HVAC fixture's COP-rated ground-source heat pump refuses the
/// HSPF substitution: its heater collapses to one speed carrying the exact
/// rated `1.0 / COP` EIR and initializes cleanly, while the EER-matched
/// cooler keeps its two-speed stage table.
#[test]
fn cop_rated_gshp_heater_collapses_and_initializes() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let heater_spec = specs
        .iter()
        .find(|s| s.name == "GSHP Heater")
        .expect("GSHP Heater spec");
    let heater: HeatPumpHeaterConfig = heater_spec
        .typed_config
        .as_ref()
        .expect("the GSHP heater carries a typed config")
        .typed()
        .expect("HeatPumpHeaterConfig");
    assert_eq!(heater.common.number_of_speeds, 1);
    assert_eq!(heater.common.heating_eir, Some(1.0 / 3.6));
    init_equipment(heater_spec, &make_env(20.0, 5.0));

    let cooler: HeatPumpCoolerConfig = specs
        .iter()
        .find(|s| s.name == "GSHP Cooler")
        .expect("GSHP Cooler spec")
        .typed_config
        .as_ref()
        .expect("the GSHP cooler carries a typed config")
        .typed()
        .expect("HeatPumpCoolerConfig");
    assert_eq!(cooler.common.number_of_speeds, 2);
    assert_eq!(
        cooler
            .common
            .stage_cooling_capacities_w
            .as_ref()
            .map(Vec::len),
        Some(2)
    );
}

/// A mini-split whose heater and cooler both miss their CSV efficiency kind
/// keep their four-speed variable-speed fallbacks (no fabricated stage table)
/// and shipped MSHP curves, and initialize cleanly on both axes.
#[test]
fn mini_split_kind_miss_axes_initialize_without_stage_tables() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>mini-split</HeatPumpType>
            <HeatingCapacity>24000</HeatingCapacity>
            <CoolingCapacity>24000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>COP</Units><Value>4.0</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>EER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
        </HeatPump></HVAC></Systems>"#,
    );
    let (specs, warnings) = resolve_with_defaults_and_warnings(&xml, &repo_defaults());
    assert_eq!(
        warnings.len(),
        2,
        "one public warning per axis: {warnings:?}"
    );
    for equipment_name in ["MSHP Heater", "MSHP Cooler"] {
        assert!(
            warnings.iter().any(|warning| {
                warning.source.as_ref() == "hpxml"
                    && warning.message.contains(equipment_name)
                    && warning.message.contains("available kinds:")
            }),
            "the public entry point returns the {equipment_name} miss: {warnings:?}"
        );
    }
    let env = make_env(24.0, 32.0);

    let heater_spec = specs
        .iter()
        .find(|s| s.name == "MSHP Heater")
        .expect("MSHP Heater spec");
    let heater: HeatPumpHeaterConfig = heater_spec
        .typed_config
        .as_ref()
        .expect("the MSHP heater carries a typed config")
        .typed()
        .expect("HeatPumpHeaterConfig");
    assert_eq!(heater.common.number_of_speeds, 4);
    assert_eq!(heater.common.stage_heating_capacities_w, None);
    let heater_curves = typed_capacity_coefficients(
        heater.common.curves.as_ref(),
        "the degraded four-speed heater keeps its MSHP curves",
    );
    assert_eq!(heater_curves[0], 1.002928121);
    let heater_plr = typed_plf_coefficients(
        heater.common.curves.as_ref(),
        "the degraded four-speed heater keeps its per-stage PLR curves",
    );
    assert_eq!(heater_plr.len(), 12);
    assert_eq!(heater_plr[..3], [-0.169542039, 1.167269914, 0.0]);
    init_equipment(heater_spec, &env);

    let cooler_spec = specs
        .iter()
        .find(|s| s.name == "MSHP Cooler")
        .expect("MSHP Cooler spec");
    let cooler: HeatPumpCoolerConfig = cooler_spec
        .typed_config
        .as_ref()
        .expect("the MSHP cooler carries a typed config")
        .typed()
        .expect("HeatPumpCoolerConfig");
    assert_eq!(cooler.common.number_of_speeds, 4);
    assert_eq!(cooler.common.stage_cooling_capacities_w, None);
    let cooler_curves = typed_capacity_coefficients(
        cooler.common.curves.as_ref(),
        "the degraded four-speed cooler keeps its MSHP curves",
    );
    assert_eq!(cooler_curves.len(), 24);
    assert_eq!(
        cooler_curves[..6],
        [
            1.008993522,
            0.006512749,
            0.0,
            0.003917566,
            -0.000222647,
            0.0
        ]
    );
    let cooler_plr = typed_plf_coefficients(
        cooler.common.curves.as_ref(),
        "the degraded four-speed cooler keeps its per-stage PLR curves",
    );
    assert_eq!(cooler_plr.len(), 12);
    assert_eq!(cooler_plr[..3], [0.100754583, -0.131544809, 1.030916234]);
    init_equipment(cooler_spec, &env);
}

/// Shipped single-, two-, and default four-speed mini-split tables and curves
/// initialize and execute through the same resolver and registry production uses.
#[test]
fn mini_split_stage_counts_initialize_and_step_with_shipped_curves() {
    for compressor in [Some("single stage"), Some("two stage"), None] {
        let declaration = compressor
            .map(|value| format!("<CompressorType>{value}</CompressorType>"))
            .unwrap_or_default();
        let xml = minimal_xml(&format!(
            r#"<Systems><HVAC><HeatPump>
                <HeatPumpType>mini-split</HeatPumpType>
                {declaration}
                <HeatingCapacity>24000</HeatingCapacity>
                <CoolingCapacity>24000</CoolingCapacity>
                <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.0</Value></AnnualHeatingEfficiency>
                <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
            </HeatPump></HVAC></Systems>"#
        ));
        let (specs, _) = resolve_with_defaults_and_warnings(&xml, &repo_defaults());

        for name in ["MSHP Heater", "MSHP Cooler"] {
            let spec = specs
                .iter()
                .find(|spec| spec.name == name)
                .expect("the mini-split axis resolves");
            let heating = name == "MSHP Heater";
            let mut env = if heating {
                make_env(15.0, -5.0)
            } else {
                make_env(28.0, 35.0)
            };
            let mut equipment = init_equipment(spec, &env);
            let mut gain = 0.0;
            // Six one-minute steps pass the two-speed dwell guard. Heating
            // keeps moving away from its setpoint so time-based control can
            // escalate; the other modes already request their top stage.
            for step in 0..6 {
                if heating {
                    env.zones[0].temperature_c = 15.0 - 0.1 * step as f64;
                }
                equipment.update_control(&env);
                let mut ports = PortSlots::from_declarations(equipment.ports());
                equipment
                    .step(&env, std::time::Duration::from_secs(60), &mut ports)
                    .expect("the resolved mini-split axis steps");
                gain = ports.thermal[0].sensible_gain_w;
            }
            assert!(
                if heating { gain > 0.0 } else { gain < 0.0 },
                "{compressor:?} {name} delivered an unexpected thermal gain of {gain}"
            );
            let expected_speed = match compressor {
                Some("single stage") => 0.0,
                Some("two stage") => 1.0,
                None => 3.0,
                _ => unreachable!("the table contains only the supported declarations"),
            };
            assert_eq!(
                equipment.telemetry().get(tk::SPEED_INDEX),
                Some(expected_speed),
                "{compressor:?} {name} did not reach its declared top stage"
            );
        }
    }
}

/// A declared two-stage mini-split whose efficiency is rated in a kind the
/// defaults store lacks (a COP/EER mini-split) keeps its declared two stages
/// on both axes, keeps the selected ASHP double-stage curves, and initializes.
/// The heater builds its two-stage fallback ladder from the single rated
/// capacity instead of failing the curve-count contract with one stage under a
/// two-speed control mode.
#[test]
fn declared_two_stage_mini_split_kind_miss_initializes_both_axes() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>mini-split</HeatPumpType>
            <CompressorType>two stage</CompressorType>
            <HeatingCapacity>24000</HeatingCapacity>
            <CoolingCapacity>24000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>COP</Units><Value>4.0</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>EER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
        </HeatPump></HVAC></Systems>"#,
    );
    let (specs, warnings) = resolve_with_defaults_and_warnings(&xml, &repo_defaults());
    assert_eq!(
        warnings.len(),
        2,
        "one public miss warning per axis: {warnings:?}"
    );
    let env = make_env(24.0, 32.0);

    let heater_spec = specs
        .iter()
        .find(|s| s.name == "MSHP Heater")
        .expect("MSHP Heater spec");
    let heater: HeatPumpHeaterConfig = heater_spec
        .typed_config
        .as_ref()
        .expect("the MSHP heater carries a typed config")
        .typed()
        .expect("HeatPumpHeaterConfig");
    assert_eq!(heater.common.number_of_speeds, 2);
    assert_eq!(heater.common.stage_heating_capacities_w, None);
    let heater_curves = typed_capacity_coefficients(
        heater.common.curves.as_ref(),
        "the degraded heater keeps its ASHP double-stage curves",
    );
    assert_eq!(heater_curves[0], 0.84077409);
    init_equipment(heater_spec, &env);

    let cooler_spec = specs
        .iter()
        .find(|s| s.name == "MSHP Cooler")
        .expect("MSHP Cooler spec");
    let cooler: HeatPumpCoolerConfig = cooler_spec
        .typed_config
        .as_ref()
        .expect("the MSHP cooler carries a typed config")
        .typed()
        .expect("HeatPumpCoolerConfig");
    assert_eq!(cooler.common.number_of_speeds, 2);
    let cooler_curves = typed_capacity_coefficients(
        cooler.common.curves.as_ref(),
        "the degraded cooler keeps its ASHP double-stage curves",
    );
    assert_eq!(cooler_curves[0], 1.658788);
    init_equipment(cooler_spec, &env);

    for (equipment_name, fallback) in [
        ("MSHP Heater", "ASHP Heater Double_1..2"),
        ("MSHP Cooler", "ASHP Cooler Double_1..2"),
    ] {
        assert!(
            warnings.iter().any(|warning| {
                warning.message.contains(equipment_name) && warning.message.contains(fallback)
            }),
            "the {equipment_name} miss warning names its curve fallback: {warnings:?}"
        );
    }
}

/// An autosized COP-rated ground-source heat pump rebuilds after capacity
/// injection to a single-speed heater that initializes, while the EER-matched
/// cooler keeps its two-speed stage table.
#[test]
fn autosized_cop_rated_gshp_heater_rebuild_initializes() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>ground-to-air</HeatPumpType>
            <AnnualHeatingEfficiency><Units>COP</Units><Value>3.6</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>EER</Units><Value>20.0</Value></AnnualCoolingEfficiency>
        </HeatPump></HVAC></Systems>"#,
    );
    let specs = resolve_with_defaults(&xml, &repo_defaults());
    let env = make_env(20.0, 5.0);

    let heater_spec = specs
        .iter()
        .find(|s| s.name == "GSHP Heater")
        .expect("GSHP Heater spec");
    let mut heater_params = heater_spec.parameters.clone();
    heater_params.insert(
        "heating_capacity_w".to_string(),
        serde_json::json!(10_000.0),
    );
    let rebuilt_heater =
        rebuild_hvac_typed_config("GSHP Heater", &heater_params, &DuctDseParams::default())
            .expect("the autosized heater rebuilds");
    let heater: HeatPumpHeaterConfig = rebuilt_heater.typed().expect("HeatPumpHeaterConfig");
    assert_eq!(heater.common.number_of_speeds, 1);
    assert_eq!(heater.common.heating_eir, Some(1.0 / 3.6));
    init_config("GSHP Heater", &rebuilt_heater, &env);

    let cooler_spec = specs
        .iter()
        .find(|s| s.name == "GSHP Cooler")
        .expect("GSHP Cooler spec");
    let mut cooler_params = cooler_spec.parameters.clone();
    cooler_params.insert(
        "cooling_capacity_w".to_string(),
        serde_json::json!(10_000.0),
    );
    let rebuilt_cooler =
        rebuild_hvac_typed_config("GSHP Cooler", &cooler_params, &DuctDseParams::default())
            .expect("the autosized cooler rebuilds");
    let cooler: HeatPumpCoolerConfig = rebuilt_cooler.typed().expect("HeatPumpCoolerConfig");
    assert_eq!(cooler.common.number_of_speeds, 2);
    assert_eq!(
        cooler
            .common
            .stage_cooling_capacities_w
            .as_ref()
            .map(Vec::len),
        Some(2)
    );
}

// ---------------------------------------------------------------------------
// Test: startup_capacity_degradation field presence
//
// OCHRE AC/HP equipment has startup_capacity_degradation (default 0.0 for AC).
// HARES extracts this field and assigns a default derived from SEER.
// ---------------------------------------------------------------------------

#[test]
fn ac_has_startup_capacity_degradation_default() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CompressorType>single stage</CompressorType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency>
                <Units>SEER</Units><Value>13</Value>
            </AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );

    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");

    // OCHRE default for single-stage AC: startup C_d derived from SEER.
    // For SEER 13, single-speed AC, C_d ≈ 0.2 (AHRI standard degradation).
    let cd = ac
        .parameters
        .get("startup_cd")
        .and_then(|v| v.as_f64())
        .expect("startup_cd should be present");
    assert!(
        (0.0..=1.0).contains(&cd),
        "AC startup_cd should be in [0, 1], got {cd}"
    );
}

// ---------------------------------------------------------------------------
// Test: heat pump backup lockout temperature
//
// OCHRE HP backup lockout: hp_min_temp or backup_heating_lockout_temp.
// HARES now extracts the backup heating lockout temperature from HPXML.
// ---------------------------------------------------------------------------

#[test]
fn ashp_backup_lockout_temperature_extracted() {
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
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
      <Systems><HVAC><HeatPump>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatingCapacity>36000</HeatingCapacity>
        <CoolingCapacity>36000</CoolingCapacity>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.0</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14</Value></AnnualCoolingEfficiency>
        <BackupHeatingSwitchoverTemperature units="F">30</BackupHeatingSwitchoverTemperature>
      </HeatPump></HVAC></Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("should emit ASHP Heater");

    // 30°F → -1.11°C. Stored as hp_lockout_temp_c (OCHRE: "Heat Pump Lockout Temperature (C)").
    let lockout_c = heater
        .parameters
        .get("hp_lockout_temp_c")
        .and_then(|v| v.as_f64())
        .expect("hp_lockout_temp_c should be present");
    let expected = (30.0_f64 - 32.0) * 5.0 / 9.0;
    assert!(
        (lockout_c - expected).abs() < 0.01,
        "30°F backup lockout should be {expected:.2}°C, got {lockout_c:.2}"
    );
}

// ---------------------------------------------------------------------------
// Lockout temperature regression tests
//
// These tests verify that the current HARES behaviour MATCHES OCHRE's mapping
// in vendors/OCHRE/ochre/utils/hpxml.py lines 947-956:
//
//   hp_lockout_temp = heat_pump.get("CompressorLockoutTemperature",
//       heat_pump.get("BackupHeatingSwitchoverTemperature", 0))
//   er_lockout_temp = heat_pump.get("BackupHeatingLockoutTemperature",
//       heat_pump.get("BackupHeatingSwitchoverTemperature", 40))
//
// The HPXML schema definition (PR #309 hpxmlwg/hpxml) states:
//   BackupHeatingSwitchoverTemperature = "Temperature at which the backup
//   heating is activated AND the compressor is disabled in, e.g., a
//   dual-fuel heat pump."
//
// Mapping this field to hp_lockout_temp_c is therefore spec-correct.
// ---------------------------------------------------------------------------

/// Only BackupHeatingSwitchoverTemperature present.
/// OCHRE uses it as hp_lockout fallback (0°F default, real value used when present).
/// HARES must do the same: both hp_lockout_temp_c and er_lockout_temp_c take the value.
#[test]
fn switchover_only_maps_to_both_lockouts_ochre_parity() {
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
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
      <Systems><HVAC><HeatPump>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatingCapacity>36000</HeatingCapacity>
        <CoolingCapacity>36000</CoolingCapacity>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.0</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14</Value></AnnualCoolingEfficiency>
        <BackupHeatingSwitchoverTemperature units="F">40</BackupHeatingSwitchoverTemperature>
      </HeatPump></HVAC></Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");
    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("ASHP Heater");

    // OCHRE: hp_lockout = BackupHeatingSwitchoverTemperature = 40°F = 4.44°C
    // (OCHRE hpxml.py line 947-950: CompressorLockoutTemperature absent → switchover used)
    let hp = heater
        .parameters
        .get("hp_lockout_temp_c")
        .and_then(|v| v.as_f64())
        .expect("hp_lockout_temp_c must be present when switchover given");
    let expected_c = (40.0_f64 - 32.0) * 5.0 / 9.0;
    assert!(
        (hp - expected_c).abs() < 0.01,
        "hp_lockout must be 4.44°C (40°F switchover), got {hp:.4}"
    );

    // OCHRE: er_lockout = BackupHeatingSwitchoverTemperature = 40°F = 4.44°C
    // (OCHRE hpxml.py line 952-956: BackupHeatingLockoutTemperature absent → switchover used)
    let er = heater
        .parameters
        .get("er_lockout_temp_c")
        .and_then(|v| v.as_f64())
        .expect("er_lockout_temp_c must be present when switchover given");
    assert!(
        (er - expected_c).abs() < 0.01,
        "er_lockout must be 4.44°C (40°F switchover), got {er:.4}"
    );
}

/// CompressorLockoutTemperature and BackupHeatingLockoutTemperature
/// both supplied — switchover is absent or irrelevant. Each field maps to its own slot.
#[test]
fn separate_compressor_and_backup_lockouts_independent() {
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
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
      <Systems><HVAC><HeatPump>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatingCapacity>36000</HeatingCapacity>
        <CoolingCapacity>36000</CoolingCapacity>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.0</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14</Value></AnnualCoolingEfficiency>
        <CompressorLockoutTemperature units="F">5</CompressorLockoutTemperature>
        <BackupHeatingLockoutTemperature units="F">35</BackupHeatingLockoutTemperature>
      </HeatPump></HVAC></Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");
    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("ASHP Heater");

    // 5°F → -15.0°C
    let hp = heater
        .parameters
        .get("hp_lockout_temp_c")
        .and_then(|v| v.as_f64())
        .expect("hp_lockout_temp_c must come from CompressorLockoutTemperature");
    let expected_hp = (5.0_f64 - 32.0) * 5.0 / 9.0;
    assert!(
        (hp - expected_hp).abs() < 0.01,
        "hp_lockout must be {expected_hp:.4}°C (5°F), got {hp:.4}"
    );

    // 35°F → 1.67°C
    let er = heater
        .parameters
        .get("er_lockout_temp_c")
        .and_then(|v| v.as_f64())
        .expect("er_lockout_temp_c must come from BackupHeatingLockoutTemperature");
    let expected_er = (35.0_f64 - 32.0) * 5.0 / 9.0;
    assert!(
        (er - expected_er).abs() < 0.01,
        "er_lockout must be {expected_er:.4}°C (35°F), got {er:.4}"
    );

    // HP lockout must be colder than ER lockout (compressor runs at lower temps than ER)
    assert!(
        hp < er,
        "hp_lockout ({hp:.4}°C) must be < er_lockout ({er:.4}°C)"
    );
}

/// Neither lockout field is present.
/// HARES must not emit lockout params; the equipment will use its own defaults
/// (DEFAULT_HP_LOCKOUT_TEMP_C = -17.78°C, DEFAULT_ER_LOCKOUT_TEMP_C = 4.44°C).
#[test]
fn no_lockout_fields_emits_no_lockout_params() {
    let xml = r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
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
      <Systems><HVAC><HeatPump>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatingCapacity>36000</HeatingCapacity>
        <CoolingCapacity>36000</CoolingCapacity>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.0</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>14</Value></AnnualCoolingEfficiency>
      </HeatPump></HVAC></Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#;

    let building = parse_building(xml).expect("should parse");
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");
    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("ASHP Heater");

    // No lockout fields → params absent → equipment uses DEFAULT_HP_LOCKOUT_TEMP_C (-17.78°C)
    // and DEFAULT_ER_LOCKOUT_TEMP_C (4.44°C). Nothing should be forced into params.
    assert!(
        heater.parameters.get("hp_lockout_temp_c").is_none(),
        "hp_lockout_temp_c should be absent when no XML source"
    );
    assert!(
        heater.parameters.get("er_lockout_temp_c").is_none(),
        "er_lockout_temp_c should be absent when no XML source"
    );
}

#[test]
fn cz4a_ashp_fixture_preserves_single_stage_compressor_intent() {
    let xml = parity_fixture_xml("cz4a_ashp_hpwh");
    let defaults = repo_defaults();
    let mut building = parse_building(&xml).expect("fixture should parse");
    // Parity fixture does not carry Site/Latitude; inject a plausible CZ4A
    // coordinate (Baltimore) so the ASHRAE 152 duct-DSE path has the inputs
    // it now requires.
    building.site.latitude_deg.get_or_insert(39.29);
    building.site.longitude_deg.get_or_insert(-76.61);
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment");

    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("fixture should emit ASHP Heater");
    let cfg: HeatPumpHeaterConfig = heater
        .typed_config
        .as_ref()
        .expect("typed ASHP heater config")
        .typed()
        .expect("typed ASHP heater config should deserialize");

    assert_eq!(
        cfg.common.number_of_speeds, 1,
        "single-stage HPXML compressor must resolve to one speed"
    );
    assert!(
        heater.parameters.get("use_ideal_capacity").is_none(),
        "fixture should not force use_ideal_capacity through resolver params"
    );
}

#[test]
fn propane_storage_water_heater_resolves_fuel_and_ef_skin_loss() {
    let xml = minimal_xml(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <FuelType>propane</FuelType>
                <WaterHeaterType>storage water heater</WaterHeaterType>
                <Location>conditioned space</Location>
                <HotWaterTemperature>125.0</HotWaterTemperature>
                <EnergyFactor>0.59</EnergyFactor>
                <HeatingCapacity>36000</HeatingCapacity>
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
        .find(|s| s.name == "Gas Water Heater")
        .expect("should emit Gas Water Heater");

    let typed_cfg: GasWaterHeaterConfig = wh
        .typed_config
        .as_ref()
        .expect("typed gas water heater config")
        .typed()
        .expect("gas water heater typed config");
    assert_eq!(typed_cfg.fuel_type, FuelType::Propane);

    let env = make_env(20.0, 10.0);
    // The resolved spec's loop id is assigned at dwelling assembly (the loop
    // allocator); init requires it, so the test carries the id the allocator
    // would assign before init.
    let with_loop = GasWaterHeaterConfig {
        loop_id: Some(1),
        draw_flow_rate_kg_s: Some(0.0),
        draw_flow_rate_source: None,
        appliance_draw_flow_rate_source: None,
        pilot_power_w: Some(0.0),
        ..typed_cfg
    };
    let looped = hares_equipment::EquipmentConfig::from_typed(
        wh.name.clone(),
        "Gas Water Heater".to_string(),
        with_loop.clone(),
    )
    .expect("the looped config builds");
    let unscaled = hares_equipment::EquipmentConfig::from_typed(
        wh.name.clone(),
        "Gas Water Heater".to_string(),
        GasWaterHeaterConfig {
            skin_loss_fraction: Some(1.0),
            ..with_loop
        },
    )
    .expect("the unscaled comparison config builds");
    let registry = EquipmentRegistry::new();
    let mut eq = registry
        .create(&wh.name, looped.clone())
        .expect("equipment should create");
    eq.init(&looped, &env).expect("equipment should init");
    assert_eq!(eq.descriptor().fuel, FuelType::Propane);
    let mut unscaled_eq = registry
        .create(&wh.name, unscaled.clone())
        .expect("comparison equipment should create");
    unscaled_eq
        .init(&unscaled, &env)
        .expect("comparison equipment should init");

    // The explicit 100% comparison exposes the same post-step tank loss
    // without scaling. The HPXML EF 0.59 default must deliver exactly 64% of
    // it, not the 91% implied by the derived conversion efficiency. Both the
    // telemetry and zone port must carry that classified value.
    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, std::time::Duration::from_secs(60), &mut ports)
        .expect("the resolved gas water heater steps");
    let mut unscaled_ports = PortSlots::from_declarations(unscaled_eq.ports());
    unscaled_eq
        .step(
            &env,
            std::time::Duration::from_secs(60),
            &mut unscaled_ports,
        )
        .expect("the unscaled comparison steps");
    assert_eq!(eq.telemetry().get(tk::BURNER_POWER_W), Some(0.0));
    let unscaled_loss_w = unscaled_eq
        .telemetry()
        .get(tk::SKIN_LOSS_W)
        .expect("unscaled skin-loss telemetry");
    assert!(unscaled_loss_w > 0.0);
    let expected_jacket_w = unscaled_loss_w * 0.64;
    let telemetry_jacket_w = eq
        .telemetry()
        .get(tk::SKIN_LOSS_W)
        .expect("skin-loss telemetry");
    assert!((telemetry_jacket_w - expected_jacket_w).abs() < 1e-9);
    let port_jacket_w =
        ports.thermal[0].sensible_for_category(hares_types::ThermalCategory::JacketLoss);
    assert!((port_jacket_w - expected_jacket_w).abs() < 1e-9);
}

#[test]
fn natural_gas_tankless_water_heater_resolves_and_inits_as_gas() {
    let xml = minimal_xml(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                <Location>conditioned space</Location>
                <HeatingCapacity>20000</HeatingCapacity>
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
        .find(|s| s.name == "Gas Tankless Water Heater")
        .expect("should emit Gas Tankless Water Heater");

    let typed_cfg: TanklessWaterHeaterConfig = wh
        .typed_config
        .as_ref()
        .expect("typed tankless water heater config")
        .typed()
        .expect("tankless water heater typed config");
    assert_eq!(typed_cfg.fuel_type, FuelType::Gas);

    let env = make_env(20.0, 10.0);
    let eq = init_equipment(wh, &env);
    assert_eq!(eq.descriptor().fuel, FuelType::Gas);
}

#[test]
fn hpwh_heating_capacity_populates_compressor_power() {
    let xml = minimal_xml(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <FuelType>electricity</FuelType>
                <WaterHeaterType>heat pump water heater</WaterHeaterType>
                <HotWaterTemperature>125</HotWaterTemperature>
                <EnergyFactor>0.92</EnergyFactor>
                <TankVolume>50</TankVolume>
                <HeatingCapacity>4500</HeatingCapacity>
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
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("should emit Heat Pump Water Heater");

    let typed_cfg: HeatPumpWaterHeaterConfig = wh
        .typed_config
        .as_ref()
        .expect("typed hpwh config")
        .typed()
        .expect("hpwh typed config");
    // 4500 Btu/h converted to watts: 4500 * 0.29307107 ≈ 1318.82 W. The
    // HPXML <HeatingCapacity> on an HPWH is the compressor's thermal output.
    let expected_w = 4500.0_f64 * 0.293_071_07_f64;
    let actual_w = typed_cfg
        .compressor_power_w
        .expect("compressor_power_w must be populated");
    assert!(
        (actual_w - expected_w).abs() < 1e-4,
        "expected {expected_w} W, got {actual_w} W"
    );
    assert_eq!(
        typed_cfg.backup_element_power_w, None,
        "a declared HeatingCapacity must not populate the backup element field"
    );
    let params_w = wh
        .parameters
        .get("compressor_power_w")
        .and_then(|v| v.as_f64())
        .expect("compressor_power_w must be in parameters");
    assert!(
        (params_w - expected_w).abs() < 1e-4,
        "expected {expected_w} W in parameters, got {params_w} W"
    );
}

#[test]
fn low_power_hpwh_auto_detected_from_uef_without_hardcoded_presets() {
    let xml = minimal_xml(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <FuelType>electricity</FuelType>
                <WaterHeaterType>heat pump water heater</WaterHeaterType>
                <UniformEnergyFactor>4.9</UniformEnergyFactor>
                <TankVolume>66</TankVolume>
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
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("should emit Heat Pump Water Heater");

    let typed_cfg: HeatPumpWaterHeaterConfig = wh
        .typed_config
        .as_ref()
        .expect("typed hpwh config")
        .typed()
        .expect("hpwh typed config");

    // Auto-detection: UEF >= 4.9 sets low_power_hpwh and passes UEF through.
    assert_eq!(
        typed_cfg.low_power_hpwh,
        Some(true),
        "UEF 4.9 must auto-detect low_power_hpwh"
    );
    assert!(
        (typed_cfg.uniform_energy_factor.unwrap() - 4.9).abs() < 1e-9,
        "UEF must be passed through to config"
    );

    // Parser must NOT hardcode manufacturer-specific preset values (cop=4.2,
    // setpoint=60°C, hp_only_mode=true, TV=51.67°C). Those are OCHRE's
    // ResStock-specific sentinel values for one 120V SKU; HARES derives cop
    // from UEF and lets init_typed blending handle the low-power transition.
    assert!(
        typed_cfg.hp_only_mode.is_none(),
        "hp_only_mode must not be auto-set by parser"
    );
    // UEF=4.9 → cop = HPWH_UEF_TO_COP * 4.9 ≈ 5.755
    let cop = typed_cfg.cop.expect("cop must be set from UEF");
    assert!(
        (cop - 5.755).abs() < 0.01,
        "cop must be derived from UEF (HPWH_UEF_TO_COP * 4.9 ≈ 5.755), got {cop}"
    );
    // setpoint_c is absent from the XML and must not be silently substituted.
    assert!(
        typed_cfg.setpoint_c.is_none(),
        "setpoint_c must not be silently substituted when absent from HPXML"
    );
    assert!(
        typed_cfg.compressor_power_w.is_none(),
        "compressor_power_w must not be hardcoded by parser"
    );
}

/// Regression: high-UEF HPWH (5.5, a realistic non-boundary value) must NOT
/// exhibit the hardcoded-preset discontinuity (cop=4.2, setpoint=60°C, etc.)
/// that affected the `>= 4.9` parser branch before the fix. cop must be
/// derived from UEF continuously, and transition blending is handled by
/// init_typed — the parser only extracts data from HPXML.
#[test]
fn high_uef_hpwh_cop_derived_from_uef_not_hardcoded() {
    let xml = minimal_xml(
        r#"<Systems><WaterHeating>
            <WaterHeatingSystem>
                <FuelType>electricity</FuelType>
                <WaterHeaterType>heat pump water heater</WaterHeaterType>
                <UniformEnergyFactor>5.5</UniformEnergyFactor>
                <TankVolume>66</TankVolume>
                <HotWaterTemperature units="C">50.0</HotWaterTemperature>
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
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("should emit Heat Pump Water Heater");

    let typed_cfg: HeatPumpWaterHeaterConfig = wh
        .typed_config
        .as_ref()
        .expect("typed hpwh config")
        .typed()
        .expect("hpwh typed config");

    assert_eq!(
        typed_cfg.low_power_hpwh,
        Some(true),
        "UEF 5.5 must auto-detect"
    );
    assert!(
        (typed_cfg.uniform_energy_factor.unwrap() - 5.5).abs() < 1e-9,
        "UEF must be passed through"
    );

    // UEF=5.5 → cop = HPWH_UEF_TO_COP * 5.5 ≈ 6.460
    let cop = typed_cfg.cop.expect("cop must be set from UEF");
    assert!(
        (cop - 6.460).abs() < 0.01,
        "cop must be derived from UEF ({cop}), NOT hardcoded to 4.2"
    );

    // setpoint_c from HPXML HotWaterTemperature (50.0°C) must be preserved.
    assert!(
        (typed_cfg.setpoint_c.unwrap() - 50.0).abs() < 1e-3,
        "HPXML HotWaterTemperature must be preserved"
    );

    // No hardcoded presets.
    assert!(typed_cfg.hp_only_mode.is_none());
    assert!(typed_cfg.compressor_power_w.is_none());
}

// ===========================================================================
// Regression tests for ticket #079: propane / oil furnaces and boilers
// ===========================================================================

#[test]
fn propane_furnace_resolves_to_gas_furnace_config_with_propane_fuel() {
    let xml = minimal_xml(
        r#"<Systems><HVAC>
            <HeatingSystem>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>propane</HeatingSystemFuel>
                <HeatingCapacity>36000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                    <Units>AFUE</Units>
                    <Value>0.80</Value>
                </AnnualHeatingEfficiency>
            </HeatingSystem>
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
    .expect("propane furnace should resolve without error");

    let furnace = specs
        .iter()
        .find(|s| s.name == "Gas Furnace")
        .expect("propane furnace should map to 'Gas Furnace' equipment");

    assert_eq!(
        furnace.fuel_type,
        FuelType::Propane,
        "fuel_type on the spec must be Propane for downstream emission accounting"
    );

    let typed_cfg: GasFurnaceConfig = furnace
        .typed_config
        .as_ref()
        .expect("GasFurnaceConfig typed config must be present")
        .typed()
        .expect("typed config must deserialise to GasFurnaceConfig");
    let _ = typed_cfg; // structure check is sufficient
}

#[test]
fn fuel_oil_2_boiler_resolves_to_gas_boiler_config_with_oil_fuel() {
    let xml = minimal_xml(
        r#"<Systems><HVAC>
            <HeatingSystem>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingSystemFuel>fuel oil 2</HeatingSystemFuel>
                <HeatingCapacity>60000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                    <Units>AFUE</Units>
                    <Value>0.85</Value>
                </AnnualHeatingEfficiency>
            </HeatingSystem>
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
    .expect("fuel oil 2 boiler should resolve without error");

    let boiler = specs
        .iter()
        .find(|s| s.name == "Gas Boiler")
        .expect("fuel oil 2 boiler should map to 'Gas Boiler' equipment");

    assert_eq!(
        boiler.fuel_type,
        FuelType::Oil,
        "fuel_type on the spec must be Oil for downstream emission accounting"
    );

    let typed_cfg: GasBoilerConfig = boiler
        .typed_config
        .as_ref()
        .expect("GasBoilerConfig typed config must be present")
        .typed()
        .expect("typed config must deserialise to GasBoilerConfig");
    let _ = typed_cfg;
}

// ---------------------------------------------------------------------------
// ChargeDefectRatio propagation into typed configs
// ---------------------------------------------------------------------------

/// A -10% charge defect on a CoolingSystem must propagate into the typed
/// `CentralAirConditionerConfig` field `charge_defect_ratio`.
#[test]
fn charge_defect_ratio_propagates_to_central_ac_typed_config() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
            <extension>
                <ChargeDefectRatio>-0.10</ChargeDefectRatio>
            </extension>
        </CoolingSystem></HVAC></Systems>"#,
    );
    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");
    assert_eq!(
        ac.parameters
            .get("charge_defect_ratio")
            .and_then(|v| v.as_f64()),
        Some(-0.10)
    );
    let typed_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("CentralAirConditionerConfig");
    assert!(typed_cfg.charge_defect_ratio.is_some());
    assert!((typed_cfg.charge_defect_ratio.unwrap() - (-0.10)).abs() < 1e-12);
}

/// A -10% charge defect on a HeatPump must propagate into the typed
/// `HeatPumpHeaterConfig` field `charge_defect_ratio`.
#[test]
fn charge_defect_ratio_propagates_to_heat_pump_heater_typed_config() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <CompressorType>single stage</CompressorType>
            <HeatingCapacity>36000</HeatingCapacity>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
            <extension><ChargeDefectRatio>-0.10</ChargeDefectRatio></extension>
        </HeatPump></HVAC></Systems>"#,
    );
    let specs = resolve(&xml);
    let heater = specs
        .iter()
        .find(|s| s.name == "ASHP Heater")
        .expect("should emit ASHP Heater");
    let typed_cfg: HeatPumpHeaterConfig = heater
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("HeatPumpHeaterConfig");
    assert!(typed_cfg.common.charge_defect_ratio.is_some());
    assert!((typed_cfg.common.charge_defect_ratio.unwrap() - (-0.10)).abs() < 1e-12);
}

/// A -10% charge defect on a HeatPump must propagate into the typed
/// `HeatPumpCoolerConfig` field `charge_defect_ratio`.
#[test]
fn charge_defect_ratio_propagates_to_heat_pump_cooler_typed_config() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <CompressorType>single stage</CompressorType>
            <HeatingCapacity>36000</HeatingCapacity>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
            <extension><ChargeDefectRatio>-0.10</ChargeDefectRatio></extension>
        </HeatPump></HVAC></Systems>"#,
    );
    let specs = resolve(&xml);
    let cooler = specs
        .iter()
        .find(|s| s.name == "ASHP Cooler")
        .expect("should emit ASHP Cooler");
    let typed_cfg: HeatPumpCoolerConfig = cooler
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("HeatPumpCoolerConfig");
    assert!(typed_cfg.common.charge_defect_ratio.is_some());
    assert!((typed_cfg.common.charge_defect_ratio.unwrap() - (-0.10)).abs() < 1e-12);
}

/// A zero charge defect ratio must result in no correction.
#[test]
fn zero_charge_defect_ratio_stored_as_some_zero() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
            <extension><ChargeDefectRatio>0.0</ChargeDefectRatio></extension>
        </CoolingSystem></HVAC></Systems>"#,
    );
    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");
    let typed_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("CentralAirConditionerConfig");
    assert!(typed_cfg.charge_defect_ratio.is_some());
    assert!(typed_cfg.charge_defect_ratio.unwrap().abs() < 1e-12);
}

/// When ChargeDefectRatio is absent, the typed config field must be None.
#[test]
fn absent_charge_defect_ratio_gives_none() {
    let xml = minimal_xml(
        r#"<Systems><HVAC><CoolingSystem>
            <CoolingSystemType>central air conditioner</CoolingSystemType>
            <CoolingCapacity>36000</CoolingCapacity>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>14.0</Value></AnnualCoolingEfficiency>
        </CoolingSystem></HVAC></Systems>"#,
    );
    let specs = resolve(&xml);
    let ac = specs
        .iter()
        .find(|s| s.name == "Air Conditioner")
        .expect("should emit Air Conditioner");
    let typed_cfg: CentralAirConditionerConfig = ac
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("CentralAirConditionerConfig");
    assert!(typed_cfg.charge_defect_ratio.is_none());
}

// ---------------------------------------------------------------------------
// Multi-HVAC fixture tests (T-0015)
// ---------------------------------------------------------------------------

/// Load an HPXML fixture from the curated `ochre_samples` directory.
fn ochre_fixture_xml(fixture_name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures")
        .join("hpxml")
        .join("ochre_samples")
        .join(fixture_name);
    std::fs::read_to_string(path).expect("fixture should be readable")
}

fn resolve_ochre_fixture(fixture_name: &str) -> Vec<hares_input::EquipmentSpec> {
    let xml = ochre_fixture_xml(fixture_name);
    let building = parse_building(&xml).expect("should parse");
    let defaults = repo_defaults();
    resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed")
}

#[test]
fn multi_hvac_fixture_parses_7_heating_systems() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let heaters: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Gas Furnace"
                    | "Electric Furnace"
                    | "Gas Boiler"
                    | "Electric Boiler"
                    | "Electric Baseboard"
                    | "Ideal HVAC"
                    | "ASHP Heater"
                    | "MSHP Heater"
                    | "GSHP Heater"
            )
        })
        .collect();

    assert!(
        heaters.len() >= 7,
        "expected at least 7 heating equipment specs, got {}: {:?}",
        heaters.len(),
        heaters.iter().map(|s| &s.name).collect::<Vec<_>>()
    );

    let heater_names: Vec<&str> = heaters.iter().map(|s| s.name.as_str()).collect();
    for expected in [
        "Gas Furnace",
        "Electric Furnace",
        "Gas Boiler",
        "Electric Boiler",
        "Electric Baseboard",
        "ASHP Heater",
        "GSHP Heater",
        "MSHP Heater",
    ] {
        assert!(
            heater_names.contains(&expected),
            "missing expected heating equipment: {expected}. Found: {heater_names:?}"
        );
    }
}

#[test]
fn multi_hvac_fixture_parses_3_cooling_systems() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let coolers: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Air Conditioner" | "Room AC" | "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler"
            )
        })
        .collect();

    assert!(
        coolers.len() >= 3,
        "expected at least 3 cooling equipment specs, got {}: {:?}",
        coolers.len(),
        coolers.iter().map(|s| &s.name).collect::<Vec<_>>()
    );

    let cooler_names: Vec<&str> = coolers.iter().map(|s| s.name.as_str()).collect();
    for expected in [
        "Air Conditioner",
        "Room AC",
        "ASHP Cooler",
        "GSHP Cooler",
        "MSHP Cooler",
    ] {
        assert!(
            cooler_names.contains(&expected),
            "missing expected cooling equipment: {expected}. Found: {cooler_names:?}"
        );
    }
}

#[test]
fn multi_hvac_fixture_parses_3_heat_pumps() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let hp_heaters: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "ASHP Heater" | "MSHP Heater" | "GSHP Heater"
            )
        })
        .collect();
    assert_eq!(
        hp_heaters.len(),
        3,
        "expected 3 heat pump heater specs, got {}",
        hp_heaters.len()
    );

    let hp_coolers: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler"
            )
        })
        .collect();
    assert_eq!(
        hp_coolers.len(),
        3,
        "expected 3 heat pump cooler specs, got {}",
        hp_coolers.len()
    );
}

#[test]
fn multi_hvac_primary_heating_designated() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    // PrimaryHeatingSystem idref='HeatPump3' — the mini-split heat pump.
    let primary_heaters: Vec<_> = specs
        .iter()
        .filter(|s| s.primary_role.as_deref() == Some("heating"))
        .collect();

    assert_eq!(
        primary_heaters.len(),
        1,
        "expected exactly 1 primary heating spec, got {}: {:?}",
        primary_heaters.len(),
        primary_heaters.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert_eq!(
        primary_heaters[0].name, "MSHP Heater",
        "expected mini-split heat pump heater as primary"
    );
    assert_eq!(
        primary_heaters[0].system_id.as_deref(),
        Some("HeatPump3"),
        "primary heating system_id should be HeatPump3"
    );
}

#[test]
fn multi_hvac_primary_cooling_designated() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    // PrimaryCoolingSystem idref='HeatPump3' — the mini-split heat pump.
    let primary_coolers: Vec<_> = specs
        .iter()
        .filter(|s| s.primary_role.as_deref() == Some("cooling"))
        .collect();

    assert_eq!(
        primary_coolers.len(),
        1,
        "expected exactly 1 primary cooling spec, got {}: {:?}",
        primary_coolers.len(),
        primary_coolers.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert_eq!(
        primary_coolers[0].name, "MSHP Cooler",
        "expected mini-split heat pump cooler as primary"
    );
    assert_eq!(
        primary_coolers[0].system_id.as_deref(),
        Some("HeatPump3"),
        "primary cooling system_id should be HeatPump3"
    );
}

#[test]
fn multi_hvac_non_primary_systems_not_designated() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let non_primary_heaters: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Gas Furnace"
                    | "Electric Furnace"
                    | "Gas Boiler"
                    | "Electric Boiler"
                    | "Electric Baseboard"
                    | "ASHP Heater"
                    | "GSHP Heater"
            )
        })
        .collect();

    for spec in non_primary_heaters {
        assert!(
            spec.primary_role.as_deref() != Some("heating"),
            "non-primary heater {} should not have primary_role='heating'",
            spec.name,
        );
    }
}

#[test]
fn multi_hvac_fuel_types_correct() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    let find = |name: &str| -> &hares_input::EquipmentSpec {
        specs
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("spec '{name}' not found"))
    };

    // Electric resistance furnace (HeatingSystem1 — electric furnace)
    assert_eq!(find("Electric Furnace").fuel_type, FuelType::Electric);
    // Gas furnace (HeatingSystem2 — natural gas)
    assert_eq!(find("Gas Furnace").fuel_type, FuelType::Gas);
    // Electric boiler (HeatingSystem3 — electricity)
    assert_eq!(find("Electric Boiler").fuel_type, FuelType::Electric);
    // Gas boiler (HeatingSystem4 — natural gas)
    assert_eq!(find("Gas Boiler").fuel_type, FuelType::Gas);
    // Electric baseboard (HeatingSystem5 — ElectricResistance)
    assert_eq!(find("Electric Baseboard").fuel_type, FuelType::Electric);
}

#[test]
fn multi_hvac_capacity_aggregation_not_double_counted() {
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    // Each HeatingSystem has HeatingCapacity=6400 BTU/h = 1875 W (approx).
    // Three CoolingSystem with CoolingCapacity varying.
    // Verify distinct system_ids for each source element — no double-counting.
    let heater_ids: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Gas Furnace"
                    | "Electric Furnace"
                    | "Gas Boiler"
                    | "Electric Boiler"
                    | "Electric Baseboard"
            )
        })
        .filter_map(|s| s.system_id.as_deref())
        .collect();

    assert_eq!(
        heater_ids.len(),
        7,
        "expected 7 distinct HeatingSystem specs, got {}",
        heater_ids.len()
    );

    // Verify no duplicate system IDs among heating systems.
    let mut deduped = heater_ids.clone();
    deduped.sort();
    deduped.dedup();
    assert_eq!(
        heater_ids.len(),
        deduped.len(),
        "duplicate system IDs found among heating systems: {heater_ids:?}"
    );
}

#[test]
fn multi_hvac_fixture_parses_reasonably_overall() {
    // Integration: full parse_building → validate → resolve pipeline.
    let specs = resolve_ochre_fixture("base-hvac-multiple.xml");

    // 7 HeatingSystem + 3 CoolingSystem + 3 HeatPump × 2 = 16 specs minimum
    // (plus potential auxiliary equipment like dehumidifiers)
    assert!(
        specs.len() >= 16,
        "expected at least 16 HVAC equipment specs, got {}",
        specs.len()
    );

    // Verify no errored out — each spec is present and named.
    for spec in &specs {
        assert!(!spec.name.is_empty(), "spec has empty name");
    }
}

// ===========================================================================
// Multi-WH fixture tests (T-0016)
// ===========================================================================

#[test]
fn multi_wh_fixture_parses_6_water_heaters() {
    let specs = resolve_ochre_fixture("base-dhw-multiple.xml");

    let water_heaters: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Electric Resistance Water Heater"
                    | "Gas Water Heater"
                    | "Heat Pump Water Heater"
                    | "Tankless Water Heater"
                    | "Gas Tankless Water Heater"
                    | "Indirect Tank"
            )
        })
        .collect();

    assert_eq!(
        water_heaters.len(),
        6,
        "expected 6 water heater specs, got {}: {:?}",
        water_heaters.len(),
        water_heaters.iter().map(|s| &s.name).collect::<Vec<_>>()
    );

    let wh_names: Vec<&str> = water_heaters.iter().map(|s| s.name.as_str()).collect();
    for expected in [
        "Electric Resistance Water Heater",
        "Gas Water Heater",
        "Heat Pump Water Heater",
        "Tankless Water Heater",
        "Gas Tankless Water Heater",
        "Indirect Tank",
    ] {
        assert!(
            wh_names.contains(&expected),
            "missing expected water heater: {expected}. Found: {wh_names:?}"
        );
    }
}

#[test]
fn multi_wh_fuel_types_correct() {
    let specs = resolve_ochre_fixture("base-dhw-multiple.xml");

    // System 1: electric resistance
    let er = specs
        .iter()
        .find(|s| s.name == "Electric Resistance Water Heater")
        .expect("Electric Resistance Water Heater not found");
    assert_eq!(er.fuel_type, FuelType::Electric);

    // System 2: gas storage
    let gs = specs
        .iter()
        .find(|s| s.name == "Gas Water Heater")
        .expect("Gas Water Heater not found");
    assert_eq!(gs.fuel_type, FuelType::Gas);

    // System 3: HPWH
    let hp = specs
        .iter()
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("Heat Pump Water Heater not found");
    assert_eq!(hp.fuel_type, FuelType::Electric);

    // System 4: electric tankless
    let et = specs
        .iter()
        .find(|s| s.name == "Tankless Water Heater")
        .expect("Tankless Water Heater not found");
    assert_eq!(et.fuel_type, FuelType::Electric);

    // System 5: gas tankless
    let gt = specs
        .iter()
        .find(|s| s.name == "Gas Tankless Water Heater")
        .expect("Gas Tankless Water Heater not found");
    assert_eq!(gt.fuel_type, FuelType::Gas);

    // System 6: indirect tank (no FuelType in HPXML — defaulted to Gas)
    let it = specs
        .iter()
        .find(|s| s.name == "Indirect Tank")
        .expect("Indirect Tank not found");
    assert_eq!(it.fuel_type, FuelType::Gas);
}

#[test]
fn multi_wh_tank_volumes_and_setpoints_independent() {
    let specs = resolve_ochre_fixture("base-dhw-multiple.xml");

    // System 1: electric resistance, 40 gal, EF=0.95, setpoint 125°F
    let er: ElectricResistanceWaterHeaterConfig = specs
        .iter()
        .find(|s| s.name == "Electric Resistance Water Heater")
        .expect("ER WH not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("ElectricResistanceWaterHeaterConfig");

    // 40 gal * 0.9 (electric volume correction) → 36 gal → 0.13627 m³
    let expected_er_vol = 40.0 * 0.9 * 0.003_785_411_784;
    assert!(
        (er.tank_volume_m3.unwrap() - expected_er_vol).abs() < 1e-6,
        "ER WH tank volume mismatch"
    );
    assert!((er.energy_factor.unwrap() - 0.95).abs() < 1e-9);
    assert!((er.setpoint_c.unwrap() - 51.6666667).abs() < 0.01); // 125°F

    // System 2: gas storage, 50 gal, EF=0.59, RE=0.76, setpoint 125°F
    let gs: GasWaterHeaterConfig = specs
        .iter()
        .find(|s| s.name == "Gas Water Heater")
        .expect("Gas WH not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("GasWaterHeaterConfig");

    let expected_gs_vol = 50.0 * 0.95 * 0.003_785_411_784;
    assert!(
        (gs.tank_volume_m3.unwrap() - expected_gs_vol).abs() < 1e-6,
        "Gas WH tank volume mismatch"
    );
    assert!((gs.energy_factor.unwrap() - 0.59).abs() < 1e-9);
    assert!((gs.setpoint_c.unwrap() - 51.6666667).abs() < 0.01);

    // System 3: HPWH, 80 gal, EF=2.3, setpoint 125°F
    let hp: HeatPumpWaterHeaterConfig = specs
        .iter()
        .find(|s| s.name == "Heat Pump Water Heater")
        .expect("HPWH not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("HeatPumpWaterHeaterConfig");

    let expected_hp_vol = 80.0 * 0.9 * 0.003_785_411_784;
    assert!(
        (hp.tank_volume_m3.unwrap() - expected_hp_vol).abs() < 1e-6,
        "HPWH tank volume mismatch"
    );
    assert!((hp.setpoint_c.unwrap() - 51.6666667).abs() < 0.01);

    // System 4: electric tankless, no tank, EF=0.99
    let et: TanklessWaterHeaterConfig = specs
        .iter()
        .find(|s| s.name == "Tankless Water Heater")
        .expect("Tankless WH not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("TanklessWaterHeaterConfig");

    assert!((et.energy_factor.unwrap() - 0.99).abs() < 1e-9);
    assert!((et.setpoint_c.unwrap() - 51.6666667).abs() < 0.01);

    // System 5: gas tankless, no tank, EF=0.82
    let gt: TanklessWaterHeaterConfig = specs
        .iter()
        .find(|s| s.name == "Gas Tankless Water Heater")
        .expect("Gas Tankless WH not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("TanklessWaterHeaterConfig");

    assert!((gt.energy_factor.unwrap() - 0.82).abs() < 1e-9);
    assert!((gt.setpoint_c.unwrap() - 51.6666667).abs() < 0.01);

    // System 6: indirect tank, 50 gal
    let it: IndirectTankConfig = specs
        .iter()
        .find(|s| s.name == "Indirect Tank")
        .expect("Indirect Tank not found")
        .typed_config
        .as_ref()
        .expect("typed config")
        .typed()
        .expect("IndirectTankConfig");

    let expected_it_vol = 50.0 * 0.95 * 0.003_785_411_784;
    assert!(
        (it.tank_volume_m3.unwrap() - expected_it_vol).abs() < 1e-6,
        "Indirect tank volume mismatch"
    );
    assert!((it.setpoint_c.unwrap() - 51.6666667).abs() < 0.01);
}

#[test]
fn multi_wh_no_duplicate_system_ids() {
    let specs = resolve_ochre_fixture("base-dhw-multiple.xml");

    let wh_system_ids: Vec<_> = specs
        .iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "Electric Resistance Water Heater"
                    | "Gas Water Heater"
                    | "Heat Pump Water Heater"
                    | "Tankless Water Heater"
                    | "Gas Tankless Water Heater"
                    | "Indirect Tank"
            )
        })
        .filter_map(|s| s.system_id.as_deref())
        .collect();

    assert_eq!(
        wh_system_ids.len(),
        6,
        "expected 6 distinct WH system IDs, got {}",
        wh_system_ids.len()
    );

    let mut deduped = wh_system_ids.clone();
    deduped.sort();
    deduped.dedup();
    assert_eq!(
        wh_system_ids.len(),
        deduped.len(),
        "duplicate WH system IDs found: {wh_system_ids:?}"
    );
}

#[test]
fn multi_wh_fixture_parses_reasonably_overall() {
    // Integration: full parse_building → validate → resolve pipeline
    // verifies no water heater is silently dropped.
    let specs = resolve_ochre_fixture("base-dhw-multiple.xml");

    // base-dhw-multiple.xml has 6 WaterHeatingSystem + 1 HeatingSystem (boiler)
    // for the indirect tank's RelatedHVACSystem. Plus appliances (clothes washer,
    // dryer, dishwasher, refrigerator, cooking range, oven) and lighting.
    // All specs should be non-empty and well-named.
    assert!(
        specs.len() >= 6,
        "expected at least 6 equipment specs, got {}",
        specs.len()
    );

    for spec in &specs {
        assert!(!spec.name.is_empty(), "spec has empty name");
    }

    // Ensure no error spec was emitted for ambiguous "Water Heating" class.
    let water_heating_err = specs.iter().any(|s| s.name == "Water Heating");
    assert!(
        !water_heating_err,
        "error spec 'Water Heating' should not be emitted for this fixture"
    );
}

// ===========================================================================
// Multifamily building type tests (T-0020)
// ===========================================================================

/// The simplest multifamily fixture must report `residential_facility_type`
/// as "apartment unit", not "single-family detached".
#[test]
fn multifamily_fixture_identifies_as_apartment_unit_not_single_family() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture should parse");

    assert_eq!(
        building.residential_facility_type.as_deref(),
        Some("apartment unit"),
        "multifamily fixture must have residential_facility_type = 'apartment unit'"
    );

    let not_single_family = building
        .residential_facility_type
        .as_deref()
        .is_none_or(|t| t != "single-family detached");
    assert!(
        not_single_family,
        "multifamily fixture must not identify as single-family detached"
    );
}

/// The shared boiler multifamily fixture must parse and resolve equipment
/// without error. The boiler system has `IsSharedSystem=true`.
#[test]
fn multifamily_shared_boiler_fixture_resolves_equipment() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily-shared-boiler-only-baseboard.xml");
    let building = parse_building(&xml).expect("shared boiler fixture should parse");

    assert_eq!(
        building.residential_facility_type.as_deref(),
        Some("apartment unit"),
        "shared boiler fixture must have residential_facility_type = 'apartment unit'"
    );

    let defaults = repo_defaults();
    let specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &defaults,
        None,
        &mut Vec::new(),
    )
    .expect("shared boiler fixture should resolve equipment");

    let gas_boiler = specs
        .iter()
        .find(|s| s.name == "Gas Boiler")
        .expect("shared boiler fixture should emit a Gas Boiler");
    assert_eq!(
        gas_boiler.fuel_type,
        FuelType::Gas,
        "shared boiler should have natural gas fuel"
    );

    // The shared boiler fixture omits HeatingCapacity, so typed_config
    // is None (autosize_heating is set). The resolver succeeds without error.
    if let Some(typed_cfg) = gas_boiler.typed_config.as_ref() {
        let cfg: GasBoilerConfig = typed_cfg.typed().expect("GasBoilerConfig");
        assert!(
            (cfg.afue - 0.92).abs() < 1e-12,
            "shared boiler AFUE should be 0.92, got {:.4}",
            cfg.afue
        );
    } else {
        // No HeatingCapacity → autosize_heating flag is set → typed_config deferred.
        // This is expected for the shared boiler fixture.
    }

    let electric_wh = specs
        .iter()
        .find(|s| s.name == "Electric Resistance Water Heater")
        .expect("shared boiler fixture should also have a water heater");
    assert_eq!(
        electric_wh.fuel_type,
        FuelType::Electric,
        "shared boiler fixture water heater should be electric"
    );
}

/// Multifamily fixtures with "other housing unit" walls must not produce
/// false exterior adjacency. The `ExteriorAdjacentTo="other housing unit"`
/// label becomes an explicit `ZoneRef::Adiabatic` endpoint and resolves to
/// the owning zone only during boundary conversion.
#[test]
fn multifamily_fixture_zone_adjacent_to_other_housing_unit_is_adiabatic() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture should parse");

    // The fixture has Wall2 with ExteriorAdjacentTo="other housing unit".
    // This boundary must be present and must NOT have an exterior zone.
    let wall2 = building
        .boundaries
        .iter()
        .find(|bd| bd.id.contains("Wall2"))
        .expect("Wall2 (other housing unit wall) should be present");

    // The "other housing unit" adjacency stays an explicit adiabatic
    // endpoint, distinct from a same-key modelled zone pair.
    assert_eq!(
        wall2.interior,
        ZoneRef::modelled("conditioned"),
        "Wall2 interior must be the conditioned zone"
    );
    assert_eq!(
        wall2.exterior,
        ZoneRef::Adiabatic,
        "Wall2 exterior must be the explicit adiabatic condition"
    );
    for bd in &building.boundaries {
        assert!(
            !matches!(bd.interior, ZoneRef::Other(_)) && !matches!(bd.exterior, ZoneRef::Other(_)),
            "boundary '{}' carries an unrecognised zone endpoint",
            bd.id
        );
    }
}

/// The multifamily fixture with "other housing unit" walls must produce
/// exactly one conditioned zone — HARES currently models the entire unit
/// as a single thermal zone.
#[test]
fn multifamily_fixture_produces_single_conditioned_zone() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture should parse");

    let conditioned_zones: Vec<_> = building
        .zones
        .iter()
        .filter(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .collect();

    assert_eq!(
        conditioned_zones.len(),
        1,
        "multifamily fixture should produce exactly 1 conditioned zone, got {}",
        conditioned_zones.len()
    );

    let zone = &conditioned_zones[0];
    assert!(
        zone.floor_area_m2.is_some(),
        "conditioned zone should have floor area"
    );
}

/// Dropping a genuinely declared Attic/Garage/Foundation zone with no floor area,
/// no ducts, and no touching surfaces must leave a diagnostic naming it (whereas
/// non-cavity `<BelowApartment/>` / `<AboveApartment/>` declarations produce no zone
/// and no warning).
#[test]
fn dropped_empty_declared_zone_is_reported() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml").replacen(
        "<BelowApartment/>",
        "<Attic><Vented>true</Vented></Attic>",
        1,
    );
    let building = parse_building(&xml).expect("fixture with empty Attic parses");
    assert_eq!(
        building.zones.len(),
        1,
        "only the conditioned zone survives after pruning the empty Attic"
    );

    let report = building
        .parse_warnings
        .iter()
        .map(|w| w.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        report.contains("Attic1"),
        "a declared Attic (<Attic><Vented>true</Vented></Attic>) with no floor area, no ducts \
         and no touching surfaces was pruned by zones.retain with no diagnostic. warnings: {report:?}"
    );
}

/// The committed multifamily fixture's non-cavity declarations (a
/// below-apartment attic, an above-apartment foundation) must produce no
/// phantom zones and no dropped-zone warnings: they name no thermal zone by
/// design.
#[test]
fn multifamily_non_cavity_declarations_produce_no_phantom_zones_or_warnings() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture should parse");
    assert!(
        !building
            .zones
            .iter()
            .any(|z| matches!(z.kind, SpaceKind::Attic | SpaceKind::Foundation)),
        "the below-apartment attic and above-apartment foundation name no zones"
    );
    assert!(
        building
            .parse_warnings
            .iter()
            .all(|w| !w.message.contains("empty declared zone")
                && !w.message.contains("no Foundation thermal zone")),
        "the non-cavity declarations must not warn: {:?}",
        building.parse_warnings
    );
}

/// The real fixture corpus carries several non-cavity declaration shapes.
/// None is a genuinely empty thermal-zone declaration, so the production
/// parse must not report a dropped zone for any of them.
#[test]
fn committed_fixtures_do_not_report_dropped_empty_zones() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures");
    let mut fixtures = Vec::new();
    collect_xml_fixtures(&root, &mut fixtures);
    collect_xml_fixtures(
        &root
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("data/examples"),
        &mut fixtures,
    );
    assert!(!fixtures.is_empty(), "the fixture corpus must not be empty");

    let mut reported = Vec::new();
    for fixture in fixtures {
        let xml = std::fs::read_to_string(&fixture).expect("fixture should be readable");
        let Ok(building) = hares_input::hpxml::parse_hpxml_str(&xml) else {
            continue;
        };
        reported.extend(
            building
                .parse_warnings
                .iter()
                .filter(|warning| {
                    warning.message.contains("empty declared zone")
                        || warning.message.contains("no Foundation thermal zone")
                })
                .map(|warning| format!("{}: {}", fixture.display(), warning.message)),
        );
    }
    assert!(
        reported.is_empty(),
        "committed fixtures must not gain dropped-zone warnings:\n{}",
        reported.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Multifamily party surfaces and party-wall doors
// ---------------------------------------------------------------------------

/// Load a committed ResStock building fixture by building id.
fn resstock_fixture_xml(bldg_id: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures")
        .join("resstock")
        .join("2025.1")
        .join(bldg_id)
        .join("home.xml");
    std::fs::read_to_string(path).expect("fixture should be readable")
}

/// The LUT name a boundary resolves to: its explicit stamp when the parser
/// classified it, else the 4-argument resolver against the defaults' LUT.
fn resolved_boundary_name(
    building: &hares_input::Building,
    defaults: &DefaultsStore,
    id: &str,
) -> Option<String> {
    let lut = defaults
        .envelope_lut()
        .expect("the defaults tree carries the envelope LUT");
    let bd = building
        .boundaries
        .iter()
        .find(|b| b.id == id)
        .unwrap_or_else(|| panic!("'{id}' is in the parsed boundaries"));
    let legacy_type = |zone_ref: &ZoneRef| match zone_ref {
        ZoneRef::Modelled(key) => match key.0.as_str() {
            "conditioned" => Some(ZoneType::Conditioned),
            "attic" => Some(ZoneType::Attic),
            "garage" => Some(ZoneType::Garage),
            "foundation" => Some(ZoneType::Foundation),
            _ => None,
        },
        ZoneRef::Outdoor => Some(ZoneType::Outdoor),
        ZoneRef::Ground => Some(ZoneType::Ground),
        ZoneRef::Adiabatic => Some(ZoneType::Adjacent),
        ZoneRef::Other(raw) => Some(ZoneType::Other(raw.clone())),
    };
    let interior = legacy_type(&bd.interior);
    let exterior = legacy_type(&bd.exterior);
    bd.lut_boundary_name.clone().or_else(|| {
        lut.resolve_name(
            &bd.boundary_type,
            interior.as_ref(),
            exterior.as_ref(),
            bd.floor_or_ceiling,
        )
        .map(str::to_string)
    })
}

/// Party surfaces must resolve to their adjacent (adiabatic) construction,
/// not to the same-zone furniture row.
#[test]
fn multifamily_party_surfaces_use_the_adjacent_construction() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture parses");
    let defaults = repo_defaults();

    for (id, expected) in [
        ("Wall2", "Adjacent Wall"),
        ("Floor1", "Adjacent Floor"),
        ("Floor2", "Adjacent Ceiling"),
    ] {
        assert_eq!(
            resolved_boundary_name(&building, &defaults, id).as_deref(),
            Some(expected),
            "{id} must resolve to {expected}; it currently takes the same-zone furniture row"
        );
    }
}

/// The resolved mass must be the adjacent row's stack, not the furniture row.
#[test]
fn multifamily_party_surface_mass_matches_the_adjacent_rows() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let building = parse_building(&xml).expect("multifamily fixture parses");
    let defaults = repo_defaults();
    let lut = defaults
        .envelope_lut()
        .expect("the defaults tree carries the envelope LUT");

    let capacitance = |id: &str| -> f64 {
        let bd = building
            .boundaries
            .iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("'{id}' is in the parsed boundaries"));
        let name = resolved_boundary_name(&building, &defaults, id)
            .unwrap_or_else(|| panic!("'{id}' resolves a LUT name"));
        let row = lut
            .lookup(
                &name,
                bd.construction_type.as_deref(),
                bd.finish_type.as_deref(),
                bd.insulation_details.as_deref(),
                bd.assembly_r_value_m2_k_w,
            )
            .unwrap_or_else(|err| panic!("'{id}' matches a LUT row: {err}"));
        row.layers
            .iter()
            .map(|l| l.capacitance_kj_m2_k)
            .sum::<f64>()
    };

    let wall = capacitance("Wall2");
    assert!(
        (wall - 39.156_757_993).abs() < 1e-6,
        "party wall mass must be the Adjacent Wall/WoodStud stack (39.156758 kJ/m2K), got {wall}"
    );
    let floor = capacitance("Floor1");
    assert!(
        (floor - 5.686_386_471).abs() < 1e-6,
        "party floor mass must be the Adjacent Floor stack (5.686386 kJ/m2K), got {floor}"
    );
    let ceiling = capacitance("Floor2");
    assert!(
        (ceiling - 3.706_094_118).abs() < 1e-6,
        "party ceiling mass must be the Adjacent Ceiling stack (3.706094 kJ/m2K), got {ceiling}"
    );
}

/// A same-label modelled-zone surface (both sides naming the same attic or
/// crawlspace) is an adiabatic party surface and takes the adjacent row.
#[test]
fn same_label_multifamily_surfaces_resolve_to_adjacent_constructions() {
    let xml = resstock_fixture_xml("bldg0000013");
    let building = parse_building(&xml).expect("bldg0000013 parses");
    let defaults = repo_defaults();

    for (id, expected) in [
        ("Wall5", "Adjacent Attic Wall"),
        ("Wall6", "Adjacent Attic Wall"),
        ("FoundationWall2", "Adjacent Foundation Wall"),
        ("FoundationWall4", "Adjacent Foundation Wall"),
        ("RimJoist2", "Adjacent Rim Joist"),
        ("RimJoist4", "Adjacent Rim Joist"),
    ] {
        assert_eq!(
            resolved_boundary_name(&building, &defaults, id).as_deref(),
            Some(expected),
            "same-label surface {id} must resolve to {expected}"
        );
    }
}

/// Same-label conditioned and garage walls, and a same-label attic roof,
/// take their party constructions just as the Adjacent pseudo-zone forms do.
#[test]
fn same_label_conditioned_garage_and_roof_surfaces_resolve_to_adjacent_constructions() {
    let multifamily = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let conditioned_wall = multifamily.replacen(
        "<SystemIdentifier id='Wall2'/>\n            \
         <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>",
        "<SystemIdentifier id='Wall2'/>\n            \
         <ExteriorAdjacentTo>living space</ExteriorAdjacentTo>",
        1,
    );
    assert_ne!(conditioned_wall, multifamily);

    let garage = ochre_fixture_xml("base-enclosure-garage.xml");
    let garage_wall = garage.replacen(
        "<SystemIdentifier id='Wall1'/>\n            \
         <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>",
        "<SystemIdentifier id='Wall1'/>\n            \
         <ExteriorAdjacentTo>garage</ExteriorAdjacentTo>",
        1,
    );
    assert_ne!(garage_wall, garage);
    let attic_roof = garage.replacen(
        "<SystemIdentifier id='Roof1'/>\n            \
         <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>",
        "<SystemIdentifier id='Roof1'/>\n            \
         <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>\n            \
         <ExteriorAdjacentTo>attic - unvented</ExteriorAdjacentTo>",
        1,
    );
    assert_ne!(attic_roof, garage);

    let defaults = repo_defaults();
    for (xml, id, expected) in [
        (&conditioned_wall, "Wall2", "Adjacent Wall"),
        (&garage_wall, "Wall1", "Adjacent Garage Wall"),
        (&attic_roof, "Roof1", "Adjacent Ceiling"),
    ] {
        let building = parse_building(xml).expect("the same-label surface parses");
        assert_eq!(
            resolved_boundary_name(&building, &defaults, id).as_deref(),
            Some(expected),
            "{id} must resolve to {expected}"
        );
    }
}

/// Every committed ResStock fixture's party-wall doors are skipped: a door
/// whose AttachedToWall parent is an adiabatic party wall never enters the
/// parsed boundaries, while every attached door on a non-party wall stays.
#[test]
fn committed_resstock_party_wall_doors_are_skipped() {
    let resstock_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures")
        .join("resstock");
    let mut fixtures = Vec::new();
    collect_xml_fixtures(&resstock_root, &mut fixtures);
    let mut skipped = Vec::new();
    for path in fixtures {
        let xml = std::fs::read_to_string(&path).expect("the fixture reads");
        let building = parse_building(&xml).expect("the fixture parses");
        let party_walls: std::collections::HashSet<String> = building
            .boundaries
            .iter()
            .filter(|bd| {
                bd.boundary_type == hares_input::hpxml::building::BoundaryType::Wall
                    && (bd.interior == bd.exterior
                        || matches!(bd.interior, ZoneRef::Adiabatic)
                        || matches!(bd.exterior, ZoneRef::Adiabatic))
            })
            .map(|bd| bd.id.clone())
            .collect();
        for (door_id, wall_id) in attached_doors(&xml) {
            let present = building.boundaries.iter().any(|bd| bd.id == door_id);
            if party_walls.contains(&wall_id) {
                assert!(
                    !present,
                    "{path:?}: door {door_id} is attached to the adiabatic \
                     party wall {wall_id} and must be skipped"
                );
                skipped.push((path.clone(), door_id));
            } else {
                assert!(
                    present,
                    "{path:?}: door {door_id} is attached to the non-party \
                     wall {wall_id} and must stay in the model"
                );
            }
        }
    }
    assert_eq!(
        skipped.len(),
        6,
        "the committed corpus must still carry the six party-wall doors this \
         regression protects; the corpus changed and the count needs a look: \
         {skipped:?}"
    );
}

/// A party wall a party door is skipped from keeps its gross area: no door
/// area is subtracted from a wall the door is dropped from.
#[test]
fn party_wall_keeps_its_gross_area_after_party_door_subtraction() {
    for (bldg_id, area_ft2) in [
        ("bldg0000004", 174.3),
        ("bldg0019694", 201.2),
        ("bldg0162486", 201.2),
    ] {
        let xml = resstock_fixture_xml(bldg_id);
        let building = parse_building(&xml).expect("fixture parses");
        let wall = building
            .boundaries
            .iter()
            .find(|bd| bd.id == "Wall3")
            .unwrap_or_else(|| panic!("{bldg_id} declares Wall3"));
        let expected = hares_physics::units::area_ft2_to_m2(area_ft2);
        assert!(
            (wall.area_m2 - expected).abs() < 1e-6,
            "{bldg_id} Wall3 must keep its full gross area ({area_ft2} ft2), got {} m2",
            wall.area_m2
        );
    }
}

/// A door attached to an adiabatic garage party wall is skipped, and the
/// wall keeps its gross area while still resolving to Adjacent Garage Wall
/// (failing closed when no backing overlay rows exist).
#[test]
fn garage_party_wall_door_is_skipped_and_the_wall_keeps_its_gross_area() {
    let base = ochre_fixture_xml("base-enclosure-garage.xml");
    let anchor = "<SystemIdentifier id='Wall1'/>\n            \
                  <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            \
                  <InteriorAdjacentTo>garage</InteriorAdjacentTo>";
    assert_eq!(
        base.matches(anchor).count(),
        1,
        "the garage party-wall anchor must match exactly one wall"
    );
    let edited = base.replacen(
        anchor,
        "<SystemIdentifier id='Wall1'/>\n            \
         <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>\n            \
         <InteriorAdjacentTo>garage</InteriorAdjacentTo>",
        1,
    );
    let building = parse_building(&edited).expect("the edited garage fixture parses");
    let defaults = repo_defaults();

    assert_eq!(
        resolved_boundary_name(&building, &defaults, "Wall1").as_deref(),
        Some("Adjacent Garage Wall"),
        "the garage party wall must resolve to Adjacent Garage Wall"
    );
    assert!(
        !building.boundaries.iter().any(|bd| bd.id == "Door2"),
        "the door attached to the garage party wall must be skipped"
    );
    let wall = building
        .boundaries
        .iter()
        .find(|bd| bd.id == "Wall1")
        .expect("Wall1 stays in the model");
    let expected = hares_physics::units::area_ft2_to_m2(560.0);
    assert!(
        (wall.area_m2 - expected).abs() < 1e-6,
        "the garage party wall must keep its full gross area (560 ft2), got {} m2",
        wall.area_m2
    );
}

/// The (id, AttachedToWall idref) pairs of a fixture's raw door elements.
fn attached_doors(xml: &str) -> Vec<(String, String)> {
    xml.split("<Door>")
        .skip(1)
        .filter_map(|block| {
            let block = &block[..block.find("</Door>")?];
            let id = between(block, "<SystemIdentifier id='", "'/>")?;
            let wall = between(block, "<AttachedToWall idref='", "'/>")?;
            Some((id.to_string(), wall.to_string()))
        })
        .collect()
}

/// The text between the first `open` and the `close` that follows it.
fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = start + text[start..].find(close)?;
    Some(&text[start..end])
}

/// An ordinary attached door remains in the model and reduces its parent's
/// area exactly once, alongside the parent's windows.
#[test]
fn exterior_attached_door_still_subtracts_its_area_once() {
    let building = parse_building(&ochre_fixture_xml("base.xml")).expect("the fixture parses");
    assert!(
        building.boundaries.iter().any(|bd| bd.id == "Door1"
            && bd.boundary_type == hares_input::hpxml::building::BoundaryType::Door),
        "the exterior door stays in the model"
    );
    let wall = building
        .boundaries
        .iter()
        .find(|bd| bd.id == "Wall1")
        .expect("Wall1 stays in the model");
    let expected = hares_physics::units::area_ft2_to_m2(1200.0 - 360.0 - 40.0);
    assert!(
        (wall.area_m2 - expected).abs() < 1e-6,
        "Wall1 must lose 360 ft2 of windows and 40 ft2 of door exactly once, got {} m2",
        wall.area_m2
    );
}

/// A door whose AttachedToWall idref matches no parsed boundary fails the
/// parse with a typed error naming the door: the fail-closed parent
/// resolution survives the party-door skip.
#[test]
fn dangling_door_attached_wall_fails_the_parse() {
    let base = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let anchor = "<SystemIdentifier id='Door1'/>\n            \
                  <AttachedToWall idref='Wall1'/>";
    assert_eq!(
        base.matches(anchor).count(),
        1,
        "the door anchor must match exactly the attached door"
    );
    let edited = base.replacen(
        anchor,
        "<SystemIdentifier id='Door1'/>\n            \
         <AttachedToWall idref='WallN'/>",
        1,
    );
    let err =
        parse_building(&edited).expect_err("a door's dangling AttachedToWall must fail the parse");
    assert!(
        matches!(err, hares_input::hpxml::HpxmlError::MissingField { .. }),
        "a door's dangling parent must be a typed MissingField error: {err}"
    );
    let msg = err.to_string();
    assert!(msg.contains("Door1"), "the error must name the door: {msg}");
}

/// Move the multifamily fixture's first door and window to Wall2, whose
/// exterior adjacency is the supplied HPXML party-location label.
fn multifamily_with_party_subsurfaces(adjacent_to: &str) -> String {
    let base = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let wall_anchor = "<SystemIdentifier id='Wall2'/>\n            \
                       <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>";
    let door_anchor = "<SystemIdentifier id='Door1'/>\n            \
                       <AttachedToWall idref='Wall1'/>";
    let window_anchor = "<FractionOperable>0.67</FractionOperable>\n            \
                         <AttachedToWall idref='Wall1'/>";
    assert_eq!(base.matches(wall_anchor).count(), 1);
    assert_eq!(base.matches(door_anchor).count(), 1);
    assert_eq!(base.matches(window_anchor).count(), 3);
    base.replacen(
        wall_anchor,
        &format!(
            "<SystemIdentifier id='Wall2'/>\n            \
             <ExteriorAdjacentTo>{adjacent_to}</ExteriorAdjacentTo>"
        ),
        1,
    )
    .replacen(
        door_anchor,
        "<SystemIdentifier id='Door1'/>\n            \
         <AttachedToWall idref='Wall2'/>",
        1,
    )
    .replacen(
        window_anchor,
        "<FractionOperable>0.67</FractionOperable>\n            \
         <AttachedToWall idref='Wall2'/>",
        1,
    )
}

/// Doors and windows attached to an adiabatic party wall are skipped for
/// every HPXML adjacent-location label. Neither enters the parsed model or
/// reduces the parent's gross area, while exterior-wall windows stay.
#[test]
fn party_wall_subsurfaces_are_skipped_for_all_adjacent_locations() {
    for adjacent_to in [
        "other housing unit",
        "other heated space",
        "other multifamily buffer space",
    ] {
        let edited = multifamily_with_party_subsurfaces(adjacent_to);
        let building = parse_building(&edited)
            .unwrap_or_else(|err| panic!("{adjacent_to} fixture parses: {err}"));

        for id in ["Door1", "Window1"] {
            assert!(
                !building.boundaries.iter().any(|bd| bd.id == id),
                "{id} on the {adjacent_to} party wall must enter no boundary"
            );
        }
        assert!(
            !building.windows.iter().any(|w| w.id == "Window1"),
            "the window on the {adjacent_to} party wall must be skipped"
        );
        for id in ["Window2", "Window3"] {
            assert!(
                building.windows.iter().any(|w| w.id == id)
                    && building.boundaries.iter().any(|bd| bd.id == id),
                "{id} on the exterior wall must stay in the model"
            );
        }
        let wall = building
            .boundaries
            .iter()
            .find(|bd| bd.id == "Wall2")
            .expect("the party wall stays in the model");
        let expected = hares_physics::units::area_ft2_to_m2(293.9);
        assert!(
            (wall.area_m2 - expected).abs() < 1e-6,
            "the {adjacent_to} party wall must keep its gross area, got {} m2",
            wall.area_m2
        );
    }
}

/// A no-op subscriber installed once per process so every DEBUG callsite
/// registers an enabled interest: a callsite first evaluated with no
/// subscriber anywhere caches a disabled interest, which would silence the
/// thread-local recorder below even after `with_default` installs it.
struct DebugCallsiteInterest;

impl tracing::Subscriber for DebugCallsiteInterest {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

/// One captured event's fields.
struct FieldCapture(Vec<(String, String)>);

/// The fields of one DEBUG event.
type EventFields = Vec<(String, String)>;

/// Captures the key-value fields of every DEBUG event the parse emits, so
/// a test can observe the structured skip event by its fields rather than
/// its message wording.
#[derive(Clone, Default)]
struct DebugEventFields {
    events: std::sync::Arc<std::sync::Mutex<Vec<EventFields>>>,
}

impl tracing::field::Visit for FieldCapture {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .push((field.name().to_string(), format!("{value:?}")));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push((field.name().to_string(), value.to_string()));
    }
}

impl tracing::Subscriber for DebugEventFields {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::DEBUG
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::DEBUG {
            return;
        }
        let mut visitor = FieldCapture(Vec::new());
        event.record(&mut visitor);
        self.events
            .lock()
            .expect("the recorder lock")
            .push(visitor.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

/// Parse through the real entry point while capturing structured DEBUG fields.
fn parse_capturing_debug_events(xml: &str) -> (hares_input::Building, Vec<EventFields>) {
    static CALLSITE_INTEREST: std::sync::Once = std::sync::Once::new();
    CALLSITE_INTEREST.call_once(|| {
        let _ = tracing::subscriber::set_global_default(DebugCallsiteInterest);
    });
    let recorder = DebugEventFields::default();
    let building = tracing::subscriber::with_default(recorder.clone(), || {
        parse_building(xml).expect("the fixture parses")
    });
    let events = recorder.events.lock().expect("the recorder lock").clone();
    (building, events)
}

fn has_skip_event(events: &[EventFields], subsurface: &str, parent_wall: &str, kind: &str) -> bool {
    let has_field = |event: &EventFields, name: &str, value: &str| {
        event.iter().any(|(field, v)| field == name && v == value)
    };
    events.iter().any(|event| {
        has_field(event, "subsurface", subsurface)
            && has_field(event, "parent_wall", parent_wall)
            && has_field(event, "kind", kind)
    })
}

/// Skipping either kind of party subsurface emits a structured DEBUG event
/// carrying its id, parent wall id, and kind as key-value fields.
#[test]
fn skipping_party_subsurfaces_emits_structured_debug_events() {
    let xml = resstock_fixture_xml("bldg0000004");
    let (building, events) = parse_capturing_debug_events(&xml);
    assert!(!building.boundaries.iter().any(|bd| bd.id == "Door1"));
    assert!(
        has_skip_event(&events, "Door1", "Wall3", "door"),
        "the door skip event must carry its structured fields: {events:?}"
    );

    let xml = multifamily_with_party_subsurfaces("other heated space");
    let (building, events) = parse_capturing_debug_events(&xml);
    assert!(!building.windows.iter().any(|w| w.id == "Window1"));
    assert!(
        has_skip_event(&events, "Window1", "Wall2", "window"),
        "the window skip event must carry its structured fields: {events:?}"
    );
}

/// A door that states its own same-zone adjacency needs no attached-wall
/// inheritance to select the party door construction: `Door` in the
/// conditioned space, `Garage Door` in a garage.
#[test]
fn explicitly_same_zone_door_resolves_to_the_door_construction() {
    let base = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let anchor = "<SystemIdentifier id='Door1'/>\n            \
                  <AttachedToWall idref='Wall1'/>\n            \
                  <Area>20.0</Area>";
    assert_eq!(base.matches(anchor).count(), 1);
    let defaults = repo_defaults();

    for (zone_label, expected) in [("living space", "Door"), ("garage", "Garage Door")] {
        let edited = base.replacen(
            anchor,
            &format!(
                "<SystemIdentifier id='Door1'/>\n            \
                 <InteriorAdjacentTo>{zone_label}</InteriorAdjacentTo>\n            \
                 <ExteriorAdjacentTo>{zone_label}</ExteriorAdjacentTo>\n            \
                 <Area>20.0</Area>"
            ),
            1,
        );
        let building = parse_building(&edited).expect("the same-zone door parses");

        assert_eq!(
            resolved_boundary_name(&building, &defaults, "Door1").as_deref(),
            Some(expected),
            "a door naming {zone_label} on both sides must resolve to {expected}"
        );
    }
}

/// An adiabatic party floor must declare its orientation: the floor and
/// ceiling constructions face opposite ways.
#[test]
fn adiabatic_floor_without_floor_or_ceiling_is_rejected() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml").replacen(
        "<FloorOrCeiling>floor</FloorOrCeiling>",
        "",
        1,
    );
    let err =
        parse_building(&xml).expect_err("an adiabatic floor without FloorOrCeiling must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("Floor/FloorOrCeiling") && msg.contains("Floor1"),
        "the error must name Floor/FloorOrCeiling and the boundary id, got: {msg}"
    );
}

/// The orientation requirement also applies when same-label modelled zones,
/// rather than an Adjacent pseudo-zone, make the floor adiabatic.
#[test]
fn same_label_floor_without_floor_or_ceiling_is_rejected() {
    let base = ochre_fixture_xml("base-bldgtype-multifamily.xml");
    let anchor = "<SystemIdentifier id='Floor1'/>\n            \
                  <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>";
    assert_eq!(base.matches(anchor).count(), 1);
    let edited = base
        .replacen(
            anchor,
            "<SystemIdentifier id='Floor1'/>\n            \
             <ExteriorAdjacentTo>living space</ExteriorAdjacentTo>",
            1,
        )
        .replacen("<FloorOrCeiling>floor</FloorOrCeiling>", "", 1);
    let err = parse_building(&edited)
        .expect_err("a same-label adiabatic floor without FloorOrCeiling must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("Floor/FloorOrCeiling") && msg.contains("Floor1"),
        "the error must name Floor/FloorOrCeiling and the boundary id, got: {msg}"
    );
}

/// An unrecognized `<FloorOrCeiling>` value is a parse error, not a silent
/// default to no orientation.
#[test]
fn unrecognized_floor_or_ceiling_is_rejected() {
    let xml = ochre_fixture_xml("base-bldgtype-multifamily.xml").replacen(
        "<FloorOrCeiling>floor</FloorOrCeiling>",
        "<FloorOrCeiling>sideways</FloorOrCeiling>",
        1,
    );
    let err = parse_building(&xml).expect_err("an unrecognized FloorOrCeiling must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("sideways"),
        "the error must name the unrecognized value, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// PartitionWallMass: partition area scaling and finish construction
// ---------------------------------------------------------------------------

/// The multifamily fixture with a `<PartitionWallMass>` declaration injected
/// into its `<Enclosure>` extension.
fn multifamily_with_partition_wall_mass(declaration: &str) -> String {
    ochre_fixture_xml("base-bldgtype-multifamily.xml").replacen(
        "<Enclosure>",
        &format!("<Enclosure><extension>{declaration}</extension>"),
        1,
    )
}

fn conditioned_floor_area_m2(building: &hares_input::Building) -> f64 {
    building
        .zones
        .iter()
        .find(|z| z.kind == SpaceKind::Indoor && z.is_conditioned())
        .and_then(|z| z.floor_area_m2)
        .expect("the conditioned zone carries a floor area")
}

fn interior_wall(building: &hares_input::Building) -> &hares_input::hpxml::building::Boundary {
    building
        .boundaries
        .iter()
        .find(|b| b.id == "interior_wall")
        .expect("the auto-generated interior wall is present")
}

fn partition_wall_warning(building: &hares_input::Building) -> Option<&str> {
    building
        .parse_warnings
        .iter()
        .find(|w| w.message.contains("PartitionWallMass"))
        .map(|w| w.message.as_str())
}

/// An absent or declared-default PartitionWallMass keeps the shipped
/// `Interior Wall` construction bit for bit: the LUT row, no synthesized
/// layers, and no warning.
#[test]
fn partition_wall_mass_default_keeps_the_shipped_interior_wall() {
    let absent = parse_building(&ochre_fixture_xml("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture parses");
    let declared = parse_building(&multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>1.0</AreaFraction>\
         <InteriorFinish><Type>gypsum board</Type><Thickness>0.5</Thickness></InteriorFinish>\
         </PartitionWallMass>",
    ))
    .expect("the declared default parses");

    for building in [&absent, &declared] {
        let wall = interior_wall(building);
        assert_eq!(wall.lut_boundary_name.as_deref(), Some("Interior Wall"));
        assert!(
            wall.material_layers.is_empty(),
            "the default finish must keep the shipped row's layers"
        );
        assert!(
            (wall.area_m2 - conditioned_floor_area_m2(building)).abs() < 1e-9,
            "the default partition area is the conditioned floor area"
        );
        assert!(
            partition_wall_warning(building).is_none(),
            "the default declaration warns nothing"
        );
    }
}

/// A zero AreaFraction omits the auto-generated interior wall cleanly, with
/// no warning.
#[test]
fn partition_wall_mass_zero_area_fraction_omits_the_interior_wall() {
    for declaration in [
        "<PartitionWallMass><AreaFraction>0.0</AreaFraction></PartitionWallMass>",
        "<PartitionWallMass><AreaFraction>0.0</AreaFraction>\
         <InteriorFinish><Type>plaster</Type></InteriorFinish></PartitionWallMass>",
    ] {
        let building = parse_building(&multifamily_with_partition_wall_mass(declaration))
            .expect("the zero-area declaration parses");

        assert!(
            building.boundaries.iter().all(|b| b.id != "interior_wall"),
            "a zero AreaFraction must omit the interior wall"
        );
        assert!(
            partition_wall_warning(&building).is_none(),
            "an omitted partition must not warn, including for an unrepresented finish"
        );
    }
}

/// A declared AreaFraction scales the partition area, and the default
/// finish still takes the shipped row.
#[test]
fn partition_wall_mass_area_fraction_scales_the_partition_area() {
    let building = parse_building(&multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>0.5</AreaFraction></PartitionWallMass>",
    ))
    .expect("the scaled declaration parses");
    let area = conditioned_floor_area_m2(&building);
    let wall = interior_wall(&building);

    assert!(
        (wall.area_m2 - 0.5 * area).abs() < 1e-9,
        "a 0.5 AreaFraction must halve the partition area, got {} m2 for {area} m2",
        wall.area_m2
    );
    assert_eq!(wall.lut_boundary_name.as_deref(), Some("Interior Wall"));
    assert!(wall.material_layers.is_empty());
}

/// A scaled AreaFraction and a non-default finish combine: the partition
/// area scales and the declared finish is carried for derivation from the row.
#[test]
fn partition_wall_mass_scaled_area_and_non_default_finish_combine() {
    let building = parse_building(&multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>0.5</AreaFraction>\
         <InteriorFinish><Type>gypsum board</Type><Thickness>0.25</Thickness></InteriorFinish>\
         </PartitionWallMass>",
    ))
    .expect("the combined declaration parses");
    let area = conditioned_floor_area_m2(&building);
    let wall = interior_wall(&building);

    assert!(
        (wall.area_m2 - 0.5 * area).abs() < 1e-9,
        "the AreaFraction must scale the partition area, got {} m2 for {area} m2",
        wall.area_m2
    );
    assert_eq!(wall.lut_boundary_name.as_deref(), Some("Interior Wall"));
    assert!(wall.material_layers.is_empty());
    assert_eq!(
        wall.partition_finish,
        Some(PartitionWallFinish::GypsumBoard {
            thickness_m: 0.25 * 0.0254
        }),
        "the declared 0.25 in gypsum face must reach the boundary as its finish"
    );
    assert!(partition_wall_warning(&building).is_none());
}

/// A non-default gypsum thickness, in any accepted unit, carries the
/// declared face thickness on the boundary for the conversion to derive
/// from the loaded `Interior Wall,Standard` rows, with no synthesized
/// material layers and no warning.
#[test]
fn partition_wall_mass_non_default_gypsum_carries_the_declared_thickness() {
    // 0.25 in, expressed in each accepted unit.
    let declarations = [
        ("0.25", ""),
        ("0.25", "in"),
        ("0.25", "inch"),
        ("0.25", "inches"),
        ("6.35", "mm"),
        ("0.635", "cm"),
        ("0.00635", "m"),
        ("0.020833333333333332", "ft"),
    ];
    for (text, units) in declarations {
        let thickness = if units.is_empty() {
            format!("<Thickness>{text}</Thickness>")
        } else {
            format!("<Thickness units=\"{units}\">{text}</Thickness>")
        };
        let building = parse_building(&multifamily_with_partition_wall_mass(&format!(
            "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>{thickness}\
             </InteriorFinish></PartitionWallMass>"
        )))
        .unwrap_or_else(|err| panic!("the '{text} {units}' declaration parses: {err}"));
        let wall = interior_wall(&building);
        assert_eq!(
            wall.lut_boundary_name.as_deref(),
            Some("Interior Wall"),
            "{text} {units}"
        );
        assert!(wall.material_layers.is_empty(), "{text} {units}");
        match wall.partition_finish {
            Some(PartitionWallFinish::GypsumBoard { thickness_m }) => assert!(
                (thickness_m - 0.25 * 0.0254).abs() < 1e-9,
                "{text} {units}: gypsum face thickness {thickness_m}"
            ),
            other => panic!("{text} {units}: expected a gypsum finish, got {other:?}"),
        }
        assert!(
            partition_wall_warning(&building).is_none(),
            "{text} {units}: a represented finish warns nothing"
        );
    }
}

/// A bare stud wall (no finish, or a zero-thickness finish of any type) is
/// the core layer alone: the boundary carries the bare-stud finish and no
/// synthesized layers, with no warning.
#[test]
fn partition_wall_mass_bare_stud_carries_the_finish() {
    for declaration in [
        "<PartitionWallMass><InteriorFinish><Type>none</Type></InteriorFinish></PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type><Thickness>0</Thickness>\
         </InteriorFinish></PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Type>wood</Type><Thickness>0</Thickness>\
         </InteriorFinish></PartitionWallMass>",
    ] {
        let building = parse_building(&multifamily_with_partition_wall_mass(declaration))
            .unwrap_or_else(|err| panic!("the bare stud declaration parses: {err}"));
        let wall = interior_wall(&building);
        assert_eq!(
            wall.lut_boundary_name.as_deref(),
            Some("Interior Wall"),
            "{declaration}"
        );
        assert!(wall.material_layers.is_empty(), "{declaration}");
        assert_eq!(
            wall.partition_finish,
            Some(PartitionWallFinish::BareStud),
            "{declaration}"
        );
        assert!(partition_wall_warning(&building).is_none(), "{declaration}");
    }
}

/// A finish type HARES does not represent falls back to the shipped
/// `Interior Wall` row and raises one warning naming the declaration and the
/// finish.
#[test]
fn partition_wall_mass_unrepresented_finish_falls_back_and_warns() {
    for finish in ["wood", "plaster", "gypsum composite board", "other"] {
        let declaration = format!(
            "<PartitionWallMass><InteriorFinish><Type>{finish}</Type></InteriorFinish>\
             </PartitionWallMass>"
        );
        let building = parse_building(&multifamily_with_partition_wall_mass(&declaration))
            .unwrap_or_else(|err| panic!("the '{finish}' finish parses: {err}"));
        let wall = interior_wall(&building);
        assert_eq!(
            wall.lut_boundary_name.as_deref(),
            Some("Interior Wall"),
            "{finish}"
        );
        assert!(wall.material_layers.is_empty(), "{finish}");

        let warning = partition_wall_warning(&building)
            .unwrap_or_else(|| panic!("an unrepresented finish '{finish}' must warn"));
        assert!(
            warning.contains("PartitionWallMass") && warning.contains(finish),
            "the warning must name PartitionWallMass and '{finish}': {warning}"
        );
        assert_eq!(
            building
                .parse_warnings
                .iter()
                .filter(|w| w.message.contains("PartitionWallMass"))
                .count(),
            1,
            "{finish}: exactly one fallback warning"
        );
    }
}

/// Malformed, non-finite, negative, or unknown-unit PartitionWallMass inputs
/// fail the parse instead of falling back to a default.
#[test]
fn partition_wall_mass_malformed_inputs_are_rejected() {
    for declaration in [
        "<PartitionWallMass><AreaFraction>half</AreaFraction></PartitionWallMass>",
        "<PartitionWallMass><AreaFraction>-0.5</AreaFraction></PartitionWallMass>",
        "<PartitionWallMass><AreaFraction>inf</AreaFraction></PartitionWallMass>",
        "<PartitionWallMass><AreaFraction>1e308</AreaFraction></PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Thickness>thick</Thickness></InteriorFinish>\
         </PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Thickness>-0.5</Thickness></InteriorFinish>\
         </PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Thickness>nan</Thickness></InteriorFinish>\
         </PartitionWallMass>",
        "<PartitionWallMass><InteriorFinish><Thickness units=\"furlongs\">0.5</Thickness>\
         </InteriorFinish></PartitionWallMass>",
    ] {
        let err = parse_building(&multifamily_with_partition_wall_mass(declaration))
            .expect_err("a malformed PartitionWallMass must fail the parse");
        assert!(
            matches!(err, hares_input::hpxml::HpxmlError::Parse(_)),
            "{declaration}: expected a parse error, got {err}"
        );
    }
}

/// Every shipped CSV curve variant (38 rows across the seven families) and the
/// two built-in GSHP pairs pass the equipment layer's analytical validator
/// with zero errors and zero curve warnings, and the full `Room AC.csv`
/// `Single_1` row triggers the expected `eir_ff` normalization warning.
///
/// Each variant is validated as a single-stage broadcast through the real
/// defaults loader and the final `hares-equipment` init path, so a rejected or
/// mis-normalized row fails here rather than in a run.
#[test]
fn shipped_curve_variants_validate_without_errors_or_warnings() {
    let store = repo_defaults();
    let env = make_env(24.0, 32.0);

    let mut validated = 0usize;
    for (equipment, is_heating) in [
        ("Air Conditioner", false),
        ("ASHP Cooler", false),
        ("MSHP Cooler", false),
        ("Room AC", false),
        ("ASHP Heater", true),
        ("Heat Pump Heater", true),
        ("MSHP Heater", true),
    ] {
        let set = if is_heating {
            store.hvac_heating_curves(equipment)
        } else {
            store.hvac_cooling_curves(equipment)
        }
        .unwrap_or_else(|| panic!("{equipment} curves must load"));

        for variant in &set.variants {
            let curves = HvacCurveSetConfig {
                stages: vec![HvacStageCurvesConfig {
                    capacity_ft: Some(variant.cap_t.coeffs),
                    eir_ft: Some(variant.eir_t.coeffs),
                    capacity_ff: Some(variant.cap_ff),
                    eir_ff: Some(variant.eir_ff),
                    plf_fplr: Some(variant.eir_plr),
                    bounds: None,
                }],
                bounds: variant
                    .temperature_bounds_declared
                    .then(|| HvacCurveBoundsConfig {
                        x1_min_c: Some(variant.cap_t.x1_bounds.0),
                        x1_max_c: Some(variant.cap_t.x1_bounds.1),
                        x2_min_c: Some(variant.cap_t.x2_bounds.0),
                        x2_max_c: Some(variant.cap_t.x2_bounds.1),
                        ..Default::default()
                    }),
                rated_point: None,
            };

            let mut payload = if is_heating {
                json!({
                    "heating_capacity_w": 24_000.0,
                    "heating_eir": 0.30,
                    "backup_capacity_w": 24_000.0,
                    "backup_eir": 0.30,
                    "number_of_speeds": 1,
                    "zone_id": 1,
                    "curves": curves,
                })
            } else {
                json!({
                    "capacity_w": 24_000.0,
                    "eir": 0.30,
                    "number_of_speeds": 1,
                    "zone_id": 1,
                    "curves": curves,
                })
            };
            let obj = payload.as_object_mut().expect("config object");
            if let Some((lo, hi)) = variant.ff_bounds {
                obj.insert("ff_min".to_string(), json!(lo));
                obj.insert("ff_max".to_string(), json!(hi));
            }
            if let Some((lo, hi)) = variant.plf_bounds {
                obj.insert("plf_min".to_string(), json!(lo));
                obj.insert("plf_max".to_string(), json!(hi));
            }
            if !variant.temperature_bounds_declared {
                obj.insert(
                    "biquadratic_x1_min".to_string(),
                    json!(variant.cap_t.x1_bounds.0),
                );
                obj.insert(
                    "biquadratic_x1_max".to_string(),
                    json!(variant.cap_t.x1_bounds.1),
                );
                obj.insert(
                    "biquadratic_x2_min".to_string(),
                    json!(variant.cap_t.x2_bounds.0),
                );
                obj.insert(
                    "biquadratic_x2_max".to_string(),
                    json!(variant.cap_t.x2_bounds.1),
                );
            }

            let (class, eq_cfg) = if is_heating {
                let cfg: HeatPumpHeaterConfig =
                    serde_json::from_value(payload).expect("heater config deserializes");
                (
                    "ASHP Heater",
                    EquipmentConfig::from_typed(
                        equipment.to_string(),
                        "ASHP Heater".to_string(),
                        cfg,
                    )
                    .expect("heater config builds"),
                )
            } else {
                let cfg: CentralAirConditionerConfig =
                    serde_json::from_value(payload).expect("cooler config deserializes");
                (
                    "Air Conditioner",
                    EquipmentConfig::from_typed(
                        equipment.to_string(),
                        "Air Conditioner".to_string(),
                        cfg,
                    )
                    .expect("cooler config builds"),
                )
            };
            let mut equipment_instance = init_config(class, &eq_cfg, &env);
            let mut warnings = Vec::new();
            equipment_instance.drain_warnings(&mut warnings);

            let label = format!("{equipment} {}", variant.name);
            if equipment == "Room AC" && variant.name == "Single_1" {
                assert_eq!(
                    warnings.len(),
                    1,
                    "{label}: only the expected normalization warning may fire: {warnings:?}"
                );
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.message.contains("eir_ff")),
                    "{label}: the full row's eir_ff normalization warning must fire: {warnings:?}"
                );
            } else {
                assert!(
                    warnings.is_empty(),
                    "{label}: a shipped variant must validate without warnings: {warnings:?}"
                );
            }
            validated += 1;
        }
    }
    assert_eq!(validated, 38, "38 shipped CSV variants were validated");

    // The two built-in GSHP curve pairs carry no CSV family; they validate
    // through the equipment layer's zero-I/O defaults.
    for (class, payload) in [
        (
            "GSHP Cooler",
            json!({
                "cooling_capacity_w": 24_000.0,
                "cooling_eir": 0.30,
                "number_of_speeds": 1,
                "zone_id": 1,
            }),
        ),
        (
            "GSHP Heater",
            json!({
                "heating_capacity_w": 24_000.0,
                "heating_eir": 0.30,
                "backup_capacity_w": 24_000.0,
                "backup_eir": 0.30,
                "number_of_speeds": 1,
                "zone_id": 1,
            }),
        ),
    ] {
        let eq_cfg = if class == "GSHP Cooler" {
            let cfg: HeatPumpCoolerConfig =
                serde_json::from_value(payload).expect("GSHP cooler config deserializes");
            EquipmentConfig::from_typed(class.to_string(), class.to_string(), cfg)
                .expect("GSHP cooler config builds")
        } else {
            let cfg: HeatPumpHeaterConfig =
                serde_json::from_value(payload).expect("GSHP heater config deserializes");
            EquipmentConfig::from_typed(class.to_string(), class.to_string(), cfg)
                .expect("GSHP heater config builds")
        };
        let mut equipment_instance = init_config(class, &eq_cfg, &env);
        let mut warnings = Vec::new();
        equipment_instance.drain_warnings(&mut warnings);
        assert!(
            warnings.is_empty(),
            "{class}: the built-in curve pair must validate without warnings: {warnings:?}"
        );
    }
}
