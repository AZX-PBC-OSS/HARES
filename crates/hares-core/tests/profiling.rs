//! Profiling-summary integration tests (`profiling` feature).
//!
//! Gated out entirely without the feature: the summary fields and the phase
//! clock they assert on only exist under `-F profiling`.
//!
//! Most fixture-driven tests here step "the cz2a fixture": the
//! `tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/` inputs (`building.xml`,
//! `schedule.csv`) with the shared canonical weather,
//! `data/examples/USA_CO_Denver.epw`, at their config start
//! `2023-01-01T00:00:00-07:00`, no warm-up, no report configured. The
//! two-slab Kiva ground counter test steps the committed ResStock 2025.1
//! `bldg0000022` fixture with its matching weather file.
#![cfg(feature = "profiling")]

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;
use std::time::Duration as StdDuration;

use chrono::Duration;
use hares_control::DispatchRequest;
use hares_core::{Actor, Dwelling, DwellingConfig, StepResult};
use hares_input::SimulationConfig;
use hares_types::{EnvironmentState, TelemetryField};

/// Loads the cz2a fixture at hourly resolution for 96 steps.
fn load_cz2a_fixture() -> Dwelling {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("../../tests/fixtures/parity");
    root.push("cz2a_gas_furnace_ac_res_wh");

    let config_path = root.join("config.toml");
    let config_contents =
        std::fs::read_to_string(&config_path).expect("fixture config.toml must be readable");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config.toml must parse");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config.toml must contain [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("simulation table must serialize");
    let sim_config = SimulationConfig::from_toml(&sim_toml).expect("simulation config must parse");
    let bldg_id = config_value
        .get("bldg_id")
        .and_then(|value| value.as_integer())
        .unwrap_or(1);

    // 96 hourly steps; no warm-up; the tests read in-memory state, so the
    // reports are dropped: nothing is recorded.
    let mut sim_config = sim_config;
    sim_config.time_res = Duration::hours(1);
    sim_config.duration = Duration::hours(96);
    sim_config.reports = Vec::new();

    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        ),
        settings: DwellingSettings::new(sim_config, None, bldg_id, None),
        zone_manifest: None,
    };

    Dwelling::from_config(config).expect("fixture dwelling must load")
}

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Loads the committed two-slab ResStock fixture (a garage slab plus a
/// conditioned-space slab) for 24 hourly January steps with no warm-up and
/// no reports.
fn load_two_slab_resstock_fixture() -> Dwelling {
    let root = project_root();
    let fixture = root.join("tests/fixtures/resstock/2025.1/bldg0000022");
    let weather = root.join("tests/fixtures/resstock/2025.1/weather/G2600350_2018.csv");
    let sim_toml = r#"
start_time = "2018-01-01T00:00:00-05:00"
duration = 86400
time_res = 3600
master_seed = 0
warmup = "disabled"
"#;
    let sim_config = SimulationConfig::from_toml(sim_toml)
        .expect("two-slab fixture simulation config must parse");
    let config = DwellingConfig {
        hpxml: InputSource::Path(fixture.join("home.xml")),
        schedule: Some(InputSource::Path(fixture.join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 22, None),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("two-slab fixture dwelling must load")
}

/// The cz2a fixture with one Parquet report at verbosity 2, streamed to
/// `path` (published at the run's end).
fn load_cz2a_fixture_with_parquet(path: &std::path::Path) -> Dwelling {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("../../tests/fixtures/parity");
    root.push("cz2a_gas_furnace_ac_res_wh");

    let config_path = root.join("config.toml");
    let config_contents =
        std::fs::read_to_string(&config_path).expect("fixture config.toml must be readable");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config.toml must parse");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config.toml must contain [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("simulation table must serialize");
    let mut sim_config =
        SimulationConfig::from_toml(&sim_toml).expect("simulation config must parse");
    sim_config.time_res = Duration::hours(1);
    sim_config.duration = Duration::hours(96);
    sim_config.reports = vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::default(),
        destination: hares_input::Destination::Parquet {
            path: path.to_path_buf(),
            overwrite: false,
        },
    }];

    let bldg_id = config_value
        .get("bldg_id")
        .and_then(|value| value.as_integer())
        .unwrap_or(1);
    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw"),
        ),
        defaults: DefaultsSource::directory(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        ),
        settings: DwellingSettings::new(sim_config, None, bldg_id, None),
        zone_manifest: None,
    };

    Dwelling::from_config(config).expect("fixture dwelling must load")
}

/// Through the real `Dwelling` entry point, the assembled two-slab fixture
/// advances both Kiva domains each step, captures no rollback backups, and
/// re-solves the coupled drivers only on steps whose referenced inputs
/// changed.
#[test]
fn kiva_ground_counters_track_two_slab_dwelling_steps() {
    const STEPS: usize = 24;
    let mut dwelling = load_two_slab_resstock_fixture();
    let mut step_result = StepResult::default();
    let mut heating_active = false;
    for step in 0..STEPS {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("two-slab fixture step {step} must succeed: {err:?}"));
        assert!(
            !step_result.zone_temperatures_c.is_empty()
                && step_result
                    .zone_temperatures_c
                    .iter()
                    .all(|(_, temp_c)| temp_c.is_finite()),
            "step {step} must report finite zone temperatures"
        );
        heating_active |= step_result.hvac_heating_w > 0.0;
    }

    let counters = dwelling.thermal_solver().kiva_ground_counters();
    // Both slabs advance every step and two-phase prepare/commit stepping
    // captures no rollback backups. The environment-half solve is the only
    // coupled-driver re-solve on an unchanged step; port and buoyancy changes
    // that leave every referenced column bitwise unchanged skip the follow-up
    // refreshes, holding the assembled dwelling at one refresh per step.
    assert_eq!(counters.domain_advances, STEPS * 2);
    assert_eq!(counters.coupled_driver_refreshes, STEPS);
    assert_eq!(counters.backup_captures, 0);
    assert_eq!(counters.backup_domain_copies, 0);

    // The January fixture runs real heating loads and keeps the integrated
    // thermal balance closed at rounding scale.
    assert!(heating_active, "January heating must run during the window");
    let closure = &dwelling.health().energy_closure;
    assert!(
        closure.system.tolerance_gross_wh > 0.0,
        "the energy closure must carry a live tolerance gross"
    );
    assert!(
        closure.system.residual_wh.abs() < 1e-6,
        "the integrated thermal balance must close at rounding scale, got {} Wh",
        closure.system.residual_wh
    );
}

/// The phases are differences of the same `Instant` readings that bound the
/// step, so their sum must equal `step_total` exactly (`Duration` equality,
/// no tolerance, no timing dependence).
#[test]
fn profiling_phases_partition_the_step() {
    let mut dwelling = load_cz2a_fixture();
    for _ in 0..96 {
        dwelling.step().expect("cz2a fixture step must succeed");
    }

    let summary = dwelling.profiling_summary();
    let phases = [
        summary.environment,
        summary.control,
        summary.ideal_capacity,
        summary.actors,
        summary.dispatch,
        summary.equipment,
        summary.envelope,
        summary.invariants,
        summary.state_snapshot,
        summary.output,
        summary.accounting,
    ];
    let phase_sum: StdDuration = phases.into_iter().sum();
    assert_eq!(
        phase_sum, summary.step_total,
        "the eleven phase fields must partition step_total exactly after 96 steps"
    );
}

/// A probe actor that declares no interests (the filter calls `decide()`
/// every step) and dispatches nothing.
struct ProbeActor {
    name: &'static str,
}

impl Actor for ProbeActor {
    fn name(&self) -> &str {
        self.name
    }
    fn output_variables(&self) -> &[TelemetryField] {
        &[]
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}
}

/// Per-actor totals accumulate over the run, not per step, and sum exactly
/// to the `actors` phase: each entry's total is the same phase-clock
/// `Instant` difference the phase gets (`Duration` equality, no tolerance,
/// no timing dependence). The assertions name the two probe entries rather
/// than count the list, because `auto_register_actors` may register
/// built-in actors first.
#[test]
fn actor_timings_accumulate_over_the_run() {
    let mut dwelling = load_cz2a_fixture();
    dwelling
        .add_actor(Box::new(ProbeActor { name: "probe_a" }))
        .expect("probe_a must register");
    dwelling
        .add_actor(Box::new(ProbeActor { name: "probe_b" }))
        .expect("probe_b must register");
    for _ in 0..96 {
        dwelling.step().expect("cz2a fixture step must succeed");
    }

    let summary = dwelling.profiling_summary();
    let position = |name: &str| {
        summary
            .per_actor
            .iter()
            .position(|timing| timing.name.as_ref() == name)
            .unwrap_or_else(|| panic!("per_actor must hold a '{name}' entry"))
    };
    let probe_a = position("probe_a");
    let probe_b = position("probe_b");
    assert!(
        probe_a < probe_b,
        "probe_a must be listed before probe_b (registration order): {:?}",
        summary.per_actor
    );

    let timing = |name: &str| {
        let entry = &summary.per_actor[position(name)];
        assert_eq!(
            entry.calls, 96,
            "'{name}' declares no interests, so the filter must call decide() every step"
        );
        entry.total
    };
    let probe_a_total = timing("probe_a");
    let probe_b_total = timing("probe_b");
    assert!(
        probe_a_total > StdDuration::ZERO || probe_b_total > StdDuration::ZERO,
        "the probes' decide() must take measurable time across 96 steps"
    );

    let per_actor_sum: StdDuration = summary.per_actor.iter().map(|t| t.total).sum();
    assert_eq!(
        per_actor_sum, summary.actors,
        "the per-actor totals must sum to the actors phase exactly: both are \
         differences of the same phase-clock Instant readings"
    );
}

/// Reads `VmHWM` (KiB) straight from the test process's `/proc/self/status`.
#[cfg(target_os = "linux")]
fn vm_hwm_kb_now() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<u64>().ok())
        })
}

/// The high-water mark is read once per summary, not per step: after 96 steps
/// it must be a real measurement (`Some`, `> 0`) no greater than the
/// process's `VmHWM` read immediately afterwards (the peak can only grow).
#[test]
#[cfg(target_os = "linux")]
fn profiling_summary_reports_process_high_water_mark() {
    let mut dwelling = load_cz2a_fixture();
    for _ in 0..96 {
        dwelling.step().expect("cz2a fixture step must succeed");
    }

    let summary = dwelling.profiling_summary();
    let kb = summary
        .memory_high_water_kb
        .expect("the summary must carry a high-water mark on Linux");
    assert!(kb > 0, "the high-water mark must be a measurement, never 0");

    let later = vm_hwm_kb_now().expect("a VmHWM read must succeed in the test process");
    assert!(
        kb <= later,
        "the summary's high-water mark {kb} KiB must not exceed the later VmHWM read {later} KiB"
    );
}

/// The finalisation is timed once, outside `step_total`: the summary's
/// `finish` is None while the run is unfinalised, Some after the run's
/// finalising call (the billing finalisation and the Parquet report's
/// flush, close and publish), and a later finalising call leaves the
/// first call's measurement. The duration's value is not asserted.
#[test]
fn profiling_finish_timer_covers_file_finalisation() {
    let dir = tempfile::tempdir().expect("temp directory");
    let parquet = dir.path().join("cz2a_frame.parquet");
    let mut dwelling = load_cz2a_fixture_with_parquet(&parquet);
    for _ in 0..96 {
        dwelling.step().expect("cz2a fixture step must succeed");
    }

    let before = dwelling.profiling_summary();
    assert!(
        before.finish.is_none(),
        "the summary of an unfinalised run carries no finish measurement: {before:?}"
    );

    dwelling
        .simulate()
        .expect("the finalising simulate completes");
    let finish = dwelling
        .profiling_summary()
        .finish
        .expect("the finalising call is timed");
    assert!(
        parquet.exists(),
        "the Parquet file exists at its final name after the finalising call"
    );

    dwelling
        .simulate()
        .expect("a later finalising call finalises nothing");
    let again = dwelling
        .profiling_summary()
        .finish
        .expect("the measurement stays");
    assert_eq!(
        again, finish,
        "the later call leaves the first call's measurement"
    );
}
