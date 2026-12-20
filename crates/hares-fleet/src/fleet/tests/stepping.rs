use super::*;

#[test]
fn steppable_fleet_steps_and_finishes() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);
    assert!(!fleet.is_finished());
    assert_eq!(fleet.current_step(), 0);
    assert!(fleet.total_steps() > 0);
    assert!(fleet.time_res_s() > 0.0);

    let first_step = fleet.step().expect("steps run");
    assert_eq!(first_step.len(), 3);
    assert!(first_step.iter().all(|result| result.is_ok()));
    for result in first_step {
        let step = result.expect("step succeeds");
        assert!(step.timestamp.and_utc().timestamp() > 0);
    }
    assert_eq!(fleet.current_step(), 1);
    assert!(!fleet.is_finished());

    while !fleet.is_finished() {
        let step = fleet.step().expect("steps run to the end");
        assert_eq!(step.len(), 3);
        assert!(step.iter().all(|result| result.is_ok()));
    }

    assert!(fleet.is_finished());
    assert_eq!(fleet.current_step(), fleet.total_steps());
}

/// Stepping a finished fleet is one fleet-level error naming the
/// finished step count, not one failure per home: the fleet did not
/// fail, it finished.
#[test]
fn step_after_finish_is_already_finished_error() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());

    while !fleet.is_finished() {
        let step = fleet.step().expect("steps run to the end");
        assert!(step.iter().all(|result| result.is_ok()));
    }

    let total_steps = fleet.total_steps();
    let err = fleet
        .step()
        .expect_err("a step past the end is the fleet's error");
    assert!(
        matches!(err, FleetError::AlreadyFinished { total_steps: finished } if finished == total_steps),
        "got: {err:?}"
    );
}

/// Verifies that the fleet's per-dwelling step handoff allocates no
/// zone-temperature vector after the first step when stepping through
/// caller-owned reused `StepResult` buffers (`step_into`), whereas the
/// by-value `step()` handoff allocates one fresh `StepResult`
/// zone-temperature vector per dwelling-step.
///
/// The site accumulator (`FLEET_STEP_HANDOFF_SITE`) brackets exactly
/// the step call inside the per-dwelling closure, so the counts
/// attribute to the handoff alone; the counting allocator is
/// per-thread and the loop's closures may run on any worker, so the
/// brackets feed one shared accumulator.
///
/// The step's own allocations (every phase but the result's fill)
/// are identical between the two legs: two fleets built from
/// identical configs, stepped through the same step indices in the
/// same sitting, the only difference between the legs being the
/// result buffer the step writes into. The assertion is therefore
/// exact: the by-value leg's site total exceeds the reused leg's by
/// one zone-temperature vector per dwelling-step, and the reused
/// leg's own per-step delta is flat across its steps.
#[test]
fn fleet_step_handoff_zone_temperature_allocation_free_after_first_step() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dwellings_per_fleet = 2;
    let measured_steps = 4u64;
    let dir = tempdir().expect("temp dir");

    // One thread so the two legs' work runs the same closures on the
    // same worker; the site's brackets are self-consistent on any
    // thread either way.
    std::fs::create_dir_all(dir.path().join("by-value")).expect("the by-value config dir");
    std::fs::create_dir_all(dir.path().join("reused")).expect("the reused config dir");
    let by_value_configs = build_valid_configs(&dir.path().join("by-value"), dwellings_per_fleet);
    let reused_configs = build_valid_configs(&dir.path().join("reused"), dwellings_per_fleet);
    let (mut by_value_fleet, build_errors) =
        SteppableFleet::from_configs(by_value_configs, 1).expect("build the by-value fleet");
    let (mut reused_fleet, reused_build_errors) =
        SteppableFleet::from_configs(reused_configs, 1).expect("build the reused fleet");
    assert!(build_errors.is_empty());
    assert!(reused_build_errors.is_empty());

    // The reused leg's persistent results: the shape the Python fleet
    // binding steps in.
    let mut reused_results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();

    // The first step pays every first-ever allocation (the reused
    // buffers' first fill included); the measured window follows it.
    by_value_fleet.step().expect("the by-value first step");
    reused_fleet
        .step_into(&mut reused_results)
        .expect("the reused first step");

    // Leg 1: the by-value form, a fresh result per dwelling-step.
    reset_fleet_step_handoff_site();
    for _ in 0..measured_steps {
        by_value_fleet.step().expect("the by-value steps run");
    }
    let by_value_site = fleet_step_handoff_site();

    // Leg 2: the reused form, the same step indices over an identical
    // fleet, the same site bracket.
    reset_fleet_step_handoff_site();
    for _ in 0..measured_steps {
        reused_fleet
            .step_into(&mut reused_results)
            .expect("the reused steps run");
    }
    let reused_site = fleet_step_handoff_site();

    let dwelling_steps = measured_steps * dwellings_per_fleet as u64;
    assert_eq!(
        by_value_site,
        reused_site + dwelling_steps,
        "the by-value handoff allocated {} times beyond the reused form's {} \
         over {dwelling_steps} dwelling-steps (expected exactly one \
         zone-temperature vector, {dwelling_steps}, per dwelling-step): \
         the loop must step through the reused result",
        by_value_site.saturating_sub(reused_site),
        reused_site,
    );

    // The reused form's per-step delta is flat: the legs' step
    // indices line up, so the reused leg's window carries no
    // first-fill or growth of its own beyond the step's own
    // allocations.
    reset_fleet_step_handoff_site();
    reused_fleet
        .step_into(&mut reused_results)
        .expect("the reused flatness step");
    let one_step = fleet_step_handoff_site();
    reset_fleet_step_handoff_site();
    reused_fleet
        .step_into(&mut reused_results)
        .expect("the reused flatness step");
    let next_step = fleet_step_handoff_site();
    assert_eq!(
        one_step, next_step,
        "the reused form's handoff site moved between steps ({one_step} then \
         {next_step}): the step result's buffer must be reused, not grown",
    );
}

/// Lockstep equivalence: two identical fleets, one stepped through
/// the by-value `step()` form and one through reused `StepResult`
/// buffers (`step_into`), step side by side with every per-dwelling
/// `StepResult` content-identical on every step.
#[test]
fn fleet_reused_results_match_the_by_value_form_step_for_step() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut by_value_fleet, by_value_build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 2)
            .expect("build the by-value fleet");
    let (mut reused_fleet, reused_build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 2)
            .expect("build the reused fleet");
    assert!(by_value_build_errors.is_empty());
    assert!(reused_build_errors.is_empty());

    let mut reused_results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();
    while !by_value_fleet.is_finished() {
        let by_value = by_value_fleet.step().expect("the by-value steps run");
        reused_fleet
            .step_into(&mut reused_results)
            .expect("the reused steps run");
        assert_eq!(
            by_value.len(),
            reused_results.len(),
            "the two forms return one result per dwelling"
        );
        for (index, (by_value_entry, reused_entry)) in
            by_value.iter().zip(reused_results.iter()).enumerate()
        {
            assert_eq!(
                by_value_entry, reused_entry,
                "dwelling {index}: the reused form's step result must be \
                 content-identical to the by-value form's"
            );
        }
    }
}

/// The reuse cannot carry a stale result across a mid-episode
/// mutation. The mutations the fleet stepping path can hit
/// mid-episode are a grid-voltage override (the electrical
/// solution's input changes under the dwelling) and a dwelling's
/// panic failure (the dwelling leaves the stepping path); the
/// fleet's roster itself is fixed at construction, and restore replaces
/// dwelling state without changing that roster. The proof is the by-value form
/// itself: two identical fleets step the same episode side by side,
/// the mutations applied to both at the same steps, and every slot
/// of the reused form must stay content-identical to the by-value
/// form's fresh result every step, the failed dwelling's slot
/// carrying the panic and then the skip instead of any old content.
#[test]
fn fleet_reused_results_carry_nothing_across_a_mid_episode_mutation() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut by_value_fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 1)
            .expect("build the by-value fleet");
    let (mut reused_fleet, reused_build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 1)
            .expect("build the reused fleet");
    assert!(build_errors.is_empty());
    assert!(reused_build_errors.is_empty());

    let mut reused_results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();
    let mut step_index = 0u64;
    while !by_value_fleet.is_finished() {
        // The mutations, applied to both fleets at the same steps:
        // the grid-voltage override after the first step; a
        // dwelling's panic failure after the third (debug builds
        // only, the hook the panic tests use).
        step_index += 1;
        if step_index == 2 {
            by_value_fleet
                .set_grid_voltage_all(1.5)
                .expect("the by-value override applies");
            reused_fleet
                .set_grid_voltage_all(1.5)
                .expect("the reused override applies");
        }
        #[cfg(debug_assertions)]
        if step_index == 4 {
            by_value_fleet.dwellings[0].set_test_panic();
            reused_fleet.dwellings[0].set_test_panic();
        }

        let by_value = by_value_fleet.step().expect("the by-value steps run");
        reused_fleet
            .step_into(&mut reused_results)
            .expect("the reused steps run");
        assert_eq!(
            by_value.len(),
            reused_results.len(),
            "the two forms return one result per dwelling"
        );
        for (index, (by_value_entry, reused_entry)) in
            by_value.iter().zip(reused_results.iter()).enumerate()
        {
            assert_eq!(
                by_value_entry, reused_entry,
                "dwelling {index}, step {step_index}: the reused form's \
                 slot must stay content-identical to the by-value \
                 form's fresh result across the episode's mutations"
            );
        }
    }

    // The failed dwelling's slot carries the panic and then the
    // skip: never a stale step result.
    #[cfg(debug_assertions)]
    {
        assert!(
            matches!(&reused_results[0], Err(SimError::Panic { .. }))
                || matches!(&reused_results[0], Err(SimError::Skipped { .. })),
            "the failed dwelling's slot must carry the error states, got {:?}",
            reused_results[0]
        );
    }
}

/// The per-home accessors reject a missing home with
/// `NoSuchHome` naming the index and the length, instead of logging
/// and returning or reporting `None`.
#[test]
fn steppable_fleet_accessors_reject_a_missing_home() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    let len = fleet.len();

    let telemetry_err = fleet
        .telemetry(len)
        .expect_err("telemetry past the end is an error");
    assert!(
        matches!(telemetry_err, FleetError::NoSuchHome { index, len: l } if index == len && l == len),
        "got: {telemetry_err:?}"
    );

    let voltage_err = fleet
        .set_grid_voltage(len, 1.0)
        .expect_err("set_grid_voltage past the end is an error");
    assert!(
        matches!(voltage_err, FleetError::NoSuchHome { index, len: l } if index == len && l == len),
        "got: {voltage_err:?}"
    );

    let control_err = fleet
        .apply_control(len, "grid", ControlSignal::thermal_release())
        .expect_err("apply_control past the end is an error");
    assert!(
        matches!(control_err, FleetError::NoSuchHome { index, len: l } if index == len && l == len),
        "got: {control_err:?}"
    );
}

#[test]
fn steppable_fleet_from_configs_returns_partial_success() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let mut configs = build_valid_configs(dir.path(), 2);
    let mut bad = build_missing_configs(1);
    bad[0].settings.bldg_id = 999;
    configs.extend(bad);

    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, 0).expect("partial success should build");
    assert_eq!(fleet.len(), 2);
    assert_eq!(build_errors.len(), 1);
    assert_eq!(build_errors[0].bldg_id, 999);
    assert!(!build_errors[0].message.is_empty());

    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result.is_ok()));
}

#[test]
fn steppable_fleet_empty_configs_returns_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let result = SteppableFleet::from_configs(vec![], 0);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("at least one dwelling config")
    );
}

#[test]
fn steppable_fleet_all_configs_fail_returns_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let bad_configs = build_missing_configs(3);
    let result = SteppableFleet::from_configs(bad_configs, 0);
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("all dwellings failed"));
    assert!(err_msg.contains("3 failure"));
}

#[test]
fn steppable_fleet_skips_failed_dwelling() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);

    // Mark dwelling 1 as permanently failed (simulating post-panic state).
    fleet.dwellings[1].failed = true;

    // Step: dwellings 0 and 2 should succeed, dwelling 1 should be skipped.
    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 3);

    assert!(results[0].is_ok(), "dwelling 0 should succeed");
    assert!(results[2].is_ok(), "dwelling 2 should succeed");

    match &results[1] {
        Err(SimError::Skipped { bldg_id, message }) => {
            assert_eq!(*bldg_id, 2, "skipped dwelling should have bldg_id 2");
            assert!(
                message.contains("prior panic"),
                "skip message should mention prior panic"
            );
        }
        other => panic!("expected Skipped error for dwelling 1, got {:?}", other),
    };

    // Telemetry must reflect the failed flag.
    let tel = fleet.telemetry(1).expect("telemetry for dwelling 1");
    assert!(
        tel.dwelling_failed,
        "telemetry should mark dwelling 1 as failed"
    );

    // Subsequent step also skips the same dwelling.
    let results2 = fleet.step().expect("steps run");
    assert!(
        matches!(results2[1], Err(SimError::Skipped { .. })),
        "dwelling 1 should stay skipped on every subsequent step"
    );
}

#[test]
fn steppable_fleet_ipc_isolation_after_failure() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    // Integration test: verify that a failed dwelling does not prevent
    // other dwellings from producing valid results over a full simulation.
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);

    // Mark dwelling 1 as failed at the first step.
    fleet.dwellings[1].failed = true;

    let mut ok_steps = [0usize; 3];
    let mut skipped_steps = [0usize; 3];

    while !fleet.is_finished() {
        let results = fleet.step().expect("steps run");
        assert_eq!(results.len(), 3);

        for (i, result) in results.iter().enumerate() {
            match result {
                Ok(_) => ok_steps[i] += 1,
                Err(SimError::Skipped { .. }) => skipped_steps[i] += 1,
                other => panic!(
                    "unexpected result for dwelling {i}: expected Ok or Skipped, got {:?}",
                    other
                ),
            }
        }
    }

    // Dwelling 0 and 2 produced results every step.
    assert!(ok_steps[0] > 0, "dwelling 0 should have successful steps");
    assert!(ok_steps[2] > 0, "dwelling 2 should have successful steps");
    assert_eq!(
        ok_steps[0], ok_steps[2],
        "both non-failed dwellings stepped the same number of times"
    );

    // Dwelling 1 was skipped on every step, never succeeded.
    assert_eq!(ok_steps[1], 0, "dwelling 1 should never produce an Ok step");
    assert!(
        skipped_steps[1] > 0,
        "dwelling 1 should be skipped every step"
    );

    // Telemetry reflects the failure.
    let tel = fleet.telemetry(1).expect("telemetry for dwelling 1");
    assert!(tel.dwelling_failed);

    // Non-failed dwellings are not flagged.
    assert!(!fleet.telemetry(0).unwrap().dwelling_failed);
    assert!(!fleet.telemetry(2).unwrap().dwelling_failed);
}

#[test]
fn construction_panic_is_not_a_runtime_failure() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    // Regression test: a dwelling that fails during from_config is
    // never added to the fleet, so it cannot be marked as a runtime
    // failure.  The AssertUnwindSafe wrapping at from_configs line 343
    // is sound because construction failure (whether error or panic)
    // prevents fleet inclusion.
    let mut configs = build_valid_configs(dir.path(), 2);
    let mut bad = build_missing_configs(1);
    bad[0].settings.bldg_id = 999;
    configs.extend(bad);

    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, 0).expect("partial success should build");
    assert_eq!(fleet.len(), 2);
    assert_eq!(build_errors.len(), 1);
    assert_eq!(build_errors[0].bldg_id, 999);

    // The two successfully-constructed dwellings are not marked failed.
    for i in 0..fleet.len() {
        assert!(
            !fleet.dwellings[i].failed,
            "dwelling {i} should not be marked failed at construction"
        );
    }

    // The failed construction never produced a dwelling, so there is
    // no runtime state to be corrupted.  The fleet has only the 2
    // valid dwellings, and both step normally.
    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 2);
    assert!(
        results.iter().all(|r| r.is_ok()),
        "valid dwellings should step without error"
    );
}

#[cfg(debug_assertions)]
#[test]
fn dwelling_panic_during_step_is_caught_and_marks_dwelling_failed() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    // End-to-end test of the panic→failed→skipped path in
    // step_dwellings_parallel.  A dwelling configured to panic during
    // step() must:
    //   (a) produce Err(SimError::Panic) from the panicking step
    //   (b) produce Err(SimError::Skipped) on every subsequent step
    //   (c) leave other dwellings unaffected
    // The invariant check in SteppableFleet::step() must NOT misfire
    // when the dwelling becomes failed during this step.
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);

    // Configure dwelling 1 to panic on its next step() call.
    // set_test_panic is #[cfg(debug_assertions)] gated — available in
    // test builds.
    fleet.dwellings[1].set_test_panic();

    // First step: dwelling 1 panics, the panic is caught by
    // step_dwellings_parallel, failed is set to true.
    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 3);

    // (a) Panicking dwelling returns Panic.
    match &results[1] {
        Err(SimError::Panic { bldg_id, message }) => {
            assert_eq!(*bldg_id, 2, "panicked dwelling should have bldg_id 2");
            assert!(
                message.contains("test-induced panic"),
                "panic message should contain 'test-induced panic', got: {message}"
            );
        }
        other => panic!("expected Panic error for dwelling 1, got {:?}", other),
    }

    // (c) Other dwellings continue normally.
    assert!(results[0].is_ok(), "dwelling 0 should succeed");
    assert!(results[2].is_ok(), "dwelling 2 should succeed");

    // The failed flag must be set on the panicked dwelling only.
    assert!(
        fleet.dwellings[1].failed,
        "dwelling 1 should be marked failed after panic"
    );
    assert!(!fleet.dwellings[0].failed);
    assert!(!fleet.dwellings[2].failed);

    // (b) Second step: dwelling 1 is now failed → Skipped.
    let results2 = fleet.step().expect("steps run");
    assert_eq!(results2.len(), 3);

    match &results2[1] {
        Err(SimError::Skipped { bldg_id, message }) => {
            assert_eq!(*bldg_id, 2);
            assert!(message.contains("prior panic"));
        }
        other => panic!("expected Skipped error for dwelling 1, got {:?}", other),
    }

    assert!(results2[0].is_ok(), "dwelling 0 should succeed on step 2");
    assert!(results2[2].is_ok(), "dwelling 2 should succeed on step 2");

    // Telemetry reflects the failed state.
    let tel = fleet.telemetry(1).expect("telemetry for dwelling 1");
    assert!(tel.dwelling_failed);

    assert!(!fleet.telemetry(0).unwrap().dwelling_failed);
    assert!(!fleet.telemetry(2).unwrap().dwelling_failed);
}

#[cfg(debug_assertions)]
#[test]
fn assert_panic_from_dwelling_step_includes_file_and_line() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    // Verifies the end-to-end chain when equipment/dwelling code panics
    // via assert! (as opposed to panic!()). The hook must capture
    // PanicHookInfo::location() from the assert's expansion site
    // (the dwelling source file), not from the catch_unwind call site
    // in fleet code.
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);

    fleet.dwellings[1].set_test_assert_panic();

    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 3);

    match &results[1] {
        Err(SimError::Panic { bldg_id, message }) => {
            assert_eq!(*bldg_id, 2);
            assert!(
                message.contains("test-induced assert failure"),
                "expected assert failure text in message: {message}"
            );
            assert!(
                message.contains(" — "),
                "expected location separator in message: {message}"
            );
            // The location should point to the dwelling source file,
            // not steppable.rs (the catch_unwind site).
            assert!(
                message.contains("mod.rs") || message.contains("dwelling"),
                "expected dwelling source file in message: {message}"
            );
        }
        other => panic!(
            "expected Panic error for assert-panicking dwelling, got {:?}",
            other
        ),
    }

    assert!(results[0].is_ok());
    assert!(results[2].is_ok());
}

// --- unit: double-panic prevention ---

#[cfg(debug_assertions)]
#[test]
fn single_panic_does_not_abort_fleet_and_other_dwellings_intact() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    // Integration test: verify that when one dwelling panics in a
    // steppable fleet, the process does not abort and the other
    // dwellings produce valid results for every remaining step.
    // This validates that the outer catch_unwind in step_dwellings_parallel
    // correctly isolates per-dwelling panics at fleet scale.
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 3), 2)
            .expect("build steppable fleet");
    assert!(build_errors.is_empty());
    assert_eq!(fleet.len(), 3);

    // Trigger panic in dwelling 1 on step 0.
    fleet.dwellings[1].set_test_panic();

    // Step 0: dwelling 1 panics, the fleet survives.
    let results = fleet.step().expect("steps run");
    assert_eq!(results.len(), 3);

    // Dwelling 1 returns a Panic error.
    match &results[1] {
        Err(SimError::Panic { bldg_id, message }) => {
            assert_eq!(*bldg_id, 2);
            assert!(
                message.contains("test-induced panic"),
                "expected 'test-induced panic' in message, got: {message}"
            );
        }
        other => panic!("expected Panic for dwelling 1, got {:?}", other),
    }

    // Other dwellings continue normally.
    assert!(results[0].is_ok(), "dwelling 0 should succeed");
    assert!(results[2].is_ok(), "dwelling 2 should succeed");

    // Dwelling 1 is marked failed.
    assert!(
        fleet.dwellings[1].failed,
        "dwelling 1 should be marked failed"
    );

    // Remaining steps: dwelling 1 is skipped, others complete normally.
    // Fleet simulation must run to completion without aborting.
    while !fleet.is_finished() {
        let step_results = fleet.step().expect("steps run");
        assert_eq!(step_results.len(), 3);
        assert!(step_results[0].is_ok());
        assert!(matches!(step_results[1], Err(SimError::Skipped { .. })));
        assert!(step_results[2].is_ok());
    }

    // Verify fleet finished normally (did not abort).
    assert!(fleet.is_finished());
}

#[test]
fn double_panic_guard_fallback_constructs_valid_sim_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // Unit test: verify the double-panic guard pattern used in
    // simulate_parallel and step_dwellings_parallel. When the post-
    // catch_unwind error handler itself panics, the nested catch_unwind
    // absorbs it and returns a SimError::Panic with the static fallback
    // message, preventing process abort.
    let bldg_id: i64 = 42;
    let fallback_message = "panic handling failed (double-panic prevented)";

    // Outer catch_unwind: simulates the fleet-level panic isolation.
    let outer = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let sim_payload = std::panic::catch_unwind(AssertUnwindSafe(|| panic!("test panic")));

        // Inner catch_unwind: guards the error-handling block
        // (SimError::Panic construction + panic_payload_to_string).
        let handler_result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _payload = sim_payload.unwrap_err();
            // Intentionally panic to simulate allocator failure during
            // error handling.
            panic!("error handler panic");
        }));

        match handler_result {
            Ok(_) => unreachable!(),
            Err(_) => {
                record_double_panic_prevented();
                Err::<(), SimError>(SimError::Panic {
                    bldg_id,
                    message: fallback_message.into(),
                })
            }
        }
    }));

    assert!(
        outer.is_ok(),
        "outer catch_unwind should succeed — no process abort"
    );
    match outer.unwrap() {
        Err(SimError::Panic {
            bldg_id: id,
            message,
        }) => {
            assert_eq!(id, 42);
            assert_eq!(message, fallback_message);
        }
        other => panic!("expected SimError::Panic with fallback, got {:?}", other),
    }
}

/// A broadcast active DR signal reaching a not-addressable HVAC unit is
/// structured expected non-delivery, not a degradation: the home finishes with
/// clean health, no warnings, and classifies as `HomeStatus::Ok`.
#[test]
fn broadcast_dr_to_not_addressable_hvac_keeps_a_fleet_home_ok() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 1), 1)
            .expect("the fleet builds");
    assert!(build_errors.is_empty(), "{build_errors:?}");

    let dwelling = &mut fleet.dwellings[0];
    let (unit_name, end_use) = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.hvac_controller().is_some())
        .map(|eq| {
            (
                eq.descriptor().name.clone(),
                eq.descriptor().end_use.clone(),
            )
        })
        .expect("the sample home carries a thermostat-owning HVAC unit");
    assert!(
        dwelling
            .update_hvac_controller(
                &unit_name,
                hares_types::HvacControllerUpdate {
                    smart_thermostat: Some(false),
                    ..Default::default()
                },
            )
            .expect("the controller downgrade applies")
    );
    dwelling.queue_end_use_control(
        end_use,
        ControlSignal::DemandResponse {
            level: hares_types::DRLevel::High,
            duration_s: Some(300.0),
        },
    );

    while !fleet.is_finished() {
        let results = fleet.step().expect("the fleet steps");
        assert!(
            results.iter().all(std::result::Result::is_ok),
            "every stepped home succeeds: {results:?}"
        );
    }
    let run = fleet.dwellings[0]
        .finish()
        .expect("the completed home finishes");
    let status = home_status(&Ok(std::sync::Arc::unwrap_or_clone(run)));
    assert_eq!(
        status,
        HomeStatus::Ok,
        "the skipped broadcast leaves the home warning-free and healthy"
    );
}
