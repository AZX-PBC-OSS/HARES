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

use hares_core::{
    Dwelling, DwellingBlueprint, ObservationPlan, ObservationWarnOnce, SimulationEngine,
};
use hares_fleet::Fleet;
use hares_input::PhysicsProfile;
use rayon::prelude::*;
use tempfile::tempdir;

/// The read-back physics identity a bench fixture built under `arm` must
/// report: the fixture's profile is explicit, so a fixture that silently
/// falls back to the library default fails the Fast assertion.
fn assert_built_profile(dwelling: &Dwelling, arm: bench_common::ProfileArm) {
    let expected = match arm.profile {
        PhysicsProfile::Fast => hares_core::ResolvedPhysicsProfile::Fast,
        PhysicsProfile::Accurate => hares_core::ResolvedPhysicsProfile::Accurate,
    };
    assert_eq!(
        dwelling.resolved_model().physics.profile,
        expected,
        "the fixture built under {} must report its explicit profile",
        arm.profile
    );
}

#[test]
fn bench_profile_arm_ids_preserve_fast_and_suffix_accurate() {
    let [fast, accurate] = bench_common::PROFILE_ARMS;
    assert_eq!(fast.profile, PhysicsProfile::Fast);
    assert_eq!(accurate.profile, PhysicsProfile::Accurate);
    for base_id in ["30_day", "simulate/without", "10"] {
        assert_eq!(fast.id(base_id), base_id);
        assert_eq!(accurate.id(base_id), format!("{base_id}/accurate"));
    }
}

/// The rl_step bench's construction path: the shared synthetic TOML
/// fixture through `Dwelling::from_toml_config_with_reports`, the exact
/// call the bench's `dwelling_step_single` setup makes.
#[test]
fn bench_rl_step_dwelling_constructs() {
    let dir = tempdir().expect("bench temp dir");
    for arm in bench_common::PROFILE_ARMS {
        let path = bench_common::numbered_path(
            dir.path(),
            &format!("hares-bench-rl-single-{}", arm.profile),
            "toml",
        );
        bench_common::synthetic_toml_case(&path, 86_400, arm.profile);
        let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .unwrap_or_else(|e| {
                panic!(
                    "the rl_step bench's {} dwelling must construct: {e}",
                    arm.profile
                )
            });
        assert_built_profile(&dwelling, arm);
        dwelling.step().unwrap_or_else(|e| {
            panic!(
                "the rl_step bench's {} dwelling must step: {e}",
                arm.profile
            )
        });
    }
}

/// The rl_episode bench's construction path: the same shared fixture at
/// the episode resolutions the bench builds (1-minute steps and the
/// 900-second episode step) through the bench's `dwelling_at` call shape.
#[test]
fn bench_rl_episode_dwellings_construct() {
    let dir = tempdir().expect("bench temp dir");
    for time_res_s in [60, 900] {
        for arm in bench_common::PROFILE_ARMS {
            let path = bench_common::numbered_path(
                dir.path(),
                &format!("hares-bench-rl-episode-{}", arm.profile),
                "toml",
            );
            std::fs::write(
                &path,
                bench_common::synthetic_toml(86_400, time_res_s, arm.profile),
            )
            .expect("write the rl_episode bench's TOML");
            let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
                .unwrap_or_else(|e| {
                    panic!(
                        "the rl_episode bench's {} dwelling must construct at {time_res_s} s: {e}",
                        arm.profile
                    )
                });
            assert_built_profile(&dwelling, arm);
        }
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
    for arm in bench_common::PROFILE_ARMS {
        let configs = (0..3)
            .map(|idx| {
                let mut config = bench_common::build_dwelling_config(
                    dir.path(),
                    idx + 1,
                    schedule_path.clone(),
                    weather_path.clone(),
                    bench_common::repo_defaults_path(),
                    chrono::Duration::hours(24),
                    arm.profile,
                );
                config.settings.sim_config.reports.clear();
                config.settings.sim_config.time_res = chrono::Duration::seconds(900);
                config
            })
            .collect::<Vec<_>>();
        assert!(
            configs
                .iter()
                .all(|config| config.settings.sim_config.physics_profile == arm.profile),
            "every fleet fixture config must carry the {} profile explicitly",
            arm.profile
        );
        Fleet::from_buildings(configs).unwrap_or_else(|e| {
            panic!(
                "the fleet bench's {} fleet must construct: {e}",
                arm.profile
            )
        });
    }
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
    let engine = SimulationEngine::new();
    for arm in bench_common::PROFILE_ARMS {
        let mut config = bench_common::build_dwelling_config(
            dir.path(),
            1,
            schedule_path.clone(),
            weather_path.clone(),
            bench_common::repo_defaults_path(),
            chrono::Duration::hours(24),
            arm.profile,
        );
        config.settings.sim_config.time_res = chrono::Duration::seconds(900);
        let dir_out = tempdir().expect("bench output temp dir");
        let config = relocate_reports(&config, dir_out.path());
        let dwelling = Dwelling::from_config(config.clone()).unwrap_or_else(|e| {
            panic!(
                "the single_building bench's {} dwelling must construct: {e}",
                arm.profile
            )
        });
        assert_built_profile(&dwelling, arm);
        let _witness = engine.run(config).unwrap_or_else(|e| {
            panic!(
                "the single_building bench's {} run must construct and run: {e}",
                arm.profile
            )
        });
    }
}

/// The dynamic-duct bench's construction path: the synthetic two-zone HPXML
/// through `dynamic_duct_config` for both profile arms, asserting each
/// dwelling reports its explicit profile and reaches the live coupled duct
/// model the benchmark steps.
#[test]
fn bench_dynamic_duct_dwellings_construct_for_both_profiles() {
    let dir = tempdir().expect("bench temp dir");
    for arm in bench_common::PROFILE_ARMS {
        let config =
            bench_common::dynamic_duct_config(dir.path(), chrono::Duration::days(1), arm.profile);
        let dwelling = Dwelling::from_config(config.clone()).unwrap_or_else(|e| {
            panic!(
                "the dynamic_duct bench's {} dwelling must construct: {e}",
                arm.profile
            )
        });
        assert_built_profile(&dwelling, arm);
        bench_common::assert_dynamic_ducts_active(&config, 24);
    }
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
    let schedule_path =
        bench_common::numbered_path(dir.path(), "hares-bench-checkpoint-schedule", "csv");
    let weather_path =
        bench_common::numbered_path(dir.path(), "hares-bench-checkpoint-weather", "epw");
    bench_common::write_schedule_csv(&schedule_path);
    bench_common::write_weather_epw(&weather_path);
    for arm in bench_common::PROFILE_ARMS {
        bench_common::assert_checkpoint_round_trip(
            dir.path(),
            || {
                let dwelling = bench_common::checkpoint_small_dwelling(dir.path(), arm.profile);
                assert_built_profile(&dwelling, arm);
                dwelling
            },
            bench_common::CHECKPOINT_SMALL_PREFIX_STEPS,
            bench_common::CHECKPOINT_SMALL_CONTINUATION_STEPS,
            &format!("the checkpoint bench's {} small roster", arm.profile),
        );
        bench_common::assert_checkpoint_round_trip(
            dir.path(),
            || {
                let dwelling = bench_common::checkpoint_large_dwelling(
                    dir.path(),
                    1,
                    &schedule_path,
                    &weather_path,
                    arm.profile,
                );
                assert_built_profile(&dwelling, arm);
                dwelling
            },
            bench_common::CHECKPOINT_LARGE_PREFIX_STEPS,
            bench_common::CHECKPOINT_LARGE_CONTINUATION_STEPS,
            &format!("the checkpoint bench's {} large roster", arm.profile),
        );
    }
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
    for arm in bench_common::PROFILE_ARMS {
        let dwellings = bench_common::snapshot_dwellings(dir.path(), 1, false, arm.profile);
        assert_built_profile(&dwellings[0], arm);
        bench_common::assert_fleet_snapshot_round_trip(dir.path(), arm.profile);
    }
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
    for profile_arm in bench_common::PROFILE_ARMS {
        bench_common::assert_validation_witness(dir.path(), profile_arm.profile);
        for (arm, enabled) in [("on", true), ("off", false)] {
            let mut small =
                bench_common::invariant_cost_small_dwelling(dir.path(), profile_arm.profile);
            assert_built_profile(&small, profile_arm);
            small.set_step_validation_enabled(enabled);
            small.step().unwrap_or_else(|err| {
                panic!(
                    "the {} small roster's {arm} step fails: {err}",
                    profile_arm.profile
                )
            });
            let mut large =
                bench_common::invariant_cost_large_dwelling(dir.path(), 1, profile_arm.profile);
            assert_built_profile(&large, profile_arm);
            large.set_step_validation_enabled(enabled);
            large.step().unwrap_or_else(|err| {
                panic!(
                    "the {} large roster's {arm} step fails: {err}",
                    profile_arm.profile
                )
            });
        }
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
    let non_leap_steps: u64 =
        (bench_common::YEAR_EPISODE_DURATION_S / bench_common::YEAR_EPISODE_TIME_RES_S) as u64;
    assert_eq!(
        non_leap_steps, 8_784,
        "the 366-day duration at 3600 s holds 8,784 steps"
    );
    for arm in bench_common::PROFILE_ARMS {
        // The leap start: with the skip, exactly 8,760 steps, the bench's own
        // loop length.
        let path = bench_common::numbered_path(
            dir.path(),
            &format!("hares-bench-rl-episode-year-{}", arm.profile),
            "toml",
        );
        std::fs::write(
            &path,
            bench_common::synthetic_toml(
                bench_common::YEAR_EPISODE_DURATION_S,
                bench_common::YEAR_EPISODE_TIME_RES_S,
                arm.profile,
            ),
        )
        .expect("write the year episode's TOML");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .unwrap_or_else(|e| {
                panic!(
                    "the year episode's {} dwelling must construct: {e}",
                    arm.profile
                )
            });
        assert_built_profile(&dwelling, arm);
        for step in 0..bench_common::YEAR_EPISODE_STEPS {
            dwelling.step().unwrap_or_else(|err| {
                panic!(
                    "the {} year episode's step {step} fails: {err}",
                    arm.profile
                )
            });
        }

        // The non-leap start: no Feb 29 in the run year, no skip, and the
        // duration's full 8,784 steps exist to run.
        let path = bench_common::numbered_path(
            dir.path(),
            &format!("hares-bench-rl-episode-non-leap-{}", arm.profile),
            "toml",
        );
        std::fs::write(
            &path,
            bench_common::synthetic_toml_with_start(
                bench_common::YEAR_EPISODE_DURATION_S,
                bench_common::YEAR_EPISODE_TIME_RES_S,
                "2023-01-01T00:00:00Z",
                arm.profile,
            ),
        )
        .expect("write the non-leap year episode's TOML");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .unwrap_or_else(|e| {
                panic!(
                    "the non-leap year episode's {} dwelling must construct: {e}",
                    arm.profile
                )
            });
        assert_built_profile(&dwelling, arm);
        for step in 0..non_leap_steps {
            dwelling.step().unwrap_or_else(|err| {
                panic!(
                    "the {} non-leap year episode's step {step} fails: {err}",
                    arm.profile
                )
            });
        }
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
        for arm in bench_common::PROFILE_ARMS {
            let output = dir
                .path()
                .join(format!("bench-diagnostics-{label}-{}.csv", arm.profile));
            let blueprint = DwellingBlueprint::from_config(bench_common::cz4a_config(
                diagnostics,
                &output,
                arm.profile,
            ))
            .unwrap_or_else(|e| {
                panic!(
                    "the diagnostics bench's {} {label} blueprint must construct: {e}",
                    arm.profile
                )
            });
            let sim_config = blueprint.settings().sim_config.clone();
            let mut dwelling = blueprint.build().unwrap_or_else(|e| {
                panic!(
                    "the diagnostics bench's {} {label} dwelling must build: {e}",
                    arm.profile
                )
            });
            assert_built_profile(&dwelling, arm);
            engine
                .run_dwelling(&mut dwelling, &sim_config)
                .unwrap_or_else(|e| {
                    panic!(
                        "the diagnostics bench's {} {label} run must complete: {e}",
                        arm.profile
                    )
                });
            let csv = std::fs::read_to_string(&output).unwrap_or_else(|e| {
                panic!(
                    "the diagnostics bench's {} {label} CSV must exist: {e}",
                    arm.profile
                )
            });
            let mut rows = csv
                .lines()
                .filter(|line| !line.starts_with('#') && !line.trim().is_empty());
            let header = rows.next().unwrap_or_else(|| {
                panic!(
                    "the diagnostics bench's {} {label} CSV needs a header",
                    arm.profile
                )
            });
            assert_eq!(
                header.split(',').any(|column| column == "zone1_temp_c"),
                diagnostics,
                "the diagnostics bench's {} {label} arm must wire its diagnostics request",
                arm.profile
            );
            assert_eq!(
                rows.count(),
                1_440,
                "the diagnostics bench's {} {label} arm must run the full one-day fixture",
                arm.profile
            );
        }
    }
}

/// The RL benches' narrow observation width: the same five fields
/// `benches/rl_episode.rs` reads, so the reset-equivalence tests observe
/// the surface the benches time.
const RL_OBSERVATION_FIELDS: &[&str] = &[
    "outdoor_temp",
    "zone_temp[Indoor]",
    "total_power_w",
    "equipment_power[Electric Furnace]",
    "setpoint_heat[Indoor]",
];

/// One step followed by the dwelling's narrow observation vector, the work
/// the RL benches time per iteration.
fn step_and_observe(dwelling: &mut Dwelling) -> Vec<f64> {
    dwelling.step().expect("the dwelling steps");
    dwelling
        .telemetry()
        .expect("the dwelling reports telemetry")
        .observation_vec(RL_OBSERVATION_FIELDS, &mut ObservationWarnOnce::default())
        .expect("the narrow observation resolves")
}

/// The checkpoint reset the RL benches use: a step-0
/// checkpoint-restored dwelling takes the same next step as a fresh one,
/// in state, observation and canonical checkpoint bytes, and a repeated
/// restore into an already-stepped dwelling is the same step again.
#[test]
fn bench_step_zero_checkpoint_reset_matches_fresh_single() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-single", "toml");
    bench_common::synthetic_toml_case(&path, 86_400, bench_common::FAST_ARM.profile);
    let build = || {
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .expect("the rl_step bench's dwelling must construct")
    };

    let template = build();
    assert_built_profile(&template, bench_common::FAST_ARM);
    let checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&template));
    let mut fresh = build();
    let mut restored = build();
    bench_common::restore_checkpoints(std::slice::from_mut(&mut restored), &checkpoints);

    let fresh_observation = step_and_observe(&mut fresh);
    let restored_observation = step_and_observe(&mut restored);
    assert_eq!(
        fresh_observation, restored_observation,
        "the restored dwelling's next observation differs from the fresh dwelling's"
    );
    assert_eq!(
        bench_common::canonical_checkpoint_bytes(
            &fresh.save_checkpoint().expect("the fresh state saves")
        ),
        bench_common::canonical_checkpoint_bytes(
            &restored
                .save_checkpoint()
                .expect("the restored state saves")
        ),
        "the restored dwelling's next-step state differs from the fresh dwelling's"
    );

    // A repeated restore into an already-stepped dwelling is the same step.
    bench_common::restore_checkpoints(std::slice::from_mut(&mut restored), &checkpoints);
    assert_eq!(
        step_and_observe(&mut restored),
        fresh_observation,
        "a repeated restore into an already-stepped dwelling is not the fresh step"
    );
    assert_eq!(
        bench_common::canonical_checkpoint_bytes(
            &restored
                .save_checkpoint()
                .expect("the repeatedly restored state saves")
        ),
        bench_common::canonical_checkpoint_bytes(
            &fresh.save_checkpoint().expect("the fresh state saves")
        ),
        "a repeated restore into an already-stepped dwelling changes its next-step state"
    );
}

/// The RL boundary's full-day reset: a restored dwelling reuses its frozen
/// observation plan through the same control, step, observation and reward
/// loop as a fresh dwelling, including when reset after a completed episode.
#[test]
fn bench_fixed_policy_reset_matches_fresh_full_day() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-boundary", "toml");
    std::fs::write(
        &path,
        bench_common::synthetic_toml(86_400, 900, bench_common::FAST_ARM.profile),
    )
    .expect("write the RL boundary fixture");
    let build = || {
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .expect("the RL boundary dwelling constructs")
    };
    let fields: Vec<String> = RL_OBSERVATION_FIELDS
        .iter()
        .map(|field| (*field).to_string())
        .collect();

    let template = build();
    assert_built_profile(&template, bench_common::FAST_ARM);
    let checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&template));
    let mut fresh = build();
    let fresh_plan = fresh
        .observation_plan(&fields)
        .expect("the fresh plan resolves");
    let mut restored = build();
    let restored_plan = restored
        .observation_plan(&fields)
        .expect("the restored plan resolves");
    bench_common::restore_checkpoints(std::slice::from_mut(&mut restored), &checkpoints);

    let fresh_trace = fixed_policy_day_trace(&mut fresh, &fresh_plan);
    let restored_trace = fixed_policy_day_trace(&mut restored, &restored_plan);
    assert_eq!(
        fresh_trace, restored_trace,
        "the restored dwelling's full-day observations or rewards differ from the fresh run"
    );
    let fresh_end = bench_common::canonical_checkpoint_bytes(
        &fresh.save_checkpoint().expect("the fresh day saves"),
    );
    assert_eq!(
        fresh_end,
        bench_common::canonical_checkpoint_bytes(
            &restored.save_checkpoint().expect("the restored day saves")
        ),
        "the restored dwelling's full-day end state differs from the fresh run"
    );

    bench_common::restore_checkpoints(std::slice::from_mut(&mut restored), &checkpoints);
    assert_eq!(
        fresh_trace,
        fixed_policy_day_trace(&mut restored, &restored_plan),
        "resetting a completed episode does not reproduce the fresh full-day trace"
    );
    assert_eq!(
        fresh_end,
        bench_common::canonical_checkpoint_bytes(
            &restored
                .save_checkpoint()
                .expect("the repeated restored day saves")
        ),
        "resetting a completed episode changes its full-day end state"
    );
}

/// One day of the boundary benchmark's fixed policy: every step applies the
/// same furnace setpoint, observes through the frozen plan, and computes the
/// default reward from net electric power.
fn fixed_policy_day_trace(dwelling: &mut Dwelling, plan: &ObservationPlan) -> Vec<(Vec<f64>, f64)> {
    let signal = hares_types::ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: Some(2.0),
    };
    let mut out = vec![0.0; RL_OBSERVATION_FIELDS.len()];
    (0..96)
        .map(|_| {
            dwelling.apply_control("Electric Furnace", signal.clone());
            let result = dwelling.step().expect("the fixed-policy step runs");
            dwelling
                .observe_into(plan, &mut out)
                .expect("the frozen plan observes");
            (out.clone(), -result.net_electric_power_w / 1000.0)
        })
        .collect()
}

/// Two restores from one step-0 checkpoint mutate independently: stepping
/// one leaves the other at the checkpoint's state and its next step the
/// same as the first's.
#[test]
fn bench_step_zero_checkpoint_resets_are_independent() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-single", "toml");
    bench_common::synthetic_toml_case(&path, 86_400, bench_common::FAST_ARM.profile);
    let build = || {
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .expect("the rl_step bench's dwelling must construct")
    };

    let template = build();
    let checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&template));
    let mut first = build();
    let mut second = build();
    bench_common::restore_checkpoints(std::slice::from_mut(&mut first), &checkpoints);
    bench_common::restore_checkpoints(std::slice::from_mut(&mut second), &checkpoints);

    let first_observation = step_and_observe(&mut first);
    assert_eq!(
        bench_common::canonical_checkpoint_bytes(
            &second.save_checkpoint().expect("the second state saves")
        ),
        bench_common::canonical_checkpoint_bytes(&checkpoints[0]),
        "stepping one restore mutated the other"
    );
    assert_eq!(
        step_and_observe(&mut second),
        first_observation,
        "the two restores' next steps differ"
    );
}

/// The vector RL benches' reset: a parallel step over checkpoint-restored
/// dwellings matches the same step over fresh dwellings, per-dwelling
/// observation and canonical checkpoint bytes included.
#[test]
fn bench_step_zero_checkpoint_reset_matches_fresh_vector() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-vec", "toml");
    bench_common::synthetic_toml_case(&path, 86_400, bench_common::FAST_ARM.profile);
    let build = || {
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .expect("the rl_step bench's vector dwelling must construct")
    };

    let template: Vec<Dwelling> = (0..3).map(|_| build()).collect();
    let checkpoints = bench_common::save_checkpoints(&template);
    let mut fresh: Vec<Dwelling> = (0..3).map(|_| build()).collect();
    let mut restored: Vec<Dwelling> = (0..3).map(|_| build()).collect();
    bench_common::restore_checkpoints(&mut restored, &checkpoints);

    let fresh_observations = step_vector_and_observe(&mut fresh);
    let restored_observations = step_vector_and_observe(&mut restored);
    assert_eq!(
        fresh_observations, restored_observations,
        "the restored vector's parallel-step observations differ from the fresh vector's"
    );
    for (fresh, restored) in fresh.iter().zip(&restored) {
        assert_eq!(
            bench_common::canonical_checkpoint_bytes(
                &fresh.save_checkpoint().expect("the fresh state saves")
            ),
            bench_common::canonical_checkpoint_bytes(
                &restored
                    .save_checkpoint()
                    .expect("the restored state saves")
            ),
            "the restored vector's next-step state differs from the fresh vector's"
        );
    }
}

/// The vector step-and-observe the `rl_episode/batch_step` bench times:
/// every dwelling steps and reports its observation in one parallel pass.
fn step_vector_and_observe(dwellings: &mut [Dwelling]) -> Vec<Vec<f64>> {
    dwellings
        .par_iter_mut()
        .map(|dwelling| {
            dwelling.step().expect("the vector dwelling steps");
            dwelling
                .telemetry()
                .expect("the vector dwelling reports telemetry")
                .observation_vec(RL_OBSERVATION_FIELDS, &mut ObservationWarnOnce::default())
                .expect("the narrow observation resolves")
        })
        .collect()
}

/// The invariant-cost benches' full-arm reset: for each roster, a
/// checkpoint-restored dwelling marches the arm to the same end state as a
/// fresh one. The large HPXML roster exercises the step-0 checkpoint's
/// eight-equipment state, the roster the fleet and single_building benches
/// run.
#[test]
fn bench_step_zero_checkpoint_reset_matches_fresh_full_arm() {
    let dir = tempdir().expect("bench temp dir");
    for arm in bench_common::PROFILE_ARMS {
        let path = bench_common::invariant_cost_small_fixture(dir.path(), arm.profile);
        assert_full_arm_restore_matches_fresh(
            || {
                let dwelling = bench_common::invariant_cost_small_dwelling_at(&path);
                assert_built_profile(&dwelling, arm);
                dwelling
            },
            bench_common::INVARIANT_COST_SMALL_ARM_STEPS,
            &format!("the {} small roster", arm.profile),
        );
        assert_full_arm_restore_matches_fresh(
            || {
                let dwelling =
                    bench_common::invariant_cost_large_dwelling(dir.path(), 1, arm.profile);
                assert_built_profile(&dwelling, arm);
                dwelling
            },
            bench_common::INVARIANT_COST_LARGE_ARM_STEPS,
            &format!("the {} large roster", arm.profile),
        );
    }
}

/// One roster's full-arm reset witness: save a step-0 checkpoint from a
/// template dwelling, restore it into a second dwelling, march both the
/// fresh and the restored dwelling the arm's steps, and require the two
/// end states' canonical bytes to match.
fn assert_full_arm_restore_matches_fresh(
    build: impl Fn() -> Dwelling,
    arm_steps: u64,
    label: &str,
) {
    let template = build();
    let checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&template));
    let mut fresh = build();
    let mut restored = build();
    bench_common::restore_checkpoints(std::slice::from_mut(&mut restored), &checkpoints);

    for _ in 0..arm_steps {
        fresh
            .step()
            .unwrap_or_else(|err| panic!("{label}: the fresh arm steps: {err}"));
        restored
            .step()
            .unwrap_or_else(|err| panic!("{label}: the restored arm steps: {err}"));
    }
    assert_eq!(
        bench_common::canonical_checkpoint_bytes(
            &fresh.save_checkpoint().expect("the fresh arm saves")
        ),
        bench_common::canonical_checkpoint_bytes(
            &restored.save_checkpoint().expect("the restored arm saves")
        ),
        "{label}: the restored arm's end state differs from the fresh arm's"
    );
}

/// The reset-timing helper's contract: it runs the reset before every
/// iteration (each step starts from the reset state) and drops each
/// iteration's output, so an owned result is never retained across
/// iterations.
#[test]
fn bench_measure_with_reset_resets_each_iteration_and_drops_output() {
    use std::cell::Cell;

    struct CountedDrop<'a>(&'a Cell<usize>);
    impl Drop for CountedDrop<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let resets = Cell::new(0usize);
    let drops = Cell::new(0usize);
    let mut state = 0usize;
    bench_common::measure_with_reset(
        5,
        &mut state,
        |state| {
            resets.set(resets.get() + 1);
            *state = 0;
        },
        |state| {
            *state += 1;
            CountedDrop(&drops)
        },
    );

    assert_eq!(resets.get(), 5, "the reset must run once per iteration");
    assert_eq!(drops.get(), 5, "each iteration's output must be dropped");
    assert_eq!(
        state, 1,
        "the reset must run before the last step, not after it"
    );
}

/// Criterion can call a benchmark's timing routine for warm-up and every
/// sample, but the roster behind it must be constructed only on the first
/// call and then retain its state for the later calls.
#[test]
fn bench_state_constructs_once_and_reuses_mutated_state() {
    use std::cell::Cell;

    let state = bench_common::BenchState::new();
    let constructions = Cell::new(0usize);

    let first = state.with(
        || {
            constructions.set(constructions.get() + 1);
            1usize
        },
        |value| {
            *value += 1;
            *value
        },
    );
    let second = state.with(
        || {
            constructions.set(constructions.get() + 1);
            100usize
        },
        |value| {
            *value += 1;
            *value
        },
    );

    assert_eq!(first, 2);
    assert_eq!(second, 3, "the second call must reuse the first state");
    assert_eq!(constructions.get(), 1, "construction must run only once");
}

/// The reset helper refuses a roster whose checkpoints do not line up with
/// its dwellings rather than restoring a partial roster.
#[test]
#[should_panic(expected = "step-0 checkpoints")]
fn bench_restore_checkpoints_rejects_length_mismatch() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-single", "toml");
    bench_common::synthetic_toml_case(&path, 86_400, bench_common::FAST_ARM.profile);
    let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the rl_step bench's dwelling must construct");
    let checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&dwelling));
    let mut empty: Vec<Dwelling> = Vec::new();
    bench_common::restore_checkpoints(&mut empty, &checkpoints);
}

/// A rejected checkpoint names the roster slot whose restore failed instead
/// of leaving the benchmark to time a partially restored roster.
#[test]
#[should_panic(expected = "dwelling 0 step-0 checkpoint restores")]
fn bench_restore_checkpoints_reports_the_failing_roster_slot() {
    let dir = tempdir().expect("bench temp dir");
    let path = bench_common::numbered_path(dir.path(), "hares-bench-rl-single", "toml");
    bench_common::synthetic_toml_case(&path, 86_400, bench_common::FAST_ARM.profile);
    let mut dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
        .expect("the rl_step bench's dwelling must construct");
    let mut checkpoints = bench_common::save_checkpoints(std::slice::from_ref(&dwelling));
    checkpoints[0].format_version += 1;
    bench_common::restore_checkpoints(std::slice::from_mut(&mut dwelling), &checkpoints);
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
