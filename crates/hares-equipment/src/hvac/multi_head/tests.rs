//! Behavioural tests for the composite multi-head mini-split model.

use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_physics::psychrometrics::wet_bulb_from_humidity_ratio;
use hares_types::{
    Conditioning, ControlSignal, EnvironmentState, EquipmentId, GridState, IdealZoneCapacity,
    OperatingMode, PortSlots, SpaceKind, SurfaceIrradiance, UnavailablePeriodState, VariableKind,
    WeatherState, ZoneId, ZoneKey, ZoneMap, ZoneRecord, ZoneState, telemetry_keys as tk,
};

use super::config::{
    CapacityAllocationPolicy, CombinationRatioCurveConfig, HeadConfig, ModePriority,
    MultiHeadMiniSplitConfig, MultispeedOutdoorAxisConfig, OutdoorPerformanceModel,
    VrfSysCurveAxisConfig,
};
use super::controls::OutdoorMode;
use super::physics::{
    self, EffectiveDefrost, OutdoorEvalInput, ResolvedOutdoorAxis, ResolvedOutdoorModel,
    ResolvedVrf, evaluate_outdoor, vrf_plr_cycling,
};
use super::telemetry::all_telemetry_fields;
use super::{MULTI_HEAD_MSHP_CHECKPOINT_VERSION, MultiHeadMiniSplit, checkpoint};
use crate::hvac::DefrostConfig;
use crate::hvac::heat_pump::defrost::{
    DefrostInputs, DefrostPowerModel, evaluate_defrost_weather_for_model,
};
use crate::{Equipment, EquipmentConfig, EquipmentTypedConfig, IdealZonePreview};

fn zone_preview(zone: u16, target_c: f64, solved_capacity_w: f64) -> IdealZonePreview {
    IdealZonePreview {
        zone: ZoneId(zone),
        target_c,
        solved_capacity_w,
    }
}

fn env_with_zones(zone_temps: &[(u16, f64)], oat_c: f64, humidity_ratio: f64) -> EnvironmentState {
    let pressure_kpa = 101.325;
    let wet_bulb = wet_bulb_from_humidity_ratio(oat_c, humidity_ratio, pressure_kpa * 1000.0);
    EnvironmentState {
        zones: zone_temps
            .iter()
            .map(|&(id, temp)| ZoneState::new(ZoneId(id), temp, 0.008, 200.0))
            .collect(),
        weather: WeatherState {
            outdoor_temp_c: oat_c,
            outdoor_humidity_ratio: humidity_ratio,
            outdoor_wet_bulb_c: wet_bulb,
            outdoor_enthalpy_j_kg: 22_800.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: 8.0,
            pressure_kpa,
            solar_irradiance: Vec::<SurfaceIrradiance>::new(),
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 15.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 10.0,
            ground_t_amplitude_c: 0.0,
            ground_phase_day: 35.0,
            day_of_year: 1.0,
        },
        grid: GridState::default(),
        domains: hares_types::DomainSlots::default(),
        schedule_row: None,
        unavailable_periods: UnavailablePeriodState::default(),
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        equipment_telemetry: Default::default(),
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
            .single()
            .unwrap(),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn identity_vrf(rated_capacity_w: f64, rated_eir: f64) -> OutdoorPerformanceModel {
    OutdoorPerformanceModel::VrfSysCurve(VrfSysCurveAxisConfig {
        rated_capacity_w,
        rated_eir,
        cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        outdoor_temp_boundary_c: None,
        cap_ft_high: None,
        eir_ft_high: None,
        eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
        eir_fplr_high: None,
        plf_fplr: [0.85, 0.15, 0.0],
        min_plr: 0.25,
    })
}

fn head(head_id: &str, zone_key: &str, heat_w: f64, cool_w: f64) -> HeadConfig {
    HeadConfig {
        head_id: head_id.to_string(),
        zone_key: ZoneKey::from(zone_key),
        heating_capacity_w: heat_w,
        cooling_capacity_w: cool_w,
        rated_shr: 0.75,
        fan_power_w: 50.0,
        airflow_m3_s: Some(0.12),
        fraction_heat_load_served: 1.0,
        fraction_cool_load_served: 1.0,
        setpoint: Default::default(),
        deadband_c: Some(1.0),
        priority: None,
        latent_degradation_gamma: 0.0,
    }
}

fn base_config() -> MultiHeadMiniSplitConfig {
    MultiHeadMiniSplitConfig {
        equipment_id: None,
        heads: vec![
            head("head_a", "zone_1", 3500.0, 3000.0),
            head("head_b", "zone_2", 3500.0, 3000.0),
        ],
        cooling: identity_vrf(6000.0, 0.28),
        heating: identity_vrf(7000.0, 0.34),
        piping_correction_factor_cooling: 1.0,
        piping_correction_factor_heating: 1.0,
        mode_priority: ModePriority::LoadPriority,
        min_mode_switch_time_s: 300.0,
        capacity_allocation_policy: CapacityAllocationPolicy::WaterFilling,
        defrost: DefrostConfig {
            defrost_discrete_cycle: false,
            ..DefrostConfig::on_demand(1.0, 0.0)
        },
        crankcase_heater_w: 15.0,
        crankcase_max_temp_c: 0.0,
        crankcase_capacity_curve_coeffs: None,
        pan_heater_w: 150.0,
        pan_heater_temp_c: 0.0,
        design_combination_ratio: 1.0,
        cr_curve_cooling: None,
        cr_curve_heating: None,
        min_oat_compressor_cooling_c: None,
        max_oat_heating_c: None,
        num_compressors: 1,
        heat_recovery: false,
        condenser_type: super::CondenserType::AirCooled,
        integrated_electric_backup: false,
        continuous_fan: false,
        autosize_heating: false,
        autosize_cooling: false,
    }
}

fn zone_map_for(config: &MultiHeadMiniSplitConfig) -> ZoneMap {
    let mut keys: Vec<&str> = config
        .heads
        .iter()
        .map(|head| head.zone_key.as_str())
        .collect();
    keys.sort_unstable();
    let mut map = ZoneMap::new();
    for (index, key) in keys.into_iter().enumerate() {
        map.insert(ZoneRecord::new(
            ZoneId((index + 1) as u16),
            key,
            SpaceKind::Indoor,
            Conditioning::Conditioned,
        ))
        .expect("unique zone record");
    }
    map
}

fn equipment_config(config: MultiHeadMiniSplitConfig, name: &str) -> EquipmentConfig {
    let zone_map = zone_map_for(&config);
    let mut cfg = EquipmentConfig::from_typed(
        name.to_string(),
        MultiHeadMiniSplitConfig::equipment_type_name().to_string(),
        config,
    )
    .expect("typed config serializes");
    cfg.ochre_class = "Multi Head Mini Split".to_string();
    cfg.zone_map = Some(zone_map);
    cfg
}

fn initialize(config: MultiHeadMiniSplitConfig, env: &EnvironmentState) -> MultiHeadMiniSplit {
    initialize_with(config, env, None)
}

fn initialize_with(
    config: MultiHeadMiniSplitConfig,
    env: &EnvironmentState,
    zip: Option<hares_physics::zip::ZipLoad>,
) -> MultiHeadMiniSplit {
    let mut cfg = equipment_config(config, "mh");
    cfg.zip = zip;
    let mut eq = MultiHeadMiniSplit::new(cfg.clone());
    eq.init(&cfg, env).expect("init succeeds");
    eq
}

fn ports_for(eq: &MultiHeadMiniSplit) -> PortSlots {
    PortSlots::from_declarations(eq.ports())
}

fn metered_electric_w(eq: &MultiHeadMiniSplit) -> f64 {
    eq.core_output()
        .flows
        .electric_w
        .expect("composite publishes electric power")
        .net_consumption_w()
}

/// Run one real control/signal/step sequence: prepare, deliver the per-zone
/// ideal capacity signals, commit control, and step.
fn run_step(
    eq: &mut MultiHeadMiniSplit,
    env: &EnvironmentState,
    dt: Duration,
    capacities: &[(ZoneId, f64)],
) -> PortSlots {
    eq.prepare_control(env);
    for &(zone, capacity_w) in capacities {
        eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
            zone,
            capacity_w,
            degraded: false,
        }))
        .expect("ideal capacity signal accepted");
    }
    eq.update_control(env);
    let mut ports = ports_for(eq);
    eq.step(env, dt, &mut ports).expect("step succeeds");
    ports
}

#[test]
fn cold_idle_step_publishes_standby_with_parasitic_draw_and_passes_core_contract() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    run_step(&mut eq, &env, Duration::from_secs(60), &[]);
    assert!(
        metered_electric_w(&eq) > 0.0,
        "a cold idle outdoor unit draws its crankcase and pan heaters"
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Standby),
        "parasitic draw is Standby, never Off with non-zero flows"
    );
    let mut warnings = Vec::new();
    hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut warnings)
        .expect("the idle standby core output satisfies the contract");
}

#[test]
fn zero_capacity_heating_step_stays_off_and_checkpoint_restores() {
    let mut config = base_config();
    config.crankcase_heater_w = 0.0;
    config.pan_heater_w = 0.0;
    let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut config.heating else {
        panic!("base heating axis is VRF");
    };
    // Capacity-temperature curves are floored at zero. A valid declaration
    // can therefore leave a heating call with no deliverable capacity.
    axis.cap_ft = [0.0; 6];
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    let mut eq = initialize(config.clone(), &env);
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1500.0), (ZoneId(2), 1500.0)],
    );

    assert_eq!(metered_electric_w(&eq), 0.0);
    assert_eq!(
        eq.per_zone_unmet_sensible_w(ZoneId(1)),
        Some((1500.0, 0.0)),
        "the zero-capacity call remains fully unmet"
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Off),
        "no thermal or electrical flow means the unit is Off, not active Heating"
    );
    hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
        .expect("zero-capacity output satisfies the mode/flow contract");

    let saved = eq.save_state().expect("zero-capacity state saves");
    let mut restored = initialize(config, &env);
    restored
        .load_state(&saved)
        .expect("a state produced by a successful step restores");
    assert_eq!(restored.save_state().unwrap(), saved);
    assert_eq!(restored.core_output(), eq.core_output());
}

#[test]
fn cold_idle_compressor_telemetry_excludes_standby_parasitics() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    run_step(&mut eq, &env, Duration::from_secs(60), &[]);

    let electric = eq.telemetry().get(tk::ELECTRIC_KW).unwrap();
    let compressor = eq.telemetry().get(tk::COMPRESSOR_KW).unwrap();
    let fan = eq.telemetry().get(tk::FAN_KW).unwrap();
    let crankcase = eq.telemetry().get(tk::CRANKCASE_KW).unwrap();
    let pan = eq.telemetry().get(tk::PAN_HEATER_KW).unwrap();
    assert_eq!(electric, 165.0);
    assert_eq!(compressor, 0.0, "an idle compressor draws no power");
    assert_eq!(fan, 0.0);
    assert_eq!(crankcase, 15.0);
    assert_eq!(pan, 150.0);
    assert_eq!(compressor + fan + crankcase + pan, electric);
}

#[test]
fn registration_descriptor_and_schema_surface_are_wired() {
    use hares_types::DescribeFields;

    let registry = crate::EquipmentRegistry::new();
    assert!(registry.get("Multi Head Mini Split").is_some());
    assert!(crate::CANONICAL_EQUIPMENT_NAMES.contains(&"Multi Head Mini Split"));

    let config = base_config();
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], 10.0, 0.005);
    let eq = initialize(config.clone(), &env);
    let descriptor = eq.descriptor();
    assert_eq!(descriptor.end_use, hares_types::EndUse::HVAC_HEATING);
    assert_eq!(descriptor.zone, None);
    assert_eq!(descriptor.equipment_type.as_ref(), "Multi Head Mini Split");
    assert_eq!(
        eq.thermostat_axes(),
        Some(hares_types::ThermostatAxes::Both)
    );
    assert_eq!(
        descriptor.equipment_type.as_ref(),
        MultiHeadMiniSplitConfig::equipment_type_name()
    );
    assert_eq!(eq.hvac_load_fraction(), Some(1.0));
    assert_eq!(eq.hvac_load_to_setpoint(60), Some(true));
    assert!(eq.is_dual_mode_hvac());
    assert_eq!(
        eq.declared_end_uses(),
        &[
            hares_types::EndUse::HVAC_HEATING,
            hares_types::EndUse::HVAC_COOLING
        ]
    );
    assert_eq!(
        eq.zone_bindings(),
        crate::EquipmentZoneBindings::Many(&[ZoneId(1), ZoneId(2)])
    );
    assert!(eq.serves_hvac_zone(ZoneId(1)));
    assert!(eq.serves_hvac_zone(ZoneId(2)));
    assert!(!eq.serves_hvac_zone(ZoneId(9)));
    assert_eq!(eq.ports().len(), 5);
    assert!(eq.telemetry().len() == descriptor.telemetry_fields.len());

    let sample = crate::sample_config::sample_config_for_class("Multi Head Mini Split")
        .expect("sample config exists");
    let sample_typed: MultiHeadMiniSplitConfig = sample.typed().expect("sample typed reads");
    sample_typed.validate().expect("sample config validates");
    let fields = crate::sample_config::override_fields_for_class("Multi Head Mini Split")
        .expect("override fields exist");
    let names: Vec<&str> = fields.iter().map(|field| field.name.as_str()).collect();
    assert!(names.contains(&"heads"));
    assert!(names.contains(&"cooling"));
    assert!(names.contains(&"heating"));
    assert!(names.contains(&"pan_heater_w"));
    assert!(names.contains(&"min_mode_switch_time_s"));
    assert!(!names.contains(&"equipment_id"));
    let described = <MultiHeadMiniSplitConfig as DescribeFields>::fields();
    assert_eq!(
        described.len(),
        fields.len() + 1,
        "equipment_id is filtered from overrides"
    );
}

#[test]
fn fail_closed_v1_scope_rejects_every_excluded_configuration() {
    let base = base_config();
    base.validate().expect("base config valid");

    let mut cfg = base.clone();
    cfg.heads.pop();
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("at least two")
    );
    let mut cfg = base.clone();
    cfg.heads[1].head_id = cfg.heads[0].head_id.clone();
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("duplicate head id")
    );
    let mut cfg = base.clone();
    cfg.heads[1].zone_key = cfg.heads[0].zone_key.clone();
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("duplicate head zone")
    );
    let mut cfg = base.clone();
    cfg.heads[0].fraction_heat_load_served = 0.9;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("fraction_heat_load_served")
    );
    let mut cfg = base.clone();
    cfg.heads[0].fraction_cool_load_served = 0.5;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("fraction_cool_load_served")
    );
    let mut cfg = base.clone();
    cfg.num_compressors = 2;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("one outdoor compressor")
    );
    let mut cfg = base.clone();
    cfg.heat_recovery = true;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("heat recovery")
    );
    let mut cfg = base.clone();
    cfg.condenser_type = super::CondenserType::WaterCooled;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("air-cooled")
    );
    let mut cfg = base.clone();
    cfg.integrated_electric_backup = true;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("electric backup")
    );
    let mut cfg = base.clone();
    cfg.continuous_fan = true;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("continuous-fan")
    );
    let mut cfg = base.clone();
    cfg.min_mode_switch_time_s = 3600.1;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("min_mode_switch_time_s")
    );
    let mut cfg = base.clone();
    cfg.pan_heater_w = -1.0;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("pan_heater_w")
    );
    let mut cfg = base.clone();
    cfg.heads[0].cooling_capacity_w *= 3.0;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("combination ratio")
    );
    let mut cfg = base.clone();
    cfg.heads[0].cooling_capacity_w *= 2.1; // CR 1.55 outside envelope
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("combination ratio")
    );
    let mut cfg = base.clone();
    cfg.cooling = OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
        stage_capacities_w: vec![3000.0, 6000.0],
        stage_eirs: vec![0.4, 0.28],
        speed_control_mode: crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
        plf_cd: 0.25,
        min_plr: None,
        curves: None,
    });
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("at least 3 stages")
    );
    let mut cfg = base.clone();
    cfg.mode_priority = ModePriority::MasterZone {
        master_head_id: "missing".to_string(),
    };
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("unknown master head")
    );
}

#[test]
fn step_fails_closed_on_missing_ideal_signal_and_bad_signals_atomically() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    let before = eq.save_state().unwrap();
    let before_core = eq.core_output().clone();

    // Publish heating targets through prepare_control, then step without any
    // IdealCapacityForZone signal: fail closed naming the head and zone.
    eq.prepare_control(&env);
    let mut ports = ports_for(&eq);
    let err = eq
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("missing ideal signal must fail closed");
    let msg = err.to_string();
    assert!(msg.contains("head_a") || msg.contains("head_b"), "{msg}");
    assert!(msg.contains("requested ideal capacity"), "{msg}");
    assert_eq!(eq.core_output(), &before_core);
    assert_eq!(eq.save_state().unwrap(), before);
    assert!(ports.thermal.iter().all(|acc| acc.sensible_gain_w == 0.0));
    assert_eq!(ports.electrical.load_power_w, 0.0);

    // Ambiguous unscoped signals fail closed.
    for signal in [
        ControlSignal::IdealCapacity {
            capacity_w: 100.0,
            degraded: false,
        },
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: None,
        },
        ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(1.0),
            cooling_delta_c: None,
        },
    ] {
        assert!(eq.apply_control(&signal).is_err(), "{signal:?}");
        assert!(eq.validate_signal(&signal).is_err(), "{signal:?}");
    }

    // Unknown zone on targeted zone-scoped signals fails closed.
    let unknown = ControlSignal::ZoneThermalSetpoint {
        zone: ZoneId(99),
        heating_setpoint_c: Some(20.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    };
    assert!(eq.apply_control(&unknown).is_err());
    assert!(eq.validate_signal(&unknown).is_err());

    // NonHvacZoneInput keeps its ignore-other-zone behavior.
    eq.apply_control(&ControlSignal::NonHvacZoneInput {
        zone: ZoneId(99),
        watts: 50.0,
    })
    .expect("non-HVAC other-zone input ignored");
    eq.apply_control(&ControlSignal::NonHvacZoneInput {
        zone: ZoneId(1),
        watts: 50.0,
    })
    .expect("non-HVAC own-zone input ignored");
    assert_eq!(eq.save_state().unwrap(), before);
}

#[test]
fn ideal_capacity_signal_for_an_idle_head_does_not_manufacture_delivery() {
    let cfg = base_config();
    let idle_env = env_with_zones(&[(1, 21.0), (2, 21.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &idle_env);
    eq.prepare_control(&idle_env);
    for (zone, capacity_w) in [(ZoneId(1), 1000.0), (ZoneId(2), -1000.0)] {
        eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
            zone,
            capacity_w,
            degraded: false,
        }))
        .unwrap();
    }
    eq.update_control(&idle_env);
    let mut ports = ports_for(&eq);
    eq.step(&idle_env, Duration::from_secs(60), &mut ports)
        .expect("idle step succeeds");
    assert_eq!(eq.active_mode, OutdoorMode::Off);
    assert_eq!(eq.per_zone_thermal_output_w(ZoneId(1)), Some(0.0));
    assert_eq!(eq.per_zone_thermal_output_w(ZoneId(2)), Some(0.0));
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(1)), Some(0.0));
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(2)), Some(0.0));
    assert_eq!(ports.electrical.load_power_w, 0.0);
}

#[test]
fn heating_step_conserves_energy_and_splits_end_use_channels_exactly() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize_with(
        cfg,
        &env,
        Some(hares_physics::zip::ZipLoad::reactive_only(
            0.2, 0.3, 0.5, 0.9,
        )),
    );
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1500.0), (ZoneId(2), 1500.0)],
    );

    let p_meter = eq.last_electric_w;
    assert!(p_meter > 0.0);
    assert!(eq.last_reactive_var > 0.0);
    let sum_heads: f64 = [ZoneId(1), ZoneId(2)]
        .iter()
        .map(|zone| eq.per_zone_hvac_electric_w(*zone).unwrap())
        .sum();
    assert!(
        (sum_heads - p_meter).abs() <= 1e-12,
        "{sum_heads} vs {p_meter}"
    );
    assert_eq!(
        ports.electrical.load_power_w.to_bits(),
        p_meter.to_bits(),
        "electrical port meter bits must match CoreOutput meter"
    );
    let core = eq.core_output();
    assert_eq!(
        core.flows.electric_w.unwrap().net_consumption_w().to_bits(),
        p_meter.to_bits()
    );
    assert_eq!(
        core.flows.reactive_power_var.unwrap().to_bits(),
        ports.electrical.reactive_power_var.to_bits()
    );
    assert_eq!(core.state.operating_mode, Some(OperatingMode::Heating));
    let heat = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_HEATING);
    let cool = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_COOLING);
    assert_eq!((heat + cool).to_bits(), p_meter.to_bits());
    assert_eq!(heat, p_meter);
    assert_eq!(cool, 0.0);
    let thermal_total: f64 = [ZoneId(1), ZoneId(2)]
        .iter()
        .map(|zone| eq.per_zone_thermal_output_w(*zone).unwrap())
        .sum();
    assert_eq!(core.flows.thermal_output_w, Some(thermal_total));
    assert_eq!(
        ports.thermal[0].sensible_gain_w,
        eq.per_zone_thermal_output_w(ZoneId(1)).unwrap()
    );
    assert_eq!(
        ports.thermal[1].sensible_gain_w,
        eq.per_zone_thermal_output_w(ZoneId(2)).unwrap()
    );
    assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(1)), Some((0.0, 0.0)));
}

#[test]
fn cooling_step_attributes_channels_and_closes_meter_and_reactive_residuals() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 26.0), (2, 26.0)], 35.0, 0.008);
    let mut eq = initialize_with(
        cfg,
        &env,
        Some(hares_physics::zip::ZipLoad::reactive_only(
            0.2, 0.3, 0.5, 0.9,
        )),
    );
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -800.0), (ZoneId(2), -800.0)],
    );
    let p_meter = eq.last_electric_w;
    assert!(p_meter > 0.0);
    assert!(eq.last_reactive_var > 0.0);
    let sum_heads: f64 = [ZoneId(1), ZoneId(2)]
        .iter()
        .map(|zone| eq.per_zone_hvac_electric_w(*zone).unwrap())
        .sum();
    assert!((sum_heads - p_meter).abs() <= 1e-12);
    let core = eq.core_output();
    assert_eq!(ports.electrical.load_power_w.to_bits(), p_meter.to_bits());
    assert_eq!(
        core.flows.electric_w.unwrap().net_consumption_w().to_bits(),
        p_meter.to_bits()
    );
    assert_eq!(
        core.flows.reactive_power_var.unwrap().to_bits(),
        ports.electrical.reactive_power_var.to_bits()
    );
    assert_eq!(core.state.operating_mode, Some(OperatingMode::Cooling));
    let heat = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_HEATING);
    let cool = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_COOLING);
    assert_eq!(heat, 0.0);
    assert_eq!(cool, p_meter);
    assert_eq!((heat + cool).to_bits(), p_meter.to_bits());
    // Thermal ports: net sensible plus latent sum equals per-zone thermal.
    let mut net_sensible_w = 0.0;
    for (index, zone) in [ZoneId(1), ZoneId(2)].iter().enumerate() {
        let accum = &ports.thermal[index];
        net_sensible_w += accum.sensible_gain_w;
        assert_eq!(
            accum.sensible_gain_w + accum.latent_gain_w,
            eq.per_zone_thermal_output_w(*zone).unwrap()
        );
    }
    assert_eq!(core.flows.sensible_cooling_w, Some(net_sensible_w));
    let fan_heat_w = eq.telemetry().get(tk::FAN_KW).unwrap();
    let delivered_sensible_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap();
    let coil_sensible_w = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap();
    assert_eq!(delivered_sensible_w, -net_sensible_w);
    assert_eq!(coil_sensible_w, delivered_sensible_w + fan_heat_w);
}

#[test]
fn fan_heat_and_electric_use_the_same_voltage_response() {
    let mut env = env_with_zones(&[(1, 30.0), (2, 30.0)], 35.0, 0.008);
    env.grid.voltage_pu = 0.5;
    let mut eq = initialize(base_config(), &env);
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1600.0), (ZoneId(2), -1600.0)],
    );

    let cooling_port_sensible = ports.thermal[0].sensible_gain_w;
    assert!(
        (cooling_port_sensible + 1600.0).abs() < 1e-5,
        "the cooling solve must meet the requested sensible load at 0.5 pu, got {cooling_port_sensible}"
    );
    let delivered = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap();
    let coil = eq.telemetry().get(tk::COIL_SENSIBLE_COOLING_W).unwrap();
    let fan = eq.telemetry().get(tk::FAN_KW).unwrap();
    assert!(fan > 0.0, "the case must exercise fan heat");
    assert!(
        (coil - (delivered + fan)).abs() < 1e-9,
        "coil sensible {coil} must equal delivered sensible {delivered} plus served fan heat {fan}"
    );
    let port_sensible: f64 = ports
        .thermal
        .iter()
        .map(|entry| entry.sensible_gain_w)
        .sum();
    assert_eq!(
        eq.core_output().flows.sensible_cooling_w,
        Some(port_sensible)
    );

    let mut heating_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    heating_env.grid.voltage_pu = 0.5;
    let mut heating_eq = initialize(base_config(), &heating_env);
    let _ = run_step(
        &mut heating_eq,
        &heating_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1600.0), (ZoneId(2), 1600.0)],
    );
    for zone in [ZoneId(1), ZoneId(2)] {
        let delivered = heating_eq.per_zone_thermal_output_w(zone).unwrap();
        assert!(
            (delivered - 1600.0).abs() < 1e-6,
            "the heating solve must meet the requested load at 0.5 pu in {zone:?}, got {delivered}"
        );
    }
    let coil_delivery: f64 = heating_eq
        .heads
        .iter()
        .map(|head| head.last_delivery_q_w)
        .sum();
    let heating_thermal = heating_eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap();
    let heating_fan = heating_eq.telemetry().get(tk::FAN_KW).unwrap();
    assert!(
        (heating_thermal - (coil_delivery + heating_fan)).abs() < 1e-9,
        "heating thermal {heating_thermal} must include the same served fan heat {heating_fan} as the meter"
    );
}

#[test]
fn mode_suppressed_head_reports_full_unmet_demand_and_zero_delivery() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 18.0), (2, 30.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    // LoadPriority exact tie: lowest canonical head (zone 1, heating) wins.
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1500.0), (ZoneId(2), -1500.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Heating);
    assert!(eq.per_zone_thermal_output_w(ZoneId(1)).unwrap() > 0.0);
    assert_eq!(eq.per_zone_thermal_output_w(ZoneId(2)), Some(0.0));
    assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(2)), Some((0.0, 1500.0)));
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(2)), Some(0.0));
    assert!(
        ports
            .thermal
            .iter()
            .any(|acc| acc.zone == ZoneId(2) && acc.sensible_gain_w == 0.0)
    );
}

#[test]
fn mode_priority_rules_and_reversal_lock_behave_as_specified() {
    let mut cfg = base_config();
    cfg.min_mode_switch_time_s = 300.0;
    let env = env_with_zones(&[(1, 18.0), (2, 30.0)], 10.0, 0.005);
    // Zone count: one heating head vs one cooling head ties to the lowest
    // canonical calling head (zone 1 heating).
    let mut eq = initialize(cfg.clone(), &env);
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(150),
        &[(ZoneId(1), 1200.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Heating);

    // Opposite cooling request within 300 s is held Off (no old-mode demand).
    // The global cooling override publishes the cooling targets immediately;
    // the stateful heat-mode thermostat would otherwise take a deadband step
    // before flipping to cooling.
    let cool_env = env_with_zones(&[(1, 30.0), (2, 30.0)], 10.0, 0.005);
    eq.apply_control(&ControlSignal::ModeOverride {
        mode: OperatingMode::Cooling,
    })
    .unwrap();
    let ports = run_step(
        &mut eq,
        &cool_env,
        Duration::from_secs(150),
        &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Off);
    assert!(eq.elapsed_since_reversal_s == 300.0);
    assert_eq!(eq.per_zone_unmet_sensible_w(ZoneId(1)), Some((0.0, 1200.0)));
    assert_eq!(ports.electrical.load_power_w, 0.0);

    // At the 300 s boundary the reversal commits and resets the timer.
    let _ = run_step(
        &mut eq,
        &cool_env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Cooling);
    assert_eq!(eq.elapsed_since_reversal_s, 0.0);

    // Zero lock disables reversal protection immediately.
    cfg.min_mode_switch_time_s = 0.0;
    let mut instant = initialize(cfg.clone(), &env);
    let _ = run_step(
        &mut instant,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
    );
    assert_eq!(instant.active_mode, OutdoorMode::Heating);
    instant
        .apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
    let _ = run_step(
        &mut instant,
        &cool_env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(instant.active_mode, OutdoorMode::Cooling);

    // MasterZone with zero demand at the master selects Off.
    let mut master_cfg = base_config();
    master_cfg.mode_priority = ModePriority::MasterZone {
        master_head_id: "head_a".to_string(),
    };
    let master_env = env_with_zones(&[(1, 21.0), (2, 30.0)], 10.0, 0.005);
    let mut master = initialize(master_cfg, &master_env);
    let _ = run_step(
        &mut master,
        &master_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 0.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(master.active_mode, OutdoorMode::Off);
    assert_eq!(
        master.per_zone_unmet_sensible_w(ZoneId(2)),
        Some((0.0, 1200.0))
    );
}

#[test]
fn vrf_high_plr_curve_selection_and_no_post_cap_reweight() {
    let mut cfg = base_config();
    cfg.cooling = OutdoorPerformanceModel::VrfSysCurve(VrfSysCurveAxisConfig {
        rated_capacity_w: 2000.0,
        rated_eir: 0.3,
        cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        outdoor_temp_boundary_c: None,
        cap_ft_high: None,
        eir_ft_high: None,
        eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
        eir_fplr_high: Some([3.0, 0.0, 0.0, 0.0]),
        plf_fplr: [0.85, 0.15, 0.0],
        min_plr: 0.25,
    });
    cfg.cr_curve_cooling = None;
    // CR for cooling heads = 6000/2000 = 3.0 would fail validation; use one
    // small request model with two heads sized to the outdoor axis.
    cfg.heads[0].cooling_capacity_w = 1200.0;
    cfg.heads[1].cooling_capacity_w = 1200.0;
    let env = env_with_zones(&[(1, 30.0), (2, 30.0)], 35.0, 0.008);
    let mut eq = initialize(cfg, &env);
    // Raw PLR = (2 * 700) / 2000 = 0.7? Make request exceed available:
    // q_cap after cooling root is below demand; use 4000W solved request so
    // PLR_raw > 1.0 while entering temperature weighting stays pre-cap.
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -4000.0), (ZoneId(2), -4000.0)],
    );
    assert!(eq.last_plr > 1.0, "raw PLR was {}", eq.last_plr);
    let expected_p_comp = 2000.0 * 0.3 * 3.0 * eq.last_rtf;
    let fan_w: f64 = eq.heads.iter().map(|head| head.last_fan_w).sum();
    assert!(
        (eq.last_electric_w - fan_w - expected_p_comp).abs() < 1e-6,
        "high EIR-FPLR curve must be selected; compressor {} expected {expected_p_comp}",
        eq.last_electric_w - fan_w
    );
    // No post-cap reweight: both heads see the same entering temperature and
    // the outdoor power is computed once from the raw request.
    let _ = ports;
}

#[test]
fn vrf_heating_defrost_plr_is_multiplicative_and_rtf_applied_once() {
    let vrf = ResolvedVrf {
        rated_capacity_w: 4000.0,
        rated_eir: 0.3,
        cap_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        eir_ft: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        outdoor_temp_boundary_c: None,
        cap_ft_high: None,
        eir_ft_high: None,
        eir_fplr_low: [1.0, 0.0, 0.0, 0.0],
        eir_fplr_high: None,
        plf_fplr: [0.85, 0.15, 0.0],
        min_plr: 0.25,
    };
    let axis = ResolvedOutdoorAxis {
        model: ResolvedOutdoorModel::Vrf(vrf),
        cr: 1.0,
        f_cr: 1.0,
        piping_correction_factor: 1.0,
    };
    let defrost = EffectiveDefrost {
        active: true,
        time_fraction: 0.1,
        capacity_multiplier: 0.8,
        power_multiplier: 0.9,
        q_defrost_load_w: 500.0,
        power_base_w: 120.0,
        discrete_defrosting: false,
    };
    let input = OutdoorEvalInput {
        is_heating: true,
        oat_c: 0.0,
        entering_db_c: 20.0,
        entering_wb_c: 15.0,
        total_request_w: 1000.0,
        f_max: 1.0,
        defrost,
    };
    let mut fractions = [];
    let eval = evaluate_outdoor(&axis, &input, &mut fractions, "mh").unwrap();
    let q_eff = 4000.0 * 0.8;
    let r = 1000.0 / q_eff;
    let expected_plr_raw = r * (1.0 + 500.0 / q_eff);
    assert!((eval.plr_raw - expected_plr_raw).abs() < 1e-12);
    let (_, plf, rtf, _) = vrf_plr_cycling(eval.plr_raw, 0.25, [0.85, 0.15, 0.0]);
    assert_eq!(eval.plf, plf);
    assert_eq!(eval.rtf, rtf);
    let expected_p_defrost = 120.0 * rtf;
    assert_eq!(eval.p_defrost_w, expected_p_defrost);
    let expected_p_comp = 4000.0 * 0.3 * 1.0 * 1.0 * 0.9 * rtf;
    assert!((eval.p_compressor_w - expected_p_comp).abs() < 1e-9);

    // Discrete reverse-cycle defrost event concentrates the power by duty and
    // still applies RTF once.
    let discrete = EffectiveDefrost {
        discrete_defrosting: true,
        q_defrost_load_w: 0.0,
        capacity_multiplier: 0.0,
        power_base_w: 240.0,
        ..defrost
    };
    let input = OutdoorEvalInput {
        defrost: discrete,
        ..input
    };
    let eval = evaluate_outdoor(&axis, &input, &mut fractions, "mh").unwrap();
    assert_eq!(eval.q_eff_w, 0.0);
    assert_eq!(eval.p_compressor_w, 0.0);
    assert_eq!(eval.p_defrost_w, 240.0 * eval.rtf);
}

#[test]
fn continuous_and_discrete_defrost_models_use_vrf_energy_plus() {
    let cfg = DefrostConfig {
        defrost_discrete_cycle: false,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };
    let inputs = DefrostInputs {
        outdoor_db_c: 0.0,
        outdoor_humidity_ratio: 0.004,
        pressure_pa: 101_325.0,
        inlet_wb_c: None,
        rated_capacity_w: 5000.0,
        current_capacity_w: 3000.0,
        runtime_fraction: 1.0,
    };
    let weather =
        evaluate_defrost_weather_for_model(&cfg, inputs, false, DefrostPowerModel::VrfEnergyPlus)
            .unwrap();
    let continuous = physics::compose_effective_defrost(&cfg, Some(&weather), false, 0.0, false);
    assert!(continuous.active);
    assert!(continuous.power_base_w > 0.0);
    assert_eq!(continuous.capacity_multiplier, weather.capacity_multiplier);
    assert_eq!(continuous.power_multiplier, weather.power_multiplier);
    let discrete_cfg = DefrostConfig {
        defrost_discrete_cycle: true,
        ..cfg
    };
    let accumulating =
        physics::compose_effective_defrost(&discrete_cfg, Some(&weather), false, 0.0, true);
    assert!(accumulating.active);
    assert_eq!(accumulating.power_base_w, 0.0);
    let defrosting =
        physics::compose_effective_defrost(&discrete_cfg, Some(&weather), true, 0.1, true);
    assert!(defrosting.discrete_defrosting);
    assert_eq!(defrosting.capacity_multiplier, 0.0);
    assert!(defrosting.power_base_w > continuous.power_base_w);
}

#[test]
fn crankcase_and_pan_heater_are_single_outdoor_parasitics_with_override() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(cfg.clone(), &env);
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 0.0), (ZoneId(2), 0.0)],
    );
    // Single crankcase 15 W + single pan 150 W, both resistive at 1 pu.
    assert_eq!(eq.last_crankcase_w, 15.0);
    assert_eq!(eq.last_pan_heater_w, 150.0);
    assert_eq!(eq.last_electric_w, 165.0);
    assert_eq!(ports.electrical.load_power_w, 165.0);
    assert_eq!(
        eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_HEATING),
        165.0
    );
    assert_eq!(
        eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_COOLING),
        0.0
    );
    // No active head receives active-power share; standby is weighted by rated
    // heating capacity across both heads (equal capacities -> half each).
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(1)), Some(82.5));
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(2)), Some(82.5));

    // Pan heater 0.0 override removes that draw.
    let mut no_pan = cfg;
    no_pan.pan_heater_w = 0.0;
    let mut eq2 = initialize(no_pan, &env);
    let _ = run_step(
        &mut eq2,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 0.0), (ZoneId(2), 0.0)],
    );
    assert_eq!(eq2.last_pan_heater_w, 0.0);
    assert_eq!(eq2.last_crankcase_w, 15.0);
    assert_eq!(eq2.last_electric_w, 15.0);
}

#[test]
fn active_and_standby_weighting_use_distinct_weights_and_inactive_tail_is_zero() {
    // Standby uses rated-capacity weights.
    let mut cfg = base_config();
    cfg.heads[0] = head("head_a", "zone_1", 1000.0, 1000.0);
    cfg.heads[1] = head("head_b", "zone_2", 3000.0, 3000.0);
    cfg.heating = identity_vrf(4000.0, 0.34);
    cfg.cooling = identity_vrf(4000.0, 0.28);
    cfg.heads[0].fan_power_w = 0.0;
    cfg.heads[1].fan_power_w = 0.0;
    cfg.crankcase_heater_w = 100.0;
    cfg.pan_heater_w = 0.0;
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(cfg.clone(), &env);
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 0.0), (ZoneId(2), 0.0)],
    );
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(1)), Some(25.0));
    assert_eq!(eq.per_zone_hvac_electric_w(ZoneId(2)), Some(75.0));

    // Warm weather/no standby: an inactive head receives exact 0.0 W, while
    // the active head gets all active power.
    let env_warm = env_with_zones(&[(1, 18.0), (2, 21.0)], 10.0, 0.005);
    let mut warm = initialize(cfg, &env_warm);
    let _ = run_step(
        &mut warm,
        &env_warm,
        Duration::from_secs(60),
        &[(ZoneId(1), 1200.0), (ZoneId(2), 0.0)],
    );
    assert_eq!(warm.per_zone_hvac_electric_w(ZoneId(2)), Some(0.0));
    assert!(warm.per_zone_hvac_electric_w(ZoneId(1)).unwrap() > 0.0);
    assert_eq!(
        warm.per_zone_hvac_electric_w(ZoneId(1)).unwrap().to_bits(),
        warm.last_electric_w.to_bits()
    );

    // Active weights follow delivered coil capacity (not rated capacity):
    // using ProRata with equal requests gives equal active shares despite the
    // unequal nameplate capacities.
    let mut pro_rata = base_config();
    pro_rata.heads[0] = head("head_a", "zone_1", 1000.0, 1000.0);
    pro_rata.heads[1] = head("head_b", "zone_2", 3000.0, 3000.0);
    pro_rata.cooling = identity_vrf(4000.0, 0.28);
    pro_rata.heating = identity_vrf(4000.0, 0.34);
    pro_rata.capacity_allocation_policy = CapacityAllocationPolicy::ProRata;
    pro_rata.crankcase_heater_w = 0.0;
    pro_rata.pan_heater_w = 0.0;
    pro_rata.heads[0].fan_power_w = 0.0;
    pro_rata.heads[1].fan_power_w = 0.0;
    let env_h = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize(pro_rata, &env_h);
    let _ = run_step(
        &mut eq,
        &env_h,
        Duration::from_secs(60),
        &[(ZoneId(1), 800.0), (ZoneId(2), 800.0)],
    );
    let a = eq.per_zone_hvac_electric_w(ZoneId(1)).unwrap();
    let b = eq.per_zone_hvac_electric_w(ZoneId(2)).unwrap();
    assert!((a - b).abs() <= 1e-12, "active shares {a} vs {b}");
}

#[test]
fn power_limit_preserves_priority_order_allocation() {
    let mut cfg = base_config();
    cfg.capacity_allocation_policy = CapacityAllocationPolicy::PriorityOrder;
    cfg.heads[0].priority = Some(0);
    cfg.heads[1].priority = Some(1);
    for head in &mut cfg.heads {
        head.fan_power_w = 0.0;
    }
    cfg.crankcase_heater_w = 0.0;
    cfg.pan_heater_w = 0.0;
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    // The unlimited request draws 7000 * 0.34 = 2380 W. A 1190 W limit
    // therefore halves the 7000 W outdoor capacity to 3500 W before the
    // priority allocator runs: head_a receives 2000 W and head_b 1500 W.
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1190.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 2000.0), (ZoneId(2), 2000.0)],
    );

    assert_eq!(metered_electric_w(&eq), 1190.0);
    assert_eq!(eq.per_zone_thermal_output_w(ZoneId(1)), Some(2000.0));
    assert_eq!(eq.per_zone_thermal_output_w(ZoneId(2)), Some(1500.0));
}

#[test]
fn multispeed_stages_modulate_clamp_and_emit_one_proxy_warning_per_axis() {
    let mut cfg = base_config();
    let stages = |caps: Vec<f64>, eirs: Vec<f64>| {
        OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
            stage_capacities_w: caps,
            stage_eirs: eirs,
            speed_control_mode:
                crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
            plf_cd: 0.25,
            min_plr: None,
            curves: None,
        })
    };
    cfg.cooling = stages(
        vec![2000.0, 3000.0, 4000.0, 5000.0],
        vec![0.4, 0.35, 0.3, 0.28],
    );
    cfg.heating = stages(
        vec![2000.0, 3000.0, 4000.0, 5000.0],
        vec![0.5, 0.42, 0.36, 0.3],
    );
    cfg.heads[0].cooling_capacity_w = 2500.0;
    cfg.heads[1].cooling_capacity_w = 2500.0;
    cfg.heads[0].heating_capacity_w = 2500.0;
    cfg.heads[1].heating_capacity_w = 2500.0;
    let env = env_with_zones(&[(1, 30.0), (2, 30.0)], 35.0, 0.008);
    let mut eq = initialize(cfg.clone(), &env);
    let mut warnings = Vec::new();
    eq.drain_warnings(&mut warnings);
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.message.contains("single-split MSHP curves"))
            .count(),
        2,
        "one consolidated proxy warning per outdoor axis: {warnings:?}"
    );

    // Mid-stage modulation between 3000 W and 4000 W stages.
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1600.0), (ZoneId(2), -1600.0)],
    );
    // The cooling coil solve returns ~1700 W per head; total ~3400 W.
    let plr = eq.last_plr;
    assert!(plr > 0.6 && plr < 0.9, "plr={plr}");
    assert!(eq.last_electric_w > 0.0);

    // Top-stage clamp: request above top capacity cannot exceed the top stage.
    let mut top_eq = initialize(cfg.clone(), &env);
    let _ = run_step(
        &mut top_eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -9000.0), (ZoneId(2), -9000.0)],
    );
    let expected_top = 5000.0 * 0.28 * 1.0;
    let top_fan: f64 = top_eq.heads.iter().map(|head| head.last_fan_w).sum();
    assert!(
        top_eq.last_electric_w - top_fan <= expected_top + 1e-6,
        "top-stage clamp failed: compressor {} > {expected_top}",
        top_eq.last_electric_w - top_fan
    );

    // Stage-0 cycling below the minimum stage.
    let mut cycle_eq = initialize(cfg, &env);
    let _ = run_step(
        &mut cycle_eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -300.0), (ZoneId(2), -300.0)],
    );
    assert!(cycle_eq.last_rtf > 0.0 && cycle_eq.last_rtf < 1.0);
    assert!(cycle_eq.last_plf < 1.0);
}

#[test]
fn multispeed_speed_labels_cover_every_configured_stage() {
    let mut config = base_config();
    let stages = MultispeedOutdoorAxisConfig {
        stage_capacities_w: vec![1000.0, 2000.0, 3000.0, 4000.0, 6000.0],
        stage_eirs: vec![0.5, 0.45, 0.4, 0.35, 0.3],
        speed_control_mode: crate::hvac::SpeedControlMode::MultiSpeedInterpolated,
        plf_cd: 0.25,
        min_plr: None,
        curves: None,
    };
    config.cooling = OutdoorPerformanceModel::MultispeedStages(stages.clone());
    config.heating = OutdoorPerformanceModel::MultispeedStages(stages);
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    let mut eq = initialize(config, &env);
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 3500.0), (ZoneId(2), 3500.0)],
    );
    assert_eq!(eq.telemetry().get(tk::SPEED_INDEX), Some(4.0));
    let field = eq
        .descriptor()
        .telemetry_fields
        .iter()
        .find(|field| field.name == tk::SPEED_INDEX)
        .expect("speed index is declared");
    let VariableKind::Enum { labels } = &field.kind else {
        panic!("speed index must be an enumerated channel")
    };
    assert_eq!(
        labels.get(4),
        Some("4"),
        "the top configured stage has a label"
    );
}

#[test]
fn combination_ratio_presets_through_init_and_envelope_warning() {
    let mut cfg = base_config();
    cfg.cr_curve_cooling = Some(CombinationRatioCurveConfig::cooling_preset());
    cfg.cr_curve_heating = Some(CombinationRatioCurveConfig::heating_preset());
    // Make CR = 1.3 on both axes: head sums 6000 and 7000, outdoor = 6000/1.3
    // and 7000/1.3. Use clean numeric capacities:
    cfg.heads[0].cooling_capacity_w = 1950.0;
    cfg.heads[1].cooling_capacity_w = 1950.0;
    cfg.cooling = identity_vrf(3000.0, 0.28); // CR = 1.3
    cfg.heads[0].heating_capacity_w = 2275.0;
    cfg.heads[1].heating_capacity_w = 2275.0;
    cfg.heating = identity_vrf(3500.0, 0.34); // CR = 1.3
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], 10.0, 0.005);
    let mut eq = initialize(cfg.clone(), &env);
    assert!(
        (eq.cooling_axis.f_cr - 1.114_583_5).abs() < 1e-7,
        "{}",
        eq.cooling_axis.f_cr
    );
    assert!(
        (eq.heating_axis.f_cr - 1.011_898).abs() < 1e-6,
        "{}",
        eq.heating_axis.f_cr
    );
    let mut warnings = Vec::new();
    eq.drain_warnings(&mut warnings);
    assert!(warnings.is_empty(), "{warnings:?}");

    // CR in (1.30, 1.50] emits one advisory warning per axis.
    let mut high = cfg;
    high.cr_curve_cooling = None;
    high.cr_curve_heating = None;
    high.heads[0].cooling_capacity_w = 2100.0;
    high.heads[1].cooling_capacity_w = 2100.0;
    high.cooling = identity_vrf(3000.0, 0.28); // CR = 1.4
    high.heads[0].heating_capacity_w = 2450.0;
    high.heads[1].heating_capacity_w = 2450.0;
    high.heating = identity_vrf(3500.0, 0.34); // CR = 1.4
    let mut eq_high = initialize(high, &env);
    let mut warnings = Vec::new();
    eq_high.drain_warnings(&mut warnings);
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.message.contains("combination ratio"))
            .count(),
        2,
        "{warnings:?}"
    );
}

#[test]
fn permutation_of_head_declaration_is_bit_identical() {
    let cfg_a = base_config();
    let mut cfg_b = base_config();
    cfg_b.heads.reverse();
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut a = initialize(cfg_a, &env);
    let mut b = initialize(cfg_b, &env);
    let ports_a = run_step(
        &mut a,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1400.0), (ZoneId(2), 1100.0)],
    );
    let ports_b = run_step(
        &mut b,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1400.0), (ZoneId(2), 1100.0)],
    );
    assert_eq!(a.save_state().unwrap(), b.save_state().unwrap());
    assert_eq!(a.core_output(), b.core_output());
    assert_eq!(ports_a.electrical, ports_b.electrical);
    assert_eq!(ports_a.thermal, ports_b.thermal);
    assert_eq!(ports_a.humidity, ports_b.humidity);
    for key in [
        tk::THERMAL_OUTPUT_W,
        tk::ELECTRIC_KW,
        tk::OPERATING_MODE,
        tk::PART_LOAD_RATIO,
    ] {
        assert_eq!(
            a.telemetry().get(key).map(f64::to_bits),
            b.telemetry().get(key).map(f64::to_bits),
            "{key}"
        );
    }
}

#[test]
fn ideal_capacity_delivery_preview_is_pure_and_honors_gates() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    let before = eq.save_state().unwrap();
    eq.prepare_control(&env);
    let heating = [zone_preview(1, 20.0, 1200.0)];
    let cooling = [zone_preview(1, 20.0, -1200.0)];
    let tiny = [zone_preview(1, 20.0, 1.0)];
    let unknown = [zone_preview(99, 20.0, 1200.0)];
    assert!(eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &heating));
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &cooling));
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &tiny));
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(99), &unknown));
    assert_eq!(
        eq.save_state().unwrap(),
        before,
        "preview must not mutate FSM"
    );

    let mut outage = env.clone();
    outage.grid = GridState {
        voltage_pu: 0.0,
        ..GridState::default()
    };
    eq.prepare_control(&outage);
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&outage, ZoneId(1), &heating));

    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &heating));
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 1.0 })
        .unwrap();

    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &heating));
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 1.0 })
        .unwrap();

    eq.apply_control(&ControlSignal::ZoneModeOverride {
        zone: ZoneId(1),
        mode: Some(OperatingMode::Off),
    })
    .unwrap();
    eq.prepare_control(&env);
    assert!(!eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &heating));

    let mut master_cfg = base_config();
    master_cfg.mode_priority = ModePriority::MasterZone {
        master_head_id: "head_a".to_string(),
    };
    let master_env = env_with_zones(&[(1, 21.0), (2, 18.0)], 10.0, 0.005);
    let mut master = initialize(master_cfg, &master_env);
    master.prepare_control(&master_env);
    let master_solved = [zone_preview(2, 20.0, 1200.0)];
    assert!(
        !master.ideal_capacity_has_delivery_for_zone(&master_env, ZoneId(2), &master_solved),
        "a non-master call cannot deliver when the zero-demand master selects Off"
    );
}

#[test]
fn post_allocation_latent_degradation_reduces_latent_delivery() {
    let mut cfg_plain = base_config();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg_plain.cooling {
        axis.min_plr = 0.8;
    }
    cfg_plain.heads[0].airflow_m3_s = Some(0.04);
    cfg_plain.heads[1].airflow_m3_s = Some(0.04);
    let mut cfg_degraded = cfg_plain.clone();
    cfg_degraded.heads[0].latent_degradation_gamma = 0.5;
    cfg_degraded.heads[1].latent_degradation_gamma = 0.5;
    let mut env = env_with_zones(&[(1, 26.0), (2, 26.0)], 35.0, 0.008);
    for zone in &mut env.zones {
        zone.humidity_ratio = 0.018;
    }
    let mut plain = initialize(cfg_plain, &env);
    let mut degraded = initialize(cfg_degraded, &env);
    // A wet coil with a cycling RTF < 1 exercises post-allocation latent
    // degradation.
    let _ = run_step(
        &mut plain,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -300.0), (ZoneId(2), -300.0)],
    );
    let _ = run_step(
        &mut degraded,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -300.0), (ZoneId(2), -300.0)],
    );
    assert!(plain.last_rtf > 0.0 && plain.last_rtf < 1.0);
    let plain_shr = plain.heads[0].last_shr.unwrap();
    let degraded_shr = degraded.heads[0].last_shr.unwrap();
    assert!(
        degraded_shr > plain_shr,
        "latent degradation must raise effective SHR: {degraded_shr} vs {plain_shr}"
    );
    let plain_latent: f64 = plain
        .heads
        .iter()
        .map(|head| head.last_latent_cooling_w)
        .sum();
    let degraded_latent: f64 = degraded
        .heads
        .iter()
        .map(|head| head.last_latent_cooling_w)
        .sum();
    assert!(degraded_latent < plain_latent);
}

#[test]
fn power_limit_latent_degradation_uses_the_limited_runtime_fraction() {
    let mut plain_config = base_config();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut plain_config.cooling {
        axis.min_plr = 0.8;
    }
    plain_config.heads[0].airflow_m3_s = Some(0.04);
    plain_config.heads[1].airflow_m3_s = Some(0.04);
    let mut degraded_config = plain_config.clone();
    degraded_config.heads[0].latent_degradation_gamma = 0.5;
    degraded_config.heads[1].latent_degradation_gamma = 0.5;
    let mut env = env_with_zones(&[(1, 26.0), (2, 26.0)], 35.0, 0.008);
    for zone in &mut env.zones {
        zone.humidity_ratio = 0.018;
    }
    let capacities = [(ZoneId(1), -300.0), (ZoneId(2), -300.0)];
    let limit = ControlSignal::PowerLimit {
        max_power_w: 100.0,
        ramp_rate_w_per_s: None,
    };
    let mut plain = initialize(plain_config, &env);
    plain.apply_control(&limit).unwrap();
    let _ = run_step(&mut plain, &env, Duration::from_secs(60), &capacities);
    let mut degraded = initialize(degraded_config, &env);
    degraded.apply_control(&limit).unwrap();
    let _ = run_step(&mut degraded, &env, Duration::from_secs(60), &capacities);

    let base_shr = plain.heads[0].last_shr.unwrap();
    let expected = physics::apply_latent_degradation(base_shr, degraded.last_rtf, 0.5);
    let actual = degraded.heads[0].last_shr.unwrap();
    assert!(
        (actual - expected).abs() < 1e-12,
        "limited SHR {actual} does not use the limited RTF {}: expected {expected} from base SHR {base_shr}",
        degraded.last_rtf
    );
}

#[test]
fn checkpoint_round_trip_restores_mid_reversal_and_mid_defrost_bit_identically() {
    // Mid-reversal restore.
    let cfg = base_config();
    let heating_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let cooling_env = env_with_zones(&[(1, 30.0), (2, 30.0)], 10.0, 0.005);
    let mut a = initialize(cfg.clone(), &heating_env);
    let _ = run_step(
        &mut a,
        &heating_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
    );
    let _ = run_step(
        &mut a,
        &cooling_env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
    );
    assert_eq!(a.active_mode, OutdoorMode::Off);
    assert_eq!(a.elapsed_since_reversal_s, 120.0);
    let saved = a.save_state().unwrap();
    let mut b = initialize(cfg.clone(), &heating_env);
    b.load_state(&saved).expect("mid-reversal state restores");
    assert_eq!(a.core_output(), b.core_output());
    assert_eq!(
        a.telemetry().get(tk::ELECTRIC_KW).map(f64::to_bits),
        b.telemetry().get(tk::ELECTRIC_KW).map(f64::to_bits)
    );
    for _ in 0..5 {
        let env = &cooling_env;
        let ports_a = run_step(
            &mut a,
            env,
            Duration::from_secs(60),
            &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
        );
        let ports_b = run_step(
            &mut b,
            env,
            Duration::from_secs(60),
            &[(ZoneId(1), -1200.0), (ZoneId(2), -1200.0)],
        );
        assert_eq!(a.core_output(), b.core_output());
        assert_eq!(ports_a.electrical, ports_b.electrical);
        assert_eq!(ports_a.thermal, ports_b.thermal);
        assert_eq!(a.save_state().unwrap(), b.save_state().unwrap());
    }

    // Mid-defrost restore: discrete cycle, timed humid cold conditions, run
    // until the tracker enters Defrosting, save/restore, and compare frames.
    let mut defrost_cfg = cfg;
    defrost_cfg.defrost = DefrostConfig {
        defrost_discrete_cycle: true,
        control: crate::hvac::DefrostControl::Timed,
        defrost_time_fraction: 0.5,
        max_oat_defrost_c: 10.0,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };
    let cold_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 0.0, 0.004);
    let mut source = initialize(defrost_cfg.clone(), &cold_env);
    for _ in 0..20 {
        let _ = run_step(
            &mut source,
            &cold_env,
            Duration::from_secs(60),
            &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
        );
        if source.defrost_tracker.is_defrosting() {
            break;
        }
    }
    assert!(
        source.defrost_tracker.is_defrosting(),
        "the fixture must reach a defrosting state"
    );
    let saved = source.save_state().unwrap();
    let mut restored = initialize(defrost_cfg, &cold_env);
    restored
        .load_state(&saved)
        .expect("mid-defrost state restores");
    assert_eq!(source.core_output(), restored.core_output());
    assert_eq!(
        source.defrost_tracker.accumulated_frost_s,
        restored.defrost_tracker.accumulated_frost_s
    );
    for _ in 0..3 {
        let ports_src = run_step(
            &mut source,
            &cold_env,
            Duration::from_secs(60),
            &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
        );
        let ports_rest = run_step(
            &mut restored,
            &cold_env,
            Duration::from_secs(60),
            &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
        );
        assert_eq!(source.core_output(), restored.core_output());
        assert_eq!(ports_src.electrical, ports_rest.electrical);
        assert_eq!(source.save_state().unwrap(), restored.save_state().unwrap());
    }
}

#[test]
fn checkpoint_rejects_version_topology_trailing_and_corruption_atomically() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(cfg.clone(), &env);
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 0.0), (ZoneId(2), 0.0)],
    );
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    let telemetry_before = eq.telemetry().get(tk::CRANKCASE_KW).map(f64::to_bits);

    // Version mismatch.
    let mut wrong_version = state_before.clone();
    wrong_version[..4].copy_from_slice(&(MULTI_HEAD_MSHP_CHECKPOINT_VERSION + 1).to_le_bytes());
    let err = eq.load_state(&wrong_version).unwrap_err();
    assert!(matches!(err, hares_types::HaresError::Equipment(_)));
    assert!(err.to_string().contains("version"), "{err}");
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
    assert_eq!(
        eq.telemetry().get(tk::CRANKCASE_KW).map(f64::to_bits),
        telemetry_before
    );

    // Trailing bytes.
    let mut trailing = state_before.clone();
    trailing.push(0xAA);
    let err = eq.load_state(&trailing).unwrap_err();
    assert!(err.to_string().contains("trailing"), "{err}");
    assert_eq!(eq.save_state().unwrap(), state_before);

    // Corruption (CRC).
    let mut corrupt = state_before.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    assert!(eq.load_state(&corrupt).is_err());
    assert_eq!(eq.save_state().unwrap(), state_before);

    // Topology mismatch on an otherwise valid envelope.
    let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    decoded.topology[0].1 = "wrong_head".to_string();
    let wrong_topology = crate::try_save_versioned(
        &decoded,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();
    let err = eq.load_state(&wrong_topology).unwrap_err();
    assert!(err.to_string().contains("topology mismatch"), "{err}");
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Bounds validation fails closed as HaresError::Equipment before any
    // mutation: a negative timer and an out-of-band thermostat hysteresis.
    let mut bad_timer: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    bad_timer.outdoor.elapsed_since_reversal_s = -1.0;
    let bytes = crate::try_save_versioned(
        &bad_timer,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();
    let err = eq.load_state(&bytes).unwrap_err();
    assert!(matches!(err, hares_types::HaresError::Equipment(_)));
    assert_eq!(eq.save_state().unwrap(), state_before);

    let mut bad_band: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    bad_band.heads[0].thermostat_hysteresis_c = 0.0;
    let bytes = crate::try_save_versioned(
        &bad_band,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();
    let err = eq.load_state(&bytes).unwrap_err();
    assert!(
        matches!(err, hares_types::HaresError::Equipment(_)),
        "checkpoint validation errors are Equipment, got {err:?}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
}

#[test]
fn checkpoint_rejects_inconsistent_end_use_split_atomically() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    decoded.last_electric_heating_w += 1.0;
    let bytes = crate::try_save_versioned(
        &decoded,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();

    let err = eq.load_state(&bytes).unwrap_err();
    assert!(err.to_string().contains("end-use"), "{err}");
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    decoded.last_operating_mode = OperatingMode::Standby;
    decoded.last_electric_w = 100.0;
    decoded.heads[0].last_electric_w = 100.0;
    decoded.last_electric_heating_w = 0.0;
    decoded.last_electric_cooling_w = 100.0;
    let bytes = crate::try_save_versioned(
        &decoded,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();
    let err = eq.load_state(&bytes).unwrap_err();
    assert!(
        err.to_string().contains("end-use") && err.to_string().contains("mode"),
        "standby before any active cycle must retain its parasitics on the heating channel: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
}

#[test]
fn checkpoint_rejects_inconsistent_head_meter_split_atomically() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    for (electric_delta, reactive_delta) in [(1.0, 0.0), (0.0, 1.0)] {
        let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
            &state_before,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            EquipmentId(0),
        )
        .unwrap();
        decoded.heads[0].last_electric_w += electric_delta;
        decoded.heads[0].last_reactive_var += reactive_delta;
        let bytes = crate::try_save_versioned(
            &decoded,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
        )
        .unwrap();

        let err = eq.load_state(&bytes).unwrap_err();
        assert!(err.to_string().contains("per-head"), "{err}");
        assert_eq!(eq.save_state().unwrap(), state_before);
        assert_eq!(eq.core_output(), &core_before);
    }
}

#[test]
fn checkpoint_rejects_inconsistent_head_thermal_split_atomically() {
    let env = env_with_zones(&[(1, 28.0), (2, 28.0)], 35.0, 0.004);
    let mut eq = initialize(base_config(), &env);
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1500.0), (ZoneId(2), -1500.0)],
    );
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    for case in 0..3 {
        let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
            &state_before,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            EquipmentId(0),
        )
        .unwrap();
        match case {
            0 => *decoded.last_thermal_output_w.as_mut().unwrap() -= 100.0,
            1 => *decoded.last_sensible_cooling_w.as_mut().unwrap() -= 1.0,
            _ => *decoded.last_latent_cooling_w.as_mut().unwrap() -= 1.0,
        }
        let bytes = crate::try_save_versioned(
            &decoded,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
        )
        .unwrap();

        let err = eq.load_state(&bytes).unwrap_err();
        assert!(err.to_string().contains("per-head"), "case {case}: {err}");
        assert_eq!(eq.save_state().unwrap(), state_before);
        assert_eq!(eq.core_output(), &core_before);
    }
}

#[test]
fn checkpoint_rejects_invalid_delivery_signs_atomically() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    for case in 0..4 {
        let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
            &state_before,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            EquipmentId(0),
        )
        .unwrap();
        match case {
            0 => decoded.heads[0].last_sensible_cooling_w = 1.0,
            1 => decoded.heads[0].last_latent_cooling_w = -1.0,
            2 => decoded.last_sensible_cooling_w = Some(1.0),
            _ => decoded.last_latent_cooling_w = Some(1.0),
        }
        let bytes = crate::try_save_versioned(
            &decoded,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
        )
        .unwrap();

        let err = eq.load_state(&bytes).unwrap_err();
        assert!(
            err.to_string().contains("sign") || err.to_string().contains("non-negative"),
            "case {case}: {err}"
        );
        assert_eq!(eq.save_state().unwrap(), state_before);
        assert_eq!(eq.core_output(), &core_before);
    }
}

#[test]
fn checkpoint_rejects_out_of_range_speed_index_atomically() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    decoded.last_speed_index = 1;
    let bytes = crate::try_save_versioned(
        &decoded,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();

    let err = eq.load_state(&bytes).unwrap_err();
    assert!(err.to_string().contains("speed index"), "{err}");
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
}

#[test]
fn checkpoint_restore_accepts_valid_multispeed_speed_index() {
    let mut cfg = base_config();
    let stages = |capacities: Vec<f64>, eirs: Vec<f64>| {
        OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
            stage_capacities_w: capacities,
            stage_eirs: eirs,
            speed_control_mode:
                crate::hvac::speed_control::SpeedControlMode::MultiSpeedInterpolated,
            plf_cd: 0.25,
            min_plr: None,
            curves: None,
        })
    };
    cfg.cooling = stages(
        vec![2000.0, 3000.0, 4000.0, 5000.0],
        vec![0.4, 0.35, 0.3, 0.28],
    );
    cfg.heating = stages(
        vec![2000.0, 3000.0, 4000.0, 5000.0],
        vec![0.5, 0.42, 0.36, 0.3],
    );
    for head in &mut cfg.heads {
        head.cooling_capacity_w = 2500.0;
        head.heating_capacity_w = 2500.0;
    }
    let env = env_with_zones(&[(1, 30.0), (2, 30.0)], 35.0, 0.008);
    let mut eq = initialize(cfg, &env);
    let _ = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1600.0), (ZoneId(2), -1600.0)],
    );
    let speed_index = eq.last_speed_index;
    assert!(speed_index > 0, "the step selects a modulated stage");
    let bytes = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();

    eq.load_state(&bytes)
        .expect("a valid multi-speed checkpoint restores");
    assert_eq!(eq.last_speed_index, speed_index);
    assert_eq!(eq.core_output(), &core_before);
}

#[test]
fn three_head_steady_state_control_and_step_allocate_nothing() {
    let mut cfg = base_config();
    cfg.heads.push(head("head_c", "zone_3", 2500.0, 2200.0));
    cfg.heads[0].heating_capacity_w = 2500.0;
    cfg.heads[1].heating_capacity_w = 2500.0;
    cfg.heads[0].cooling_capacity_w = 2200.0;
    cfg.heads[1].cooling_capacity_w = 2200.0;
    cfg.cooling = identity_vrf(6600.0, 0.28);
    cfg.heating = identity_vrf(7500.0, 0.34);
    let env = env_with_zones(&[(1, 18.0), (2, 18.0), (3, 18.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    let capacities = [(ZoneId(1), 900.0), (ZoneId(2), 800.0), (ZoneId(3), 700.0)];
    // Warm-in one full step so telemetry slots, scratch and schedule markers
    // are settled.
    let _ = run_step(&mut eq, &env, Duration::from_secs(60), &capacities);

    let mut ports = ports_for(&eq);
    let before = hares_types::alloc_count::thread_allocations()
        .expect("the equipment test binary installs the counting allocator");
    eq.prepare_control(&env);
    for &(zone, capacity_w) in &capacities {
        eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
            zone,
            capacity_w,
            degraded: false,
        }))
        .unwrap();
    }
    let _ = eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    let after = hares_types::alloc_count::thread_allocations()
        .expect("the equipment test binary installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "steady-state prepare/control/step must allocate nothing, got {} allocations",
        after - before
    );
}

#[test]
fn partial_bus_availability_scales_delivery_and_power_exactly_once() {
    let cfg = base_config();
    let full_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut transfer_env = full_env.clone();
    transfer_env.grid.voltage_pu = 0.0;
    transfer_env.grid.island_bus_voltage_pu = Some(1.0);
    transfer_env.grid.main_energized_fraction = 0.5;
    let capacities = [(ZoneId(1), 2400.0), (ZoneId(2), 2400.0)];

    let mut full = initialize(cfg.clone(), &full_env);
    let full_ports = run_step(&mut full, &full_env, Duration::from_secs(60), &capacities);
    let mut partial = initialize(cfg, &transfer_env);
    let partial_ports = run_step(
        &mut partial,
        &transfer_env,
        Duration::from_secs(60),
        &capacities,
    );

    for zone in [ZoneId(1), ZoneId(2)] {
        let full_thermal = full.per_zone_thermal_output_w(zone).unwrap();
        let partial_thermal = partial.per_zone_thermal_output_w(zone).unwrap();
        assert!(
            (partial_thermal - full_thermal * 0.5).abs() <= 1e-9 * full_thermal,
            "zone {zone:?}: full {full_thermal} W, partial {partial_thermal} W"
        );
    }
    let full_fan = full.telemetry().get(tk::FAN_KW).unwrap();
    let partial_fan = partial.telemetry().get(tk::FAN_KW).unwrap();
    assert!(
        (partial_fan - full_fan * 0.5).abs() <= 1e-9 * full_fan,
        "fan: full {full_fan} W, partial {partial_fan} W"
    );
    let full_meter = metered_electric_w(&full);
    let partial_meter = metered_electric_w(&partial);
    assert!(
        (partial_meter - full_meter * 0.5).abs() <= 1e-9 * full_meter,
        "meter: full {full_meter} W, partial {partial_meter} W"
    );
    assert!(
        (partial_ports.electrical.load_power_w - full_ports.electrical.load_power_w * 0.5).abs()
            <= 1e-9 * full_ports.electrical.load_power_w
    );

    let cooling_env = env_with_zones(&[(1, 26.0), (2, 26.0)], 35.0, 0.008);
    let mut cooling_transfer_env = cooling_env.clone();
    cooling_transfer_env.grid.voltage_pu = 0.0;
    cooling_transfer_env.grid.island_bus_voltage_pu = Some(1.0);
    cooling_transfer_env.grid.main_energized_fraction = 0.5;
    let cooling_capacities = [(ZoneId(1), -1600.0), (ZoneId(2), -1600.0)];
    let mut full_cooling = initialize(base_config(), &cooling_env);
    let full_cooling_ports = run_step(
        &mut full_cooling,
        &cooling_env,
        Duration::from_secs(60),
        &cooling_capacities,
    );
    let mut partial_cooling = initialize(base_config(), &cooling_transfer_env);
    let partial_cooling_ports = run_step(
        &mut partial_cooling,
        &cooling_transfer_env,
        Duration::from_secs(60),
        &cooling_capacities,
    );
    for zone in [ZoneId(1), ZoneId(2)] {
        let full_thermal = full_cooling.per_zone_thermal_output_w(zone).unwrap();
        let partial_thermal = partial_cooling.per_zone_thermal_output_w(zone).unwrap();
        assert!((partial_thermal - full_thermal * 0.5).abs() <= 1e-9 * full_thermal.abs());
    }
    let full_cooling_meter = metered_electric_w(&full_cooling);
    let partial_cooling_meter = metered_electric_w(&partial_cooling);
    assert!((partial_cooling_meter - full_cooling_meter * 0.5).abs() <= 1e-9 * full_cooling_meter);
    for (partial, full) in partial_cooling_ports
        .humidity
        .iter()
        .zip(&full_cooling_ports.humidity)
    {
        assert!(
            (partial.moisture_mass_flow_kg_s - full.moisture_mass_flow_kg_s * 0.5).abs() <= 1e-12
        );
    }
}

#[test]
fn capacitive_reactive_power_conserves_signed_head_attribution() {
    let mut cfg = base_config();
    for head in &mut cfg.heads {
        head.fan_power_w = 0.0;
    }
    cfg.crankcase_heater_w = 0.0;
    cfg.pan_heater_w = 0.0;
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let zip = hares_physics::zip::ZipLoad::reactive_only(0.0, 0.0, 1.0, -0.9);
    let expected_ratio = zip.tan_phi();
    let mut eq = initialize_with(cfg, &env, Some(zip));
    let ports = run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)],
    );

    let expected = metered_electric_w(&eq) * expected_ratio;
    let actual = eq.core_output().flows.reactive_power_var.unwrap();
    assert!(expected < 0.0);
    assert!(
        (actual - expected).abs() <= 1e-9 * expected.abs(),
        "expected {expected} var from the active compressor, got {actual} var"
    );
    assert_eq!(
        ports.electrical.reactive_power_var.to_bits(),
        actual.to_bits()
    );
}

#[test]
fn demand_response_offsets_suppress_base_thermostat_calls() {
    for (zone_temp, expected_axis, expected_target) in [
        (18.0, hares_types::ThermostatAxis::Heating, 19.0),
        (26.0, hares_types::ThermostatAxis::Cooling, 25.0),
    ] {
        let env = env_with_zones(&[(1, zone_temp), (2, zone_temp)], 10.0, 0.005);
        let mut eq = initialize(base_config(), &env);
        eq.apply_control(&ControlSignal::DemandResponse {
            level: hares_types::DRLevel::Moderate,
            duration_s: None,
        })
        .unwrap();
        eq.prepare_control(&env);
        assert_eq!(
            eq.per_zone_setpoints_c(ZoneId(1)),
            Some((19.0, 25.0)),
            "zone telemetry must expose the same DR-adjusted runtime setpoints"
        );
        let mut targets = Vec::new();
        eq.ideal_targets(&mut targets);
        assert_eq!(targets.len(), 2);
        for target in targets {
            assert_eq!(target.axis, expected_axis);
            assert_eq!(target.target_c, expected_target);
        }
    }

    for (zone_temp, capacity_w, expected_mode) in [
        (18.5, 1200.0, OutdoorMode::Heating),
        (25.5, -1200.0, OutdoorMode::Cooling),
    ] {
        let env = env_with_zones(&[(1, zone_temp), (2, zone_temp)], 10.0, 0.005);
        let mut eq = initialize(base_config(), &env);
        eq.apply_control(&ControlSignal::DemandResponse {
            level: hares_types::DRLevel::Moderate,
            duration_s: None,
        })
        .unwrap();
        eq.prepare_control(&env);
        let mut targets = Vec::new();
        eq.ideal_targets(&mut targets);
        assert!(
            targets.is_empty(),
            "DR-adjusted thermostat must not publish a {expected_mode:?} call at {zone_temp} C"
        );
        for zone in [ZoneId(1), ZoneId(2)] {
            eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded: false,
            }))
            .unwrap();
        }
        eq.update_control(&env);
        let mut ports = ports_for(&eq);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Off)
        );
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(1)), Some(0.0));
        assert_eq!(eq.per_zone_thermal_output_w(ZoneId(2)), Some(0.0));
    }
}

#[test]
fn pure_helpers_cover_non_unity_space_fraction_and_inactive_tail() {
    let weights = [0.5, 0.3, 0.2, 0.0];
    let sf = [0.5, 0.5, 1.0, 1.0];
    let mut out = [0.0; 4];
    physics::attribute_shared_component(1000.0, &weights, &sf, &mut out);
    assert_eq!(out[3], 0.0);
    let sum: f64 = out.iter().sum();
    assert!((sum - 600.0).abs() <= 1e-12);
}

#[test]
fn head_metadata_and_zone_binding_contracts_are_canonical() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], 10.0, 0.005);
    let eq = initialize(cfg, &env);
    let table = eq.stage_table();
    assert_eq!(table.heads.len(), 2);
    assert_eq!(table.heads[0].head_id, "head_a");
    assert_eq!(table.heads[1].head_id, "head_b");
    assert_eq!(table.heads[0].zone_key, ZoneKey::from("zone_1"));
    assert!(matches!(
        table.cooling.model,
        super::MultiHeadOutdoorModelKind::VrfSysCurve
    ));
    let fields = all_telemetry_fields(&["head_a".to_string()]);
    assert!(fields.len() > 20);
}

#[test]
fn late_electrical_rejection_leaves_state_output_and_ports_unchanged() {
    let mut cfg = base_config();
    cfg.heating = identity_vrf(7000.0, 1e308);
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    eq.prepare_control(&env);
    for (zone, capacity_w) in [(ZoneId(1), 1200.0), (ZoneId(2), 1200.0)] {
        eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
            zone,
            capacity_w,
            degraded: false,
        }))
        .unwrap();
    }
    eq.update_control(&env);
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    let mut ports = ports_for(&eq);
    let ports_before = ports.clone();
    let err = eq
        .step(&env, Duration::from_secs(60), &mut ports)
        .expect_err("overflowing heater power must fail closed");
    assert!(
        format!("{err}").contains("non-finite electrical contribution"),
        "late rejection must be the typed electrical guard, got {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
    assert_eq!(ports, ports_before);
}

#[test]
fn power_limit_caps_low_load_compressor_plus_fan_at_the_meter() {
    let cfg = base_config();
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    let capacities = [(ZoneId(1), 100.0), (ZoneId(2), 100.0)];
    let mut unlimited = initialize(cfg.clone(), &env);
    let _ = run_step(&mut unlimited, &env, Duration::from_secs(60), &capacities);
    let mut eq = initialize(cfg, &env);
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 100.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    let ports = run_step(&mut eq, &env, Duration::from_secs(60), &capacities);
    let meter = metered_electric_w(&eq);
    assert!(
        meter <= 100.0,
        "PowerLimit must cap compressor plus fan draw at {meter} W"
    );
    assert!(
        (meter - 100.0).abs() < 1e-6,
        "the capped low-load step should sit at the limit, got {meter} W"
    );
    assert_eq!(ports.electrical.load_power_w, meter);
    let fan_total = eq.telemetry().get(tk::FAN_KW).unwrap();
    assert!(
        fan_total > 0.0,
        "the regression must exercise nonzero fan draw"
    );
    let expected_ratio = 100.0 / unlimited.last_electric_w;
    assert!(
        eq.last_rtf > 0.0 && eq.last_rtf <= unlimited.last_rtf * expected_ratio * (1.0 + 1e-12),
        "PowerLimit must scale the shared runtime fraction by at least the pre-allocation ratio: limited {} vs unlimited {} with ratio {expected_ratio}",
        eq.last_rtf,
        unlimited.last_rtf
    );
}

#[test]
fn delivery_preview_honors_load_and_zone_count_arbitration() {
    // LoadPriority tie: canonical zone 1 heating wins, zone 2 cooling is suppressed.
    let env = env_with_zones(&[(1, 18.0), (2, 30.0)], 10.0, 0.005);
    let mut load_eq = initialize(base_config(), &env);
    load_eq.prepare_control(&env);
    for (zone, capacity_w) in [(ZoneId(1), 1500.0), (ZoneId(2), -1500.0)] {
        load_eq
            .apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded: false,
            }))
            .unwrap();
    }
    let load_solved = [
        zone_preview(1, 20.0, 1500.0),
        zone_preview(2, 24.0, -1500.0),
    ];
    assert!(load_eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &load_solved));
    assert!(!load_eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(2), &load_solved));
    assert!(load_eq.ideal_capacities_have_delivery(&env, &load_solved));
    load_eq.update_control(&env);
    let mut ports = ports_for(&load_eq);
    load_eq
        .step(&env, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(
        load_eq.core_output().state.operating_mode,
        Some(OperatingMode::Heating)
    );
    assert!(load_eq.per_zone_thermal_output_w(ZoneId(1)).unwrap() > 0.0);
    assert_eq!(load_eq.per_zone_thermal_output_w(ZoneId(2)), Some(0.0));
    assert_eq!(
        load_eq.per_zone_unmet_sensible_w(ZoneId(2)),
        Some((0.0, 1500.0))
    );

    // ZoneCountPriority: two cooling heads beat one heating head.
    let mut cfg = base_config();
    cfg.mode_priority = ModePriority::ZoneCountPriority;
    cfg.heads.push(head("head_c", "zone_3", 3500.0, 3000.0));
    let env3 = env_with_zones(&[(1, 18.0), (2, 30.0), (3, 30.0)], 10.0, 0.005);
    let mut count_eq = initialize(cfg, &env3);
    count_eq.prepare_control(&env3);
    for (zone, capacity_w) in [
        (ZoneId(1), 1500.0),
        (ZoneId(2), -1200.0),
        (ZoneId(3), -1200.0),
    ] {
        count_eq
            .apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w,
                degraded: false,
            }))
            .unwrap();
    }
    let count_solved = [
        zone_preview(1, 20.0, 1500.0),
        zone_preview(2, 24.0, -1200.0),
        zone_preview(3, 24.0, -1200.0),
    ];
    assert!(!count_eq.ideal_capacity_has_delivery_for_zone(&env3, ZoneId(1), &count_solved));
    assert!(count_eq.ideal_capacity_has_delivery_for_zone(&env3, ZoneId(2), &count_solved));
    assert!(count_eq.ideal_capacity_has_delivery_for_zone(&env3, ZoneId(3), &count_solved));
    count_eq.update_control(&env3);
    let mut ports = ports_for(&count_eq);
    count_eq
        .step(&env3, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(
        count_eq.core_output().state.operating_mode,
        Some(OperatingMode::Cooling)
    );
    assert_eq!(count_eq.per_zone_thermal_output_w(ZoneId(1)), Some(0.0));
    assert!(count_eq.per_zone_thermal_output_w(ZoneId(2)).unwrap() < 0.0);
    assert!(count_eq.per_zone_thermal_output_w(ZoneId(3)).unwrap() < 0.0);
    assert_eq!(
        count_eq.per_zone_unmet_sensible_w(ZoneId(1)),
        Some((1500.0, 0.0))
    );
}

#[test]
fn restored_same_instant_scheduled_setpoints_re_resolve_sources() {
    let mut cfg = base_config();
    let profile = |hour11: f64, hour12: f64| {
        let mut arr = [20.0; 24];
        arr[11] = hour11;
        arr[12] = hour12;
        hares_types::ScheduleSourceConfig::DailyProfile {
            weekday: arr,
            weekend: arr,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        }
    };
    cfg.heads[0].setpoint.heating_setpoint_source = Some(profile(18.0, 19.0));
    let env_noon = env_with_zones(&[(1, 17.0), (2, 21.0)], 10.0, 0.005);
    let mut env_eleven = env_noon.clone();
    env_eleven.current_time = FixedOffset::west_opt(3600)
        .unwrap()
        .with_ymd_and_hms(2026, 6, 21, 11, 0, 0)
        .single()
        .unwrap();
    assert_eq!(env_noon.current_time, env_eleven.current_time);
    let mut source = initialize(cfg.clone(), &env_eleven);
    source.prepare_control(&env_eleven);
    assert_eq!(source.per_zone_setpoints_c(ZoneId(1)), Some((18.0, 24.0)));
    let checkpoint = source.save_state().unwrap();
    let mut live = initialize(cfg, &env_noon);
    live.prepare_control(&env_noon);
    assert_eq!(live.per_zone_setpoints_c(ZoneId(1)), Some((19.0, 24.0)));
    live.load_state(&checkpoint).expect("checkpoint restores");
    live.prepare_control(&env_eleven);
    assert_eq!(
        live.per_zone_setpoints_c(ZoneId(1)),
        Some((18.0, 24.0)),
        "restored same-instant control must re-resolve the schedule source"
    );
    let mut targets = Vec::new();
    live.ideal_targets(&mut targets);
    assert!(
        targets
            .iter()
            .any(|target| target.zone == ZoneId(1) && target.target_c == 18.0),
        "solver target must use the restored 18 C schedule, got {targets:?}"
    );
}

#[test]
fn demand_response_offsets_explicit_zone_setpoint_override() {
    let env = env_with_zones(&[(1, 16.0), (2, 21.0)], 10.0, 0.005);
    let mut eq = initialize(base_config(), &env);
    eq.apply_control(&ControlSignal::ZoneThermalSetpoint {
        zone: ZoneId(1),
        heating_setpoint_c: Some(18.0),
        cooling_setpoint_c: Some(30.0),
        deadband_c: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::DemandResponse {
        level: hares_types::DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    assert_eq!(eq.per_zone_setpoints_c(ZoneId(1)), Some((17.0, 31.0)));
    let mut targets = Vec::new();
    eq.ideal_targets(&mut targets);
    assert!(
        targets
            .iter()
            .any(|target| target.zone == ZoneId(1) && target.target_c == 17.0),
        "solver target must include the explicit override plus DR offset, got {targets:?}"
    );
    eq.update_control(&env);
    assert_eq!(
        eq.per_zone_setpoints_c(ZoneId(1)),
        Some((17.0, 31.0)),
        "per-zone telemetry must compose DR on the explicit override"
    );
    let state = eq.thermostat_setpoint_state().unwrap();
    assert_eq!(state.runtime_heating_c, Some(17.0));
    assert_eq!(state.runtime_cooling_c, Some(31.0));
}

#[test]
fn grid_emergency_keeps_active_zone_setpoint_override_in_reported_state() {
    let env = env_with_zones(&[(1, 20.0), (2, 20.0)], 10.0, 0.008);
    let mut eq = initialize(base_config(), &env);
    eq.apply_control(&ControlSignal::ZoneThermalSetpoint {
        zone: ZoneId(1),
        heating_setpoint_c: Some(18.0),
        cooling_setpoint_c: Some(30.0),
        deadband_c: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::DemandResponse {
        level: hares_types::DRLevel::GridEmergency,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);

    assert_eq!(
        eq.per_zone_setpoints_c(ZoneId(1)),
        Some((18.0, 30.0)),
        "the control path still holds the explicit override during GridEmergency"
    );
    let state = eq
        .thermostat_setpoint_state_for_zone(ZoneId(1))
        .expect("head state");
    assert_eq!(
        state.runtime_heating_c,
        Some(18.0),
        "the recorded runtime tier must report the active override: {state:?}"
    );
    assert_eq!(state.runtime_cooling_c, Some(30.0), "{state:?}");
}

#[test]
fn demand_response_uses_current_scheduled_setpoints_after_profile_transition() {
    let mut cfg = base_config();
    let mut weekday = [18.0; 24];
    weekday[12] = 20.0;
    cfg.heads[0].setpoint.heating_setpoint_source =
        Some(hares_types::ScheduleSourceConfig::DailyProfile {
            weekday,
            weekend: weekday,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
    let mut env = env_with_zones(&[(1, 18.0), (2, 21.0)], 10.0, 0.005);
    env.current_time = FixedOffset::east_opt(0)
        .unwrap()
        .with_ymd_and_hms(2026, 6, 21, 11, 0, 0)
        .single()
        .unwrap();
    let mut eq = initialize(cfg, &env);
    // Resolve the 18 C schedule before enabling DR so the transition below
    // isolates which schedule tier the DR-adjusted decision reads.
    eq.prepare_control(&env);
    eq.apply_control(&ControlSignal::DemandResponse {
        level: hares_types::DRLevel::Moderate,
        duration_s: None,
    })
    .unwrap();
    eq.prepare_control(&env);
    let mut targets = Vec::new();
    eq.ideal_targets(&mut targets);
    assert!(!targets.iter().any(|target| target.zone == ZoneId(1)));

    env.current_time = FixedOffset::east_opt(0)
        .unwrap()
        .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
        .single()
        .unwrap();
    eq.prepare_control(&env);
    targets.clear();
    eq.ideal_targets(&mut targets);
    assert!(
        targets
            .iter()
            .any(|target| target.zone == ZoneId(1) && target.target_c == 19.0),
        "the current 20 C schedule plus the -1 C DR offset must publish a 19 C target: {targets:?}"
    );
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(1),
        capacity_w: 1200.0,
        degraded: false,
    }))
    .unwrap();
    eq.update_control(&env);
    let mut ports = ports_for(&eq);
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("the published target has its solved capacity and steps successfully");
    assert!(eq.per_zone_thermal_output_w(ZoneId(1)).unwrap() > 0.0);
}

#[test]
fn init_rejects_negative_or_non_finite_head_minimum_on_off_timers() {
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 10.0, 0.005);
    for field in ["min_on_time_s", "min_off_time_s"] {
        for bad in [-1.0, -0.25] {
            let mut typed = base_config();
            match field {
                "min_on_time_s" => typed.heads[0].setpoint.min_on_time_s = Some(bad),
                "min_off_time_s" => typed.heads[0].setpoint.min_off_time_s = Some(bad),
                _ => unreachable!(),
            }
            let cfg = equipment_config(typed, "mh");
            let mut eq = MultiHeadMiniSplit::new(cfg.clone());
            assert!(
                eq.init(&cfg, &env).is_err(),
                "{field}={bad} must fail init closed"
            );
        }
        for bad in [f64::NAN, f64::INFINITY] {
            let mut typed = base_config();
            match field {
                "min_on_time_s" => typed.heads[0].setpoint.min_on_time_s = Some(bad),
                "min_off_time_s" => typed.heads[0].setpoint.min_off_time_s = Some(bad),
                _ => unreachable!(),
            }
            assert!(
                typed.validate().is_err(),
                "{field}={bad} must fail typed validation closed"
            );
        }
    }
}

#[test]
fn cross_tier_thermostat_collisions_flow_to_health_and_warnings() {
    let mut cfg = base_config();
    let mut weekday = [20.0; 24];
    weekday.fill(30.0);
    let mut weekend = weekday;
    weekend.fill(30.0);
    cfg.heads[0].setpoint.heating_setpoint_source =
        Some(hares_types::ScheduleSourceConfig::DailyProfile {
            weekday,
            weekend,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
    let mut cooling_day = [20.0; 24];
    cooling_day.fill(20.0);
    cfg.heads[0].setpoint.cooling_setpoint_source =
        Some(hares_types::ScheduleSourceConfig::DailyProfile {
            weekday: cooling_day,
            weekend: cooling_day,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
    let env = env_with_zones(&[(1, 25.0), (2, 21.0)], 10.0, 0.005);
    let mut eq = initialize(cfg, &env);
    eq.prepare_control(&env);
    eq.update_control(&env);
    let counts = eq.take_health_counts();
    assert_eq!(counts.cross_tier_deadband_events, 1);
    let mut warnings = Vec::new();
    eq.drain_warnings(&mut warnings);
    assert!(
        warnings.iter().any(|warning| {
            warning.message.contains("Multi Head Mini Split 'mh'")
                && warning.message.contains("head_a")
                && warning.message.contains("30")
                && warning.message.contains("20")
        }),
        "collision warning must name the composite and head tiers, got {warnings:?}"
    );
    assert_eq!(eq.take_health_counts().cross_tier_deadband_events, 0);
}

#[test]
fn active_mode_end_use_split_is_non_negative_and_checkpoint_restores() {
    let mut cfg = MultiHeadMiniSplitConfig {
        equipment_id: None,
        heads: vec![
            head("h1", "z1", 3255.2443514112383, 3263.0006580613554),
            head("h2", "z2", 3573.509939853102, 3597.5336293224245),
            head("h3", "z3", 3842.2351866494864, 3859.158853068948),
        ],
        cooling: identity_vrf(10_500.0, 0.28),
        heating: identity_vrf(10_500.0, 0.34),
        ..base_config()
    };
    cfg.heads[0].fan_power_w = 84.78260680567473;
    cfg.heads[1].fan_power_w = 81.5216808533296;
    cfg.heads[2].fan_power_w = 33.70377314276993;

    let env = env_with_zones(
        &[(1, 16.0), (2, 16.0), (3, 16.0)],
        5.8816092112101614,
        0.005,
    );
    let mut eq = initialize(cfg, &env);
    eq.prepare_control(&env);
    for (zone, cap) in [
        (1u16, 2948.9910502918065),
        (2u16, 1012.4037049710751),
        (3u16, 210.27978817000985),
    ] {
        eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
            zone: ZoneId(zone),
            capacity_w: cap,
            degraded: false,
        }))
        .unwrap();
    }
    eq.update_control(&env);
    let mut ports = ports_for(&eq);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    let heating_w = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_HEATING);
    let cooling_w = eq.electric_power_for_end_use(&hares_types::EndUse::HVAC_COOLING);
    assert!(
        heating_w > 0.0 && cooling_w == 0.0,
        "active heating assigns meter power to heating and exact 0.0 to cooling: heating_w={heating_w} cooling_w={cooling_w}"
    );
    assert_eq!(heating_w, metered_electric_w(&eq));

    let saved = eq.save_state().unwrap();
    eq.load_state(&saved)
        .expect("checkpoint saved after a valid heating step must restore cleanly");
}

#[test]
fn checkpoint_rejects_impossible_outdoor_mode_combinations() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let mut decoded: checkpoint::MultiHeadCheckpointState = crate::load_versioned(
        &state_before,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
    .unwrap();
    decoded.outdoor.active_mode = OutdoorMode::Off;
    decoded.outdoor.last_non_off_mode = Some(OutdoorMode::Off);
    let bytes = crate::try_save_versioned(
        &decoded,
        MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .unwrap();

    assert!(
        eq.load_state(&bytes).is_err(),
        "last_non_off_mode = Some(Off) is an impossible checkpoint state and must fail closed"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
}

#[test]
fn non_addressable_hvac_controller_exposes_metadata_and_rejects_remote_dr() {
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    let mut cfg = equipment_config(base_config(), "mh");
    cfg.hvac_controller = hares_types::HvacControllerMetadata::new(
        hares_types::HvacControllerConnectivity::Smart {
            remote_dr_addressable: hares_types::RemoteDrAddressability::NotAddressable,
        },
        hares_types::HvacControllerWiring::LowVoltage,
    );
    let mut eq = MultiHeadMiniSplit::new(cfg.clone());
    eq.init(&cfg, &env).expect("init succeeds");

    let controller = eq
        .hvac_controller()
        .expect("composite must expose resolved HVAC controller metadata");
    assert!(
        !controller.accepts_remote_dr(),
        "non-addressable controller metadata must report accepts_remote_dr() == false"
    );

    eq.prepare_control(&env);
    let dr_result = eq.apply_control(&ControlSignal::DemandResponse {
        level: hares_types::DRLevel::Moderate,
        duration_s: None,
    });
    assert!(
        dr_result.is_err(),
        "non-addressable composite must reject active remote DR signals"
    );
}

#[test]
fn vrf_overload_clamps_eir_curve_evaluation_to_validated_domain() {
    let mut cfg = base_config();
    cfg.heads[0].cooling_capacity_w = 3500.0;
    cfg.heads[1].cooling_capacity_w = 3500.0;
    cfg.piping_correction_factor_cooling = 0.8;
    let OutdoorPerformanceModel::VrfSysCurve(cooling) = &mut cfg.cooling else {
        panic!("base cooling axis is VRF");
    };
    cooling.rated_capacity_w = 5000.0;
    cooling.rated_eir = 0.3;
    cooling.eir_fplr_high = Some([3.1, -0.45, -2.55, 1.0]);
    cfg.validate()
        .expect("CR 1.4 is in the envelope and the high-PLR cubic is valid on [0, 1.5]");
    let mut warnings = Vec::new();
    let axis = physics::resolve_outdoor_axis(
        &cfg.cooling,
        None,
        cfg.piping_correction_factor_cooling,
        7000.0,
        "mh",
        "cooling",
        &mut warnings,
    )
    .expect("axis resolves");
    let input = OutdoorEvalInput {
        is_heating: false,
        oat_c: 35.0,
        entering_db_c: 24.0,
        entering_wb_c: 17.0,
        total_request_w: 7000.0,
        f_max: 1.0,
        defrost: EffectiveDefrost::inactive(),
    };
    let out = evaluate_outdoor(&axis, &input, &mut [], "mh").expect("outdoor evaluates");
    assert!(
        (out.plr_raw - 1.75).abs() < 1e-12,
        "raw PLR is reported unclamped"
    );
    assert!(
        (out.plr_eval - 1.5).abs() < 1e-12,
        "PLR_eval clamps to the validated upper bound"
    );
    assert!(
        (out.eir_fplr - 0.0625).abs() < 1e-12,
        "the cubic evaluates at PLR 1.5, not at the extrapolated 1.75"
    );
}

#[test]
fn curve_validators_reject_negative_boundary_configurations() {
    let base = base_config();
    base.validate().expect("base config valid");

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.cap_ft[0] = f64::NAN;
    }
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("must be finite")
    );

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.eir_fplr_low = [1.0, -8.0, 12.0, 0.0];
    }
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("safety floor")
    );

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.eir_fplr_high = Some([3.1, -0.45, -2.55, 1.0]);
    }
    // The high cubic alone is valid; a second check uses an interior-negative cubic.
    cfg.validate().expect("valid high cubic accepted");
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.eir_fplr_high = Some([1.0, -8.0, 12.0, 0.0]);
    }
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("safety floor")
    );

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.plf_fplr = [0.5, -2.0, 1.0];
    }
    assert!(cfg.validate().unwrap_err().to_string().contains("plf_fplr"));

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.cap_ft_high = Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("supplied together")
    );

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.cap_ft_high = Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        axis.eir_ft_high = Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("outdoor_temp_boundary_c")
    );

    let mut cfg = base.clone();
    if let OutdoorPerformanceModel::VrfSysCurve(axis) = &mut cfg.cooling {
        axis.min_plr = 1.5;
    }
    assert!(cfg.validate().unwrap_err().to_string().contains("min_plr"));

    for (label, coeffs, input_min, input_max, output_min, output_max) in [
        (
            "inverted domain",
            [0.618055, 0.381945, 0.0, 0.0],
            1.5,
            0.5,
            None,
            None,
        ),
        (
            "non-finite coefficient",
            [f64::INFINITY, 0.0, 0.0, 0.0],
            0.5,
            1.5,
            None,
            None,
        ),
        (
            "output_max below one",
            [0.618055, 0.381945, 0.0, 0.0],
            0.5,
            1.5,
            Some(1.0),
            Some(0.5),
        ),
        (
            "inverted output limits",
            [0.618055, 0.381945, 0.0, 0.0],
            0.5,
            1.5,
            Some(1.5),
            Some(1.2),
        ),
    ] {
        let mut cfg = base.clone();
        cfg.cr_curve_cooling = Some(CombinationRatioCurveConfig {
            coeffs,
            input_min,
            input_max,
            output_min,
            output_max,
        });
        let err = cfg
            .validate()
            .expect_err("invalid combination-ratio curve must fail closed");
        assert!(
            err.to_string().contains("cr_curve_cooling"),
            "{label}: {err}"
        );
    }

    let mut cfg = base.clone();
    cfg.defrost.resistive_defrost_zone_fraction = 0.25;
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("resistive_defrost_zone_fraction")
    );

    let stage_shrs_json = serde_json::json!({
        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
        "stage_eirs": [0.3, 0.28, 0.26],
        "stage_shrs": [0.85, 0.8, 0.75],
        "speed_control_mode": "MultiSpeedInterpolated",
        "plf_cd": 0.25
    });
    assert!(
        serde_json::from_value::<MultispeedOutdoorAxisConfig>(stage_shrs_json).is_err(),
        "stage_shrs is not a multi-head axis field"
    );

    let flow_bounds_json = serde_json::json!({
        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
        "stage_eirs": [0.3, 0.28, 0.26],
        "speed_control_mode": "MultiSpeedInterpolated",
        "plf_cd": 0.25,
        "curves": {
            "stages": [{}, {}, {}],
            "bounds": {"ff_min": 0.5, "ff_max": 1.2}
        }
    });
    let flow_axis: MultispeedOutdoorAxisConfig =
        serde_json::from_value(flow_bounds_json).expect("shape deserializes");
    let mut cfg = base.clone();
    cfg.cooling = OutdoorPerformanceModel::MultispeedStages(flow_axis);
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("flow-fraction")
    );

    let flow_curve_json = serde_json::json!({
        "stage_capacities_w": [2000.0, 4000.0, 6000.0],
        "stage_eirs": [0.3, 0.28, 0.26],
        "speed_control_mode": "MultiSpeedInterpolated",
        "plf_cd": 0.25,
        "curves": {
            "stages": [
                {"capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "capacity_ff": [1.0, 0.0, 0.0], "eir_ff": [1.0, 0.0, 0.0]},
                {"capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "capacity_ff": [1.0, 0.0, 0.0], "eir_ff": [1.0, 0.0, 0.0]},
                {"capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], "capacity_ff": [1.0, 0.0, 0.0], "eir_ff": [1.0, 0.0, 0.0]}
            ]
        }
    });
    let flow_curve_axis: MultispeedOutdoorAxisConfig =
        serde_json::from_value(flow_curve_json).expect("shape deserializes");
    let mut cfg = base.clone();
    cfg.cooling = OutdoorPerformanceModel::MultispeedStages(flow_curve_axis);
    assert!(
        cfg.validate()
            .unwrap_err()
            .to_string()
            .contains("flow-fraction")
    );
}

#[test]
fn legacy_fixed_defrost_power_fails_closed() {
    let mut config = base_config();
    config.defrost.defrost_power_w = 50.0;

    let err = config
        .validate_parts()
        .expect_err("the VRF model must not accept an inert fixed-power override");
    assert!(err.to_string().contains("defrost_power_w"), "{err}");
}

#[test]
fn defrost_capacity_reduction_factor_scales_capacity_and_resistive_zone_fraction_fails_closed() {
    let weather = crate::hvac::heat_pump::defrost::DefrostWeatherEval {
        active: true,
        time_fraction: 0.1,
        capacity_multiplier: 0.8,
        power_multiplier: 1.1,
        q_defrost_w: 100.0,
        runtime_scaled_power_w: 50.0,
        fixed_power_w: 0.0,
    };
    let cfg = DefrostConfig {
        capacity_reduction_factor: 0.5,
        defrost_discrete_cycle: false,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };
    let continuous = physics::compose_effective_defrost(&cfg, Some(&weather), false, 0.0, false);
    assert!((continuous.capacity_multiplier - 0.4).abs() < 1e-12);

    let discrete_cfg = DefrostConfig {
        defrost_discrete_cycle: true,
        ..cfg
    };
    let accumulating =
        physics::compose_effective_defrost(&discrete_cfg, Some(&weather), false, 0.0, true);
    assert!((accumulating.capacity_multiplier - 0.4375).abs() < 1e-12);

    let mut base = base_config();
    base.defrost = DefrostConfig {
        strategy: crate::hvac::heat_pump::defrost::DefrostStrategy::Resistive,
        resistive_defrost_capacity_w: 4000.0,
        resistive_defrost_zone_fraction: 0.25,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };
    let message = base.validate().unwrap_err().to_string();
    assert!(
        message.contains("resistive_defrost_zone_fraction"),
        "{message}"
    );
}

#[test]
fn controller_update_applies_deadband_to_every_head_and_detects_per_head_change() {
    let env = env_with_zones(&[(1, 20.0), (2, 20.0)], 5.0, 0.004);
    let mut config = base_config();
    config.heads[0].deadband_c = Some(1.0);
    config.heads[1].deadband_c = Some(2.0);
    let mut eq = initialize(config, &env);
    assert_eq!(
        eq.hvac_controller()
            .expect("composite exposes controller metadata")
            .deadband_precision_c(),
        1.0
    );

    let smart_only = hares_types::HvacControllerUpdate {
        smart_thermostat: Some(true),
        ..Default::default()
    };
    assert!(
        eq.apply_hvac_controller(smart_only)
            .expect("metadata update applies")
    );

    // The candidate band equals head 0's configured band but differs on head 1,
    // so it must not be swallowed as a no-op.
    let band_update = hares_types::HvacControllerUpdate {
        deadband_precision_c: Some(1.0),
        ..Default::default()
    };
    let candidate = eq
        .prepare_hvac_controller_update(band_update)
        .expect("band update validates against every head");
    assert!(
        eq.hvac_controller_update_changes(band_update, candidate),
        "a per-head band difference makes the update effective"
    );
    assert!(
        eq.apply_hvac_controller(band_update)
            .expect("band update applies")
    );
    for idx in 0..2 {
        assert_eq!(eq.heads[idx].thermostat.configured_hysteresis_c(), 1.0);
    }
    assert!(
        !eq.apply_hvac_controller(band_update)
            .expect("repeating the update is a valid no-op"),
        "all heads and metadata now match, so the update is a no-op"
    );
}

#[test]
fn controller_update_rejects_out_of_range_band_naming_the_head() {
    let env = env_with_zones(&[(1, 20.0), (2, 20.0)], 5.0, 0.004);
    let mut eq = initialize(base_config(), &env);
    let before = eq.save_state().expect("state saves");
    let err = eq
        .apply_hvac_controller(hares_types::HvacControllerUpdate {
            deadband_precision_c: Some(0.0),
            ..Default::default()
        })
        .expect_err("a zero configured band is outside the cycling range");
    let message = err.to_string();
    assert!(
        message.contains("head_a") && message.contains("thermostat band"),
        "{message}"
    );
    assert_eq!(eq.save_state().expect("state still saves"), before);
}

#[test]
fn checkpoint_restores_controller_metadata_and_configured_head_bands() {
    let env = env_with_zones(&[(1, 20.0), (2, 20.0)], 5.0, 0.004);
    let mut config = base_config();
    config.heads[0].deadband_c = Some(1.0);
    config.heads[1].deadband_c = Some(2.0);
    let mut source = initialize(config.clone(), &env);
    source
        .apply_hvac_controller(hares_types::HvacControllerUpdate {
            smart_thermostat: Some(true),
            deadband_precision_c: Some(1.5),
            ..Default::default()
        })
        .expect("controller update applies");
    let saved = source.save_state().expect("state saves");
    let mut restored = initialize(config, &env);
    restored.load_state(&saved).expect("state restores");
    assert_eq!(
        restored.hvac_controller(),
        source.hvac_controller(),
        "controller metadata and bands round-trip through the checkpoint"
    );
    for idx in 0..2 {
        assert_eq!(
            restored.heads[idx].thermostat.configured_hysteresis_c(),
            1.5
        );
    }
}

#[test]
fn checkpoint_rejects_impossible_operating_mode_and_reports_equipment_and_head_identity() {
    let env = env_with_zones(&[(1, 21.0), (2, 21.0)], -5.0, 0.003);
    let mut eq = initialize(base_config(), &env);
    let state_before = eq.save_state().unwrap();
    let decode = |bytes: &[u8]| -> checkpoint::MultiHeadCheckpointState {
        crate::load_versioned(
            bytes,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            EquipmentId(0),
        )
        .unwrap()
    };
    let encode = |state: &checkpoint::MultiHeadCheckpointState| -> Vec<u8> {
        crate::try_save_versioned(
            state,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
        )
        .unwrap()
    };

    let mut contradictory_active = decode(&state_before);
    contradictory_active.outdoor.active_mode = OutdoorMode::Heating;
    contradictory_active.outdoor.last_non_off_mode = Some(OutdoorMode::Cooling);
    assert!(
        eq.load_state(&encode(&contradictory_active)).is_err(),
        "active_mode vs last_non_off_mode contradiction fails closed"
    );

    let mut contradictory_operating = decode(&state_before);
    contradictory_operating.last_operating_mode = OperatingMode::Heating;
    contradictory_operating.outdoor.active_mode = OutdoorMode::Off;
    assert!(
        eq.load_state(&encode(&contradictory_operating)).is_err(),
        "last_operating_mode vs active_mode contradiction fails closed"
    );

    let mut bad_head = decode(&state_before);
    bad_head.heads[0].last_bypass_factor = 2.0;
    let err = eq
        .load_state(&encode(&bad_head))
        .expect_err("per-head validation rejects an out-of-range bypass factor");
    let message = err.to_string();
    assert!(
        message.contains("'mh'") && message.contains("head_a"),
        "the error names the equipment instance and canonical head id: {message}"
    );

    let mut bad_band = decode(&state_before);
    bad_band.heads[0].thermostat_hysteresis_c = 5.0;
    let err = eq
        .load_state(&encode(&bad_band))
        .expect_err("a mismatched thermostat hysteresis fails restore");
    let message = err.to_string();
    assert!(
        message.contains("'mh'") && message.contains("head_a"),
        "the thermostat restore error names the equipment instance and head id: {message}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
}

#[test]
fn forced_off_gates_preserve_end_use_label_in_preview_and_step() {
    let env = env_with_zones(&[(1, 28.0), (2, 28.0)], 35.0, 0.012);
    let mut eq = initialize(base_config(), &env);
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), -1500.0), (ZoneId(2), -1500.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Cooling);
    assert_eq!(eq.descriptor().end_use, hares_types::EndUse::HVAC_COOLING);

    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 0.0,
        ramp_rate_w_per_s: None,
    })
    .expect("zero power limit accepted");
    eq.prepare_control(&env);
    assert_eq!(
        eq.descriptor().end_use,
        hares_types::EndUse::HVAC_COOLING,
        "a forced-Off preview gate keeps the previous end-use label"
    );
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(1),
        capacity_w: -1500.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(2),
        capacity_w: -1500.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.update_control(&env);
    assert_eq!(
        eq.descriptor().end_use,
        hares_types::EndUse::HVAC_COOLING,
        "a forced-Off commit keeps the previous end-use label"
    );
    let mut ports = ports_for(&eq);
    eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    assert_eq!(eq.active_mode, OutdoorMode::Off);
    assert_eq!(
        eq.descriptor().end_use,
        hares_types::EndUse::HVAC_COOLING,
        "a forced-Off step keeps the previous end-use label"
    );
}

#[test]
fn mixed_axis_load_priority_preview_keeps_label_and_commit_uses_demand_weights() {
    let mut config = base_config();
    config.mode_priority = ModePriority::LoadPriority;
    config.min_mode_switch_time_s = 0.0;
    let cold_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    let mut eq = initialize(config, &cold_env);
    run_step(
        &mut eq,
        &cold_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1500.0), (ZoneId(2), 1500.0)],
    );
    assert_eq!(eq.active_mode, OutdoorMode::Heating);
    assert_eq!(eq.descriptor().end_use, hares_types::EndUse::HVAC_HEATING);

    // Force one head into heating and the other into cooling so both axes call
    // in the preview under LoadPriority with no global override.
    eq.apply_control(&ControlSignal::ZoneModeOverride {
        zone: ZoneId(1),
        mode: Some(OperatingMode::Heating),
    })
    .expect("head override accepted");
    eq.apply_control(&ControlSignal::ZoneModeOverride {
        zone: ZoneId(2),
        mode: Some(OperatingMode::Cooling),
    })
    .expect("head override accepted");
    eq.prepare_control(&cold_env);
    assert_eq!(
        eq.descriptor().end_use,
        hares_types::EndUse::HVAC_HEATING,
        "the ambiguous mixed-axis LoadPriority preview preserves the previous label"
    );

    // The demand-weighted cooling request dominates Stage 3 / Stage 9.
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(1),
        capacity_w: 1000.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(2),
        capacity_w: -4000.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.update_control(&cold_env);
    assert_eq!(
        eq.descriptor().end_use,
        hares_types::EndUse::HVAC_COOLING,
        "commit weights the exact pending demands and labels the cooling axis"
    );
    let mut ports = ports_for(&eq);
    eq.step(&cold_env, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(eq.active_mode, OutdoorMode::Cooling);
    assert_eq!(eq.descriptor().end_use, hares_types::EndUse::HVAC_COOLING);
}

#[test]
fn discrete_defrost_accumulating_multipliers_de_average_the_weather_derate() {
    use super::physics::compose_effective_defrost;
    use crate::hvac::heat_pump::constants::{
        DEFROST_CAPACITY_MULTIPLIER_BASE, DEFROST_POWER_MULTIPLIER_NUMERATOR,
    };
    use crate::hvac::heat_pump::defrost::DefrostWeatherEval;

    let weather = DefrostWeatherEval {
        active: true,
        time_fraction: 0.1,
        capacity_multiplier: 0.6,
        power_multiplier: 0.7,
        q_defrost_w: 50.0,
        runtime_scaled_power_w: 200.0,
        fixed_power_w: 0.0,
    };
    let active_fraction = 1.0 - weather.time_fraction;

    let mut on_demand = DefrostConfig::on_demand(0.9, 0.0);
    on_demand.control = crate::hvac::DefrostControl::OnDemand;
    let eff = compose_effective_defrost(&on_demand, Some(&weather), false, 0.0, true);
    assert!((eff.capacity_multiplier - DEFROST_CAPACITY_MULTIPLIER_BASE * 0.9).abs() < 1e-12);
    assert!((eff.power_multiplier - DEFROST_POWER_MULTIPLIER_NUMERATOR).abs() < 1e-12);
    assert!(!eff.discrete_defrosting);

    let mut timed = on_demand;
    timed.control = crate::hvac::DefrostControl::Timed;
    let eff = compose_effective_defrost(&timed, Some(&weather), false, 0.0, true);
    let expected_cap = (weather.capacity_multiplier / active_fraction).clamp(0.0, 1.0) * 0.9;
    let expected_power = (weather.power_multiplier / active_fraction).max(0.0);
    assert!((eff.capacity_multiplier - expected_cap).abs() < 1e-12);
    assert!((eff.power_multiplier - expected_power).abs() < 1e-12);
}

#[test]
fn staged_heating_defrost_scales_compressor_power_by_power_multiplier_only() {
    let model = OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
        stage_capacities_w: vec![2000.0, 3000.0, 4000.0],
        stage_eirs: vec![0.40, 0.35, 0.30],
        speed_control_mode: crate::hvac::SpeedControlMode::MultiSpeedInterpolated,
        plf_cd: 0.25,
        min_plr: None,
        curves: None,
    });
    let mut warnings = Vec::new();
    let axis = physics::resolve_outdoor_axis(
        &model,
        None,
        1.0,
        4000.0,
        "staged_defrost",
        "heating",
        &mut warnings,
    )
    .expect("axis resolves");
    let mut fractions = [0.0; 8];
    let defrost = EffectiveDefrost {
        active: true,
        time_fraction: 0.131_413_635_826,
        capacity_multiplier: 0.760_013_068_652,
        power_multiplier: 0.828_631_391_422,
        q_defrost_load_w: 0.0,
        power_base_w: 0.0,
        discrete_defrosting: false,
    };

    // Bracketed stage operation (above Stage-0 capacity).
    let bracket_base = OutdoorEvalInput {
        is_heating: true,
        oat_c: 0.0,
        entering_db_c: 20.0,
        entering_wb_c: 15.0,
        total_request_w: 5000.0,
        f_max: 1.0,
        defrost: EffectiveDefrost::inactive(),
    };
    let clear_bracket =
        evaluate_outdoor(&axis, &bracket_base, &mut fractions, "staged_defrost").unwrap();
    let frosted_bracket = evaluate_outdoor(
        &axis,
        &OutdoorEvalInput {
            defrost,
            ..bracket_base
        },
        &mut fractions,
        "staged_defrost",
    )
    .unwrap();
    assert!(
        (frosted_bracket.p_compressor_w / clear_bracket.p_compressor_w - defrost.power_multiplier)
            .abs()
            < 1e-6,
        "bracketed staged defrost power ratio {} must equal power_multiplier {} (not M_cap * M_power)",
        frosted_bracket.p_compressor_w / clear_bracket.p_compressor_w,
        defrost.power_multiplier
    );

    // Stage-0 cycling operation (below Stage-0 capacity).
    let stage0_base = OutdoorEvalInput {
        total_request_w: 1000.0,
        ..bracket_base
    };
    let clear_stage0 =
        evaluate_outdoor(&axis, &stage0_base, &mut fractions, "staged_defrost").unwrap();
    let frosted_stage0 = evaluate_outdoor(
        &axis,
        &OutdoorEvalInput {
            defrost,
            ..stage0_base
        },
        &mut fractions,
        "staged_defrost",
    )
    .unwrap();
    let stage0_full_power_ratio = (frosted_stage0.p_compressor_w / frosted_stage0.rtf)
        / (clear_stage0.p_compressor_w / clear_stage0.rtf);
    assert!(
        (stage0_full_power_ratio - defrost.power_multiplier).abs() < 1e-6,
        "Stage-0 cycling defrost full-power ratio {stage0_full_power_ratio} must equal power_multiplier {}",
        defrost.power_multiplier
    );
    let expected_rtf = |q_op: f64, q_min: f64| {
        let cycling_ratio = q_op / q_min;
        let plf = (0.75 + 0.25 * cycling_ratio).clamp(0.7, 1.0);
        (cycling_ratio / plf).min(1.0)
    };
    let clear_min = 2000.0_f64.max(0.5 * 4000.0);
    let frosted_min =
        (2000.0 * defrost.capacity_multiplier).max(0.5 * 4000.0 * defrost.capacity_multiplier);
    let expected_clear_rtf = expected_rtf(1000.0, clear_min);
    let expected_frosted_rtf = expected_rtf(1000.0, frosted_min);
    assert!(
        (clear_stage0.rtf - expected_clear_rtf).abs() < 1e-9,
        "Stage-0 clear cycling RTF {} must equal {expected_clear_rtf}",
        clear_stage0.rtf
    );
    assert!(
        (frosted_stage0.rtf - expected_frosted_rtf).abs() < 1e-9,
        "Stage-0 defrost cycling RTF {} must equal {expected_frosted_rtf}",
        frosted_stage0.rtf
    );

    // Discrete defrost retains the pre-defrost cycling floor even when the
    // configured min_plr sits below the bottom/top stage ratio.
    let discrete_model = OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
        stage_capacities_w: vec![2000.0, 3000.0, 4000.0],
        stage_eirs: vec![0.40, 0.35, 0.30],
        speed_control_mode: crate::hvac::SpeedControlMode::MultiSpeedInterpolated,
        plf_cd: 0.25,
        min_plr: Some(0.1),
        curves: None,
    });
    let mut discrete_warnings = Vec::new();
    let discrete_axis = physics::resolve_outdoor_axis(
        &discrete_model,
        None,
        1.0,
        4000.0,
        "staged_defrost_discrete",
        "heating",
        &mut discrete_warnings,
    )
    .expect("discrete axis resolves");
    let discrete_defrost = EffectiveDefrost {
        active: true,
        time_fraction: 1.0,
        capacity_multiplier: 0.0,
        power_multiplier: 1.0,
        q_defrost_load_w: 0.0,
        power_base_w: 240.0,
        discrete_defrosting: true,
    };
    let discrete_input = OutdoorEvalInput {
        is_heating: true,
        oat_c: 0.0,
        entering_db_c: 20.0,
        entering_wb_c: 15.0,
        total_request_w: 1000.0,
        f_max: 1.0,
        defrost: discrete_defrost,
    };
    let discrete_eval = evaluate_outdoor(
        &discrete_axis,
        &discrete_input,
        &mut fractions,
        "staged_defrost_discrete",
    )
    .expect("discrete staged defrost evaluates");
    let expected_discrete_rtf = expected_rtf(1000.0, 2000.0);
    assert!(
        (discrete_eval.rtf - expected_discrete_rtf).abs() < 1e-9,
        "discrete staged defrost RTF {} must equal {expected_discrete_rtf}",
        discrete_eval.rtf
    );
    let expected_defrost_w = discrete_defrost.power_base_w * expected_discrete_rtf;
    assert!(
        (discrete_eval.p_defrost_w - expected_defrost_w).abs() < 1e-9,
        "discrete staged defrost power {} W must equal {expected_defrost_w} W",
        discrete_eval.p_defrost_w
    );
    assert_eq!(discrete_eval.p_compressor_w, 0.0);
    assert_eq!(discrete_eval.q_eff_w, 0.0);
}

#[test]
fn default_zip_publishes_non_zero_reactive_power_and_voltage_response() {
    let mut nominal_env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    nominal_env.grid.voltage_pu = 1.0;
    let mut config = base_config();
    config.heads[0].fan_power_w = 0.0;
    config.heads[1].fan_power_w = 0.0;
    config.crankcase_heater_w = 0.0;
    config.pan_heater_w = 0.0;
    let mut nominal_eq = initialize(config.clone(), &nominal_env);
    run_step(
        &mut nominal_eq,
        &nominal_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 2000.0), (ZoneId(2), 2000.0)],
    );
    let q_nominal = nominal_eq
        .core_output()
        .flows
        .reactive_power_var
        .unwrap_or(0.0);
    let p_nominal = metered_electric_w(&nominal_eq);
    assert!(
        q_nominal.abs() > 1.0,
        "default Multi Head Mini Split should resolve a non-unity ZIP class row with reactive draw, got Q={q_nominal} var"
    );

    let mut sag_env = nominal_env.clone();
    sag_env.grid.voltage_pu = 0.90;
    let mut sag_eq = initialize(config, &sag_env);
    run_step(
        &mut sag_eq,
        &sag_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 2000.0), (ZoneId(2), 2000.0)],
    );
    let p_sag = metered_electric_w(&sag_eq);
    assert!(
        (p_sag - p_nominal).abs() > 1.0,
        "default Multi Head Mini Split should exhibit voltage response at 0.90 pu (nominal={p_nominal} W, sag={p_sag} W)"
    );
}

#[test]
fn resistive_defrost_scales_as_v_squared_with_zero_reactive_power() {
    let zip = hares_physics::zip::zip_defaults_for_class("ASHP Heater").expect("ASHP Heater ZIP");
    let mut config = base_config();
    config.heads[0].fan_power_w = 0.0;
    config.heads[1].fan_power_w = 0.0;
    config.crankcase_heater_w = 0.0;
    config.pan_heater_w = 0.0;
    config.defrost = DefrostConfig {
        control: crate::hvac::DefrostControl::Timed,
        strategy: crate::hvac::DefrostStrategy::Resistive,
        defrost_time_fraction: 0.25,
        resistive_defrost_capacity_w: 2000.0,
        resistive_defrost_zone_fraction: 0.0,
        defrost_discrete_cycle: false,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };

    let mut nominal_env = env_with_zones(&[(1, 18.0), (2, 18.0)], -2.0, 0.003);
    nominal_env.grid.voltage_pu = 1.0;
    let mut sag_env = nominal_env.clone();
    sag_env.grid.voltage_pu = 0.90;

    // Compare two valid resistive-defrost capacities (1000 W vs 3000 W) at the
    // same compressor operating point so the incremental 2000 W resistive
    // element (500 W average at 0.25 time fraction) and its reactive
    // contribution are isolated directly.
    let mut low_resistive = config.clone();
    low_resistive.defrost.resistive_defrost_capacity_w = 1000.0;
    let mut high_resistive = config;
    high_resistive.defrost.resistive_defrost_capacity_w = 3000.0;

    let mut base_eq = initialize_with(low_resistive, &sag_env, Some(zip));
    run_step(
        &mut base_eq,
        &sag_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 3000.0), (ZoneId(2), 3000.0)],
    );
    let p_base = metered_electric_w(&base_eq);
    let q_base = base_eq
        .core_output()
        .flows
        .reactive_power_var
        .unwrap_or(0.0);

    let mut res_eq = initialize_with(high_resistive, &sag_env, Some(zip));
    run_step(
        &mut res_eq,
        &sag_env,
        Duration::from_secs(60),
        &[(ZoneId(1), 3000.0), (ZoneId(2), 3000.0)],
    );
    let p_res = metered_electric_w(&res_eq);
    let q_res = res_eq.core_output().flows.reactive_power_var.unwrap_or(0.0);

    // At full runtime (rtf = 1.0), raw resistive defrost draw is 2000 * 0.25 = 500 W.
    // Under 0.90 pu sag, pure resistive draw is 500 * 0.90^2 = 405 W with 0 var.
    let expected_delta_p = 500.0 * 0.90 * 0.90;
    assert!(
        ((p_res - p_base) - expected_delta_p).abs() < 1e-6,
        "resistive defrost real power delta at 0.90 pu must follow V^2 ({expected_delta_p} W), got {} W",
        p_res - p_base
    );
    assert!(
        (q_res - q_base).abs() < 1e-6,
        "resistive defrost must contribute zero reactive power, got delta Q={} var",
        q_res - q_base
    );
}

#[test]
fn resistive_defrost_power_limit_at_elevated_voltage_caps_the_meter() {
    let zip = hares_physics::zip::zip_defaults_for_class("ASHP Heater").expect("ASHP Heater ZIP");
    let mut config = base_config();
    config.heads[0].fan_power_w = 0.0;
    config.heads[1].fan_power_w = 0.0;
    config.crankcase_heater_w = 0.0;
    config.pan_heater_w = 0.0;
    config.defrost = DefrostConfig {
        control: crate::hvac::DefrostControl::Timed,
        strategy: crate::hvac::DefrostStrategy::Resistive,
        defrost_time_fraction: 0.25,
        resistive_defrost_capacity_w: 2000.0,
        resistive_defrost_zone_fraction: 0.0,
        defrost_discrete_cycle: false,
        ..DefrostConfig::on_demand(1.0, 0.0)
    };
    let mut env = env_with_zones(&[(1, 18.0), (2, 18.0)], -2.0, 0.003);
    env.grid.voltage_pu = 1.10;
    let limit = 500.0;
    let mut eq = initialize_with(config, &env, Some(zip));
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: limit,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 3000.0), (ZoneId(2), 3000.0)],
    );
    let meter = metered_electric_w(&eq);
    assert!(
        meter <= limit + 1e-9,
        "PowerLimit must cap the metered draw including V^2-scaled resistive defrost at 1.10 pu, got {meter} W"
    );
    assert!(
        (meter - limit).abs() < 1e-6,
        "the capped high-voltage resistive step should sit at the limit, got {meter} W"
    );
}

#[test]
fn power_limit_meter_stays_at_the_limit_under_voltage_sag() {
    let run = |voltage_pu: f64, limit: f64| -> f64 {
        let mut env = env_with_zones(&[(1, 16.0), (2, 16.0)], 10.0, 0.002);
        env.grid.voltage_pu = voltage_pu;
        let mut eq = initialize(base_config(), &env);
        eq.apply_control(&ControlSignal::PowerLimit {
            max_power_w: limit,
            ramp_rate_w_per_s: None,
        })
        .unwrap();
        run_step(
            &mut eq,
            &env,
            Duration::from_secs(60),
            &[(ZoneId(1), 3000.0), (ZoneId(2), 3000.0)],
        );
        metered_electric_w(&eq)
    };
    let limit = 1200.0;
    let nominal = run(1.0, limit);
    let sag = run(0.9, limit);
    assert!(
        (nominal - limit).abs() < 1e-6,
        "nominal meter {nominal} should equal the limit {limit}"
    );
    assert!(
        (sag - limit).abs() < 1e-6,
        "meter {sag} at 0.90 pu should equal the limit {limit} (nominal was {nominal})"
    );
}

#[test]
fn delivery_preview_agrees_with_step_arbitration_across_all_heads() {
    let mut config = base_config();
    config.mode_priority = ModePriority::LoadPriority;
    config.min_mode_switch_time_s = 0.0;
    config.heads[0].setpoint.heating_setpoint_c = Some(21.0);
    config.heads[0].setpoint.cooling_setpoint_c = Some(25.0);
    config.heads[1].setpoint.heating_setpoint_c = Some(21.0);
    config.heads[1].setpoint.cooling_setpoint_c = Some(25.0);
    let env = env_with_zones(&[(1, 18.0), (2, 28.0)], 5.0, 0.004);
    let mut eq = initialize(config, &env);
    let dt = Duration::from_secs(60);

    // Step 1: 3000 W heating beats 1000 W cooling, then step() clears pending_ideal.
    run_step(
        &mut eq,
        &env,
        dt,
        &[(ZoneId(1), 3000.0), (ZoneId(2), -1000.0)],
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Heating)
    );

    // Deferred-solve shape: pending_ideal is cleared while solver returns
    // zone 1 +500 W and zone 2 -1000 W.
    eq.prepare_control(&env);
    let fresh_solved = [zone_preview(1, 21.0, 500.0), zone_preview(2, 25.0, -1000.0)];
    let deferred_heating_verdict =
        eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &fresh_solved);
    let deferred_cooling_verdict =
        eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(2), &fresh_solved);

    // Stale-reconcile shape: prior capacities remain on the heads (stale
    // +3000/-1000 selects Heating) while the solver now returns +500/-1000
    // (fresh Cooling).
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(1),
        capacity_w: 3000.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(2),
        capacity_w: -1000.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    let stale_heating_verdict =
        eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(1), &fresh_solved);
    let stale_cooling_verdict =
        eq.ideal_capacity_has_delivery_for_zone(&env, ZoneId(2), &fresh_solved);

    // Deliver the fresh capacities and commit the real step.
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(1),
        capacity_w: 500.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.apply_control(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
        zone: ZoneId(2),
        capacity_w: -1000.0,
        degraded: false,
    }))
    .expect("ideal signal accepted");
    eq.update_control(&env);
    let mut ports = ports_for(&eq);
    eq.step(&env, dt, &mut ports).expect("second step succeeds");

    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::Cooling)
    );
    assert!(eq.per_zone_thermal_output_w(ZoneId(2)).unwrap() < -1.0);
    assert!(eq.per_zone_thermal_output_w(ZoneId(1)).unwrap().abs() <= 1.0);

    assert!(
        deferred_cooling_verdict,
        "the fresh cooling head must report delivery in preview"
    );
    assert!(
        !stale_heating_verdict && stale_cooling_verdict,
        "preview must arbitrate the fresh -1000 W cooling slice, not stale +3000/-1000 W heating (stale heating={stale_heating_verdict}, stale cooling={stale_cooling_verdict}, deferred cooling={deferred_cooling_verdict})"
    );
    assert!(
        !deferred_heating_verdict,
        "suppressed heating head must not report delivery in preview when another head has larger cooling demand"
    );
}

#[test]
fn checkpoint_rejects_mode_flow_and_thermal_sign_contradictions_atomically() {
    let env = env_with_zones(&[(1, 18.0), (2, 18.0)], 5.0, 0.004);
    let mut eq = initialize(base_config(), &env);
    run_step(
        &mut eq,
        &env,
        Duration::from_secs(60),
        &[(ZoneId(1), 1500.0), (ZoneId(2), 1500.0)],
    );
    let state_before = eq.save_state().unwrap();
    let core_before = eq.core_output().clone();
    let decode = |bytes: &[u8]| -> checkpoint::MultiHeadCheckpointState {
        crate::load_versioned(
            bytes,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            EquipmentId(0),
        )
        .unwrap()
    };
    let encode = |state: &checkpoint::MultiHeadCheckpointState| -> Vec<u8> {
        crate::try_save_versioned(
            state,
            MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
        )
        .unwrap()
    };
    let set_thermal_split = |state: &mut checkpoint::MultiHeadCheckpointState, value: f64| {
        state.last_thermal_output_w = Some(value);
        for (index, head) in state.heads.iter_mut().enumerate() {
            head.last_thermal_output_w = if index == 0 { value } else { 0.0 };
        }
    };

    // Case 1: Off mode with nonzero electric flow (matching head sums & end-use split).
    let mut off_with_power = decode(&state_before);
    off_with_power.outdoor.active_mode = OutdoorMode::Off;
    off_with_power.last_operating_mode = OperatingMode::Off;
    set_thermal_split(&mut off_with_power, 0.0);
    off_with_power.last_electric_w = 100.0;
    off_with_power.last_electric_heating_w = 100.0;
    off_with_power.last_electric_cooling_w = 0.0;
    off_with_power.heads[0].last_electric_w = 100.0;
    off_with_power.heads[1].last_electric_w = 0.0;
    off_with_power.last_reactive_var = 0.0;
    off_with_power.heads[0].last_reactive_var = 0.0;
    off_with_power.heads[1].last_reactive_var = 0.0;
    let err = eq.load_state(&encode(&off_with_power)).expect_err(
        "CRC-valid checkpoint with Off mode and nonzero electric flow must fail closed",
    );
    assert!(
        err.to_string().contains("Off mode with nonzero flows"),
        "the rejection must come from the Off-mode guard, not an earlier consistency check: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 2: Heating mode with negative thermal output.
    let mut heating_negative_thermal = decode(&state_before);
    heating_negative_thermal.outdoor.active_mode = OutdoorMode::Heating;
    heating_negative_thermal.outdoor.last_non_off_mode = Some(OutdoorMode::Heating);
    heating_negative_thermal.last_operating_mode = OperatingMode::Heating;
    set_thermal_split(&mut heating_negative_thermal, -500.0);
    let err = eq
        .load_state(&encode(&heating_negative_thermal))
        .expect_err(
            "CRC-valid checkpoint with Heating mode and negative thermal output must fail closed",
        );
    assert!(
        err.to_string().contains("negative thermal output")
            && err.to_string().contains("contradicts mode"),
        "the rejection must come from the thermal-sign guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 3: Active Heating mode with zero flows.
    let mut active_zero_flows = decode(&state_before);
    active_zero_flows.outdoor.active_mode = OutdoorMode::Heating;
    active_zero_flows.outdoor.last_non_off_mode = Some(OutdoorMode::Heating);
    active_zero_flows.last_operating_mode = OperatingMode::Heating;
    active_zero_flows.last_electric_w = 0.0;
    active_zero_flows.last_electric_heating_w = 0.0;
    active_zero_flows.last_electric_cooling_w = 0.0;
    active_zero_flows.last_reactive_var = 0.0;
    active_zero_flows.last_thermal_output_w = Some(0.0);
    for head in &mut active_zero_flows.heads {
        head.last_electric_w = 0.0;
        head.last_reactive_var = 0.0;
        head.last_thermal_output_w = 0.0;
    }
    let err = eq.load_state(&encode(&active_zero_flows)).expect_err(
        "CRC-valid checkpoint with active Heating mode and zero flows must fail closed",
    );
    assert!(
        err.to_string().contains("active mode") && err.to_string().contains("zero flows"),
        "the rejection must come from the active-mode zero-flow guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 4: Cooling mode with positive thermal output.
    let mut cooling_positive_thermal = decode(&state_before);
    cooling_positive_thermal.outdoor.active_mode = OutdoorMode::Cooling;
    cooling_positive_thermal.outdoor.last_non_off_mode = Some(OutdoorMode::Cooling);
    cooling_positive_thermal.last_operating_mode = OperatingMode::Cooling;
    set_thermal_split(&mut cooling_positive_thermal, 500.0);
    cooling_positive_thermal.last_electric_heating_w = 0.0;
    cooling_positive_thermal.last_electric_cooling_w = cooling_positive_thermal.last_electric_w;
    let err = eq
        .load_state(&encode(&cooling_positive_thermal))
        .expect_err(
            "CRC-valid checkpoint with Cooling mode and positive thermal output must fail closed",
        );
    assert!(
        err.to_string().contains("positive thermal output")
            && err.to_string().contains("contradicts mode"),
        "the rejection must come from the thermal-sign guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 5: Standby mode with nonzero thermal output.
    let mut standby_with_thermal = decode(&state_before);
    standby_with_thermal.outdoor.active_mode = OutdoorMode::Off;
    standby_with_thermal.last_operating_mode = OperatingMode::Standby;
    set_thermal_split(&mut standby_with_thermal, 500.0);
    let err = eq.load_state(&encode(&standby_with_thermal)).expect_err(
        "CRC-valid checkpoint with Standby mode and nonzero thermal output must fail closed",
    );
    assert!(
        err.to_string().contains("positive thermal output")
            && err.to_string().contains("contradicts mode"),
        "the rejection must come from the thermal-sign guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 6: Off mode with nonzero reactive power only.
    let mut off_with_reactive = decode(&state_before);
    off_with_reactive.outdoor.active_mode = OutdoorMode::Off;
    off_with_reactive.last_operating_mode = OperatingMode::Off;
    off_with_reactive.last_electric_w = 0.0;
    off_with_reactive.last_electric_heating_w = 0.0;
    off_with_reactive.last_electric_cooling_w = 0.0;
    set_thermal_split(&mut off_with_reactive, 0.0);
    off_with_reactive.last_reactive_var = 50.0;
    for (index, head) in off_with_reactive.heads.iter_mut().enumerate() {
        head.last_electric_w = 0.0;
        head.last_reactive_var = if index == 0 { 50.0 } else { 0.0 };
    }
    let err = eq.load_state(&encode(&off_with_reactive)).expect_err(
        "CRC-valid checkpoint with Off mode and nonzero reactive power must fail closed",
    );
    assert!(
        err.to_string().contains("Off mode with nonzero flows"),
        "the rejection must come from the Off-mode guard, not an earlier consistency check: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    let clear_flows = |state: &mut checkpoint::MultiHeadCheckpointState| {
        state.last_electric_w = 0.0;
        state.last_reactive_var = 0.0;
        state.last_thermal_output_w = Some(0.0);
        state.last_sensible_cooling_w = Some(0.0);
        state.last_latent_cooling_w = Some(0.0);
        state.last_electric_heating_w = 0.0;
        state.last_electric_cooling_w = 0.0;
        for head in &mut state.heads {
            head.last_electric_w = 0.0;
            head.last_reactive_var = 0.0;
            head.last_thermal_output_w = 0.0;
            head.last_sensible_cooling_w = 0.0;
            head.last_coil_sensible_cooling_w = 0.0;
            head.last_latent_cooling_w = 0.0;
        }
    };

    // Case 7: Off mode with a zero-sum cancelling split of positive and
    // negative head thermal output.
    let mut off_split_thermal = decode(&state_before);
    clear_flows(&mut off_split_thermal);
    off_split_thermal.outdoor.active_mode = OutdoorMode::Off;
    off_split_thermal.last_operating_mode = OperatingMode::Off;
    off_split_thermal.heads[0].last_thermal_output_w = 100.0;
    off_split_thermal.heads[1].last_thermal_output_w = -100.0;
    let err = eq
        .load_state(&encode(&off_split_thermal))
        .expect_err("Off mode with cancelling split thermal signs must fail closed");
    assert!(
        err.to_string().contains("positive thermal output")
            && err.to_string().contains("contradicts mode"),
        "the rejection must come from the per-head thermal-sign guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 8: Cooling mode with a consistent-sum split whose positive head
    // contradicts the restored mode.
    let mut cooling_split_thermal = decode(&state_before);
    clear_flows(&mut cooling_split_thermal);
    cooling_split_thermal.outdoor.active_mode = OutdoorMode::Cooling;
    cooling_split_thermal.outdoor.last_non_off_mode = Some(OutdoorMode::Cooling);
    cooling_split_thermal.last_operating_mode = OperatingMode::Cooling;
    cooling_split_thermal.last_electric_w = 100.0;
    cooling_split_thermal.last_electric_cooling_w = 100.0;
    cooling_split_thermal.heads[0].last_electric_w = 100.0;
    cooling_split_thermal.last_thermal_output_w = Some(-100.0);
    cooling_split_thermal.heads[0].last_thermal_output_w = 500.0;
    cooling_split_thermal.heads[1].last_thermal_output_w = -600.0;
    let err = eq
        .load_state(&encode(&cooling_split_thermal))
        .expect_err("Cooling mode with a positive split head must fail closed");
    assert!(
        err.to_string().contains("positive thermal output")
            && err.to_string().contains("contradicts mode"),
        "the rejection must come from the per-head thermal-sign guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 9: Off mode with cancelling per-head reactive signs whose sum is
    // zero.
    let mut off_cancel_reactive = decode(&state_before);
    clear_flows(&mut off_cancel_reactive);
    off_cancel_reactive.outdoor.active_mode = OutdoorMode::Off;
    off_cancel_reactive.last_operating_mode = OperatingMode::Off;
    off_cancel_reactive.heads[0].last_reactive_var = 50.0;
    off_cancel_reactive.heads[1].last_reactive_var = -50.0;
    let err = eq
        .load_state(&encode(&off_cancel_reactive))
        .expect_err("Off mode with cancelling split reactive power must fail closed");
    assert!(
        err.to_string().contains("Off mode with nonzero flows"),
        "the rejection must come from the per-head Off-mode flow guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    // Case 10: cooling channels outside Cooling mode, including a channel
    // ignored by the aggregate flow check.
    let mut heating_coil_channel = decode(&state_before);
    heating_coil_channel.heads[0].last_coil_sensible_cooling_w = 25.0;
    let err = eq
        .load_state(&encode(&heating_coil_channel))
        .expect_err("Heating with a nonzero coil sensible cooling channel must fail closed");
    assert!(
        err.to_string().contains("cooling channel")
            && err.to_string().contains("zero outside Cooling"),
        "the rejection must come from the per-head cooling-channel guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    let mut heating_sensible_channel = decode(&state_before);
    heating_sensible_channel.heads[0].last_sensible_cooling_w = -25.0;
    heating_sensible_channel.last_sensible_cooling_w = Some(-25.0);
    let err = eq
        .load_state(&encode(&heating_sensible_channel))
        .expect_err("Heating with a nonzero sensible cooling channel must fail closed");
    assert!(
        err.to_string().contains("cooling channel")
            && err.to_string().contains("zero outside Cooling"),
        "the rejection must come from the per-head cooling-channel guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    let mut heating_latent_channel = decode(&state_before);
    heating_latent_channel.heads[0].last_latent_cooling_w = 10.0;
    heating_latent_channel.last_latent_cooling_w = Some(-10.0);
    let err = eq
        .load_state(&encode(&heating_latent_channel))
        .expect_err("Heating with a nonzero latent cooling channel must fail closed");
    assert!(
        err.to_string().contains("cooling channel")
            && err.to_string().contains("zero outside Cooling"),
        "the rejection must come from the per-head cooling-channel guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);

    let mut off_coil_channel = decode(&state_before);
    clear_flows(&mut off_coil_channel);
    off_coil_channel.outdoor.active_mode = OutdoorMode::Off;
    off_coil_channel.last_operating_mode = OperatingMode::Off;
    off_coil_channel.heads[0].last_coil_sensible_cooling_w = 25.0;
    let err = eq
        .load_state(&encode(&off_coil_channel))
        .expect_err("Off mode with a nonzero coil sensible cooling channel must fail closed");
    assert!(
        err.to_string().contains("cooling channel")
            && err.to_string().contains("zero outside Cooling"),
        "the rejection must come from the per-head cooling-channel guard: {err}"
    );
    assert_eq!(eq.save_state().unwrap(), state_before);
    assert_eq!(eq.core_output(), &core_before);
}
