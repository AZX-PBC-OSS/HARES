use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, TimeZone, Timelike};
use hares_equipment::ConfigPayload;
use hares_equipment::hvac::heat_pump_config::{
    HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
};
use hares_equipment::{Equipment, EquipmentConfig, config::ConfigValue};
use hares_equipment::{event_load::WetAppliance, scheduled_load::ScheduledLoad};
use hares_input::defaults::DefaultsStore;
use hares_input::hpxml::building::parse_building;
use hares_input::{
    EquipmentSpec, ScheduleTimeSeries, ScheduleTimestampOrigin, inject_schedule_into_specs,
    resolve_equipment,
};
use hares_types::rng::{RngStream, dwelling_seed};
use hares_types::{
    DomainUpdate, EndUse, EnvironmentState, FuelType, GridState, PortSlots, SCHEDULE_DOMAIN_ID,
    ScheduleSourceConfig, WeatherState, ZoneId, ZoneState,
};
use serde_json::{Map, Value};
use tempfile::tempdir;

fn make_schedule(columns: &[(&str, &[f64])]) -> ScheduleTimeSeries {
    let rows = columns.first().map_or(0, |(_, col)| col.len());
    for (_, col) in columns {
        assert_eq!(col.len(), rows, "all columns must have same length");
    }

    let start: DateTime<chrono::FixedOffset> =
        DateTime::parse_from_rfc3339("2026-03-18T00:00:00+00:00").expect("valid timestamp");
    let timestamps = (0..rows)
        .map(|i| start + ChronoDuration::minutes(i as i64))
        .collect::<Vec<_>>();

    let mut column_names = Vec::with_capacity(columns.len());
    let mut column_index = HashMap::with_capacity(columns.len());
    let mut data = Vec::with_capacity(columns.len());
    for (idx, (name, col)) in columns.iter().enumerate() {
        column_names.push((*name).to_string());
        column_index.insert((*name).to_string(), idx);
        data.push(Arc::new(col.to_vec()));
    }

    ScheduleTimeSeries {
        timestamps: Arc::new(timestamps),
        column_names,
        columns: data,
        column_index,
        source_step_secs: 60,
        column_aggregations: vec![hares_input::ColumnAggregation::Mean; columns.len()],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
    }
}

fn make_spec(name: &str, annual_kwh: f64) -> EquipmentSpec {
    let mut parameters = Map::new();
    parameters.insert(
        "annual_electric_j".to_string(),
        Value::from(annual_kwh * 3.6e6),
    );
    parameters.insert("sensible_gain_fraction".to_string(), Value::from(0.0));
    EquipmentSpec {
        instance_name: None,
        name: name.to_string(),
        fuel_type: FuelType::Electric,
        parameters,
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: None,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
    }
}

fn json_value_to_config_value(value: &Value) -> Option<ConfigValue> {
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

fn equipment_config_from_spec(spec: &EquipmentSpec) -> EquipmentConfig {
    let raw_config: HashMap<String, ConfigValue> = spec
        .parameters
        .iter()
        .filter_map(|(k, v)| json_value_to_config_value(v).map(|cv| (k.clone(), cv)))
        .collect();

    EquipmentConfig::raw(spec.name.clone(), spec.name.clone(), raw_config)
}

fn equipment_config_from_spec_with_extras(
    spec: &EquipmentSpec,
    insert: &[(&str, ConfigValue)],
    remove: &[&str],
) -> EquipmentConfig {
    let mut raw_config: HashMap<String, ConfigValue> = spec
        .parameters
        .iter()
        .filter_map(|(k, v)| json_value_to_config_value(v).map(|cv| (k.clone(), cv)))
        .collect();
    for key in remove {
        raw_config.remove(*key);
    }
    for (k, v) in insert {
        raw_config.insert(k.to_string(), v.clone());
    }
    EquipmentConfig::raw(spec.name.clone(), spec.name.clone(), raw_config)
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
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: Default::default(),
        current_time: FixedOffset::east_opt(0)
            .unwrap()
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

fn write_default_profile_csv(path: &std::path::Path) {
    let mut csv = String::from("Category,Name,OCHRE Name,OCHRE Element,Values\n");
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,weekday_fractions,\"0.2,0.2,0.2,0.2,0.2,0.2,0.3,0.5,0.8,1.0,1.0,0.9,0.8,0.7,0.7,0.8,0.9,1.0,0.9,0.8,0.7,0.5,0.3,0.2\"\n",
    );
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,weekend_fractions,\"0.3,0.3,0.3,0.3,0.3,0.3,0.4,0.6,0.9,1.1,1.1,1.0,0.9,0.8,0.8,0.9,1.0,1.1,1.0,0.9,0.8,0.6,0.4,0.3\"\n",
    );
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,month_multipliers,\"0.8,0.8,0.9,1.0,1.0,1.0,1.1,1.1,1.0,0.9,0.8,0.8\"\n",
    );
    std::fs::write(path.join("Default Schedule Parameters.csv"), csv)
        .expect("write default profile csv");
}

/// A spec whose power schedule has none of its three sources (no schedule
/// CSV column, no HPXML fractions on the spec, no default profile in the
/// defaults file) fails the injection naming the equipment and the sources.
#[test]
fn equipment_without_any_schedule_source_is_an_error() {
    let dir = tempdir().expect("create temp dir");
    write_default_profile_csv(dir.path());

    let mut schedule = make_schedule(&[
        ("occupants", &[1.0, 1.0]),
        // The schedule file has no `freezer` column.
        ("lighting_interior", &[0.2, 1.0]),
    ]);
    let mut specs = vec![make_spec("Freezer", 500.0)];
    let err = inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        Some(&hares_input::load_default_profiles(dir.path()).expect("the profiles load")),
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect_err("a Freezer with no schedule source must fail the injection");

    let message = err.to_string();
    assert!(
        message.contains("Freezer"),
        "the error must name the equipment, got: {message}"
    );
    assert!(
        message.contains("freezer"),
        "the error must name the schedule column looked for, got: {message}"
    );
    assert!(
        message.contains("no HPXML schedule fractions"),
        "the error must name the HPXML profile looked for, got: {message}"
    );
    assert!(
        message.contains("no 'Freezer' profile"),
        "the error must name the default profile looked for, got: {message}"
    );
}

#[test]
fn io_injection_to_scheduled_load_step_column_source() {
    let mut schedule = make_schedule(&[("lighting_interior", &[0.2, 1.0, 0.4])]);
    let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    assert_eq!(
        specs[0]
            .parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("column")
    );

    let col_idx = specs[0]
        .parameters
        .get("power_schedule_col")
        .and_then(Value::as_u64)
        .expect("power_schedule_col should be injected") as usize;

    let config = equipment_config_from_spec(&specs[0]);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Indoor Lighting");

    let env = base_env(payload_for_row(&schedule, 0));
    eq.init(&config, &env)
        .expect("scheduled load init should pass");

    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("scheduled load step should pass");

    let expected_w = schedule.columns[col_idx][0];
    assert!((ports.electrical.net_active_w() - expected_w).abs() < 1e-9);
}

#[test]
fn io_injection_to_scheduled_load_step_daily_profile_source() {
    let defaults_dir = tempdir().expect("temp defaults dir");
    write_default_profile_csv(defaults_dir.path());

    let mut schedule = make_schedule(&[("occupants", &[1.0, 1.0, 1.0])]);
    let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        Some(&hares_input::load_default_profiles(defaults_dir.path()).expect("the profiles load")),
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    assert_eq!(
        specs[0]
            .parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("daily_profile")
    );

    let config = equipment_config_from_spec(&specs[0]);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Indoor Lighting");

    let env = base_env(payload_for_row(&schedule, 0));
    eq.init(&config, &env)
        .expect("scheduled load init should pass");

    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("scheduled load step should pass");

    let weekday = specs[0]
        .parameters
        .get("power_profile_weekday")
        .and_then(Value::as_array)
        .expect("weekday profile");
    let month = specs[0]
        .parameters
        .get("power_profile_month")
        .and_then(Value::as_array)
        .expect("month multipliers");
    let max_w = specs[0]
        .parameters
        .get("power_profile_max_w")
        .and_then(Value::as_f64)
        .expect("max W");

    let hour = env.current_time.hour() as usize;
    let month_idx = env.current_time.month0() as usize;
    let expected_w = weekday[hour].as_f64().expect("hourly fraction")
        * month[month_idx].as_f64().expect("month fraction")
        * max_w;

    assert!((ports.electrical.net_active_w() - expected_w).abs() < 1e-9);
}

#[test]
fn io_injection_to_scheduled_load_step_constant_source() {
    // The Ventilation Fan is the constant-power schedule source: its rated
    // power_w becomes a constant kW the load steps at.
    let mut spec = make_spec("Ventilation Fan", 876.0);
    spec.parameters
        .insert("power_w".to_string(), Value::from(876.0));
    let mut schedule = make_schedule(&[("occupants", &[1.0, 1.0])]);
    let mut specs = vec![spec];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    assert_eq!(
        specs[0]
            .parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("constant")
    );

    let expected_w = specs[0]
        .parameters
        .get("power_constant_w")
        .and_then(Value::as_f64)
        .expect("power_constant_w should be injected");

    let config = equipment_config_from_spec(&specs[0]);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Ventilation Fan");

    let env = base_env(payload_for_row(&schedule, 0));
    eq.init(&config, &env)
        .expect("scheduled load init should pass");

    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("scheduled load step should pass");

    assert!((ports.electrical.net_active_w() - expected_w).abs() < 1e-9);
}

#[test]
fn io_injection_to_event_load_step_uses_wrap_semantics() {
    let mut schedule = make_schedule(&[
        ("dummy_a", &[0.0, 0.0]),
        ("dummy_b", &[0.0, 0.0]),
        ("dishwasher", &[1.0, 1.0]),
    ]);
    let mut specs = vec![make_spec("Dishwasher", 0.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    let injected_col = specs[0]
        .parameters
        .get("event_window_schedule_col")
        .and_then(Value::as_u64)
        .expect("event_window_schedule_col should be injected") as usize;
    assert_eq!(injected_col, 2);

    let config = equipment_config_from_spec_with_extras(
        &specs[0],
        &[
            ("active_power_w", 1500.0.into()),
            ("active_duration_s", 60.0.into()),
        ],
        &[],
    )
    .with_rng_stream(RngStream::event_load(dwelling_seed(0, 0), &specs[0].name));

    let mut eq = WetAppliance::new(config.clone(), "Dishwasher");
    // payload len=2 while injected column index is 2. BoundaryPolicy::Wrap should map idx 2 -> 0.
    let env = base_env(vec![1.0, 1.0]);
    eq.init(&config, &env).expect("event load init should pass");

    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("event load step should pass with wrap semantics");

    assert!(ports.electrical.load_power_w > 0.0);
}

#[test]
fn missing_column_index_errors_at_init_not_step() {
    let mut schedule = make_schedule(&[("lighting_interior", &[0.5, 0.5])]);
    let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    let config = equipment_config_from_spec_with_extras(
        &specs[0],
        &[("power_schedule_source", "column".into())],
        &["power_schedule_col"],
    );

    let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Indoor Lighting");
    let env = base_env(payload_for_row(&schedule, 0));
    let err = eq
        .init(&config, &env)
        .expect_err("init should fail without power_schedule_col");

    assert!(
        err.to_string().contains("power_schedule_col"),
        "expected init-time missing-column-index error, got: {err}"
    );
}

/// Verify the full pipeline: HPXML appliance spec → schedule injection → ScheduledLoad step
/// produces a non-zero sensible heat gain.  This is the end-to-end wiring test for the
/// schedule infrastructure.
#[test]
fn hpxml_appliance_flows_into_scheduled_load_producing_nonzero_gain() {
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
          <RatedAnnualkWh>600</RatedAnnualkWh>
        </Refrigerator>
      </Appliances>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

    let building = parse_building(xml).expect("HPXML should parse");
    let mut specs = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("resolve_equipment should succeed");

    let ref_spec = specs.iter().find(|s| s.name == "Refrigerator").expect(
        "resolve_equipment should produce a Refrigerator spec from the HPXML Appliances section",
    );
    // Confirm annual energy was parsed (held in joules)
    assert!(
        ref_spec
            .parameters
            .get("annual_electric_j")
            .and_then(|v| v.as_f64())
            .is_some_and(|j| j > 0.0),
        "Refrigerator spec must carry annual_electric_j > 0"
    );

    // The refrigerator schedule column uses a constant fraction of 1.0 for all hours.
    let n_steps = 24_usize;
    let mut schedule = make_schedule(&[("refrigerator", &vec![1.0_f64; n_steps])]);
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    let ref_spec = specs.iter().find(|s| s.name == "Refrigerator").unwrap();
    assert!(
        ref_spec.parameters.contains_key("power_schedule_source"),
        "inject_schedule_into_specs must wire Refrigerator to a power schedule source"
    );

    let mut config = equipment_config_from_spec(ref_spec);
    // The dwelling's zone map, as assembly injects it: the refrigerator
    // heats the conditioned zone.
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map.insert(hares_types::ZoneRole::Indoor, hares_types::ZoneId(1));
    config.zone_map = Some(zone_map);
    let mut eq = ScheduledLoad::new(config.clone(), EndUse::REFRIGERATION, "Refrigerator");
    let env = base_env(payload_for_row(&schedule, 0));
    eq.init(&config, &env)
        .expect("ScheduledLoad init should succeed");

    let mut ports = PortSlots::from_declarations(eq.ports());
    eq.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("ScheduledLoad step should succeed");

    let electric_w = ports.electrical.net_active_w();
    assert!(
        electric_w > 0.0,
        "Refrigerator must draw positive electrical power; got {electric_w} W"
    );

    // Refrigerators have 100% sensible gain fraction, so total_sensible_gain_w == electric_w.
    let sensible_w = eq
        .telemetry()
        .get("total_sensible_gain_w")
        .expect("total_sensible_gain_w telemetry field must be present");
    assert!(
        sensible_w > 0.0,
        "Refrigerator must produce positive sensible heat gain; got {sensible_w} W"
    );
    assert!(
        (sensible_w - electric_w).abs() < 1e-6,
        "Refrigerator total_sensible_gain_w ({sensible_w} W) should equal electric_w ({electric_w} W)"
    );
}

/// Resolve an HPXML document into equipment specs with the empty defaults
/// store, the same entry point the engine uses at assembly.
fn resolve_specs(xml: &str) -> Vec<EquipmentSpec> {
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

/// Build a config from a spec with the dwelling's indoor zone map (as
/// assembly injects it) and step one interval at the given schedule row.
fn stepped_spec_power_w(
    spec: &EquipmentSpec,
    schedule: &ScheduleTimeSeries,
    row: usize,
    end_use: EndUse,
    equipment_type: &'static str,
) -> f64 {
    let mut config = equipment_config_from_spec(spec);
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map.insert(hares_types::ZoneRole::Indoor, ZoneId(1));
    config.zone_map = Some(zone_map);
    let mut load = ScheduledLoad::new(config.clone(), end_use, equipment_type);
    let env = base_env(payload_for_row(schedule, row));
    load.init(&config, &env).expect("scheduled load init");
    let mut ports = PortSlots::from_declarations(load.ports());
    load.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("scheduled load step");
    ports.electrical.net_active_w()
}

const SECONDS_PER_YEAR: f64 = 31_536_000.0;
const FLAT_24H: &str = "1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,\
                        1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0";

/// A `UsageMultiplier` must scale a scheduled load exactly once, whichever
/// schedule source the resolver picked. On the daily-profile path the
/// resolver must not pre-scale the annual energy while the load also applies
/// the multiplier; on the column path the load must apply it at all.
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

#[test]
fn refrigerator_usage_multiplier_applies_once_on_the_daily_profile_path() {
    let mut specs = resolve_specs(&refrigerator_xml());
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
    let actual_w = stepped_spec_power_w(spec, &schedule, 0, EndUse::REFRIGERATION, "Refrigerator");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "Refrigerator at fraction 1.0 must draw {expected_w:.4} W (600 kWh x 2.0 / year); \
         got {actual_w:.4} W, i.e. UsageMultiplier applied twice \
         (annual_electric_j = {:?} J)",
        spec.parameters.get("annual_electric_j")
    );
}

#[test]
fn mels_usage_multiplier_applies_on_the_column_path() {
    let mut specs = resolve_specs(mels_xml());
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
    let actual_w = stepped_spec_power_w(spec, &schedule, 0, EndUse::PLUG_LOADS, "MELs");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "MELs at column fraction 1.0 must draw {expected_w:.4} W (1000 kWh x 2.0 / year); \
         got {actual_w:.4} W, i.e. UsageMultiplier was dropped"
    );
}

#[test]
fn refrigerator_usage_multiplier_applies_once_on_the_column_path() {
    let mut specs = resolve_specs(&refrigerator_xml());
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
    assert_eq!(
        spec.parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("column"),
        "this case must exercise the ColumnRef path"
    );
    let expected_w = 600.0 * 3.6e6 * 2.0 / SECONDS_PER_YEAR;
    let actual_w = stepped_spec_power_w(spec, &schedule, 0, EndUse::REFRIGERATION, "Refrigerator");
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "Refrigerator on a CSV column at fraction 1.0 must draw {expected_w:.4} W; \
         got {actual_w:.4} W"
    );
}

fn repo_defaults_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .join("python/hares/defaults")
}

/// HVAC with no HPXML-derived setpoints and no schedule setpoint column, run
/// against the repository's defaults directory, takes OS-HPXML's default
/// setpoints (68 °F heating, 78 °F cooling).
#[test]
fn hvac_without_setpoints_takes_the_os_hpxml_defaults() {
    let defaults_dir = repo_defaults_dir();

    let mut specs = vec![
        EquipmentSpec {
            instance_name: None,
            name: "ASHP Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                EquipmentConfig::from_typed(
                    "ASHP Heater".to_string(),
                    "ASHP Heater".to_string(),
                    HeatPumpHeaterConfig {
                        common: HeatPumpCommonConfig {
                            plf_cd: None,
                            speed_control_mode: None,
                            zone_id: Some(1),
                            ..HeatPumpCommonConfig::default()
                        },
                        ..HeatPumpHeaterConfig::default()
                    },
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        },
        EquipmentSpec {
            instance_name: None,
            name: "ASHP Cooler".to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                EquipmentConfig::from_typed(
                    "ASHP Cooler".to_string(),
                    "ASHP Cooler".to_string(),
                    HeatPumpCoolerConfig {
                        common: HeatPumpCommonConfig {
                            plf_cd: None,
                            speed_control_mode: None,
                            zone_id: Some(1),
                            ..HeatPumpCommonConfig::default()
                        },
                        ..HeatPumpCoolerConfig::default()
                    },
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        },
    ];

    let mut schedule = make_schedule(&[("occupants", &[1.0, 1.0, 1.0])]);
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        Some(&hares_input::load_default_profiles(&defaults_dir).expect("the profiles load")),
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    // Heater: 68 °F.
    let heater_typed = specs[0]
        .typed_config
        .as_ref()
        .expect("ASHP Heater must have typed config");
    let ConfigPayload::Typed {
        data: heater_data, ..
    } = &heater_typed.payload
    else {
        panic!("ASHP Heater config must be Typed");
    };
    let heater_obj = heater_data
        .as_object()
        .expect("heater typed data must be an object");

    let heater_source: ScheduleSourceConfig = serde_json::from_value(
        heater_obj
            .get("setpoint")
            .and_then(|sp| sp.get("heating_setpoint_source"))
            .cloned()
            .expect("heater must have the default heating_setpoint_source"),
    )
    .expect("heater source must deserialize");
    assert!(
        matches!(
            &heater_source,
            ScheduleSourceConfig::DailyProfile { weekday, max_value, .. }
            if (weekday[0] - 20.0).abs() < 1e-12
            && (max_value - 1.0).abs() < 1e-12
        ),
        "expected DailyProfile with weekday[0]=20°C and max_value=1.0, got {heater_source:?}"
    );
    assert!(
        heater_obj
            .get("setpoint")
            .and_then(|sp| sp.get("cooling_setpoint_source"))
            .is_none(),
        "heater must not get a cooling setpoint source"
    );

    // Cooler: 78 °F.
    let cooler_typed = specs[1]
        .typed_config
        .as_ref()
        .expect("ASHP Cooler must have typed config");
    let ConfigPayload::Typed {
        data: cooler_data, ..
    } = &cooler_typed.payload
    else {
        panic!("ASHP Cooler config must be Typed");
    };
    let cooler_obj = cooler_data
        .as_object()
        .expect("cooler typed data must be an object");

    let cooler_source: ScheduleSourceConfig = serde_json::from_value(
        cooler_obj
            .get("setpoint")
            .and_then(|sp| sp.get("cooling_setpoint_source"))
            .cloned()
            .expect("cooler must have the default cooling_setpoint_source"),
    )
    .expect("cooler source must deserialize");
    let expected_cooling_c = (78.0 - 32.0) * 5.0 / 9.0;
    assert!(
        matches!(
            &cooler_source,
            ScheduleSourceConfig::DailyProfile { weekday, max_value, .. }
            if (weekday[0] - expected_cooling_c).abs() < 1e-12
            && (max_value - 1.0).abs() < 1e-12
        ),
        "expected DailyProfile with weekday[0]={expected_cooling_c} °C and max_value=1.0, \
         got {cooler_source:?}"
    );
    assert!(
        cooler_obj
            .get("setpoint")
            .and_then(|sp| sp.get("heating_setpoint_source"))
            .is_none(),
        "cooler must not get a heating setpoint source"
    );
}

/// Verify that a DailyProfile schedule produces different power output on a
/// weekday vs a weekend day at the same hour (noon). This confirms that the
/// distinct weekday/weekend fractions in the defaults CSV are exercised at
/// simulation runtime.
#[test]
fn daily_profile_produces_different_weekday_vs_weekend_power_at_noon() {
    let dir = tempdir().expect("temp defaults dir");
    write_default_profile_csv_different_weekend(dir.path());

    let mut schedule = make_schedule(&[("occupants", &vec![1.0_f64; 48])]);
    let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        Some(&hares_input::load_default_profiles(dir.path()).expect("the profiles load")),
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed with valid config");

    assert_eq!(
        specs[0]
            .parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("daily_profile")
    );

    let config = equipment_config_from_spec(&specs[0]);

    let weekday_noon = FixedOffset::east_opt(0)
        .unwrap()
        .with_ymd_and_hms(2026, 3, 24, 12, 0, 0)
        .single()
        .expect("valid timestamp");
    assert_eq!(
        weekday_noon.weekday().num_days_from_monday(),
        1,
        "March 24 2026 is a Tuesday"
    );

    let weekend_noon = FixedOffset::east_opt(0)
        .unwrap()
        .with_ymd_and_hms(2026, 3, 28, 12, 0, 0)
        .single()
        .expect("valid timestamp");
    assert_eq!(
        weekend_noon.weekday().num_days_from_monday(),
        5,
        "March 28 2026 is a Saturday"
    );

    let weekday_env = base_env(payload_for_row(&schedule, 12));
    let weekend_env = base_env(payload_for_row(&schedule, 12));

    let weekday_env = EnvironmentState {
        current_time: weekday_noon,
        ..weekday_env
    };
    let weekend_env = EnvironmentState {
        current_time: weekend_noon,
        ..weekend_env
    };

    let mut eq_wd = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Indoor Lighting");
    eq_wd
        .init(&config, &weekday_env)
        .expect("weekday init should pass");
    let mut ports_wd = PortSlots::from_declarations(eq_wd.ports());
    eq_wd
        .step(&weekday_env, Duration::from_secs(3600), &mut ports_wd)
        .expect("weekday step should pass");
    let weekday_kw = ports_wd.electrical.net_active_w();

    let mut eq_we = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Indoor Lighting");
    eq_we
        .init(&config, &weekend_env)
        .expect("weekend init should pass");
    let mut ports_we = PortSlots::from_declarations(eq_we.ports());
    eq_we
        .step(&weekend_env, Duration::from_secs(3600), &mut ports_we)
        .expect("weekend step should pass");
    let weekend_kw = ports_we.electrical.net_active_w();

    assert!(
        (weekday_kw - weekend_kw).abs() > 1e-12,
        "weekday and weekend power at noon must differ for occupancy-driven schedules; \
         weekday={weekday_kw}, weekend={weekend_kw}"
    );
}

/// Write a test defaults CSV with dramatically different weekday/weekend noon fractions
/// so the integration test has a strong, unambiguous signal.
fn write_default_profile_csv_different_weekend(path: &std::path::Path) {
    let mut csv = String::from("Category,Name,OCHRE Name,OCHRE Element,Values\n");
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,weekday_fractions,\"0.01,0.01,0.01,0.01,0.01,0.01,0.02,0.03,0.05,0.08,0.10,0.12,0.10,0.08,0.06,0.05,0.08,0.12,0.18,0.20,0.22,0.20,0.10,0.04\"\n",
    );
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,weekend_fractions,\"0.01,0.01,0.01,0.01,0.01,0.01,0.02,0.03,0.08,0.18,0.25,0.35,0.38,0.30,0.25,0.20,0.18,0.18,0.20,0.22,0.22,0.20,0.10,0.04\"\n",
    );
    csv.push_str(
        "Schedules,Lighting,Indoor Lighting,month_multipliers,\"1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0\"\n",
    );
    std::fs::write(path.join("Default Schedule Parameters.csv"), csv)
        .expect("write default profile csv");
}
