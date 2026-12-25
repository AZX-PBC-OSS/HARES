//! Water-heater state continuity through the spec, trait, and dwelling entrances.

use chrono::{Duration, TimeZone};
use hares_core::Dwelling;
use hares_equipment::water_heater::gas::GasWH;
use hares_equipment::water_heater::heat_pump_wh::HeatPumpWH;
use hares_equipment::water_heater::resistance::ResistanceWH;
use hares_equipment::{Equipment, StateTransferPolicy};
use hares_input::hpxml::building::{ZoneType, parse_building};
use hares_types::{
    DayFilter, DistributionKind, EndUse, HaresError, ScheduleSourceConfig, TimeWindow, ZoneId,
    telemetry_keys as tk,
};
use serde_json::{Value, json};

use crate::common;
use crate::denver_offset;
use crate::helpers::equipment_by_name;
use crate::live_equipment_fixture::{base_config_with, base_fixture, project_root, typed_data_mut};

/// Build a direct water-heater trait object for the generic replacement
/// entrance, applying typed JSON overrides and an optional draw schedule
/// source before `init`.
fn direct_water_heater(
    class: &str,
    name: &str,
    overrides: &[(&str, Value)],
    draw_source: Option<ScheduleSourceConfig>,
    env: &hares_types::EnvironmentState,
) -> Box<dyn Equipment> {
    let spec = common::sample_equipment_spec(class, name, json!({}));
    let mut config = spec
        .typed_config
        .expect("the water-heater sample carries a typed config");
    for (key, value) in overrides {
        typed_data_mut(&mut config).insert((*key).to_string(), value.clone());
    }
    if let Some(source) = draw_source {
        typed_data_mut(&mut config).insert(
            "draw_flow_rate_source".to_string(),
            serde_json::to_value(source).expect("the draw source serializes"),
        );
    }
    let mut equipment: Box<dyn Equipment> = match class {
        "Electric Resistance Water Heater" => Box::new(ResistanceWH::new(config.clone())),
        "Gas Water Heater" => Box::new(GasWH::new(config.clone())),
        "Heat Pump Water Heater" => Box::new(HeatPumpWH::new(config.clone())),
        other => panic!("unsupported direct water-heater class {other}"),
    };
    equipment
        .init(&config, env)
        .unwrap_or_else(|err| panic!("{class} '{name}' init failed: {err}"));
    equipment
}

fn constant_draw_source() -> ScheduleSourceConfig {
    ScheduleSourceConfig::DailyProfile {
        weekday: [0.02; 24],
        weekend: [0.02; 24],
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    }
}

fn noisy_draw_source() -> ScheduleSourceConfig {
    ScheduleSourceConfig::TimeWindows {
        windows: vec![TimeWindow::with_noise(
            DayFilter::Any,
            0,
            1440,
            0.02,
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 0.5,
            },
            Some(0.0),
            None,
        )],
        default: Some(0.02),
        seed: Some([7u8; 32]),
    }
}

#[test]
fn water_heater_preserve_transfers_mean_temperature_across_node_counts_and_types() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Continuity WH");
    for (key, value) in [
        ("tank_nodes", json!(6)),
        ("initial_tank_temp_c", json!(58.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    dwelling
        .add_equipment_spec(donor)
        .expect("donor water heater joins");
    dwelling.step().expect("pre-replacement step 1");
    dwelling.step().expect("pre-replacement step 2");
    let donor_mean = equipment_by_name(&dwelling, "Continuity WH")
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("donor reports tank average temperature");

    let mut replacement = common::live_matrix_spec("Heat Pump Water Heater", "Continuity WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    let old = dwelling
        .replace_equipment_spec_with_options(
            "Continuity WH",
            replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("preserve replacement succeeds");
    assert_eq!(old.descriptor().name, "Continuity WH");

    let replaced = equipment_by_name(&dwelling, "Continuity WH");
    assert_eq!(
        replaced.descriptor().equipment_type.as_ref(),
        "Heat Pump Water Heater"
    );
    for node in 0..2 {
        let temperature = replaced
            .telemetry()
            .get(&tk::tank_node_key(node))
            .unwrap_or_else(|| panic!("replacement reports tank node {node}"));
        assert!(
            (temperature - donor_mean).abs() <= 1e-12,
            "replacement node {node} must be initialized to the donor mean: {temperature} vs {donor_mean}"
        );
    }
    assert!(
        (replaced
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("replacement reports tank average temperature")
            - donor_mean)
            .abs()
            <= 1e-12
    );

    dwelling.step().expect("post-replacement step");
    let replaced = equipment_by_name(&dwelling, "Continuity WH");
    let compressor_w = replaced
        .telemetry()
        .get(tk::COMPRESSOR_POWER_W)
        .unwrap_or(0.0);
    let backup_w = replaced
        .telemetry()
        .get(tk::BACKUP_ELEMENT_POWER_W)
        .unwrap_or(0.0);
    assert_eq!(compressor_w, 0.0, "no cold-start compressor recovery spike");
    assert_eq!(backup_w, 0.0, "no cold-start backup recovery spike");
    let tank_after = replaced
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("replacement reports tank average temperature");
    assert!(
        tank_after <= donor_mean,
        "a preserved hot tank must not jump hotter; got {tank_after} from {donor_mean}"
    );
}

#[test]
fn water_heater_preserve_warns_and_holds_heating_off_above_replacement_high_limit() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Hot WH");
    for (key, value) in [
        ("tank_nodes", json!(3)),
        ("initial_tank_temp_c", json!(70.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    dwelling.add_equipment_spec(donor).expect("hot donor joins");

    let mut replacement = common::live_matrix_spec("Electric Resistance Water Heater", "Hot WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(50.0)),
        ("max_tank_temp_c", json!(60.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    dwelling.take_warnings();
    dwelling
        .replace_equipment_spec_with_options("Hot WH", replacement, StateTransferPolicy::Preserve)
        .expect("preserve replacement succeeds");

    let warnings = dwelling.take_warnings();
    assert!(
        warnings.iter().any(|warning| {
            let text = warning.to_string();
            text.contains("Hot WH") && text.contains("high limit")
        }),
        "the over-limit replacement emits a structured warning naming the unit and limit: {warnings:?}"
    );
    let replaced = equipment_by_name(&dwelling, "Hot WH");
    for node in 0..2 {
        assert_eq!(
            replaced
                .telemetry()
                .get(&tk::tank_node_key(node))
                .expect("replacement node temperature")
                .to_bits(),
            70.0_f64.to_bits(),
            "node {node} stays verbatim above the high limit, never clamped"
        );
    }

    dwelling.step().expect("post-replacement step");
    let replaced = equipment_by_name(&dwelling, "Hot WH");
    assert_eq!(
        replaced
            .telemetry()
            .get(tk::ELECTRIC_POWER_W)
            .unwrap_or(0.0),
        0.0,
        "the replacement high-limit cutout holds heating off"
    );
    let tank_after = replaced
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("replacement reports tank average temperature");
    assert!(
        tank_after > 60.0,
        "the stored thermal energy stays unclamped above the 60 C limit; got {tank_after}"
    );
}

#[test]
fn rejected_preserve_water_heater_invalid_temperature_leaves_dwelling_unchanged() {
    for bad_temp in [-1.0, 100.0] {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Bad WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(bad_temp)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(300.0)),
        ] {
            donor.typed_overrides.insert(key.into(), value);
        }
        dwelling.add_equipment_spec(donor).expect("donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let resolved = dwelling.resolved_model().clone();

        let mut replacement =
            common::live_matrix_spec("Electric Resistance Water Heater", "Bad WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(20.0)),
            ("setpoint_c", json!(50.0)),
            ("max_tank_temp_c", json!(80.0)),
        ] {
            replacement.typed_overrides.insert(key.into(), value);
        }
        let err = match dwelling.replace_equipment_spec_with_options(
            "Bad WH",
            replacement,
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("mean tank temperature {bad_temp} C must be rejected"),
            Err(err) => err,
        };
        assert!(
            matches!(err, HaresError::RejectedEquipment { .. })
                && err.to_string().contains("mean tank temperature"),
            "rejection names the invalid continuity temperature: {err}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint,
            "rejected preserve at {bad_temp} C leaves the dwelling bitwise unchanged"
        );
        assert_eq!(dwelling.resolved_model(), &resolved);
        assert_eq!(
            equipment_by_name(&dwelling, "Bad WH")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Resistance Water Heater"
        );
    }
}

#[test]
fn water_heater_preserve_rejects_unsupported_and_cross_domain_targets_atomically() {
    // Unsupported donor: a tankless heater has no stored tank state.
    {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        dwelling
            .add_equipment_spec(common::live_matrix_spec(
                "Tankless Water Heater",
                "Tankless Target",
            ))
            .expect("tankless donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let err = match dwelling.replace_equipment_spec_with_options(
            "Tankless Target",
            common::live_matrix_spec("Electric Resistance Water Heater", "Tankless Target"),
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("preserve from a tankless donor must fail closed"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("does not support state continuity"),
            "unsupported donor rejection names the contract: {err}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint
        );
        assert_eq!(
            equipment_by_name(&dwelling, "Tankless Target")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Tankless Water Heater"
        );
    }

    // Cross-domain target: water-heater state cannot apply to an HVAC unit.
    {
        let config = base_config_with(&base_fixture(), Duration::hours(1), None);
        let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Cross WH");
        donor
            .typed_overrides
            .insert("initial_tank_temp_c".into(), json!(55.0));
        dwelling.add_equipment_spec(donor).expect("donor joins");
        let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
        let err = match dwelling.replace_equipment_spec_with_options(
            "Cross WH",
            common::live_matrix_spec("Gas Furnace", "Cross WH"),
            StateTransferPolicy::Preserve,
        ) {
            Ok(_) => panic!("a water-heater state must not apply to a furnace"),
            Err(err) => err,
        };
        let text = err.to_string();
        assert!(
            text.contains("water heater") && text.contains("does not support"),
            "cross-domain rejection names the mismatched state domain: {text}"
        );
        assert_eq!(
            dwelling.save_checkpoint().expect("checkpoint after"),
            checkpoint
        );
        assert_eq!(
            equipment_by_name(&dwelling, "Cross WH")
                .descriptor()
                .equipment_type
                .as_ref(),
            "Resistance Water Heater"
        );
    }
}

#[test]
fn water_heater_preserve_continues_draw_schedule_cursor_through_trait_entrance() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut preserved = Dwelling::from_config(config.clone()).expect("preserved dwelling");
    let mut continuous = Dwelling::from_config(config).expect("continuous dwelling");
    let donor_env = preserved.latest_env().clone();
    let overrides = |temperature_c: f64| {
        vec![
            ("tank_nodes", json!(4)),
            ("initial_tank_temp_c", json!(temperature_c)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ]
    };
    for dwelling in [&mut preserved, &mut continuous] {
        let cost = overrides(60.0);
        let refs: Vec<(&str, Value)> = cost
            .iter()
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        let donor = direct_water_heater(
            "Gas Water Heater",
            "Schedule WH",
            &refs,
            Some(noisy_draw_source()),
            &donor_env,
        );
        dwelling
            .add_equipment(donor)
            .expect("trait water heater joins");
        for _ in 0..3 {
            dwelling.step().expect("advance donor schedule cursor");
        }
    }
    let donor_mean = equipment_by_name(&preserved, "Schedule WH")
        .telemetry()
        .get(tk::TANK_AVG_TEMP_C)
        .expect("donor reports tank average temperature");

    let replacement_env = preserved.latest_env().clone();
    let refs: Vec<(&str, Value)> = overrides(20.0);
    let replacement = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &refs,
        Some(noisy_draw_source()),
        &replacement_env,
    );
    preserved
        .replace_equipment_with_options("Schedule WH", replacement, StateTransferPolicy::Preserve)
        .expect("preserve replacement through trait entrance");
    let replaced = equipment_by_name(&preserved, "Schedule WH");
    for node in 0..2 {
        let temperature = replaced
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("replacement node temperature");
        assert!(
            (temperature - donor_mean).abs() <= 1e-12,
            "replacement node {node} carries the donor mean: {temperature} vs {donor_mean}"
        );
    }

    preserved.step().expect("preserved heater steps");
    continuous.step().expect("continuous donor steps");
    let preserved_draw = equipment_by_name(&preserved, "Schedule WH")
        .telemetry()
        .get(tk::DRAW_FLOW_RATE_KG_S)
        .expect("preserved replacement draw flow");
    let continuous_draw = equipment_by_name(&continuous, "Schedule WH")
        .telemetry()
        .get(tk::DRAW_FLOW_RATE_KG_S)
        .expect("continuous donor draw flow");
    assert_eq!(
        preserved_draw.to_bits(),
        continuous_draw.to_bits(),
        "the replacement continues the donor's draw schedule cursor exactly"
    );

    // The default replacement policy stays Fresh: a same-shaped replacement
    // starts from its configured cold initial temperature, not the donor's.
    let fresh_env = preserved.latest_env().clone();
    let refs: Vec<(&str, Value)> = overrides(20.0);
    let fresh = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &refs,
        Some(noisy_draw_source()),
        &fresh_env,
    );
    preserved
        .replace_equipment("Schedule WH", fresh)
        .expect("default Fresh replacement succeeds");
    let fresh_replacement = equipment_by_name(&preserved, "Schedule WH");
    for node in 0..2 {
        let temperature = fresh_replacement
            .telemetry()
            .get(&tk::tank_node_key(node))
            .expect("fresh replacement node temperature");
        assert!(
            (temperature - 20.0).abs() <= 1e-9,
            "default Fresh replacement node {node} starts configured cold, got {temperature}"
        );
    }
}

#[test]
fn water_heater_preserve_rejects_stateless_donor_for_stateful_replacement_schedule() {
    let config = base_config_with(&base_fixture(), Duration::hours(2), None);
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let donor_env = dwelling.latest_env().clone();
    let donor_overrides = [
        ("initial_tank_temp_c", json!(60.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ];
    let donor = direct_water_heater(
        "Gas Water Heater",
        "Schedule WH",
        &donor_overrides,
        Some(constant_draw_source()),
        &donor_env,
    );
    dwelling
        .add_equipment(donor)
        .expect("stateless-schedule donor joins");
    dwelling.step().expect("donor steps before replacement");
    let before = dwelling.save_checkpoint().expect("checkpoint before");
    let replacement_overrides = [
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ];
    let replacement = direct_water_heater(
        "Heat Pump Water Heater",
        "Schedule WH",
        &replacement_overrides,
        Some(noisy_draw_source()),
        &dwelling.latest_env().clone(),
    );

    let err = match dwelling.replace_equipment_with_options(
        "Schedule WH",
        replacement,
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!(
            "a stateless donor must not silently reset a stateful replacement's draw schedule"
        ),
        Err(err) => err,
    };

    assert!(
        err.to_string().contains("stateless") && err.to_string().contains("stateful"),
        "the rejection names the schedule-state mismatch: {err}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        before,
        "the incompatible replacement leaves the dwelling unchanged"
    );
}

#[test]
fn water_heater_fresh_option_matches_legacy_replacement() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut legacy = Dwelling::from_config(config.clone()).expect("legacy dwelling builds");
    let mut explicit = Dwelling::from_config(config).expect("explicit Fresh dwelling builds");
    for dwelling in [&mut legacy, &mut explicit] {
        let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Fresh WH");
        for (key, value) in [
            ("initial_tank_temp_c", json!(65.0)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ] {
            donor.typed_overrides.insert(key.into(), value);
        }
        dwelling.add_equipment_spec(donor).expect("donor joins");
        dwelling.step().expect("donor steps before replacement");
    }
    let replacement = || {
        let mut spec = common::live_matrix_spec("Gas Water Heater", "Fresh WH");
        for (key, value) in [
            ("tank_nodes", json!(2)),
            ("initial_tank_temp_c", json!(20.0)),
            ("setpoint_c", json!(45.0)),
            ("max_tank_temp_c", json!(90.0)),
        ] {
            spec.typed_overrides.insert(key.into(), value);
        }
        spec
    };

    legacy
        .replace_equipment_spec("Fresh WH", replacement())
        .expect("legacy Fresh replacement succeeds");
    explicit
        .replace_equipment_spec_with_options("Fresh WH", replacement(), StateTransferPolicy::Fresh)
        .expect("explicit Fresh replacement succeeds");

    assert_eq!(
        explicit
            .save_checkpoint()
            .expect("explicit Fresh checkpoint"),
        legacy.save_checkpoint().expect("legacy Fresh checkpoint"),
        "explicit Fresh is identical to the legacy replacement"
    );
    assert_eq!(explicit.resolved_model(), legacy.resolved_model());
    assert_eq!(explicit.take_warnings(), legacy.take_warnings());
    legacy.step().expect("legacy replacement steps");
    explicit.step().expect("explicit Fresh replacement steps");
    assert_eq!(
        explicit
            .save_checkpoint()
            .expect("explicit Fresh step checkpoint"),
        legacy
            .save_checkpoint()
            .expect("legacy Fresh step checkpoint"),
        "the replacements remain identical after stepping"
    );
}

#[test]
fn water_heater_preserve_survives_detached_roster_handoff() {
    let config = base_config_with(&base_fixture(), Duration::hours(1), None);
    let mut donor_home = Dwelling::from_config(config.clone()).expect("donor dwelling builds");
    let mut donor = common::live_matrix_spec("Electric Resistance Water Heater", "Handoff WH");
    for (key, value) in [
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(65.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        donor.typed_overrides.insert(key.into(), value);
    }
    donor_home
        .add_equipment_spec(donor)
        .expect("donor joins its first dwelling");
    let detached = donor_home
        .remove_equipment("Handoff WH")
        .expect("donor leaves with its schedule attachment");

    let mut receiver = Dwelling::from_config(config).expect("receiving dwelling builds");
    receiver
        .add_equipment(detached)
        .expect("detached donor joins the receiver");
    let mut replacement = common::live_matrix_spec("Heat Pump Water Heater", "Handoff WH");
    for (key, value) in [
        ("tank_nodes", json!(3)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(45.0)),
        ("max_tank_temp_c", json!(90.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }

    receiver
        .replace_equipment_spec_with_options(
            "Handoff WH",
            replacement,
            StateTransferPolicy::Preserve,
        )
        .expect("the detached donor still supports continuity");

    let replacement = equipment_by_name(&receiver, "Handoff WH");
    for node in 0..3 {
        assert_eq!(
            replacement
                .telemetry()
                .get(&tk::tank_node_key(node))
                .expect("replacement node temperature")
                .to_bits(),
            65.0_f64.to_bits(),
            "detached roster handoff preserves node {node}"
        );
    }
}

#[test]
fn garage_sited_heat_pump_water_heater_preserve_keeps_host_zone_evaporator_coupling() {
    let garage_fixture =
        project_root().join("tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml");
    let xml = std::fs::read_to_string(&garage_fixture).expect("garage HPXML reads");
    let building = parse_building(&xml).expect("garage HPXML parses");
    let garage_idx = building
        .zones
        .iter()
        .position(|zone| zone.zone_type == ZoneType::Garage)
        .expect("the fixture models a garage zone");
    let garage = ZoneId(u16::try_from(garage_idx + 1).expect("zone index fits u16"));

    let mut config = base_config_with(&garage_fixture, Duration::hours(1), None);
    config.schedule = None;
    config.settings.sim_config.start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2024, 7, 15, 12, 0, 0)
        .single()
        .expect("valid July start");
    let mut dwelling = Dwelling::from_config(config).expect("garage dwelling builds");
    let target = dwelling
        .equipment()
        .iter()
        .find(|eq| {
            eq.descriptor().end_use == EndUse::WATER_HEATING && eq.descriptor().zone == Some(garage)
        })
        .expect("the fixture's water heater is garage-sited")
        .descriptor()
        .name
        .clone();

    let mut replacement =
        common::sample_equipment_spec("Heat Pump Water Heater", &target, json!({}));
    for (key, value) in [
        ("zone_id", json!(garage.0)),
        ("tank_nodes", json!(2)),
        ("initial_tank_temp_c", json!(20.0)),
        ("setpoint_c", json!(70.0)),
        ("max_tank_temp_c", json!(90.0)),
        ("min_ambient_temp_c", json!(0.0)),
        ("max_ambient_temp_c", json!(60.0)),
        ("backup_enable_offset_c", json!(50.0)),
        ("avg_water_draw_l_per_day", json!(150.0)),
    ] {
        replacement.typed_overrides.insert(key.into(), value);
    }
    dwelling
        .replace_equipment_spec_with_options(&target, replacement, StateTransferPolicy::Preserve)
        .expect("preserve garage HPWH replacement succeeds");

    let replaced = equipment_by_name(&dwelling, &target);
    assert_eq!(replaced.descriptor().zone, Some(garage));
    assert!(
        replaced.ports().iter().any(|port| {
            port.port_type == hares_types::PortType::Thermal && port.zone == Some(garage)
        }),
        "the garage-sited HPWH keeps its garage thermal port after preserve replacement"
    );

    dwelling.step().expect("garage HPWH steps");
    let replaced = equipment_by_name(&dwelling, &target);
    let extraction_w = replaced
        .telemetry()
        .get(tk::ZONE_HEAT_EXTRACTION_W)
        .expect("HPWH reports evaporator zone heat extraction");
    assert!(
        extraction_w > 0.0,
        "the preserved garage HPWH draws evaporator heat from its host zone, got {extraction_w} W"
    );
}
