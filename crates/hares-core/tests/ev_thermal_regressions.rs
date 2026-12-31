//! Regression coverage for the EV pack thermal model.
//!
//! The EV equipment reimplemented the stationary Battery equipment's pack
//! thermal architecture, and the reimplementation diverged on three counts:
//!
//! 1. Pack thermal mass defaulted to 20 kJ/K for a 75 kWh pack — ~24x below
//!    the physically grounded ~480 kJ/K (≈6.4-6.7 kJ/K per kWh of capacity,
//!    the density the Battery model already carries with citations). With
//!    UA = 4 W/K the pack relaxes to ambient with a ~1.4 h time constant, so
//!    every sub-freezing night freezes the pack to ambient and the 0 °C
//!    cold-charge cutoff (real physics — Li-plating protection) blacks out
//!    the entire charge window.
//! 2. The entire AC→DC charger conversion loss ((1−η)·P ≈ 1.15 kW at 11.5 kW
//!    Level 2) was injected into the pack as heat instead of the physical
//!    I²R cell heating (~O(100 W) at Level 2 currents), driving the pack to
//!    165-281 °C on routine sessions and throwing the Arrhenius degradation
//!    model out of its validity domain (negative capacity fade).
//! 3. The battery heater's heat was applied only while charge power flowed,
//!    so a pack whose charging is derated to zero by the cold cutoff could
//!    not be preconditioned by any configuration — the heater billed energy
//!    without warming anything.
//!
//! Four invariants pin the class, each from a different face:
//!
//! - `l2_charge_session_keeps_pack_temperature_physical` — loss
//!   attribution: a Level 2 session must not cook the pack (defect 2).
//! - `battery_heater_warms_pack_while_cold_derate_blocks_charging` —
//!   preconditioning must work precisely when charge power is derated to
//!   zero, which is when it is needed (defect 3).
//! - `parked_pack_stays_above_charge_cutoff_after_a_cold_night` — pack
//!   thermal inertia is day-scale, not hour-scale: one sub-freezing night
//!   must not bring a warm pack down to the charge cutoff (defect 1).
//! - `nightly_strategy_keeps_ev_charged_through_a_sustained_cold_snap` —
//!   the integrated observable contract through the real dwelling assembly
//!   path: a plugged-in EV under a Nightly strategy must keep charging and
//!   keep driving through sustained sub-freezing weather (all three
//!   defects together; real vehicles precondition while plugged in, and
//!   OCHRE — the feature floor — has no cold-charge block at all).
//!
//! The assembled cold-weather proofs extend that integrated contract across
//! the EV driver's charging-state fixes, driven through the same real
//! `SimulationEngine` entry point on the sub-freezing winter weather fixture:
//!
//! - `cold_lowsoc_plug_in_policy_recovers_without_permanent_trip_deadlock`:
//!   a `PlugInPolicy::LowSoc` vehicle self-heals out of the unplugged-at-home
//!   deadlock and keeps charging across the horizon.
//! - `cold_nightly_charging_holds_its_off_peak_window`: Nightly never fires a
//!   premature peak-window override while the pack sits above the
//!   energy-domain anxiety band, and the home time-to-charge stays bounded.
//! - `cold_short_soc_predeparture_reaches_departure_readiness`: a short-SOC
//!   PreDeparture vehicle charges to its departure target in sub-freezing
//!   weather without a `1/derate` estimate blow-up.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{DwellingConfig, SimulationConfig, SimulationEngine};
use hares_equipment::{Equipment, EvConfig};

mod common;

use common::ev_charge_days_and_peak_cancelled;

/// 900 s timestep → 96 rows per simulated day in the output CSV.
const STEPS_PER_DAY: usize = 96;
/// A 900 s step is 0.25 h (900 s / 3600 s per hour) — kWh = kW × 0.25.
const STEP_HOURS: f64 = 0.25;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// ResStock bldg0000007 fixture directory.
fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000007")
}

/// Injects a 75 kWh / 11.5 kW Level-2 EV into the fixture's `<Systems>`
/// element as raw HPXML text carrying a fresh SystemIdentifier — the
/// reported scenario's entry path. The EV reaches the engine through the
/// same real assembly path as any other equipment.
fn inject_ev(hpxml: &str) -> String {
    common::inject_published_ev(hpxml, "ReproEVVehicle", "ReproEV1")
}

/// Writes a synthetic constant-temperature weather CSV (hourly, the fixture
/// weather format; rows run 01:00..00:00 with 00:00 belonging to the
/// following date). A flat sub-freezing profile removes the daytime
/// ambient rescue a diurnal cycle would provide, isolating the sustained
/// cold-snap behavior. A full year is written (8760 rows): the format's
/// timestep detection divides the year's seconds by the record count, so
/// a partial year parses as a bogus interval.
fn write_constant_weather(dir: &std::path::Path, temp_c: f64) -> PathBuf {
    let path = dir.join("constant_weather.csv");
    let mut out = String::from(
        "date_time,Dry Bulb Temperature [°C],Relative Humidity [%],Wind Speed [m/s],Wind Direction [Deg],Global Horizontal Radiation [W/m2],Direct Normal Radiation [W/m2],Diffuse Horizontal Radiation [W/m2]\n",
    );
    for day in 0..365 {
        use chrono::Datelike as _;
        // 2018-01-01 + `day` days, by calendar arithmetic (2018 is not a
        // leap year, so 365 days ends at 2018-12-31).
        let date = chrono::NaiveDate::from_ymd_opt(2018, 1, 1)
            .expect("date")
            .checked_add_signed(chrono::Duration::days(day as i64))
            .expect("a valid date");
        let (month, day_of_month) = (date.month(), date.day());
        for hour in 0..24u32 {
            let (y, m, d, h) = if hour == 23 {
                let nd = date
                    .checked_add_signed(chrono::Duration::days(1))
                    .expect("a valid next date");
                (nd.year(), nd.month(), nd.day(), 0)
            } else {
                (date.year(), month, day_of_month, hour + 1)
            };
            out.push_str(&format!(
                "{y:04}-{m:02}-{d:02} {h:02}:00:00,{temp_c:.2},80.0,3.0,180.0,0.0,0.0,0.0\n"
            ));
        }
    }
    std::fs::write(&path, out).expect("write synthetic weather");
    path
}

/// A 900 s-step frame-output run from 2018-01-01 in the fixture's civil zone
/// (UTC-10), recording verbosity-5 rows to `csv_path`. The engine and the
/// real dwelling assembly are the only producers of the observable columns;
/// the tests never hand-assemble an equipment or actor graph.
fn sim_config(duration: Duration, csv_path: PathBuf) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: FixedOffset::west_opt(10 * 3600)
            .expect("UTC-10 offset is valid")
            .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
            .unwrap(),
        duration,
        time_res: Duration::seconds(900),
        reports: vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(5),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Csv {
                path: csv_path,
                overwrite: false,
            },
        }],
        diagnostics: false,
        metrics: false,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The sub-freezing winter weather fixture (a TMY3 EPW file). Referred to by
/// path only: the fixture carries no meaning beyond a sustained cold profile
/// for the assembled charging proofs.
fn cold_weather() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2024.2/weather/G5500710.epw")
}

/// Builds the reported EV (75 kWh / 11.5 kW Level 2) with the probe's
/// thermal knobs; every other field takes the production default.
fn probe_ev(
    battery_temp_c: Option<f64>,
    heater_power_w: Option<f64>,
    heater_threshold_c: Option<f64>,
    initial_connection_state: Option<&str>,
    initial_soc: Option<f64>,
) -> (hares_equipment::ev::Ev, hares_equipment::EquipmentConfig) {
    let cfg = hares_equipment::EquipmentConfig::from_typed(
        "EV".to_string(),
        "EV".to_string(),
        EvConfig {
            equipment_id: None,
            capacity_j: 270000000.0,
            charging_level: Some("Level 2".to_string()),
            max_charging_power_w: 11500.0,
            charging_efficiency: None,
            l1_current_a: None,
            l1_voltage_v: None,
            soc_max: None,
            initial_soc,
            battery_temp_c,
            min_charge_temp_c: None,
            full_power_temp_c: None,
            heater_power_w,
            heater_threshold_c,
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
            initial_connection_state: initial_connection_state.map(|s| s.to_string()),
            driver_mode: None,
            power_factor: None,
            charger_capacity_va: None,
            cc_cv_transition_soc: None,
            charging_priority: None,
            discharge_respects_deadline: true,
            der_1547: None,
        },
    )
    .expect("typed EV config");
    let ev = hares_equipment::ev::Ev::new(cfg.clone());
    (ev, cfg)
}

/// A test environment at `outdoor_temp_c` with `current_time` pinned to the
/// given local instant (UTC-10, the fixture's own civil zone).
fn env_at(
    outdoor_temp_c: f64,
    (y, mo, d, h): (i32, u32, u32, u32),
) -> hares_types::EnvironmentState {
    let mut env = hares_core::actor::testing::TestEnvBuilder::new()
        .outdoor_temp(outdoor_temp_c)
        .hour(h as u8)
        .build();
    env.current_time = FixedOffset::west_opt(10 * 3600)
        .expect("UTC-10 offset is valid")
        .with_ymd_and_hms(y, mo, d, h, 0, 0)
        .unwrap();
    env
}

/// One 900 s equipment step against `env`, advancing the environment clock.
fn step_900s<E: Equipment>(equipment: &mut E, env: &mut hares_types::EnvironmentState) {
    let mut ports = hares_types::PortSlots::default();
    equipment
        .step(env, std::time::Duration::from_secs(900), &mut ports)
        .expect("equipment step succeeds");
    env.current_time += Duration::seconds(900);
}

/// A Level 2 (11.5 kW) charge session must keep the pack in the physical
/// temperature range. Pack self-heating during Level 2 charging is I²R from
/// cell/pack resistance — O(100 W) at Level 2 currents into a ~480 kJ/K
/// pack, i.e. a low single-digit kelvin rise over a full session. The
/// defect this pins: the charger's AC→DC conversion loss ((1−η)·P ≈ 1.15
/// kW) was attributed to the pack as heat, producing +40-50 K per 900 s
/// step and 165-281 °C peaks on routine sessions — thermal-runaway
/// territory that also drives the Arrhenius degradation model out of its
/// validity domain (measured negative capacity fade). 40 °C from a 20 °C
/// start is a generous ~20x bound on the physical rise.
#[test]
fn l2_charge_session_keeps_pack_temperature_physical() {
    // Start pinned explicitly: the documented "from a 20 °C start" premise
    // must not rest on the coincidence that ambient-aware initialization
    // would happen to resolve the same value from this probe's 20 °C
    // ambient.
    let (mut ev, cfg) = probe_ev(Some(20.0), None, None, Some("HomePluggedIn"), Some(0.5));
    let mut env = env_at(20.0, (2018, 1, 1, 22));
    ev.init(&cfg, &env).expect("EV init");
    ev.apply_signal(&hares_types::ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .expect("SOCTarget signal");

    let mut t_peak = f64::NEG_INFINITY;
    for _ in 0..16 {
        step_900s(&mut ev, &mut env);
        let t = ev.telemetry().get("battery_temp_c").unwrap_or(f64::NAN);
        t_peak = t_peak.max(t);
    }
    let soc_end = ev.telemetry().get("soc").unwrap_or(f64::NAN);
    // The session must actually have run — otherwise the temperature bound
    // would hold vacuously with no charge power applied.
    assert!(
        soc_end >= 0.85,
        "the probe session must charge the pack toward its 0.9 target for \
         the temperature bound to be meaningful; ended at soc {soc_end}"
    );
    assert!(
        t_peak <= 40.0,
        "EV pack temperature during a Level 2 charge session must stay \
         physical; peaked at {t_peak:.1} C from a 20 C start — charger \
         conversion losses are being misattributed to the pack as heat and/or \
         the pack thermal mass is orders of magnitude too small"
    );
}

/// A configured battery heater must warm the pack while the cold-charge
/// derate holds charge power at zero — that is the preconditioning path
/// that makes sub-0 °C charging possible at all, and it is needed exactly
/// when charging is blocked. The defect this pins: heater heat was applied
/// only inside the charge-power-positive branch of the thermal update, so
/// below the minimum charge temperature the heater drew and billed power
/// without warming the pack by a single kelvin.
#[test]
fn battery_heater_warms_pack_while_cold_derate_blocks_charging() {
    let (mut ev, cfg) = probe_ev(
        Some(-5.0),
        Some(1500.0),
        Some(5.0),
        Some("HomePluggedIn"),
        Some(0.5),
    );
    let mut env = env_at(-5.0, (2018, 1, 6, 22));
    ev.init(&cfg, &env).expect("EV init");
    ev.apply_signal(&hares_types::ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .expect("SOCTarget signal");

    let start_c = ev
        .telemetry()
        .get("battery_temp_c")
        .expect("battery_temp_c telemetry before stepping");
    let mut billed_kwh = 0.0;
    for _ in 0..16 {
        // 4 h of preconditioning at 1.5 kW.
        step_900s(&mut ev, &mut env);
        // The telemetry key holds W (SI) under the kW reporting name:
        // W × hours / 1000 = kWh.
        billed_kwh += ev.telemetry().get("active_power_kw").unwrap_or(0.0) * STEP_HOURS / 1000.0;
    }
    let end_c = ev
        .telemetry()
        .get("battery_temp_c")
        .expect("battery_temp_c telemetry after stepping");

    assert!(
        billed_kwh > 0.5,
        "the heater should draw power while preconditioning, billed \
         {billed_kwh:.2} kWh"
    );
    assert!(
        end_c > start_c + 1.0,
        "a running battery heater must warm the pack even while the \
         cold-charge derate holds charge power at zero; pack went \
         {start_c:.2} C -> {end_c:.2} C while billing {billed_kwh:.2} kWh of \
         heater energy that warmed nothing"
    );
}

/// Pack thermal inertia is day-scale, not hour-scale. A real 75 kWh pack
/// carries ~480 kJ/K (≈6.4-6.7 kJ/K per kWh — the density the stationary
/// Battery model defaults to with citations); against a few W/K of ambient
/// coupling its relaxation time constant is on the order of a day, so one
/// sub-freezing night cools a warm pack by a handful of kelvin. The defect
/// this pins: the 20 kJ/K default gave a ~1.4 h time constant, so the pack
/// flash-froze to ambient overnight and every sub-freezing night became a
/// full-window charging blackout. Parked and unplugged (no charging, no
/// heater — pure ambient relaxation), a pack at 20 °C must still sit above
/// the 0 °C minimum charge temperature after 8 h at −7 °C, while cooling
/// measurably toward ambient (the relaxation must exist, just not at
/// hour-scale).
#[test]
fn parked_pack_stays_above_charge_cutoff_after_a_cold_night() {
    let (mut ev, cfg) = probe_ev(Some(20.0), None, None, Some("Disconnected"), None);
    let mut env = env_at(-7.0, (2018, 1, 5, 22));
    ev.init(&cfg, &env).expect("EV init");

    let start_c = ev
        .telemetry()
        .get("battery_temp_c")
        .expect("battery_temp_c telemetry before stepping");
    // One night: 8 h at a constant −7 °C ambient.
    for _ in 0..32 {
        step_900s(&mut ev, &mut env);
    }
    let end_c = ev
        .telemetry()
        .get("battery_temp_c")
        .expect("battery_temp_c telemetry after stepping");

    assert!(
        end_c < start_c,
        "the pack must relax toward ambient overnight (UA > 0); went \
         {start_c:.2} C -> {end_c:.2} C at -7 C ambient"
    );
    assert!(
        end_c > 0.0,
        "a warm (20 C) parked pack must stay above the 0 C minimum charge \
         temperature after one -7 C night — day-scale thermal inertia, not \
         hour-scale; went {start_c:.2} C -> {end_c:.2} C in 8 h"
    );
}

/// The integrated observable contract, through the real dwelling assembly
/// path: the reported fixture home with the EV injected as raw HPXML, a
/// Nightly(22:00-06:00, target 0.90) strategy, and a sustained −7 °C cold
/// snap. A plugged-in EV must keep charging on most days and must never
/// strand its driver: real vehicles precondition the pack while plugged in
/// (the BMS sub-0 °C charge cutoff is paired with pack heating), and OCHRE
/// — the feature floor — has no cold-charge block at all. Pre-fix this run
/// charges on zero of 45 days, drains the pack within four days, and
/// cancels every subsequent trip.
#[test]
fn nightly_strategy_keeps_ev_charged_through_a_sustained_cold_snap() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let weather = write_constant_weather(tmp.path(), -7.0);
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let hpxml_path = tmp.path().join("bldg0000007_ev.xml");
    std::fs::write(&hpxml_path, inject_ev(&src)).expect("write injected HPXML");
    let csv_path = tmp.path().join("ev_cold_snap_45day.csv");

    let nightly = serde_json::json!({"Nightly": {
        "off_peak_start_hour": 22.0,
        "off_peak_end_hour": 6.0,
        "target_soc": 0.90,
    }});
    let overrides = serde_json::json!({
        "EV": { "charging_strategy": nightly.to_string() }
    });

    let sim = sim_config(Duration::days(45), csv_path.clone());
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, Some(overrides), 100, None),
        zone_manifest: None,
    };
    SimulationEngine::new()
        .run(config)
        .expect("engine.run should succeed");

    let (charge_days, cancelled_max) = ev_charge_days_and_peak_cancelled(&csv_path, STEPS_PER_DAY);
    assert!(
        charge_days >= 30,
        "Nightly(22:00-06:00, target 0.90) in a sustained -7 C cold snap must \
         still charge on most of 45 days (preconditioning while plugged in); \
         got {charge_days} charge-days"
    );
    assert_eq!(
        cancelled_max, 0.0,
        "no trip should be cancelled: a plugged-in EV must not sit uncharged \
         until the pack cannot cover a 30-mile trip; drive_cancelled peaked \
         at {cancelled_max}"
    );
}

/// The observable outcomes of a cold-weather EV run, read from the frame CSV
/// of a real `SimulationEngine` run.
struct ColdEvRun {
    /// Days on which the pack's stored energy actually rose.
    charge_days: usize,
    /// Peak of the driver's cumulative `drive_cancelled` counter.
    cancelled_peak: f64,
    /// Steps inside the peak window (06:00-22:00) with rising stored charge.
    peak_charge_steps: usize,
    /// Steps the driver flagged `range_anxiety_active`.
    anxiety_steps: usize,
    /// The largest `needed_charge_hours` estimate reported while home plugged
    /// in on a step whose previous step was also home plugged in. The first
    /// step of a home session is excluded because the estimate is folded
    /// before the phase arm runs, so it still reflects the transit phase (no
    /// home charging capability). A `1/derate` estimate blows this far past a
    /// day; the supply-aware preconditioning estimate keeps it under one.
    max_home_needed_charge_hours: f64,
    /// Connected home steps contributing to the estimate bound.
    home_estimate_steps: usize,
    /// The lowest observed SOC at the 08:00 departure step of a driving day.
    min_departure_soc: f64,
    /// Number of driving days (departure step observed in the Driving phase).
    driving_days: usize,
}

/// Column index of `name` in the frame CSV header.
fn column(header: &[&str], name: &str) -> usize {
    header.iter().position(|c| *c == name).unwrap_or_else(|| {
        panic!("the frame CSV is missing the '{name}' column; header: {header:?}")
    })
}

/// Run the reported fixture home with the EV injected as raw HPXML, the given
/// `overrides` applied, and the sub-freezing winter weather fixture, through
/// the real `SimulationEngine`, then summarize the observable outcomes from
/// the frame CSV.
fn cold_ev_run(days: i64, overrides: serde_json::Value) -> ColdEvRun {
    let tmp = tempfile::tempdir().expect("temp dir");
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let hpxml_path = tmp.path().join("bldg0000007_ev.xml");
    std::fs::write(&hpxml_path, inject_ev(&src)).expect("write injected HPXML");
    let csv_path = tmp.path().join("ev_cold.csv");
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(cold_weather()),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            sim_config(Duration::days(days), csv_path.clone()),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    SimulationEngine::new()
        .run(config)
        .expect("engine.run should succeed");

    let (charge_days, cancelled_peak) = ev_charge_days_and_peak_cancelled(&csv_path, STEPS_PER_DAY);
    let contents = std::fs::read_to_string(&csv_path).expect("read output CSV");
    let mut lines = contents.lines();
    let header: Vec<&str> = lines.next().expect("frame CSV header").split(',').collect();
    let idx_soc = column(&header, "EV SOC (-)");
    let idx_phase = column(&header, "actor:EvDriver:EV:phase");
    let idx_anxiety = column(&header, "actor:EvDriver:EV:range_anxiety_active");
    let idx_needed = column(&header, "actor:EvDriver:EV:needed_charge_hours");

    // Nightly's configured off-peak window is 22:00-06:00, so the peak window
    // is [06:00, 22:00). The departure is the actor's 08:00 default; a 900 s
    // row is 15 minutes, so the departure lands on minute 480 of the day.
    const PEAK_START_HOUR: f64 = 6.0;
    const PEAK_END_HOUR: f64 = 22.0;
    const DEPARTURE_MINUTE_OF_DAY: usize = 480;
    const SOC_RISE_EPSILON: f64 = 1e-6;

    let mut run = ColdEvRun {
        charge_days,
        cancelled_peak,
        peak_charge_steps: 0,
        anxiety_steps: 0,
        max_home_needed_charge_hours: 0.0,
        home_estimate_steps: 0,
        min_departure_soc: f64::INFINITY,
        driving_days: 0,
    };
    let mut prev_phase: Option<f64> = None;
    let mut prev_soc: Option<f64> = None;
    for (row, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        let soc: f64 = fields[idx_soc].trim().parse().expect("EV SOC parses");
        let phase: f64 = fields[idx_phase].trim().parse().expect("phase parses");
        let anxiety: f64 = fields[idx_anxiety]
            .trim()
            .parse()
            .expect("range-anxiety telemetry parses");
        let needed: f64 = fields[idx_needed]
            .trim()
            .parse()
            .expect("needed-charge-hours telemetry parses");
        assert!(
            soc.is_finite() && phase.is_finite() && anxiety.is_finite(),
            "SOC, phase, and anxiety telemetry must be finite at row {row}"
        );
        let minute_of_day = (row % STEPS_PER_DAY) * 15;
        let hour = minute_of_day as f64 / 60.0;

        if anxiety > 0.5 {
            run.anxiety_steps += 1;
        }
        if (PEAK_START_HOUR..PEAK_END_HOUR).contains(&hour)
            && phase == 0.0
            && prev_soc.is_some_and(|previous| soc - previous > SOC_RISE_EPSILON)
        {
            run.peak_charge_steps += 1;
        }
        if phase == 0.0 && prev_phase == Some(0.0) {
            assert!(
                needed.is_finite(),
                "the connected home estimate must have a finite telemetry encoding; row {row} \
                 has {needed}"
            );
            run.max_home_needed_charge_hours = run.max_home_needed_charge_hours.max(needed);
            run.home_estimate_steps += 1;
        }
        if minute_of_day == DEPARTURE_MINUTE_OF_DAY && phase == 1.0 {
            run.driving_days += 1;
            run.min_departure_soc = run.min_departure_soc.min(soc);
        }
        prev_phase = Some(phase);
        prev_soc = Some(soc);
    }
    run
}

/// The reported cold-weather recovery: a `PlugInPolicy::LowSoc` vehicle must
/// not deadlock unplugged at home. When the pack falls below the policy
/// threshold the driver reconnects, charges, and drives again, so the run
/// keeps charging across the horizon and does not cancel trips on every
/// driving day. Two assembled strategy/policy pairings cover the case: a
/// Nightly strategy and a LowSoc(0.30 -> 0.80) strategy, both under a
/// LowSoc(0.30) plug-in policy. Pre-fix the driver never emitted `EvPlugIn` on
/// arrival, the pack drained, and nearly every subsequent trip cancelled.
#[test]
fn cold_lowsoc_plug_in_policy_recovers_without_permanent_trip_deadlock() {
    let low_soc_policy = serde_json::json!({"LowSoc": {"threshold": 0.30}}).to_string();
    let scenarios = [
        (
            "Nightly",
            serde_json::json!({"Nightly": {
                "off_peak_start_hour": 22.0,
                "off_peak_end_hour": 6.0,
                "target_soc": 0.90,
            }})
            .to_string(),
            20usize,
        ),
        (
            "LowSoc(0.30 -> 0.80)",
            serde_json::json!({"LowSoc": {"threshold": 0.30, "target_soc": 0.80}}).to_string(),
            12usize,
        ),
    ];
    for (strategy, charging_strategy, min_charge_days) in scenarios {
        let overrides = serde_json::json!({
            "EV": {
                "charging_strategy": charging_strategy,
                "plug_in_policy": low_soc_policy.clone(),
            }
        });
        let run = cold_ev_run(45, overrides);
        assert!(
            run.charge_days >= min_charge_days,
            "{strategy} + LowSoc(0.30) plug-in: the driver must self-heal into \
             the charger and keep charging across the 45-day cold horizon, got \
             {} charge-days",
            run.charge_days
        );
        assert!(
            run.cancelled_peak <= 3.0,
            "{strategy} + LowSoc(0.30) plug-in: the vehicle must not deadlock \
             with every trip cancelled; drive_cancelled peaked at {}",
            run.cancelled_peak
        );
    }
}

/// A vehicle configured to start disconnected at low SOC must reconnect before
/// its first departure. The initial equipment state is a real configuration
/// boundary, not an arrival transition: if the driver assumes it starts plugged
/// in, its charge targets never connect the vehicle and every trip can cancel.
#[test]
fn initially_disconnected_low_soc_ev_recovers_before_first_departure() {
    let overrides = serde_json::json!({
        "EV": {
            "charging_strategy": serde_json::json!({"Immediate": {"target_soc": 0.80}})
                .to_string(),
            "plug_in_policy": serde_json::json!({"LowSoc": {"threshold": 0.30}}).to_string(),
            "initial_connection_state": "Disconnected",
            "initial_soc": 0.10,
        }
    });

    let run = cold_ev_run(2, overrides);

    assert!(
        run.charge_days >= 1,
        "the initially disconnected vehicle must reconnect and store charge before \
         driving; got {} charge-days",
        run.charge_days
    );
    assert_eq!(
        run.cancelled_peak, 0.0,
        "initial disconnection must not become a permanent trip-cancellation deadlock; \
         drive_cancelled peaked at {}",
        run.cancelled_peak
    );
}

/// Cold Nightly charging holds its off-peak window. Nightly(22:00-06:00)
/// charges only inside its window, so any SOC rise at home during the peak
/// window (06:00-22:00) is a premature range-anxiety or deadline override.
/// Heater-only power is deliberately not counted as charging. With the
/// energy-domain anxiety band the driver never flags anxiety at the healthy
/// SOC the nightly top-up maintains, and the supply-aware preconditioning
/// estimate keeps the home time-to-charge bounded, so the override never fires
/// early. Pre-fix the squared temperature multiplier inflated the band and the
/// `1/derate` estimate blew past a day, both firing peak overrides.
#[test]
fn cold_nightly_charging_holds_its_off_peak_window() {
    let overrides = serde_json::json!({
        "EV": {"charging_strategy": serde_json::json!({"Nightly": {
            "off_peak_start_hour": 22.0,
            "off_peak_end_hour": 6.0,
            "target_soc": 0.90,
        }}).to_string()}
    });
    let run = cold_ev_run(45, overrides);
    assert!(
        run.charge_days >= 30,
        "Nightly in sub-freezing weather must still top the pack up on most \
         days; got {} charge-days",
        run.charge_days
    );
    assert_eq!(
        run.cancelled_peak, 0.0,
        "a nightly-topped pack must never cancel a trip; drive_cancelled \
         peaked at {}",
        run.cancelled_peak
    );
    assert_eq!(
        run.anxiety_steps, 0,
        "the nightly top-up keeps SOC above the energy-domain anxiety band, so \
         range_anxiety_active must never fire; fired on {} steps",
        run.anxiety_steps
    );
    assert_eq!(
        run.peak_charge_steps, 0,
        "Nightly must not charge during its peak window (06:00-22:00); found \
         {} charging steps, a premature override",
        run.peak_charge_steps
    );
    assert!(
        run.home_estimate_steps > 0,
        "the estimate bound must observe connected home steps"
    );
    assert!(
        run.max_home_needed_charge_hours <= 24.0,
        "the supply-aware preconditioning estimate must bound the home \
         time-to-charge under a day; peaked at {} h, the 1/derate blow-up",
        run.max_home_needed_charge_hours
    );
}

/// A genuinely short-SOC `PreDeparture` vehicle in sub-freezing weather must
/// schedule enough preheating and charging to reach its departure target. The
/// run starts at 10% SOC with a 0.80 departure target and drives the real
/// `Ev` -> `ActorSeed::Ev` -> `EvDriverActor` composition through
/// `SimulationEngine`; every driving day must leave the driveway at or above
/// the target, no trip may cancel, and the home time-to-charge estimate must
/// stay bounded (the supply-aware preconditioning estimate, not `1/derate`).
#[test]
fn cold_short_soc_predeparture_reaches_departure_readiness() {
    let overrides = serde_json::json!({
        "EV": {
            "charging_strategy": serde_json::json!({"PreDeparture": {
                "target_soc": 0.80,
                "departure_schedule": [
                    {"day_filter": "Any", "departure_minute": 480, "target_soc": 0.80}
                ],
            }})
            .to_string(),
            "initial_soc": 0.10,
        }
    });
    let run = cold_ev_run(45, overrides);
    assert!(
        run.driving_days >= 20,
        "the fixture schedule must produce a substantial set of driving days \
         for the readiness contract to bite; got {}",
        run.driving_days
    );
    assert!(
        run.min_departure_soc >= 0.78,
        "every driving day must leave at or above the 0.80 departure target; \
         the lowest departure SOC was {}",
        run.min_departure_soc
    );
    assert_eq!(
        run.cancelled_peak, 0.0,
        "a vehicle that charges to its departure target must never cancel a \
         trip; drive_cancelled peaked at {}",
        run.cancelled_peak
    );
    assert!(
        run.charge_days >= 40,
        "the vehicle must charge on nearly every day of the cold horizon; got \
         {} charge-days",
        run.charge_days
    );
    assert!(
        run.home_estimate_steps > 0,
        "the estimate bound must observe connected home steps"
    );
    assert!(
        run.max_home_needed_charge_hours <= 24.0,
        "the supply-aware preconditioning estimate must bound the home \
         time-to-charge under a day; peaked at {} h, the 1/derate blow-up",
        run.max_home_needed_charge_hours
    );
}

/// An overrides key that matches no equipment name — e.g. the HPXML
/// `SystemIdentifier` of a raw-injected EV (`"ReproEV1"`), which never
/// matches a spec name because overrides are matched by equipment name —
/// must fail the build loudly at the assembly boundary. Before the
/// validation existed it was a silent no-op: the strategy override quietly
/// missed and the vehicle ran its default behavior while the caller
/// believed their override applied (keying by an HPXML SystemIdentifier
/// instead of the equipment name is the natural mistake — the id lands in
/// `spec.system_id`, which the name-matching override channel never
/// consults).
#[test]
fn override_keyed_by_unknown_equipment_name_errors_loudly() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let weather = write_constant_weather(tmp.path(), 10.0);
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let hpxml_path = tmp.path().join("bldg0000007_ev.xml");
    std::fs::write(&hpxml_path, inject_ev(&src)).expect("write injected HPXML");

    let nightly = serde_json::json!({"Nightly": {
        "off_peak_start_hour": 22.0,
        "off_peak_end_hour": 6.0,
        "target_soc": 0.90,
    }});
    let overrides = serde_json::json!({
        "ReproEV1": { "charging_strategy": nightly.to_string() }
    });

    let sim = sim_config(Duration::days(2), tmp.path().join("ev_regr_diag.csv"));
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, Some(overrides), 100, None),
        zone_manifest: None,
    };
    let err = SimulationEngine::new()
        .run(config)
        .expect_err("an unknown override key must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("unknown equipment override key 'ReproEV1'"),
        "the error must name the unknown key and the matching rule, got: {msg}"
    );
    assert!(
        msg.contains("EV"),
        "the error must list the overridable equipment names (the injected \
         EV is named 'EV'), got: {msg}"
    );
}

/// The L1 cold contract. At a *marginal* cold night (−2 °C — where an L1
/// circuit can physically work), the vehicle must accept real charge
/// energy: preconditioning warms the pack through the cutoff at L1 power
/// and then the whole circuit charges. The bound is a stated fraction of
/// the circuit's energy capability — a degenerate failure (a heater
/// monopolizing the budget, or a mass/UA pair that flash-freezes the
/// pack) delivers ~zero stored energy and goes red.
#[test]
fn l1_cold_night_still_accepts_charge_energy() {
    // A 75 kWh / L1 (1.4 kW) EV — the standard probe vehicle on a Level 1
    // circuit, built from the probe config with the level and
    // EVSE rating overridden.
    let (_, base_cfg) = probe_ev(Some(-2.0), None, None, Some("HomePluggedIn"), Some(0.3));
    let cfg = hares_equipment::EquipmentConfig::from_typed(
        "EV".to_string(),
        "EV".to_string(),
        EvConfig {
            charging_level: Some("Level 1".to_string()),
            max_charging_power_w: 1400.0,
            ..typed_config_of(&base_cfg)
        },
    )
    .expect("typed L1 EV config");
    let mut ev = hares_equipment::ev::Ev::new(cfg.clone());
    let mut env = env_at(-2.0, (2018, 1, 6, 22));
    ev.init(&cfg, &env).expect("EV init");
    ev.apply_signal(&hares_types::ControlSignal::SOCTarget {
        target_soc: 0.9,
        min_soc: None,
        max_soc: None,
    })
    .expect("SOCTarget signal");

    // One 8 h night window (the Nightly strategy's shape). Stored energy
    // is measured through the pack's SOC — the charging-isolating
    // observable — and the port peak through the AC input.
    let soc_start = ev.telemetry().get("soc").unwrap_or(f64::NAN);
    let mut port_peak_w = 0.0_f64;
    for _ in 0..32 {
        step_900s(&mut ev, &mut env);
        let port_w = ev.telemetry().get("active_power_kw").unwrap_or(0.0);
        port_peak_w = port_peak_w.max(port_w);
    }
    let soc_end = ev.telemetry().get("soc").unwrap_or(f64::NAN);
    let stored_kwh = (soc_end - soc_start) * 75.0;

    assert!(
        port_peak_w <= 1800.0 + 1e-9,
        "the L1 circuit rating bounds the whole draw (charger + heater \
         AC-equivalent), peaked at {port_peak_w} W"
    );
    assert!(
        stored_kwh >= 4.0,
        "an L1 vehicle on a marginal (-2 C) cold night must accept real \
         charge energy (>= 4 kWh stored over the 8 h window — >= 36% of the \
         circuit's 11.2 kWh capability), stored {stored_kwh:.2} kWh"
    );
}

/// An overrides key naming a spec that exists in the dwelling population
/// but is consumed *outside* the equipment override channel — the
/// `Occupancy` spec, whose internal-gain load is applied directly in the
/// simulation loop — is the same silent no-op as an unknown key: before
/// the assembly-boundary validation existed it quietly missed while the
/// caller believed it applied. The build must fail with the *reasoned*
/// error ("handled outside the equipment override path"), not the
/// generic unknown-key text: the name is real, so "unknown equipment"
/// would misdirect the caller toward hunting for a typo instead of the
/// missing channel.
#[test]
fn override_keyed_by_spec_handled_outside_registry_errors_loudly() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let weather = write_constant_weather(tmp.path(), 10.0);
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let hpxml_path = tmp.path().join("bldg0000007_ev.xml");
    std::fs::write(&hpxml_path, inject_ev(&src)).expect("write injected HPXML");

    // The field is irrelevant — the validation keys on the override name;
    // `number_of_occupants` is the natural mistake (it IS an Occupancy
    // parameter, just not reachable through this channel).
    let overrides = serde_json::json!({
        "Occupancy": { "number_of_occupants": 3 }
    });

    let sim = sim_config(Duration::days(2), tmp.path().join("ev_regr_diag.csv"));
    let config = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, Some(overrides), 100, None),
        zone_manifest: None,
    };
    let err = SimulationEngine::new()
        .run(config)
        .expect_err("an override keyed by a spec handled outside the registry must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("'Occupancy'") && msg.contains("cannot be overridden"),
        "the error must name the key and state the reason (handled outside \
         the equipment override path), got: {msg}"
    );
    assert!(
        !msg.contains("unknown equipment override key"),
        "the name is a real spec name — the generic unknown-key text would \
         misdirect the caller; got: {msg}"
    );
}

/// A non-object `overrides` payload must fail the build loudly, not
/// silently do nothing. `DwellingConfig.overrides` is a free-form
/// `serde_json::Value` and the Python surface converts any Python object
/// into it, so a bare string, array, or number is representable — and the
/// SystemIdentifier-as-override mistake this initiative documented (an
/// override keyed `"ReproEV1"`, matched by nothing) is exactly the shape a
/// string payload carries. The override key validator only inspects object
/// payloads (`let Value::Object(root) = … else { return Ok(()) }`) and the
/// override applier no-ops the same shapes, so the payload sails through
/// the assembly with zero effect and zero complaint — the silent no-op the
/// validator was added to reject, reopened by a type the validator never
/// sees keys from.
#[test]
fn non_object_overrides_payload_fails_the_build_loudly() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let weather = write_constant_weather(tmp.path(), 10.0);
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let hpxml_path = tmp.path().join("bldg0000007_ev.xml");
    std::fs::write(&hpxml_path, inject_ev(&src)).expect("write injected HPXML");

    let sim = sim_config(Duration::days(2), tmp.path().join("ev_regr_diag.csv"));
    let base = DwellingConfig {
        hpxml: InputSource::Path(hpxml_path.clone()),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, None, 100, None),
        zone_manifest: None,
    };

    // Control: the identical build with no overrides payload must succeed —
    // any failure below is attributable to the payload's type, not the
    // fixture.
    SimulationEngine::new()
        .run(base.clone())
        .expect("the no-overrides control build must succeed");

    for payload in [
        serde_json::json!("ReproEV1"),
        serde_json::json!(["ReproEV1"]),
        serde_json::json!(3.0),
        // `Some(Value::Null)` — the fourth non-object face, and the
        // boundary the Python translation fix had to reason about:
        // Python `None` is converted to `Option::None` (the canonical
        // absent, which builds — pinned by the control above), but a
        // Rust caller passing `Some(Null)` means "I provided an
        // overrides payload" and provided nothing; treating it as
        // absent would silently no-op the channel, the exact class this
        // gate exists for.
        serde_json::json!(null),
    ] {
        let config = DwellingConfig {
            settings: DwellingSettings {
                overrides: Some(payload.clone()),
                ..base.settings.clone()
            },
            ..base.clone()
        };
        let err = SimulationEngine::new().run(config).expect_err(
            "a non-object overrides payload must fail the build loudly, \
                 not silently no-op: the validator's own contract (every key \
                 must name an overridable equipment) is bypassed wholesale \
                 when the payload has no keys at all",
        );
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("override"),
            "the error must identify the overrides payload as the problem, \
             got: {msg}"
        );
    }
}

/// Extracts the typed `EvConfig` payload from an `EquipmentConfig` built
/// by `probe_ev` so L1 variants can override single fields without
/// duplicating the 40-field literal.
fn typed_config_of(cfg: &hares_equipment::EquipmentConfig) -> EvConfig {
    let typed: EvConfig = cfg.typed().expect("probe configs are typed");
    typed
}
