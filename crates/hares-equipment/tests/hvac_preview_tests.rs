//! Step 1c pure call preview, exact ideal-capacity delivery predicates, and
//! staging/defrost/lockout/load-shed agreement tests for indoor HVAC equipment.

mod common;

use std::time::Duration;

use chrono::Duration as ChronoDuration;
use common::hvac::{
    electric_furnace_config, env_with_timestep, env_with_zone_temp, ideal_hvac_config,
    ports_for_zone1,
};
use hares_equipment::hvac::heating_config::IdealCapacityModeConfig;
use hares_equipment::{
    CentralAirConditionerConfig, DuctConfig, ElectricFurnaceConfig, Equipment, EquipmentConfig,
    EquipmentRegistry, HeatPumpCommonConfig, HeatPumpHeaterConfig, HvacSetpointConfig,
    IdealHvacConfig, RejectUnknownKeys,
};
use hares_types::{
    ControlSignal, DRLevel, EnvironmentState, HumidityAccumulator, OperatingMode, PortSlots,
    ScheduleSourceConfig, ThermalAccumulator, ZoneId, telemetry_keys as tk,
};

// ---------------------------------------------------------------------------
// Step 1c pure call preview and exact ideal-capacity delivery predicates
// ---------------------------------------------------------------------------

fn air_conditioner_preview_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig::default(),
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap()
}

fn ashp_heater_preview_config(name: &str) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            crankcase_heater_w: Some(0.0),
            ..Default::default()
        },
    )
    .unwrap()
}

fn ashp_reverse_cycle_defrost_config(fan_power_w: f64) -> EquipmentConfig {
    let base = ashp_heater_preview_config("ashp_defrost_delivery");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.speed_control_mode =
        Some(hares_equipment::hvac::SpeedControlMode::VariableSpeedIdeal);
    typed.common.fan_power_w = Some(fan_power_w);
    typed.common.number_of_speeds = 4;
    typed.common.stage_heating_capacities_w = Some(vec![2_500.0, 5_000.0, 7_500.0, 10_000.0]);
    typed.common.stage_heating_eirs = Some(vec![0.35; 4]);
    EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
}

fn ashp_heater_lockout_config(
    name: &str,
    backup_capacity_w: f64,
    hp_lockout_temp_c: f64,
    fan_power_w: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        name.to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(backup_capacity_w),
                fan_power_w: Some(fan_power_w),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(hp_lockout_temp_c),
            crankcase_heater_w: Some(0.0),
            ..Default::default()
        },
    )
    .unwrap()
}

/// Build and initialize an ASHP heater in a fresh registry for the given
/// config and environment.
fn initialized_ashp_heater(cfg: &EquipmentConfig, env: &EnvironmentState) -> Box<dyn Equipment> {
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(cfg, env).unwrap();
    eq
}

/// Drive a unit to its first accumulating-to-defrosting transition through the
/// real control and step entry points, leaving it at the start of that event.
fn enter_discrete_defrost(eq: &mut dyn Equipment, env: &mut EnvironmentState, request_w: f64) {
    for _ in 0..200 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        eq.update_control(env);
        let before = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
        let mut ports = ports_for_zone1();
        eq.step(env, Duration::from_secs(60), &mut ports).unwrap();
        let after = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
        if !before && after {
            return;
        }
        env.current_time += ChronoDuration::seconds(60);
    }
    panic!("the fixture must enter a discrete defrost event");
}

/// The pure Step 1c preview returns exactly the call the committing pass lands
/// on: a heating call below the setpoint, no call above it, a suppressed call
/// under a demand-response offset, and a forced `Off`. It must not mutate the
/// unit's checkpointed state.
#[test]
fn simple_heating_preview_matches_the_committing_pass() {
    let cfg = electric_furnace_config("ef_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);

    // The preview is pure: the checkpointed state is bitwise unchanged.
    let before = eq.save_state().unwrap();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert_eq!(
        eq.save_state().unwrap(),
        before,
        "preview_hvac_call must not mutate any checkpointed state"
    );

    // Above the setpoint the committing pass releases and the preview agrees.
    let warm = env_with_timestep(25.0, 300);
    eq.prepare_control(&warm);
    assert!(!eq.preview_hvac_call(&warm));
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);

    // A Moderate demand-response offset lowers the heating tier below the
    // zone temperature, suppressing the call in both passes.
    let cool_dr = env_with_timestep(18.5, 300);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&cool_dr);
    assert!(!eq.preview_hvac_call(&cool_dr));
    assert_eq!(eq.update_control(&cool_dr), OperatingMode::Off);

    // A forced Off suppresses the call in both passes.
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
}

/// At 60 s a standalone simple-heating call has no solver request, yet its
/// preview and committed step both evaluate full duty until the thermostat
/// releases.
#[test]
fn simple_heating_standalone_preview_at_fine_timestep_uses_full_duty() {
    let cfg = electric_furnace_config("ef_preview_60");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 60);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "a standalone heating call must preview at 60 s"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap().to_bits(),
        1.0_f64.to_bits(),
        "standalone 60 s heating must run full duty"
    );
    assert_eq!(
        eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap().to_bits(),
        10_000.0_f64.to_bits(),
        "full-duty 60 s heating must deliver the rated capacity"
    );

    let warm = env_with_timestep(25.0, 60);
    eq.prepare_control(&warm);
    assert!(
        !eq.preview_hvac_call(&warm),
        "a released standalone call must not preview"
    );
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);
    ports.zero();
    eq.step(&warm, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(eq.telemetry().get(tk::THERMAL_OUTPUT_W), Some(0.0));
}

/// Forced heating keeps its priority over DR, but the conditioned-zone safety
/// cutoff still wins. Preview, prepared delivery, commit, and a late ideal solve
/// must all follow that same control decision.
#[test]
fn simple_heating_forced_call_respects_dr_priority_and_safety_cutoff() {
    for (case, zone_temp_c, dr_level, expected_call) in [
        ("grid emergency", 18.0, Some(DRLevel::GridEmergency), true),
        ("safety cutoff", 40.0, None, false),
    ] {
        let cfg = electric_furnace_config("ef_forced_priority");
        let mut eq = EquipmentRegistry::new()
            .create("Electric Furnace", cfg.clone())
            .unwrap();
        let env = env_with_timestep(zone_temp_c, 300);
        eq.init(&cfg, &env).unwrap();
        if let Some(level) = dr_level {
            eq.apply_control(&ControlSignal::DemandResponse {
                level,
                duration_s: None,
            })
            .unwrap();
        }
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();

        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        let committed = eq.update_control(&env);
        let expected_mode = if expected_call {
            OperatingMode::Heating
        } else {
            OperatingMode::Off
        };
        assert_eq!(
            (preview, has_delivery, committed),
            (expected_call, expected_call, expected_mode),
            "forced heating must use the same priority in every control read for {case}"
        );

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected_call,
            "the late solve must follow the forced heating commit for {case}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A demand-response offset that suppresses the committing heating call also
/// suppresses ideal delivery, and a late solve cannot re-arm the unit.
#[test]
fn simple_heating_dr_suppression_blocks_late_ideal_delivery() {
    let cfg = electric_furnace_config("ef_dr_delivery");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.5, 300);
    eq.init(&cfg, &env).unwrap();
    let warm = env_with_timestep(25.0, 300);
    eq.prepare_control(&warm);
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);

    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    let (_, target_c) = eq.ideal_target().unwrap();
    assert!(
        !eq.ideal_capacity_has_delivery(&env, target_c, 5_000.0),
        "a positive solve for the unshifted target must not defeat DR suppression"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a DR-suppressed unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A direct caller can apply controls without a separate preparation pass.
/// The committing refresh must suppress a prematurely sized request when DR
/// releases the thermostat, without carrying that suppression into DR Normal.
#[test]
fn simple_heating_requests_before_control_refresh_follow_current_dr_state() {
    let cfg = electric_furnace_config("ef_dr_before_control_refresh");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.5, 60);
    eq.init(&cfg, &env).unwrap();
    let warm = env_with_timestep(25.0, 60);
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        ports.thermal[0].sensible_gain_w, 0.0,
        "DR suppression must clear a request sized before the committing control refresh"
    );
    let (_, target_c) = eq.ideal_target().unwrap();
    assert!(
        !eq.ideal_capacity_has_delivery(&env, target_c, 5_000.0),
        "the delivery predicate must retain the current DR suppression after the step"
    );

    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Normal,
        duration_s: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);
    ports.zero();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        ports.thermal[0].sensible_gain_w, 5_000.0,
        "DR release must not retain the preceding step's forced-off state"
    );

    assert_eq!(eq.update_control(&warm), OperatingMode::Off);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::Normal,
        duration_s: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);
    ports.zero();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        ports.thermal[0].sensible_gain_w, 5_000.0,
        "DR release after preparation must not retain the pre-dispatch forced-off state"
    );
}

/// With no demand-response offset, the preview uses an actor's explicit
/// runtime setpoint just as the committing pass does.
#[test]
fn simple_heating_preview_uses_runtime_setpoint_without_dr_offset() {
    let cfg = electric_furnace_config("ef_runtime_setpoint_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(22.0, 300);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(25.0),
        cooling_setpoint_c: Some(27.0),
        deadband_c: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the raised runtime heating setpoint must produce a preview call"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Heating);
}

/// The delivery predicate tracks the heating sign, the 1 W floor, and a forced
/// `Off` an actor applied.
#[test]
fn simple_heating_delivery_predicate_tracks_sign_and_forced_off() {
    let cfg = electric_furnace_config("ef_delivery");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);

    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// Ideal delivery follows the heat actually routed to the conditioned zone,
/// not merely the coil's solved capacity. A zero duct efficiency sends no
/// heating or cooling to the served zone, so the interlock predicate must
/// agree with the zero served-zone port: each unit inverts its ideal request
/// fail-closed, holds off, and generates no output in either zone.
#[test]
fn ideal_delivery_predicates_respect_conditioned_zone_routing() {
    let furnace = {
        let base = electric_furnace_config("ef_no_conditioned_delivery");
        let mut typed = base.typed::<ElectricFurnaceConfig>().unwrap().clone();
        typed.ducts.dse_heat = Some(0.0);
        typed.ducts.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "Electric Furnace".to_string(), typed)
            .unwrap()
    };
    let heat_pump = {
        let base = ashp_heater_preview_config("ashp_no_conditioned_delivery");
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.duct.dse_heat = Some(0.0);
        typed.common.duct.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
    };
    let air_conditioner = {
        let base = air_conditioner_preview_config("ac_no_conditioned_delivery");
        let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
        typed.duct.dse_cool = Some(0.0);
        typed.duct.duct_zone_id = Some(2);
        EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
            .unwrap()
    };

    let mut failures = Vec::new();
    for (kind, cfg, mut env, target_c, solved_capacity_w, expected_mode) in [
        (
            "Electric Furnace",
            furnace,
            env_with_timestep(18.0, 300),
            21.0,
            5_000.0,
            OperatingMode::Heating,
        ),
        (
            "ASHP Heater",
            heat_pump,
            env_with_timestep(18.0, 300),
            21.0,
            5_000.0,
            OperatingMode::HeatingHP,
        ),
        (
            "Air Conditioner",
            air_conditioner,
            env_with_timestep(30.0, 300),
            26.0,
            -5_000.0,
            OperatingMode::Cooling,
        ),
    ] {
        env.weather.outdoor_temp_c = if kind == "Air Conditioner" {
            35.0
        } else {
            -5.0
        };
        let mut eq = EquipmentRegistry::new().create(kind, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert_eq!(eq.update_control(&env), expected_mode, "{kind}");
        let preview = eq.preview_hvac_call(&env);
        let predicted = eq.ideal_capacity_has_delivery(&env, target_c, solved_capacity_w);

        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: solved_capacity_w,
            degraded: false,
        })
        .unwrap();
        let mut ports = PortSlots {
            thermal: vec![
                ThermalAccumulator::new(ZoneId(1)),
                ThermalAccumulator::new(ZoneId(2)),
            ],
            humidity: vec![
                HumidityAccumulator::new(ZoneId(1)),
                HumidityAccumulator::new(ZoneId(2)),
            ],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let delivered_w = ports.thermal[0].sensible_gain_w;
        let duct_zone_w = ports.thermal[1].sensible_gain_w;
        if preview || predicted || delivered_w.abs() > 1.0 {
            failures.push(format!(
                "{kind}: preview={preview}, predicate={predicted}, \
                 conditioned-zone delivery={delivered_w} W, duct-zone delivery={duct_zone_w} W"
            ));
        }
        // A zero-DSE unit fails closed: it generates no output in either
        // zone rather than dropping a still-calling unit's output in the duct.
        if duct_zone_w.abs() > 1.0 {
            failures.push(format!(
                "{kind}: a fail-closed zero-DSE unit must generate no output, \
                 got {duct_zone_w} W in the duct zone"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "zero conditioned-zone delivery must not claim an HVAC delivery: {failures:?}"
    );
}

/// A late `IdealCapacity` arriving after an actor forced the unit `Off` must
/// not re-arm its duty cycle: the step delivers nothing.
#[test]
fn simple_heating_forced_off_cannot_be_rearmed_by_a_late_ideal_capacity() {
    let cfg = electric_furnace_config("ef_guard");
    let mut eq = EquipmentRegistry::new()
        .create("Electric Furnace", cfg.clone())
        .unwrap();
    let env = env_with_timestep(18.0, 300);
    eq.init(&cfg, &env).unwrap();

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a forced-off unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The heat-pump heater's preview matches the committing pass, its delivery
/// predicate tracks the heating sign, and a forced `Off` suppresses both.
#[test]
fn heat_pump_preview_and_delivery_match_the_committing_pass() {
    let cfg = ashp_heater_preview_config("ashp_preview");
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(
        preview,
        !matches!(mode, OperatingMode::Off | OperatingMode::Standby),
        "preview {preview} must match the committing mode {mode:?}"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));

    // A GridEmergency shed zeroes the load fraction and suppresses both.
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// At a 60 s timestep the heat-pump heater shares the unified solver-request
/// contract: a positive heating request previews and delivers, while zero and
/// wrong-sign requests fail closed with no delivered heat or runtime.
#[test]
fn heat_pump_fine_timestep_solver_request_preview_and_commit() {
    let base = ashp_heater_preview_config("ashp_fine_request");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = 8.0;
    let registry = EquipmentRegistry::new();

    // Positive heating request at 60 s: preview, predicate, and step agree.
    let mut eq = registry.create("ASHP Heater", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        (ports.thermal[0].sensible_gain_w - 5_000.0).abs() < 1e-6,
        "60 s heating delivery must close on the 5000 W request, got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );

    // Zero and wrong-sign requests fail closed at 60 s.
    for (label, request_w) in [("zero", 0.0), ("wrong sign", -3_000.0)] {
        let mut closed = registry.create("ASHP Heater", cfg.clone()).unwrap();
        closed.init(&cfg, &env).unwrap();
        closed.prepare_control(&env);
        assert!(closed.preview_hvac_call(&env));
        closed
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
        assert!(
            !closed.preview_hvac_call(&env),
            "{label}: an arrived request that authorizes no heat must not preview delivery"
        );
        assert!(!closed.ideal_capacity_has_delivery(&env, 21.0, request_w));
        assert_eq!(closed.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = ports_for_zone1();
        closed
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1e-9
                && ports.thermal[0].latent_gain_w.abs() < 1e-9,
            "{label} request must deliver no heat, got sensible={} latent={}",
            ports.thermal[0].sensible_gain_w,
            ports.thermal[0].latent_gain_w
        );
        assert_eq!(
            closed.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "{label} request must not accumulate compressor runtime"
        );
    }
}

/// A positive solver request engages heating from inside the thermostat
/// deadband, and the pure preview sees the same call as the committing step.
#[test]
fn heat_pump_positive_request_engages_preview_from_deadband() {
    let base = ashp_heater_preview_config("ashp_deadband_request");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(19.5, 60);
    env.weather.outdoor_temp_c = 8.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        !eq.preview_hvac_call(&env),
        "a deadband unit without a solver request must not preview a call"
    );
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    assert!(
        eq.preview_hvac_call(&env),
        "a positive request below the heating setpoint must preview delivery from the deadband"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 20.0, 5_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        (ports.thermal[0].sensible_gain_w - 5_000.0).abs() < 1e-6,
        "the committed request must deliver 5000 W, got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The legacy external NonHvacZoneInput signal is accepted as a documented
/// no-op by built-in heat-pump heating: an identical unit with the signal must
/// step bit-for-bit alike.
#[test]
fn heat_pump_ignores_legacy_non_hvac_zone_input() {
    let base = ashp_heater_preview_config("ashp_non_hvac_noop");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = 8.0;
    let registry = EquipmentRegistry::new();
    let run = |with_non_hvac: bool| {
        let mut unit = registry.create("ASHP Heater", cfg.clone()).unwrap();
        unit.init(&cfg, &env).unwrap();
        if with_non_hvac {
            unit.apply_control(&ControlSignal::NonHvacZoneInput {
                zone: ZoneId(1),
                watts: 50_000.0,
            })
            .unwrap();
        }
        unit.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        unit.prepare_control(&env);
        assert_eq!(unit.update_control(&env), OperatingMode::HeatingHP);
        let mut ports = ports_for_zone1();
        unit.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        (
            ports.thermal[0].sensible_gain_w.to_bits(),
            ports.thermal[0].latent_gain_w.to_bits(),
            ports.electrical.load_power_w.to_bits(),
            unit.telemetry().get(tk::PART_LOAD_RATIO).unwrap().to_bits(),
            unit.telemetry()
                .get(tk::RUNTIME_FRACTION)
                .unwrap()
                .to_bits(),
        )
    };
    assert_eq!(
        run(false),
        run(true),
        "legacy NonHvacZoneInput must not change built-in heat-pump heating delivery or metering"
    );
}

/// The cooling unit's preview matches the committing pass and its delivery
/// predicate requires the cooling sign.
#[test]
fn air_conditioner_preview_and_delivery_match_the_committing_pass() {
    let cfg = air_conditioner_preview_config("ac_preview");
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 35.0;
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(mode, OperatingMode::Cooling);
    assert!(preview);
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, -1.0));
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, 5_000.0));

    // A GridEmergency shed zeroes the load fraction and suppresses both.
    eq.apply_control(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.preview_hvac_call(&env));
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
}

/// At a 60 s timestep the cooling preview, delivery predicate, and committing
/// step share the unified solver-request contract: a positive cooling request
/// delivers and closes, while zero and wrong-sign requests fail closed with no
/// cooled output. The legacy NonHvacZoneInput signal is accepted and ignored
/// by built-in cooling equipment.
#[test]
fn air_conditioner_fine_timestep_solver_request_preview_and_commit() {
    let cfg = air_conditioner_preview_config("ac_fine_request");
    let mut env = env_with_timestep(30.0, 60);
    env.weather.outdoor_temp_c = 35.0;
    let registry = EquipmentRegistry::new();

    // Positive cooling request at 60 s: preview, predicate, and step agree.
    let mut eq = registry.create("Air Conditioner", cfg.clone()).unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -3_000.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.ideal_capacity_has_delivery(&env, 26.0, -3_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        (ports.thermal[0].sensible_gain_w + 3_000.0).abs() < 1e-6,
        "60 s cooling delivery must close on the -3000 W request, got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );

    // Zero and wrong-sign requests fail closed at 60 s.
    for (label, request_w) in [("zero", 0.0), ("wrong sign", 3_000.0)] {
        let mut closed = registry.create("Air Conditioner", cfg.clone()).unwrap();
        closed.init(&cfg, &env).unwrap();
        closed.prepare_control(&env);
        assert!(closed.preview_hvac_call(&env));
        closed
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
        assert!(!closed.ideal_capacity_has_delivery(&env, 26.0, request_w));
        assert_eq!(closed.update_control(&env), OperatingMode::Cooling);
        let mut ports = ports_for_zone1();
        closed
            .step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1e-9
                && ports.thermal[0].latent_gain_w.abs() < 1e-9,
            "{label} request must deliver no cooled output, got sensible={} latent={}",
            ports.thermal[0].sensible_gain_w,
            ports.thermal[0].latent_gain_w
        );
        assert_eq!(
            closed.telemetry().get(tk::RUNTIME_FRACTION),
            Some(0.0),
            "{label} request must not accumulate compressor runtime"
        );
    }

    // External NonHvacZoneInput is a documented no-op for built-in cooling:
    // an identical unit with the legacy signal must step bit-for-bit alike.
    let run = |with_non_hvac: bool| {
        let mut unit = registry.create("Air Conditioner", cfg.clone()).unwrap();
        unit.init(&cfg, &env).unwrap();
        if with_non_hvac {
            unit.apply_control(&ControlSignal::NonHvacZoneInput {
                zone: ZoneId(1),
                watts: 50_000.0,
            })
            .unwrap();
        }
        unit.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: -3_000.0,
            degraded: false,
        })
        .unwrap();
        unit.prepare_control(&env);
        assert_eq!(unit.update_control(&env), OperatingMode::Cooling);
        let mut ports = ports_for_zone1();
        unit.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap();
        (
            ports.thermal[0].sensible_gain_w.to_bits(),
            ports.thermal[0].latent_gain_w.to_bits(),
            ports.electrical.load_power_w.to_bits(),
            unit.telemetry().get(tk::PART_LOAD_RATIO).unwrap().to_bits(),
            unit.telemetry()
                .get(tk::RUNTIME_FRACTION)
                .unwrap()
                .to_bits(),
        )
    };
    assert_eq!(
        run(false),
        run(true),
        "legacy NonHvacZoneInput must not change built-in cooling delivery or metering"
    );
}

/// The ideal HVAC preview matches the committing pass and its delivery
/// predicate honors the target bound: a heating-bound target refuses a
/// negative solve and a cooling-bound target refuses a positive one.
#[test]
fn ideal_hvac_preview_and_delivery_match_the_committing_pass() {
    let cfg = ideal_hvac_config("ideal_preview", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let mode = eq.update_control(&env);
    assert_eq!(mode, OperatingMode::Heating);
    assert!(preview);
    assert!(eq.preview_hvac_call(&env));

    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0),
        "a heating-bound target must refuse a negative solve"
    );
    assert!(eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0));
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, 5_000.0),
        "a cooling-bound target must refuse a positive solve"
    );

    // Above the band the committing pass releases and the preview agrees.
    let warm = env_with_zone_temp(25.0);
    eq.prepare_control(&warm);
    assert!(!eq.preview_hvac_call(&warm));
    assert_eq!(eq.update_control(&warm), OperatingMode::Off);
}

/// A schedule preparation error fails every control read closed, not only the
/// committing mode: no preview or solved request may claim delivery on a step
/// whose thermal step will surface the error.
#[test]
fn schedule_preparation_errors_suppress_preview_and_ideal_delivery() {
    let broken_schedule = || ScheduleSourceConfig::TimeWindows {
        windows: Vec::new(),
        default: None,
        seed: None,
    };
    let furnace = {
        let cfg = electric_furnace_config("ef_schedule_error_preview");
        let mut typed = cfg.typed::<ElectricFurnaceConfig>().unwrap().clone();
        typed.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "Electric Furnace".to_string(), typed)
            .unwrap()
    };
    let heat_pump = {
        let cfg = ashp_heater_preview_config("ashp_schedule_error_preview");
        let mut typed = cfg.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "ASHP Heater".to_string(), typed).unwrap()
    };
    let ideal = {
        let cfg = ideal_hvac_config("ideal_schedule_error_preview", IdealCapacityModeConfig::On);
        let mut typed = cfg.typed::<IdealHvacConfig>().unwrap().clone();
        typed.setpoint.heating_setpoint_source = Some(broken_schedule());
        EquipmentConfig::from_typed(cfg.name.clone(), "Ideal HVAC".to_string(), typed).unwrap()
    };

    for (kind, cfg) in [
        ("Electric Furnace", furnace),
        ("ASHP Heater", heat_pump),
        ("Ideal HVAC", ideal),
    ] {
        let env = env_with_timestep(18.0, 300);
        let mut eq = EquipmentRegistry::new().create(kind, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        let target_c = eq.ideal_target().map_or(21.0, |(_, target)| target);
        let has_delivery = eq.ideal_capacity_has_delivery(&env, target_c, 5_000.0);
        let committed = eq.update_control(&env);
        assert_eq!(
            (preview, has_delivery, committed),
            (false, false, OperatingMode::Off),
            "{kind} must fail every control read closed after its schedule error"
        );

        let mut ports = ports_for_zone1();
        assert!(
            eq.step(&env, Duration::from_secs(300), &mut ports).is_err(),
            "{kind} must surface the parked schedule error from step()"
        );
    }
}

/// A late `IdealCapacity` arriving after an actor forced the ideal HVAC unit
/// `Off` must not re-arm its load: the step delivers nothing.
#[test]
fn ideal_hvac_forced_off_cannot_be_rearmed_by_a_late_ideal_capacity() {
    let cfg = ideal_hvac_config("ideal_guard", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);

    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a forced-off ideal unit must not deliver a late IdealCapacity; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The heat-pump preview mirrors the committing pass's forced-mode branch:
/// generic `Heating` engages the compressor and configured backup like
/// `HeatingHPAndER`, `On` lands Off, and `HeatingER` delivers only with backup
/// capacity configured.
#[test]
fn heat_pump_preview_matches_the_committing_pass_for_forced_modes() {
    let cfg = ashp_heater_preview_config("ashp_forced");
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;

    for (override_mode, expected_call) in [
        (OperatingMode::HeatingHP, true),
        (OperatingMode::HeatingHPAndER, true),
        (OperatingMode::Heating, true),
        (OperatingMode::On, false),
        (OperatingMode::HeatingER, false),
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: override_mode,
        })
        .unwrap();
        eq.prepare_control(&env);
        let preview = eq.preview_hvac_call(&env);
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected_call,
            "prepared ideal delivery must match forced {override_mode:?}"
        );
        let mode = eq.update_control(&env);
        assert_eq!(
            preview,
            !matches!(mode, OperatingMode::Off | OperatingMode::Standby),
            "preview must match the commit for forced {override_mode:?} (commit {mode:?})"
        );
        assert_eq!(preview, expected_call, "forced {override_mode:?}");
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected_call,
            "ideal delivery must match the forced {override_mode:?} commit ({mode:?})"
        );
    }
}

/// A generic `Heating` override drives the compressor, and also engages the
/// backup element when backup capacity is configured. A unit with no backup
/// capacity runs compressor-only. This is the freeze-protection override path
/// the safety monitor dispatches.
#[test]
fn heat_pump_generic_heating_override_engages_backup_as_capacity_allows() {
    for (backup_capacity_w, expected_mode) in [
        (0.0, OperatingMode::HeatingHP),
        (5_000.0, OperatingMode::HeatingHPAndER),
    ] {
        let cfg = ashp_heater_lockout_config(
            &format!("ashp_generic_heating_{backup_capacity_w}"),
            backup_capacity_w,
            -100.0,
            0.0,
        );
        let mut env = env_with_timestep(23.0, 300);
        env.weather.outdoor_temp_c = 5.0;
        let mut eq = initialized_ashp_heater(&cfg, &env);
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 15_000.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        assert!(
            eq.preview_hvac_call(&env),
            "generic Heating must preview a call with backup {backup_capacity_w} W"
        );
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 15_000.0),
            "generic Heating must report ideal delivery with backup {backup_capacity_w} W"
        );
        assert_eq!(
            eq.update_control(&env),
            expected_mode,
            "generic Heating must commit {expected_mode:?} with backup {backup_capacity_w} W"
        );
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let delivered_w = ports.thermal[0].sensible_gain_w;
        let hp_capacity_w = eq
            .telemetry()
            .get(tk::HP_CAPACITY_W)
            .expect("compressor capacity telemetry");
        let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(-1.0);
        let expected_backup_w = (15_000.0 - hp_capacity_w).clamp(0.0, backup_capacity_w);
        assert!(
            hp_capacity_w > 0.0,
            "generic Heating must run the compressor with backup {backup_capacity_w} W"
        );
        assert_eq!(
            eq.telemetry().get(tk::PART_LOAD_RATIO),
            Some(1.0),
            "uncurtailed forced Heating must run full compressor duty"
        );
        assert_eq!(
            backup_er_w, expected_backup_w,
            "generic Heating must size backup to the residual request"
        );
        assert_eq!(
            delivered_w,
            hp_capacity_w + backup_er_w,
            "forced Heating must compose compressor and backup heat without double counting"
        );
    }
}

/// A forced heating call with configured backup, a zero external capacity
/// ceiling, and a power limit that sheds backup retains only the blower heat.
/// Preview and the solved-request predicate must agree with the stepped
/// delivery and fan telemetry.
#[test]
fn heat_pump_forced_heating_zero_capacity_ceiling_retains_fan_heat() {
    let cfg =
        ashp_heater_lockout_config("ashp_forced_zero_capacity_ceiling", 5_000.0, -100.0, 300.0);
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = initialized_ashp_heater(&cfg, &env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Heating,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 12_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 4_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 12_000.0);
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    let delivered_w = ports.thermal[0].sensible_gain_w;
    let fan_heat_w = eq.telemetry().get(tk::FAN_KW).expect("fan telemetry");
    assert!(
        fan_heat_w > 1.0 && (delivered_w - fan_heat_w).abs() < 1e-6,
        "the fixture must deliver the shed step's blower heat; got {delivered_w:.3} W with fan telemetry {fan_heat_w:.3} W"
    );
    assert_eq!(
        (preview, has_delivery),
        (true, true),
        "preview and delivery predicate must agree with the committed {delivered_w:.3} W fan heat"
    );
}

/// A forced heating call without a solver request uses the full-duty fallback
/// for both the compressor and configured backup heat, across every forcing
/// mode and a compressor-locked-out thermostat call.
#[test]
fn heat_pump_heating_without_solver_request_engages_configured_backup() {
    let backup_capacity_w = 5_000.0;
    let mut env = env_with_timestep(23.0, 300);
    env.weather.outdoor_temp_c = 5.0;

    for (forced_mode, expected_mode) in [
        (OperatingMode::Heating, OperatingMode::HeatingHPAndER),
        (OperatingMode::HeatingHPAndER, OperatingMode::HeatingHPAndER),
        (OperatingMode::HeatingER, OperatingMode::HeatingER),
    ] {
        let cfg = ashp_heater_lockout_config(
            &format!("ashp_no_request_{forced_mode:?}"),
            backup_capacity_w,
            -100.0,
            0.0,
        );
        let mut eq = initialized_ashp_heater(&cfg, &env);
        eq.apply_control(&ControlSignal::ModeOverride { mode: forced_mode })
            .unwrap();
        eq.prepare_control(&env);
        assert!(
            eq.preview_hvac_call(&env),
            "forced {forced_mode:?} must preview without a solver request"
        );
        assert_eq!(
            eq.update_control(&env),
            expected_mode,
            "forced {forced_mode:?} must commit {expected_mode:?}"
        );
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        let hp_capacity_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ER_KW),
            Some(backup_capacity_w),
            "forced {forced_mode:?} must run configured backup at full rating when no solver request arrives"
        );
        assert_eq!(
            ports.thermal[0].sensible_gain_w,
            hp_capacity_w + backup_capacity_w,
            "forced {forced_mode:?} must compose compressor and backup heat"
        );
    }

    let mut cold_env = env_with_timestep(15.0, 300);
    cold_env.weather.outdoor_temp_c = 5.0;
    let base =
        ashp_heater_lockout_config("ashp_no_request_thermostat", backup_capacity_w, 10.0, 0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.setpoint.heating_setpoint_c = Some(21.0);
    typed.er_lockout_temp_c = Some(100.0);
    typed.er_setpoint_offset_c = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut eq = initialized_ashp_heater(&cfg, &cold_env);
    eq.prepare_control(&cold_env);
    assert!(
        eq.preview_hvac_call(&cold_env),
        "a thermostat heating call must preview without a solver request"
    );
    assert_eq!(
        eq.update_control(&cold_env),
        OperatingMode::HeatingER,
        "a compressor-locked-out thermostat call must commit backup-only heating"
    );
    let mut ports = ports_for_zone1();
    eq.step(&cold_env, Duration::from_secs(300), &mut ports)
        .unwrap();
    assert_eq!(
        eq.telemetry().get(tk::BACKUP_ER_KW),
        Some(backup_capacity_w),
        "a thermostat heating call must run configured backup at full rating when no solver request arrives"
    );
}

/// A generic `Heating` override (the safety monitor's freeze-protection signal)
/// must not be suppressed by an arrived zero or wrong-sign solver request,
/// for instance when a disabled heating setpoint (`-999` °C) causes solver
/// feedback to dispatch zero required capacity. Preview, solved-request
/// delivery, commit, stepped mode, thermal output, and backup telemetry must
/// all agree on full-duty forced delivery.
#[test]
fn heat_pump_generic_heating_delivers_when_solver_request_is_zero_or_wrong_sign() {
    let mut env = env_with_timestep(4.0, 300);
    env.weather.outdoor_temp_c = 2.0;

    for (backup_capacity_w, expected_mode) in [
        (5_000.0, OperatingMode::HeatingHPAndER),
        (0.0, OperatingMode::HeatingHP),
    ] {
        let base = ashp_heater_lockout_config(
            &format!("ashp_generic_heating_non_positive_{backup_capacity_w}"),
            backup_capacity_w,
            -100.0,
            0.0,
        );
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.setpoint.heating_setpoint_c = Some(-999.0);
        let cfg = EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed)
            .unwrap();

        // Baseline: generic Heating override with no solver request delivers full duty.
        let mut baseline = initialized_ashp_heater(&cfg, &env);
        baseline.prepare_control(&env);
        assert_eq!(
            baseline.ideal_target().map(|(_, target_c)| target_c),
            Some(-999.0),
            "disabled heating setpoint must reach the solver as the -999 sentinel"
        );
        baseline
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            })
            .unwrap();
        baseline.prepare_control(&env);
        assert!(baseline.preview_hvac_call(&env));
        assert_eq!(baseline.update_control(&env), expected_mode);
        let mut baseline_ports = ports_for_zone1();
        baseline
            .step(&env, Duration::from_secs(300), &mut baseline_ports)
            .unwrap();
        let baseline_thermal_w = baseline_ports.thermal[0].sensible_gain_w;
        assert!(
            baseline_thermal_w > backup_capacity_w,
            "baseline forced heating must deliver compressor heat plus configured backup"
        );
        assert_eq!(
            baseline.telemetry().get(tk::BACKUP_ER_KW),
            Some(backup_capacity_w),
            "baseline forced heating must run configured backup at full rating"
        );

        for (label, request_w) in [("zero", 0.0), ("wrong sign", -3_000.0)] {
            let mut eq = initialized_ashp_heater(&cfg, &env);
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);

            assert!(
                eq.preview_hvac_call(&env),
                "{label} request (backup {backup_capacity_w} W): generic Heating must preview delivery"
            );
            assert!(
                eq.ideal_capacity_has_delivery(&env, -999.0, request_w),
                "{label} request (backup {backup_capacity_w} W): prepared ideal delivery must agree"
            );
            assert_eq!(
                eq.update_control(&env),
                expected_mode,
                "{label} request (backup {backup_capacity_w} W): commit must select {expected_mode:?}"
            );
            assert!(
                eq.ideal_capacity_has_delivery(&env, -999.0, request_w),
                "{label} request (backup {backup_capacity_w} W): post-commit ideal delivery must agree"
            );

            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();

            assert_eq!(
                eq.telemetry().get(tk::OPERATING_MODE),
                Some(expected_mode.as_code()),
                "{label} request (backup {backup_capacity_w} W): step must keep {expected_mode:?}"
            );
            assert_eq!(
                eq.telemetry().get(tk::PART_LOAD_RATIO),
                Some(1.0),
                "{label} request (backup {backup_capacity_w} W): step must run compressor at full duty"
            );
            assert_eq!(
                eq.telemetry().get(tk::BACKUP_ER_KW),
                Some(backup_capacity_w),
                "{label} request (backup {backup_capacity_w} W): step must run configured backup at full rating"
            );
            assert!(
                (ports.thermal[0].sensible_gain_w - baseline_thermal_w).abs() < 1e-9,
                "{label} request (backup {backup_capacity_w} W): stepped thermal output {:.3} W must match full-duty baseline {:.3} W",
                ports.thermal[0].sensible_gain_w,
                baseline_thermal_w
            );
        }
    }
}

#[test]
fn heat_pump_forced_heating_zero_request_fails_closed_without_conditioned_zone_routing() {
    let base = ashp_heater_lockout_config("ashp_forced_zero_dse", 5_000.0, -100.0, 0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.duct.dse_heat = Some(0.0);
    typed.common.duct.duct_zone_id = Some(2);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(4.0, 300);
    env.weather.outdoor_temp_c = 2.0;
    let mut eq = initialized_ashp_heater(&cfg, &env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Heating,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    eq.prepare_control(&env);

    assert!(
        !eq.preview_hvac_call(&env),
        "zero conditioned-zone routing must suppress the forced full-duty preview"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, -999.0, 0.0),
        "zero conditioned-zone routing must not claim delivery"
    );
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::Off,
        "a forced call without conditioned-zone routing must commit off"
    );
    let mut ports = PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert_eq!(
        (
            ports.thermal[0].sensible_gain_w,
            ports.thermal[1].sensible_gain_w
        ),
        (0.0, 0.0),
        "a fail-closed zero-DSE unit must generate no heat in either zone"
    );
    assert_eq!(
        eq.telemetry().get(tk::OPERATING_MODE),
        Some(OperatingMode::Off.as_code()),
        "a unit that cannot route heat must finish off"
    );
}

/// Explicit forced heating modes share the same precedence over arrived
/// zero/wrong-sign solver requests, while an ER-only override with no backup
/// capacity still has no call.
#[test]
fn heat_pump_forced_heating_modes_deliver_full_duty_for_non_positive_solver_requests() {
    let mut env = env_with_timestep(4.0, 300);
    env.weather.outdoor_temp_c = 2.0;
    for (backup_capacity_w, mode, expected_mode, expected_er_w) in [
        (
            5_000.0,
            OperatingMode::HeatingHP,
            OperatingMode::HeatingHP,
            0.0,
        ),
        (
            5_000.0,
            OperatingMode::HeatingHPAndER,
            OperatingMode::HeatingHPAndER,
            5_000.0,
        ),
        (
            5_000.0,
            OperatingMode::HeatingER,
            OperatingMode::HeatingER,
            5_000.0,
        ),
        (0.0, OperatingMode::HeatingER, OperatingMode::Off, 0.0),
    ] {
        let cfg = ashp_heater_lockout_config(
            &format!("ashp_forced_mode_{mode:?}_{backup_capacity_w}"),
            backup_capacity_w,
            -100.0,
            0.0,
        );
        for request_w in [0.0, -3_000.0] {
            let mut eq = initialized_ashp_heater(&cfg, &env);
            eq.apply_control(&ControlSignal::ModeOverride { mode })
                .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: request_w,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);
            let expects_call = expected_mode != OperatingMode::Off;
            assert_eq!(
                eq.preview_hvac_call(&env),
                expects_call,
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) preview"
            );
            assert_eq!(
                eq.ideal_capacity_has_delivery(&env, 21.0, request_w),
                expects_call,
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) delivery"
            );
            assert_eq!(
                eq.update_control(&env),
                expected_mode,
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) commit"
            );
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            assert_eq!(
                ports.thermal[0].sensible_gain_w > 1.0,
                expects_call,
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) must deliver"
            );
            assert_eq!(
                eq.telemetry().get(tk::PART_LOAD_RATIO),
                Some(if expects_call { 1.0 } else { 0.0 }),
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) duty"
            );
            assert_eq!(
                eq.telemetry().get(tk::BACKUP_ER_KW),
                Some(expected_er_w),
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) backup"
            );
            assert_eq!(
                eq.telemetry().get(tk::OPERATING_MODE),
                Some(expected_mode.as_code()),
                "{mode:?} with {request_w} W (backup {backup_capacity_w} W) stepped mode"
            );
        }
    }
}

/// A forced call with neither compressor capacity nor backup hardware must
/// finish off, with or without a non-positive solver request.
#[test]
fn heat_pump_forced_heating_without_compressor_or_backup_finishes_off() {
    let cfg = ashp_heater_lockout_config("ashp_forced_no_delivery", 0.0, -100.0, 0.0);
    let mut env = env_with_timestep(4.0, 300);
    env.weather.outdoor_temp_c = 2.0;

    for request_w in [None, Some(0.0), Some(-3_000.0)] {
        let mut eq = initialized_ashp_heater(&cfg, &env);
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
            .unwrap();
        if let Some(capacity_w) = request_w {
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w,
                degraded: false,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        assert!(!eq.preview_hvac_call(&env));
        assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, request_w.unwrap_or(0.0)));
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
        assert_eq!(
            eq.telemetry().get(tk::OPERATING_MODE),
            Some(OperatingMode::Off.as_code()),
            "a forced call with no deliverable component must finish off for {request_w:?}"
        );
    }
}

/// Higher-priority suppression keeps a forced heating call off even with an
/// arrived non-positive solver request: DR emergency, de-energized bus,
/// unavailable space heating, zero space fraction, and a forced Off override.
#[test]
fn heat_pump_forced_heating_respects_higher_priority_suppression() {
    let base_cfg = ashp_heater_lockout_config("ashp_forced_suppression", 5_000.0, -100.0, 0.0);
    let zero_space_cfg = {
        let mut typed = base_cfg.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.fraction_heating_load_served = Some(0.0);
        EquipmentConfig::from_typed(base_cfg.name.clone(), "ASHP Heater".to_string(), typed)
            .unwrap()
    };

    for case in [
        "dr_grid_emergency",
        "de_energized_bus",
        "unavailable_space_heating",
        "zero_space_fraction",
        "forced_off_override",
    ] {
        let mut env = env_with_timestep(4.0, 300);
        env.weather.outdoor_temp_c = 2.0;
        let cfg = if case == "zero_space_fraction" {
            &zero_space_cfg
        } else {
            &base_cfg
        };
        let mut eq = initialized_ashp_heater(cfg, &env);
        match case {
            "dr_grid_emergency" => {
                eq.apply_control(&ControlSignal::DemandResponse {
                    level: DRLevel::GridEmergency,
                    duration_s: None,
                })
                .unwrap();
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .unwrap();
            }
            "de_energized_bus" => {
                env.grid.main_energized_fraction = 0.0;
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .unwrap();
            }
            "unavailable_space_heating" => {
                env.unavailable_periods.no_space_heating = true;
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .unwrap();
            }
            "zero_space_fraction" => {
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .unwrap();
            }
            "forced_off_override" => {
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Heating,
                })
                .unwrap();
                eq.apply_control(&ControlSignal::ModeOverride {
                    mode: OperatingMode::Off,
                })
                .unwrap();
            }
            _ => unreachable!(),
        }
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        assert!(
            !eq.preview_hvac_call(&env),
            "{case}: suppression must block the forced heating preview"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 21.0, 0.0),
            "{case}: suppression must block ideal delivery"
        );
        let expected_commit = if case == "zero_space_fraction" {
            OperatingMode::Standby
        } else {
            OperatingMode::Off
        };
        assert_eq!(
            eq.update_control(&env),
            expected_commit,
            "{case}: suppression must win in the commit"
        );
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w, 0.0,
            "{case}: suppression must block stepped heat delivery"
        );
        assert_eq!(
            eq.telemetry().get(tk::BACKUP_ER_KW),
            Some(0.0),
            "{case}: suppression must leave backup off"
        );
    }
}

/// The cooling preview mirrors the committing pass, which honors only a
/// forced `Off`: `Cooling` and `On` overrides fall through to the thermostat,
/// so the call follows the zone temperature rather than the override.
#[test]
fn air_conditioner_preview_matches_the_committing_pass_for_forced_modes() {
    let cfg = air_conditioner_preview_config("ac_forced");
    let mut hot = env_with_timestep(30.0, 300);
    hot.weather.outdoor_temp_c = 35.0;
    let mut mild = env_with_timestep(20.0, 300);
    mild.weather.outdoor_temp_c = 35.0;

    for (env, override_mode, expected_call) in [
        (&hot, OperatingMode::Cooling, true),
        (&hot, OperatingMode::On, true),
        (&mild, OperatingMode::Cooling, false),
        (&mild, OperatingMode::On, false),
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("Air Conditioner", cfg.clone())
            .unwrap();
        eq.init(&cfg, env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: override_mode,
        })
        .unwrap();
        eq.prepare_control(env);
        let preview = eq.preview_hvac_call(env);
        let mode = eq.update_control(env);
        assert_eq!(
            preview,
            mode == OperatingMode::Cooling,
            "preview must match the commit for forced {override_mode:?} (commit {mode:?})"
        );
        assert_eq!(preview, expected_call, "forced {override_mode:?}");
    }
}

/// The ideal-HVAC delivery predicate reproduces the step's minimum-capacity
/// clamp-up and the degenerate-band rule (heating == cooling delivers the
/// signed solve both ways).
#[test]
fn ideal_hvac_delivery_predicate_clamps_and_handles_a_degenerate_band() {
    let clamped = EquipmentConfig::from_typed(
        "ideal_min".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            equipment_id: None,
            zone_id: Some(1),
            setpoint: HvacSetpointConfig::default(),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(IdealCapacityModeConfig::On),
            capacity_min_w: Some(1_000.0),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap();
    let env = env_with_zone_temp(18.0);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", clamped.clone())
        .unwrap();
    eq.init(&clamped, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    assert!(
        eq.ideal_capacity_has_delivery(&env, 20.0, 0.5),
        "a sub-minimum positive solve clamps up to capacity_min_w and delivers"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 20.0, 0.0),
        "an exactly zero solve delivers nothing"
    );

    let degenerate = EquipmentConfig::from_typed(
        "ideal_degenerate".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            equipment_id: None,
            zone_id: Some(1),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(21.0),
                ..Default::default()
            },
            // A zero deadband admits the degenerate band the ASHRAE 140
            // cases declare.
            deadband_c: Some(0.0),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            ideal_capacity_mode: Some(IdealCapacityModeConfig::On),
            ..IdealHvacConfig::default()
        },
    )
    .unwrap();
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", degenerate.clone())
        .unwrap();
    eq.init(&degenerate, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, -5_000.0));
}

/// A compressor locked out at the current outdoor temperature with no backup
/// delivers nothing, so the preview and the delivery predicate must both
/// report no call; an ER-capable counterpart still delivers backup heat.
#[test]
fn heat_pump_lockout_without_backup_suppresses_the_preview_and_delivery() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    let hp_only = ashp_heater_lockout_config("ashp_locked", 0.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", hp_only.clone())
        .unwrap();
    eq.init(&hp_only, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        !eq.preview_hvac_call(&env),
        "a locked-out HP with no backup must not preview a call"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the prepared predicate must not report delivery for a locked-out HP"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a locked-out HP with no backup must not report ideal delivery"
    );

    let er_capable = ashp_heater_lockout_config("ashp_er", 5_000.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", er_capable.clone())
        .unwrap();
    eq.init(&er_capable, &env).unwrap();
    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "a locked-out HP with backup must preview the ER call"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a locked-out HP with backup must report ideal delivery"
    );
}

/// A forced compressor call bypasses the ordinary outdoor-temperature
/// lockout in preview, commit, ideal delivery, and the thermal step.
#[test]
fn heat_pump_forced_heating_bypasses_lockout_for_ideal_delivery() {
    let cfg = ashp_heater_lockout_config("ashp_forced_lockout", 0.0, 10.0, 0.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(eq.preview_hvac_call(&env));
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the prepared predicate must follow the forced compressor call"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the forced compressor must deliver below its ordinary lockout"
    );
}

/// A revised ideal request that drops to zero releases a heat-pump call that
/// began from thermostat deadband: the step delivers nothing rather than the
/// previous bracket and duty.
#[test]
fn heat_pump_zero_request_refresh_releases_the_ideal_only_call() {
    let cfg = ashp_heater_preview_config("ashp_zero_refresh");
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    let mut env = env_with_timestep(22.0, 300);
    env.weather.outdoor_temp_c = 8.0;
    eq.init(&cfg, &env).unwrap();

    // The zone sits inside the band, so the call is ideal-only.
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 9_000.0,
        degraded: false,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);

    // The closed-window re-solve drops to zero.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a zero revised request must release the ideal-only call; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A forced compressor call without a solver request uses the full-duty
/// fallback, and the pure preview sees the same delivery as the commit.
#[test]
fn heat_pump_forced_call_without_request_previews_full_duty_delivery() {
    let base = ashp_heater_preview_config("ashp_forced_without_request");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(19.5, 60);
    env.weather.outdoor_temp_c = 8.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingHP,
    })
    .unwrap();
    eq.prepare_control(&env);

    assert!(
        eq.preview_hvac_call(&env),
        "a forced call with no solver request must preview the full-duty fallback"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 0.0,
        "the forced full-duty commit must deliver heat, got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
    assert_eq!(
        eq.telemetry().get(tk::PART_LOAD_RATIO),
        Some(1.0),
        "no solver request must select the full-duty fallback"
    );
}

/// A zero load fraction, duty cycle, or power limit suppresses the heat pump's
/// delivered output, so the preview and delivery predicate agree with the step.
#[test]
fn heat_pump_preview_and_delivery_track_suppression_controls() {
    let cfg = ashp_heater_preview_config("ashp_curtail");
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;

    for signal in [
        ControlSignal::LoadFraction { fraction: 0.0 },
        ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        },
        ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        },
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert!(eq.preview_hvac_call(&env));
        eq.update_control(&env);
        assert!(eq.preview_hvac_call(&env));
        assert!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            "the uncurtailed baseline must deliver"
        );
        eq.apply_control(&signal).unwrap();
        eq.prepare_control(&env);
        assert!(
            !eq.preview_hvac_call(&env),
            "the preview must report no delivery under {signal:?}"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            "the predicate must report no delivery under {signal:?}"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1.0,
            "the step must deliver nothing under {signal:?}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A zero load fraction, duty cycle, or power limit suppresses the cooling
/// coil's delivered output, so the preview and delivery predicate agree with the step.
#[test]
fn air_conditioner_preview_and_delivery_track_suppression_controls() {
    let cfg = air_conditioner_preview_config("ac_curtail");
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 35.0;

    for signal in [
        ControlSignal::LoadFraction { fraction: 0.0 },
        ControlSignal::DutyCycle {
            on_fraction: 0.0,
            period_s: None,
            component: None,
        },
        ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        },
    ] {
        let mut eq = EquipmentRegistry::new()
            .create("Air Conditioner", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        assert!(eq.preview_hvac_call(&env));
        eq.update_control(&env);
        assert!(eq.preview_hvac_call(&env));
        assert!(
            eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
            "the uncurtailed baseline must deliver"
        );
        eq.apply_control(&signal).unwrap();
        eq.prepare_control(&env);
        assert!(
            !eq.preview_hvac_call(&env),
            "the preview must report no delivery under {signal:?}"
        );
        assert!(
            !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
            "the predicate must report no delivery under {signal:?}"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert!(
            ports.thermal[0].sensible_gain_w.abs() < 1.0,
            "the step must deliver nothing under {signal:?}; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// A valid zero-capacity curve suppresses cooling delivery even when the fan
/// runs: fan waste heat is not a cooling service. Preview and the solved
/// request must agree with the actual thermal port.
#[test]
fn air_conditioner_zero_curve_capacity_reports_no_delivery() {
    for fan_power_w in [0.0, 300.0] {
        let base = air_conditioner_preview_config("ac_zero_curve_capacity");
        let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
        typed.fan_power_w = Some(fan_power_w);
        // Positive at the 35 C rating point, clamped to zero at 45 C.
        typed.capacity_biquadratic_coeffs = Some("[[2,0,0,-0.05,0,0]]".to_string());
        typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        let cfg =
            EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
                .unwrap();
        for (outdoor_temp_c, expected) in [(35.0, true), (45.0, false)] {
            let mut env = env_with_timestep(30.0, 300);
            env.weather.outdoor_temp_c = outdoor_temp_c;
            let mut eq = EquipmentRegistry::new()
                .create("Air Conditioner", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();

            eq.prepare_control(&env);
            let preview = eq.preview_hvac_call(&env);
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: -5_000.0,
                degraded: false,
            })
            .unwrap();
            let has_delivery = eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0);
            let committed = eq.update_control(&env);
            assert_eq!(committed, OperatingMode::Cooling);

            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            let sensible_w = ports.thermal[0].sensible_gain_w;
            let latent_w = ports.thermal[0].latent_gain_w;
            assert_eq!(
                (
                    preview,
                    has_delivery,
                    sensible_w.abs() > 1.0 || latent_w.abs() > 1.0
                ),
                (expected, expected, expected),
                "coil capacity must agree across preview, predicate, and step at {outdoor_temp_c} C with fan {fan_power_w} W; sensible {sensible_w:.3} W, latent {latent_w:.3} W"
            );
        }
    }
}

/// A variable-speed preview must recognize capacity elsewhere on the ladder
/// when the previously selected low stage clamps to zero. The subsequent solve
/// can interpolate into the delivering high stage, so preview, predicate, and
/// step must all report the available cooling.
#[test]
fn air_conditioner_variable_speed_preview_uses_available_ladder_capacity() {
    use hares_equipment::hvac::SpeedControlMode;

    let base = air_conditioner_preview_config("ac_zero_selected_stage");
    let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
    typed.speed_control_mode = Some(SpeedControlMode::VariableSpeedIdeal);
    typed.number_of_speeds = 2;
    typed.stage_capacities_w = Some(vec![5_000.0, 10_000.0]);
    typed.stage_eirs = Some(vec![0.25; 2]);
    typed.fan_power_w = Some(0.0);
    typed.capacity_biquadratic_coeffs = Some("[[2,0,0,-0.05,0,0],[1,0,0,0,0,0]]".to_string());
    typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
    let cfg = EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
        .unwrap();
    let mut env = env_with_timestep(30.0, 300);
    env.weather.outdoor_temp_c = 45.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: -1_000.0,
        degraded: false,
    })
    .unwrap();
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 26.0, -1_000.0);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    let delivered =
        ports.thermal[0].sensible_gain_w.abs() > 1.0 || ports.thermal[0].latent_gain_w.abs() > 1.0;
    assert_eq!(
        (preview, has_delivery, delivered),
        (true, true, true),
        "a zero-capacity previous bracket must not hide the high stage's available capacity"
    );
}

/// A fine-step preview must anticipate the committing pass's transition to a
/// positive-capacity stage rather than retaining the previous zero-curve stage.
#[test]
fn air_conditioner_preview_tracks_selected_stage_transition() {
    use hares_equipment::hvac::SpeedControlMode;

    let base = air_conditioner_preview_config("ac_stage_transition");
    let mut typed = base.typed::<CentralAirConditionerConfig>().unwrap().clone();
    typed.speed_control_mode = Some(SpeedControlMode::TwoSpeedTime);
    typed.number_of_speeds = 2;
    typed.stage_capacities_w = Some(vec![5_000.0, 10_000.0]);
    typed.stage_eirs = Some(vec![0.25, 0.25]);
    typed.fan_power_w = Some(0.0);
    typed.capacity_biquadratic_coeffs = Some("[[1,0,0,-0.1,0,0],[1,0,0,0,0,0]]".to_string());
    typed.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string());
    let cfg = EquipmentConfig::from_typed(base.name.clone(), "Air Conditioner".to_string(), typed)
        .unwrap();
    let mut env = env_with_timestep(30.0, 60);
    env.weather.outdoor_temp_c = 35.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    for _ in 0..5 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        env.current_time += ChronoDuration::seconds(60);
    }

    env.zones[0].temperature_c = 31.0;
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    assert_eq!(eq.update_control(&env), OperatingMode::Cooling);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() > 1.0,
        "the high stage must deliver after the wrong-way transition"
    );
    assert!(
        preview,
        "the prepared preview must anticipate the high stage before the commit"
    );
}

/// A mid-band cooling solve whose thermostat has not crossed its turn-on edge
/// must not report delivery: the committing pass lands `Off` and the step
/// delivers nothing, so the prepared and post-commit predicates must agree.
#[test]
fn air_conditioner_mid_band_solve_without_a_call_reports_no_delivery() {
    let cfg = EquipmentConfig::from_typed(
        "ac_mid_band".to_string(),
        "Air Conditioner".to_string(),
        CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 10_000.0,
            eir: 3.412_141_633 / 14.0,
            shr: Some(0.75),
            number_of_speeds: 1,
            stage_capacities_w: None,
            stage_eirs: None,
            stage_shrs: None,
            fan_power_w: Some(0.0),
            fan_power_w_per_cfm: None,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(26.0),
                ..Default::default()
            },
            hysteresis_c: None,
            airflow_m3_s_per_w: None,
            fraction_load_served: Some(1.0),
            crankcase_heater_w: None,
            crankcase_heater_threshold_c: None,
            crankcase_capacity_curve_coeffs: None,
            duct: DuctConfig::default(),
            system_type: None,
            startup_cd: None,
            biquadratic_x1_min: None,
            biquadratic_x1_max: None,
            biquadratic_x2_min: None,
            biquadratic_x2_max: None,
            ff_min: None,
            ff_max: None,
            plf_min: None,
            plf_max: None,
            capacity_biquadratic_coeffs: None,
            eir_biquadratic_coeffs: None,
            eir_plr_coefficients: None,
            cap_ff_coeffs: None,
            eir_ff_coeffs: None,
            charge_defect_ratio: None,
            min_oat_compressor_cooling_c: None,
            economizer: None,
            curves: None,
            secondary_pf: None,
        },
    )
    .unwrap();
    let mut env = env_with_timestep(26.5, 300);
    env.weather.outdoor_temp_c = 35.0;
    let mut eq = EquipmentRegistry::new()
        .create("Air Conditioner", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    assert!(
        !eq.preview_hvac_call(&env),
        "the thermostat has not crossed its cooling turn-on edge"
    );
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
        "a mid-band solve the thermostat has not called for must not report delivery"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 26.0, -5_000.0),
        "the post-commit predicate must agree with the `Off` commit"
    );

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1.0,
        "the mid-band step must deliver nothing; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A solver request armed before a forced `Off` must not be delivered, and the
/// committing pass must hold the unit `Off`.
#[test]
fn ideal_hvac_solver_before_override_cannot_deliver() {
    let cfg = ideal_hvac_config("ideal_solver_then_override", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "a solver request armed before a forced Off must not deliver; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// An override before the commit must hold the unit `Off`, suppress the
/// preview, and refuse a late solve, with no later solve required.
#[test]
fn ideal_hvac_override_before_commit_holds_off() {
    let cfg = ideal_hvac_config("ideal_override_first", IdealCapacityModeConfig::On);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert!(
        !eq.preview_hvac_call(&env),
        "a forced Off must suppress the preview"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::Off);
    assert!(!eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
}

/// The backup elements are on/off and unscaled: a zero load fraction still
/// delivers ER heat when the request exceeds the committed bracket's
/// compressor capacity, but not when the compressor could have met it. The
/// demand is the residual above that bracket, so a request above the stage but
/// below the ladder maximum still demands backup, and the residual (not the
/// whole request) is what the power limit compares.
#[test]
fn heat_pump_backup_delivers_through_a_zero_load_fraction() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    for (requested_w, power_limit_w, fan_power_w, expected) in [
        (5_000.0, 1_000_000.0, 0.0, false),
        (20_000.0, 1_000_000.0, 0.0, true),
        // The 12 kW request exceeds the 10 kW stage, so the residual demands
        // backup; that residual fits the 7 kW cap even though the whole
        // request does not.
        (12_000.0, 7_000.0, 0.0, true),
        // LoadFraction(0) removes fan draw but not its pre-scaling residual
        // contribution. Only the residual ER draw counts against this cap;
        // here the defrost-reduced compressor capacity leaves a residual above
        // the cap, so the backup is shed and the curtailed compressor delivers
        // nothing.
        (12_000.0, 3_700.0, 300.0, false),
    ] {
        let cfg = ashp_heater_lockout_config("ashp_backup_load", 8_000.0, -100.0, fan_power_w);
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        eq.update_control(&env);
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: requested_w,
            degraded: false,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: power_limit_w,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.preview_hvac_call(&env),
            expected,
            "preview must match the ER demand for {requested_w} W"
        );
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, requested_w),
            expected,
            "predicate must match the ER demand for {requested_w} W"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected,
            "step delivery must match the ER demand for {requested_w} W; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// The backup demand is measured against the committed bracket's capacity, not
/// the ladder maximum: a time-based two-speed unit sitting on its low stage
/// demands backup above that stage even when the request is below the top
/// stage. Preview, predicate, and step must agree.
#[test]
fn heat_pump_backup_delivery_uses_the_staged_residual() {
    use hares_equipment::hvac::SpeedControlMode;

    let cfg = EquipmentConfig::from_typed(
        "ashp_two_speed_residual".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.35, 0.35]),
                backup_capacity_w: Some(8_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 2,
                speed_control_mode: Some(SpeedControlMode::TwoSpeedTime),
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-100.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    // Settle the time-based two-speed staging onto its low stage.
    for _ in 0..2 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    }
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 7_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.refresh_ideal_capacity_staging(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the low stage leaves residual backup demand"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 7_000.0),
        "the low stage leaves residual backup demand"
    );
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the staged residual must deliver; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A variable-speed backup request is measured against the capacity-limited
/// ladder ceiling, not the unscaled ladder maximum.
#[test]
fn heat_pump_variable_speed_backup_uses_the_capacity_limited_ceiling() {
    let base = ashp_reverse_cycle_defrost_config(0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(8_000.0);
    typed.common.is_mini_split = true;
    typed.er_lockout_temp_c = Some(100.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    let mut saw_defrost = false;
    for _ in 0..200 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        let predicted = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        if eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0) {
            assert!(
                predicted,
                "the 5 kW request exceeds the capacity-limited ceiling and must demand backup"
            );
            assert!(
                ports.thermal[0].sensible_gain_w > 1.0,
                "the residual backup must deliver; got {:.3} W",
                ports.thermal[0].sensible_gain_w
            );
            saw_defrost = true;
            break;
        }
        env.current_time += ChronoDuration::seconds(60);
    }
    assert!(saw_defrost, "the fixture must reach a defrost step");
}

/// A single-speed backup request is measured against the same externally
/// capped compressor ceiling in staging, preview, and the committing step.
#[test]
fn heat_pump_single_speed_backup_uses_the_capacity_limited_ceiling() {
    let base = ashp_heater_lockout_config("ashp_single_speed_capacity_limit", 8_000.0, -100.0, 0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.er_lockout_temp_c = Some(100.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 8.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 7_500.0,
        degraded: false,
    })
    .unwrap();

    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 7_500.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert!(hp_w < 7_500.0, "the external ceiling must clip the coil");
    assert!(er_w > 0.0, "backup must fill the capped residual");
    assert!(
        (hp_w + er_w - 7_500.0).abs() < 1e-6,
        "compressor plus backup must meet the request, got {hp_w} + {er_w} W"
    );
}

/// The power limit sheds the on/off backup element first, so an ER-only heat
/// pump under a finite limit below the ER draw delivers nothing and the
/// delivery predicate must agree with the step.
#[test]
fn heat_pump_backup_is_shed_by_a_finite_power_limit() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_er_limit".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(8_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(2.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;

    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the uncurtailed backup must deliver"
    );

    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    assert!(
        !eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "a finite limit below the ER draw must shed the backup"
    );
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1.0,
        "the step must shed the backup under the limit; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// The power limit compares the voltage-adjusted draw: at 1.1 pu the resistive
/// element's P = V^2/R share exceeds the cap even though the nominal request
/// does not, and preview, predicate, and step must shed it together.
#[test]
fn heat_pump_backup_is_shed_by_the_voltage_adjusted_draw() {
    let cfg = ashp_heater_lockout_config("ashp_voltage_shed", 8_000.0, 10.0, 0.0);
    for (voltage_pu, expected) in [(1.0, true), (1.1, false)] {
        let mut env = env_with_timestep(18.0, 300);
        env.weather.outdoor_temp_c = 0.0;
        env.grid.voltage_pu = voltage_pu;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.prepare_control(&env);
        eq.update_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: 6_000.0,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        eq.refresh_ideal_capacity_staging(&env);
        assert_eq!(
            eq.preview_hvac_call(&env),
            expected,
            "preview at {voltage_pu} pu"
        );
        assert_eq!(
            eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
            expected,
            "predicate at {voltage_pu} pu"
        );
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
        assert_eq!(
            ports.thermal[0].sensible_gain_w.abs() > 1.0,
            expected,
            "step at {voltage_pu} pu; got {:.3} W",
            ports.thermal[0].sensible_gain_w
        );
    }
}

/// Fuel backup does not use the electric element's voltage response when the
/// power limit is evaluated.
#[test]
fn heat_pump_fuel_backup_power_limit_ignores_electric_voltage_response() {
    let base = ashp_heater_lockout_config("ashp_fuel_voltage_limit", 8_000.0, 10.0, 0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_fuel = Some(hares_types::FuelType::Gas);
    typed.common.backup_eir = Some(1.0);
    typed.er_lockout_temp_c = Some(100.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    env.grid.voltage_pu = 1.1;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.prepare_control(&env);
    eq.update_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 6_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.refresh_ideal_capacity_staging(&env);

    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(ports.thermal[0].sensible_gain_w > 1.0);
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::FUEL_INPUT_W), Some(5_000.0));
}

/// A forced ER call modulates to the ideal request, so a power cap between
/// that request and the rated backup draw still permits delivery. Preview and
/// the delivery predicate must use the same request as the thermal step.
#[test]
fn heat_pump_forced_backup_delivery_uses_the_ideal_request_under_a_power_limit() {
    let cfg = ashp_heater_lockout_config("ashp_forced_er_partial_limit", 8_000.0, 10.0, 0.0);
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingER,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 6_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    assert!(
        eq.preview_hvac_call(&env),
        "the 5000 W forced ER request fits within the 6000 W cap"
    );
    assert!(
        eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
        "the predicate must evaluate the requested backup draw, not its 8000 W rating"
    );
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the forced request must survive the partial power cap; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// With the compressor's transient load at zero, a forced HP-and-ER call
/// delivers only a genuine residual above the compressor's available heat.
/// A request the compressor could have met must not report ER delivery.
#[test]
fn heat_pump_forced_backup_requires_residual_demand_when_the_compressor_is_curtailed() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum BackupOutcome {
        Shed,
        Full,
        Residual,
    }

    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let backup_capacity_w = 8_000.0;
    for mode in [OperatingMode::HeatingHPAndER, OperatingMode::Heating] {
        for (requested_w, power_limit_w, max_capacity_fraction, fan_power_w, outcome) in [
            (5_000.0, 1_000_000.0, 1.0, 0.0, BackupOutcome::Shed),
            (20_000.0, 1_000_000.0, 1.0, 0.0, BackupOutcome::Full),
            (12_000.0, 7_000.0, 1.0, 0.0, BackupOutcome::Residual),
            (7_500.0, 1_000_000.0, 0.5, 0.0, BackupOutcome::Residual),
            // The request exceeds the defrost-reduced compressor capacity, so the
            // backup fires to fill the residual after fan heat.
            (8_200.0, 1_000_000.0, 1.0, 300.0, BackupOutcome::Residual),
            // The defrost-reduced compressor capacity leaves a residual above the
            // 3.7 kW cap, so the backup is shed and the curtailed compressor
            // delivers nothing.
            (12_000.0, 3_700.0, 1.0, 300.0, BackupOutcome::Shed),
        ] {
            let cfg = ashp_heater_lockout_config(
                "ashp_forced_er_residual",
                backup_capacity_w,
                10.0,
                fan_power_w,
            );
            // Measure the available compressor and fan heat at the same
            // operating point without transient load or power curtailment.
            // The curtailed step must price backup from exactly this residual.
            let mut reference = initialized_ashp_heater(&cfg, &env);
            reference
                .apply_control(&ControlSignal::ModeOverride { mode })
                .unwrap();
            reference
                .apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: requested_w,
                    degraded: false,
                })
                .unwrap();
            reference
                .apply_control(&ControlSignal::MaxCapacityFraction {
                    fraction: max_capacity_fraction,
                })
                .unwrap();
            reference.prepare_control(&env);
            assert_eq!(
                reference.update_control(&env),
                OperatingMode::HeatingHPAndER
            );
            let mut reference_ports = ports_for_zone1();
            reference
                .step(&env, Duration::from_secs(300), &mut reference_ports)
                .unwrap();
            let available_hp_w = reference.telemetry().get(tk::HP_CAPACITY_W).unwrap();
            let available_fan_w = reference.telemetry().get(tk::FAN_KW).unwrap();
            let residual_backup_w =
                (requested_w - available_hp_w - available_fan_w).clamp(0.0, backup_capacity_w);

            let mut eq = initialized_ashp_heater(&cfg, &env);
            eq.apply_control(&ControlSignal::ModeOverride { mode })
                .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: requested_w,
                degraded: false,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
                .unwrap();
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w: power_limit_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::MaxCapacityFraction {
                fraction: max_capacity_fraction,
            })
            .unwrap();

            eq.prepare_control(&env);
            let expected = outcome != BackupOutcome::Shed;
            let preview = eq.preview_hvac_call(&env);
            let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, requested_w);
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingHPAndER);

            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            let delivered_w = ports.thermal[0].sensible_gain_w;
            let backup_er_w = eq.telemetry().get(tk::BACKUP_ER_KW).unwrap_or(-1.0);
            let hp_capacity_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(-1.0);
            assert_eq!(
                preview, expected,
                "{mode:?} preview must follow residual ER demand for a {requested_w} W request; step delivered {delivered_w:.3} W"
            );
            assert_eq!(
                has_delivery, expected,
                "{mode:?} delivery must follow residual ER demand for a {requested_w} W request; step delivered {delivered_w:.3} W"
            );
            let expected_backup_w = if outcome == BackupOutcome::Shed {
                0.0
            } else {
                residual_backup_w
            };
            assert_eq!(
                backup_er_w, expected_backup_w,
                "{mode:?} backup for a {requested_w} W request must equal the exact residual \
                 {requested_w} - {available_hp_w} HP - {available_fan_w} fan W, clamped to \
                 {backup_capacity_w} W and then shed as required"
            );
            assert_eq!(
                delivered_w,
                hp_capacity_w + backup_er_w,
                "{mode:?} must compose compressor and backup heat without double counting"
            );
            match outcome {
                BackupOutcome::Shed => {
                    assert_eq!(
                        delivered_w, 0.0,
                        "{mode:?} must deliver nothing for a shed {requested_w} W request"
                    );
                }
                BackupOutcome::Full => {
                    assert_eq!(
                        residual_backup_w, backup_capacity_w,
                        "{mode:?} full-backup fixture must saturate the residual"
                    );
                }
                BackupOutcome::Residual => {
                    assert!(
                        residual_backup_w > 0.0 && residual_backup_w < backup_capacity_w,
                        "{mode:?} residual fixture must leave a strict backup residual"
                    );
                    assert!(
                        (available_hp_w + available_fan_w + residual_backup_w - requested_w).abs()
                            < 1e-9,
                        "{mode:?} compressor + fan + backup must close the {requested_w} W request"
                    );
                }
            }
        }
    }
}

/// A capacity curve whose cold-condition output clamps to zero suppresses
/// delivery when the fan is disabled, but preserves real fan-only heat when
/// the fan runs, for both thermostat-driven and forced HP calls.
#[test]
fn heat_pump_zero_curve_capacity_delivery_follows_fan_heat() {
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = -20.0;

    for fan_power_w in [0.0, 300.0] {
        let cfg = EquipmentConfig::from_typed(
            "ashp_zero_curve_capacity".to_string(),
            "ASHP Heater".to_string(),
            HeatPumpHeaterConfig {
                reject_unknown_keys: RejectUnknownKeys,
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    zone_id: Some(1),
                    heating_capacity_w: Some(10_000.0),
                    heating_eir: Some(0.35),
                    backup_capacity_w: Some(0.0),
                    fan_power_w: Some(fan_power_w),
                    number_of_speeds: 1,
                    capacity_biquadratic_coeffs: Some("[[1,0,0,0.1,0,0]]".to_string()),
                    eir_biquadratic_coeffs: Some("[[1,0,0,0,0,0]]".to_string()),
                    setpoint: HvacSetpointConfig::default(),
                    ..Default::default()
                },
                hp_lockout_temp_c: Some(-100.0),
                ..Default::default()
            },
        )
        .unwrap();
        let expected = fan_power_w > 0.0;
        for forced_mode in [None, Some(OperatingMode::HeatingHP)] {
            let mut eq = EquipmentRegistry::new()
                .create("ASHP Heater", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();
            if let Some(mode) = forced_mode {
                eq.apply_control(&ControlSignal::ModeOverride { mode })
                    .unwrap();
            }
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);
            assert_eq!(
                eq.preview_hvac_call(&env),
                expected,
                "preview must follow fan heat at zero coil capacity for {forced_mode:?}"
            );
            assert_eq!(
                eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0),
                expected,
                "delivery must follow fan heat at zero coil capacity for {forced_mode:?}"
            );
            eq.update_control(&env);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
            assert_eq!(
                ports.thermal[0].sensible_gain_w.abs() > 1.0,
                expected,
                "step delivery must match for {forced_mode:?} and fan {fan_power_w} W; got {:.3} W",
                ports.thermal[0].sensible_gain_w
            );
        }
    }
}

/// A multi-speed ideal request brackets across a zero-capacity low stage and
/// a positive high stage. Preview, the solved-request predicate, and the step
/// must agree on the blended delivery instead of reporting the low stage's
/// zero curve.
#[test]
fn heat_pump_zero_low_stage_brackets_into_positive_high_stage() {
    use hares_equipment::hvac::SpeedControlMode;

    let cfg = EquipmentConfig::from_typed(
        "ashp_selected_zero_stage".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
                stage_heating_eirs: Some(vec![0.35, 0.35]),
                backup_capacity_w: Some(0.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 2,
                speed_control_mode: Some(SpeedControlMode::TwoSpeedTime),
                capacity_biquadratic_coeffs: Some("[[1,0,0,0.1,0,0],[1,0,0,0,0,0]]".to_string()),
                eir_biquadratic_coeffs: Some("[[1,0,0,0,0,0],[1,0,0,0,0,0]]".to_string()),
                setpoint: HvacSetpointConfig::default(),
                ..Default::default()
            },
            hp_lockout_temp_c: Some(-100.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(18.0, 300);
    env.weather.outdoor_temp_c = -20.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    for _ in 0..2 {
        eq.prepare_control(&env);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    }

    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    let delivered_w = ports.thermal[0].sensible_gain_w;
    assert_eq!(
        (preview, has_delivery, delivered_w.abs() > 1.0),
        (true, true, true),
        "the zero low stage must bracket into the positive high stage; got {delivered_w:.3} W"
    );
    assert!(
        (delivered_w - 5_000.0).abs() < 1.0,
        "halfway up the zero-to-positive ladder must deliver the request; got {delivered_w:.3} W"
    );
}

/// Reverse-cycle defrost deliberately delivers no coil heat, but any indoor
/// fan heat remains real space-conditioning delivery. Preview and the solved
/// request must match the thermal port on entry, active, and exit steps.
#[test]
fn heat_pump_reverse_cycle_defrost_delivery_follows_fan_heat() {
    for fan_power_w in [0.0, 300.0] {
        let cfg = ashp_reverse_cycle_defrost_config(fan_power_w);
        for forced_mode in [None, Some(OperatingMode::HeatingHP)] {
            let mut env = env_with_timestep(18.0, 60);
            env.weather.outdoor_temp_c = -5.0;
            env.weather.outdoor_humidity_ratio = 0.005;
            env.weather.outdoor_wet_bulb_c = -6.0;
            let mut eq = EquipmentRegistry::new()
                .create("ASHP Heater", cfg.clone())
                .unwrap();
            eq.init(&cfg, &env).unwrap();
            if let Some(mode) = forced_mode {
                eq.apply_control(&ControlSignal::ModeOverride { mode })
                    .unwrap();
            }

            let expected_during_defrost = fan_power_w > 0.0;
            let mut entry_seen = false;
            let mut active_seen = false;
            let mut exit_seen = false;
            for _ in 0..200 {
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 5_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.prepare_control(&env);
                let before = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
                let preview = eq.preview_hvac_call(&env);
                let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
                eq.update_control(&env);
                let mut ports = ports_for_zone1();
                eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
                let after = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
                // The committing pass keys the coil's zeroing on the post-advance
                // state: a step that ends in defrost (`after`) delivers no coil
                // heat, while the exit step (`before && !after`) leaves defrost
                // and delivers. The prepared reads must anticipate both.
                if after {
                    let delivered_w = ports.thermal[0].sensible_gain_w;
                    assert_eq!(
                        (preview, has_delivery, delivered_w.abs() > 1.0),
                        (
                            expected_during_defrost,
                            expected_during_defrost,
                            expected_during_defrost
                        ),
                        "defrost delivery must follow fan heat across preview, predicate, and step (fan={fan_power_w} W, before={before}); delivered {delivered_w:.3} W"
                    );
                    entry_seen |= !before;
                    active_seen |= before;
                } else if before {
                    let delivered_w = ports.thermal[0].sensible_gain_w;
                    assert_eq!(
                        (preview, has_delivery, delivered_w.abs() > 1.0),
                        (true, true, true),
                        "the defrost-exit step must deliver across preview, predicate, and step; delivered {delivered_w:.3} W"
                    );
                    exit_seen = true;
                }
            }
            assert!(
                entry_seen,
                "the fixture must reach the accumulating-to-defrosting entry step"
            );
            assert!(
                active_seen,
                "the fixture must hold an active reverse-cycle defrost step"
            );
            assert!(exit_seen, "the fixture must reach the defrost-exit step");
        }
    }
}

/// An active defrost event keeps ownership of the coil when outdoor weather
/// crosses the activation threshold. Preview and staging must predict the
/// continuing event so backup, not a phantom compressor call, serves the load.
#[test]
fn heat_pump_defrost_continues_when_weather_warms_mid_event() {
    let base = ashp_reverse_cycle_defrost_config(0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(8_000.0);
    typed.er_lockout_temp_c = Some(100.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    enter_discrete_defrost(&mut *eq, &mut env, 5_000.0);

    env.current_time += ChronoDuration::seconds(60);
    env.weather.outdoor_temp_c = 8.0;
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::HeatingHPAndER,
        "the continuing event leaves no compressor heat, so backup must engage"
    );
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(eq.telemetry().get(tk::DEFROST_CYCLE_STATE), Some(1.0));
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert!(
        eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0) > 0.0,
        "the continuing reverse-cycle event must still meter compressor draw"
    );
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(5_000.0));
}

/// Discrete resistive defrost heat counts as delivery without backup and
/// reduces the residual when backup is configured, rather than stacking on top
/// of a full-request element call.
#[test]
fn heat_pump_resistive_defrost_heat_reduces_backup_residual() {
    for (backup_w, request_w, expected_w, expected_mode) in [
        (8_000.0, 5_000.0, 5_000.0, OperatingMode::HeatingHPAndER),
        (0.0, 5_000.0, 500.0, OperatingMode::HeatingHP),
        (8_000.0, 500.0, 500.0, OperatingMode::HeatingHP),
    ] {
        let base = ashp_reverse_cycle_defrost_config(0.0);
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.backup_capacity_w = Some(backup_w);
        typed.er_lockout_temp_c = Some(100.0);
        typed.defrost.strategy = hares_equipment::DefrostStrategy::Resistive;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = 0.5;
        let cfg = EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed)
            .unwrap();
        let mut env = env_with_timestep(18.0, 60);
        env.weather.outdoor_temp_c = -5.0;
        env.weather.outdoor_humidity_ratio = 0.005;
        env.weather.outdoor_wet_bulb_c = -6.0;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();

        enter_discrete_defrost(&mut *eq, &mut env, request_w);

        env.current_time += ChronoDuration::seconds(60);
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        assert!(
            eq.preview_hvac_call(&env),
            "resistive defrost heat must preview delivery with backup {backup_w} W"
        );
        assert!(eq.ideal_capacity_has_delivery(&env, 21.0, request_w));
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        assert_eq!(
            eq.telemetry().get(tk::ER_CAPACITY_W),
            Some(expected_w),
            "backup {backup_w} W must fill only the residual after 500 W of defrost heat"
        );
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(expected_mode),
            "a zero backup residual must not report combined operation"
        );
    }
}

/// Shedding backup under a power limit preserves the resistive-defrost zone
/// share and its telemetry instead of deleting it with the backup heat.
#[test]
fn heat_pump_power_limit_sheds_backup_without_deleting_defrost_heat() {
    let base = ashp_reverse_cycle_defrost_config(0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(8_000.0);
    typed.er_lockout_temp_c = Some(100.0);
    typed.defrost.strategy = hares_equipment::DefrostStrategy::Resistive;
    typed.defrost.resistive_defrost_capacity_w = 1_000.0;
    typed.defrost.resistive_defrost_zone_fraction = 0.5;
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    enter_discrete_defrost(&mut *eq, &mut env, 5_000.0);

    env.current_time += ChronoDuration::seconds(60);
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 2_000.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    eq.update_control(&env);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    assert_eq!(ports.thermal[0].sensible_gain_w, 500.0);
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(500.0));
    assert_eq!(eq.telemetry().get(tk::BACKUP_ER_KW), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(1_000.0));
}

/// Reverse-cycle defrost draw counts against the backup element's power cap
/// in the delivery predicates, just as it does in the committing step.
#[test]
fn heat_pump_reverse_cycle_defrost_prices_backup_power_limit() {
    fn run(power_limit_w: Option<f64>, forced: bool) -> (bool, bool, f64, f64) {
        let base = ashp_reverse_cycle_defrost_config(0.0);
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.er_lockout_temp_c = Some(100.0);
        let cfg = EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed)
            .unwrap();
        let mut env = env_with_timestep(18.0, 60);
        env.weather.outdoor_temp_c = -5.0;
        env.weather.outdoor_humidity_ratio = 0.005;
        env.weather.outdoor_wet_bulb_c = -6.0;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        enter_discrete_defrost(&mut *eq, &mut env, 5_000.0);

        env.current_time += ChronoDuration::seconds(60);
        if let Some(max_power_w) = power_limit_w {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        if forced {
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::HeatingHPAndER,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let preview = eq.preview_hvac_call(&env);
        let predicate = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (
            preview,
            predicate,
            eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0),
            eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
        )
    }

    let (_, _, uncapped_er_w, event_draw_w) = run(None, false);
    assert_eq!(uncapped_er_w, 5_000.0);
    assert!(event_draw_w > 0.0);
    let cap_w = 5_000.0 + 0.5 * event_draw_w;
    for forced in [false, true] {
        let (preview, predicate, er_w, _) = run(Some(cap_w), forced);
        assert_eq!(er_w, 0.0, "the cap must shed backup after pricing defrost");
        assert!(
            !preview && !predicate,
            "the delivery reads must predict the shed (forced={forced}): \
             preview={preview}, predicate={predicate}"
        );
    }
}

/// Continuous defrost power also counts against the backup cap when the
/// frost-derated coil delivers no heat.
#[test]
fn heat_pump_continuous_defrost_prices_backup_power_limit() {
    fn run(power_limit_w: Option<f64>, minisplit: bool) -> (bool, bool, f64, f64, f64, f64, f64) {
        let base = ashp_heater_lockout_config("ashp_continuous_defrost_cap", 8_000.0, -100.0, 0.0);
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.common.is_mini_split = minisplit;
        typed.er_lockout_temp_c = Some(100.0);
        typed.defrost.control = hares_equipment::DefrostControl::Timed;
        typed.defrost.strategy = hares_equipment::DefrostStrategy::ReverseCycle;
        typed.defrost.defrost_discrete_cycle = false;
        let class = if minisplit {
            "MSHP Heater"
        } else {
            "ASHP Heater"
        };
        let cfg = EquipmentConfig::from_typed(base.name.clone(), class.to_string(), typed).unwrap();
        let mut env = env_with_timestep(18.0, 900);
        env.weather.outdoor_temp_c = -5.0;
        env.weather.outdoor_humidity_ratio = 0.011;
        env.weather.outdoor_wet_bulb_c = -6.0;
        let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        if let Some(max_power_w) = power_limit_w {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        let preview = eq.preview_hvac_call(&env);
        let predicate = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        (
            preview,
            predicate,
            eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0),
            eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0),
            eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
            eq.telemetry().get(tk::PAN_HEATER_KW).unwrap_or(0.0),
            eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
        )
    }

    let (_, _, hp_w, uncapped_er_w, defrost_draw_w, _, _) = run(None, false);
    assert_eq!(hp_w, 0.0, "the timed frost derate must zero the coil");
    assert_eq!(uncapped_er_w, 5_000.0);
    assert!(defrost_draw_w > 0.0);
    let cap_w = 5_000.0 + 0.5 * defrost_draw_w;
    let (preview, predicate, _, er_w, _, _, _) = run(Some(cap_w), false);
    assert_eq!(er_w, 0.0, "the cap must shed backup after pricing defrost");
    assert!(
        !preview && !predicate,
        "the delivery reads must predict the shed: preview={preview}, predicate={predicate}"
    );

    let (_, _, _, _, _, pan_draw_w, electric_w) = run(None, true);
    assert!(pan_draw_w > 0.0, "the mini-split pan heater must be active");
    let cap_w = electric_w - 0.5 * pan_draw_w;
    let (preview, predicate, _, er_w, _, _, _) = run(Some(cap_w), true);
    assert_eq!(er_w, 0.0, "the cap must include the pan heater draw");
    assert!(
        !preview && !predicate,
        "the delivery reads must include the pan heater: preview={preview}, \
         predicate={predicate}"
    );
}

/// Continuous defrost delivery agrees with commit across power-limit boundaries.
#[test]
fn heat_pump_continuous_defrost_delivery_matches_commit_across_power_limits() {
    for control in [
        hares_equipment::DefrostControl::OnDemand,
        hares_equipment::DefrostControl::Timed,
    ] {
        for strategy in [
            hares_equipment::DefrostStrategy::ReverseCycle,
            hares_equipment::DefrostStrategy::Resistive,
        ] {
            let mut saw_delivery = false;
            let mut saw_shed = false;
            for power_limit_w in [500.0, 1_000.0, 1_250.0, 2_000.0, 4_000.0, 1_000_000.0] {
                let base =
                    ashp_heater_lockout_config("ashp_continuous_defrost", 8_000.0, -100.0, 300.0);
                let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
                typed.defrost.control = control;
                typed.defrost.strategy = strategy;
                typed.defrost.resistive_defrost_capacity_w = 1_000.0;
                typed.defrost.resistive_defrost_zone_fraction = 0.5;
                let cfg = EquipmentConfig::from_typed(
                    base.name.clone(),
                    "ASHP Heater".to_string(),
                    typed,
                )
                .unwrap();
                let mut env = env_with_timestep(18.0, 900);
                env.weather.outdoor_temp_c = 0.0;
                let mut eq = EquipmentRegistry::new()
                    .create("ASHP Heater", cfg.clone())
                    .unwrap();
                eq.init(&cfg, &env).unwrap();
                eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
                    .unwrap();
                eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
                    .unwrap();
                eq.apply_control(&ControlSignal::PowerLimit {
                    max_power_w: power_limit_w,
                    ramp_rate_w_per_s: None,
                })
                .unwrap();
                eq.prepare_control(&env);
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 4_500.0,
                    degraded: false,
                })
                .unwrap();
                let preview = eq.preview_hvac_call(&env);
                let predicate = eq.ideal_capacity_has_delivery(&env, 21.0, 4_500.0);
                eq.update_control(&env);
                let mut ports = ports_for_zone1();
                eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
                let delivered = ports.thermal[0].sensible_gain_w.abs() > 1.0;
                saw_delivery |= delivered;
                saw_shed |= !delivered;
                assert_eq!(
                    (preview, predicate, delivered),
                    (delivered, delivered, delivered),
                    "{control:?} {strategy:?} at {power_limit_w} W: preview={preview}, \
                     predicate={predicate}, delivered={} W",
                    ports.thermal[0].sensible_gain_w
                );
            }
            assert!(
                saw_delivery && saw_shed,
                "{control:?} {strategy:?} must exercise both delivery and shedding"
            );
        }
    }
}

/// Defrost pricing in the delivery preview follows the committing part-load
/// draw: a part-load request and a backup-sharing saturated request both agree
/// with commit, and a cap equal to the committing draw is not rejected from a
/// saturated preview.
#[test]
fn heat_pump_defrost_preview_prices_part_load_and_backup_draw() {
    fn run(request_w: f64, power_limit_w: Option<f64>) -> (bool, f64, f64, f64) {
        let base = ashp_heater_lockout_config("ashp_defrost_cap", 8_000.0, -100.0, 0.0);
        let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
        typed.er_lockout_temp_c = Some(100.0);
        typed.er_setpoint_offset_c = Some(0.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.backup_fuel = Some(hares_types::FuelType::Electric);
        typed.common.setpoint.heating_setpoint_c = Some(21.0);
        typed.defrost.control = hares_equipment::DefrostControl::Timed;
        typed.defrost.strategy = hares_equipment::DefrostStrategy::ReverseCycle;
        typed.defrost.defrost_discrete_cycle = false;
        typed.common.capacity_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        typed.common.eir_biquadratic_coeffs = Some("[[1,0,0,0,0,0]]".to_string());
        let cfg = EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed)
            .unwrap();
        let mut env = env_with_timestep(20.5, 60);
        env.weather.outdoor_temp_c = 0.0;
        env.weather.outdoor_humidity_ratio = 0.003;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        let mut prime_env = env.clone();
        prime_env.zones[0].temperature_c = 20.0;
        eq.update_control(&prime_env);
        env.current_time += ChronoDuration::seconds(60);
        if let Some(max_power_w) = power_limit_w {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: request_w,
            degraded: false,
        })
        .unwrap();
        let preview = eq.preview_hvac_call(&env);
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        (
            preview,
            ports.thermal[0].sensible_gain_w,
            eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0),
            eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(0.0),
        )
    }

    // Part-load request: the preview must price the actual PLR, not saturated draw.
    let (preview, heat_w, electric_w, part_load_ratio) = run(4_000.0, None);
    assert!(
        preview && heat_w > 0.0,
        "the uncapped part-load call must preview and deliver: preview={preview}, \
         heat={heat_w} W, electric={electric_w} W"
    );
    assert!(
        part_load_ratio > 0.0 && part_load_ratio < 1.0,
        "the part-load fixture must run below full compressor capacity, got PLR={part_load_ratio}"
    );
    assert!(electric_w > 0.0);
    let (capped_preview, capped_heat_w, capped_electric_w, _) = run(4_000.0, Some(electric_w));
    assert!(
        capped_preview,
        "a cap equal to the committing draw must not be rejected from a saturated preview"
    );
    assert_eq!(capped_heat_w, heat_w);
    assert_eq!(capped_electric_w, electric_w);

    // Backup-sharing request: HP saturated, ER fills the residual, and the
    // cap at the committing draw stays accepted.
    let (backup_preview, backup_heat_w, backup_electric_w, _) = run(18_000.0, None);
    assert!(
        backup_preview && backup_heat_w > 0.0,
        "the backup-sharing call must preview and deliver: preview={backup_preview}, \
         heat={backup_heat_w} W, electric={backup_electric_w} W"
    );
    assert!(
        backup_electric_w > 8_000.0,
        "the compressor and backup must both draw in this fixture: \
         heat={backup_heat_w} W, electric={backup_electric_w} W"
    );
    let (backup_capped_preview, backup_capped_heat_w, backup_capped_electric_w, _) =
        run(18_000.0, Some(backup_electric_w));
    assert!(backup_capped_preview);
    assert_eq!(backup_capped_heat_w, backup_heat_w);
    assert_eq!(backup_capped_electric_w, backup_electric_w);
}

/// An HP lockout suppresses the defrost element as well as the compressor, so
/// its draw must not make the delivery predicate shed an ER-only call.
#[test]
fn heat_pump_hp_lockout_excludes_defrost_draw_from_backup_power_limit() {
    let base = ashp_reverse_cycle_defrost_config(0.0);
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(8_000.0);
    typed.hp_lockout_temp_c = Some(-10.0);
    typed.er_lockout_temp_c = Some(100.0);
    typed.defrost.strategy = hares_equipment::DefrostStrategy::Resistive;
    typed.defrost.resistive_defrost_capacity_w = 1_000.0;
    typed.defrost.resistive_defrost_zone_fraction = 0.0;
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    enter_discrete_defrost(&mut *eq, &mut env, 5_000.0);

    env.current_time += ChronoDuration::seconds(60);
    env.weather.outdoor_temp_c = -20.0;
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 5_500.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    assert!(eq.preview_hvac_call(&env));
    assert!(eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0));
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(5_000.0));
    assert_eq!(eq.telemetry().get(tk::ELECTRIC_KW), Some(5_000.0));
}

/// A fully curtailed compressor does not accumulate frost or enter defrost.
#[test]
fn heat_pump_zero_compressor_delivery_does_not_accumulate_frost() {
    for use_duty_cycle in [false, true] {
        let cfg = ashp_reverse_cycle_defrost_config(0.0);
        let mut env = env_with_timestep(18.0, 60);
        env.weather.outdoor_temp_c = -5.0;
        env.weather.outdoor_humidity_ratio = 0.005;
        env.weather.outdoor_wet_bulb_c = -6.0;
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .unwrap();
        eq.init(&cfg, &env).unwrap();
        if use_duty_cycle {
            eq.apply_control(&ControlSignal::DutyCycle {
                on_fraction: 0.0,
                period_s: None,
                component: None,
            })
            .unwrap();
        } else {
            eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
                .unwrap();
        }

        for _ in 0..20 {
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
            eq.update_control(&env);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            assert_eq!(
                eq.telemetry().get(tk::DEFROST_CYCLE_STATE),
                Some(0.0),
                "zero compressor delivery must not enter defrost (duty cycle={use_duty_cycle})"
            );
            assert_eq!(
                eq.telemetry().get(tk::DEFROST_ACCUMULATED_FROST_S),
                Some(0.0),
                "zero compressor delivery must not accumulate frost (duty cycle={use_duty_cycle})"
            );
            env.current_time += ChronoDuration::seconds(60);
        }

        if use_duty_cycle {
            eq.apply_control(&ControlSignal::DutyCycle {
                on_fraction: 1.0,
                period_s: None,
                component: None,
            })
            .unwrap();
        } else {
            eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 1.0 })
                .unwrap();
        }
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.telemetry().get(tk::DEFROST_CYCLE_STATE),
            Some(0.0),
            "restoring the compressor must start a fresh accumulation phase"
        );
    }
}

/// Frost accumulated before an off step still triggers on the next heating
/// call. Prepared reads must anticipate that entry from the tracker and current
/// call, not from the previous step's `Off` mode.
#[test]
fn heat_pump_defrost_entry_after_an_off_step_suppresses_zero_fan_delivery() {
    let cfg = ashp_reverse_cycle_defrost_config(0.0);
    let mut env = env_with_timestep(18.0, 60);
    env.weather.outdoor_temp_c = -5.0;
    env.weather.outdoor_humidity_ratio = 0.005;
    env.weather.outdoor_wet_bulb_c = -6.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();

    let mut reached_entry = false;
    for _ in 0..200 {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.prepare_control(&env);
        let accumulating = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(0.0);
        if accumulating && !eq.preview_hvac_call(&env) {
            // Hold the would-be entry step off. With no compressor run, the
            // tracker remains poised at the same accumulating boundary.
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            })
            .unwrap();
            eq.prepare_control(&env);
            eq.update_control(&env);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            assert_eq!(eq.telemetry().get(tk::DEFROST_CYCLE_STATE), Some(0.0));

            eq.apply_control(&ControlSignal::ModeOverrideRelease)
                .unwrap();
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 5_000.0,
                degraded: false,
            })
            .unwrap();
            eq.prepare_control(&env);
            let preview = eq.preview_hvac_call(&env);
            let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
            assert_eq!(eq.update_control(&env), OperatingMode::HeatingHP);
            let mut ports = ports_for_zone1();
            eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
            let entered = eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0);
            let delivered_w = ports.thermal[0].sensible_gain_w;
            assert_eq!(
                (preview, has_delivery, entered, delivered_w.abs() > 1.0),
                (false, false, true, false),
                "the first call after an off step must anticipate defrost entry; delivered {delivered_w:.3} W"
            );
            reached_entry = true;
            break;
        }
        eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    }
    assert!(reached_entry, "the fixture must reach a defrost boundary");
}

/// A tolerated step failure must not extend the actor's one-step forced-off:
/// after the failure clears, the next control pass must recover the unit's
/// call rather than staying `Off`.
#[test]
fn ideal_hvac_forced_off_clears_on_a_failed_step() {
    let cfg = ideal_hvac_config("ideal_failed_step", IdealCapacityModeConfig::Off);
    let mut eq = EquipmentRegistry::new()
        .create("Ideal HVAC", cfg.clone())
        .unwrap();
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).unwrap();

    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Off,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::Off);

    // The step fails: the served zone is missing from the environment.
    let mut missing = env_with_zone_temp(18.0);
    missing.zones.clear();
    let mut ports = PortSlots::default();
    assert!(
        eq.step(&missing, Duration::from_secs(300), &mut ports)
            .is_err(),
        "a missing served zone must fail the step"
    );

    // The one-step forced-off must not survive the failed step.
    eq.prepare_control(&env);
    assert_eq!(
        eq.update_control(&env),
        OperatingMode::Heating,
        "the failed step must clear the step-local forced-off"
    );
}

/// A setpoint increase arms the ER hard lockout in the committing pass. The
/// prepared preview and delivery predicate must anticipate that decision rather
/// than reporting backup heat from the previous step's unlocked state.
#[test]
fn heat_pump_preview_tracks_er_lockout_transitions() {
    let cfg = EquipmentConfig::from_typed(
        "ashp_setpoint_lockout".to_string(),
        "ASHP Heater".to_string(),
        HeatPumpHeaterConfig {
            reject_unknown_keys: RejectUnknownKeys,
            common: HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                zone_id: Some(1),
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(5_000.0),
                fan_power_w: Some(0.0),
                number_of_speeds: 1,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(18.0),
                    cooling_setpoint_c: Some(26.0),
                    ..Default::default()
                },
                ..Default::default()
            },
            hp_lockout_temp_c: Some(10.0),
            er_lockout_temp_c: Some(100.0),
            er_hard_lockout_time_s: Some(300.0),
            er_setpoint_offset_c: Some(0.0),
            ..Default::default()
        },
    )
    .unwrap();
    let mut env = env_with_timestep(16.0, 300);
    env.weather.outdoor_temp_c = 0.0;
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: Some(26.0),
        deadband_c: None,
    })
    .unwrap();

    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    let committed = eq.update_control(&env);
    let committed_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    assert_eq!(
        (preview, has_delivery, committed_delivery, committed),
        (false, false, false, OperatingMode::Off),
        "the new setpoint must lock ER out of the preview, prepared predicate, post-commit predicate, and commit"
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w.abs() < 1e-9,
        "the locked-out unit must deliver no heat; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );

    // At the next step the hard lockout and its default soft timeout expire.
    // A falling zone releases the soft latch, so the prepared reads must also
    // anticipate the release rather than suppressing the now-eligible ER call.
    env.current_time += ChronoDuration::seconds(300);
    env.zones[0].temperature_c = 15.0;
    eq.prepare_control(&env);
    let preview = eq.preview_hvac_call(&env);
    let has_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    let committed = eq.update_control(&env);
    let committed_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 5_000.0);
    assert_eq!(
        (preview, has_delivery, committed_delivery, committed),
        (true, true, true, OperatingMode::HeatingER),
        "the expired hard and soft lockouts must release in the preview, prepared predicate, post-commit predicate, and commit"
    );

    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(300), &mut ports).unwrap();
    assert!(
        ports.thermal[0].sensible_gain_w > 1.0,
        "the released ER call must deliver heat; got {:.3} W",
        ports.thermal[0].sensible_gain_w
    );
}

/// A zero ideal-capacity request under a non-heating mode override (such as
/// `Standby`) must hold a simple heating unit off rather than preserving a
/// thermostat heating call.
#[test]
fn non_heating_mode_override_with_zero_ideal_request_holds_off() {
    use hares_equipment::{ElectricBaseboardConfig, hvac::baseboard::ElectricBaseboard};

    let cfg = EquipmentConfig::from_typed(
        "Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let env = env_with_zone_temp(18.0);
    let mut eq = ElectricBaseboard::new(cfg.clone());
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Standby,
    })
    .unwrap();
    let _ = eq.update_control(&env);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(
        ports.thermal[0].sensible_gain_w, 0.0,
        "a zero ideal request under a non-heating override must hold the unit off"
    );
}

/// A forced ER-only heat pump with a zero ideal-capacity request must deliver
/// its full rated backup capacity rather than sizing backup to a zero residual.
#[test]
fn forced_er_only_with_zero_ideal_request_delivers_rated_backup() {
    let base = ashp_heater_preview_config("ashp_forced_er_zero_request");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(6_000.0);
    typed.common.backup_eir = Some(1.0);
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let env = env_with_zone_temp(18.0);
    let mut eq = EquipmentRegistry::new()
        .create("ASHP Heater", cfg.clone())
        .unwrap();
    eq.init(&cfg, &env).unwrap();
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingER,
    })
    .unwrap();
    assert_eq!(eq.update_control(&env), OperatingMode::HeatingER);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    let mut ports = ports_for_zone1();
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert!(
        (ports.thermal[0].sensible_gain_w - 6_000.0).abs() < 1e-6,
        "forced ER-only should deliver rated backup capacity with zero ideal request, got {}",
        ports.thermal[0].sensible_gain_w
    );
}

/// When a heating unit is forced on and receives a zero solved ideal capacity,
/// `ideal_capacity_has_delivery` must agree with the committing path and report
/// positive delivery.
#[test]
fn forced_heating_zero_ideal_capacity_predicate_matches_delivery() {
    use hares_equipment::{ElectricBaseboardConfig, hvac::baseboard::ElectricBaseboard};

    let env = env_with_zone_temp(24.0);

    let bb_cfg = EquipmentConfig::from_typed(
        "Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let mut bb = ElectricBaseboard::new(bb_cfg.clone());
    bb.init(&bb_cfg, &env).unwrap();
    bb.prepare_control(&env);
    bb.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Heating,
    })
    .unwrap();
    bb.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    let _ = bb.update_control(&env);
    assert!(
        bb.ideal_capacity_has_delivery(&env, 21.0, 0.0),
        "forced-heating baseboard must report delivery at zero solved capacity"
    );

    let base = ashp_heater_preview_config("ashp_forced_zero_predicate");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(6_000.0);
    typed.common.backup_eir = Some(1.0);
    let hp_cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();
    let mut hp = EquipmentRegistry::new()
        .create("ASHP Heater", hp_cfg.clone())
        .unwrap();
    hp.init(&hp_cfg, &env).unwrap();
    hp.prepare_control(&env);
    hp.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::HeatingER,
    })
    .unwrap();
    hp.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 0.0,
        degraded: false,
    })
    .unwrap();
    let _ = hp.update_control(&env);
    assert!(
        hp.ideal_capacity_has_delivery(&env, 21.0, 0.0),
        "forced-heating heat pump must report delivery at zero solved capacity"
    );
}

/// A dynamic-duct furnace under a forced heating override with an arrived zero
/// ideal-capacity request must preview positive delivery to match the
/// committing path.
#[test]
fn dynamic_furnace_forced_heating_zero_ideal_request_previews_delivery() {
    use hares_equipment::GasFurnaceConfig;
    use hares_types::ZoneState;

    let ducts = DuctConfig {
        duct_zone_id: Some(2),
        duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
        duct_house_volume_m3: Some(500.0),
        duct_supply_leakage_frac: Some(0.05),
        duct_return_leakage_frac: Some(0.03),
        duct_supply_ua_w_k: Some(20.0),
        duct_return_ua_w_k: Some(10.0),
        duct_supply_area_m2: Some(20.0),
        duct_return_area_m2: Some(10.0),
        duct_supply_r_m2_k_w: Some(1.0),
        duct_return_r_m2_k_w: Some(1.0),
        ..DuctConfig::default()
    };
    let configs = [
        (
            "Gas Furnace",
            EquipmentConfig::from_typed(
                "GF dynamic".to_string(),
                "Gas Furnace".to_string(),
                GasFurnaceConfig {
                    design_airflow_m3_s: None,
                    afue: 0.8,
                    capacity_w: 10_000.0,
                    fan_power_w: Some(300.0),
                    zone_id: Some(1),
                    ducts: ducts.clone(),
                    ..GasFurnaceConfig::default()
                },
            )
            .unwrap(),
        ),
        (
            "Electric Furnace",
            EquipmentConfig::from_typed(
                "EF dynamic".to_string(),
                "Electric Furnace".to_string(),
                ElectricFurnaceConfig {
                    design_airflow_m3_s: None,
                    eir: 1.0,
                    capacity_w: 10_000.0,
                    fan_power_w: Some(300.0),
                    zone_id: Some(1),
                    ducts,
                    ..ElectricFurnaceConfig::default()
                },
            )
            .unwrap(),
        ),
    ];

    let mut env = env_with_zone_temp(18.0);
    env.weather.outdoor_temp_c = -5.0;
    env.zones.push(ZoneState {
        id: ZoneId(2),
        temperature_c: 5.0,
        humidity_ratio: 0.004,
        volume_m3: 80.0,
    });
    let context = hares_physics::duct_model::DuctStepContext {
        raw_infiltration_m3_s: 0.03,
        mechanical_supply_m3_s: 0.02,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
    };

    for (class, cfg) in configs {
        let mut eq = EquipmentRegistry::new().create(class, cfg.clone()).unwrap();
        eq.init(&cfg, &env).unwrap();
        eq.set_duct_step_context(context);
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Heating,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: false,
        })
        .unwrap();

        let preview = eq.preview_hvac_call(&env);
        eq.update_control(&env);
        let predicts_delivery = eq.ideal_capacity_has_delivery(&env, 21.0, 0.0);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        let delivered_w = eq.core_output().flows.thermal_output_w.unwrap_or(0.0);
        assert!(
            delivered_w > 0.0,
            "{class}: forced heating with zero ideal request must commit positive delivery, got {delivered_w} W"
        );
        assert!(
            preview,
            "{class}: dynamic-duct preview must agree with forced-heating zero-request delivery ({delivered_w} W)"
        );
        assert!(
            predicts_delivery,
            "{class}: dynamic-duct delivery predicate must agree with forced-heating zero-request delivery ({delivered_w} W)"
        );
    }
}
fn forced_mode_ducts() -> DuctConfig {
    DuctConfig {
        duct_zone_id: Some(2),
        duct_zone_type: Some("vent_crawlspace_ins_floor_wall".to_string()),
        duct_house_volume_m3: Some(500.0),
        duct_supply_leakage_frac: Some(0.05),
        duct_return_leakage_frac: Some(0.03),
        duct_supply_ua_w_k: Some(20.0),
        duct_return_ua_w_k: Some(10.0),
        duct_supply_area_m2: Some(20.0),
        duct_return_area_m2: Some(10.0),
        duct_supply_r_m2_k_w: Some(1.0),
        duct_return_r_m2_k_w: Some(1.0),
        ..DuctConfig::default()
    }
}

/// Every simple-heating family follows one forced-mode delivery contract across
/// absent, zero, wrong-sign, and positive ideal requests, and holds off under
/// non-heating overrides. Dynamic-duct furnaces use the same contract.
#[test]
fn forced_mode_delivery_contract_across_simple_heating_families() {
    use hares_equipment::{
        ElectricBaseboardConfig, ElectricBoilerConfig, GasBoilerConfig, GasFurnaceConfig,
    };
    use hares_types::{FluidType, FuelType};

    let dynamic_ducts = forced_mode_ducts();
    let baseboard = EquipmentConfig::from_typed(
        "Baseboard".to_string(),
        "Electric Baseboard".to_string(),
        ElectricBaseboardConfig {
            equipment_id: None,
            zone_id: Some(1),
            capacity_w: 3_000.0,
            eir: 1.0,
            fraction_load_served: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();
    let electric_boiler = EquipmentConfig::from_typed(
        "Electric Boiler".to_string(),
        "Electric Boiler".to_string(),
        ElectricBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            eir: 1.0,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            flow_rate_kg_s: 0.5,
            return_temp_c: 40.0,
            fluid_type: FluidType::Water,
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            secondary_pf: None,
        },
    )
    .unwrap();
    let gas_boiler = EquipmentConfig::from_typed(
        "Gas Boiler".to_string(),
        "Gas Boiler".to_string(),
        GasBoilerConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: Some(1),
            capacity_w: 10_000.0,
            afue: 0.8,
            flow_rate_kg_s: 0.5,
            return_temp_c: 70.0,
            fluid_type: FluidType::Water,
            fan_power_w: None,
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig::default(),
            condensing: false,
            ..Default::default()
        },
    )
    .unwrap();
    let electric_furnace = electric_furnace_config("ef_forced_contract");
    let gas_furnace = EquipmentConfig::from_typed(
        "Gas Furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            capacity_w: 10_000.0,
            afue: 0.8,
            fuel_type: FuelType::Gas,
            zone_id: Some(1),
            fan_power_w: Some(0.0),
            ..GasFurnaceConfig::default()
        },
    )
    .unwrap();
    let gas_furnace_dynamic = EquipmentConfig::from_typed(
        "Gas Furnace Dynamic".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            capacity_w: 10_000.0,
            afue: 0.8,
            fuel_type: FuelType::Gas,
            zone_id: Some(1),
            fan_power_w: Some(300.0),
            ducts: dynamic_ducts.clone(),
            ..GasFurnaceConfig::default()
        },
    )
    .unwrap();
    let electric_furnace_dynamic = EquipmentConfig::from_typed(
        "Electric Furnace Dynamic".to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            capacity_w: 10_000.0,
            eir: 1.0,
            zone_id: Some(1),
            fan_power_w: Some(300.0),
            ducts: dynamic_ducts,
            ..ElectricFurnaceConfig::default()
        },
    )
    .unwrap();

    let cases: [(&str, &str, &EquipmentConfig, bool); 7] = [
        ("baseboard", "Electric Baseboard", &baseboard, false),
        (
            "electric_boiler",
            "Electric Boiler",
            &electric_boiler,
            false,
        ),
        ("gas_boiler", "Gas Boiler", &gas_boiler, false),
        (
            "electric_furnace",
            "Electric Furnace",
            &electric_furnace,
            false,
        ),
        ("gas_furnace", "Gas Furnace", &gas_furnace, false),
        (
            "gas_furnace_dynamic",
            "Gas Furnace",
            &gas_furnace_dynamic,
            true,
        ),
        (
            "electric_furnace_dynamic",
            "Electric Furnace",
            &electric_furnace_dynamic,
            true,
        ),
    ];
    let scenarios: [(&str, OperatingMode, Option<f64>, bool); 6] = [
        ("absent_request", OperatingMode::Heating, None, true),
        ("zero_request", OperatingMode::Heating, Some(0.0), true),
        (
            "wrong_sign_request",
            OperatingMode::Heating,
            Some(-3_000.0),
            true,
        ),
        (
            "positive_request",
            OperatingMode::Heating,
            Some(4_000.0),
            true,
        ),
        (
            "standby_zero_request",
            OperatingMode::Standby,
            Some(0.0),
            false,
        ),
        (
            "cooling_zero_request",
            OperatingMode::Cooling,
            Some(0.0),
            false,
        ),
    ];

    for (label, class, cfg, dynamic) in cases {
        for (scenario, mode, request, expect_delivery) in scenarios {
            let mut env = env_with_zone_temp(18.0);
            if dynamic {
                env.zones.push(hares_types::ZoneState {
                    id: ZoneId(2),
                    temperature_c: 5.0,
                    humidity_ratio: 0.004,
                    volume_m3: 80.0,
                });
            }
            let mut eq = EquipmentRegistry::new()
                .create(class, cfg.clone())
                .expect("equipment created");
            eq.init(cfg, &env).expect("equipment initializes");
            if dynamic {
                eq.set_duct_step_context(hares_physics::duct_model::DuctStepContext {
                    raw_infiltration_m3_s: 0.03,
                    mechanical_supply_m3_s: 0.02,
                    mechanical_exhaust_m3_s: 0.02,
                    mechanical_direction:
                        hares_physics::duct_model::MechanicalVentilationDirection::Balanced,
                });
            }
            eq.prepare_control(&env);
            eq.apply_control(&ControlSignal::ModeOverride { mode })
                .expect("mode override accepted");
            if let Some(capacity_w) = request {
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w,
                    degraded: false,
                })
                .expect("ideal request accepted");
            }
            let _ = eq.update_control(&env);
            let mut ports = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(60), &mut ports)
                .expect("step succeeds");
            let delivered_w = eq.core_output().flows.thermal_output_w.unwrap_or(0.0);
            if expect_delivery {
                assert!(
                    delivered_w > 0.0,
                    "{label}/{scenario}: expected positive delivery, got {delivered_w} W"
                );
            } else {
                assert_eq!(
                    delivered_w, 0.0,
                    "{label}/{scenario}: non-heating override must hold off, got {delivered_w} W"
                );
            }
        }
    }
}

/// The heat-pump heater applies the same forced-mode contract to HP, ER, and
/// combined forced heating modes across request shapes, and holds off under
/// non-heating overrides.
#[test]
fn forced_mode_delivery_contract_across_heat_pump_modes() {
    let base = ashp_heater_preview_config("ashp_forced_contract");
    let mut typed = base.typed::<HeatPumpHeaterConfig>().unwrap().clone();
    typed.common.backup_capacity_w = Some(6_000.0);
    typed.common.backup_eir = Some(1.0);
    typed.common.fan_power_w = Some(0.0);
    let cfg =
        EquipmentConfig::from_typed(base.name.clone(), "ASHP Heater".to_string(), typed).unwrap();

    let scenarios: [(&str, OperatingMode, Option<f64>, bool); 16] = [
        ("hp_absent", OperatingMode::HeatingHP, None, true),
        ("hp_zero", OperatingMode::HeatingHP, Some(0.0), true),
        (
            "hp_wrong_sign",
            OperatingMode::HeatingHP,
            Some(-3_000.0),
            true,
        ),
        ("hp_positive", OperatingMode::HeatingHP, Some(4_000.0), true),
        ("er_absent", OperatingMode::HeatingER, None, true),
        ("er_zero", OperatingMode::HeatingER, Some(0.0), true),
        (
            "er_wrong_sign",
            OperatingMode::HeatingER,
            Some(-3_000.0),
            true,
        ),
        ("er_positive", OperatingMode::HeatingER, Some(4_000.0), true),
        ("hp_er_absent", OperatingMode::HeatingHPAndER, None, true),
        ("hp_er_zero", OperatingMode::HeatingHPAndER, Some(0.0), true),
        (
            "hp_er_wrong_sign",
            OperatingMode::HeatingHPAndER,
            Some(-3_000.0),
            true,
        ),
        (
            "hp_er_positive",
            OperatingMode::HeatingHPAndER,
            Some(4_000.0),
            true,
        ),
        ("standby_absent", OperatingMode::Standby, None, false),
        ("standby_zero", OperatingMode::Standby, Some(0.0), false),
        ("cooling_zero", OperatingMode::Cooling, Some(0.0), false),
        ("off_zero", OperatingMode::Off, Some(0.0), false),
    ];

    for (scenario, mode, request, expect_delivery) in scenarios {
        let env = env_with_zone_temp(18.0);
        let mut eq = EquipmentRegistry::new()
            .create("ASHP Heater", cfg.clone())
            .expect("heat pump created");
        eq.init(&cfg, &env).expect("heat pump initializes");
        eq.prepare_control(&env);
        eq.apply_control(&ControlSignal::ModeOverride { mode })
            .expect("mode override accepted");
        if let Some(capacity_w) = request {
            eq.apply_control(&ControlSignal::IdealCapacity {
                capacity_w,
                degraded: false,
            })
            .expect("ideal request accepted");
        }
        let _ = eq.update_control(&env);
        let mut ports = ports_for_zone1();
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .expect("step succeeds");
        let delivered_w = eq.core_output().flows.thermal_output_w.unwrap_or(0.0);
        if expect_delivery {
            assert!(
                delivered_w > 0.0,
                "{scenario}: expected positive delivery, got {delivered_w} W"
            );
        } else {
            assert_eq!(
                delivered_w, 0.0,
                "{scenario}: non-heating override must hold off, got {delivered_w} W"
            );
        }
    }
}
