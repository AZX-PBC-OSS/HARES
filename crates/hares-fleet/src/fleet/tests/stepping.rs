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

// ---------------------------------------------------------------------------
// Batch stepping: `step_batch_into`, its per-home voltage vector and its
// output buffers.
// ---------------------------------------------------------------------------

/// The plug load every batch test scales: the home's largest controllable
/// electric draw, so a fraction the batch applies moves the meter visibly.
const SCALED_LOAD: &str = "MELs";

/// A second plug load whose own power channel proves multi-equipment rows
/// apply every signal, not only the first.
const SECOND_SCALED_LOAD: &str = "TV";

/// One equipment's one-column action plan.
fn single_column_plan(
    equipment: &str,
    signal_type: &str,
    field: &str,
    bounds: (f64, f64),
) -> ActionPlan {
    ActionPlan::compile(
        &[(equipment.to_string(), field.to_string())],
        &HashMap::from([(equipment.to_string(), signal_type.to_string())]),
        &[bounds],
    )
    .expect("the one-column plan compiles")
}

/// The scaled load's fraction column.
fn load_fraction_plan() -> ActionPlan {
    single_column_plan(SCALED_LOAD, "LoadFraction", "fraction", (0.0, 1.0))
}

/// Two plain sample homes on the shared inputs, built with `n_threads`
/// workers: the roster every batch-stepping test steps.
fn plain_homes(dir: &Path, n_threads: usize) -> SteppableFleet {
    write_fleet_inputs(dir);
    let homes = (0..2)
        .map(|index| roster_home(dir, fixture_hpxml_path(), index as i64 + 1, None))
        .collect();
    let (fleet, build_errors) =
        SteppableFleet::from_configs(homes, n_threads).expect("both sample homes build");
    assert!(
        build_errors.is_empty(),
        "both sample homes build: {build_errors:?}"
    );
    fleet
}

/// The meter's total electric power: the one field the power witnesses
/// read, so a row's first slot is the home's draw.
fn power_fields() -> Vec<String> {
    vec!["total_power_w".to_string()]
}

/// The fields the batch tests read: the meter, the zone temperature, the
/// heating setpoint and the second controlled load of the plain sample home.
fn batch_fields() -> Vec<String> {
    [
        "total_power_w",
        "zone_temp[Indoor]",
        "setpoint_heat[Indoor]",
        "equipment_power[TV]",
    ]
    .iter()
    .map(|field| (*field).to_string())
    .collect()
}

/// Asserts two rows carry the same values bit for bit, NaN to NaN.
fn assert_rows_bitwise_equal(actual: &[f64], expected: &[f64], label: &str) {
    assert_eq!(actual.len(), expected.len(), "{label}: row width");
    for (slot, (a, b)) in actual.iter().zip(expected).enumerate() {
        assert!(
            a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()),
            "{label}: slot {slot} differs: {a} vs {b}"
        );
    }
}

/// One home's total electric power through a compiled fleet layout.
fn total_power_w(fleet: &SteppableFleet, plan: &FleetObservationPlan, index: usize) -> f64 {
    let mut row = vec![f64::NAN; plan.batch().n_fields()];
    fleet.dwellings[index]
        .observe_into(&plan.batch().dwelling_plans()[index], &mut row)
        .expect("the home observes");
    row[0]
}

/// The batch path is the scalar path: two identical fleets, one stepped
/// through `step_batch_into` with a per-home voltage vector and one action
/// row matrix, the other through `set_grid_voltage` and `apply_control` per
/// home plus `step`, write bitwise-identical rows on every step and at every
/// thread count. The action plan names two equipment, so every compiled
/// signal must reach the batch home. The row reaches physics on both legs:
/// the home whose row zeroes the scaled load draws visibly less than its twin.
#[test]
fn step_batch_into_matches_scalar_stepping_bitwise_across_thread_counts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = batch_fields();
    let measured_steps = 6u64;

    for n_threads in [0usize, 1, 2, 8] {
        let mut batch_fleet = plain_homes(dir.path(), n_threads);
        let mut scalar_fleet = plain_homes(dir.path(), n_threads);
        let action_plan = ActionPlan::compile(
            &[
                (SCALED_LOAD.to_string(), "fraction".to_string()),
                (SECOND_SCALED_LOAD.to_string(), "fraction".to_string()),
            ],
            &HashMap::from([
                (SCALED_LOAD.to_string(), "LoadFraction".to_string()),
                (SECOND_SCALED_LOAD.to_string(), "LoadFraction".to_string()),
            ]),
            &[(0.0, 1.0), (0.0, 1.0)],
        )
        .expect("the two-equipment action plan compiles");
        let observation = batch_fleet
            .observation_plan(&fields)
            .expect("the batch layout compiles");
        let scalar_observation = scalar_fleet
            .observation_plan(&fields)
            .expect("the scalar layout compiles");
        let width = fields.len();
        let mut rows = vec![f64::NAN; batch_fleet.len() * width];
        let mut scratch = BatchStepScratch::default();
        let mut scalar_row = vec![f64::NAN; width];

        for step in 0..measured_steps {
            let step_offset = step as f64;
            let voltages = [1.02 - 0.01 * step_offset, 0.98 + 0.01 * step_offset];
            let fractions = [0.0, 0.25 + 0.05 * step_offset];
            let second_fractions = [0.0, 0.5];
            let actions = [
                fractions[0],
                second_fractions[0],
                fractions[1],
                second_fractions[1],
            ];

            for index in 0..scalar_fleet.len() {
                scalar_fleet
                    .set_grid_voltage(index, voltages[index])
                    .expect("the scalar voltage applies");
                scalar_fleet
                    .apply_control(
                        index,
                        SCALED_LOAD,
                        ControlSignal::LoadFraction {
                            fraction: fractions[index],
                        },
                    )
                    .expect("the scalar load control queues");
                scalar_fleet
                    .apply_control(
                        index,
                        SECOND_SCALED_LOAD,
                        ControlSignal::LoadFraction {
                            fraction: second_fractions[index],
                        },
                    )
                    .expect("the second scalar load control queues");
            }
            let scalar_results = scalar_fleet.step().expect("the scalar leg steps");
            assert!(
                scalar_results.iter().all(Result::is_ok),
                "step {step}: the scalar homes step: {scalar_results:?}"
            );

            batch_fleet
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    Some(&voltages),
                    Some((&action_plan, &actions)),
                    &mut scratch,
                )
                .expect("the batch leg steps");
            assert!(
                scratch.failures().is_empty(),
                "step {step}: no home failed: {:?}",
                scratch.failures()
            );

            for (index, dwelling_plan) in scalar_observation
                .batch()
                .dwelling_plans()
                .iter()
                .enumerate()
            {
                scalar_fleet.dwellings[index]
                    .observe_into(dwelling_plan, &mut scalar_row)
                    .expect("the scalar home observes");
                assert_rows_bitwise_equal(
                    &rows[index * width..(index + 1) * width],
                    &scalar_row,
                    &format!("n_threads={n_threads} step={step} home={index}"),
                );
            }

            let row_of = |index: usize| &rows[index * width..(index + 1) * width];
            assert!(
                row_of(0)[0].is_finite() && row_of(1)[0].is_finite(),
                "step {step}: both homes report their draw: {:?} {:?}",
                row_of(0),
                row_of(1)
            );
            assert!(
                row_of(0)[3] == 0.0 && row_of(1)[3] > 0.0,
                "step {step}: the second load signal reaches both batch homes: {:?} {:?}",
                row_of(0),
                row_of(1)
            );
        }

        // The last step zeroed home 0's scaled load and left home 1's above
        // a quarter of its draw: the row is wired through to physics, not
        // merely compared against a twin that ignored it.
        let zeroed = rows[0];
        let retained = rows[width];
        assert!(
            zeroed < retained * 0.9,
            "n_threads={n_threads}: the zeroed-load home draws less than its twin \
             ({zeroed} vs {retained})"
        );
        assert_eq!(batch_fleet.current_step(), measured_steps);
        assert_eq!(scalar_fleet.current_step(), measured_steps);
    }
}

/// One step fills every offered output, each from the same post-step state:
/// a meter plan, a diagnostic plan and a zero-field plan whose buffer is
/// empty, alongside an action plan with no columns, which names no control
/// and so queues nothing. The mixed roster's absent channels keep their
/// declared placeholders.
#[test]
fn step_batch_into_fills_several_outputs_and_accepts_empty_shapes() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = mixed_roster_fleet(dir.path());
    let meter_fields: Vec<String> = ["total_power_w", "equipment_power[Battery]", "battery_soc"]
        .iter()
        .map(|field| (*field).to_string())
        .collect();
    let diagnostic_fields = vec!["zone_temp[Indoor]".to_string()];
    let meter = fleet
        .observation_plan(&meter_fields)
        .expect("the meter layout resolves over the mixed roster");
    let diagnostic = fleet
        .observation_plan(&diagnostic_fields)
        .expect("the diagnostic layout resolves");
    let empty = fleet
        .observation_plan(&[])
        .expect("a zero-field layout compiles");
    let no_columns =
        ActionPlan::compile(&[], &HashMap::new(), &[]).expect("a zero-column action plan compiles");

    let mut meter_rows = vec![f64::NAN; fleet.len() * meter_fields.len()];
    let mut diagnostic_rows = vec![f64::NAN; fleet.len() * diagnostic_fields.len()];
    let mut empty_rows: Vec<f64> = Vec::new();
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
                BatchOutput {
                    plan: &empty,
                    out: &mut empty_rows,
                },
            ],
            None,
            Some((&no_columns, &[])),
            &mut scratch,
        )
        .expect("a step with no voltages and no action columns runs");

    assert!(
        scratch.failures().is_empty(),
        "no home failed: {:?}",
        scratch.failures()
    );
    assert!(empty_rows.is_empty(), "a zero-field output holds no slot");
    assert_eq!(fleet.current_step(), 1);

    assert_eq!(
        meter_rows[1], 0.0,
        "the plain home's absent battery power carries no flow"
    );
    assert!(
        meter_rows[2].is_nan(),
        "the plain home's absent battery SoC is unknown, got {}",
        meter_rows[2]
    );
    let battery_home = meter_fields.len();
    assert!(
        meter_rows[battery_home].is_finite() && meter_rows[battery_home] > 0.0,
        "the battery home reads its meter, got {}",
        meter_rows[battery_home]
    );
    assert!(
        meter_rows[battery_home + 1].is_finite(),
        "the battery home reads its battery power, got {}",
        meter_rows[battery_home + 1]
    );
    assert!(
        (0.0..=1.0).contains(&meter_rows[battery_home + 2]),
        "the battery home reports its SoC, got {}",
        meter_rows[battery_home + 2]
    );
    for (index, row) in diagnostic_rows
        .chunks_exact(diagnostic_fields.len())
        .enumerate()
    {
        assert!(
            row[0].is_finite(),
            "home {index} reports its zone temperature, got {}",
            row[0]
        );
    }
}

/// A per-home voltage vector reaches the homes: the sample home's ZIP loads
/// draw less at 0.95 pu than at 1.05 pu, and one home's vector entry never
/// lands on its neighbour.
#[test]
fn set_grid_voltages_applies_one_voltage_per_home() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = power_fields();
    let mut low = plain_homes(dir.path(), 0);
    let mut split = plain_homes(dir.path(), 0);
    for fleet in [&mut low, &mut split] {
        fleet.step().expect("the first step");
    }
    let low_plan = low.observation_plan(&fields).expect("the meter layout");
    let split_plan = split.observation_plan(&fields).expect("the meter layout");

    for _ in 0..2 {
        low.set_grid_voltages(&[0.95, 0.95])
            .expect("an in-band vector applies");
        split
            .set_grid_voltages(&[0.95, 1.05])
            .expect("an in-band vector applies");
        low.step().expect("the low-voltage home steps");
        split.step().expect("the split-voltage homes step");
    }

    let both_low = total_power_w(&low, &low_plan, 0);
    let low_home = total_power_w(&split, &split_plan, 0);
    let high_home = total_power_w(&split, &split_plan, 1);
    assert!(
        high_home > low_home,
        "the 1.05 pu home draws more than the 0.95 pu home ({high_home} vs {low_home})"
    );
    assert_eq!(
        both_low, low_home,
        "a home's draw depends on its own vector entry alone"
    );
}

/// A voltage vector that is the wrong length or names a value outside the
/// engine's override band is refused before any dwelling is mutated.
#[test]
fn set_grid_voltages_refuses_a_bad_vector_without_mutating_a_dwelling() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let before = checkpoints(&fleet);

    let err = fleet
        .set_grid_voltages(&[1.0])
        .expect_err("a short vector is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchVoltageLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    // The late invalid value is the second home's: the first home's valid
    // entry must not land.
    let err = fleet
        .set_grid_voltages(&[1.0, f64::NAN])
        .expect_err("a non-finite value is refused");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    let err = fleet
        .set_grid_voltages(&[1.0, 1.75])
        .expect_err("an out-of-band value is refused");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused vector leaves every dwelling as it was"
    );
    assert_eq!(fleet.current_step(), 1, "a refused vector steps nothing");
}

/// A step whose buffers, row lengths or plan identity do not fit the roster
/// is refused before anything changes: no dwelling, no step counter and no
/// output buffer moves.
#[test]
fn step_batch_into_refuses_bad_shapes_without_touching_anything() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let other = plain_homes(dir.path(), 0);
    let foreign = other.observation_plan(&fields).expect("the other layout");
    let action_plan = load_fraction_plan();
    let sentinel = 0.25;
    let mut rows = vec![sentinel; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);
    let step_before = fleet.current_step();

    let mut short = vec![sentinel; (fleet.len() - 1) * width];
    let err = fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &observation,
                    out: &mut short,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect_err("a short second output buffer is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchOutputLength {
                observation_index: 1,
                got,
                ..
            } if got == (fleet.len() - 1) * width
        ),
        "got: {err:?}"
    );
    assert!(short.iter().all(|&slot| slot == sentinel));
    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a late output refusal leaves the earlier valid output untouched"
    );

    let mut foreign_rows = vec![sentinel; fleet.len() * width];
    let err = fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &foreign,
                    out: &mut foreign_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect_err("another fleet's second output plan is refused");
    assert!(
        matches!(err, FleetError::PlanFleetMismatch { .. }),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == sentinel));
    assert!(foreign_rows.iter().all(|&slot| slot == sentinel));

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0]),
            None,
            &mut scratch,
        )
        .expect_err("a short voltage vector is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchVoltageLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&action_plan, &[1.0])),
            &mut scratch,
        )
        .expect_err("a short action matrix is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchActionLength {
                dwellings: 2,
                width: 1,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a refused step writes no output slot"
    );
    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused step mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        step_before,
        "a refused step counts none"
    );

    // Finished: the same refusal, with the buffers still untouched.
    while !fleet.is_finished() {
        fleet
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                None,
                None,
                &mut scratch,
            )
            .expect("the fleet steps to its end");
    }
    rows.fill(sentinel);
    let finished_before = checkpoints(&fleet);
    let finished_step = fleet.current_step();
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect_err("a step past the configured end is refused");
    assert!(
        matches!(err, FleetError::AlreadyFinished { .. }),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == sentinel));
    assert_eq!(
        checkpoints(&fleet),
        finished_before,
        "a finished-fleet refusal mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        finished_step,
        "a finished-fleet refusal advances no step"
    );
}

/// A step whose voltages or action rows carry a late fault is refused whole:
/// the valid entries before the faulty one never land on a dwelling, and no
/// output slot is written.
#[test]
fn step_batch_into_refuses_bad_values_without_touching_anything() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let action_plan = load_fraction_plan();
    let sentinel = 0.25;
    let mut rows = vec![sentinel; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);
    let step_before = fleet.current_step();

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0, 1.75]),
            None,
            &mut scratch,
        )
        .expect_err("the last home's voltage is outside the band");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[0.95, 1.05]),
            Some((&action_plan, &[1.0, f64::NAN])),
            &mut scratch,
        )
        .expect_err("the last home's action value is not finite");
    assert!(
        matches!(
            &err,
            FleetError::ActionRowRejected {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("not finite"), "{err}");

    let missing_equipment =
        single_column_plan("No Such Load", "LoadFraction", "fraction", (0.0, 1.0));
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&missing_equipment, &[1.0, 1.0])),
            &mut scratch,
        )
        .expect_err("a row naming an equipment the homes do not carry fails closed");
    assert!(
        matches!(
            &err,
            FleetError::ActionRowRejected {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("not found"), "{err}");

    // A row whose deadband bounds sit outside the target's thermostat band
    // is refused at Phase 1, naming the target and the band.
    let thermostat = thermostat_name(&fleet, 0);
    let narrow_band = fleet.dwellings[0]
        .band_range_of(&thermostat)
        .expect("the thermostat resolves")
        .expect("the thermostat holds a switching band");
    let deadband_plan = ActionPlan::compile(
        &[
            (thermostat.clone(), "heating_setpoint_c".to_string()),
            (thermostat.clone(), "deadband_c".to_string()),
        ],
        &HashMap::from([(thermostat, "ThermalSetpoint".to_string())]),
        &[(15.0, 25.0), (0.0, narrow_band.1)],
    )
    .expect("the deadband plan compiles");
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&deadband_plan, &[21.0, 1.0, 21.0, 1.0])),
            &mut scratch,
        )
        .expect_err("the deadband's bounds exceed the thermostat's band");
    assert!(
        err.to_string().contains("band range of its thermostat"),
        "{err}"
    );

    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a refused step writes no output slot"
    );
    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused step mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        step_before,
        "a refused step counts none"
    );
}

/// A fleet whose health policy counts clamped actions refuses a batch action
/// row, because the row's clamp count would land through a policy that can
/// end a run part-way through the batch. A step with no action row still
/// runs.
#[test]
fn step_batch_into_refuses_a_fleet_that_limits_clamped_actions() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    write_fleet_inputs(dir.path());
    let mut homes: Vec<DwellingConfig> = (0..2)
        .map(|index| roster_home(dir.path(), fixture_hpxml_path(), index as i64 + 1, None))
        .collect();
    homes[1]
        .settings
        .sim_config
        .health_policy
        .max_clamped_actions = Some(10);
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(homes, 1).expect("both homes build");
    assert!(build_errors.is_empty(), "{build_errors:?}");

    let fields = power_fields();
    let observation = fleet.observation_plan(&fields).expect("the meter layout");
    let action_plan = load_fraction_plan();
    let mut rows = vec![0.25; fleet.len() * observation.batch().n_fields()];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&action_plan, &[1.0, 1.0])),
            &mut scratch,
        )
        .expect_err("a clamping health policy refuses batch action rows");
    assert!(
        matches!(
            err,
            FleetError::BatchClampedActionLimit {
                index: 1,
                bldg_id: 2
            }
        ),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == 0.25));
    assert_eq!(checkpoints(&fleet), before, "the refusal mutates nothing");

    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("a step with no action row runs on the same fleet");
    assert!(scratch.failures().is_empty());
    assert!(rows.iter().all(|value| value.is_finite()));
}

/// A home whose step fails is isolated: its rows are NaN, never the previous
/// step's values, the failure names the home and no output, and its healthy
/// siblings observe normally.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_failing_step() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("the first step runs");

    fleet.dwellings[1].set_thermal_invariant_failure_for_test();
    let mut rows = vec![0.5; fleet.len() * width];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's step error is per-home");

    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert_eq!(failure.bldg_id, 2);
    assert!(!failure.skipped, "the step failed, it was not skipped");
    assert_eq!(failure.observation_index, None, "the step phase failed");
    assert!(
        failure.error.contains("invariant violation"),
        "the cause's own message travels: {}",
        failure.error
    );
    assert!(
        rows[width..2 * width].iter().all(|value| value.is_nan()),
        "the failed home's row is NaN, never the previous step's values: {:?}",
        &rows[width..2 * width]
    );
    assert!(
        rows[..width].iter().all(|value| value.is_finite()),
        "the healthy sibling observes normally: {:?}",
        &rows[..width]
    );
    assert_eq!(fleet.current_step(), 2, "the step itself committed");

    // A refused call reports no failure: the scratch's list describes the
    // call the caller just made, never the one before it.
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0]),
            None,
            &mut scratch,
        )
        .expect_err("a short voltage vector is refused");
    assert!(
        scratch.failures().is_empty(),
        "a refused step recorded no failure: {:?}",
        scratch.failures()
    );
}

/// A home whose step panics is isolated: its rows are NaN, the failure names
/// the panic, the home is marked permanently failed and every later step
/// reports it as skipped.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_panicking_step_and_skips_it_after() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    fleet.dwellings[1].set_test_panic();
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's panic is per-home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert!(!failure.skipped);
    assert_eq!(failure.observation_index, None);
    assert!(
        failure.error.contains("test-induced panic"),
        "{}",
        failure.error
    );
    assert!(rows[width..2 * width].iter().all(|value| value.is_nan()));
    assert!(rows[..width].iter().all(|value| value.is_finite()));
    assert!(fleet.dwellings[1].failed, "the panic ends the home's run");

    // Inputs still validate for the failed home, but neither its voltage nor
    // its action row applies. Its healthy sibling steps with its own inputs.
    let failed_before = checkpoints(&fleet);
    let action_plan = load_fraction_plan();
    let voltages = [0.95, 1.05];
    let fractions = [0.0, 0.0];
    let mut rows = vec![0.5; fleet.len() * width];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&voltages),
            Some((&action_plan, &fractions)),
            &mut scratch,
        )
        .expect("the next step runs for the healthy home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert!(failure.skipped, "the failed home is skipped, not resteped");
    assert_eq!(failure.observation_index, None);
    assert!(
        rows[width..2 * width].iter().all(|value| value.is_nan()),
        "a skipped home's row is NaN"
    );
    assert_eq!(
        checkpoints(&fleet)[1],
        failed_before[1],
        "a failed home's validated inputs never mutate its state"
    );
}

/// An actor that publishes one telemetry channel while its switch is on: a
/// plan compiled while it published meets a channel nothing publishes any
/// more when the switch is off, the observation read's documented
/// frozen-plan fault.
struct ToggledChannelActor {
    publishing: Arc<AtomicBool>,
    telemetry: Telemetry,
}

impl ToggledChannelActor {
    const NAME: &str = "batch_step_toggle";
    const COLUMN: &str = "value";
    const FILTER: &str = "batch_step_toggle.value";

    const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::full(
        Self::COLUMN,
        Unit::Dimensionless,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Last,
        Sampling::InstantAtEnd,
        "the toggled channel's value",
    )];

    fn new(publishing: Arc<AtomicBool>) -> Self {
        Self {
            publishing,
            telemetry: Telemetry::from_fields(Self::OUTPUT_VARIABLES),
        }
    }
}

impl Actor for ToggledChannelActor {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        self.publishing
            .load(Ordering::Relaxed)
            .then_some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}
}

/// A fleet of two plain homes, each publishing the toggled channel, and one
/// switch per home for its test to flip.
fn toggled_channel_fleet(dir: &Path) -> (SteppableFleet, Vec<Arc<AtomicBool>>) {
    let mut fleet = plain_homes(dir, 1);
    let mut switches = Vec::with_capacity(fleet.len());
    for dwelling in &mut fleet.dwellings {
        let publishing = Arc::new(AtomicBool::new(true));
        dwelling
            .add_actor(Box::new(ToggledChannelActor::new(Arc::clone(&publishing))))
            .expect("the toggled channel registers");
        switches.push(publishing);
    }
    (fleet, switches)
}

/// Turns every home's toggled channel on or off.
fn set_every_channel(switches: &[Arc<AtomicBool>], publishing_on: bool) {
    for switch in switches {
        switch.store(publishing_on, Ordering::Relaxed);
    }
}

/// An observation read that fails is isolated per output: the failing
/// output's rows are NaN, the healthy output's rows are the step's real
/// values, and every failure names the output index it belongs to.
#[test]
fn step_batch_into_fills_a_failed_observation_with_nan_and_names_the_output() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, switches) = toggled_channel_fleet(dir.path());
    let toggled = fleet
        .observation_plan(&[ToggledChannelActor::FILTER.to_string()])
        .expect("every home publishes the channel");
    let meter = fleet
        .observation_plan(&power_fields())
        .expect("the meter layout resolves");
    let mut toggled_rows = vec![f64::NAN; fleet.len()];
    let mut second_toggled_rows = vec![f64::NAN; fleet.len()];
    let mut meter_rows = vec![f64::NAN; fleet.len()];
    let mut scratch = BatchStepScratch::default();

    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut toggled_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut second_toggled_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("the publishing actor's channel reads");
    assert!(scratch.failures().is_empty(), "{:?}", scratch.failures());
    assert!(toggled_rows.iter().all(|value| value.is_finite()));
    assert!(second_toggled_rows.iter().all(|value| value.is_finite()));

    set_every_channel(&switches, false);
    toggled_rows.fill(0.5);
    second_toggled_rows.fill(0.5);
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut toggled_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut second_toggled_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("an observation failure is per-home");

    assert_eq!(
        scratch.failures().len(),
        fleet.len() * 2,
        "every home's toggled-channel reads failed: {:?}",
        scratch.failures()
    );
    for (index, failure) in scratch.failures().iter().enumerate() {
        assert_eq!(failure.dwelling_index, index / 2);
        assert_eq!(failure.observation_index, Some(1 + index % 2));
        assert!(!failure.skipped);
        assert!(
            failure.error.contains(ToggledChannelActor::FILTER),
            "the cause names the vanished channel: {}",
            failure.error
        );
    }
    assert!(
        toggled_rows.iter().all(|value| value.is_nan()),
        "the first failed output's rows are NaN, never stale: {toggled_rows:?}"
    );
    assert!(
        second_toggled_rows.iter().all(|value| value.is_nan()),
        "the second failed output's rows are NaN, never stale: {second_toggled_rows:?}"
    );
    assert!(
        meter_rows.iter().all(|value| value.is_finite()),
        "the healthy output still carries the step's values: {meter_rows:?}"
    );
}

/// An observation read that panics is isolated per home: the panicking
/// home's rows are NaN, it is marked permanently failed and every later step
/// reports it as skipped, while the healthy home keeps observing.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_panicking_observation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = power_fields();
    let observation = fleet
        .observation_plan(&fields)
        .expect("the meter layout resolves");
    let diagnostic = fleet
        .observation_plan(&["zone_temp[Indoor]".to_string()])
        .expect("the diagnostic layout resolves");
    let mut rows = vec![f64::NAN; fleet.len()];
    let mut diagnostic_rows = vec![f64::NAN; fleet.len()];
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("the first step runs");

    fleet.dwellings[1].set_test_observe_panic();
    let mut rows = vec![0.5; fleet.len()];
    diagnostic_rows.fill(0.5);
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's observation panic is per-home");

    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert_eq!(failure.bldg_id, 2);
    assert_eq!(
        failure.observation_index,
        Some(0),
        "the failure names the output whose read panicked"
    );
    assert!(!failure.skipped);
    assert!(
        failure
            .error
            .contains("test-induced panic in Dwelling::observe_into()"),
        "the panic payload travels: {}",
        failure.error
    );
    assert!(
        rows[1].is_nan(),
        "the panicked home's row is NaN, never stale, got {}",
        rows[1]
    );
    assert!(
        rows[0].is_finite(),
        "the healthy home observed, got {}",
        rows[0]
    );
    assert!(
        diagnostic_rows[1].is_nan(),
        "the panic marks every later output of the failed home NaN, got {}",
        diagnostic_rows[1]
    );
    assert!(
        diagnostic_rows[0].is_finite(),
        "the healthy home's later output still observes, got {}",
        diagnostic_rows[0]
    );
    assert!(fleet.dwellings[1].failed, "the panic ends the home's run");
    assert!(!fleet.dwellings[0].failed);

    // The failed home is skipped on every later step, its row still NaN.
    let mut rows = vec![0.5; fleet.len()];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("the next step runs for the healthy home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    assert!(scratch.failures()[0].skipped);
    assert_eq!(scratch.failures()[0].observation_index, None);
    assert!(rows[1].is_nan());
    assert!(rows[0].is_finite());
}

/// `step_batch_into`'s own machinery allocates nothing per home once its
/// buffers are warm: a fleet stepped through the batch path costs exactly what
/// the same fleet costs through `step_into` alone, at the same step indices,
/// so neither the atomic pre-checks, the per-home application nor the
/// observation pass adds an allocation.
///
/// With no fleet step pool, an outer one-worker Rayon pool runs every parallel
/// pass on the worker whose per-thread allocation count the windows read. The
/// plain leg's window is asserted non-zero, which proves the measurement sees
/// the step path's own allocations rather than nothing.
#[test]
fn step_batch_into_adds_no_allocation_beyond_the_step_itself() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = batch_fields();
    let width = fields.len();
    let measured_steps = 4;

    let mut plain = plain_homes(dir.path(), 0);
    let mut batched = plain_homes(dir.path(), 0);
    let observation = batched.observation_plan(&fields).expect("the layout");
    let action_plan = load_fraction_plan();
    let voltages = [1.0, 1.0];
    let fractions = [0.0, 1.0];
    let mut rows = vec![f64::NAN; batched.len() * width];
    let mut scratch = BatchStepScratch::default();
    let mut results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();

    let measurement_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("the one-worker measurement pool builds");
    measurement_pool.install(|| {
        // The first step pays every first-ever allocation on both legs, and a
        // caller offering a fresh voltage vector pays each home's first override
        // record once, before the measured window.
        plain.step_into(&mut results).expect("the plain first step");
        batched
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                Some(&voltages),
                Some((&action_plan, &fractions)),
                &mut scratch,
            )
            .expect("the batch first step");
        plain
            .set_grid_voltages(&voltages)
            .expect("the plain voltages apply");
        batched
            .set_grid_voltages(&voltages)
            .expect("the batch voltages apply");

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the fleet test binary installs the counting allocator");
        for _ in 0..measured_steps {
            plain.step_into(&mut results).expect("the plain steps run");
        }
        let after_plain = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            batched
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    Some(&voltages),
                    Some((&action_plan, &fractions)),
                    &mut scratch,
                )
                .expect("the batch steps run");
        }
        let after_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        let plain_allocations = after_plain - before;
        let batch_allocations = after_batch - after_plain;
        assert!(
            plain_allocations > 0,
            "the plain leg's window must see the step path's own allocations, otherwise this \
             witness measures nothing"
        );
        assert_eq!(
            batch_allocations, plain_allocations,
            "the batch path allocated {batch_allocations} times over {measured_steps} steps against \
             the plain step path's {plain_allocations}: the pre-checks, the per-home application and \
             the observation pass must add nothing per home"
        );

        // `set_grid_voltages` itself allocates nothing once each home has
        // recorded its first external-input override.
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            batched
                .set_grid_voltages(&voltages)
                .expect("the voltages apply");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "a per-home voltage vector allocates nothing once warm"
        );
    });
}
