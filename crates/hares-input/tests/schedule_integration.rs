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
    EquipmentSpec, ScheduleColumn, ScheduleInjectionContext, ScheduleTimeSeries,
    ScheduleTimestampOrigin, inject_schedule_into_specs,
    inject_schedule_into_specs_with_pre_period, resolve_equipment,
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
        data.push(ScheduleColumn::from_values(col.to_vec()));
    }

    ScheduleTimeSeries {
        timestamps: Arc::new(timestamps),
        column_names,
        columns: data,
        column_index,
        source_step_secs: 60,
        column_aggregations: vec![hares_input::ColumnAggregation::Mean; columns.len()],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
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
        distribution_system_idref: None,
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
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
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
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        },
        schedule_row: None,
        unavailable_periods: hares_types::UnavailablePeriodState::default(),
        domains: hares_types::DomainSlots::default(),
        equipment_telemetry: std::collections::HashMap::new(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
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
        interzone_exchanges: Vec::new(),
    });
    env
}

fn payload_for_row(schedule: &ScheduleTimeSeries, row: usize) -> Vec<f64> {
    schedule.columns.iter().map(|col| col.get(row)).collect()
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

    let expected_w = schedule.columns[col_idx].get(0);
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

/// The per-step power a compact `[start_step, end_step, power_w, ...]`
/// triple list replays: each interval's steps carry its averaged power.
fn power_from_triples(triples: &[f64], schedule_len: usize) -> Vec<f64> {
    let mut power = vec![0.0; schedule_len];
    for triple in triples.as_chunks::<3>().0 {
        let start = triple[0] as usize;
        let end = triple[1] as usize;
        for slot in &mut power[start..end] {
            *slot = triple[2];
        }
    }
    power
}

/// The resolver emits the compact event triples in place of the expanded
/// `event_power_w_series`, and the event load's replay consumes them to the
/// interval power at every row. This is the producer-to-consumer wiring for
/// the compact shape.
#[test]
fn io_injection_compact_event_triples_drive_the_event_replay() {
    let fractions = [0.0, 1.0, 0.5, 0.0, 2.0, 2.0, 0.0];
    let mut schedule = make_schedule(&[("dishwasher", &fractions)]);
    let mut specs = vec![make_spec("Dishwasher", 400.0)];
    inject_schedule_into_specs(
        &mut specs,
        &mut schedule,
        None,
        &DefaultsStore::empty(),
        &mut Vec::new(),
    )
    .expect("inject_schedule_into_specs should succeed");

    let spec = &specs[0];
    assert!(
        spec.parameters.contains_key("event_power_events"),
        "the resolver must emit the compact event triples"
    );
    assert!(
        !spec.parameters.contains_key("event_power_w_series"),
        "the compact extraction replaces the expanded event_power_w_series"
    );

    // The peak the resolver derives: annual energy over the year's seconds,
    // divided by the column mean fraction.
    let annual_j = spec
        .parameters
        .get("annual_electric_j")
        .and_then(Value::as_f64)
        .expect("annual_electric_j");
    let mean_fraction = fractions.iter().sum::<f64>() / fractions.len() as f64;
    let max_w = (annual_j / hares_physics::constants::SECONDS_PER_YEAR) / mean_fraction;
    let triples: Vec<f64> = spec
        .parameters
        .get("event_power_events")
        .and_then(Value::as_array)
        .expect("event_power_events must be an array")
        .iter()
        .map(|value| value.as_f64().expect("event power is numeric"))
        .collect();
    assert_eq!(
        triples,
        vec![1.0, 3.0, (max_w + 0.5 * max_w) / 2.0, 4.0, 6.0, 2.0 * max_w],
        "the compact triples carry the runs' step bounds and averaged powers"
    );
    assert_eq!(
        spec.parameters
            .get("event_schedule_len")
            .and_then(Value::as_f64),
        Some(fractions.len() as f64),
        "the compact schedule length is the source rows at one step per row"
    );

    let config = equipment_config_from_spec_with_extras(
        spec,
        &[
            ("active_power_w", 1500.0.into()),
            ("active_duration_s", 60.0.into()),
        ],
        &[],
    )
    .with_rng_stream(RngStream::event_load(dwelling_seed(0, 0), &spec.name));

    let mut eq = WetAppliance::new(config.clone(), "Dishwasher");
    let mut env = base_env(payload_for_row(&schedule, 0));
    eq.init(&config, &env).expect("event load init should pass");

    let expected = power_from_triples(&triples, fractions.len());
    for (row, expected_w) in expected.iter().enumerate() {
        env.schedule_row = Some(row);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(3600), &mut ports)
            .expect("event load step should pass");
        assert!(
            (ports.electrical.load_power_w - expected_w).abs() < 1e-6,
            "row {row}: the compact replay must publish {expected_w} W, got {} W",
            ports.electrical.load_power_w
        );
    }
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
    zone_map
        .insert(hares_types::ZoneRecord::new(
            hares_types::ZoneId(1),
            "conditioned",
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ))
        .expect("unique conditioned zone");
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

/// Step one interval at the given schedule row and return its electric draw.
fn stepped_spec_power_w(
    spec: &EquipmentSpec,
    schedule: &ScheduleTimeSeries,
    row: usize,
    end_use: EndUse,
    equipment_type: &'static str,
) -> f64 {
    step_scheduled_load(spec, schedule, row, end_use, equipment_type).electrical_w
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
            distribution_system_idref: None,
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
                            design_airflow_m3_s: None,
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
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        },
        EquipmentSpec {
            distribution_system_idref: None,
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
                            design_airflow_m3_s: None,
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
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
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

const FLAT_12M: &str = "1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0";

/// The usage multiplier every integration case applies, distinct from 1.0
/// so a dropped or doubled application is visible.
const CASE_MULTIPLIER: f64 = 2.5;

/// One HPXML scheduled-load family, electric or gas, whose `UsageMultiplier`
/// must reach `ScheduledLoad` unscaled and be applied exactly once and whose
/// energy must route onto the carrier's own source. `body` is the
/// `<BuildingDetails>` content after the standard summary, with `{m}` the
/// usage multiplier and flat schedule fractions so either schedule tier
/// evaluates to fraction 1.0.
struct LoadFamilyCase {
    spec_name: &'static str,
    end_use: EndUse,
    equipment_type: &'static str,
    csv_column: &'static str,
    body: String,
}

fn lighting_body(enclosure: &str, location: &str, prefix: &str) -> String {
    format!(
        "{enclosure}<Lighting>\
         <LightingGroup><Location>{location}</Location>\
         <LightingType><LightEmittingDiode/></LightingType>\
         <FractionofUnitsInLocation>1.0</FractionofUnitsInLocation>\
         <Load><Units>kWh/year</Units><Value>1000</Value></Load></LightingGroup>\
         <extension><{prefix}UsageMultiplier>{{m}}</{prefix}UsageMultiplier>\
         <{prefix}WeekdayScheduleFractions>{FLAT_24H}</{prefix}WeekdayScheduleFractions>\
         <{prefix}WeekendScheduleFractions>{FLAT_24H}</{prefix}WeekendScheduleFractions>\
         <{prefix}MonthlyScheduleMultipliers>{FLAT_12M}</{prefix}MonthlyScheduleMultipliers>\
         </extension></Lighting>"
    )
}

/// The HPXML bodies for every electric load family a `UsageMultiplier`
/// must scale once: an explicit-energy appliance, each lighting location,
/// the ceiling fan, and the pool pump.
fn usage_multiplier_cases() -> Vec<LoadFamilyCase> {
    let slab = "<Enclosure><Walls/><Foundations><Foundation>\
                <FoundationType><SlabOnGrade/></FoundationType>\
                </Foundation></Foundations></Enclosure>";
    let garage = "<Enclosure><Walls/><Garages><Garage>\
                  <FloorArea units=\"ft2\">400</FloorArea></Garage></Garages>\
                  <Foundations><Foundation>\
                  <FoundationType><SlabOnGrade/></FoundationType>\
                  </Foundation></Foundations></Enclosure>";
    let finished_basement = "<Enclosure><Walls/><Foundations><Foundation>\
                             <FoundationType><Basement><Conditioned>true</Conditioned>\
                             </Basement></FoundationType></Foundation></Foundations></Enclosure>";
    vec![
        LoadFamilyCase {
            spec_name: "Freezer",
            end_use: EndUse::REFRIGERATION,
            equipment_type: "Freezer",
            csv_column: "freezer",
            body: format!(
                "{slab}<Appliances><Freezer><SystemIdentifier id=\"Freezer1\"/>\
                 <RatedAnnualkWh>500</RatedAnnualkWh><extension>\
                 <UsageMultiplier>{{m}}</UsageMultiplier>\
                 <WeekdayScheduleFractions>{FLAT_24H}</WeekdayScheduleFractions>\
                 <WeekendScheduleFractions>{FLAT_24H}</WeekendScheduleFractions>\
                 <MonthlyScheduleMultipliers>{FLAT_12M}</MonthlyScheduleMultipliers>\
                 </extension></Freezer></Appliances>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Indoor Lighting",
            end_use: EndUse::LIGHTING,
            equipment_type: "Indoor Lighting",
            csv_column: "lighting_interior",
            body: lighting_body(slab, "interior", "Interior"),
        },
        LoadFamilyCase {
            spec_name: "Exterior Lighting",
            end_use: EndUse::LIGHTING,
            equipment_type: "Exterior Lighting",
            csv_column: "lighting_exterior",
            body: lighting_body(slab, "exterior", "Exterior"),
        },
        LoadFamilyCase {
            spec_name: "Garage Lighting",
            end_use: EndUse::LIGHTING,
            equipment_type: "Garage Lighting",
            csv_column: "lighting_garage",
            body: lighting_body(garage, "garage", "Garage"),
        },
        LoadFamilyCase {
            spec_name: "Basement Lighting",
            end_use: EndUse::LIGHTING,
            equipment_type: "Basement Lighting",
            csv_column: "lighting_basement",
            // A basement lighting group reads the interior multiplier and
            // schedule fractions.
            body: lighting_body(finished_basement, "basement", "Interior"),
        },
        LoadFamilyCase {
            spec_name: "Ceiling Fan",
            end_use: EndUse::CEILING_FAN,
            equipment_type: "Ceiling Fan",
            csv_column: "ceiling_fan",
            body: format!(
                "{slab}<Lighting><CeilingFan><SystemIdentifier id=\"CeilingFan1\"/>\
                 <Count>1</Count><Airflow><Efficiency>70.0</Efficiency></Airflow>\
                 <extension><UsageMultiplier>{{m}}</UsageMultiplier>\
                 <WeekdayScheduleFractions>{FLAT_24H}</WeekdayScheduleFractions>\
                 <WeekendScheduleFractions>{FLAT_24H}</WeekendScheduleFractions>\
                 <MonthlyScheduleMultipliers>{FLAT_12M}</MonthlyScheduleMultipliers>\
                 </extension></CeilingFan></Lighting>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Pool Pump",
            end_use: EndUse::POOL_PUMP,
            equipment_type: "Pool Pump",
            csv_column: "pool_pump",
            body: format!(
                "{slab}<Pools><Pool><Type>unknown</Type><Pumps><Pump>\
                 <SystemIdentifier id=\"PoolPump1\"/>\
                 <Load><Units>kWh/year</Units><Value>2700</Value></Load>\
                 <extension><UsageMultiplier>{{m}}</UsageMultiplier>\
                 <WeekdayScheduleFractions>{FLAT_24H}</WeekdayScheduleFractions>\
                 <WeekendScheduleFractions>{FLAT_24H}</WeekendScheduleFractions>\
                 <MonthlyScheduleMultipliers>{FLAT_12M}</MonthlyScheduleMultipliers>\
                 </extension></Pump></Pumps></Pool></Pools>"
            ),
        },
    ]
}

/// Wrap a `<BuildingDetails>` body in the standard summary every load
/// family needs.
fn load_document(body: &str) -> String {
    format!(
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
             <Building><BuildingDetails>
               <BuildingSummary>
                 <Site><SiteType>suburban</SiteType></Site>
                 <BuildingConstruction>
                   <ConditionedFloorArea>1000</ConditionedFloorArea>
                   <ConditionedBuildingVolume>8000</ConditionedBuildingVolume>
                   <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                   <NumberofBedrooms>3</NumberofBedrooms>
                 </BuildingConstruction>
               </BuildingSummary>
               {body}
             </BuildingDetails></Building>
           </HPXML>"#
    )
}

/// Resolve a case's document at `multiplier` and inject the schedule on the
/// requested tier, returning the resolved spec and the mutated schedule.
fn resolve_case(
    case: &LoadFamilyCase,
    multiplier: f64,
    use_column: bool,
) -> (EquipmentSpec, ScheduleTimeSeries) {
    let body = case.body.replace("{m}", &multiplier.to_string());
    let mut specs = resolve_specs(&load_document(&body));
    let mut schedule = if use_column {
        make_schedule(&[(case.csv_column, &[1.0, 1.0])])
    } else {
        make_schedule(&[("occupants", &[1.0])])
    };
    inject_schedule_into_specs_with_pre_period(
        &mut specs,
        &mut schedule,
        None,
        1,
        None,
        &DefaultsStore::empty(),
        ScheduleInjectionContext {
            ceiling_fan_months: Some([1.0; 12]),
        },
        &mut Vec::new(),
    )
    .expect("inject schedule");
    let spec = specs
        .into_iter()
        .find(|s| s.name == case.spec_name)
        .unwrap_or_else(|| panic!("{} spec", case.spec_name));
    (spec, schedule)
}

/// The multiplier must reach the scheduled load unscaled and be applied
/// exactly once: the `m` run's annual energy equals the `1.0` run's, and
/// its stepped power is `m` times the baseline's, i.e.
/// `P = annual_J * m / 31_536_000` with `annual_J` the unscaled energy.
///
/// Reading `annual_J` from the multiplier run alone would not catch a
/// resolver that folded `m` into the annual energy, because both sides
/// would then carry the extra factor; the `1.0` baseline pins the unscaled
/// reference independently.
fn assert_multiplier_scales_once(case: &LoadFamilyCase, use_column: bool, source: &str) {
    let (spec, schedule) = resolve_case(case, CASE_MULTIPLIER, use_column);
    assert_eq!(
        spec.parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some(source),
        "{}: expected the {source} tier",
        case.spec_name
    );
    assert_eq!(
        spec.parameters
            .get("usage_multiplier")
            .and_then(Value::as_f64),
        Some(CASE_MULTIPLIER),
        "{}: the multiplier must reach the scheduled load",
        case.spec_name
    );
    let annual_j = spec
        .parameters
        .get("annual_electric_j")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("{}: annual_electric_j must be present", case.spec_name));

    let (baseline_spec, baseline_schedule) = resolve_case(case, 1.0, use_column);
    let baseline_j = baseline_spec
        .parameters
        .get("annual_electric_j")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("{}: baseline annual_electric_j", case.spec_name));
    assert!(
        (annual_j - baseline_j).abs() <= 1e-12 * baseline_j,
        "{}: the resolved annual energy must not include the multiplier \
         (m={CASE_MULTIPLIER} gave {annual_j}, m=1.0 gave {baseline_j})",
        case.spec_name
    );

    let actual_w = stepped_spec_power_w(
        &spec,
        &schedule,
        0,
        case.end_use.clone(),
        case.equipment_type,
    );
    let expected_w = baseline_j * CASE_MULTIPLIER / SECONDS_PER_YEAR;
    assert!(
        (actual_w - expected_w).abs() <= 1e-9 * expected_w,
        "{}: expected {expected_w} W = annual_J({baseline_j}) * m({CASE_MULTIPLIER}) / year, \
         got {actual_w} W",
        case.spec_name
    );

    let baseline_w = stepped_spec_power_w(
        &baseline_spec,
        &baseline_schedule,
        0,
        case.end_use.clone(),
        case.equipment_type,
    );
    let expected_baseline_w = baseline_j / SECONDS_PER_YEAR;
    assert!(
        (baseline_w - expected_baseline_w).abs() <= 1e-9 * expected_baseline_w,
        "{}: the multiplier-1.0 baseline must draw annual_J / year ({expected_baseline_w} W), \
         got {baseline_w} W",
        case.spec_name
    );
}

/// The HPXML profile tier: with no CSV column for the equipment, the
/// spec's flat HPXML fractions drive a `daily_profile` source.
#[test]
fn electric_load_families_apply_usage_multiplier_once_on_the_profile_path() {
    for case in usage_multiplier_cases() {
        assert_multiplier_scales_once(&case, false, "daily_profile");
    }
}

/// The CSV column tier: a flat column for the equipment drives a `column`
/// source and must yield the same single application.
#[test]
fn electric_load_families_apply_usage_multiplier_once_on_the_column_path() {
    for case in usage_multiplier_cases() {
        assert_multiplier_scales_once(&case, true, "column");
    }
}

/// The stepped result of a gas-capable scheduled load: the observable
/// outputs the gas routing contract is stated in.
struct SteppedLoad {
    electrical_w: f64,
    gas_w: f64,
    fuel: FuelType,
    expected_mean_w: Option<hares_equipment::ExpectedMeanPower>,
    zone_sensible_gain_w: Option<f64>,
}

/// Step one interval of a resolved scheduled load and collect its electric
/// draw, fuel draw, carrier, expected mean power, and sensible zone gain.
fn step_scheduled_load(
    spec: &EquipmentSpec,
    schedule: &ScheduleTimeSeries,
    row: usize,
    end_use: EndUse,
    equipment_type: &'static str,
) -> SteppedLoad {
    let mut config = equipment_config_from_spec(spec);
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map
        .insert(hares_types::ZoneRecord::new(
            ZoneId(1),
            "conditioned",
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ))
        .expect("unique zone");
    zone_map
        .assign_role(hares_types::ZoneRole::Garage, ZoneId(1))
        .expect("known zone");
    zone_map
        .assign_role(hares_types::ZoneRole::Basement, ZoneId(1))
        .expect("known zone");
    config.zone_map = Some(zone_map);
    let mut load = ScheduledLoad::new(config.clone(), end_use, equipment_type);
    let env = base_env(payload_for_row(schedule, row));
    load.init(&config, &env).expect("scheduled load init");
    let mut ports = PortSlots::from_declarations(load.ports());
    load.step(&env, Duration::from_secs(3600), &mut ports)
        .expect("scheduled load step");
    SteppedLoad {
        electrical_w: ports.electrical.net_active_w(),
        gas_w: ports.fuel.get(FuelType::Gas),
        fuel: load.descriptor().fuel,
        expected_mean_w: load.expected_mean_power_w(),
        zone_sensible_gain_w: ports
            .thermal
            .first()
            .map(|thermal| thermal.heat().sensible_w()),
    }
}

/// The HPXML bodies for every gas load family whose `annual_gas_j` must
/// route onto `gas_schedule_source` and scale with `UsageMultiplier` exactly
/// once.
fn gas_scheduled_load_cases() -> Vec<LoadFamilyCase> {
    let slab = "<Enclosure><Walls/><Foundations><Foundation>\
                <FoundationType><SlabOnGrade/></FoundationType>\
                </Foundation></Foundations></Enclosure>";
    let extension = format!(
        "<extension><UsageMultiplier>{{m}}</UsageMultiplier>\
         <WeekdayScheduleFractions>{FLAT_24H}</WeekdayScheduleFractions>\
         <WeekendScheduleFractions>{FLAT_24H}</WeekendScheduleFractions>\
         <MonthlyScheduleMultipliers>{FLAT_12M}</MonthlyScheduleMultipliers>\
         </extension>"
    );
    vec![
        LoadFamilyCase {
            spec_name: "Gas Grill",
            end_use: EndUse::COOKING,
            equipment_type: "Gas Grill",
            csv_column: "fuel_loads_grill",
            body: format!(
                "{slab}<MiscLoads><FuelLoad><SystemIdentifier id=\"grill1\"/>\
                 <FuelLoadType>grill</FuelLoadType>\
                 <Load><Units>therm/year</Units><Value>100</Value></Load>\
                 {extension}</FuelLoad></MiscLoads>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Gas Fireplace",
            end_use: EndUse::OTHER,
            equipment_type: "Gas Fireplace",
            csv_column: "fuel_loads_fireplace",
            body: format!(
                "{slab}<MiscLoads><FuelLoad><SystemIdentifier id=\"fireplace1\"/>\
                 <FuelLoadType>fireplace</FuelLoadType>\
                 <Load><Units>therm/year</Units><Value>80</Value></Load>\
                 {extension}</FuelLoad></MiscLoads>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Gas Lighting",
            end_use: EndUse::LIGHTING,
            equipment_type: "Gas Lighting",
            csv_column: "fuel_loads_lighting",
            body: format!(
                "{slab}<MiscLoads><FuelLoad><SystemIdentifier id=\"gaslight1\"/>\
                 <FuelLoadType>lighting</FuelLoadType>\
                 <Load><Units>therm/year</Units><Value>30</Value></Load>\
                 {extension}</FuelLoad></MiscLoads>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Pool Heater",
            end_use: EndUse::POOL_HEATER,
            equipment_type: "Pool Heater",
            csv_column: "pool_heater",
            body: format!(
                "{slab}<Pools><Pool><Type>unknown</Type><Heater>\
                 <SystemIdentifier id=\"poolheater1\"/>\
                 <Load><Units>therm/year</Units><Value>200</Value></Load>\
                 {extension}</Heater></Pool></Pools>"
            ),
        },
        LoadFamilyCase {
            spec_name: "Spa Heater",
            end_use: EndUse::SPA_HEATER,
            equipment_type: "Spa Heater",
            csv_column: "permanent_spa_heater",
            body: format!(
                "{slab}<HotTubs><HotTub><Type>unknown</Type><Heater>\
                 <SystemIdentifier id=\"spaheater1\"/>\
                 <Load><Units>therm/year</Units><Value>50</Value></Load>\
                 {extension}</Heater></HotTub></HotTubs>"
            ),
        },
    ]
}

/// A gas scheduled load must route `annual_gas_j` onto `gas_schedule_source`,
/// draw zero electric power, classify as `FuelType::Gas`, report a zero
/// expected mean power, and scale `ports.fuel` linearly with the usage
/// multiplier: `P = annual_gas_j * m / 31_536_000`.
fn assert_gas_load_routes_and_scales(case: &LoadFamilyCase, use_column: bool) -> SteppedLoad {
    let (spec, schedule) = resolve_case(case, CASE_MULTIPLIER, use_column);
    let expected_source = if use_column {
        "column"
    } else {
        "daily_profile"
    };
    assert_eq!(
        spec.parameters
            .get("gas_schedule_source")
            .and_then(Value::as_str),
        Some(expected_source),
        "{}: expected the {expected_source} gas tier",
        case.spec_name
    );
    assert_eq!(
        spec.parameters
            .get("power_schedule_source")
            .and_then(Value::as_str),
        Some("constant"),
        "{}: a gas-only load must draw no electric power",
        case.spec_name
    );
    assert_eq!(
        spec.parameters
            .get("power_constant_w")
            .and_then(Value::as_f64),
        Some(0.0),
        "{}: the electric carrier must be an explicit zero",
        case.spec_name
    );
    assert_eq!(
        spec.parameters
            .get("usage_multiplier")
            .and_then(Value::as_f64),
        Some(CASE_MULTIPLIER),
        "{}: the multiplier must reach the scheduled load",
        case.spec_name
    );
    let annual_gas_j = spec
        .parameters
        .get("annual_gas_j")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("{}: annual_gas_j must be present", case.spec_name));
    let (baseline_spec, baseline_schedule) = resolve_case(case, 1.0, use_column);
    let baseline_annual_gas_j = baseline_spec
        .parameters
        .get("annual_gas_j")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("{}: baseline annual_gas_j", case.spec_name));
    assert!(
        (annual_gas_j - baseline_annual_gas_j).abs()
            <= 1e-12 * baseline_annual_gas_j.abs().max(1.0),
        "{}: the resolved annual gas energy must not include the multiplier \
         (m={CASE_MULTIPLIER} gave {annual_gas_j}, m=1.0 gave {baseline_annual_gas_j})",
        case.spec_name
    );

    let stepped = step_scheduled_load(
        &spec,
        &schedule,
        0,
        case.end_use.clone(),
        case.equipment_type,
    );
    assert_eq!(
        stepped.fuel,
        FuelType::Gas,
        "{}: the load must classify as gas",
        case.spec_name
    );
    assert_eq!(
        stepped.expected_mean_w,
        Some(hares_equipment::ExpectedMeanPower::W(0.0)),
        "{}: a gas-only load has zero expected electric mean",
        case.spec_name
    );
    assert_eq!(
        stepped.electrical_w, 0.0,
        "{}: a gas-only load must draw zero electric power",
        case.spec_name
    );
    let expected_gas_w = baseline_annual_gas_j * CASE_MULTIPLIER / SECONDS_PER_YEAR;
    assert!(
        (stepped.gas_w - expected_gas_w).abs() <= 1e-9 * expected_gas_w,
        "{}: expected ports.fuel {expected_gas_w} W = annual_gas_j({baseline_annual_gas_j}) * m({CASE_MULTIPLIER}) / year, got {}",
        case.spec_name,
        stepped.gas_w
    );

    let baseline = step_scheduled_load(
        &baseline_spec,
        &baseline_schedule,
        0,
        case.end_use.clone(),
        case.equipment_type,
    );
    let expected_baseline_w = baseline_annual_gas_j / SECONDS_PER_YEAR;
    assert!(
        (baseline.gas_w - expected_baseline_w).abs() <= 1e-9 * expected_baseline_w,
        "{}: the multiplier-1.0 baseline must draw annual_gas_j / year \
         ({expected_baseline_w} W), got {} W",
        case.spec_name,
        baseline.gas_w
    );
    stepped
}

/// The HPXML profile tier: with no CSV column for the equipment, the spec's
/// flat HPXML fractions drive a `daily_profile` gas source.
#[test]
fn gas_load_families_route_onto_gas_schedule_source_on_the_profile_path() {
    for case in gas_scheduled_load_cases() {
        assert_gas_load_routes_and_scales(&case, false);
    }
}

/// The CSV column tier: a flat column for the equipment drives a `column`
/// gas source and must yield the same routing and scaling.
#[test]
fn gas_load_families_route_onto_gas_schedule_source_on_the_column_path() {
    for case in gas_scheduled_load_cases() {
        assert_gas_load_routes_and_scales(&case, true);
    }
}

/// A declared zero gas load still has gas identity and a gas source, but
/// neither carrier draws power on either schedule tier.
#[test]
fn declared_zero_gas_load_has_no_draw_on_either_schedule_tier() {
    let mut case = gas_scheduled_load_cases()
        .into_iter()
        .find(|c| c.spec_name == "Gas Fireplace")
        .expect("Gas Fireplace case");
    case.body = case.body.replace("<Value>80</Value>", "<Value>0</Value>");
    for use_column in [false, true] {
        let stepped = assert_gas_load_routes_and_scales(&case, use_column);
        assert_eq!(
            stepped.gas_w, 0.0,
            "a declared zero gas load must draw no fuel"
        );
    }
}

/// A gas fireplace keeps its zone heat gain: the combustion draw flows
/// through the fuel port and the load's sensible gain fraction, so the
/// thermal zone gain is preserved rather than billed as electric power.
#[test]
fn gas_fireplace_zone_gain_is_preserved() {
    let case = gas_scheduled_load_cases()
        .into_iter()
        .find(|c| c.spec_name == "Gas Fireplace")
        .expect("Gas Fireplace case");
    let (spec, schedule) = resolve_case(&case, 1.0, true);
    let stepped = step_scheduled_load(&spec, &schedule, 0, EndUse::OTHER, "Gas Fireplace");

    let sensible_fraction = spec
        .parameters
        .get("sensible_gain_fraction")
        .and_then(Value::as_f64)
        .expect("Gas Fireplace sensible gain fraction");
    let gain = stepped
        .zone_sensible_gain_w
        .expect("Gas Fireplace thermal zone port");
    assert!(
        gain > 0.0,
        "a gas fireplace must still deliver its zone gain; got {gain} W"
    );
    assert!(
        (gain - stepped.gas_w * sensible_fraction).abs() <= 1e-9 * gain,
        "the zone gain ({gain} W) must equal the fuel draw ({}) times the sensible fraction \
         ({sensible_fraction})",
        stepped.gas_w
    );
}

/// An unsupported `FuelLoadType` (including the HPXML catch-all `other`) fails
/// closed at HPXML equipment resolution before schedule injection is reached.
#[test]
fn unsupported_fuel_load_type_fails_closed_at_hpxml_resolution() {
    let xml = load_document(
        "<Enclosure><Foundations><Foundation><SystemIdentifier id=\"f1\"/>\
         <FoundationType><SlabOnGrade/></FoundationType>\
         <Slab><SystemIdentifier id=\"s1\"/><Area>1000</Area></Slab>\
         </Foundation></Foundations></Enclosure>\
         <MiscLoads><FuelLoad><SystemIdentifier id=\"other1\"/>\
         <FuelLoadType>other</FuelLoadType>\
         <Load><Units>therm/year</Units><Value>50</Value></Load>\
         </FuelLoad></MiscLoads>",
    );
    let building = parse_building(&xml).expect("HPXML parses");
    let err = resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("FuelLoadType=other must fail closed at equipment resolution");
    assert!(
        matches!(
            err,
            hares_input::hpxml::HpxmlError::InvalidField {
                path: "MiscLoads/FuelLoad/FuelLoadType",
                system_kind: "Fuel Load",
                system_id: ref id,
                value_received: ref received,
                ..
            } if id == "other1" && received == "other"
        ),
        "expected InvalidField naming MiscLoads/FuelLoad/FuelLoadType and \"other\", got {err:?}"
    );
}
