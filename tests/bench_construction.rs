//! The benches' dwelling construction paths, exercised by the suite.
//!
//! The bench binaries compile the same fixtures the CI bench job runs, but
//! `cargo bench --no-run` only compiles them: a bench fixture that no
//! longer constructs (a construction-time hardening guard rejecting it)
//! fails a CI bench run, not a build. These tests construct every bench
//! binary's dwellings through the bench's own fixture code, so bench rot
//! fails the suite with a named test instead.

#[path = "../benches/common.rs"]
mod bench_common;

use std::path::Path;

use hares_core::{Dwelling, DwellingBlueprint, SimulationEngine};
use hares_fleet::Fleet;
use tempfile::tempdir;

/// The rl_step bench's construction path: the shared synthetic TOML
/// fixture through `Dwelling::from_toml_config_with_reports`, the exact
/// call the bench's `dwelling_step_single` setup makes.
#[test]
fn bench_rl_step_dwelling_constructs() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-single", "toml");
    bench_common::synthetic_toml_case(&path, 86_400);
    let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the rl_step bench's dwelling must construct");
    dwelling
        .step()
        .expect("the rl_step bench's dwelling must step");
}

/// The rl_episode bench's construction path: the same shared fixture at
/// the episode resolutions the bench builds (1-minute steps and the
/// 900-second episode step) through the bench's `dwelling_at` call shape.
#[test]
fn bench_rl_episode_dwellings_construct() {
    let dir = tempdir().expect("bench temp dir");
    for time_res_s in [60, 900] {
        let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-episode", "toml");
        std::fs::write(&path, bench_common::synthetic_toml(86_400, time_res_s))
            .expect("write the rl_episode bench's TOML");
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new())).unwrap_or_else(|e| {
            panic!("the rl_episode bench's dwelling must construct at {time_res_s} s: {e}")
        });
    }
}

/// The fleet bench's construction path: the shared HPXML fixture through
/// `build_dwelling_config` with the fleet shape (no own reports, 900 s
/// steps) into `Fleet::from_buildings`, exactly what the bench's fold
/// setup builds.
#[test]
fn bench_fleet_constructs() {
    let dir = tempdir().expect("bench temp dir");
    let schedule_path = bench_common::numbered_path(dir.path(), "hares-bench-schedule", "csv");
    let weather_path = bench_common::numbered_path(dir.path(), "hares-bench-weather", "epw");
    bench_common::write_schedule_csv(&schedule_path);
    bench_common::write_weather_epw(&weather_path);
    let configs = (0..3)
        .map(|idx| {
            let mut config = bench_common::build_dwelling_config(
                dir.path(),
                idx + 1,
                schedule_path.clone(),
                weather_path.clone(),
                bench_common::repo_defaults_path(),
                chrono::Duration::hours(24),
            );
            config.settings.sim_config.reports.clear();
            config.settings.sim_config.time_res = chrono::Duration::seconds(900);
            config
        })
        .collect::<Vec<_>>();
    Fleet::from_buildings(configs).expect("the fleet bench's fleet must construct");
}

/// The single_building bench's construction path: the shared HPXML
/// fixture through `build_dwelling_config` and `SimulationEngine::run`,
/// the construction the bench performs per iteration. One day at the
/// fleet's 900 s steps witnesses the full construction (HPXML
/// resolution, defaults, weather parse) at suite cost.
#[test]
fn bench_single_building_constructs_and_runs() {
    let dir = tempdir().expect("bench temp dir");
    let schedule_path = bench_common::numbered_path(dir.path(), "hares-bench-schedule", "csv");
    let weather_path = bench_common::numbered_path(dir.path(), "hares-bench-weather", "epw");
    bench_common::write_schedule_csv(&schedule_path);
    bench_common::write_weather_epw(&weather_path);
    let mut config = bench_common::build_dwelling_config(
        dir.path(),
        1,
        schedule_path,
        weather_path,
        bench_common::repo_defaults_path(),
        chrono::Duration::hours(24),
    );
    config.settings.sim_config.time_res = chrono::Duration::seconds(900);
    let engine = SimulationEngine::new();
    let dir_out = tempdir().expect("bench output temp dir");
    let _witness = engine
        .run(relocate_reports(&config, dir_out.path()))
        .expect("the single_building bench's run must construct and run");
}

/// The checkpoint bench's two rosters and its own setup assertions, at
/// suite cost: both rosters construct, the prefix-stepped state saves to
/// the pinned file path, the gated parse restores into a fresh dwelling
/// and re-saves the same checkpoint, and the restored run's continuation
/// holds the continuous run's state. The bench runs the same assertions
/// once per roster size in its own setup; here they fail the suite with a
/// named test when the benches' fixture handling rots.
#[test]
fn bench_checkpoint_round_trip_assertions_hold_at_both_roster_sizes() {
    let dir = tempdir().expect("bench temp dir");
    bench_common::assert_checkpoint_round_trip(
        dir.path(),
        || bench_common::checkpoint_small_dwelling(dir.path()),
        bench_common::CHECKPOINT_SMALL_PREFIX_STEPS,
        bench_common::CHECKPOINT_SMALL_CONTINUATION_STEPS,
        "the checkpoint bench's small roster",
    );
    let schedule_path =
        bench_common::numbered_path(dir.path(), "hares-bench-checkpoint-schedule", "csv");
    let weather_path =
        bench_common::numbered_path(dir.path(), "hares-bench-checkpoint-weather", "epw");
    bench_common::write_schedule_csv(&schedule_path);
    bench_common::write_weather_epw(&weather_path);
    bench_common::assert_checkpoint_round_trip(
        dir.path(),
        || bench_common::checkpoint_large_dwelling(dir.path(), 1, &schedule_path, &weather_path),
        bench_common::CHECKPOINT_LARGE_PREFIX_STEPS,
        bench_common::CHECKPOINT_LARGE_CONTINUATION_STEPS,
        "the checkpoint bench's large roster",
    );
}

/// The JSON one-shot has no fleet constructor to reject an empty roster before
/// it divides encoded bytes by the operator's home count.
#[test]
fn bench_fleet_snapshot_one_shot_rejects_zero_homes() {
    assert_eq!(
        bench_common::parse_snapshot_home_count("10")
            .expect("a positive roster parses")
            .get(),
        10
    );
    assert!(bench_common::parse_snapshot_home_count("0").is_err());
}

/// The fleet snapshot bench's construction path and its own setup witness,
/// at suite cost: the HPXML fleet builds, the frame and the JSON bytes each
/// restore the state they captured, and the frame's metadata round-trips. The
/// bench runs the same witness once before anything is timed; here it fails
/// the suite with a named test when the benches' fixture handling rots.
#[test]
fn bench_fleet_snapshot_round_trip_assertions_hold() {
    let dir = tempdir().expect("bench temp dir");
    bench_common::assert_fleet_snapshot_round_trip(dir.path());
}

/// The invariant-cost bench's instrument and both rosters, at suite cost:
/// the enforcement witness (a violation's step fails naming the check in
/// the default and re-enabled states and runs clean in the off state, for
/// both violation flavors), then each roster's first steps under both
/// arms. The bench runs the same assertions once per invocation before
/// anything is timed; here they fail the suite with a named test when the
/// instrument or the fixtures rot.
#[test]
fn bench_invariant_cost_witness_and_rosters_hold() {
    let dir = tempdir().expect("bench temp dir");
    bench_common::assert_validation_witness(dir.path());
    for (arm, enabled) in [("on", true), ("off", false)] {
        let mut small = bench_common::invariant_cost_small_dwelling(dir.path());
        small.set_step_validation_enabled(enabled);
        small
            .step()
            .unwrap_or_else(|err| panic!("the small roster's {arm} step fails: {err}"));
        let mut large = bench_common::invariant_cost_large_dwelling(dir.path(), 1);
        large.set_step_validation_enabled(enabled);
        large
            .step()
            .unwrap_or_else(|err| panic!("the large roster's {arm} step fails: {err}"));
    }
}

/// The rl_episode bench's year episode runs to completion: the 8760-step
/// bench's dwelling (the shared synthetic fixture, the shared
/// YEAR_EPISODE_* shapes, the leap-year start 2024-01-01) steps its full
/// 8,760-step loop without meeting the run's end. At a 365-day duration the
/// typical-weather rule's Feb 29 skip leaves 8,736 steps, so the bench
/// configures a 366-day duration to hold all 8,760 leap-year steps. The
/// non-leap-start case starts 2023-01-01, where the run year carries no
/// Feb 29 to skip and the same 366-day duration holds the full 8,784
/// steps: the witness steps every one of them. The suite runs the
/// episodes' constructions and full step loops at suite cost (about two
/// seconds), so the boundary stays covered by the regular test suite.
#[test]
fn bench_rl_episode_year_episode_steps_to_completion() {
    let dir = tempdir().expect("bench temp dir");
    // The leap start: with the skip, exactly 8,760 steps, the bench's own
    // loop length.
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-episode-year", "toml");
    std::fs::write(
        &path,
        bench_common::synthetic_toml(
            bench_common::YEAR_EPISODE_DURATION_S,
            bench_common::YEAR_EPISODE_TIME_RES_S,
        ),
    )
    .expect("write the year episode's TOML");
    let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the year episode's dwelling must construct");
    for step in 0..bench_common::YEAR_EPISODE_STEPS {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("the year episode's step {step} fails: {err}"));
    }

    // The non-leap start: no Feb 29 in the run year, no skip, and the
    // duration's full 8,784 steps exist to run.
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-episode-year", "toml");
    std::fs::write(
        &path,
        bench_common::synthetic_toml_with_start(
            bench_common::YEAR_EPISODE_DURATION_S,
            bench_common::YEAR_EPISODE_TIME_RES_S,
            "2023-01-01T00:00:00Z",
        ),
    )
    .expect("write the non-leap year episode's TOML");
    let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the non-leap year episode's dwelling must construct");
    let non_leap_steps: u64 =
        (bench_common::YEAR_EPISODE_DURATION_S / bench_common::YEAR_EPISODE_TIME_RES_S) as u64;
    assert_eq!(
        non_leap_steps, 8_784,
        "the 366-day duration at 3600 s holds 8,784 steps"
    );
    for step in 0..non_leap_steps {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("the non-leap year episode's step {step} fails: {err}"));
    }
}

/// The diagnostics_report bench's construction path: the shared cz4a
/// parity fixture through `cz4a_config`, one `DwellingBlueprint` per arm
/// (the parse the bench hoists outside the timed region), then
/// `blueprint.build()` plus `engine.run_dwelling`, the exact calls each
/// timed iteration makes. Both arms complete and write 1,440 CSV rows,
/// with the diagnostics columns present only in the `with` arm; no
/// wall-clock assertion.
#[test]
fn bench_diagnostics_report_blueprint_constructs_and_runs() {
    let dir = tempdir().expect("bench temp dir");
    let engine = SimulationEngine::new();
    for (label, diagnostics) in [("without", false), ("with", true)] {
        let output = dir.path().join(format!("bench-diagnostics-{label}.csv"));
        let blueprint =
            DwellingBlueprint::from_config(bench_common::cz4a_config(diagnostics, &output))
                .unwrap_or_else(|e| {
                    panic!("the diagnostics bench's {label} blueprint must construct: {e}")
                });
        let sim_config = blueprint.settings().sim_config.clone();
        let mut dwelling = blueprint
            .build()
            .unwrap_or_else(|e| panic!("the diagnostics bench's {label} dwelling must build: {e}"));
        engine
            .run_dwelling(&mut dwelling, &sim_config)
            .unwrap_or_else(|e| panic!("the diagnostics bench's {label} run must complete: {e}"));
        let csv = std::fs::read_to_string(&output)
            .unwrap_or_else(|e| panic!("the diagnostics bench's {label} CSV must exist: {e}"));
        let mut rows = csv
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty());
        let header = rows
            .next()
            .unwrap_or_else(|| panic!("the diagnostics bench's {label} CSV needs a header"));
        assert_eq!(
            header.split(',').any(|column| column == "zone1_temp_c"),
            diagnostics,
            "the diagnostics bench's {label} arm must wire its diagnostics request"
        );
        assert_eq!(
            rows.count(),
            1_440,
            "the diagnostics bench's {label} arm must run the full one-day fixture"
        );
    }
}

/// The shared fixture's report destinations are relative to the bench
/// directory the caller passes; a re-run in a test writes its own files,
/// so the report paths point at the test's own directory.
fn relocate_reports(
    config: &hares_core::DwellingConfig,
    out_dir: &Path,
) -> hares_core::DwellingConfig {
    let mut config = config.clone();
    for report in &mut config.settings.sim_config.reports {
        if let hares_input::Destination::Csv { path, .. } = &mut report.destination
            && let Some(name) = path.file_name()
        {
            *path = out_dir.join(name);
        }
    }
    config
}
