//! The IEEE 1547 DER response layer end to end: a scenario override's
//! `der_1547` block configures the PV's inverter, and the per-DER trip
//! state surfaces in the dwelling's per-equipment telemetry. The
//! unconfigured control run pins the pre-1547 contract (the inverter
//! rides the excursion, the run's first excursion is counted).
//!
//! The nominal-frequency-aware half runs the same layer on a declared 50 Hz
//! service: a 50 Hz profile rides its own nominal, droops and trips around
//! it, and reconnects inside its own enter-service window; unconfigured PV,
//! Battery and EV watch the 50 Hz continuous-operation band; and a profile whose
//! nominal does not match the service fails closed at init for every class.

use std::path::PathBuf;
use std::time::Duration;

use hares_core::{ActionPlan, Dwelling, DwellingConfig, DwellingSettings, PreparedActionRow};
use hares_equipment::der1547::{Der1547Settings, GridCode};
use hares_equipment::ev::Ev;
use hares_equipment::{DerUpdate, Equipment, EquipmentConfig, EvConfig, StateTransferPolicy};
use hares_input::{DefaultsSource, GridServiceConfig, InputSource, WeatherInput};
use hares_types::{
    ControlSignal, EvDriverMode, InverterPriority, PortSlots, ReplayBlocker, telemetry_keys as tk,
};
use serde_json::json;

mod common;
use common::multi_der_names as der_equipment_names;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config() -> hares_input::SimulationConfig {
    sim_config_with_start("2023-06-01T00:00:00-07:00")
}

/// A six-hour run starting at `start_time`.
fn sim_config_with_start(start_time: &str) -> hares_input::SimulationConfig {
    hares_input::SimulationConfig::from_toml(&format!(
        r#"
start_time = "{start_time}"
duration = 21600
time_res = 900
"#
    ))
    .expect("the sim config parses")
}

/// The same run's config declared on a service whose nominal frequency is
/// `frequency_hz`.
fn sim_config_on(frequency_hz: f64) -> hares_input::SimulationConfig {
    let mut config = sim_config();
    config.grid = GridServiceConfig {
        frequency_hz,
        voltage_pu: 1.0,
        ..GridServiceConfig::default()
    };
    config
}

/// A midday run on the given service, so the PV array has irradiance and
/// its frequency-Watt response is observable end to end.
fn sim_config_noon_on(frequency_hz: f64) -> hares_input::SimulationConfig {
    let mut config = sim_config_with_start("2023-06-01T12:00:00-07:00");
    config.grid = GridServiceConfig {
        frequency_hz,
        voltage_pu: 1.0,
        ..GridServiceConfig::default()
    };
    config
}

/// The base-pv-battery sample dwelling (the DER golden fixture's inputs).
fn pv_battery_config(overrides: serde_json::Value) -> DwellingConfig {
    pv_battery_config_on(sim_config(), overrides)
}

/// The same dwelling on an explicitly declared grid service.
fn pv_battery_config_on(
    sim_config: hares_input::SimulationConfig,
    overrides: serde_json::Value,
) -> DwellingConfig {
    let root = repo_root();
    DwellingConfig {
        hpxml: InputSource::Path(
            root.join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml"),
        ),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, Some(overrides), 1, None),
        zone_manifest: None,
    }
}

/// A 50 Hz grid-code profile: a non-60 Hz nominal with every frequency
/// override it requires, around the IEC 60038 50 Hz service.
fn fifty_hz_der() -> serde_json::Value {
    json!({
        "category": "II",
        "overrides": {
            "nominal_freq_hz": 50.0,
            "uf2_hz": 46.5,
            "uf1_hz": 48.5,
            "of1_hz": 51.2,
            "of2_hz": 52.0,
            "es_f_low_hz": 49.5,
            "es_f_high_hz": 50.1
        }
    })
}

/// A V2G-capable EV whose IEEE 1547 layer is `der_1547` (`None` leaves the
/// layer unconfigured) and whose driver mode is `driver_mode`. The pack
/// starts well above its reserve so the export leg can run.
fn v2g_ev_config(der_1547: Option<Der1547Settings>, driver_mode: EvDriverMode) -> EquipmentConfig {
    let cfg = EvConfig {
        equipment_id: None,
        capacity_j: 8.0 * 3.6e6,
        charging_level: None,
        max_charging_power_w: 11_500.0,
        charging_efficiency: None,
        l1_current_a: None,
        l1_voltage_v: None,
        soc_max: None,
        initial_soc: Some(0.8),
        battery_temp_c: Some(20.0),
        min_charge_temp_c: None,
        full_power_temp_c: None,
        heater_power_w: Some(0.0),
        heater_threshold_c: None,
        thermal_mass_j_per_k: None,
        ua_w_per_k: None,
        n_series: None,
        n_parallel: None,
        cell_resistance_ohm: None,
        v2l_enabled: None,
        v2l_soc_reserve: None,
        v2l_max_discharge_w: None,
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        chemistry: None,
        fuel_economy_j_per_m: None,
        ready_soc: None,
        charging_strategy: None,
        plug_in_policy: None,
        power_limit_w: None,
        initial_connection_state: None,
        driver_mode: Some(driver_mode),
        power_factor: None,
        charger_capacity_va: None,
        cc_cv_transition_soc: None,
        charging_priority: None,
        discharge_respects_deadline: true,
        der_1547,
    };
    EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg)
        .expect("typed EV config")
}

/// Steps `ev` against `env` for a 15-minute export interval, with a 3 kW
/// discharge commanded so the DER layer's export branch runs.
fn discharge_step(ev: &mut Ev, env: &hares_types::EnvironmentState) {
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("the discharge setpoint is accepted");
    let mut ports = PortSlots::default();
    ev.step(env, Duration::from_secs(15 * 60), &mut ports)
        .expect("the EV steps");
}

/// The dwelling assembly's error text, with a clear failure when the
/// construction unexpectedly succeeds (`Dwelling` has no `Debug`, so
/// `expect_err` cannot be used).
fn dwelling_init_error(config: DwellingConfig, message: &str) -> String {
    match Dwelling::from_config(config) {
        Ok(_) => panic!("{message}"),
        Err(err) => err.to_string(),
    }
}

fn pv_telemetry(dwelling: &Dwelling) -> &hares_types::Telemetry {
    equipment_telemetry(dwelling, "PV")
}

fn equipment_telemetry<'a>(dwelling: &'a Dwelling, class: &str) -> &'a hares_types::Telemetry {
    dwelling
        .latest_env()
        .equipment_telemetry
        .iter()
        .find(|(name, _)| name.contains(class))
        .unwrap_or_else(|| panic!("the {class}'s telemetry snapshot is populated after a step"))
        .1
}

/// The `der_1547` surface is per equipment, and so is the unconfigured
/// layer's counted event: in a dwelling with one inverter configured and
/// the other not, the configured one's layer governs (its trip state, no
/// excursion count) while the unconfigured one rides the same excursion
/// and counts it once. Both assignments are pinned, so a fleet-wide
/// switch (or a count shared across equipment) shows as a mismatch.
#[test]
fn der_1547_configuration_and_the_excursion_count_are_per_equipment() {
    // The PV configured, the battery not.
    let config = pv_battery_config(json!({
        "PV": {"der_1547": {"category": "II"}},
        "Battery": {"bms_mode": "\"Manual\""},
    }));
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step");

    let pv = equipment_telemetry(&dwelling, "PV");
    assert_eq!(pv.get("der1547_tripped"), Some(1.0), "the PV is configured");
    assert_eq!(
        pv.get("der1547_unconfigured_excursions"),
        Some(0.0),
        "the configured PV counts nothing"
    );
    let battery = equipment_telemetry(&dwelling, "Battery");
    assert_eq!(
        battery.get("der1547_tripped"),
        Some(0.0),
        "the unconfigured battery rides the same excursion"
    );
    assert_eq!(
        battery.get("der1547_unconfigured_excursions"),
        Some(1.0),
        "the unconfigured battery counts the excursion"
    );

    // The battery configured, the PV not: the mirror, so neither class's
    // answer is an accident of the roster's order.
    let config = pv_battery_config(json!({
        "Battery": {"der_1547": {"category": "II"}, "bms_mode": "\"Manual\""},
    }));
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step");

    let pv = equipment_telemetry(&dwelling, "PV");
    assert_eq!(
        pv.get("der1547_tripped"),
        Some(0.0),
        "the unconfigured PV rides the excursion"
    );
    assert_eq!(
        pv.get("der1547_unconfigured_excursions"),
        Some(1.0),
        "the unconfigured PV counts the excursion"
    );
    let battery = equipment_telemetry(&dwelling, "Battery");
    assert_eq!(
        battery.get("der1547_tripped"),
        Some(1.0),
        "the configured battery trips"
    );
    assert_eq!(
        battery.get("der1547_unconfigured_excursions"),
        Some(0.0),
        "the configured battery counts nothing"
    );
}

/// The brownout round's F8 finding, end to end: a 0.6 pu sag (inside
/// UV1's 0.70 pu band; the Category II default clearing time 10 s is
/// reached within a 900 s step) trips the configured PV's inverter, and
/// the trip state reads in the per-equipment telemetry: `der1547_tripped`
/// 1, `der1547_trip_reason` uv1, the ride-through accumulator at the 10 s
/// window. The unconfigured control run rides the same sag with the
/// inverter online and counts the excursion.
#[test]
fn der_1547_override_trips_the_pv_and_the_trip_state_reads_end_to_end() {
    // The configured run: the scenario's PV override carries the 1547
    // block (the Category II defaults; no overrides).
    let config = pv_battery_config(json!({
        "PV": {"der_1547": {"category": "II"}},
        "Battery": {"bms_mode": "\"Manual\""},
    }));
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step");

    let telemetry = pv_telemetry(&dwelling);
    assert_eq!(
        telemetry.get("der1547_tripped"),
        Some(1.0),
        "the 0.6 pu sag trips the configured inverter, end to end"
    );
    assert_eq!(
        telemetry.get("der1547_trip_reason"),
        Some(2.0),
        "uv1 is the fired condition"
    );
    assert_eq!(
        telemetry.get("der1547_ride_through_s"),
        Some(10.0),
        "the accumulator caps at the 10 s window"
    );
    assert_eq!(telemetry.get("der1547_unconfigured_excursions"), Some(0.0));

    // The dense telemetry's per-DER trip channel carries the same state,
    // aligned with the equipment names.
    let dense = dwelling.telemetry().expect("dense telemetry");
    let idx = dense
        .equipment_names
        .iter()
        .position(|n| n.contains("PV"))
        .expect("the PV is in the dense telemetry's names");
    assert_eq!(dense.equipment_der1547_tripped[idx], 1.0);

    // The unconfigured control run: the pre-1547 contract (the inverter
    // rides the excursion as a pinned source) with the excursion counted.
    let config = pv_battery_config(json!({
        "Battery": {"bms_mode": "\"Manual\""},
    }));
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step");

    let telemetry = pv_telemetry(&dwelling);
    assert_eq!(
        telemetry.get("der1547_tripped"),
        Some(0.0),
        "unconfigured: the pre-1547 pinned-source behavior"
    );
    assert_eq!(
        telemetry.get("der1547_unconfigured_excursions"),
        Some(1.0),
        "the run's first excursion is one counted event"
    );
}

/// A step that trips more than one DER publishes every trip, and the
/// dense channel is aligned with the equipment names: each entry is that
/// equipment's own published trip state, in the roster's order. With the
/// PV's and the battery's inverters both configured, one 0.6 pu sag trips
/// both on the same step, so an ordering slip (a channel built before the
/// DERs step, or offset by one name) shows as a mismatched entry.
#[test]
fn a_simultaneous_pv_and_battery_trip_aligns_the_dense_channel() {
    let config = pv_battery_config(json!({
        "PV": {"der_1547": {"category": "II"}},
        "Battery": {"der_1547": {"category": "II"}, "bms_mode": "\"Manual\""},
    }));
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step");

    let dense = dwelling.telemetry().expect("dense telemetry");
    assert_eq!(
        dense.equipment_der1547_tripped.len(),
        dense.equipment_names.len(),
        "one trip entry per equipment"
    );
    let snapshots = &dwelling.latest_env().equipment_telemetry;
    for (idx, name) in dense.equipment_names.iter().enumerate() {
        let published = snapshots
            .get(name)
            .and_then(|tel| tel.get("der1547_tripped"))
            .unwrap_or(0.0);
        assert_eq!(
            dense.equipment_der1547_tripped[idx], published,
            "{name}: the dense entry is that equipment's own published state"
        );
    }
    for class in ["PV", "Battery"] {
        let idx = dense
            .equipment_names
            .iter()
            .position(|name| name.contains(class))
            .unwrap_or_else(|| panic!("the {class} is in the roster"));
        assert_eq!(
            dense.equipment_der1547_tripped[idx], 1.0,
            "{class}: the same sag trips every configured inverter"
        );
    }
}

/// A configured 50 Hz profile on a 50 Hz service rides its own nominal,
/// ramps down around its own deadband edge, trips on a real under-frequency
/// disturbance, and reconnects inside its own enter-service window. With the
/// old hardcoded 60 Hz tables the nominal 50.0 Hz step would trip UF2
/// immediately.
#[test]
fn configured_fifty_hz_pv_and_battery_ride_droop_trip_and_reconnect() {
    let config = pv_battery_config_on(
        sim_config_noon_on(50.0),
        json!({
            "PV": {"der_1547": fifty_hz_der()},
            "Battery": {"der_1547": fifty_hz_der(), "bms_mode": "\"Manual\""},
        }),
    );
    let mut dwelling =
        Dwelling::from_config(config).expect("a 50 Hz profile attaches to a 50 Hz service");
    dwelling.step().expect("the nominal step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_tripped"),
            Some(0.0),
            "{class} rides nominal 50.0 Hz without tripping"
        );
    }

    // Put the battery on its export leg so its droop is observable too.
    let battery_name = dwelling
        .latest_env()
        .equipment_telemetry
        .keys()
        .find(|name| name.contains("Battery"))
        .cloned()
        .expect("the battery is in the roster");
    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the battery accepts a discharge setpoint");

    // 50.536 Hz is 0.5 Hz beyond the 50.036 Hz deadband edge: the droop ramps
    // 0.5 / (50 * 0.05) = 0.2 pu down from the anchor.
    dwelling
        .set_frequency(50.536)
        .expect("50.536 Hz is in contract");
    dwelling.step().expect("the droop step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_tripped"),
            Some(0.0),
            "{class}: 50.536 Hz is inside OF1's 51.2 Hz band"
        );
        let adj = tel
            .get("der1547_fw_adj_pu")
            .expect("the droop adjustment is published");
        assert!(
            (adj + 0.2).abs() < 1e-9,
            "{class} ramps down 0.2 pu around the 50 Hz nominal, got {adj}"
        );
    }
    let battery_power_w = equipment_telemetry(&dwelling, "Battery")
        .get("active_power_kw")
        .expect("the battery publishes its port power");
    assert!(
        (battery_power_w + 1795.0).abs() < 1e-6,
        "the 6000 W inverter sheds 1200 W from its 3000 W export; the port \
         carries 1800 W of export less 5 W standby, got {battery_power_w} W"
    );

    // An under-frequency disturbance below uf1's 48.5 Hz trips UF1 (code 6).
    dwelling
        .set_frequency(47.0)
        .expect("47.0 Hz is in contract");
    dwelling.step().expect("the under-frequency step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_tripped"),
            Some(1.0),
            "{class} trips on the 47.0 Hz disturbance"
        );
        assert_eq!(
            tel.get("der1547_trip_reason"),
            Some(6.0),
            "{class} trips UF1, the 50 Hz profile's own band"
        );
    }

    // 900 s inside the 49.5..50.1 Hz enter-service window reconnects.
    dwelling
        .set_frequency(50.0)
        .expect("nominal is in contract");
    dwelling.step().expect("the reconnect step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_tripped"),
            Some(0.0),
            "{class} reconnects after 300 s inside the 50 Hz window"
        );
    }
}

/// A named AS/NZS 4777.2 Region A profile attached through `grid_code` on a
/// 50 Hz service: the single-stage under-frequency protection reports the
/// stage-1 label (UF1, code 6, never UF2), and the V2G EV's export branch
/// resolves the same profile under its energy-storage technology.
#[test]
fn configured_as_nzs_grid_code_reports_stage_one_and_governs_the_ev_storage() {
    let config = pv_battery_config_on(
        sim_config_on(50.0),
        json!({
            "PV": {"der_1547": {"grid_code": "as_nzs_4777_2_2020_a2_region_a"}},
            "Battery": {
                "der_1547": {"grid_code": "as_nzs_4777_2_2020_a2_region_a"},
                "bms_mode": "\"Manual\""
            },
        }),
    );
    let mut dwelling = Dwelling::from_config(config).expect("the grid code attaches");
    dwelling.step().expect("the nominal step");
    dwelling
        .set_frequency(46.5)
        .expect("46.5 Hz is in contract");
    dwelling.step().expect("the under-frequency step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(tel.get("der1547_tripped"), Some(1.0), "{class} trips");
        assert_eq!(
            tel.get("der1547_trip_reason"),
            Some(6.0),
            "{class} reports the single stage's UF1 label, never UF2"
        );
    }

    // The EV's export branch resolves the grid code as an energy-storage
    // inverter: the profile attaches and governs it at nominal.
    let mut env = dwelling.latest_env().clone();
    env.grid.frequency_hz = 50.0;
    let ev_config = v2g_ev_config(
        Some(Der1547Settings::from_grid_code(
            GridCode::AsNzs4777_2RegionA,
        )),
        EvDriverMode::Auto,
    );
    let mut ev = Ev::new(ev_config.clone());
    ev.init(&ev_config, &env)
        .expect("the EV's energy-storage profile attaches");
    discharge_step(&mut ev, &env);
    assert_eq!(ev.telemetry().get("der1547_tripped"), Some(0.0));
}

/// Unconfigured PV and Battery on a 50 Hz service watch the primary-source
/// continuous-operation band shared by EN 50549-1 and IEC 61727: no
/// excursion at 50.0 Hz, and one just outside each exact [49.0, 51.0] Hz
/// bound (including 48.75 Hz, the old proportional heuristic's edge).
#[test]
fn unconfigured_pv_and_battery_watch_the_fifty_hz_band() {
    let config = pv_battery_config_on(
        sim_config_on(50.0),
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    );
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the nominal step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_unconfigured_excursions"),
            Some(0.0),
            "{class} at nominal 50.0 Hz is not an excursion"
        );
    }

    // 48.99 Hz is just below the 49.0 Hz bound.
    dwelling
        .set_frequency(48.99)
        .expect("48.99 Hz is in contract");
    dwelling.step().expect("the under-frequency step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_unconfigured_excursions"),
            Some(1.0),
            "{class} flags 48.99 Hz as an excursion"
        );
    }

    // Back inside the band, then just above the scaled 51.0 Hz bound: a
    // fresh excursion is counted.
    dwelling
        .set_frequency(50.0)
        .expect("nominal is in contract");
    dwelling.step().expect("the recovery step");
    dwelling
        .set_frequency(51.01)
        .expect("51.01 Hz is in contract");
    dwelling.step().expect("the over-frequency step");
    for class in ["PV", "Battery"] {
        let tel = equipment_telemetry(&dwelling, class);
        assert_eq!(
            tel.get("der1547_unconfigured_excursions"),
            Some(2.0),
            "{class} flags 51.01 Hz as an excursion"
        );
    }
}

/// An unconfigured V2G EV on a 50 Hz service watches the same explicit
/// band: its export branch runs against the real dwelling environment, so
/// the declared nominal reaches the EV's excursion detector.
#[test]
fn an_unconfigured_v2g_ev_watches_the_fifty_hz_band() {
    let config = pv_battery_config_on(
        sim_config_on(50.0),
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    );
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    let env = dwelling.latest_env().clone();

    let ev_config = v2g_ev_config(None, EvDriverMode::Auto);
    let mut ev = Ev::new(ev_config.clone());
    ev.init(&ev_config, &env).expect("init the unconfigured EV");

    discharge_step(&mut ev, &env);
    assert_eq!(
        ev.telemetry().get("der1547_unconfigured_excursions"),
        Some(0.0),
        "50.0 Hz is nominal on a 50 Hz service"
    );

    let mut low = env.clone();
    low.grid.frequency_hz = 48.99;
    discharge_step(&mut ev, &low);
    assert_eq!(
        ev.telemetry().get("der1547_unconfigured_excursions"),
        Some(1.0),
        "48.99 Hz is below the 49.0 Hz bound"
    );

    discharge_step(&mut ev, &env);
    let mut high = env.clone();
    high.grid.frequency_hz = 51.01;
    discharge_step(&mut ev, &high);
    assert_eq!(
        ev.telemetry().get("der1547_unconfigured_excursions"),
        Some(2.0),
        "51.01 Hz is above the 51.0 Hz bound"
    );
}

/// A configured 50 Hz EV profile on a 50 Hz service rides nominal, droops and
/// trips around its own nominal, and reconnects inside its own window: the
/// export branch's controller reads the service's declared nominal.
#[test]
fn a_configured_fifty_hz_ev_rides_droops_trips_and_reconnects() {
    let config = pv_battery_config_on(
        sim_config_on(50.0),
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    );
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    dwelling.step().expect("the first step");
    let env = dwelling.latest_env().clone();

    let ev_config = v2g_ev_config(
        Some(serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses")),
        EvDriverMode::Auto,
    );
    let mut ev = Ev::new(ev_config.clone());
    ev.init(&ev_config, &env)
        .expect("a 50 Hz EV profile attaches to a 50 Hz service");

    discharge_step(&mut ev, &env);
    assert_eq!(
        ev.telemetry().get("der1547_tripped"),
        Some(0.0),
        "the EV rides nominal 50.0 Hz"
    );

    let mut high = env.clone();
    high.grid.frequency_hz = 50.536;
    discharge_step(&mut ev, &high);
    assert_eq!(
        ev.telemetry().get("der1547_tripped"),
        Some(0.0),
        "50.536 Hz is inside OF1's 51.2 Hz band"
    );
    let adj = ev
        .telemetry()
        .get("der1547_fw_adj_pu")
        .expect("the EV publishes its droop adjustment");
    assert!(
        (adj + 0.2).abs() < 1e-9,
        "the EV ramps down 0.2 pu around the 50 Hz nominal, got {adj}"
    );
    let power_w = ev
        .telemetry()
        .get("active_power_kw")
        .expect("the EV publishes its port power");
    assert!(
        (power_w + 2000.0).abs() < 1e-6,
        "the 5000 W inverter sheds 1000 W from its 3000 W export, got {power_w} W"
    );

    let mut low = env.clone();
    low.grid.frequency_hz = 47.0;
    discharge_step(&mut ev, &low);
    assert_eq!(
        ev.telemetry().get("der1547_tripped"),
        Some(1.0),
        "the EV trips on the 47.0 Hz disturbance"
    );
    assert_eq!(
        ev.telemetry().get("der1547_trip_reason"),
        Some(6.0),
        "UF1, the 50 Hz profile's own band"
    );

    discharge_step(&mut ev, &env);
    assert_eq!(
        ev.telemetry().get("der1547_tripped"),
        Some(0.0),
        "900 s inside the 50 Hz window reconnects"
    );
}

/// A V2G EV attached to a 50 Hz dwelling uses the same declared service
/// through roster assembly and the dwelling's dispatch loop, not only when
/// the equipment is driven directly.
#[test]
fn a_configured_fifty_hz_ev_rides_and_droops_through_dwelling_dispatch() {
    let config = pv_battery_config_on(
        sim_config_noon_on(50.0),
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    );
    let mut dwelling = Dwelling::from_config(config).expect("construction");
    let ev_config = v2g_ev_config(
        Some(serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses")),
        EvDriverMode::Manual,
    );
    let mut ev = Ev::new(ev_config.clone());
    ev.init(&ev_config, dwelling.latest_env())
        .expect("the 50 Hz EV attaches to the 50 Hz dwelling");
    dwelling
        .add_equipment(Box::new(ev))
        .expect("the manual EV joins the dwelling roster without a built-in driver");

    dwelling.step().expect("the nominal step");
    let ev = equipment_telemetry(&dwelling, "EV #1");
    assert_eq!(ev.get("der1547_tripped"), Some(0.0));

    dwelling
        .apply_control_validated(
            "EV #1",
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the dwelling dispatches the EV export");
    dwelling
        .set_frequency(50.536)
        .expect("50.536 Hz is in contract");
    dwelling.step().expect("the droop step");

    let ev = equipment_telemetry(&dwelling, "EV #1");
    assert_eq!(ev.get("der1547_tripped"), Some(0.0));
    let adjustment = ev
        .get("der1547_fw_adj_pu")
        .expect("the EV publishes its droop adjustment");
    assert!(
        (adjustment + 0.2).abs() < 1e-9,
        "the rostered EV droops around the declared 50 Hz service, got {adjustment}"
    );
    let power_w = ev
        .get("active_power_kw")
        .expect("the EV publishes its port power");
    assert!(
        (power_w + 2000.0).abs() < 1e-6,
        "the 5000 W inverter sheds 1000 W from the 3000 W export, got {power_w} W"
    );
}

/// A profile whose nominal frequency does not match the declared service
/// fails closed at init for every equipment class, and a matching profile is
/// accepted. PV and Battery fail through the dwelling assembly; the EV fails
/// through its own init against the real dwelling environment.
#[test]
fn a_der_profile_nominal_must_match_the_service_for_every_class() {
    // PV: a 60 Hz profile on a 50 Hz service fails at dwelling assembly.
    let err = dwelling_init_error(
        pv_battery_config_on(
            sim_config_on(50.0),
            json!({
                "PV": {"der_1547": {"category": "II"}},
                "Battery": {"bms_mode": "\"Manual\""},
            }),
        ),
        "a 60 Hz PV profile cannot attach to a 50 Hz service",
    );
    assert!(err.contains("simulation.grid.frequency_hz"), "{err}");

    // Battery: the same, through the battery's own init.
    let err = dwelling_init_error(
        pv_battery_config_on(
            sim_config_on(50.0),
            json!({"Battery": {"der_1547": {"category": "II"}, "bms_mode": "\"Manual\""}}),
        ),
        "a 60 Hz battery profile cannot attach to a 50 Hz service",
    );
    assert!(err.contains("simulation.grid.frequency_hz"), "{err}");

    // The reverse: a 50 Hz profile on the default 60 Hz service.
    let err = dwelling_init_error(
        pv_battery_config(json!({
            "PV": {"der_1547": fifty_hz_der()},
            "Battery": {"bms_mode": "\"Manual\""},
        })),
        "a 50 Hz PV profile cannot attach to a 60 Hz service",
    );
    assert!(err.contains("simulation.grid.frequency_hz"), "{err}");

    // Battery: the reverse mismatch fails through the same production assembly.
    let err = dwelling_init_error(
        pv_battery_config(json!({
            "Battery": {"der_1547": fifty_hz_der(), "bms_mode": "\"Manual\""},
        })),
        "a 50 Hz battery profile cannot attach to a 60 Hz service",
    );
    assert!(err.contains("simulation.grid.frequency_hz"), "{err}");

    // The EV: a 60 Hz profile on the real 50 Hz environment fails at init.
    let mut dwelling = Dwelling::from_config(pv_battery_config_on(
        sim_config_on(50.0),
        json!({"Battery": {"bms_mode": "\"Manual\""}}),
    ))
    .expect("construction");
    dwelling.step().expect("the first step");
    let env = dwelling.latest_env().clone();

    let sixty_ev = v2g_ev_config(
        Some(serde_json::from_value(json!({"category": "II"})).expect("the 60 Hz profile parses")),
        EvDriverMode::Auto,
    );
    let mut ev = Ev::new(sixty_ev.clone());
    let err = ev
        .init(&sixty_ev, &env)
        .expect_err("a 60 Hz EV profile cannot attach to a 50 Hz service");
    assert!(
        err.to_string().contains("simulation.grid.frequency_hz"),
        "{err}"
    );

    // The control: the matching 50 Hz profile attaches cleanly.
    let fifty_ev = v2g_ev_config(
        Some(serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses")),
        EvDriverMode::Auto,
    );
    let mut ev = Ev::new(fifty_ev.clone());
    ev.init(&fifty_ev, &env)
        .expect("a 50 Hz EV profile attaches to a 50 Hz service");

    // And a 50 Hz profile on a 60 Hz service fails for the EV too.
    let mut sixty_dwelling = Dwelling::from_config(pv_battery_config(json!({
        "Battery": {"bms_mode": "\"Manual\""},
    })))
    .expect("construction");
    sixty_dwelling.step().expect("the first step");
    let env_60 = sixty_dwelling.latest_env().clone();
    let mut ev = Ev::new(fifty_ev.clone());
    let err = ev
        .init(&fifty_ev, &env_60)
        .expect_err("a 50 Hz EV profile cannot attach to a 60 Hz service");
    assert!(
        err.to_string().contains("simulation.grid.frequency_hz"),
        "{err}"
    );
}

fn named_telemetry<'a>(dwelling: &'a Dwelling, name: &str) -> &'a hares_types::Telemetry {
    dwelling
        .latest_env()
        .equipment_telemetry
        .get(name)
        .unwrap_or_else(|| panic!("'{name}' publishes telemetry"))
}

fn approx(value: f64, expected: f64) -> f64 {
    (value - expected).abs()
}

fn updated_profile() -> Der1547Settings {
    serde_json::from_value(json!({
        "category": "III",
        "volt_watt": {"open_loop_response_time_s": 0.0},
        "priority": "Watt",
    }))
    .expect("the replacement profile parses")
}

fn update_all_ders(
    dwelling: &mut Dwelling,
    names: &(String, String, String),
    settings: &Der1547Settings,
) {
    for (name, capacity_va) in [(&names.0, 5200.0), (&names.1, 7200.0), (&names.2, 6600.0)] {
        let changed = dwelling
            .update_der(
                name,
                &DerUpdate {
                    inverter_capacity_va: Some(capacity_va),
                    der_1547: Some(Some(settings.clone())),
                },
            )
            .expect("the combined DER update succeeds");
        assert!(changed, "{name}: the update changes the rating and profile");
    }
}

/// The assembled multi-DER dwelling: real PV, Battery and Ev equipment from
/// the parity fixture, all configured for Category B Volt-VAR/Volt-Watt and
/// driven through the dwelling's real control dispatch.
fn multi_der_dwelling() -> Dwelling {
    common::build_multi_der_dwelling(
        "2023-06-01T12:00:00-07:00",
        7200,
        900,
        &common::der_voltage_profile(900.0),
    )
}

/// The multi-DER system end to end: autonomous Volt-VAR/Volt-Watt on PV,
/// Battery and Ev, external reactive and power-factor overrides that leave
/// Volt-Watt active, an `ActionPlan` `release` row returning to the Volt-VAR
/// curve with bumpless transfer, and a live `InverterPriorityMode` changing
/// which component yields in the VA circle.
#[test]
fn assembled_multi_der_voltage_response_overrides_release_and_priority() {
    let mut dwelling = multi_der_dwelling();
    let (pv_name, battery_name, ev_name) = der_equipment_names(&dwelling);
    let names = [&pv_name, &battery_name, &ev_name];

    // Give the storage DERs an active export so Volt-Watt's ceiling is
    // observable alongside the autonomous reactive response.
    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -4000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the battery accepts an export setpoint");
    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the EV accepts an export setpoint");

    // A nominal step initialises the filters and clears the queued setpoints.
    dwelling.step().expect("the nominal step runs");
    let nominal_pv = named_telemetry(&dwelling, &pv_name)
        .get(tk::AC_POWER_KW)
        .expect("PV publishes AC power");
    assert!(
        nominal_pv > 0.0,
        "midday PV must be generating for the Volt-Watt assertion to be meaningful"
    );

    // 1.08 pu engages Cat B Volt-VAR (absorbing vars) and Volt-Watt (0.5 pu
    // active ceiling) on all three DER classes.
    dwelling
        .set_grid_voltage(1.08)
        .expect("1.08 pu is in contract");
    dwelling.step().expect("the over-voltage step runs");

    let alpha = hares_equipment::open_loop_alpha(900.0, 900.0);
    for (name, capacity_va) in [
        (&pv_name, 5000.0),
        (&battery_name, 7000.0),
        (&ev_name, 6500.0),
    ] {
        let tel = named_telemetry(&dwelling, name);
        assert_eq!(
            tel.get(tk::Q_SOURCE),
            Some(4.0),
            "{name}: autonomous Volt-VAR owns reactive power"
        );
        assert_eq!(
            tel.get(tk::DER1547_VW_LIMIT_PU),
            Some(0.5),
            "{name}: Volt-Watt resolves the 1.08 pu ceiling"
        );
        let expected_var = alpha * 0.44 * capacity_va;
        let delivered_var = tel
            .get(tk::REACTIVE_POWER_KVAR)
            .unwrap_or_else(|| panic!("{name} publishes reactive power"));
        assert!(
            approx(delivered_var, expected_var) < 1e-3,
            "{name}: the OLRT ramps to {expected_var} var, got {delivered_var}"
        );
    }
    let battery_export = named_telemetry(&dwelling, &battery_name)
        .get(tk::ACTIVE_POWER_KW)
        .expect("the battery publishes active power")
        .abs();
    assert!(
        (2500.0..=3005.0).contains(&battery_export),
        "the battery's 6 kW active rating caps at the 3 kW Volt-Watt ceiling, got {battery_export}"
    );
    let ev_export = named_telemetry(&dwelling, &ev_name)
        .get(tk::ACTIVE_POWER_KW)
        .expect("the EV publishes active power")
        .abs();
    assert!(
        (2000.0..=2505.0).contains(&ev_export),
        "the EV's 5 kW active rating caps at the 2.5 kW Volt-Watt ceiling, got {ev_export}"
    );

    // An external reactive setpoint outranks the curve on every class while
    // the Volt-Watt ceiling stays active.
    for name in names {
        dwelling
            .apply_control_validated(name, ControlSignal::ReactiveSetpoint { var: 1000.0 }, None)
            .expect("each DER accepts an external reactive setpoint");
    }
    dwelling.step().expect("the external-Q step runs");
    for name in names {
        let tel = named_telemetry(&dwelling, name);
        assert_eq!(
            tel.get(tk::Q_SOURCE),
            Some(1.0),
            "{name}: source is external Q"
        );
        let q = tel
            .get(tk::REACTIVE_POWER_KVAR)
            .unwrap_or_else(|| panic!("{name} publishes reactive power"));
        assert!(
            approx(q, 1000.0) < 1e-3,
            "{name}: external Q is delivered, got {q}"
        );
        assert_eq!(
            tel.get(tk::DER1547_VW_LIMIT_PU),
            Some(0.5),
            "{name}: Volt-Watt remains active during external Q"
        );
    }

    // A power-factor setpoint outranks the external Q, still under Volt-Watt.
    for name in names {
        dwelling
            .apply_control_validated(
                name,
                ControlSignal::PowerFactorSetpoint { power_factor: 0.8 },
                None,
            )
            .expect("each DER accepts a power-factor setpoint");
    }
    dwelling.step().expect("the power-factor step runs");
    for name in names {
        let tel = named_telemetry(&dwelling, name);
        assert_eq!(
            tel.get(tk::Q_SOURCE),
            Some(2.0),
            "{name}: source is the power factor"
        );
        let q = tel
            .get(tk::REACTIVE_POWER_KVAR)
            .unwrap_or_else(|| panic!("{name} publishes reactive power"));
        assert!(
            q < 0.0,
            "{name}: an exporting inverter at 0.8 pf supplies vars, got {q}"
        );
        assert_eq!(
            tel.get(tk::DER1547_VW_LIMIT_PU),
            Some(0.5),
            "{name}: Volt-Watt remains active during the power factor"
        );
    }

    // The ActionPlan reactive layout commands PV back to 1200 var, then its
    // release row emits ReactiveModeRelease and transfers bumplessly from
    // the delivered reactive power toward the Volt-VAR target.
    let plan = ActionPlan::compile(
        &[
            (pv_name.clone(), "var".to_string()),
            (pv_name.clone(), "release".to_string()),
        ],
        &[(pv_name.clone(), "ReactiveSetpoint".to_string())]
            .into_iter()
            .collect(),
        &[(-6000.0, 6000.0), (0.0, 1.0)],
    )
    .expect("the reactive release plan compiles");
    let mut prepared = PreparedActionRow::new();
    let apply_row = |dwelling: &mut Dwelling, row: &[f64], prepared: &mut PreparedActionRow| {
        plan.prepare_row(row, prepared)
            .expect("the action row prepares");
        plan.try_for_each_signal(prepared, |equipment, signal| {
            dwelling
                .apply_control_validated(equipment, signal, None)
                .map_err(|err| err.to_string())
        })
        .expect("the compiled signals dispatch to the dwelling");
    };
    apply_row(&mut dwelling, &[1200.0, 0.0], &mut prepared);
    dwelling.step().expect("the commanded Q step runs");
    let pv_telemetry = named_telemetry(&dwelling, &pv_name);
    assert_eq!(pv_telemetry.get(tk::Q_SOURCE), Some(1.0));
    let delivered_before_release = pv_telemetry
        .get(tk::REACTIVE_POWER_KVAR)
        .expect("PV publishes reactive power");
    assert!(approx(delivered_before_release, 1200.0) < 1e-3);

    apply_row(&mut dwelling, &[1200.0, 1.0], &mut prepared);
    dwelling.step().expect("the release step runs");
    let pv_telemetry = named_telemetry(&dwelling, &pv_name);
    assert_eq!(
        pv_telemetry.get(tk::Q_SOURCE),
        Some(4.0),
        "the release row returns PV to the autonomous response"
    );
    let released_q = pv_telemetry
        .get(tk::REACTIVE_POWER_KVAR)
        .expect("PV publishes reactive power");
    let target_q = 0.44 * 5000.0;
    let expected_q = delivered_before_release + alpha * (target_q - delivered_before_release);
    assert!(
        approx(released_q, expected_q) < 1e-3,
        "the release ramps from {delivered_before_release} toward {target_q}: \
         expected {expected_q}, got {released_q}"
    );
    assert_eq!(
        pv_telemetry.get(tk::DER1547_VW_LIMIT_PU),
        Some(0.5),
        "Volt-Watt stays active through the release"
    );

    // Runtime inverter priority decides which component yields in the VA
    // circle on the dwelling's real dispatch path.
    dwelling
        .set_grid_voltage(1.0)
        .expect("nominal is in contract");
    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -4000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the battery export setpoint is accepted");
    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::ReactiveSetpoint { var: 6500.0 },
            None,
        )
        .expect("the battery reactive setpoint is accepted");
    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Watt,
            },
            None,
        )
        .expect("the Watt priority pin is accepted");
    dwelling.step().expect("the Watt-priority step runs");
    let watt_telemetry = named_telemetry(&dwelling, &battery_name);
    let watt_p = watt_telemetry
        .get(tk::ACTIVE_POWER_KW)
        .expect("the battery publishes active power")
        .abs();
    let watt_q = watt_telemetry
        .get(tk::REACTIVE_POWER_KVAR)
        .expect("the battery publishes reactive power")
        .abs();
    assert!(
        (3900.0..=4005.0).contains(&watt_p),
        "Watt priority holds the 4 kW export, got {watt_p} W"
    );
    let watt_headroom = (7000.0_f64 * 7000.0 - 4000.0 * 4000.0).sqrt();
    assert!(
        approx(watt_q, watt_headroom) < 5.0 && watt_q < 6500.0,
        "Watt priority limits Q to the {watt_headroom} var circle headroom, got {watt_q}"
    );

    dwelling
        .apply_control_validated(
            &battery_name,
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Var,
            },
            None,
        )
        .expect("the Var priority pin is accepted");
    dwelling.step().expect("the Var-priority step runs");
    let var_telemetry = named_telemetry(&dwelling, &battery_name);
    let var_p = var_telemetry
        .get(tk::ACTIVE_POWER_KW)
        .expect("the battery publishes active power")
        .abs();
    let var_q = var_telemetry
        .get(tk::REACTIVE_POWER_KVAR)
        .expect("the battery publishes reactive power")
        .abs();
    assert!(
        approx(var_q, 6500.0) < 1e-3,
        "Var priority holds the 6500 var request, got {var_q}"
    );
    let var_p_max = (7000.0_f64 * 7000.0 - 6500.0 * 6500.0).sqrt();
    assert!(
        var_p <= var_p_max + 5.0 && var_p < 3000.0,
        "Var priority yields active power to the {var_p_max} W headroom, got {var_p} W"
    );
}

/// A valid combined rating + profile update on each DER refreshes the resolved
/// read-back immediately, leaves the assembly-time parameters and live state
/// untouched, and records one replay blocker for the changed run.
#[test]
fn dwelling_update_der_refreshes_resolved_read_back_and_preserves_state() {
    let mut dwelling = multi_der_dwelling();
    let names = der_equipment_names(&dwelling);
    for _ in 0..2 {
        dwelling.step().expect("the pre-update step runs");
    }

    let resolved_before = dwelling.resolved_model().clone();
    let parameters_before: Vec<_> = resolved_before
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();
    let telemetry_before: Vec<_> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.telemetry().clone())
        .collect();
    let core_before = dwelling.latest_env().equipment_core.clone();
    let step_before = dwelling.clock.current_step();

    let new_settings = updated_profile();
    update_all_ders(&mut dwelling, &names, &new_settings);

    assert_eq!(
        dwelling.clock.current_step(),
        step_before,
        "a live DER update does not advance the clock"
    );
    for (eq, before) in dwelling.equipment().iter().zip(&telemetry_before) {
        let mut before_without_source = before.clone();
        before_without_source.unregister(tk::Q_SOURCE);
        let mut after_without_source = eq.telemetry().clone();
        after_without_source.unregister(tk::Q_SOURCE);
        assert_eq!(
            after_without_source,
            before_without_source,
            "{}: the update does not perturb non-q_source published telemetry \
             (Battery and EV refresh q_source immediately for checkpoint consistency, \
             while PV retains its last step's q_source until the next step)",
            eq.descriptor().name
        );
    }
    assert_eq!(
        dwelling.latest_env().equipment_core,
        core_before,
        "the update does not perturb committed SOC/energy state"
    );

    let resolved = dwelling.resolved_model();
    for (idx, entry) in resolved.equipment.iter().enumerate() {
        assert_eq!(
            entry.parameters, parameters_before[idx],
            "{}: resolved_parameters stays assembly-time",
            entry.name
        );
    }
    for (name, capacity_va) in [(&names.0, 5200.0), (&names.1, 7200.0), (&names.2, 6600.0)] {
        let eq = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == *name)
            .unwrap_or_else(|| panic!("{name} is on the roster"));
        let entry = resolved
            .equipment
            .iter()
            .find(|entry| entry.name == *name)
            .unwrap_or_else(|| panic!("{name} is in the resolved model"));
        assert_eq!(entry.inverter_capacity_va, Some(capacity_va), "{name}");
        assert_eq!(
            entry.inverter_capacity_va,
            eq.inverter_capacity_va(),
            "{name}: resolved rating matches the live inverter"
        );
        let resolved_der = eq.resolved_der().expect("the profile stays configured");
        assert_eq!(entry.der_1547, Some(resolved_der), "{name}");
        assert_eq!(resolved_der.grid_code, GridCode::Ieee1547CatIII);
        assert_eq!(resolved_der.inverter_priority, InverterPriority::Watt);
        assert!(resolved_der.volt_var.is_none());
        assert!(resolved_der.volt_watt.is_some());
    }

    // The updated profile drives the next step, and the run records the
    // equipment change as its one replay blocker.
    dwelling.step().expect("the post-update step runs");
    let result = dwelling.finish().expect("the run finishes");
    assert_eq!(
        result.provenance.replay_blockers,
        vec![ReplayBlocker::EquipmentChanged],
        "a successful live DER change records EquipmentChanged exactly once"
    );
}

/// Failed DER updates fail closed before mutating anything: live equipment
/// blobs, telemetry, resolved metadata, the clock and replay blockers all
/// stay as they were. A valid no-op update also changes nothing and records
/// no blocker, and a tripped inverter refuses to drop its grid-code layer.
#[test]
fn dwelling_update_der_rejections_are_atomic_and_record_no_change() {
    let mut dwelling = multi_der_dwelling();
    let names = der_equipment_names(&dwelling);
    dwelling.step().expect("the pre-attempt step runs");

    let non_der_name = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.clone())
        .find(|name| {
            let eq = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == *name)
                .expect("the roster does not change during the search");
            eq.resolved_der().is_none() && eq.inverter_capacity_va().is_none()
        })
        .expect("the fixture carries non-DER equipment");

    let resolved_before = dwelling.resolved_model().clone();
    let blobs_before: Vec<Vec<u8>> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();
    let telemetry_before: Vec<_> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.telemetry().clone())
        .collect();
    let step_before = dwelling.clock.current_step();

    let invalid_profile: Der1547Settings = serde_json::from_value(json!({
        "grid_code": "en_50549_1",
        "volt_var": {"open_loop_response_time_s": 0.0},
    }))
    .expect("the unsupported profile parses");

    let failures: [(&str, DerUpdate, &str); 6] = [
        (&names.0, DerUpdate::default(), "must change"),
        (
            "No Such DER",
            DerUpdate {
                inverter_capacity_va: Some(5000.0),
                der_1547: None,
            },
            "not found",
        ),
        (
            &non_der_name,
            DerUpdate {
                inverter_capacity_va: Some(5000.0),
                der_1547: None,
            },
            "no live DER",
        ),
        (
            &names.0,
            DerUpdate {
                inverter_capacity_va: Some(1.0),
                der_1547: None,
            },
            "inverter_capacity_va",
        ),
        (
            &names.0,
            DerUpdate {
                inverter_capacity_va: Some(f64::NAN),
                der_1547: None,
            },
            "inverter_capacity_va",
        ),
        (
            &names.1,
            DerUpdate {
                inverter_capacity_va: None,
                der_1547: Some(Some(invalid_profile)),
            },
            "en_50549_1",
        ),
    ];
    for (name, update, expected_message) in failures {
        let err = dwelling
            .update_der(name, &update)
            .expect_err("the rejected update fails closed");
        assert!(
            err.to_string().contains(expected_message),
            "the error names the cause '{expected_message}': {err}"
        );
    }

    // A valid request that changes nothing returns false and touches nothing.
    let current_va = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == names.0)
        .and_then(|entry| entry.inverter_capacity_va)
        .expect("PV reports its rating");
    assert!(
        !dwelling
            .update_der(
                &names.0,
                &DerUpdate {
                    inverter_capacity_va: Some(current_va),
                    der_1547: None,
                },
            )
            .expect("the no-op update is valid"),
        "a repeated rating is not a change"
    );

    assert_eq!(dwelling.resolved_model(), &resolved_before);
    assert_eq!(dwelling.clock.current_step(), step_before);
    let blobs_after: Vec<Vec<u8>> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();
    assert_eq!(blobs_after, blobs_before);
    for (eq, before) in dwelling.equipment().iter().zip(&telemetry_before) {
        assert_eq!(eq.telemetry(), before, "{}", eq.descriptor().name);
    }
    let result = dwelling.finish().expect("the run finishes");
    assert!(
        result.provenance.replay_blockers.is_empty(),
        "no failed or no-op update records a replay blocker: {:?}",
        result.provenance.replay_blockers
    );

    // Trip-disable while tripped: a 0.6 pu sag trips every configured DER,
    // and removing the profile holding the latch is refused atomically.
    let mut tripped = multi_der_dwelling();
    let tripped_names = der_equipment_names(&tripped);
    tripped.step().expect("the nominal step runs");
    tripped
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    tripped.step().expect("the sag step runs");
    for name in [&tripped_names.0, &tripped_names.1, &tripped_names.2] {
        assert_eq!(
            named_telemetry(&tripped, name).get(tk::DER1547_TRIPPED),
            Some(1.0),
            "{name}: the sag trips the configured inverter"
        );
    }
    let resolved_before = tripped.resolved_model().clone();
    let blobs_before: Vec<Vec<u8>> = tripped
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();
    let err = tripped
        .update_der(
            &tripped_names.0,
            &DerUpdate {
                inverter_capacity_va: None,
                der_1547: Some(None),
            },
        )
        .expect_err("a tripped inverter cannot drop its grid-code layer");
    assert!(err.to_string().contains("tripped"), "{err}");
    assert_eq!(tripped.resolved_model(), &resolved_before);
    let blobs_after: Vec<Vec<u8>> = tripped
        .equipment()
        .iter()
        .map(|eq| eq.save_state().expect("equipment state saves"))
        .collect();
    assert_eq!(blobs_after, blobs_before);
    let result = tripped.finish().expect("the tripped run finishes");
    assert!(
        !result
            .provenance
            .replay_blockers
            .contains(&ReplayBlocker::EquipmentChanged),
        "the rejected trip-disable records no equipment change: {:?}",
        result.provenance.replay_blockers
    );
}

/// A latched DER 1547 trip survives an EV replacement under `Preserve` only
/// when the replacement keeps the grid-code layer configured: dropping the
/// layer fails closed atomically instead of re-energizing the inverter
/// without the standard's return-to-service procedure.
#[test]
fn ev_preserve_rejects_removing_a_latched_der_1547_trip_atomically() {
    let mut dwelling = multi_der_dwelling();
    let (_, _, ev_name) = der_equipment_names(&dwelling);
    dwelling.step().expect("the nominal step runs");
    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::PowerSetpoint {
                active_power_w: -3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            None,
        )
        .expect("the EV accepts a discharge setpoint");
    dwelling
        .set_grid_voltage(0.6)
        .expect("the sag override is in contract");
    dwelling.step().expect("the sag step runs");
    assert_eq!(
        named_telemetry(&dwelling, &ev_name).get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the sag trips the EV's configured inverter"
    );

    let capacity_j = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == ev_name)
        .and_then(|eq| {
            eq.resolved_parameters()
                .into_iter()
                .find(|parameter| parameter.name == "battery_capacity_j")
        })
        .expect("the EV reports its rated capacity")
        .value;
    let checkpoint = dwelling.save_checkpoint().expect("checkpoint before");
    let resolved = dwelling.resolved_model().clone();
    let config: EvConfig = serde_json::from_value(json!({
        "capacity_j": capacity_j,
        "charging_level": "L2",
        "max_charging_power_w": 11500.0,
        "initial_soc": 0.5,
        "initial_connection_state": "HomePluggedIn",
        "driver_mode": "Manual",
        "v2g_enabled": true,
        "v2g_max_discharge_w": 5000.0,
        "der_1547": null,
    }))
    .expect("the replacement EvConfig");
    let config = EquipmentConfig::from_typed(ev_name.clone(), "EV".to_string(), config)
        .expect("typed replacement EV config");
    let mut replacement = Ev::new(config.clone());
    replacement
        .init(&config, dwelling.latest_env())
        .expect("replacement EV initializes");

    let err = match dwelling.replace_equipment_with_options(
        &ev_name,
        Box::new(replacement),
        StateTransferPolicy::Preserve,
    ) {
        Ok(_) => panic!("removing the layer holding a latched trip must fail closed"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.contains("der_1547") && text.contains("tripped"),
        "rejection names the latched DER 1547 layer: {text}"
    );
    assert_eq!(
        dwelling.save_checkpoint().expect("checkpoint after"),
        checkpoint,
        "the rejected replacement leaves the dwelling bitwise unchanged"
    );
    assert_eq!(dwelling.resolved_model(), &resolved);
}
