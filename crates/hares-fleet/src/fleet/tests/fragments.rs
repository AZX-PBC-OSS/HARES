//! Behavioral tests for `FleetResultSink`, `ArrowIpcFleetSink`,
//! `Fleet::simulate_to_sink`, and `Fleet::simulate_to_fragment`.

use super::*;
use crate::fleet::Result;
use crate::fleet::sink::ArrowIpcFleetSink;
use crate::{FleetHomeRecord, FleetResultSink, FleetShardPlan, MemoryBudget};
use arrow::ipc::reader::FileReader;
use sha2::{Digest, Sha256};

fn read_ipc(path: &Path) -> (arrow::datatypes::SchemaRef, Vec<RecordBatch>) {
    let file = fs::File::open(path).unwrap_or_else(|err| panic!("open {}: {err}", path.display()));
    let reader = FileReader::try_new(file, None)
        .unwrap_or_else(|err| panic!("read IPC {}: {err}", path.display()));
    let schema = reader.schema();
    let batches = reader
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap_or_else(|err| panic!("iterate IPC {}: {err}", path.display()));
    (schema, batches)
}

fn read_batches(path: &Path) -> Vec<RecordBatch> {
    read_ipc(path).1
}

fn manifest_of(directory: &Path) -> serde_json::Value {
    let text = fs::read_to_string(directory.join("manifest.json")).expect("manifest.json reads");
    serde_json::from_str(&text).expect("manifest.json parses as JSON")
}

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).expect("fragment file reads");
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn canonical_digest_for_selection(selection_json: &str) -> String {
    let canonical = format!(
        "{{\"declared_alignment\":{{\"kind\":\"undeclared\"}},\"fragment_format_version\":1,\
         \"report\":{{\"frequency\":\"hourly\",\"health_policy\":{{\"max_clamped_actions\":null,\
         \"max_curve_index_clamps\":null,\"max_port_rollbacks\":null,\
         \"max_rejected_control_signals\":null,\"require_warmup_convergence\":false}},\
         \"selection\":{selection_json}}}}}"
    );
    let digest: [u8; 32] = Sha256::digest(canonical.as_bytes()).into();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Default)]
struct RecordingSink {
    events: Vec<String>,
    entered: Vec<(usize, i64, bool, Option<String>)>,
    aggregate: Option<(RecordBatch, RecordBatch)>,
    finish_called: bool,
    accounted: u64,
    accounted_after_first_home: Option<u64>,
    accounted_after_aggregate: Option<u64>,
    fail_on_home: Option<usize>,
}

impl FleetResultSink for RecordingSink {
    fn on_home(&mut self, home: FleetHomeRecord<'_>) -> Result<()> {
        self.events.push(format!("home:{}", home.home_index));
        self.entered.push((
            home.home_index,
            home.bldg_id,
            home.entered_fold,
            home.reason().map(str::to_string),
        ));
        if self.entered.len() == 1
            && let Some(accounted) = self.accounted_after_first_home
        {
            self.accounted = accounted;
        }
        if self.fail_on_home == Some(home.home_index) {
            return Err(FleetError::FleetSink {
                operation: "test sink",
                source: Box::new(std::io::Error::other("injected sink abort")),
            });
        }
        Ok(())
    }

    fn on_aggregate(
        &mut self,
        aggregate: &RecordBatch,
        covered_weight: &RecordBatch,
    ) -> Result<()> {
        self.events.push("aggregate".to_string());
        self.aggregate = Some((aggregate.clone(), covered_weight.clone()));
        if let Some(accounted) = self.accounted_after_aggregate {
            self.accounted = accounted;
        }
        Ok(())
    }

    fn accounted_bytes(&self) -> u64 {
        self.accounted
    }

    fn finish(&mut self) -> Result<()> {
        self.events.push("finish".to_string());
        self.finish_called = true;
        Ok(())
    }
}

#[test]
fn options_carry_home_index_offset_and_raise_on_failure() {
    let options = FleetSimulateOptions::new();
    assert_eq!(options.home_index_offset, None);
    assert!(!options.raise_on_failure);
    let options = options
        .with_home_index_offset(7)
        .with_raise_on_failure(true);
    assert_eq!(options.home_index_offset, Some(7));
    assert!(options.raise_on_failure);
}

#[test]
fn simulate_to_sink_delivers_homes_aggregate_finish_and_summary_in_order() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 3)).expect("fleet construction");
    let report = short_report();
    let reference = fleet
        .simulate(&report, 1, chunk(64))
        .expect("reference simulate");

    let mut sink = RecordingSink {
        accounted: 1_234,
        ..RecordingSink::default()
    };
    let summary = fleet
        .simulate_to_sink(
            &report,
            FleetSimulateOptions::new()
                .with_threads(2)
                .with_chunk_size(chunk(1)),
            &mut sink,
        )
        .expect("the streaming run completes");

    assert_eq!(
        sink.events,
        ["home:0", "home:1", "home:2", "aggregate", "finish"]
    );
    assert_eq!(
        sink.entered
            .iter()
            .map(|(index, bldg, entered, reason)| (*index, *bldg, *entered, reason.clone()))
            .collect::<Vec<_>>(),
        vec![(0, 1, true, None), (1, 2, true, None), (2, 3, true, None)]
    );
    let (aggregate, covered_weight) = sink.aggregate.expect("aggregate delivered");
    assert_batches_bitwise_equal(&aggregate, &reference.aggregate, "sink aggregate");
    assert_batches_bitwise_equal(
        &covered_weight,
        &reference.covered_weight,
        "sink covered_weight",
    );
    assert!(sink.finish_called);
    assert_eq!(summary.homes, 3);
    assert_eq!(summary.n_succeeded, 3);
    assert_eq!(summary.n_degraded, 0);
    assert_eq!(summary.n_failed, 0);
    assert_eq!(summary.effective_chunk_size, 1);
    assert_eq!(summary.peak_live_home_results, 1);
    let usage = summary.memory_usage;
    assert_eq!(usage.homes, 3);
    assert_eq!(usage.live_home_count, 0);
    assert_eq!(usage.shared_input_bytes, 0);
    assert_eq!(usage.live_home_bytes, 0);
    assert_eq!(usage.fold_bytes, 0);
    assert_eq!(usage.checkpoint_bytes, 0);
    assert!(!usage.has_unestimated_shared);
    assert_eq!(usage.budget_bytes, None);
    assert_eq!(usage.fixed_reserve_bytes, 0);
    assert_eq!(usage.result_bytes, 1_234);
    assert_eq!(usage.accounted_bytes, 1_234);
    assert!(
        usage.process_memory.source == "linux-proc-status"
            || usage.process_memory.source == "unavailable"
    );
}

#[test]
fn simulate_to_sink_aborts_before_aggregate_and_finish_on_sink_error() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 3)).expect("fleet construction");
    let mut sink = RecordingSink {
        fail_on_home: Some(1),
        ..RecordingSink::default()
    };
    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new().with_chunk_size(chunk(1)),
            &mut sink,
        )
        .expect_err("the sink abort fails the run");
    match err {
        FleetError::FleetSink { operation, .. } => assert_eq!(operation, "test sink"),
        other => panic!("expected FleetSink, got {other:?}"),
    }
    assert_eq!(sink.events, ["home:0", "home:1"]);
    assert!(sink.aggregate.is_none());
    assert!(!sink.finish_called);
}

#[test]
fn simulate_to_sink_zero_weight_returns_stream_error_before_raise_without_aggregate() {
    let _exclusive = exclusive();
    let fleet = Fleet::from_buildings(build_missing_configs(2)).expect("fleet construction");
    let mut sink = RecordingSink::default();
    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_raise_on_failure(true),
            &mut sink,
        )
        .expect_err("zero covered weight returns the stream error");
    match err {
        FleetError::NoCoveredWeightStream {
            ok,
            degraded,
            failed,
        } => assert_eq!((ok, degraded, failed), (0, 0, 2)),
        other => panic!("expected NoCoveredWeightStream, got {other:?}"),
    }
    assert_eq!(sink.events, ["home:0", "home:1"]);
    assert!(sink.aggregate.is_none());
    assert!(!sink.finish_called);
    assert!(
        sink.entered
            .iter()
            .all(|(_, _, entered, reason)| !entered && reason.is_some())
    );
}

fn mixed_good_and_failed_fleet(dir: &Path) -> Fleet {
    let good = short_configs(dir, 1).pop().expect("one valid config");
    let bad = build_missing_configs(2).pop().expect("one missing config");
    Fleet::from_buildings(vec![good, bad]).expect("fleet construction")
}

#[test]
fn simulate_to_sink_raise_on_failure_returns_failures_before_aggregate() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_good_and_failed_fleet(dir.path());
    let mut sink = RecordingSink::default();
    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_raise_on_failure(true),
            &mut sink,
        )
        .expect_err("failed homes raise");
    match err {
        FleetError::FleetRunFailures { failures } => {
            assert_eq!(failures.len(), 1);
            assert!(failures[0].starts_with("home 2: "), "{}", failures[0]);
        }
        other => panic!("expected FleetRunFailures, got {other:?}"),
    }
    assert_eq!(sink.events, ["home:0", "home:1"]);
    assert!(sink.aggregate.is_none());
    assert!(!sink.finish_called);
}

#[test]
fn degraded_home_is_not_a_raise_on_failure_failure() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    let unread = degraded_schedule(&dir.path().join("unread_schedule.csv"));
    configs[1].schedule = Some(InputSource::Path(unread));
    let fleet = Fleet::from_buildings(configs).expect("fleet construction");
    let mut sink = RecordingSink::default();
    let summary = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_raise_on_failure(true),
            &mut sink,
        )
        .expect("a degraded home is not a failure");
    assert_eq!(summary.n_succeeded, 1);
    assert_eq!(summary.n_degraded, 1);
    assert_eq!(summary.n_failed, 0);
    assert!(sink.finish_called);
    assert!(
        sink.entered[1]
            .3
            .as_deref()
            .is_some_and(|reason| reason.contains("unread_load"))
    );
}

#[test]
fn fragment_publishes_canonical_files_manifest_hashes_and_schema_digest() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    configs[0].settings.sim_config.metrics = true;
    let fleet = Fleet::from_buildings(configs).expect("fleet construction");
    let report = short_report();
    let reference = fleet
        .simulate(&report, 1, chunk(64))
        .expect("reference simulate");
    let fragment_dir = dir.path().join("fragment");
    let summary = fleet
        .simulate_to_fragment(
            &report,
            &fragment_dir,
            None,
            FleetSimulateOptions::new().with_chunk_size(chunk(1)),
        )
        .expect("fragment publishes");
    assert_eq!(summary.homes, 2);
    assert_eq!(summary.n_succeeded, 2);
    assert_eq!(summary.effective_chunk_size, 1);
    assert_eq!(summary.memory_usage.result_bytes, 0);

    let manifest = manifest_of(&fragment_dir);
    assert_eq!(manifest["format_version"], 1);
    assert_eq!(manifest["shard_index"], 0);
    assert_eq!(manifest["shard_count"], 1);
    assert_eq!(manifest["first_home"], 0);
    assert_eq!(manifest["home_count"], 2);
    assert_eq!(manifest["chunk_size"], 1);
    assert_eq!(manifest["report_frequency"], "hourly");
    assert_eq!(manifest["declared_alignment"]["kind"], "undeclared");
    assert_eq!(manifest["fold_rows"]["kind"], "instant");
    assert_eq!(manifest["fold_rows"]["utc_offset_s"], -25_200);
    assert_eq!(manifest["time_grid"]["alignment_kind"], "implicit");
    assert_eq!(manifest["time_grid"]["duration_s"], 1_800);
    assert_eq!(manifest["time_grid"]["time_res_s"], 1_800);
    assert_eq!(
        manifest["time_grid"]["naive_start_ms"],
        1_609_459_200_000_i64
    );
    assert_eq!(manifest["time_grid"]["reference_bldg_id"], 1);
    assert!(manifest["time_grid"].get("min_start_utc_s").is_none());
    assert!(manifest["time_grid"].get("max_start_utc_s").is_none());
    assert_eq!(manifest["resolved_offsets_s"], serde_json::json!([-25_200]));
    assert_eq!(manifest["selection_matched_names"], serde_json::json!([]));
    assert_eq!(manifest["selection_pattern_matched"], false);
    assert_eq!(manifest["complete"], true);
    assert_eq!(
        manifest["schema_digest"],
        canonical_digest_for_selection("{\"verbosity\":0}")
    );

    let files = manifest["files"].as_array().expect("files array");
    let paths: Vec<&str> = files
        .iter()
        .map(|entry| entry["path"].as_str().expect("file path"))
        .collect();
    assert_eq!(
        paths,
        vec![
            "aggregate.arrow",
            "covered_weight.arrow",
            "fields.arrow",
            "homes.arrow",
            "periods.arrow",
            "values.arrow",
        ]
    );
    for entry in files {
        let name = entry["path"].as_str().expect("file path");
        let path = fragment_dir.join(name);
        let bytes = fs::read(&path).expect("listed file exists");
        assert_eq!(entry["byte_len"], bytes.len() as u64, "{name} byte_len");
        assert_eq!(entry["sha256"], sha256_file(&path), "{name} sha256");
        let (_, batches) = read_ipc(&path);
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(entry["row_count"], rows as u64, "{name} row_count");
    }

    let aggregate_batches = read_batches(&fragment_dir.join("aggregate.arrow"));
    assert_eq!(aggregate_batches.len(), 1);
    assert_batches_bitwise_equal(
        &aggregate_batches[0],
        &reference.aggregate,
        "fragment aggregate",
    );
    let covered_batches = read_batches(&fragment_dir.join("covered_weight.arrow"));
    assert_eq!(covered_batches.len(), 1);
    assert_batches_bitwise_equal(
        &covered_batches[0],
        &reference.covered_weight,
        "fragment covered_weight",
    );

    let (homes_schema, homes_batches) = read_ipc(&fragment_dir.join("homes.arrow"));
    let names: Vec<&str> = homes_schema
        .fields()
        .iter()
        .map(|field| field.name().as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "home_index",
            "bldg_id",
            "weight",
            "status",
            "reason",
            "steps",
            "entered_fold",
            "has_metrics",
            "total_energy_kwh",
            "peak_power_kw",
            "has_health",
            "health_port_rollbacks",
            "health_rejected_control_signals",
            "health_clamped_actions",
            "health_curve_index_clamps",
            "health_fluid_payload_absences",
            "health_evicted_actors",
            "health_cross_tier_deadband_events",
            "health_ideal_capacity_unsolved_steps",
            "health_discarded_state_energy_wh",
        ]
    );
    let homes: Vec<&RecordBatch> = homes_batches.iter().collect();
    let total_homes: usize = homes.iter().map(|batch| batch.num_rows()).sum();
    assert_eq!(total_homes, 2);
    let home_rows: Vec<RecordBatch> = homes.iter().map(|batch| (*batch).clone()).collect();
    let homes_concat =
        arrow::compute::concat_batches(&homes_schema, &home_rows).expect("concat homes");
    let statuses = homes_concat
        .column_by_name("status")
        .expect("status column")
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("status Utf8");
    assert_eq!(statuses.value(0), "ok");
    assert_eq!(statuses.value(1), "ok");
    let has_metrics = homes_concat
        .column_by_name("has_metrics")
        .expect("has_metrics")
        .as_any()
        .downcast_ref::<arrow::array::BooleanArray>()
        .expect("Boolean");
    assert!(has_metrics.value(0));
    assert!(!has_metrics.value(1));
    let total_energy = homes_concat
        .column_by_name("total_energy_kwh")
        .expect("total_energy")
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("Float64");
    assert!(!total_energy.is_null(0));
    assert!(total_energy.is_null(1));

    let entries: Vec<String> = fs::read_dir(&fragment_dir)
        .expect("fragment directory reads")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    let mut entries = entries;
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "aggregate.arrow",
            "covered_weight.arrow",
            "fields.arrow",
            "homes.arrow",
            "manifest.json",
            "periods.arrow",
            "values.arrow",
        ],
        "no temporary files or partial outputs remain"
    );
}

#[test]
fn fragment_preserves_periods_for_a_zero_field_folded_home() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let fragment_dir = dir.path().join("zero-fields");

    fleet
        .simulate_to_fragment(&report, &fragment_dir, None, FleetSimulateOptions::new())
        .expect("a zero-field folded home publishes");

    let field_rows: usize = read_batches(&fragment_dir.join("fields.arrow"))
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    let value_rows: usize = read_batches(&fragment_dir.join("values.arrow"))
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    let period_batches = read_batches(&fragment_dir.join("periods.arrow"));
    let periods = arrow::compute::concat_batches(
        &read_ipc(&fragment_dir.join("periods.arrow")).0,
        &period_batches,
    )
    .expect("concat periods");
    let period_keys = periods
        .column_by_name("period_key_s")
        .expect("period_key_s")
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .expect("Int64 period keys");
    assert_eq!(field_rows, 0);
    assert_eq!(value_rows, 0);
    assert!(periods.num_rows() > 0, "the folded home keeps its buckets");
    assert!(
        period_keys
            .values()
            .windows(2)
            .all(|pair| pair[0] < pair[1]),
        "period keys are unique and ascending"
    );
}

#[test]
fn fragment_all_selection_variants_produce_canonical_schema_digests() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let cases = [
        (
            hares_input::Selection::Verbosity(0),
            "{\"verbosity\":0}",
            false,
            Vec::<String>::new(),
        ),
        (
            hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
            "{\"named\":[\"Total Electric Power (kW)\"]}",
            false,
            vec!["Total Electric Power (kW)".to_string()],
        ),
        (
            hares_input::Selection::Pattern("Total*".to_string()),
            "{\"pattern\":\"Total*\"}",
            true,
            Vec::new(),
        ),
        (
            hares_input::Selection::Diagnostics,
            "\"diagnostics\"",
            false,
            Vec::new(),
        ),
    ];
    for (index, (selection, selection_json, pattern_matched, matched_names)) in
        cases.into_iter().enumerate()
    {
        let report = FleetReport {
            selection,
            frequency: hares_input::Frequency::Hourly,
            health_policy: hares_input::HealthPolicy::default(),
        };
        let fragment_dir = dir.path().join(format!("fragment-{index}"));
        fleet
            .simulate_to_fragment(
                &report,
                &fragment_dir,
                None,
                FleetSimulateOptions::new().with_chunk_size(chunk(64)),
            )
            .unwrap_or_else(|err| panic!("selection {index} publishes: {err}"));
        let manifest = manifest_of(&fragment_dir);
        assert_eq!(
            manifest["schema_digest"],
            canonical_digest_for_selection(selection_json),
            "selection {index} digest"
        );
        assert_eq!(manifest["selection_pattern_matched"], pattern_matched);
        assert_eq!(
            manifest["selection_matched_names"],
            serde_json::json!(matched_names),
            "selection {index} matched names"
        );
    }
}

#[test]
fn fragment_records_instant_and_local_clock_alignment_metadata_and_offset_indices() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = short_configs(dir.path(), 2);
    for config in &mut configs {
        // `start_time` is local wall-clock digits; its carried offset is
        // deliberately unrelated to the resolved site offset.
        let naive = config.settings.sim_config.start_time.naive_local();
        config.settings.sim_config.start_time = FixedOffset::east_opt(0)
            .expect("zero offset")
            .from_utc_datetime(&naive);
    }
    let fleet = Fleet::from_buildings(configs)
        .expect("fleet construction")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("zero offset"),
        ));
    let instant_dir = dir.path().join("instant");
    let instant_report = FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::RunPeriod,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let summary = fleet
        .simulate_to_fragment(
            &instant_report,
            &instant_dir,
            None,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(64))
                .with_home_index_offset(5),
        )
        .expect("instant fragment publishes");
    assert_eq!(summary.homes, 2);
    let manifest = manifest_of(&instant_dir);
    assert_eq!(manifest["declared_alignment"]["kind"], "instant");
    assert_eq!(manifest["declared_alignment"]["utc_offset_s"], 0);
    assert_eq!(manifest["fold_rows"]["kind"], "instant");
    assert_eq!(manifest["fold_rows"]["utc_offset_s"], 0);
    assert_eq!(manifest["time_grid"]["alignment_kind"], "instant");
    assert_eq!(manifest["time_grid"]["min_start_utc_s"], 1_609_484_400_i64);
    assert_eq!(manifest["time_grid"]["max_start_utc_s"], 1_609_484_400_i64);
    assert!(manifest["time_grid"].get("naive_start_ms").is_none());
    assert_eq!(manifest["first_home"], 5);
    assert_eq!(manifest["home_count"], 2);
    let (_, homes_batches) = read_ipc(&instant_dir.join("homes.arrow"));
    let homes = arrow::compute::concat_batches(
        &read_ipc(&instant_dir.join("homes.arrow")).0,
        &homes_batches,
    )
    .expect("concat homes");
    let indices = homes
        .column_by_name("home_index")
        .expect("home_index")
        .as_any()
        .downcast_ref::<arrow::array::UInt64Array>()
        .expect("UInt64");
    assert_eq!(indices.values(), &[5, 6]);

    let local = Fleet::from_buildings(short_configs(dir.path(), 1))
        .expect("fleet construction")
        .with_alignment(Alignment::LocalClock);
    let local_dir = dir.path().join("local");
    local
        .simulate_to_fragment(
            &short_report(),
            &local_dir,
            None,
            FleetSimulateOptions::new().with_chunk_size(chunk(64)),
        )
        .expect("local-clock fragment publishes");
    let manifest = manifest_of(&local_dir);
    assert_eq!(manifest["declared_alignment"]["kind"], "local_clock");
    assert_eq!(manifest["fold_rows"]["kind"], "local_clock");
    assert_eq!(manifest["time_grid"]["alignment_kind"], "local_clock");
    assert_eq!(
        manifest["time_grid"]["naive_start_ms"],
        1_609_459_200_000_i64
    );
    assert!(manifest["time_grid"].get("min_start_utc_s").is_none());
    assert!(manifest["time_grid"].get("max_start_utc_s").is_none());
}

#[test]
fn fragment_all_shapes_publish_at_zero_weight_and_preserve_status_counts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let failed_fleet = Fleet::from_buildings(build_missing_configs(2)).expect("fleet");
    let unsharded = dir.path().join("failed-unsharded");
    let summary = failed_fleet
        .simulate_to_fragment(
            &short_report(),
            &unsharded,
            None,
            FleetSimulateOptions::new().with_chunk_size(chunk(1)),
        )
        .expect("zero-weight unsharded fragment publishes");
    assert_eq!(summary.n_succeeded, 0);
    assert_eq!(summary.n_failed, 2);
    let manifest = manifest_of(&unsharded);
    assert_eq!(manifest["complete"], true);
    for file in ["aggregate.arrow", "covered_weight.arrow"] {
        let batches = read_batches(&unsharded.join(file));
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(rows, 0, "{file} publishes schema-preserving zero rows");
        assert_eq!(batches[0].num_columns(), 1, "{file} keeps the Time schema");
    }
    let (_, homes_batches) = read_ipc(&unsharded.join("homes.arrow"));
    let homes_rows: usize = homes_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(homes_rows, 2);

    let one_shard_plan = FleetShardPlan::contiguous(2, 1).expect("plan");
    let one_shard = dir.path().join("failed-one-shard");
    let sliced = failed_fleet
        .shard(&one_shard_plan.ranges()[0])
        .expect("shard");
    let summary = sliced
        .simulate_to_fragment(
            &short_report(),
            &one_shard,
            Some(one_shard_plan.ranges()[0].clone()),
            FleetSimulateOptions::new().with_chunk_size(chunk(1)),
        )
        .expect("zero-weight single-shard fragment publishes");
    assert_eq!(summary.n_failed, 2);
    assert_eq!(manifest_of(&one_shard)["shard_count"], 1);

    let two_shard_plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    for spec in two_shard_plan.ranges() {
        let target = dir
            .path()
            .join(format!("failed-shard-{}", spec.shard_index()));
        let sliced = failed_fleet.shard(spec).expect("shard");
        let summary = sliced
            .simulate_to_fragment(
                &short_report(),
                &target,
                Some(spec.clone()),
                FleetSimulateOptions::new().with_chunk_size(chunk(1)),
            )
            .expect("zero-weight multi-shard fragment publishes");
        assert_eq!(summary.n_succeeded, 0);
        assert_eq!(summary.n_failed, 1);
        let manifest = manifest_of(&target);
        assert_eq!(manifest["shard_index"], spec.shard_index());
        assert_eq!(manifest["shard_count"], 2);
        assert_eq!(manifest["first_home"], spec.home_range().start);
        assert_eq!(manifest["home_count"], 1);
        assert_eq!(manifest["complete"], true);
    }

    let zero_weight_ok = dir.path().join("zero-weight-ok");
    let zero_weight_fleet = Fleet::from_buildings(short_configs(dir.path(), 2))
        .expect("fleet construction")
        .with_sample_weights(vec![0.0, 0.0])
        .expect("zero weights are valid");
    let summary = zero_weight_fleet
        .simulate_to_fragment(
            &short_report(),
            &zero_weight_ok,
            None,
            FleetSimulateOptions::new().with_chunk_size(chunk(1)),
        )
        .expect("zero-weight ok fragment publishes");
    assert_eq!(summary.n_succeeded, 2);
    assert_eq!(summary.n_failed, 0);
    let manifest = manifest_of(&zero_weight_ok);
    assert_eq!(manifest["complete"], true);
    for file in ["aggregate.arrow", "covered_weight.arrow"] {
        let batches = read_batches(&zero_weight_ok.join(file));
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(rows, 0, "{file} has zero rows at zero weight");
        assert!(
            batches[0].num_columns() > 1,
            "{file} keeps the folded columns in its schema"
        );
    }
}

#[test]
fn fragment_raise_on_failure_fails_closed_before_publication() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_good_and_failed_fleet(dir.path());
    let target = dir.path().join("raised");
    let err = fleet
        .simulate_to_fragment(
            &short_report(),
            &target,
            None,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_raise_on_failure(true),
        )
        .expect_err("failed homes raise");
    match err {
        FleetError::FleetRunFailures { failures } => {
            assert_eq!(failures.len(), 1);
            assert!(failures[0].starts_with("home 2: "), "{}", failures[0]);
        }
        other => panic!("expected FleetRunFailures, got {other:?}"),
    }
    assert!(!target.exists(), "no partial fragment directory remains");
}

#[test]
fn fragment_multi_shard_defers_unmatched_selection_to_coordinator() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet construction");
    let unmatched = FleetReport {
        selection: hares_input::Selection::Pattern("NoSuchVariable*".to_string()),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let unsharded = dir.path().join("unsharded");
    match fleet.simulate_to_fragment(&unmatched, &unsharded, None, FleetSimulateOptions::new()) {
        Err(FleetError::UnmatchedSelection { names }) => {
            assert_eq!(names, vec!["NoSuchVariable*".to_string()]);
        }
        Ok(_) => panic!("an unsharded unmatched selection must fail locally"),
        Err(other) => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    assert!(!unsharded.exists());

    let plan = FleetShardPlan::contiguous(2, 2).expect("plan");
    for spec in plan.ranges() {
        let target = dir.path().join(format!("shard-{}", spec.shard_index()));
        let sliced = fleet.shard(spec).expect("shard");
        sliced
            .simulate_to_fragment(
                &unmatched,
                &target,
                Some(spec.clone()),
                FleetSimulateOptions::new(),
            )
            .expect("a multi-shard producer defers the unmatched selection");
        let manifest = manifest_of(&target);
        assert_eq!(manifest["selection_pattern_matched"], false);
        assert_eq!(manifest["complete"], true);
    }
    let single_plan = FleetShardPlan::contiguous(2, 1).expect("plan");
    let one_shard = dir.path().join("one-shard");
    let sliced = fleet.shard(&single_plan.ranges()[0]).expect("shard");
    match sliced.simulate_to_fragment(
        &unmatched,
        &one_shard,
        Some(single_plan.ranges()[0].clone()),
        FleetSimulateOptions::new(),
    ) {
        Err(FleetError::UnmatchedSelection { names }) => {
            assert_eq!(names, vec!["NoSuchVariable*".to_string()]);
        }
        Ok(_) => panic!("a single-shard producer enforces unmatched selection locally"),
        Err(other) => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    assert!(!one_shard.exists());
}

#[test]
fn whole_fleet_sink_rejects_unmatched_selection_on_an_empty_fleet() {
    let fleet = Fleet::from_buildings(Vec::new()).expect("an empty fleet is representable");
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec!["missing".to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let mut sink = RecordingSink::default();

    let err = fleet
        .simulate_to_sink(&report, FleetSimulateOptions::new(), &mut sink)
        .expect_err("no home can satisfy the named selection");

    match err {
        FleetError::UnmatchedSelection { names } => {
            assert_eq!(names, vec!["missing".to_string()]);
        }
        other => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    assert!(sink.events.is_empty());
    assert!(!sink.finish_called);
}

#[test]
fn unsharded_fragment_rejects_unmatched_selection_on_an_empty_fleet() {
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(Vec::new()).expect("an empty fleet is representable");
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec!["missing".to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let target = dir.path().join("empty-unmatched");

    let err = fleet
        .simulate_to_fragment(&report, &target, None, FleetSimulateOptions::new())
        .expect_err("no home can satisfy the named selection");

    match err {
        FleetError::UnmatchedSelection { names } => {
            assert_eq!(names, vec!["missing".to_string()]);
        }
        other => panic!("expected UnmatchedSelection, got {other:?}"),
    }
    assert!(!target.exists());
}

#[test]
fn fragment_rejects_mismatched_sliced_fleet_and_offset() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let full = Fleet::from_buildings(short_configs(dir.path(), 3)).expect("fleet construction");
    let plan = FleetShardPlan::contiguous(3, 2).expect("plan");
    let spec = plan.ranges()[0].clone();
    let target = dir.path().join("wrong-slice");
    match full.simulate_to_fragment(
        &short_report(),
        &target,
        Some(spec.clone()),
        FleetSimulateOptions::new(),
    ) {
        Err(FleetError::InvalidShardPlan { .. }) => {}
        Ok(_) => panic!("an unsliced fleet must be rejected"),
        Err(other) => panic!("expected InvalidShardPlan, got {other:?}"),
    }
    assert!(!target.exists());

    let sliced = full.shard(&spec).expect("shard");
    let wrong_offset = dir.path().join("wrong-offset");
    match sliced.simulate_to_fragment(
        &short_report(),
        &wrong_offset,
        Some(spec.clone()),
        FleetSimulateOptions::new().with_home_index_offset(spec.home_range().start + 1),
    ) {
        Err(FleetError::InvalidShardPlan { .. }) => {}
        Ok(_) => panic!("a mismatched home_index_offset must be rejected"),
        Err(other) => panic!("expected InvalidShardPlan, got {other:?}"),
    }
    assert!(!wrong_offset.exists());
}

#[test]
fn fragment_existing_destination_and_unfinished_sink_fail_closed_and_clean_up() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let existing = dir.path().join("existing");
    fs::create_dir(&existing).expect("existing directory");
    fs::write(existing.join("marker.txt"), "keep").expect("marker writes");
    match fleet.simulate_to_fragment(
        &short_report(),
        &existing,
        None,
        FleetSimulateOptions::new(),
    ) {
        Err(FleetError::FleetSink { .. }) => {}
        Ok(_) => panic!("an existing destination must fail closed"),
        Err(other) => panic!("expected FleetSink, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(existing.join("marker.txt")).expect("marker reads"),
        "keep"
    );
    assert!(!existing.join("manifest.json").exists());

    let dropped = dir.path().join("dropped");
    {
        let _sink = ArrowIpcFleetSink::create(&dropped, None).expect("sink creates directory");
        assert!(dropped.exists());
    }
    assert!(
        !dropped.exists(),
        "dropping an unfinished sink removes its directory"
    );
}

#[cfg(unix)]
#[test]
fn fragment_unwritable_target_fails_closed_and_restores_permissions_for_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let parent = dir.path().join("readonly-parent");
    fs::create_dir(&parent).expect("parent directory");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).expect("readonly parent");
    let target = parent.join("fragment");
    let result =
        fleet.simulate_to_fragment(&short_report(), &target, None, FleetSimulateOptions::new());
    assert!(result.is_err(), "an unwritable target must fail closed");
    assert!(!target.exists());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).expect("restore parent");

    let readonly = dir.path().join("readonly-staging");
    {
        let _sink = ArrowIpcFleetSink::create(&readonly, None).expect("sink creates directory");
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555))
            .expect("readonly staging directory");
    }
    assert!(
        !readonly.exists(),
        "the staging guard restores write permission and removes an incomplete directory"
    );

    let mid_run = dir.path().join("mid-run-write-failure");
    let callback_target = mid_run.clone();
    let fleet = fleet.with_progress(move |done, total| {
        if done == total {
            fs::set_permissions(&callback_target, fs::Permissions::from_mode(0o555))
                .expect("make the active staging directory unwritable");
        }
    });
    let result =
        fleet.simulate_to_fragment(&short_report(), &mid_run, None, FleetSimulateOptions::new());
    if mid_run.exists() {
        fs::set_permissions(&mid_run, fs::Permissions::from_mode(0o755))
            .expect("restore mid-run directory permissions for diagnosis");
    }
    assert!(
        matches!(result, Err(FleetError::FleetSink { .. })),
        "opening the aggregate writer after the last home must fail: {result:?}"
    );
    assert!(
        !mid_run.exists(),
        "a mid-run producer I/O error removes the incomplete fragment"
    );
}

#[test]
fn sink_accounted_bytes_contributes_to_budget_and_summary() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let report = short_report();
    let budget = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(10_000_000).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let mut huge_sink = RecordingSink {
        accounted: u64::MAX,
        ..RecordingSink::default()
    };
    let err = fleet
        .simulate_to_sink(
            &report,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(budget),
            &mut huge_sink,
        )
        .expect_err("sink-reported bytes overflow the budget");
    assert!(
        matches!(
            err,
            FleetError::MemoryBudgetExceeded {
                component: crate::memory::MemoryComponent::Results,
                ..
            }
        ),
        "pre-chunk sink growth must be attributed to Results: {err:?}"
    );
    assert!(huge_sink.events.is_empty(), "refusal precedes any home run");

    let mut small_sink = RecordingSink {
        accounted: 4_096,
        ..RecordingSink::default()
    };
    let summary = fleet
        .simulate_to_sink(
            &report,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(budget.with_fixed_reserve(512)),
            &mut small_sink,
        )
        .expect("a fitting sink accounting runs");
    assert_eq!(summary.memory_usage.result_bytes, 4_096);
    assert_eq!(summary.memory_usage.budget_bytes, Some(10_000_000));
    assert_eq!(summary.memory_usage.fixed_reserve_bytes, 512);
    assert_eq!(small_sink.events.last().map(String::as_str), Some("finish"));
}

#[test]
fn sink_growth_on_the_final_home_is_checked_before_zero_weight_return() {
    let _exclusive = exclusive();
    let fleet = Fleet::from_buildings(build_missing_configs(1)).expect("fleet construction");
    let budget = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(10_000_000).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let mut sink = RecordingSink {
        accounted_after_first_home: Some(u64::MAX),
        ..RecordingSink::default()
    };

    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(budget),
            &mut sink,
        )
        .expect_err("the final chunk's sink growth exceeds the budget");

    assert!(
        matches!(
            err,
            FleetError::MemoryBudgetExceeded {
                component: crate::memory::MemoryComponent::Results,
                ..
            }
        ),
        "final sink retention must not escape behind NoCoveredWeightStream: {err:?}"
    );
}

#[test]
fn sink_growth_on_aggregate_is_checked_before_finish() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 1)).expect("fleet construction");
    let budget = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(10_000_000).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let mut sink = RecordingSink {
        accounted_after_aggregate: Some(u64::MAX),
        ..RecordingSink::default()
    };

    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_memory_budget(budget),
            &mut sink,
        )
        .expect_err("aggregate retention exceeds the budget");

    assert!(
        matches!(
            err,
            FleetError::MemoryBudgetExceeded {
                component: crate::memory::MemoryComponent::Results,
                ..
            }
        ),
        "aggregate retention must be admitted before finish: {err:?}"
    );
    assert!(!sink.finish_called);
}

#[test]
fn offset_budget_refusal_separates_global_home_index_from_admitted_count() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet construction");
    let budget = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(10_000_000).expect("nonzero"),
        std::num::NonZeroU64::new(1).expect("nonzero charge"),
    );
    let mut sink = RecordingSink {
        accounted_after_first_home: Some(10_000_000),
        ..RecordingSink::default()
    };

    let err = fleet
        .simulate_to_sink(
            &short_report(),
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_home_index_offset(2)
                .with_memory_budget(budget),
            &mut sink,
        )
        .expect_err("the second chunk exceeds the sink-adjusted budget");

    match err {
        FleetError::MemoryBudgetExceeded {
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(home_index, Some(3));
            assert_eq!(homes_admitted, 1);
        }
        other => panic!("expected MemoryBudgetExceeded, got {other:?}"),
    }
}

#[test]
fn opt_in_failure_string_growth_is_charged_to_the_results_budget() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let good = short_configs(dir.path(), 1)
        .pop()
        .expect("one valid config");
    let long_path = PathBuf::from(format!(
        "/nonexistent-hares-fleet-test/{}/weather.epw",
        "unreadable-segment/".repeat(100)
    ));
    let mut configs = vec![good];
    for index in 0..12 {
        let mut bad = build_missing_configs(2).pop().expect("one missing config");
        bad.settings.bldg_id = index + 2;
        bad.settings.sim_config.reports.clear();
        bad.weather = WeatherInput::Path(long_path.clone());
        bad.hpxml = InputSource::Path(long_path.clone());
        bad.schedule = Some(InputSource::Path(long_path.clone()));
        configs.push(bad);
    }
    let fleet = Fleet::from_buildings(configs).expect("fleet construction");
    let report = FleetReport {
        selection: hares_input::Selection::Diagnostics,
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let run = |max_bytes: u64, raise: bool| {
        let mut sink = RecordingSink::default();
        fleet
            .simulate_to_sink(
                &report,
                FleetSimulateOptions::new()
                    .with_chunk_size(chunk(1))
                    .with_raise_on_failure(raise)
                    .with_memory_budget(MemoryBudget::new_with_charge(
                        std::num::NonZeroU64::new(max_bytes).expect("nonzero"),
                        std::num::NonZeroU64::new(1).expect("nonzero charge"),
                    )),
                &mut sink,
            )
            .map(|summary| (summary, sink))
    };
    let mut low = 0u64;
    let mut high = 1u64;
    while run(high, false).is_err() {
        low = high;
        high = high.saturating_mul(2);
        assert!(high < 10_000_000_000, "a generous budget fits");
    }
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if run(middle, false).is_ok() {
            high = middle;
        } else {
            low = middle;
        }
    }
    let min_fit = high;
    let (summary, sink) = run(min_fit, false).expect("the minimum fitting budget runs");
    assert_eq!(summary.n_succeeded, 1);
    assert_eq!(summary.n_failed, 12);
    assert_eq!(sink.events.last().map(String::as_str), Some("finish"));

    let mut raised_sink = RecordingSink::default();
    let err = fleet
        .simulate_to_sink(
            &report,
            FleetSimulateOptions::new()
                .with_chunk_size(chunk(1))
                .with_raise_on_failure(true)
                .with_memory_budget(MemoryBudget::new_with_charge(
                    std::num::NonZeroU64::new(min_fit).expect("nonzero"),
                    std::num::NonZeroU64::new(1).expect("nonzero charge"),
                )),
            &mut raised_sink,
        )
        .expect_err("the failure strings no longer fit the minimum budget");
    match err {
        FleetError::MemoryBudgetExceeded {
            component, detail, ..
        } => {
            assert_eq!(component, crate::memory::MemoryComponent::Results);
            assert!(detail.contains("failure string"), "{detail}");
        }
        other => panic!("expected MemoryBudgetExceeded, got {other:?}"),
    }
    assert!(raised_sink.aggregate.is_none());
    assert!(!raised_sink.finish_called);
}

#[cfg(target_os = "linux")]
#[test]
fn repeated_fragment_success_error_and_drop_cycles_return_fds_to_baseline() {
    fn fd_count() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("proc fd directory")
            .count()
    }
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet construction");
    let mixed = mixed_good_and_failed_fleet(dir.path());
    let report = short_report();
    let run_cycle = || {
        let success = dir.path().join("cycle-success");
        let _ = fs::remove_dir_all(&success);
        fleet
            .simulate_to_fragment(&report, &success, None, FleetSimulateOptions::new())
            .expect("fragment publishes");
        let existing = dir.path().join("cycle-existing");
        fs::create_dir_all(&existing).expect("existing");
        let _ = fleet
            .simulate_to_fragment(&report, &existing, None, FleetSimulateOptions::new())
            .expect_err("existing destination fails");
        let dropped = dir.path().join("cycle-dropped");
        let _ = fs::remove_dir_all(&dropped);
        {
            let _sink = ArrowIpcFleetSink::create(&dropped, None).expect("create sink");
        }
        let aborted = dir.path().join("cycle-aborted");
        let _ = fs::remove_dir_all(&aborted);
        let _ = mixed
            .simulate_to_fragment(
                &report,
                &aborted,
                None,
                FleetSimulateOptions::new().with_raise_on_failure(true),
            )
            .expect_err("failed homes abort before publication");
        assert!(!aborted.exists());
    };
    // Warm up lazy process-global initialisation before taking the baseline.
    run_cycle();
    let baseline = fd_count();
    for _ in 0..3 {
        run_cycle();
    }
    assert_eq!(fd_count(), baseline, "file descriptors return to baseline");
    let success = dir.path().join("cycle-success");
    let mut entries: Vec<String> = fs::read_dir(&success)
        .expect("success directory reads")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "aggregate.arrow",
            "covered_weight.arrow",
            "fields.arrow",
            "homes.arrow",
            "manifest.json",
            "periods.arrow",
            "values.arrow",
        ],
        "no temporary files remain after repeated cycles"
    );
    assert!(!dir.path().join("cycle-dropped").exists());
}
