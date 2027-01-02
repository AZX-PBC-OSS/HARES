//! Behavioral tests for budgeted streaming `Fleet::simulate_with_options`,
//! the streaming chunk clamp, and `FleetResult::memory_usage`.

use super::*;
use crate::fold::Coverage;
use crate::memory::{
    DEFAULT_PER_DWELLING_CHARGE_BYTES, MemoryBudget, MemoryComponent, SharedInputAccounting,
};
use crate::{FleetSimulateOptions, HomeResult};

fn charge(max_bytes: u64, per_dwelling_bytes: u64) -> MemoryBudget {
    MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(max_bytes).expect("nonzero max"),
        std::num::NonZeroU64::new(per_dwelling_bytes).expect("nonzero charge"),
    )
}

fn assert_results_equal(left: &FleetResult, right: &FleetResult) {
    assert_batches_bitwise_equal(&left.aggregate, &right.aggregate, "aggregate");
    assert_batches_bitwise_equal(
        &left.covered_weight,
        &right.covered_weight,
        "covered_weight",
    );
    assert_eq!(left.homes.len(), right.homes.len(), "home count");
    for (a, b) in left.homes.iter().zip(&right.homes) {
        assert_eq!(a.bldg_id, b.bldg_id);
        assert_eq!(a.weight.to_bits(), b.weight.to_bits());
        assert_eq!(a.status, b.status);
        assert_eq!(a.reason, b.reason);
        assert_eq!(a.steps, b.steps);
        assert_eq!(a.periods_folded, b.periods_folded);
    }
    let cov = |c: &Coverage| {
        [
            c.weight_total.to_bits(),
            c.weight_ok.to_bits(),
            c.weight_degraded.to_bits(),
            c.weight_failed.to_bits(),
        ]
    };
    assert_eq!(cov(&left.coverage), cov(&right.coverage));
    assert_eq!(left.n_succeeded, right.n_succeeded);
}

fn first_fitting_budget(run: impl Fn(u64) -> crate::fleet::Result<FleetResult>) -> u64 {
    let mut low = 0;
    let mut high = 1;
    while run(high).is_err() {
        low = high;
        high = high.saturating_mul(2);
        assert!(high < 1_000_000_000, "a generous budget must fit");
    }
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if run(middle).is_ok() {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

#[test]
fn simulate_options_default_to_no_threads_chunk_64_and_no_budget() {
    let options = FleetSimulateOptions::new();
    assert_eq!(options.n_threads, 0);
    assert_eq!(options.chunk_size.get(), 64);
    assert!(options.memory_budget.is_none());
    let options = options
        .with_threads(3)
        .with_chunk_size(NonZeroUsize::new(7).expect("7"))
        .with_memory_budget(charge(10_000, 1_000));
    assert_eq!(options.n_threads, 3);
    assert_eq!(options.chunk_size.get(), 7);
    assert_eq!(
        options.memory_budget.map(|budget| budget.max_bytes()),
        Some(10_000)
    );
}

#[test]
fn fleet_result_memory_usage_zeroes_transients_and_reports_actual_result_bytes() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet construction");
    let report = short_report();
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("unbudgeted fleet runs");
    let usage = result.memory_usage();

    assert_eq!(usage.homes, 2);
    assert_eq!(usage.live_home_count, 0);
    assert_eq!(usage.shared_input_bytes, 0);
    assert_eq!(usage.live_home_bytes, 0);
    assert_eq!(usage.fold_bytes, 0);
    assert_eq!(usage.checkpoint_bytes, 0);
    assert!(!usage.has_unestimated_shared);
    assert_eq!(usage.budget_bytes, None);
    assert_eq!(usage.fixed_reserve_bytes, 0);
    assert_eq!(
        usage.per_dwelling_charge_bytes,
        DEFAULT_PER_DWELLING_CHARGE_BYTES
    );
    assert!(
        usage.process_memory.source == "linux-proc-status"
            || usage.process_memory.source == "unavailable"
    );

    let expected_result_bytes = u64::try_from(
        result.aggregate.get_array_memory_size()
            + result.covered_weight.get_array_memory_size()
            + result.homes.capacity() * std::mem::size_of::<HomeResult>(),
    )
    .expect("result bytes fit")
        + result
            .homes
            .iter()
            .map(|home| {
                home.health
                    .as_ref()
                    .map_or(0, crate::fold::run_health_heap_bytes)
            })
            .sum::<u64>();
    assert_eq!(usage.result_bytes, expected_result_bytes);
    assert_eq!(usage.accounted_bytes, usage.result_bytes);
}

fn multi_zone_result() -> FleetResult {
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 1);
    let mut config = super::multizone_fixture::multizone_config(1, true, Vec::new());
    config.settings.sim_config.start_time = configs[0].settings.sim_config.start_time;
    config.settings.sim_config.duration = configs[0].settings.sim_config.duration;
    config.settings.sim_config.time_res = configs[0].settings.sim_config.time_res;
    configs.push(config);
    let fleet = Fleet::from_buildings(configs).expect("multi-zone fleet construction");
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    fleet
        .simulate(&report, 1, chunk(1))
        .expect("the multi-zone home runs")
}

#[test]
fn projected_error_homes_table_covers_metric_health_and_null_columns() {
    let _exclusive = exclusive();
    let result = multi_zone_result();

    let projected = crate::fold::projected_homes_batch_bytes(&result.homes);
    let actual = crate::fold::homes_batch(&result.homes).get_array_memory_size() as u64;

    assert!(
        projected >= actual,
        "the pre-allocation homes projection must cover actual Arrow arrays: \
         projected={projected}, actual={actual}"
    );
}

#[test]
fn fleet_result_memory_usage_counts_zone_metric_label_strings() {
    let _exclusive = exclusive();
    let mut renamed = multi_zone_result();
    let before = renamed.memory_usage().result_bytes;
    let zone = renamed.homes[1]
        .metrics
        .as_mut()
        .expect("metrics were requested")
        .zone_metrics
        .get_mut("living")
        .expect("the living zone has metrics");
    zone.display_name = "L".repeat(zone.display_name.capacity() + 4_096);
    let after = renamed.memory_usage().result_bytes;

    assert!(
        after >= before + 4_096,
        "the retained zone label's own string allocation must be counted: before={before}, \
         after={after}"
    );
}

#[test]
fn fleet_result_memory_usage_counts_end_use_metric_keys() {
    let _exclusive = exclusive();
    let mut result = multi_zone_result();
    let before = result.memory_usage().result_bytes;
    let key = "end-use-".repeat(512);
    result.homes[1]
        .metrics
        .as_mut()
        .expect("metrics were requested")
        .total_energy_kwh
        .per_end_use
        .insert(key.clone(), 0.0);
    let after = result.memory_usage().result_bytes;

    assert!(
        after >= before + key.len() as u64,
        "retained per-end-use key strings must be counted: before={before}, after={after}"
    );
}

#[test]
fn fleet_result_memory_usage_counts_run_health_vector_capacity() {
    let _exclusive = exclusive();
    let mut result = multi_zone_result();
    let before = result.memory_usage().result_bytes;
    let health = result.homes[1]
        .health
        .as_mut()
        .expect("run health is retained");
    let old_capacity = health.energy_closure.zones.capacity();
    health.energy_closure.zones.reserve_exact(old_capacity + 64);
    let added = health.energy_closure.zones.capacity() - old_capacity;
    let after = result.memory_usage().result_bytes;

    assert!(
        after >= before + (added * std::mem::size_of::<hares_core::ZoneClosureRow>()) as u64,
        "retained health-vector capacity must be counted: before={before}, after={after}"
    );
}

#[test]
fn fitting_budgeted_run_matches_unbudgeted_result_bitwise_and_preserves_budget_fields() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 3)).expect("fleet construction");
    let report = short_report();
    let unbudgeted = fleet
        .simulate(&report, 1, chunk(64))
        .expect("unbudgeted fleet runs");
    let budget = charge(1_000_000_000, 4_096).with_fixed_reserve(8_192);
    let budgeted = fleet
        .simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_threads(1)
                .with_chunk_size(chunk(64))
                .with_memory_budget(budget),
        )
        .expect("generous budgeted fleet runs");
    assert_results_equal(&unbudgeted, &budgeted);
    let usage = budgeted.memory_usage();
    assert_eq!(usage.budget_bytes, Some(1_000_000_000));
    assert_eq!(usage.fixed_reserve_bytes, 8_192);
    assert_eq!(usage.per_dwelling_charge_bytes, 4_096);
    assert_eq!(usage.live_home_count, 0);
    assert_eq!(usage.result_bytes, unbudgeted.memory_usage().result_bytes);
}

#[test]
fn fitting_budget_covers_preallocated_home_result_rows() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 8)).expect("fleet construction");
    let shared_parses = hares_input::ParsedInputsCache::new();
    let dwelling = build_dwelling_isolated(&fleet.entries[0].config, &shared_parses)
        .expect("the shared-input fixture builds");
    let mut shared_accounting = SharedInputAccounting::default();
    shared_accounting.add_persistent_shared_inputs(dwelling.blueprint().inputs());
    let shared_bytes = shared_accounting.bytes();
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let run = |max_bytes| {
        fleet.simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_threads(1)
                .with_chunk_size(chunk(1))
                .with_memory_budget(charge(max_bytes, 1)),
        )
    };

    let high = first_fitting_budget(run);
    match run(high - 1).expect_err("one byte less refuses") {
        FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::Results,
            home_index: None,
            ..
        } => {}
        other => panic!("expected the final-table refusal, got {other:?}"),
    }
    let result = run(high).expect("the first fitting budget runs");
    let usage = result.memory_usage();
    assert!(
        shared_bytes.saturating_add(usage.accounted_bytes) <= high,
        "shared inputs account for {shared_bytes} B and the actual final results add {} B \
         under a {high} B budget",
        usage.accounted_bytes
    );
}

#[test]
fn failed_builds_still_charge_their_persistent_shared_inputs() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    let second_weather = dir.path().join("weather-second.epw");
    std::fs::copy(dir.path().join("weather.epw"), &second_weather)
        .expect("the second weather input copies");
    configs[1].weather = WeatherInput::Path(second_weather);
    configs[1].hpxml = InputSource::Path(dir.path().join("missing.xml"));
    let fleet = Fleet::from_buildings(configs).expect("fleet construction is syntactic");

    let shared_parses = hares_input::ParsedInputsCache::new();
    let mut shared_accounting = SharedInputAccounting::default();
    let first = build_dwelling_isolated(&fleet.entries[0].config, &shared_parses)
        .expect("the successful home's shared-input fixture builds");
    shared_accounting.add_persistent_shared_inputs(first.blueprint().inputs());
    let failed_weather = shared_parses
        .parsed_weather(&fleet.entries[1].config.weather)
        .expect("the failed home's weather parses before its missing HPXML");
    shared_accounting.add_persistent_weather(&failed_weather);
    let failed_defaults = shared_parses
        .parsed_defaults(&fleet.entries[1].config.defaults)
        .expect("the failed home's defaults parse before its missing HPXML");
    shared_accounting.add_persistent_defaults(&failed_defaults);
    let shared_bytes = shared_accounting.bytes();
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let run = |max_bytes| {
        fleet.simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_threads(1)
                .with_chunk_size(chunk(1))
                .with_memory_budget(charge(max_bytes, 1)),
        )
    };
    let high = first_fitting_budget(run);

    let result = run(high).expect("the first fitting budget runs");
    assert_eq!(result.n_succeeded, 1);
    assert_eq!(result.homes.len(), 2);
    let usage = result.memory_usage();
    assert!(
        shared_bytes.saturating_add(usage.accounted_bytes) <= high,
        "both homes' persistent inputs account for {shared_bytes} B and the final results \
         add {} B under a {high} B budget",
        usage.accounted_bytes
    );
}

#[test]
fn budgeted_chunk_clamps_to_the_maximum_admitted_homes_and_stays_bitwise_equal() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 4)).expect("fleet construction");
    let report = short_report();
    let unbudgeted = fleet
        .simulate(&report, 1, chunk(64))
        .expect("unbudgeted fleet runs");
    // Two homes fit with 20 MB headroom for shared inputs, fold cells and
    // result rows; the requested chunk of 64 clamps to 2.
    let budget = charge(2_020_000_000, 1_000_000_000);
    let clamped = fleet
        .simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_threads(1)
                .with_chunk_size(chunk(64))
                .with_memory_budget(budget),
        )
        .expect("clamped budgeted fleet runs");
    assert_eq!(clamped.peak_live_home_results, 2);
    assert_results_equal(&unbudgeted, &clamped);
}

#[test]
fn budget_that_admits_no_home_refuses_before_any_home_runs() {
    let _exclusive = exclusive();
    let configs = build_missing_configs(2);
    let fleet = Fleet::from_buildings(configs).expect("fleet construction is syntactic");
    let report = short_report();
    let budget = charge(1_000, 1_000).with_fixed_reserve(500);
    let err = fleet
        .simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(64))
                .with_memory_budget(budget),
        )
        .expect_err("a budget admitting zero homes refuses");
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            attempted_bytes,
            budget_bytes,
            fixed_reserve_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::LiveHomes);
            assert_eq!(home_index, Some(0));
            assert_eq!(bldg_id, Some(1));
            assert_eq!(homes_admitted, 0);
            assert_eq!(attempted_bytes, 1_000);
            assert_eq!(budget_bytes, 1_000);
            assert_eq!(fixed_reserve_bytes, 500);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn named_selection_loads_shared_inputs_into_the_pre_chunk_projection() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let completed = Arc::new(AtomicUsize::new(0));
    let completed_by_callback = Arc::clone(&completed);
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1))
        .expect("fleet construction")
        .with_progress(move |_, _| {
            completed_by_callback.fetch_add(1, Ordering::Relaxed);
        });
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
        ..short_report()
    };
    let prechunk_fit = std::mem::size_of::<HomeResult>() as u64 + 2;

    let err = fleet
        .simulate_with_options(
            &report,
            FleetSimulateOptions::new()
                .with_threads(1)
                .with_chunk_size(chunk(1))
                .with_memory_budget(charge(prechunk_fit, 1)),
        )
        .expect_err("the selection's shared inputs exceed the pre-chunk budget");

    assert!(
        matches!(err, FleetError::MemoryBudgetExceeded { .. }),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        completed.load(Ordering::Relaxed),
        0,
        "shared inputs already loaded by selection must refuse before the home runs"
    );
}

#[test]
fn zero_covered_weight_checks_the_error_homes_table_before_building_it() {
    let _exclusive = exclusive();
    let fleet = Fleet::from_buildings(build_missing_configs(1)).expect("syntactic fleet");
    let budget_bytes = 8_192;

    let err = fleet
        .simulate_with_options(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(charge(budget_bytes, 1)),
        )
        .expect_err("the failed fleet has no covered weight");

    match err {
        FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::Results,
            home_index: None,
            ..
        } => {}
        FleetError::NoCoveredWeight { homes, .. } => panic!(
            "the unadmitted error homes table was built: {} B exceeds the {budget_bytes} B \
             budget on its own",
            homes.get_array_memory_size()
        ),
        other => panic!("unexpected error: {other:?}"),
    }

    let err = fleet
        .simulate_with_options(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(charge(1_000_000, 1)),
        )
        .expect_err("a fitting budget preserves the zero-covered-weight error");
    match err {
        FleetError::NoCoveredWeight {
            ok,
            degraded,
            failed,
            homes,
        } => {
            assert_eq!((ok, degraded, failed), (0, 0, 1));
            assert_eq!(homes.num_rows(), 1);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn budget_refusals_classify_each_phase_and_emit_one_structured_warning() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 1);
    configs[0].settings.sim_config.duration = Duration::hours(1);
    configs[0].settings.sim_config.time_res = Duration::minutes(15);
    let fleet = Fleet::from_buildings(configs).expect("fleet construction");
    let report = test_report();
    let outcome = |max: u64| {
        fleet
            .simulate_with_options(
                &report,
                FleetSimulateOptions::new()
                    .with_chunk_size(chunk(1))
                    .with_memory_budget(charge(max, 1)),
            )
            .map(|_| ())
    };
    // The full-roster row and flag reservations plus one live-home charge
    // fit exactly here, so the next refusal is the newly shared weather and
    // defaults rather than an early live-home rejection.
    let prechunk_fit = std::mem::size_of::<HomeResult>() as u64 + 2;
    let shared_bytes = match outcome(prechunk_fit).expect_err("the shared inputs exceed the budget")
    {
        FleetError::MemoryBudgetExceeded {
            component,
            attempted_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            attempted_bytes
        }
        other => panic!("unexpected error: {other:?}"),
    };
    let stage = |max: u64| -> u8 {
        match outcome(max) {
            Ok(()) => 4,
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::SharedInputs,
                ..
            }) => 0,
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::Results,
                accounted_bytes,
                ..
            }) if accounted_bytes <= shared_bytes => 1,
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::FoldCells,
                ..
            }) => 2,
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::Results,
                ..
            }) => 3,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    };
    let mut hi = shared_bytes.saturating_mul(2).max(shared_bytes + 1);
    while stage(hi) < 4 {
        hi = hi.saturating_mul(2);
    }
    let mut lo = shared_bytes;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if stage(mid) >= 4 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let min_fit = hi;
    // The fold-cell interval lies below the final-table threshold and above
    // the outcome threshold; find its top edge and assert the refusal names
    // FoldCells before any fold mutation.
    let mut lo = shared_bytes;
    let mut hi = min_fit;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if stage(mid) >= 3 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let first_finish_or_ok = hi;
    match outcome(first_finish_or_ok - 1) {
        Err(FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::FoldCells,
            home_index,
            bldg_id,
            homes_admitted,
            ..
        }) => {
            assert_eq!(home_index, Some(0));
            assert_eq!(bldg_id, Some(1));
            assert_eq!(homes_admitted, 0);
        }
        other => panic!("expected FoldCells refusal below final threshold, got {other:?}"),
    }
    match outcome(min_fit - 1) {
        Err(FleetError::MemoryBudgetExceeded {
            component: MemoryComponent::Results,
            home_index,
            bldg_id,
            ..
        }) => {
            assert_eq!(home_index, None);
            assert_eq!(bldg_id, None);
        }
        other => panic!("expected final Results refusal below the fitting budget, got {other:?}"),
    }
    let logs = captured_logs(tracing::Level::WARN, || {
        outcome(prechunk_fit).expect_err("the shared inputs exceed the budget");
    });
    assert_eq!(
        logs.matches("fleet memory budget exceeded; refusing the operation")
            .count(),
        1,
        "every refusal emits exactly one structured warning: {logs}"
    );
    assert!(logs.contains("component=\"shared_inputs\""), "{logs}");
    assert!(
        logs.contains(&format!("budget_bytes={prechunk_fit}")),
        "{logs}"
    );
}
