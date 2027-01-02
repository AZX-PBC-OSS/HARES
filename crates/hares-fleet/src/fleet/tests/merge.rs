//! Behavioral tests for the deterministic coordinator merge
//! (`FleetShardPlan::merge_shards` and `Fleet::merge_shards`).

use super::super::sink::FragmentManifestMetadata;
use super::*;
use crate::fleet::sink::ArrowIpcFleetSink;
use crate::{
    Coverage, FleetHomeRecord, FleetMergeOptions, FleetMergedResult, FleetResultSink,
    FleetShardPlan, FragmentPath, MemoryBudget,
};

fn fragments_for(
    fleet: &Fleet,
    report: &FleetReport,
    dir: &Path,
    shard_count: usize,
    chunk_size: usize,
    n_threads: usize,
) -> Vec<FragmentPath> {
    fs::create_dir_all(dir).expect("fragment root");
    let plan = FleetShardPlan::contiguous(fleet.len(), shard_count).expect("plan");
    let mut fragments = Vec::new();
    for spec in plan.ranges() {
        let target = dir.join(format!("shard-{}", spec.shard_index()));
        let sliced = fleet.shard(spec).expect("shard");
        sliced
            .simulate_to_fragment(
                report,
                &target,
                Some(spec.clone()),
                FleetSimulateOptions::new()
                    .with_chunk_size(chunk(chunk_size))
                    .with_threads(n_threads),
            )
            .expect("fragment publishes");
        fragments.push(FragmentPath(target));
    }
    fragments
}

fn assert_merged_matches(merged: &FleetMergedResult, reference: &FleetResult, label: &str) {
    assert_batches_bitwise_equal(&merged.aggregate, &reference.aggregate, label);
    assert_batches_bitwise_equal(&merged.covered_weight, &reference.covered_weight, label);
    assert_batches_bitwise_equal(&merged.homes, &reference.homes_table(), label);
    assert_eq!(merged.coverage, reference.coverage, "{label}: coverage");
    assert_eq!(
        merged.n_succeeded, reference.n_succeeded,
        "{label}: n_succeeded"
    );
    let degraded = reference
        .homes
        .iter()
        .filter(|home| matches!(home.status, HomeStatus::Degraded(_)))
        .count();
    let failed = reference
        .homes
        .iter()
        .filter(|home| matches!(home.status, HomeStatus::Failed(_)))
        .count();
    assert_eq!(merged.n_degraded, degraded, "{label}: n_degraded");
    assert_eq!(merged.n_failed, failed, "{label}: n_failed");
}

#[test]
fn merge_matches_single_process_across_shards_chunks_and_threads() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 8);
    configs[0].settings.sim_config.metrics = true;
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_sample_weights(vec![1.0, 2.0, 0.5, 1.5, 3.0, 0.25, 1.25, 0.75])
        .expect("weights");
    let report = short_report();
    let reference = fleet
        .simulate(&report, 1, chunk(8))
        .expect("reference simulate");
    for shards in [2usize, 4, 8] {
        for chunk_size in [1usize, 8, 64, 256] {
            for threads in [1usize, 4, 8] {
                let fragment_root = dir
                    .path()
                    .join(format!("m-{shards}-{chunk_size}-{threads}"));
                let fragments =
                    fragments_for(&fleet, &report, &fragment_root, shards, chunk_size, threads);
                let plan = FleetShardPlan::contiguous(fleet.len(), shards).expect("plan");
                let merged = plan
                    .merge_shards(&report, &fragments, FleetMergeOptions::new())
                    .unwrap_or_else(|err| panic!("merge {shards}/{chunk_size}/{threads}: {err}"));
                assert_merged_matches(
                    &merged,
                    &reference,
                    &format!("{shards}/{chunk_size}/{threads}"),
                );
            }
        }
    }
}

#[test]
fn fleet_merge_shards_convenience_delegates_to_contiguous_plan() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 3)).expect("fleet");
    let report = short_report();
    let reference = fleet.simulate(&report, 1, chunk(8)).expect("reference");
    let fragments = fragments_for(&fleet, &report, &dir.path().join("conv"), 3, 8, 1);
    let merged = fleet
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("convenience merge");
    assert_merged_matches(&merged, &reference, "convenience");
}

fn long_schedule(path: &Path) -> PathBuf {
    let mut out = String::from(
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,\
         hot_water_clothes_washer,hot_water_dishwasher\n",
    );
    for step in 0..24 {
        let minutes = step * 15;
        let hour = minutes / 60;
        let minute = minutes % 60;
        out.push_str(&format!(
            "2021-01-01T{hour:02}:{minute:02}:00-07:00,1.0,0.1,0.1,0.1,0.1,0.1,0.1\n"
        ));
    }
    fs::write(path, out).expect("long schedule writes");
    path.to_path_buf()
}

fn mixed_status_fleet(dir: &Path) -> Fleet {
    let mut configs = short_configs(dir, 4);
    configs[0].settings.sim_config.metrics = true;
    configs[1].settings.sim_config.metrics = true;
    configs[1].schedule = Some(InputSource::Path(degraded_schedule(
        &dir.join("degraded_schedule.csv"),
    )));
    let mut bad = build_missing_configs(1).pop().expect("one missing config");
    bad.settings.bldg_id = 3;
    bad.settings.sim_config.duration = Duration::minutes(30);
    bad.settings.sim_config.time_res = Duration::minutes(30);
    bad.settings.sim_config.reports.clear();
    configs[2] = bad;
    Fleet::from_buildings(configs)
        .expect("fleet")
        .with_sample_weights(vec![1.0, 2.0, 0.5, 1.5])
        .expect("weights")
}

#[test]
fn merge_matches_single_process_for_mixed_statuses_metrics_and_health() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_status_fleet(dir.path());
    let report = short_report();
    let reference = fleet.simulate(&report, 1, chunk(1)).expect("reference");
    assert_eq!(reference.n_succeeded, 2);
    assert_eq!(
        reference
            .homes
            .iter()
            .filter(|home| matches!(home.status, HomeStatus::Degraded(_)))
            .count(),
        1
    );
    for shards in [2usize, 4] {
        let root = dir.path().join(format!("mixed-{shards}"));
        let fragments = fragments_for(&fleet, &report, &root, shards, 1, 2);
        let plan = FleetShardPlan::contiguous(fleet.len(), shards).expect("plan");
        let merged = plan
            .merge_shards(&report, &fragments, FleetMergeOptions::new())
            .expect("merge");
        assert_merged_matches(&merged, &reference, &format!("mixed-{shards}"));
    }
}

#[test]
fn merge_zero_field_folded_homes_match_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let reference = fleet.simulate(&report, 1, chunk(8)).expect("reference");
    let fragments = fragments_for(&fleet, &report, &dir.path().join("zero-field"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    drop(fleet);
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("merge");
    assert_eq!(merged.aggregate.schema().fields().len(), 1);
    assert_merged_matches(&merged, &reference, "zero-field");
}

#[test]
fn merge_all_null_periods_match_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = instant_window_configs(dir.path(), 2);
    for config in &mut configs {
        config.settings.sim_config.start_time += Duration::minutes(30);
    }
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("zero offset"),
        ));
    let report = short_report();
    let reference = fleet.simulate(&report, 1, chunk(1)).expect("reference");
    assert_eq!(reference.aggregate.num_rows(), 3);
    assert!(reference.aggregate.num_columns() > 1);
    for column in reference.aggregate.columns().iter().skip(1) {
        assert!(column.is_null(0), "the leading partial period is null");
        assert!(column.is_null(2), "the trailing partial period is null");
    }

    let fragments = fragments_for(&fleet, &report, &dir.path().join("all-null"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("all-null periods merge");
    assert_merged_matches(&merged, &reference, "all-null");
}

#[test]
fn merge_mid_fold_enum_widening_matches_single_process_fold() {
    let dir = tempdir().expect("temp dir");
    let name = "Mode (-)";
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec![name.to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let field = |labels: usize| {
        Field::new(name, DataType::Float64, true).with_metadata(
            [("enum_labels".to_string(), labels.to_string())]
                .into_iter()
                .collect(),
        )
    };
    let narrow = vec![field(2)];
    let wide = vec![field(5)];
    let narrow_table = BTreeMap::from([(0_i64, vec![Some(1.0)])]);
    let wide_table = BTreeMap::from([(0_i64, vec![Some(4.0)])]);
    let empty = RecordBatch::new_empty(Arc::new(Schema::empty()));
    let mut fragments = Vec::new();
    for (spec, fields, table) in [
        (&plan.ranges()[0], &narrow, &narrow_table),
        (&plan.ranges()[1], &wide, &wide_table),
    ] {
        let target = dir.path().join(format!("shard-{}", spec.shard_index()));
        let mut sink = ArrowIpcFleetSink::create(&target, Some(spec.clone())).expect("sink");
        sink.on_home(FleetHomeRecord {
            home_index: spec.home_range().start,
            bldg_id: spec.home_range().start as i64 + 1,
            weight: 1.0,
            status: &HomeStatus::Ok,
            steps: 1,
            entered_fold: true,
            metrics: None,
            closure: None,
            health: None,
            fields,
            table,
        })
        .expect("home writes");
        sink.on_aggregate(&empty, &empty).expect("aggregate writes");
        sink.configure_manifest(FragmentManifestMetadata {
            report: report.clone(),
            chunk_size: 1,
            declared_alignment: Some(Alignment::LocalClock),
            fold_rows: crate::fold::FoldRows::LocalClock,
            time_grid: None,
            resolved_offsets_s: Vec::new(),
            selection_matched_names: vec![name.to_string()],
            selection_pattern_matched: false,
            shard_index: spec.shard_index(),
            shard_count: spec.shard_count(),
            first_home: spec.home_range().start,
            home_count: spec.home_range().len(),
        })
        .expect("manifest metadata");
        sink.finish().expect("fragment publishes");
        fragments.push(FragmentPath(target));
    }

    let mut fold = crate::fold::FleetFold::new(crate::fold::FoldRows::LocalClock);
    fold.fold_home(0, 1.0, &narrow, &narrow_table)
        .expect("narrow home folds");
    fold.fold_home(1, 1.0, &wide, &wide_table)
        .expect("wide home folds");
    let (aggregate, covered_weight, periods) = fold.finish();
    let reference = FleetResult {
        aggregate,
        covered_weight,
        homes: (0..2)
            .map(|index| crate::fold::HomeResult {
                bldg_id: index + 1,
                weight: 1.0,
                status: HomeStatus::Ok,
                reason: None,
                steps: 1,
                periods_folded: periods,
                metrics: None,
                closure: None,
                health: None,
            })
            .collect(),
        coverage: Coverage {
            weight_total: 2.0,
            weight_ok: 2.0,
            weight_degraded: 0.0,
            weight_failed: 0.0,
        },
        n_succeeded: 2,
        peak_live_home_results: 1,
        memory_budget: None,
    };
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("mid-fold enum widening merges");
    assert_eq!(
        merged
            .aggregate
            .schema()
            .field_with_name(name)
            .expect("widened column")
            .metadata()
            .get("enum_labels")
            .map(String::as_str),
        Some("5")
    );
    assert_merged_matches(&merged, &reference, "mid-fold enum widening");
}

#[test]
fn merge_zero_covered_weight_returns_legacy_error_with_zero_periods_and_actual_counts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let failed = Fleet::from_buildings(build_missing_configs(2)).expect("fleet");
    let report = short_report();
    let single_err = failed
        .simulate(&report, 1, chunk(8))
        .expect_err("zero weight");
    let FleetError::NoCoveredWeight {
        ok,
        degraded,
        failed: failed_count,
        homes: single_homes,
    } = single_err
    else {
        panic!("expected NoCoveredWeight");
    };
    let fragments = fragments_for(&failed, &report, &dir.path().join("failed"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let merged_err = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_raise_on_failure(true),
        )
        .expect_err("zero weight precedes raise");
    match merged_err {
        FleetError::NoCoveredWeight {
            ok: m_ok,
            degraded: m_degraded,
            failed: m_failed,
            homes,
        } => {
            assert_eq!((m_ok, m_degraded, m_failed), (ok, degraded, failed_count));
            assert_batches_bitwise_equal(&homes, &single_homes, "zero-weight homes");
            let periods = homes
                .column_by_name("periods_folded")
                .expect("periods_folded")
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64");
            assert!(periods.values().iter().all(|&value| value == 0));
        }
        other => panic!("expected NoCoveredWeight, got {other:?}"),
    }

    let zero_ok = Fleet::from_buildings(short_configs(dir.path(), 2))
        .expect("fleet")
        .with_sample_weights(vec![0.0, 0.0])
        .expect("weights");
    let zero_err = zero_ok
        .simulate(&report, 1, chunk(8))
        .expect_err("zero weight");
    let fragments = fragments_for(&zero_ok, &report, &dir.path().join("zero-ok"), 2, 1, 1);
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("zero weight")
    {
        FleetError::NoCoveredWeight {
            ok,
            degraded,
            failed,
            homes,
        } => {
            assert_eq!((ok, degraded, failed), (2, 0, 0));
            let FleetError::NoCoveredWeight {
                ok: s_ok,
                degraded: s_degraded,
                failed: s_failed,
                homes: single_homes,
            } = zero_err
            else {
                panic!("expected single-process NoCoveredWeight");
            };
            assert_eq!((ok, degraded, failed), (s_ok, s_degraded, s_failed));
            assert_batches_bitwise_equal(&homes, &single_homes, "zero-ok homes");
        }
        other => panic!("expected NoCoveredWeight, got {other:?}"),
    }
}

#[test]
fn merge_raise_on_failure_matches_legacy_failure_order() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_status_fleet(dir.path());
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("raise"), 4, 1, 1);
    let plan = FleetShardPlan::contiguous(4, 4).expect("plan");
    let err = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_raise_on_failure(true),
        )
        .expect_err("failed homes raise");
    match err {
        FleetError::FleetRunFailures { failures } => {
            assert_eq!(failures.len(), 1);
            assert!(failures[0].starts_with("home 3: "), "{}", failures[0]);
        }
        other => panic!("expected FleetRunFailures, got {other:?}"),
    }
    // Degraded alone is not a failure.
    let dir2 = tempdir().expect("temp dir");
    let mut configs = short_configs(dir2.path(), 2);
    configs[1].settings.sim_config.reports.clear();
    configs[1].schedule = Some(InputSource::Path(degraded_schedule(
        &dir2.path().join("degraded.csv"),
    )));
    let fleet = Fleet::from_buildings(configs).expect("fleet");
    let fragments = fragments_for(&fleet, &report, &dir2.path().join("degraded"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let merged = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_raise_on_failure(true),
        )
        .expect("degraded is not raised");
    assert_eq!(merged.n_degraded, 1);
}

#[test]
fn merge_selection_union_and_unmatched_order_match_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let named = FleetReport {
        selection: hares_input::Selection::Named(vec![
            "Missing Z".to_string(),
            "Total Electric Power (kW)".to_string(),
            "Missing A".to_string(),
        ]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let single = fleet.simulate(&named, 1, chunk(8)).expect_err("single");
    let expected_names = match single {
        FleetError::UnmatchedSelection { names } => names,
        other => panic!("expected single UnmatchedSelection, got {other:?}"),
    };
    assert_eq!(
        expected_names,
        vec!["Missing Z".to_string(), "Missing A".to_string()]
    );
    let fragments = fragments_for(&fleet, &named, &dir.path().join("named"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    match plan
        .merge_shards(&named, &fragments, FleetMergeOptions::new())
        .expect_err("globally unmatched named")
    {
        FleetError::UnmatchedSelection { names } => assert_eq!(names, expected_names),
        other => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    let pattern = FleetReport {
        selection: hares_input::Selection::Pattern("NoSuchVariable*".to_string()),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let fragments = fragments_for(&fleet, &pattern, &dir.path().join("pattern"), 2, 1, 1);
    match plan
        .merge_shards(&pattern, &fragments, FleetMergeOptions::new())
        .expect_err("globally unmatched pattern")
    {
        FleetError::UnmatchedSelection { names } => {
            assert_eq!(names, vec!["NoSuchVariable*".to_string()]);
        }
        other => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    // Named matched in only one shard still merges successfully.
    let only_one = FleetReport {
        selection: hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let single_one = fleet.simulate(&only_one, 1, chunk(8)).expect("single one");
    let fragments = fragments_for(&fleet, &only_one, &dir.path().join("one"), 2, 1, 1);
    let merged = plan
        .merge_shards(&only_one, &fragments, FleetMergeOptions::new())
        .expect("matched in one shard");
    assert_merged_matches(&merged, &single_one, "matched-one");
}

#[test]
fn merge_time_grid_parity_errors_match_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    // Local-clock start mismatch across shards.
    let mut configs = short_configs(dir.path(), 2);
    configs[1].settings.sim_config.start_time =
        configs[0].settings.sim_config.start_time + Duration::minutes(30);
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::LocalClock);
    let report = short_report();
    let single_err = fleet.simulate(&report, 1, chunk(1)).expect_err("single");
    let expected_bldg = match single_err {
        FleetError::HeterogeneousTimeGrid { bldg_id } => bldg_id,
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    };
    let fragments = fragments_for(&fleet, &report, &dir.path().join("local"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("local start mismatch")
    {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }

    // Instant RunPeriod window mismatch across shards.
    let mut configs = short_configs(dir.path(), 2);
    configs[1].settings.sim_config.start_time =
        configs[0].settings.sim_config.start_time + Duration::minutes(30);
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("zero offset"),
        ));
    let run_report = FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::RunPeriod,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let single_err = fleet
        .simulate(&run_report, 1, chunk(1))
        .expect_err("single run period");
    let expected_bldg = match single_err {
        FleetError::HeterogeneousTimeGrid { bldg_id } => bldg_id,
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    };
    let fragments = fragments_for(&fleet, &run_report, &dir.path().join("run-period"), 2, 1, 1);
    match plan
        .merge_shards(&run_report, &fragments, FleetMergeOptions::new())
        .expect_err("run period mismatch")
    {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
}

#[test]
fn merge_rejects_null_time_grid_with_resolved_offsets() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    configs[1].settings.sim_config.start_time =
        configs[0].settings.sim_config.start_time + Duration::minutes(30);
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::LocalClock);
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("missing-grid"), 2, 1, 1);
    let mut manifest = manifest_json(&fragments[1].0);
    assert!(
        manifest["resolved_offsets_s"]
            .as_array()
            .is_some_and(|offsets| !offsets.is_empty()),
        "the producer resolved this shard's site offset"
    );
    manifest["time_grid"] = serde_json::Value::Null;
    write_manifest_json(&fragments[1].0, &manifest);

    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let err = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("a resolved shard cannot omit its time grid and bypass parity validation");
    assert!(
        matches!(err, FleetError::MalformedShardFragment { .. }),
        "expected MalformedShardFragment, got {err:?}"
    );
}

fn instant_window_configs(dir: &Path, count: usize) -> Vec<DwellingConfig> {
    let schedule = long_schedule(&dir.join("long_schedule.csv"));
    let mut configs = short_configs(dir, count);
    for config in &mut configs {
        config.settings.sim_config.duration = Duration::hours(2);
        config.settings.sim_config.time_res = Duration::minutes(30);
        config.settings.sim_config.reports.clear();
        config.schedule = Some(InputSource::Path(schedule.clone()));
    }
    configs
}

fn instant_window_fleet(mut configs: Vec<DwellingConfig>, start_hours: &[i64]) -> Fleet {
    assert_eq!(configs.len(), start_hours.len());
    let first_start = configs[0].settings.sim_config.start_time;
    for (config, &hours) in configs.iter_mut().zip(start_hours) {
        config.settings.sim_config.start_time = first_start + Duration::hours(hours);
    }
    Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("zero offset"),
        ))
}

#[test]
fn merge_accepts_valid_instant_start_differences_and_matches_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 2);
    let fleet = instant_window_fleet(configs, &[0, 1]);
    let report = short_report();
    let reference = fleet.simulate(&report, 1, chunk(1)).expect("reference");
    let fragments = fragments_for(&fleet, &report, &dir.path().join("instant-diff"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("valid instant differing starts");
    assert_merged_matches(&merged, &reference, "instant-diff");
}

#[test]
fn merge_multi_home_shard_instant_common_window_matches_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 4);
    let fleet = instant_window_fleet(configs, &[0, 0, 1, 1]);
    let report = short_report();
    let reference = fleet.simulate(&report, 1, chunk(1)).expect("reference");
    let fragments = fragments_for(
        &fleet,
        &report,
        &dir.path().join("instant-multi-ok"),
        2,
        1,
        1,
    );
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("multi-home shards with a shared whole reference period merge");
    assert_merged_matches(&merged, &reference, "instant-multi-ok");
}

#[test]
fn instant_staggered_three_shards_reject_on_single_and_merge_with_global_reference() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 3);
    let expected_bldg = configs[0].settings.bldg_id;
    let fleet = instant_window_fleet(configs, &[1, 0, 2]);
    let report = short_report();
    let single_err = fleet
        .simulate(&report, 1, chunk(1))
        .expect_err("staggered starts share no fleet-wide whole reference period");
    match single_err {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(
            bldg_id, expected_bldg,
            "single-process attributes the common-window failure to the global reference home"
        ),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
    let fragments = fragments_for(&fleet, &report, &dir.path().join("instant-three"), 3, 1, 1);
    let plan = FleetShardPlan::contiguous(3, 3).expect("plan");
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("merge rejects the same staggered fleet")
    {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(
            bldg_id, expected_bldg,
            "merge attributes the common-window failure to the global reference home"
        ),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
}

#[test]
fn merge_multi_home_shard_global_intersection_mismatch_matches_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 4);
    let expected_bldg = configs[0].settings.bldg_id;
    let fleet = instant_window_fleet(configs, &[0, 1, 2, 3]);
    let report = short_report();
    // Each shard's two homes overlap in a whole hour locally, so fragment
    // producers accept both shards; the global intersection is empty.
    let single_err = fleet
        .simulate(&report, 1, chunk(1))
        .expect_err("global intersection has no whole period");
    match single_err {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
    let fragments = fragments_for(
        &fleet,
        &report,
        &dir.path().join("instant-multi-bad"),
        2,
        1,
        1,
    );
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("merge rejects the global intersection")
    {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
}

#[test]
fn merge_instant_intersection_overflow_attributes_global_reference() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 2);
    let expected_bldg = configs[0].settings.bldg_id;
    let fleet = instant_window_fleet(configs, &[0, 0]);
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("overflow"), 2, 1, 1);
    let mut second = manifest_json(&fragments[1].0);
    second["time_grid"]["reference_bldg_id"] = serde_json::json!(999_999);
    second["time_grid"]["min_start_utc_s"] = serde_json::json!(i64::MAX - 1);
    second["time_grid"]["max_start_utc_s"] = serde_json::json!(i64::MAX - 1);
    write_manifest_json(&fragments[1].0, &second);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("checked end-instant overflow fails closed")
    {
        FleetError::HeterogeneousTimeGrid { bldg_id } => assert_eq!(
            bldg_id, expected_bldg,
            "overflow names the global reference home, not the tampered shard"
        ),
        other => panic!("expected HeterogeneousTimeGrid, got {other:?}"),
    }
}

#[test]
fn shard_producer_rejects_locally_staggered_instant_common_window() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = instant_window_configs(dir.path(), 4);
    let expected_bldg = configs[0].settings.bldg_id;
    let fleet = instant_window_fleet(configs, &[0, 3, 1, 1]);
    let report = short_report();
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    let spec = plan.ranges()[0].clone();
    let shard = fleet.shard(&spec).expect("shard");
    match shard.simulate(&report, 1, chunk(1)) {
        Err(FleetError::HeterogeneousTimeGrid { bldg_id }) => {
            assert_eq!(bldg_id, expected_bldg, "local reference home");
        }
        other => panic!("expected producer-local HeterogeneousTimeGrid, got {other:?}"),
    }
    let target = dir.path().join("locally-invalid-fragment");
    match shard.simulate_to_fragment(
        &report,
        &target,
        Some(spec),
        FleetSimulateOptions::new().with_chunk_size(chunk(1)),
    ) {
        Err(FleetError::HeterogeneousTimeGrid { bldg_id }) => {
            assert_eq!(bldg_id, expected_bldg, "local reference home");
        }
        other => panic!("expected producer-local HeterogeneousTimeGrid, got {other:?}"),
    }
    assert!(
        !target.exists(),
        "a rejected producer publishes no fragment directory"
    );
}

#[test]
fn merge_undeclared_multi_offset_and_empty_offset_shard_match_single_process() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    configs[1].settings.sim_config.site_location = hares_input::SiteLocationOverride {
        utc_offset_h: Some(-5.0),
        ..hares_input::SiteLocationOverride::default()
    };
    let fleet = Fleet::from_buildings(configs).expect("fleet");
    let report = short_report();
    let single_err = fleet
        .simulate(&report, 1, chunk(1))
        .expect_err("multi offset");
    let expected_offsets = match single_err {
        FleetError::AlignmentRequired { offsets_s } => {
            assert_eq!(offsets_s.len(), 2);
            offsets_s
        }
        other => panic!("expected AlignmentRequired, got {other:?}"),
    };
    let fragments = fragments_for(&fleet, &report, &dir.path().join("multi-offset"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    match plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect_err("multi offset")
    {
        FleetError::AlignmentRequired { offsets_s } => {
            let mut expected_sorted = expected_offsets;
            expected_sorted.sort_unstable();
            assert_eq!(offsets_s, expected_sorted);
        }
        other => panic!("expected AlignmentRequired, got {other:?}"),
    }

    // Undeclared empty-offset shard contributes no grid and no folded homes.
    let mut configs = short_configs(dir.path(), 1);
    let mut bad = build_missing_configs(1).pop().expect("missing");
    bad.settings.bldg_id = 2;
    bad.settings.sim_config.duration = Duration::minutes(30);
    bad.settings.sim_config.time_res = Duration::minutes(30);
    bad.settings.sim_config.reports.clear();
    configs.push(bad);
    let fleet = Fleet::from_buildings(configs).expect("fleet");
    let reference = fleet.simulate(&report, 1, chunk(1)).expect("reference");
    let fragments = fragments_for(&fleet, &report, &dir.path().join("empty-offset"), 2, 1, 1);
    let merged = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("empty-offset shard merges");
    assert_merged_matches(&merged, &reference, "empty-offset");
}

fn manifest_json(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).expect("manifest reads"))
        .expect("manifest parses")
}

fn write_manifest_json(dir: &Path, value: &serde_json::Value) {
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(value).expect("manifest serializes"),
    )
    .expect("manifest writes");
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn manifest_row_count(manifest: &serde_json::Value, name: &str) -> u64 {
    manifest["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|entry| entry["path"] == name)
        .expect("file entry")["row_count"]
        .as_u64()
        .expect("row count")
}

fn refresh_manifest_entry(
    dir: &Path,
    manifest: &mut serde_json::Value,
    name: &str,
    row_count: u64,
) {
    let path = dir.join(name);
    let bytes = fs::read(&path).expect("file reads");
    let entries = manifest["files"].as_array_mut().expect("files");
    let entry = entries
        .iter_mut()
        .find(|entry| entry["path"] == name)
        .expect("entry exists");
    entry["byte_len"] = serde_json::json!(bytes.len() as u64);
    entry["sha256"] = serde_json::json!(sha256_hex(&bytes));
    entry["row_count"] = serde_json::json!(row_count);
    write_manifest_json(dir, manifest);
}

fn write_ipc_file(path: &Path, batch: &RecordBatch) {
    let file = fs::File::create(path).expect("create IPC file");
    let mut writer =
        arrow::ipc::writer::FileWriter::try_new(file, batch.schema_ref()).expect("IPC writer");
    writer.write(batch).expect("IPC write");
    writer.finish().expect("IPC finish");
}

#[test]
fn merge_rejects_fragment_coverage_errors() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 4)).expect("fleet");
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("cov"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    // Missing fragment.
    match plan
        .merge_shards(&report, &fragments[..1], FleetMergeOptions::new())
        .expect_err("missing shard")
    {
        FleetError::ShardCoverage { .. } => {}
        other => panic!("expected ShardCoverage, got {other:?}"),
    }
    // Duplicate shard.
    let duplicate = vec![fragments[0].clone(), fragments[0].clone()];
    match plan
        .merge_shards(&report, &duplicate, FleetMergeOptions::new())
        .expect_err("duplicate shard")
    {
        FleetError::ShardCoverage { .. } => {}
        other => panic!("expected ShardCoverage, got {other:?}"),
    }
    // Out-of-order shards.
    let reversed = vec![fragments[1].clone(), fragments[0].clone()];
    match plan
        .merge_shards(&report, &reversed, FleetMergeOptions::new())
        .expect_err("out-of-order shards")
    {
        FleetError::ShardCoverage { .. } => {}
        other => panic!("expected ShardCoverage, got {other:?}"),
    }
    // Overlapping range in the second manifest.
    let overlap_root = dir.path().join("overlap");
    let overlap = fragments_for(&fleet, &report, &overlap_root, 2, 1, 1);
    let mut manifest = manifest_json(&overlap[1].0);
    manifest["first_home"] = serde_json::json!(1);
    write_manifest_json(&overlap[1].0, &manifest);
    match plan
        .merge_shards(&report, &overlap, FleetMergeOptions::new())
        .expect_err("overlapping range")
    {
        FleetError::ShardCoverage { .. } => {}
        other => panic!("expected ShardCoverage, got {other:?}"),
    }
}

#[test]
fn merge_rejects_manifest_structure_and_path_tampering() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let report = short_report();
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");

    type TamperCase = (&'static str, Box<dyn Fn(&mut serde_json::Value)>);
    let tamper_cases: Vec<TamperCase> = vec![
        (
            "wrong version",
            Box::new(|m| m["format_version"] = serde_json::json!(2)),
        ),
        (
            "incomplete",
            Box::new(|m| m["complete"] = serde_json::json!(false)),
        ),
        (
            "wrong schema digest",
            Box::new(|m| m["schema_digest"] = serde_json::json!("0".repeat(64))),
        ),
        (
            "wrong frequency",
            Box::new(|m| m["report_frequency"] = serde_json::json!("daily")),
        ),
        (
            "wrong declared alignment",
            Box::new(|m| m["declared_alignment"] = serde_json::json!({"kind": "local_clock"})),
        ),
        (
            "unsafe path",
            Box::new(|m| m["files"][0]["path"] = serde_json::json!("../aggregate.arrow")),
        ),
        (
            "absolute path",
            Box::new(|m| m["files"][0]["path"] = serde_json::json!("/tmp/aggregate.arrow")),
        ),
        (
            "bad size",
            Box::new(|m| m["files"][0]["byte_len"] = serde_json::json!(1u64)),
        ),
        (
            "bad hash",
            Box::new(|m| {
                m["files"][0]["sha256"] = serde_json::json!("0".repeat(64));
            }),
        ),
        (
            "bad listed row count",
            Box::new(|m| m["files"][0]["row_count"] = serde_json::json!(1_000_000u64)),
        ),
        (
            "bad time grid shape",
            Box::new(|m| {
                m["time_grid"]["alignment_kind"] = serde_json::json!("instant");
                m["time_grid"]["min_start_utc_s"] = serde_json::json!(1);
                m["time_grid"]["max_start_utc_s"] = serde_json::json!(2);
                if let Some(obj) = m["time_grid"].as_object_mut() {
                    obj.remove("naive_start_ms");
                }
            }),
        ),
    ];
    for (index, (label, mutate)) in tamper_cases.into_iter().enumerate() {
        let copy_root = dir.path().join(format!("case-{index}"));
        let copy = fragments_for(&fleet, &report, &copy_root, 2, 1, 1);
        let mut manifest = manifest_json(&copy[0].0);
        mutate(&mut manifest);
        write_manifest_json(&copy[0].0, &manifest);
        match plan.merge_shards(&report, &copy, FleetMergeOptions::new()) {
            Err(FleetError::MalformedShardFragment { .. }) => {}
            Ok(_) => panic!("{label}: tampered manifest must fail"),
            Err(other) => panic!("{label}: expected MalformedShardFragment, got {other:?}"),
        }
    }
}

#[test]
fn merge_rejects_bad_hashes_truncation_and_symlink_escape() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let report = short_report();
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");

    // A hash mismatch at step 4.
    let hash_root = dir.path().join("hash");
    let fragments = fragments_for(&fleet, &report, &hash_root, 2, 1, 1);
    let mut manifest = manifest_json(&fragments[0].0);
    manifest["files"][0]["sha256"] = serde_json::json!("0".repeat(64));
    write_manifest_json(&fragments[0].0, &manifest);
    match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { .. }) => {}
        other => panic!("expected MalformedShardFragment, got {other:?}"),
    }

    // Truncated Arrow IPC with matching manifest byte_len/hash still fails to parse.
    let trunc_root = dir.path().join("trunc");
    let fragments = fragments_for(&fleet, &report, &trunc_root, 2, 1, 1);
    let values_path = fragments[0].0.join("values.arrow");
    let bytes = fs::read(&values_path).expect("values reads");
    fs::write(&values_path, &bytes[..bytes.len() / 2]).expect("truncated file writes");
    let mut manifest = manifest_json(&fragments[0].0);
    let row_count = manifest_row_count(&manifest, "values.arrow");
    refresh_manifest_entry(&fragments[0].0, &mut manifest, "values.arrow", row_count);
    match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { message }) => {
            assert!(
                message.contains("values.arrow") && message.contains("Arrow IPC"),
                "the truncated values file reaches Arrow IPC replay: {message}"
            );
        }
        other => panic!("expected MalformedShardFragment, got {other:?}"),
    }

    // A listed fragment file that disappears before replay fails closed.
    let missing_root = dir.path().join("missing");
    let fragments = fragments_for(&fleet, &report, &missing_root, 2, 1, 1);
    fs::remove_file(fragments[0].0.join("values.arrow")).expect("remove values");
    match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { .. }) => {}
        other => panic!("missing fragment file: expected MalformedShardFragment, got {other:?}"),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let symlink_root = dir.path().join("symlink");
        let fragments = fragments_for(&fleet, &report, &symlink_root, 2, 1, 1);
        let values_path = fragments[0].0.join("values.arrow");
        let outside = dir.path().join("outside.arrow");
        fs::rename(&values_path, &outside).expect("move values outside");
        symlink(&outside, &values_path).expect("symlink escape");
        match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
            Err(FleetError::MalformedShardFragment { .. }) => {}
            other => panic!("expected MalformedShardFragment, got {other:?}"),
        }
    }
}

#[test]
fn merge_rejects_missing_duplicate_and_out_of_order_cells() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet");
    let report = short_report();
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    for (label, mutation) in [
        ("missing", 0),
        ("duplicate", 1),
        ("out-of-order", 2),
        ("unknown-period", 3),
    ] {
        let root = dir.path().join(format!("cells-{label}"));
        let fragments = fragments_for(&fleet, &report, &root, 1, 1, 1);
        let dir_path = &fragments[0].0;
        let values_path = dir_path.join("values.arrow");
        let file = fs::File::open(&values_path).expect("values opens");
        let reader = arrow::ipc::reader::FileReader::try_new(file, None).expect("reader");
        let schema = reader.schema();
        let batches = reader
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("batches");
        let batch = arrow::compute::concat_batches(&schema, &batches).expect("concat");
        let mut home_indices: Vec<u64> = Vec::new();
        let mut period_keys: Vec<i64> = Vec::new();
        let mut field_indices: Vec<u32> = Vec::new();
        let mut values: Vec<Option<f64>> = Vec::new();
        let home_col = batch
            .column_by_name("home_index")
            .expect("home_index")
            .as_any()
            .downcast_ref::<arrow::array::UInt64Array>()
            .expect("UInt64");
        let period_col = batch
            .column_by_name("period_key_s")
            .expect("period_key_s")
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64");
        let field_col = batch
            .column_by_name("field_index")
            .expect("field_index")
            .as_any()
            .downcast_ref::<arrow::array::UInt32Array>()
            .expect("UInt32");
        let value_col = batch
            .column_by_name("value")
            .expect("value")
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("Float64");
        for row in 0..batch.num_rows() {
            if mutation == 0 && row == 0 {
                continue;
            }
            home_indices.push(home_col.value(row));
            period_keys.push(period_col.value(row));
            field_indices.push(field_col.value(row));
            values.push((!value_col.is_null(row)).then(|| value_col.value(row)));
            if mutation == 1 && row == 0 {
                home_indices.push(home_col.value(row));
                period_keys.push(period_col.value(row));
                field_indices.push(field_col.value(row));
                values.push((!value_col.is_null(row)).then(|| value_col.value(row)));
            }
        }
        if mutation == 2 {
            assert!(values.len() >= 2, "two cells can be out of order");
            home_indices.swap(0, 1);
            period_keys.swap(0, 1);
            field_indices.swap(0, 1);
            values.swap(0, 1);
        } else if mutation == 3 {
            period_keys[0] = i64::MIN;
        }
        let row_count = values.len();
        let new_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(arrow::array::UInt64Array::from(home_indices)) as ArrayRef,
                Arc::new(Int64Array::from(period_keys)) as ArrayRef,
                Arc::new(arrow::array::UInt32Array::from(field_indices)) as ArrayRef,
                Arc::new(Float64Array::from(values)) as ArrayRef,
            ],
        )
        .expect("tampered batch");
        write_ipc_file(&values_path, &new_batch);
        let mut manifest = manifest_json(dir_path);
        refresh_manifest_entry(dir_path, &mut manifest, "values.arrow", row_count as u64);
        match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
            Err(FleetError::MalformedShardFragment { .. }) => {}
            Ok(_) => panic!("{label}: tampered cells must fail"),
            Err(other) => panic!("{label}: expected MalformedShardFragment, got {other:?}"),
        }
    }
}

#[test]
fn merge_rejects_duplicate_field_names_within_a_home() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet");
    let report = short_report();
    let fragments = fragments_for(
        &fleet,
        &report,
        &dir.path().join("duplicate-fields"),
        1,
        1,
        1,
    );
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    let fields_path = fragments[0].0.join("fields.arrow");
    let file = fs::File::open(&fields_path).expect("fields opens");
    let reader = arrow::ipc::reader::FileReader::try_new(file, None).expect("reader");
    let schema = reader.schema();
    let batches = reader
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("batches");
    let batch = arrow::compute::concat_batches(&schema, &batches).expect("concat");
    assert!(batch.num_rows() >= 2, "the fixture has two fields to alias");
    let names = batch
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("field names");
    let duplicate_names = (0..batch.num_rows())
        .map(|_| names.value(0))
        .collect::<Vec<_>>();
    let mut columns = batch.columns().to_vec();
    columns[2] = Arc::new(StringArray::from(duplicate_names)) as ArrayRef;
    let tampered = RecordBatch::try_new(schema, columns).expect("duplicate-name batch");
    write_ipc_file(&fields_path, &tampered);
    let mut manifest = manifest_json(&fragments[0].0);
    refresh_manifest_entry(
        &fragments[0].0,
        &mut manifest,
        "fields.arrow",
        batch.num_rows() as u64,
    );

    match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { .. }) => {}
        Ok(_) => panic!("two same-named fields must not both vote in one aggregate column"),
        Err(other) => panic!("expected MalformedShardFragment, got {other:?}"),
    }
}

#[test]
fn merge_budget_charges_live_reduced_table_while_retaining_homes_row() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let configs = short_configs(dir.path(), 1);
    let reference = Fleet::from_buildings(configs.clone())
        .expect("fleet")
        .simulate(&report, 1, chunk(1))
        .expect("reference");
    let period_count = reference.homes[0].periods_folded;
    assert!(period_count > 0, "the diagnostic home enters the fold");
    let table: BTreeMap<i64, Vec<Option<f64>>> = (0..period_count)
        .map(|period| (period as i64, Vec::new()))
        .collect();
    let pending = crate::fold::reduced_table_retained_bytes(&table);
    let fold_growth = crate::fold::FleetFold::new(crate::fold::FoldRows::LocalClock)
        .projected_growth_bytes(0, 0.0, &[], &table)
        .expect("zero-field fold projection");
    let row = crate::fold::HomesTableRow::from_home_result(&reference.homes[0]);
    let retained = crate::fold::HomesRowBuilder::new().projected_bytes_after(&row);
    let required = retained.saturating_add(pending).saturating_add(fold_growth);

    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_sample_weights(vec![0.0])
        .expect("zero weight");
    let fragments = fragments_for(&fleet, &report, &dir.path().join("transient"), 1, 1, 1);
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    let err = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(MemoryBudget::new_with_charge(
                std::num::NonZeroU64::new(required - 1).expect("nonzero budget"),
                std::num::NonZeroU64::new(1).expect("nonzero charge"),
            )),
        )
        .expect_err("the live reduced table and retained homes row exceed the budget");
    match err {
        FleetError::MemoryBudgetExceeded {
            component: crate::memory::MemoryComponent::Results,
            home_index: Some(0),
            attempted_bytes,
            ..
        } => assert_eq!(attempted_bytes, required),
        other => panic!("expected transient Results refusal, got {other:?}"),
    }
}

#[test]
fn merge_budget_refuses_before_result_and_fitting_budget_is_bitwise_equal() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_status_fleet(dir.path());
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("budget"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    let unbudgeted = plan
        .merge_shards(&report, &fragments, FleetMergeOptions::new())
        .expect("unbudgeted merge");

    let tiny = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(1).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let err = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(tiny),
        )
        .expect_err("tiny budget refuses");
    assert!(
        matches!(
            err,
            FleetError::MemoryBudgetExceeded {
                component: crate::memory::MemoryComponent::Results,
                ..
            }
        ),
        "expected Results refusal, got {err:?}"
    );

    let fits = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(10_000_000).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let budgeted = plan
        .merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(fits),
        )
        .expect("fitting budget merges");
    assert_batches_bitwise_equal(
        &budgeted.aggregate,
        &unbudgeted.aggregate,
        "budget aggregate",
    );
    assert_batches_bitwise_equal(
        &budgeted.covered_weight,
        &unbudgeted.covered_weight,
        "budget covered_weight",
    );
    assert_batches_bitwise_equal(&budgeted.homes, &unbudgeted.homes, "budget homes");
}

#[cfg(target_os = "linux")]
#[test]
fn repeated_merge_success_read_error_and_budget_cycles_return_fds_to_baseline() {
    fn fd_count() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("proc fd directory")
            .count()
    }
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("cycle"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let broken = fragments_for(&fleet, &report, &dir.path().join("broken"), 2, 1, 1);
    let values_path = broken[0].0.join("values.arrow");
    let bytes = fs::read(&values_path).expect("values reads");
    fs::write(&values_path, &bytes[..bytes.len() / 2]).expect("truncated values writes");
    let mut broken_manifest = manifest_json(&broken[0].0);
    let row_count = manifest_row_count(&broken_manifest, "values.arrow");
    refresh_manifest_entry(
        &broken[0].0,
        &mut broken_manifest,
        "values.arrow",
        row_count,
    );
    let tiny = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(1).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let run_cycle = || {
        plan.merge_shards(&report, &fragments, FleetMergeOptions::new())
            .expect("merge succeeds");
        plan.merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(tiny),
        )
        .expect_err("budget refuses");
        match plan.merge_shards(&report, &broken, FleetMergeOptions::new()) {
            Err(FleetError::MalformedShardFragment { .. }) => {}
            other => panic!("truncated replay must fail, got {other:?}"),
        }
    };
    run_cycle();
    let baseline = fd_count();
    for _ in 0..3 {
        run_cycle();
    }
    assert_eq!(fd_count(), baseline, "file descriptors return to baseline");
}

#[cfg(target_os = "linux")]
#[test]
fn merge_budget_refusal_after_replay_starts_closes_readers_and_returns_fds() {
    fn fd_count() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("proc fd directory")
            .count()
    }
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet");
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("late"), 2, 1, 1);
    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    let merge_with = |max_bytes: u64| {
        plan.merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(MemoryBudget::new_with_charge(
                std::num::NonZeroU64::new(max_bytes).expect("nonzero"),
                std::num::NonZeroU64::new(1).expect("nonzero charge"),
            )),
        )
    };
    let mut low = 0u64;
    let mut high = 1u64;
    while merge_with(high).is_err() {
        low = high;
        high = high.saturating_mul(2);
        assert!(high < 10_000_000_000, "a generous merge budget fits");
    }
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if merge_with(middle).is_ok() {
            high = middle;
        } else {
            low = middle;
        }
    }
    let min_fit = high;
    assert!(
        matches!(
            merge_with(min_fit - 1),
            Err(FleetError::MemoryBudgetExceeded { .. })
        ),
        "one byte below the minimum fitting budget refuses"
    );
    merge_with(min_fit).expect("the minimum fitting budget merges");
    let baseline = fd_count();
    for _ in 0..3 {
        let _ = merge_with(min_fit - 1).expect_err("refusal");
        merge_with(min_fit).expect("success");
    }
    assert_eq!(fd_count(), baseline, "file descriptors return to baseline");
}

fn canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(true) => out.push_str("true"),
        serde_json::Value::Bool(false) => out.push_str("false"),
        serde_json::Value::Number(number) => out.push_str(&number.to_string()),
        serde_json::Value::String(string) => {
            out.push_str(&serde_json::to_string(string).expect("escape"));
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (position, key) in keys.into_iter().enumerate() {
                if position > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("escape"));
                out.push(':');
                canonical_json(map.get(key).expect("key"), out);
            }
            out.push('}');
        }
    }
}

fn report_digest(report: &FleetReport, offset_s: i32) -> String {
    let input = serde_json::json!({
        "fragment_format_version": 1,
        "declared_alignment": {"kind": "instant", "utc_offset_s": offset_s},
        "report": {
            "selection": serde_json::to_value(&report.selection).unwrap(),
            "frequency": serde_json::to_value(report.frequency).unwrap(),
            "health_policy": serde_json::to_value(&report.health_policy).unwrap(),
        }
    });
    let mut canonical = String::new();
    canonical_json(&input, &mut canonical);
    sha256_hex(canonical.as_bytes())
}

fn concat_ipc(path: &Path) -> RecordBatch {
    let file = fs::File::open(path).expect("open ipc");
    let reader = arrow::ipc::reader::FileReader::try_new(file, None).expect("reader");
    let schema = reader.schema();
    let batches: Vec<RecordBatch> = reader
        .collect::<std::result::Result<_, _>>()
        .expect("batches");
    arrow::compute::concat_batches(&schema, &batches).expect("concat")
}

fn tamper_field_enum_labels(fragment_dir: &Path, label_count: &str) {
    use arrow::array::{Array, ArrayRef, ListArray, StructArray};
    use arrow::buffer::OffsetBuffer;
    use arrow::datatypes::{DataType, Field, Fields, Schema};

    let fields_path = fragment_dir.join("fields.arrow");
    let batch = concat_ipc(&fields_path);
    let rows = batch.num_rows();
    assert!(rows > 0, "the fixture emits at least one field");
    let struct_fields = Fields::from(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("value", DataType::Utf8, false),
    ]);
    let keys = StringArray::from(vec!["enum_labels"; rows]);
    let values = StringArray::from(vec![label_count; rows]);
    let structs = StructArray::new(
        struct_fields.clone(),
        vec![Arc::new(keys) as ArrayRef, Arc::new(values) as ArrayRef],
        None,
    );
    let offsets = OffsetBuffer::from_lengths(vec![1usize; rows]);
    let item_field = Arc::new(Field::new("item", DataType::Struct(struct_fields), true));
    let metadata = ListArray::new(item_field, offsets, Arc::new(structs) as ArrayRef, None);
    let mut columns = batch.columns().to_vec();
    columns[4] = Arc::new(metadata) as ArrayRef;
    let schema = Schema::new(batch.schema().fields().clone());
    let tampered = RecordBatch::try_new(Arc::new(schema), columns).expect("tampered fields");
    write_ipc_file(&fields_path, &tampered);

    let values_path = fragment_dir.join("values.arrow");
    let vbatch = concat_ipc(&values_path);
    let vrows = vbatch.num_rows();
    let value_col = vbatch
        .column(3)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("Float64");
    let mut new_values = Vec::with_capacity(vrows);
    for row in 0..vrows {
        if row == 0 {
            new_values.push(Some(0.0));
        } else if value_col.is_null(row) {
            new_values.push(None);
        } else {
            new_values.push(Some(value_col.value(row)));
        }
    }
    let mut vcolumns = vbatch.columns().to_vec();
    vcolumns[3] = Arc::new(Float64Array::from(new_values)) as ArrayRef;
    let vschema = Schema::new(vbatch.schema().fields().clone());
    let vtampered = RecordBatch::try_new(Arc::new(vschema), vcolumns).expect("tampered values");
    write_ipc_file(&values_path, &vtampered);

    let mut manifest = manifest_json(fragment_dir);
    refresh_manifest_entry(fragment_dir, &mut manifest, "fields.arrow", rows as u64);
    refresh_manifest_entry(fragment_dir, &mut manifest, "values.arrow", vrows as u64);
}

#[test]
fn crafted_enum_labels_metadata_must_fail_closed_not_panic() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet");
    let report = short_report();
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    let budget = MemoryBudget::new(std::num::NonZeroU64::new(10_000_000).expect("nonzero"));
    for (position, label_count) in [usize::MAX.to_string(), "1000000".to_string()]
        .into_iter()
        .enumerate()
    {
        let fragment_dir = dir.path().join(format!("enum-{position}"));
        let spec = plan.ranges()[0].clone();
        fleet
            .simulate_to_fragment(
                &report,
                &fragment_dir,
                Some(spec),
                FleetSimulateOptions::new().with_chunk_size(chunk(4)),
            )
            .expect("fragment");
        tamper_field_enum_labels(&fragment_dir, &label_count);
        let fragments = vec![FragmentPath(fragment_dir)];
        match plan.merge_shards(
            &report,
            &fragments,
            FleetMergeOptions::new().with_memory_budget(budget),
        ) {
            Err(FleetError::MalformedShardFragment { .. }) => {}
            Ok(_) => panic!("tampered metadata must be rejected"),
            Err(other) => panic!("expected MalformedShardFragment, got {other:?}"),
        }
    }
}

#[test]
fn extreme_manifest_time_grid_with_annual_report_must_fail_closed_not_panic() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let offset = chrono::FixedOffset::east_opt(0).expect("zero offset");
    let fleet = Fleet::from_buildings(instant_window_configs(dir.path(), 1))
        .expect("fleet")
        .with_alignment(Alignment::Instant(offset));
    let report = short_report();
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    let spec = plan.ranges()[0].clone();
    let fragment_dir = dir.path().join("shard-0");
    fleet
        .simulate_to_fragment(
            &report,
            &fragment_dir,
            Some(spec),
            FleetSimulateOptions::new().with_chunk_size(chunk(4)),
        )
        .expect("fragment");
    let annual = FleetReport {
        selection: report.selection.clone(),
        frequency: hares_input::Frequency::Annual,
        health_policy: report.health_policy.clone(),
    };
    let huge = chrono::NaiveDate::from_ymd_opt(262142, 1, 1)
        .expect("max chrono year")
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp();
    let mut manifest = manifest_json(&fragment_dir);
    manifest["report_frequency"] = serde_json::to_value(hares_input::Frequency::Annual).unwrap();
    manifest["schema_digest"] = serde_json::json!(report_digest(&annual, 0));
    manifest["time_grid"]["min_start_utc_s"] = serde_json::json!(huge);
    manifest["time_grid"]["max_start_utc_s"] = serde_json::json!(huge);
    write_manifest_json(&fragment_dir, &manifest);
    let fragments = vec![FragmentPath(fragment_dir)];
    match plan.merge_shards(&annual, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { .. })
        | Err(FleetError::HeterogeneousTimeGrid { .. }) => {}
        Ok(_) => panic!("extreme time grid must be rejected"),
        Err(other) => panic!("expected a fail-closed error, got {other:?}"),
    }
}

#[test]
fn merge_rejects_unbounded_manifest_and_inconsistent_arrow_layouts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet");
    let report = short_report();
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    // Oversized manifest fails on its declared size before deserialization.
    let oversized = dir.path().join("oversized");
    let copy = fragments_for(&fleet, &report, &oversized, 1, 1, 1);
    fs::OpenOptions::new()
        .write(true)
        .open(copy[0].0.join("manifest.json"))
        .expect("manifest opens")
        .set_len(2 * 1024 * 1024)
        .expect("sparse manifest grows");
    match plan.merge_shards(&report, &copy, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { .. }) => {}
        other => panic!("expected MalformedShardFragment for oversized manifest, got {other:?}"),
    }

    // Huge declared footer length fails before Arrow allocates a footer.
    let footer_root = dir.path().join("footer");
    let footer_fragments = fragments_for(&fleet, &report, &footer_root, 1, 1, 1);
    let values_path = footer_fragments[0].0.join("values.arrow");
    let mut bytes = fs::read(&values_path).expect("values reads");
    let len = bytes.len();
    bytes[len - 10..len - 6].copy_from_slice(&i32::MAX.to_le_bytes());
    fs::write(&values_path, &bytes).expect("footer tamper writes");
    let mut manifest = manifest_json(&footer_fragments[0].0);
    let row_count = manifest_row_count(&manifest, "values.arrow");
    refresh_manifest_entry(
        &footer_fragments[0].0,
        &mut manifest,
        "values.arrow",
        row_count,
    );
    match plan.merge_shards(&report, &footer_fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { message }) => {
            assert!(message.contains("Arrow IPC"), "{message}");
        }
        other => panic!("expected MalformedShardFragment for footer bomb, got {other:?}"),
    }

    // A record-batch block whose declared body length crosses the footer is
    // rejected before FileReader allocates it.
    let block_root = dir.path().join("block");
    let block_fragments = fragments_for(&fleet, &report, &block_root, 1, 1, 1);
    let values_path = block_fragments[0].0.join("values.arrow");
    let mut bytes = fs::read(&values_path).expect("values reads");
    let len = bytes.len();
    let footer_len =
        i32::from_le_bytes(bytes[len - 10..len - 6].try_into().expect("four bytes")) as usize;
    let footer_start = len - 10 - footer_len;
    let footer = arrow::ipc::root_as_footer(&bytes[footer_start..len - 10]).expect("footer");
    let block = footer.recordBatches().expect("record blocks").get(0);
    let mut block_bytes = [0u8; 24];
    block_bytes[..8].copy_from_slice(&block.offset().to_le_bytes());
    block_bytes[8..12].copy_from_slice(&block.metaDataLength().to_le_bytes());
    block_bytes[16..24].copy_from_slice(&block.bodyLength().to_le_bytes());
    let position = bytes[footer_start..len - 10]
        .windows(24)
        .position(|window| window == block_bytes)
        .expect("block bytes are in the footer");
    let absolute = footer_start + position;
    bytes[absolute + 16..absolute + 24].copy_from_slice(&i64::MAX.to_le_bytes());
    fs::write(&values_path, &bytes).expect("block tamper writes");
    let mut manifest = manifest_json(&block_fragments[0].0);
    let row_count = manifest_row_count(&manifest, "values.arrow");
    refresh_manifest_entry(
        &block_fragments[0].0,
        &mut manifest,
        "values.arrow",
        row_count,
    );
    match plan.merge_shards(&report, &block_fragments, FleetMergeOptions::new()) {
        Err(FleetError::MalformedShardFragment { message }) => {
            assert!(message.contains("Arrow IPC"), "{message}");
        }
        other => panic!("expected MalformedShardFragment for block bomb, got {other:?}"),
    }
}

#[test]
fn merge_common_window_floors_on_declared_offset_and_attributes_global_reference() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");

    // +05:30 Hourly: window 07:00Z..08:00Z contains no whole local hour.
    let configs = instant_window_configs(dir.path(), 1);
    let expected_bldg = configs[0].settings.bldg_id;
    let offset = FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("offset");
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::Instant(offset));
    let report = short_report();
    let fragments = fragments_for(&fleet, &report, &dir.path().join("half-hour"), 1, 1, 1);
    let mut manifest = manifest_json(&fragments[0].0);
    let start = FixedOffset::east_opt(0)
        .expect("utc")
        .with_ymd_and_hms(2021, 1, 1, 7, 0, 0)
        .single()
        .expect("start")
        .timestamp();
    manifest["time_grid"]["min_start_utc_s"] = serde_json::json!(start);
    manifest["time_grid"]["max_start_utc_s"] = serde_json::json!(start);
    manifest["time_grid"]["duration_s"] = serde_json::json!(3600);
    write_manifest_json(&fragments[0].0, &manifest);
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    match plan.merge_shards(&report, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::HeterogeneousTimeGrid { bldg_id }) => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid for +05:30 hourly window, got {other:?}"),
    }

    // -07:00 Daily: a UTC-day window contains no whole -07:00 local day.
    let configs = instant_window_configs(dir.path(), 1);
    let expected_bldg = configs[0].settings.bldg_id;
    let offset = FixedOffset::west_opt(7 * 3600).expect("offset");
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet")
        .with_alignment(Alignment::Instant(offset));
    let fragments = fragments_for(&fleet, &report, &dir.path().join("west7"), 1, 1, 1);
    let daily = FleetReport {
        selection: report.selection.clone(),
        frequency: hares_input::Frequency::Daily,
        health_policy: report.health_policy.clone(),
    };
    let mut manifest = manifest_json(&fragments[0].0);
    let start = FixedOffset::east_opt(0)
        .expect("utc")
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("start")
        .timestamp();
    manifest["report_frequency"] = serde_json::to_value(hares_input::Frequency::Daily).unwrap();
    manifest["schema_digest"] = serde_json::json!(report_digest(&daily, -7 * 3600));
    manifest["time_grid"]["min_start_utc_s"] = serde_json::json!(start);
    manifest["time_grid"]["max_start_utc_s"] = serde_json::json!(start);
    manifest["time_grid"]["duration_s"] = serde_json::json!(86_400);
    write_manifest_json(&fragments[0].0, &manifest);
    match plan.merge_shards(&daily, &fragments, FleetMergeOptions::new()) {
        Err(FleetError::HeterogeneousTimeGrid { bldg_id }) => assert_eq!(bldg_id, expected_bldg),
        other => panic!("expected HeterogeneousTimeGrid for -07:00 daily window, got {other:?}"),
    }
}
