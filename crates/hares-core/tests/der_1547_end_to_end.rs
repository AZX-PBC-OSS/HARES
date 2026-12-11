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

use hares_core::actor::Actor;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::der1547::{Der1547Settings, GridCode};
use hares_equipment::ev::Ev;
use hares_equipment::{Equipment, EquipmentConfig, EvConfig};
use hares_input::{DefaultsSource, GridServiceConfig, InputSource, WeatherInput};
use hares_types::{ControlSignal, EnvironmentState, PortSlots, TelemetryField};
use serde_json::json;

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
/// layer unconfigured). The pack starts well above its reserve so the export
/// leg can run.
fn v2g_ev_config(der_1547: Option<Der1547Settings>) -> EquipmentConfig {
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
        driver_mode: None,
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

/// A supplied no-op driver holds the built-in EV driver's name without
/// issuing its standing charge target, leaving the external export setpoint
/// in force through the dwelling's dispatch passes.
struct ManualEvDriver {
    name: String,
}

impl Actor for ManualEvDriver {
    fn name(&self) -> &str {
        &self.name
    }

    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<hares_control::DispatchRequest>) {}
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
    let ev_config = v2g_ev_config(Some(Der1547Settings::from_grid_code(
        GridCode::AsNzs4777_2RegionA,
    )));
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

    let ev_config = v2g_ev_config(None);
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

    let ev_config = v2g_ev_config(Some(
        serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses"),
    ));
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
    let ev_config = v2g_ev_config(Some(
        serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses"),
    ));
    let mut ev = Ev::new(ev_config.clone());
    ev.init(&ev_config, dwelling.latest_env())
        .expect("the 50 Hz EV attaches to the 50 Hz dwelling");
    dwelling
        .add_equipment_with_actors(
            Box::new(ev),
            vec![Box::new(ManualEvDriver {
                name: "EvDriver:EV #1".to_string(),
            })],
        )
        .expect("the EV and its manual driver join the dwelling roster");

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

    let sixty_ev = v2g_ev_config(Some(
        serde_json::from_value(json!({"category": "II"})).expect("the 60 Hz profile parses"),
    ));
    let mut ev = Ev::new(sixty_ev.clone());
    let err = ev
        .init(&sixty_ev, &env)
        .expect_err("a 60 Hz EV profile cannot attach to a 50 Hz service");
    assert!(
        err.to_string().contains("simulation.grid.frequency_hz"),
        "{err}"
    );

    // The control: the matching 50 Hz profile attaches cleanly.
    let fifty_ev = v2g_ev_config(Some(
        serde_json::from_value(fifty_hz_der()).expect("the 50 Hz profile parses"),
    ));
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
