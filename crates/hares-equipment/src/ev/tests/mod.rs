use super::*;
use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
use hares_types::{
    ControlSignal, DRLevel, EnvironmentState, EvConnectionState, GridState, PortSlots,
    SurfaceIrradiance, WeatherState, ZoneState,
};
use std::collections::HashMap;
use std::time::Duration;
// The fixture builder's override keys: the typed EvConfig's own field
// names (the raw payload path is gone).

const KEY_CHARGING_LEVEL: &str = "charging_level";
const KEY_CAPACITY_J: &str = "capacity_j";
const KEY_MAX_CHARGING_POWER_W: &str = "max_charging_power_w";
const KEY_RANGE_M: &str = "range_m";
const KEY_INITIAL_SOC: &str = "initial_soc";
const KEY_EFFICIENCY: &str = "charging_efficiency";
const KEY_L1_CURRENT_A: &str = "l1_current_a";
const KEY_L1_VOLTAGE_V: &str = "l1_voltage_v";
const KEY_BATTERY_TEMP_C: &str = "battery_temp_c";
const KEY_MIN_CHARGE_TEMP_C: &str = "min_charge_temp_c";
const KEY_FULL_POWER_TEMP_C: &str = "full_power_temp_c";
const KEY_HEATER_POWER_W: &str = "heater_power_w";
const KEY_HEATER_THRESHOLD_C: &str = "heater_threshold_c";
const KEY_THERMAL_MASS_J_PER_K: &str = "thermal_mass_j_per_k";
const KEY_UA_W_PER_K: &str = "ua_w_per_k";
const KEY_V2L_ENABLED: &str = "v2l_enabled";
const KEY_V2L_SOC_RESERVE: &str = "v2l_soc_reserve";
const KEY_V2L_MAX_DISCHARGE_W: &str = "v2l_max_discharge_w";
const KEY_V2G_ENABLED: &str = "v2g_enabled";
const KEY_V2G_SOC_RESERVE: &str = "v2g_soc_reserve";
const KEY_V2G_MAX_DISCHARGE_W: &str = "v2g_max_discharge_w";
const KEY_N_SERIES: &str = "n_series";
const KEY_N_PARALLEL: &str = "n_parallel";
const KEY_CELL_RESISTANCE_OHM: &str = "cell_resistance_ohm";
const KEY_READY_SOC: &str = "ready_soc";
const KEY_FUEL_ECONOMY_J_PER_M: &str = "fuel_economy_j_per_m";
const KEY_POWER_LIMIT_W: &str = "power_limit_w";
const KEY_CHARGER_CAPACITY_VA: &str = "charger_capacity_va";
const KEY_CC_CV_TRANSITION_SOC: &str = "cc_cv_transition_soc";
const KEY_CHARGING_STRATEGY: &str = "charging_strategy";
const KEY_PLUG_IN_POLICY: &str = "plug_in_policy";
const KEY_DRIVER_MODE: &str = "driver_mode";
const KEY_INITIAL_CONNECTION_STATE: &str = "initial_connection_state";
const KEY_POWER_FACTOR: &str = "power_factor";
const KEY_CHEMISTRY: &str = "chemistry";
const KEY_CHARGING_PRIORITY: &str = "charging_priority";
const KEY_SOC_MAX: &str = "soc_max";
const DEFAULT_CAPACITY_J: f64 = 75.0 * 3.6e6;

fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> chrono::DateTime<FixedOffset> {
    FixedOffset::east_opt(0)
        .expect("UTC offset")
        .with_ymd_and_hms(y, mo, d, h, mi, s)
        .unwrap()
}

fn sample_env() -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: hares_types::ZoneId(1),
            temperature_c: 21.0,
            humidity_ratio: 0.008,
            volume_m3: 220.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 10.0,
            outdoor_humidity_ratio: 0.005,
            outdoor_wet_bulb_c: 10.0,
            outdoor_enthalpy_j_kg: 0.0,
            wind_speed_m_s: 2.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 12.0,
            sky_temp_c: 8.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![SurfaceIrradiance {
                surface_id: 1,
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            }],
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
        current_time: dt(2026, 1, 1, 0, 0, 0),
        time_res: ChronoDuration::minutes(1),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn ev_config(raw: HashMap<String, crate::config::ConfigValue>) -> EquipmentConfig {
    // The typed EvConfig built directly, in SI: the raw EV payload path is
    // gone, so the fixture builder overrides the typed fields and requires
    // the same charging-power input as the production config.
    let get_f64 = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| raw.get(*key).and_then(crate::config::ConfigValue::as_f64))
    };
    let get_bool = |key: &str| raw.get(key).and_then(crate::config::ConfigValue::as_bool);
    let get_str = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            raw.get(*key)
                .and_then(crate::config::ConfigValue::as_str)
                .map(str::to_string)
        })
    };

    let charging_level = get_str(&[KEY_CHARGING_LEVEL]).map(|level| match level.as_str() {
        "Level1" => "L1".to_string(),
        "Level2" => "L2".to_string(),
        _ => level,
    });

    let capacity_j = get_f64(&[KEY_CAPACITY_J])
        .or_else(|| {
            // The range rule on its typed inputs: the range enters in m.
            get_f64(&[KEY_RANGE_M]).map(|range_m| {
                let economy =
                    get_f64(&[KEY_FUEL_ECONOMY_J_PER_M]).unwrap_or(DEFAULT_FUEL_ECONOMY_J_PER_M);
                range_m * economy
            })
        })
        .unwrap_or(DEFAULT_CAPACITY_J);

    // `EvConfig::max_charging_power_w` is a required `f64` with no
    // omitted-power default inside `Ev`, so the fixture builder requires
    // it too; an L1 default belongs to the Python boundary, not here.
    let max_charging_power_w = get_f64(&[KEY_MAX_CHARGING_POWER_W])
        .expect("ev_config requires max_charging_power_w (EvConfig has no omitted-power default)");

    EquipmentConfig::from_typed(
        "EV #1".to_string(),
        "EV".to_string(),
        EvConfig {
            equipment_id: raw
                .get(crate::config::KEY_EQUIPMENT_ID)
                .and_then(crate::config::ConfigValue::as_f64)
                .map(|value| value as u32),
            capacity_j,
            charging_level,
            max_charging_power_w,
            charging_efficiency: get_f64(&[KEY_EFFICIENCY]),
            l1_current_a: get_f64(&[KEY_L1_CURRENT_A]),
            l1_voltage_v: get_f64(&[KEY_L1_VOLTAGE_V]),
            soc_max: get_f64(&[KEY_SOC_MAX]),
            initial_soc: get_f64(&[KEY_INITIAL_SOC]),
            battery_temp_c: get_f64(&[KEY_BATTERY_TEMP_C]),
            min_charge_temp_c: get_f64(&[KEY_MIN_CHARGE_TEMP_C]),
            full_power_temp_c: get_f64(&[KEY_FULL_POWER_TEMP_C]),
            heater_power_w: get_f64(&[KEY_HEATER_POWER_W]),
            heater_threshold_c: get_f64(&[KEY_HEATER_THRESHOLD_C]),
            thermal_mass_j_per_k: get_f64(&[KEY_THERMAL_MASS_J_PER_K]),
            ua_w_per_k: get_f64(&[KEY_UA_W_PER_K]),
            n_series: raw
                .get(KEY_N_SERIES)
                .and_then(crate::config::ConfigValue::as_f64)
                .map(|v| v as u32),
            n_parallel: raw
                .get(KEY_N_PARALLEL)
                .and_then(crate::config::ConfigValue::as_f64)
                .map(|v| v as u32),
            cell_resistance_ohm: get_f64(&[KEY_CELL_RESISTANCE_OHM]),
            v2l_enabled: get_bool(KEY_V2L_ENABLED),
            v2l_soc_reserve: get_f64(&[KEY_V2L_SOC_RESERVE]),
            v2l_max_discharge_w: get_f64(&[KEY_V2L_MAX_DISCHARGE_W]),
            v2g_enabled: get_bool(KEY_V2G_ENABLED),
            v2g_soc_reserve: get_f64(&[KEY_V2G_SOC_RESERVE]),
            v2g_max_discharge_w: get_f64(&[KEY_V2G_MAX_DISCHARGE_W]),
            chemistry: get_str(&[KEY_CHEMISTRY]),
            fuel_economy_j_per_m: get_f64(&[KEY_FUEL_ECONOMY_J_PER_M]),
            ready_soc: get_f64(&[KEY_READY_SOC]),
            charging_strategy: get_str(&[KEY_CHARGING_STRATEGY]),
            plug_in_policy: get_str(&[KEY_PLUG_IN_POLICY]),
            power_limit_w: get_f64(&[KEY_POWER_LIMIT_W]),
            initial_connection_state: get_str(&[KEY_INITIAL_CONNECTION_STATE]),
            // Parsed through serde, exactly as the production config
            // deserialiser accepts it (case-sensitive `"Auto"` / `"Manual"`).
            driver_mode: get_str(&[KEY_DRIVER_MODE]).map(|s| {
                serde_json::from_value::<EvDriverMode>(serde_json::Value::String(s))
                    .unwrap_or_else(|e| panic!("invalid driver_mode in fixture: {e}"))
            }),
            power_factor: get_f64(&[KEY_POWER_FACTOR]),
            charger_capacity_va: get_f64(&[KEY_CHARGER_CAPACITY_VA]),
            cc_cv_transition_soc: get_f64(&[KEY_CC_CV_TRANSITION_SOC]),
            charging_priority: get_str(&[KEY_CHARGING_PRIORITY]).map(|s| match s.as_str() {
                "ExternalAuthority" => ChargingPriority::ExternalAuthority,
                _ => ChargingPriority::DeadlineGuarantee,
            }),
            discharge_respects_deadline: true,
            der_1547: None,
        },
    )
    .unwrap()
}

/// The default derate curve at one temperature, for deriving exact
/// usable-capacity expectations: `capacity = rated · SOH · derate(temp)`.
fn capacity_derate_at(temp_c: f64) -> f64 {
    crate::battery::CapacityDerateModel::default().evaluate(temp_c)
}

fn base_raw() -> HashMap<String, crate::config::ConfigValue> {
    let mut raw = HashMap::new();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L2".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw
}

trait DurationExt {
    fn minutes(n: u64) -> Duration;
}

impl DurationExt for Duration {
    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }
}

/// Telemetry encoding of `EvConnectionState::Disconnected`.
/// Matches the mapping in `Ev::emit_telemetry`: HomePluggedIn=0.0, AwayPluggedIn=1.0, Disconnected=2.0.
const TELEMETRY_STATE_DISCONNECTED: f64 = 2.0;

fn resolved_parameter(ev: &Ev, name: &str) -> f64 {
    ev.resolved_parameters()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} is a resolved parameter"))
        .value
}

fn make_4d_lut(soc_pf: &[(f64, f32)]) -> crate::ndinterp::RegularGridInterpolator {
    let soc_grid: Vec<f64> = soc_pf.iter().map(|(s, _)| *s).collect();
    let values: Vec<f32> = soc_pf.iter().map(|(_, p)| *p).collect();
    crate::ndinterp::RegularGridInterpolator::new(
        vec![soc_grid, vec![25.0], vec![1.0], vec![1.0]],
        values,
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap()
}

fn minimal_ev_config() -> EvConfig {
    EvConfig {
        equipment_id: None,
        capacity_j: 75.0 * 3.6e6,
        charging_level: None,
        max_charging_power_w: 11500.0,
        charging_efficiency: None,
        l1_current_a: None,
        l1_voltage_v: None,
        soc_max: None,
        initial_soc: None,
        battery_temp_c: None,
        min_charge_temp_c: None,
        full_power_temp_c: None,
        heater_power_w: None,
        heater_threshold_c: None,
        thermal_mass_j_per_k: None,
        ua_w_per_k: None,
        n_series: None,
        n_parallel: None,
        cell_resistance_ohm: None,
        v2l_enabled: None,
        v2l_soc_reserve: None,
        v2l_max_discharge_w: None,
        v2g_enabled: None,
        v2g_soc_reserve: None,
        v2g_max_discharge_w: None,
        chemistry: None,
        fuel_economy_j_per_m: None,
        ready_soc: None,
        charging_strategy: None,
        plug_in_policy: None,
        power_limit_w: None,
        initial_connection_state: None,
        driver_mode: None,
        power_factor: None,
        charger_capacity_va: None,
        cc_cv_transition_soc: None,
        charging_priority: None,
        discharge_respects_deadline: true,
        der_1547: None,
    }
}

// -- The IEEE 1547 response layer (der_1547) on the export function. --

fn v2g_config_with_der1547(settings: Option<crate::der1547::Der1547Settings>) -> EquipmentConfig {
    let cfg = EvConfig {
        der_1547: settings,
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        initial_soc: Some(0.8),
        ..minimal_ev_config()
    };
    EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap()
}

fn cat2_settings() -> crate::der1547::Der1547Settings {
    crate::der1547::Der1547Settings {
        category: Some(crate::der1547::Der1547Category::CatII),
        grid_code: None,
        overrides: None,
        volt_var: None,
        volt_watt: None,
        priority: None,
    }
}

fn command_v2g_discharge(ev: &mut Ev, w: f64) {
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -w,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");
}

fn approx_eq(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-6, "values differ: {a} != {b}");
}

/// Ages an EV through `days` of pure calendar degradation (disconnected, SOC
/// held constant). Under the Smith (2017) model the raw level stays above
/// nameplate at mid-SOC for years, so the reported fade floors at 0 and the
/// aged pack equals the fresh one here; tests that need a non-zero fade
/// inject one into `degradation.capacity_fade` (the state is crate-visible,
/// the pattern the precondition test uses).
fn aged_ev(days: usize) -> Ev {
    let dt = Duration::from_secs(300);
    let steps_per_day = 288usize;
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 25.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut env = sample_env();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).unwrap();
    ev.last_daily_update_day = {
        use chrono::Datelike;
        env.current_time.date_naive().num_days_from_ce()
    };
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    for _ in 0..days {
        for _ in 0..steps_per_day {
            let mut ports = PortSlots::default();
            ev.step(&env, dt, &mut ports).unwrap();
            env.current_time += ChronoDuration::seconds(dt.as_secs() as i64);
        }
    }
    ev
}

// -- island source availability and the islanded charge clamp --

/// The outage environment with an island-formed bus: a utility outage
/// (voltage 0.0) with the dwelling's island resolution holding the bus at
/// nominal, the state `island_source_available` feeds and the clamp
/// keys on.
fn outage_island_env() -> EnvironmentState {
    let mut env = sample_env();
    env.grid = GridState {
        voltage_pu: 0.0,
        frequency_hz: 60.0,
        nominal_frequency_hz: 60.0,
        island_bus_voltage_pu: Some(1.0),
        main_energized_fraction: 1.0,
        sub_buses: Vec::new(),
    };
    env
}

fn v2l_ev_at_reserve() -> Ev {
    let mut raw = base_raw();
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    ev
}

mod auto_driver;
mod charging_power;
mod config_validation;
mod continuity;
mod control_scheduling;
mod demand_response_reactive;
mod lut_degradation;
mod pack_thermal;
mod telemetry_lifecycle;
mod v2l_v2g;
mod voltage_response;
