//! `UsageMultiplier` must scale a scheduled load exactly once, whichever
//! schedule source the resolver picked.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::config::ConfigValue;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{Equipment, EquipmentConfig};
use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::building::parse_building;
use hares_input::{
    ColumnAggregation, EquipmentSpec, ScheduleTimeSeries, inject_schedule_into_specs,
    resolve_equipment,
};
use hares_types::{
    DomainUpdate, EndUse, EnvironmentState, GridState, PortSlots, SCHEDULE_DOMAIN_ID, WeatherState,
    ZoneId, ZoneRole, ZoneState,
};
use serde_json::Value;

const SECONDS_PER_YEAR: f64 = 31_536_000.0;
const FLAT_24H: &str = "1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,\
                        1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0";

fn make_schedule(columns: &[(&str, &[f64])]) -> ScheduleTimeSeries {
    let rows = columns.first().map_or(0, |(_, col)| col.len());
    let start: DateTime<FixedOffset> =
        DateTime::parse_from_rfc3339("2026-03-18T00:00:00+00:00").expect("valid timestamp");
    let timestamps: Vec<_> = (0..rows)
        .map(|i| start + ChronoDuration::minutes(i as i64))
        .collect();
    let mut column_names = Vec::with_capacity(columns.len());
    let mut column_index = HashMap::with_capacity(columns.len());
    let mut data = Vec::with_capacity(columns.len());
    for (idx, (name, col)) in columns.iter().enumerate() {
        column_names.push((*name).to_string());
        column_index.insert((*name).to_string(), idx);
        data.push(col.to_vec());
    }
    ScheduleTimeSeries {
        timestamps,
        column_names,
        columns: data,
        column_index,
        source_step_secs: 60,
        column_aggregations: vec![ColumnAggregation::Mean; columns.len()],
    }
}

fn json_to_config_value(value: &Value) -> Option<ConfigValue> {
    match value {
        Value::Number(n) => n.as_f64().map(ConfigValue::Float),
        Value::String(s) => Some(ConfigValue::Text(s.clone())),
        Value::Bool(b) => Some(ConfigValue::Bool(*b)),
        Value::Array(arr) => {
            let floats: Vec<f64> = arr.iter().filter_map(Value::as_f64).collect();
            (floats.len() == arr.len()).then_some(ConfigValue::FloatArray(floats))
        }
        _ => None,
    }
}

fn config_from_spec(spec: &EquipmentSpec) -> EquipmentConfig {
    let raw: HashMap<String, ConfigValue> = spec
        .parameters
        .iter()
        .filter_map(|(k, v)| json_to_config_value(v).map(|cv| (k.clone(), cv)))
        .collect();
    let mut config = EquipmentConfig::raw(spec.name.clone(), spec.name.clone(), raw);
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map.insert(ZoneRole::Indoor, ZoneId(1));
    config.zone_map = Some(zone_map);
    config
}

fn base_env(payload: Vec<f64>) -> EnvironmentState {
    let mut env = EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 21.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 10.0,
            outdoor_humidity_ratio: 0.005,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: 8.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ..Default::default()
        },
        grid: GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            island_bus_voltage_pu: None,
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: HashMap::new(),
        equipment_core: Default::default(),
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: ChronoDuration::minutes(1),
        price_signal: Default::default(),
        electrical: Default::default(),
    };
    env.domains.schedule.set_from(&DomainUpdate {
        domain_id: SCHEDULE_DOMAIN_ID,
        zone_temperatures_c: Vec::new(),
        custom_payload: Some(payload),
    });
    env
}

fn payload_for_row(schedule: &ScheduleTimeSeries, row: usize) -> Vec<f64> {
    schedule.columns.iter().map(|col| col[row]).collect()
}

fn stepped_power_w(
    spec: &EquipmentSpec,
    schedule: &ScheduleTimeSeries,
    end_use: EndUse,
    equipment_type: &'static str,
) -> f64 {
    let config = config_from_spec(spec);
    let mut load = ScheduledLoad::new(config.clone(), end_use, equipment_type);
    let env = base_env(payload_for_row(schedule, 0));
    load.init(&config, &env).expect("scheduled load init");
    let mut ports = PortSlots::from_declarations(load.ports());
    load.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("scheduled load step");
    ports.electrical.net_active_w()
}

fn refrigerator_xml() -> String {
    format!(
        r#"
        <HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
          <Building>
            <BuildingDetails>
              <BuildingSummary>
                <Site><SiteType>suburban</SiteType></Site>
                <BuildingConstruction>
                  <ConditionedFloorArea>150</ConditionedFloorArea>
                  <ConditionedBuildingVolume>375</ConditionedBuildingVolume>
                  <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                  <NumberofBedrooms>3</NumberofBedrooms>
                </BuildingConstruction>
              </BuildingSummary>
              <Enclosure><Walls /></Enclosure>
              <Appliances>
                <Refrigerator>
                  <SystemIdentifier id="Fridge1"/>
                  <RatedAnnualkWh>600.0</RatedAnnualkWh>
                  <PrimaryIndicator>true</PrimaryIndicator>
                  <extension>
                    <UsageMultiplier>2.0</UsageMultiplier>
                    <WeekdayScheduleFractions>{FLAT_24H}</WeekdayScheduleFractions>
                    <WeekendScheduleFractions>{FLAT_24H}</WeekendScheduleFractions>
                  </extension>
                </Refrigerator>
              </Appliances>
            </BuildingDetails>
          </Building>
        </HPXML>
        "#
    )
}

fn mels_xml() -> &'static str {
    r#"
    <HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
      <Building>
        <BuildingDetails>
          <BuildingSummary>
            <Site><SiteType>suburban</SiteType></Site>
            <BuildingConstruction>
              <ConditionedFloorArea>150</ConditionedFloorArea>
              <ConditionedBuildingVolume>375</ConditionedBuildingVolume>
              <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
              <NumberofBedrooms>3</NumberofBedrooms>
            </BuildingConstruction>
          </BuildingSummary>
          <Enclosure><Walls /></Enclosure>
          <MiscLoads>
            <PlugLoad>
              <SystemIdentifier id="PlugLoad1"/>
              <PlugLoadType>other</PlugLoadType>
              <Load>
                <Units>kWh/year</Units>
                <Value>1000.0</Value>
              </Load>
              <extension>
                <UsageMultiplier>2.0</UsageMultiplier>
              </extension>
            </PlugLoad>
          </MiscLoads>
        </BuildingDetails>
      </Building>
    </HPXML>
    "#
}

fn resolve(xml: &str) -> Vec<EquipmentSpec> {
    let building = parse_building(xml).expect("HPXML parses");
    resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment")
}

/// Bug 1: HPXML profile path, no CSV column for the appliance.
#[test]
fn refrigerator_usage_multiplier_applies_once_on_the_daily_profile_path() {
    let mut specs = resolve(&refrigerator_xml());
    let mut schedule = make_schedule(&[("occupants", &[1.0])]);
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject schedule");

    let spec = specs
        .iter()
        .find(|s| s.name == "Refrigerator")
        .expect("Refrigerator spec");
    assert_eq!(
        spec.parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("daily_profile"),
        "this case must exercise the DailyProfile path"
    );

    let expected_w = 600.0 * 3.6e6 * 2.0 / SECONDS_PER_YEAR;
    let actual_w = stepped_power_w(spec, &schedule, EndUse::REFRIGERATION, "Refrigerator");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "Refrigerator at fraction 1.0 must draw {expected_w:.4} W \
         (600 kWh x 2.0 / year); got {actual_w:.4} W, i.e. UsageMultiplier applied twice \
         (annual_electric_j = {:?} J)",
        spec.parameters.get("annual_electric_j")
    );
}

/// Bug 2: CSV column path, annual energy not pre-scaled by the resolver.
#[test]
fn mels_usage_multiplier_applies_on_the_column_path() {
    let mut specs = resolve(mels_xml());
    let mut schedule = make_schedule(&[("plug_loads_other", &[1.0, 1.0])]);
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject schedule");

    let spec = specs.iter().find(|s| s.name == "MELs").expect("MELs spec");
    assert_eq!(
        spec.parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("column"),
        "this case must exercise the ColumnRef path"
    );

    let expected_w = 1000.0 * 3.6e6 * 2.0 / SECONDS_PER_YEAR;
    let actual_w = stepped_power_w(spec, &schedule, EndUse::PLUG_LOADS, "MELs");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "MELs at column fraction 1.0 must draw {expected_w:.4} W \
         (1000 kWh x 2.0 / year); got {actual_w:.4} W, i.e. UsageMultiplier was dropped"
    );
}

/// Guard: with a CSV column the resolver's single application is the only
/// one today, so this passes on HEAD. It must keep passing after bug 1 is
/// removed, which requires bug 2 to be fixed in the same change.
#[test]
fn refrigerator_usage_multiplier_applies_once_on_the_column_path() {
    let mut specs = resolve(&refrigerator_xml());
    let mut schedule = make_schedule(&[("refrigerator", &[1.0, 1.0])]);
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject schedule");

    let spec = specs
        .iter()
        .find(|s| s.name == "Refrigerator")
        .expect("Refrigerator spec");
    let expected_w = 600.0 * 3.6e6 * 2.0 / SECONDS_PER_YEAR;
    let actual_w = stepped_power_w(spec, &schedule, EndUse::REFRIGERATION, "Refrigerator");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "Refrigerator on a CSV column at fraction 1.0 must draw {expected_w:.4} W; \
         got {actual_w:.4} W"
    );
}
