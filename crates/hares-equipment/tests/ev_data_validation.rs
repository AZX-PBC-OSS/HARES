//! Data validation tests for EV charging defaults.
//!
//! Verifies the Level 1 charging power convention: the NREL EVI-Pro
//! `avg_power_kw` figure represents battery-side delivered power after
//! charging losses, not wall-side power. At SAE J1772 L1 baseline
//! (12 A at 120 V = 1.44 kW wall), typical grid-to-battery efficiency of
//! 85-88% yields 1.22-1.27 kW battery-side. The 1.26 kW figure corresponds
//! to ~87.5% efficiency at 1.44 kW wall, consistent with
//! NREL EVI-Pro L1 efficiency assumptions.
//!
//! Source: SAE J1772 Standard (Level 1: 120 V AC, 12-16 A = 1.44-1.92 kW)
//! Source: NREL EVI-Pro L1 grid-to-battery efficiency ~85-88%

use std::time::Duration;

use chrono::{FixedOffset, TimeZone};
use hares_equipment::{Equipment, EquipmentConfig, EvConfig, ev::Ev};
use hares_types::{EnvironmentState, GridState, PortSlots, WeatherState, ZoneId, ZoneState};

// ─── Integration test fixtures ──────────────────────────────────────────

fn default_env() -> EnvironmentState {
    EnvironmentState {
        ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
        zones: vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 21.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }],
        weather: WeatherState {
            outdoor_temp_c: 20.0,
            outdoor_humidity_ratio: 0.008,
            outdoor_wet_bulb_c: 15.0,
            outdoor_enthalpy_j_kg: 40_000.0,
            wind_speed_m_s: 0.0,
            wind_dir_deg: 0.0,
            ground_temp_c: 15.0,
            sky_temp_c: 10.0,
            pressure_kpa: 101.325,
            solar_irradiance: vec![],
            ghi_w_m2: 0.0,
            dni_w_m2: 0.0,
            dhi_w_m2: 0.0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 180.0,
            mains_temp_c: 15.0,
            rainfall_m: 0.0,
            ground_albedo: 0.2,
            ground_t_mean_c: 15.0,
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
        equipment_core: Default::default(),
        dst_offset_secs: 0,
        current_time: FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 6, 21, 12, 0, 0)
            .single()
            .expect("valid timestamp"),
        time_res: chrono::Duration::seconds(60),
        price_signal: Default::default(),
        electrical: Default::default(),
    }
}

fn l1_ev_config(
    wall_kw: f64,
    efficiency: f64,
    capacity_kwh: f64,
    initial_soc: f64,
) -> EquipmentConfig {
    EquipmentConfig::from_typed(
        "EV-L1-Test".to_string(),
        "EV".to_string(),
        EvConfig {
            equipment_id: None,
            // The source data's Capacity (kWh) figure is the external value;
            // the config is J (SI), converted once here.
            capacity_j: uom::si::f64::Energy::new::<uom::si::energy::kilowatt_hour>(capacity_kwh)
                .get::<uom::si::energy::joule>(),
            charging_level: Some("L1".to_string()),
            max_charging_power_w: uom::si::f64::Power::new::<uom::si::power::kilowatt>(wall_kw)
                .get::<uom::si::power::watt>(),
            charging_efficiency: Some(efficiency),
            l1_current_a: None,
            l1_voltage_v: None,
            soc_max: None,
            initial_soc: Some(initial_soc),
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
        },
    )
    .unwrap()
}

// ────────────────────────────────────────────────────────────────────────
// Integration tests: wall-power to battery-power relationship
// ────────────────────────────────────────────────────────────────────────

/// SAE J1772 Level 1 baseline: 12 A at 120 V = 1.44 kW wall power.
/// Source: SAE J1772 Standard.
const SAE_L1_BASELINE_WALL_KW: f64 = 1.44;

/// Typical L1 grid-to-battery efficiency from NREL EVI-Pro.
/// Source: NREL EVI-Pro L1 efficiency assumptions ~85-88%.
const TYPICAL_L1_EFFICIENCY: f64 = 0.875;

/// Verify that an EV configured with the SAE J1772 L1 baseline wall power
/// reports the expected wall-side active power, and that the battery SOC
/// increase matches the wall-to-battery efficiency relationship:
///
///   battery_energy = wall_power × time × efficiency
#[test]
fn l1_sae_baseline_charging_preserves_energy_relationship() {
    // The source data's Capacity (kWh) figure.
    let capacity_kwh = 117.6;
    let initial_soc = 0.5;
    let config = l1_ev_config(
        SAE_L1_BASELINE_WALL_KW,
        TYPICAL_L1_EFFICIENCY,
        capacity_kwh,
        initial_soc,
    );
    let mut ev = Ev::new(config.clone());
    let env = default_env();
    ev.init(&config, &env).unwrap();

    let soc_before = ev.telemetry().get("soc").unwrap_or(initial_soc);
    assert!(
        (soc_before - initial_soc).abs() < 1e-12,
        "SOC should start at initial value"
    );

    let dt = Duration::from_secs(60 * 60); // 1 hour
    let mut ports = PortSlots::default();
    ev.step(&env, dt, &mut ports).unwrap();

    let wall_w = ev
        .telemetry()
        .get("active_power_kw")
        .expect("active_power_w should be present in telemetry");

    assert!(
        (wall_w - SAE_L1_BASELINE_WALL_KW * 1000.0).abs() < 1e-6,
        "wall power should be {} W ({} kW), got {wall_w}",
        SAE_L1_BASELINE_WALL_KW * 1000.0,
        SAE_L1_BASELINE_WALL_KW
    );

    let soc_after = ev
        .telemetry()
        .get("soc")
        .expect("soc should be present in telemetry");

    // The divisor is the usable capacity (rated × the temperature derate
    // at the ambient-resolved 20 °C pack temperature), not the rated
    // value; the wall power is W (SI).
    let usable_j = capacity_kwh
        * 3.6e6
        * hares_equipment::battery::CapacityDerateModel::default().evaluate(20.0);
    let expected_soc_delta = wall_w * dt.as_secs_f64() * TYPICAL_L1_EFFICIENCY / usable_j;
    let actual_soc_delta = soc_after - soc_before;

    assert!(
        (actual_soc_delta - expected_soc_delta).abs() < 1e-9,
        "SOC delta {actual_soc_delta} should match wall_power × time × efficiency / \
         usable-capacity = {expected_soc_delta}"
    );

    // Verify the battery-side effective power matches the NREL EVI-Pro convention:
    // 1.44 kW wall × 0.875 efficiency = 1.26 kW battery-side.
    let battery_side_kw = wall_w * TYPICAL_L1_EFFICIENCY / 1000.0;
    assert!(
        (battery_side_kw - 1.26).abs() < 1e-9,
        "battery-side effective power should be 1.26 kW, got {battery_side_kw}"
    );

    // Port contribution should reflect wall-side load.
    assert!(
        ports.electrical.load_power_w > 0.0,
        "should draw power from the grid"
    );
}

/// Verify that the NREL EVI-Pro convention (1.26 kW battery-side) is consistent
/// with SAE J1772 L1 baseline wall power at the documented efficiency range.
#[test]
fn csv_convention_matches_sae_l1_baseline() {
    // The NREL EVI-Pro convention states avg_power_kw = 1.26 is battery-side.
    // SAE J1772 L1 minimum: 12 A × 120 V = 1.44 kW wall.
    // NREL EVI-Pro efficiency range: 85-88%.
    //
    // At 1.44 kW wall × 0.875 efficiency = 1.26 kW battery → exact match.
    // At 1.44 kW wall × 0.85  efficiency = 1.224 kW battery.
    // At 1.44 kW wall × 0.88  efficiency = 1.267 kW battery.

    let csv_battery_kw = 1.26;
    let wall_at_85pct = SAE_L1_BASELINE_WALL_KW * 0.85; // 1.224
    let wall_at_88pct = SAE_L1_BASELINE_WALL_KW * 0.88; // 1.2672

    assert!(
        csv_battery_kw >= wall_at_85pct && csv_battery_kw <= wall_at_88pct,
        "CSV avg_power_kw = {csv_battery_kw} kW should fall in [{wall_at_85pct}, {wall_at_88pct}] for SAE L1 at 85-88% efficiency"
    );
}
