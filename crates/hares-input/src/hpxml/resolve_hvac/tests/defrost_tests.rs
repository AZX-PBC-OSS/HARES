//! HPXML DefrostModelType policy and heater defrost parameter wiring tests.

use super::*;
use crate::hpxml::parse_xml_document;
use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_equipment::hvac::heat_pump::constants::DEFAULT_DEFROST_TIME_FRACTION;
use hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig;
use hares_equipment::{
    DefrostConfig, DefrostControl, DefrostStrategy, Equipment, EquipmentRegistry,
};
use hares_types::telemetry_keys as tk;
use hares_types::{
    ControlSignal, EnvironmentState, GridState, PortSlots, WeatherState, ZoneId, ZoneState,
};

fn heat_pump_xml(hp_type: &str, id: &str) -> String {
    format!(
        r#"<HeatPump>
            <SystemIdentifier id="{id}"/>
            <HeatPumpType>{hp_type}</HeatPumpType>
            <HeatPumpFuel>electricity</HeatPumpFuel>
            <HeatingCapacity>18000</HeatingCapacity>
            <CoolingCapacity>18000</CoolingCapacity>
            <CompressorType>single stage</CompressorType>
            <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
            <BackupType>integrated</BackupType>
            <BackupSystemFuel>electricity</BackupSystemFuel>
            <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
            <BackupHeatingCapacity>10000</BackupHeatingCapacity>
        </HeatPump>"#
    )
}

fn resolve_with_defrost_model(
    systems: &str,
    model: Option<DefrostModelType>,
) -> Result<Vec<EquipmentSpec>, HpxmlError> {
    let xml = format!(
        r#"<HPXML><Building><BuildingDetails>
            <Systems>{systems}</Systems>
        </BuildingDetails></Building></HPXML>"#
    );
    let root = parse_xml_document(&xml).expect("XML must parse");
    let details = root
        .path(&[&BUILDING, &BUILDING_DETAILS])
        .expect("details must exist")
        .clone();
    let mut building = empty_building(vec![conditioned_zone()]);
    building.details_xml = details;
    building.defrost_model_type = model;
    let mut specs = Vec::new();
    resolve_hvac(
        &building,
        None,
        &DefaultsStore::empty(),
        &mut specs,
        &mut Vec::new(),
    )?;
    Ok(specs)
}

fn resolve_heat_pump(
    hp_type: &str,
    id: &str,
    model: Option<DefrostModelType>,
) -> Result<Vec<EquipmentSpec>, HpxmlError> {
    let systems = format!(
        "<HVAC><HVACPlant>{}</HVACPlant></HVAC>",
        heat_pump_xml(hp_type, id)
    );
    resolve_with_defrost_model(&systems, model)
}

fn heater_config(specs: &[EquipmentSpec], name: &str) -> HeatPumpHeaterConfig {
    specs
        .iter()
        .find(|spec| spec.name == name)
        .unwrap_or_else(|| panic!("missing heater spec {name}"))
        .typed_config
        .as_ref()
        .expect("heater typed config")
        .typed()
        .expect("HeatPumpHeaterConfig")
}

fn cold_environment() -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: Default::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 18.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: -5.0,
            outdoor_humidity_ratio: 0.002,
            outdoor_wet_bulb_c: -5.5,
            outdoor_enthalpy_j_kg: 0.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: -8.0,
            pressure_kpa: 101.325,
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
        domains: Default::default(),
        schedule_row: None,
        unavailable_periods: Default::default(),
        equipment_telemetry: Default::default(),
        equipment_core: Default::default(),
        current_time: FixedOffset::east_opt(0)
            .expect("offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid timestamp"),
        dst_offset_secs: 0,
        time_res: ChronoDuration::minutes(1),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn step_heater_through_cold_env(
    spec: &EquipmentSpec,
    env: &EnvironmentState,
) -> Box<dyn Equipment> {
    let config = spec.typed_config.as_ref().expect("typed config");
    let mut equipment = EquipmentRegistry::new()
        .create(&spec.name, config.clone())
        .unwrap_or_else(|err| panic!("{} creates: {err}", spec.name));
    equipment
        .init(config, env)
        .unwrap_or_else(|err| panic!("{} initializes: {err}", spec.name));
    equipment
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .expect("heating control applies");
    equipment.update_control(env);
    let mut ports = PortSlots::from_declarations(equipment.ports());
    equipment
        .step(env, std::time::Duration::from_secs(60), &mut ports)
        .unwrap_or_else(|err| panic!("{} steps: {err}", spec.name));
    equipment
}

#[test]
fn absent_and_standard_defrost_models_apply_the_timed_reverse_cycle_policy() {
    for model in [None, Some(DefrostModelType::Standard)] {
        for (hp_type, heater_name, cooler_name) in [
            ("air-to-air", "ASHP Heater", "ASHP Cooler"),
            ("mini-split", "MSHP Heater", "MSHP Cooler"),
        ] {
            let specs = resolve_heat_pump(hp_type, "hp1", model)
                .unwrap_or_else(|err| panic!("{hp_type} {model:?} resolves: {err}"));
            let defrost = heater_config(&specs, heater_name).defrost;
            assert_eq!(defrost.control, DefrostControl::Timed);
            assert_eq!(defrost.strategy, DefrostStrategy::ReverseCycle);
            assert_eq!(defrost.defrost_time_fraction, DEFAULT_DEFROST_TIME_FRACTION);
            assert_eq!(defrost.defrost_time_fraction, 0.058_333);
            assert_eq!(defrost.defrost_eir_coeffs, None);

            let cooler = specs
                .iter()
                .find(|spec| spec.name == cooler_name)
                .unwrap_or_else(|| panic!("missing cooler spec {cooler_name}"));
            for key in [
                "defrost_control",
                "defrost_strategy",
                "defrost_time_fraction",
            ] {
                assert!(
                    !cooler.parameters.contains_key(key),
                    "{cooler_name} must not receive the heater's defrost parameter {key}"
                );
            }
        }
    }
}

#[test]
fn resstock_standard_defrost_model_type_reaches_the_timed_heater_policy() {
    let xml = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/resstock/2025.1/bldg0000004/home.xml"),
    )
    .expect("the ResStock fixture reads");
    let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
    assert_eq!(
        building.defrost_model_type,
        Some(DefrostModelType::Standard),
        "the fixture's <DefrostModelType>standard</DefrostModelType> must land on Building"
    );
    let specs = crate::hpxml::equipment::resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the fixture's equipment resolves");
    let defrost = heater_config(&specs, "ASHP Heater").defrost;
    assert_eq!(defrost.control, DefrostControl::Timed);
    assert_eq!(defrost.strategy, DefrostStrategy::ReverseCycle);
    assert_eq!(defrost.defrost_time_fraction, 0.058_333);
    assert_eq!(defrost.defrost_eir_coeffs, None);
}

#[test]
fn timed_defrost_policy_survives_autosize_rebuild() {
    for (hp_type, heater_name) in [("air-to-air", "ASHP Heater"), ("mini-split", "MSHP Heater")] {
        let specs = resolve_heat_pump(hp_type, "hp1", Some(DefrostModelType::Standard))
            .unwrap_or_else(|err| panic!("{hp_type} resolves: {err}"));
        let spec = specs
            .iter()
            .find(|spec| spec.name == heater_name)
            .expect("heater spec");
        let previous = spec.typed_config.as_ref().expect("previous typed config");
        let mut rebuilt_params = spec.parameters.clone();
        // A rebuild whose parameter bag does not repeat the defrost fields must
        // still retain the resolved policy through the merge.
        rebuilt_params.remove("defrost_control");
        rebuilt_params.remove("defrost_strategy");
        rebuilt_params.remove("defrost_time_fraction");
        rebuilt_params.insert("heating_capacity_w".to_string(), json!(9_000.0));
        let rebuilt =
            rebuild_hvac_typed_config(heater_name, &rebuilt_params, &DuctDseParams::default())
                .expect("heater rebuilds");
        let mut resolved_fields = vec![
            "heating_capacity_w",
            "cooling_capacity_w",
            "fraction_load_served",
            "fraction_heating_load_served",
            "fraction_cooling_load_served",
        ];
        resolved_fields.extend_from_slice(DX_RESOLVED_FIELDS);
        let merged = merge_rebuilt_typed_config(previous, &rebuilt, &resolved_fields, &[])
            .expect("the rebuilt heater merges");
        let merged: HeatPumpHeaterConfig = merged.typed().expect("typed merged heater");
        assert_eq!(merged.defrost.control, DefrostControl::Timed, "{hp_type}");
        assert_eq!(
            merged.defrost.strategy,
            DefrostStrategy::ReverseCycle,
            "{hp_type}"
        );
        assert_eq!(
            merged.defrost.defrost_time_fraction, DEFAULT_DEFROST_TIME_FRACTION,
            "{hp_type}"
        );
        assert_eq!(merged.defrost.defrost_eir_coeffs, None, "{hp_type}");
    }
}

#[test]
fn advanced_defrost_model_fails_closed_for_air_source_heat_pumps() {
    for hp_type in ["air-to-air", "mini-split"] {
        let err = resolve_heat_pump(hp_type, "hp-advanced", Some(DefrostModelType::Advanced))
            .expect_err("advanced DefrostModelType must fail closed");
        let HpxmlError::InvalidField {
            path,
            system_kind,
            system_id,
            value_received,
            reason,
        } = err
        else {
            panic!("{hp_type}: expected InvalidField, got {err:?}");
        };
        assert_eq!(
            path,
            "SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/DefrostModelType"
        );
        assert_eq!(system_kind, "heat pump");
        assert_eq!(system_id, "hp-advanced");
        assert_eq!(value_received, "advanced");
        assert!(
            reason.contains("advanced"),
            "the reason must name the unsupported model, got: {reason}"
        );
    }

    let xml = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/resstock/2025.1/bldg0000004/home.xml"),
    )
    .expect("the ResStock fixture reads")
    .replace(
        "<DefrostModelType>standard</DefrostModelType>",
        "<DefrostModelType>advanced</DefrostModelType>",
    );
    let building = crate::hpxml::parse_hpxml_str(&xml).expect("advanced HPXML parses");
    let err = crate::hpxml::equipment::resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect_err("the real parse-to-resolve path rejects advanced defrost");
    assert!(
        matches!(
            err,
            HpxmlError::InvalidField {
                path: "SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/DefrostModelType",
                system_kind: "heat pump",
                ref system_id,
                ..
            } if system_id == "HeatPump1"
        ),
        "the real resolution error names the path and heat pump, got: {err:?}"
    );
}

#[test]
fn ground_and_water_source_heat_pumps_keep_disabled_defrost_and_on_demand_typed_default() {
    assert_eq!(DefrostConfig::default().control, DefrostControl::OnDemand);
    let env = cold_environment();
    for model in [
        None,
        Some(DefrostModelType::Standard),
        Some(DefrostModelType::Advanced),
    ] {
        for (hp_type, heater_name) in [
            ("ground-to-air", "GSHP Heater"),
            ("water-loop-to-air", "WSHP Heater"),
            ("water-to-air", "WSHP Heater"),
        ] {
            let specs = resolve_heat_pump(hp_type, "hp-loop", model)
                .unwrap_or_else(|err| panic!("{hp_type} {model:?} resolves: {err}"));
            let heater_spec = specs
                .iter()
                .find(|spec| spec.name == heater_name)
                .unwrap_or_else(|| panic!("missing {heater_name}"));
            let defrost = heater_config(&specs, heater_name).defrost;
            assert_eq!(
                defrost,
                DefrostConfig::default(),
                "{hp_type} must keep the typed OnDemand default"
            );
            let equipment = step_heater_through_cold_env(heater_spec, &env);
            assert_eq!(
                equipment.telemetry().get(tk::DEFROST_ACTIVE),
                Some(0.0),
                "{hp_type} must keep runtime defrost disabled"
            );
            assert_eq!(
                equipment.telemetry().get(tk::DEFROST_EXTRA_POWER_W),
                Some(0.0),
                "{hp_type} must meter no defrost power"
            );
        }
    }
}

#[test]
fn defrost_eir_coeffs_and_discrete_cycle_round_trip_and_fail_closed() {
    let coeffs = [0.1528, 0.0, 0.0, 0.0, 0.001, -0.000_2];
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(10_000.0));
    params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
    params.insert("heating_eir".to_string(), json!(0.3));
    params.insert("number_of_speeds".to_string(), json!(1));
    params.insert("defrost_control".to_string(), json!("Timed"));
    params.insert("defrost_eir_coeffs".to_string(), json!(coeffs));
    params.insert("defrost_discrete_cycle".to_string(), json!(false));

    let config =
        try_build_heat_pump_heater_config("ASHP Heater", &params, &DuctDseParams::default(), false)
            .expect("valid defrost fields build");
    let config: HeatPumpHeaterConfig = config.typed().expect("typed heater");
    assert_eq!(config.defrost.defrost_eir_coeffs, Some(coeffs));
    assert!(!config.defrost.defrost_discrete_cycle);

    let mut enabled = params.clone();
    enabled.insert("defrost_discrete_cycle".to_string(), json!(true));
    let config = try_build_heat_pump_heater_config(
        "ASHP Heater",
        &enabled,
        &DuctDseParams::default(),
        false,
    )
    .expect("boolean true builds");
    let config: HeatPumpHeaterConfig = config.typed().expect("typed heater");
    assert!(config.defrost.defrost_discrete_cycle);

    for invalid in [
        json!("not-an-array"),
        json!({}),
        json!(null),
        json!([0.1, 0.2]),
        json!([0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7]),
        json!([0.1, 0.2, 0.3, 0.4, 0.5, "0.6"]),
    ] {
        let mut bad = params.clone();
        bad.insert("defrost_eir_coeffs".to_string(), invalid.clone());
        let err = try_build_heat_pump_heater_config(
            "ASHP Heater",
            &bad,
            &DuctDseParams::default(),
            false,
        )
        .expect_err("invalid defrost_eir_coeffs must fail closed");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "defrost_eir_coeffs",
                    system_kind: "heat pump",
                    ref system_id,
                    ..
                } if system_id == "ASHP Heater"
            ),
            "invalid defrost_eir_coeffs {invalid}: got {err:?}"
        );
    }

    for invalid in [json!("false"), json!(1), json!(null), json!([])] {
        let mut bad = params.clone();
        bad.insert("defrost_discrete_cycle".to_string(), invalid.clone());
        let err = try_build_heat_pump_heater_config(
            "ASHP Heater",
            &bad,
            &DuctDseParams::default(),
            false,
        )
        .expect_err("invalid defrost_discrete_cycle must fail closed");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "defrost_discrete_cycle",
                    system_kind: "heat pump",
                    ref system_id,
                    ..
                } if system_id == "ASHP Heater"
            ),
            "invalid defrost_discrete_cycle {invalid}: got {err:?}"
        );
    }
}
