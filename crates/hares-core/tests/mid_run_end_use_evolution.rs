//! Mid-run roster mutations that introduce a previously absent end use keep
//! the active report schemas frozen while the hidden union producer row and
//! the metrics calculator evolve, checkpoints round-trip on a matching
//! roster/metrics layout, and stale observation plans fail closed.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use arrow::record_batch::RecordBatch;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_equipment::config::ConfigValue;
use hares_equipment::scheduled_load::ScheduledLoad;
use hares_equipment::{Equipment, EquipmentConfig};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_output::callback::{BatchCallback, BatchContext, CallbackError};
use hares_types::{BusId, EndUse};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn simulation_config(reports: &str, metrics: bool) -> SimulationConfig {
    SimulationConfig::from_toml(&format!(
        r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 7200
time_res = 900
warmup = "disabled"
master_seed = 0
output_chunk_size = 1
metrics = {metrics}
{reports}
"#
    ))
    .expect("simulation config parses")
}

fn dwelling(config: SimulationConfig) -> Dwelling {
    let root = project_root();
    let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(home.join("weather.epw")),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(config, None, 1, None),
    })
    .expect("fixture dwelling builds")
}

fn scheduled_load(
    dwelling: &Dwelling,
    name: &str,
    watts: f64,
    end_use: EndUse,
) -> Box<dyn Equipment> {
    let env = dwelling.latest_env().clone();
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), watts.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config = EquipmentConfig::raw(name.to_string(), "ScheduledLoad".to_string(), raw);
    let mut equipment = ScheduledLoad::new(config.clone(), end_use, "ScheduledLoad");
    equipment.init(&config, &env).expect("ScheduledLoad init");
    Box::new(equipment)
}

struct CollectingBatches {
    sink: Arc<Mutex<Vec<RecordBatch>>>,
}

impl BatchCallback for CollectingBatches {
    fn on_batch(
        &mut self,
        _ctx: &BatchContext<'_>,
        batch: &RecordBatch,
    ) -> Result<(), CallbackError> {
        self.sink.lock().expect("sink lock").push(batch.clone());
        Ok(())
    }
}

#[test]
fn frozen_reports_and_evolving_metrics_after_a_mid_run_new_end_use() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let parquet_path = tmp.path().join("frame.parquet");
    let reports = format!(
        r#"
[[reports]]
name = "memory"
selection = {{ verbosity = 3 }}
destination = "memory"

[[reports]]
name = "file"
selection = {{ verbosity = 3 }}
destination = {{ parquet = {{ path = "{}", overwrite = true }} }}

[[reports]]
name = "sink"
selection = {{ verbosity = 3 }}
destination = "callback"
"#,
        parquet_path.display()
    );
    let mut dwelling = dwelling(simulation_config(&reports, true));
    common::add_scheduled_load(
        &mut dwelling,
        "Baseline Load",
        400.0,
        BusId::MAIN,
        "Lighting",
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    dwelling
        .attach_callback(
            "sink",
            Box::new(CollectingBatches {
                sink: Arc::clone(&sink),
            }),
        )
        .expect("callback attaches");

    dwelling.step().expect("first step records a row");
    let batches_at_step_zero = dwelling.flushed_batches().to_vec();
    let schema_at_step_zero = batches_at_step_zero
        .first()
        .expect("the first step flushes a batch")
        .schema();
    assert!(
        !schema_at_step_zero
            .fields()
            .iter()
            .any(|field| field.name() == "Ceiling Fan End Use Electric Power (kW)"),
        "the ceiling-fan end-use column is absent before the fan equipment joins"
    );
    assert_eq!(
        sink.lock().expect("sink lock").len(),
        1,
        "the callback received the step-zero batch before the mutation"
    );

    dwelling
        .add_equipment(scheduled_load(
            &dwelling,
            "MidRun Fan Load",
            1_000.0,
            EndUse::CEILING_FAN,
        ))
        .expect("the ceiling-fan load joins after recording started");

    let result = dwelling.simulate().expect("the run finishes");
    let metrics = result.metrics.as_ref().expect("metrics were requested");

    let fan_energy = metrics
        .total_energy_kwh
        .per_end_use
        .get("ceiling_fan")
        .copied()
        .expect("the newly introduced end use appears in per_end_use");
    assert!(
        fan_energy > 0.0,
        "the ceiling-fan load's post-mutation energy is accounted, got {fan_energy}"
    );
    let sum: f64 = metrics.total_energy_kwh.per_end_use.values().copied().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
        "per_end_use must sum to net_energy_kwh: sum={sum}, net={net}, diff={}",
        sum - net
    );

    // 7200 s at 900 s resolution is eight steps: one before the mutation
    // and seven after it. A destination that stopped delivering after the
    // hidden-union extension would only have the step-zero row.
    let expected_rows = 8usize;
    let expected_callback_batches = 8usize;

    let final_memory = dwelling.flushed_batches();
    assert!(!final_memory.is_empty());
    let memory_rows: usize = final_memory.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(
        memory_rows, expected_rows,
        "the memory report delivered every pre- and post-mutation row"
    );
    for batch in final_memory {
        assert_eq!(
            batch.schema(),
            schema_at_step_zero,
            "every recorded memory batch keeps the step-zero Arrow schema verbatim"
        );
    }
    assert!(
        !schema_at_step_zero
            .fields()
            .iter()
            .any(|field| field.name() == "Ceiling Fan End Use Electric Power (kW)"),
        "the report schema never gains the hidden union column"
    );

    let parquet_file = std::fs::File::open(&parquet_path).expect("parquet file exists");
    let builder =
        parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(parquet_file)
            .expect("parquet opens");
    // The parquet Arrow reader publishes the full embedded schema on the
    // builder, including schema-level metadata such as `hares:utc_offset_s`;
    // it strips that schema-level map from each materialised batch while
    // preserving every field's type, nullability, and field metadata.
    let parquet_schema = builder.schema().clone();
    assert_eq!(
        parquet_schema, schema_at_step_zero,
        "the file report keeps the step-zero Arrow schema and metadata verbatim"
    );
    let reader = builder.build().expect("parquet reader");
    let parquet_batches: Vec<RecordBatch> = reader
        .collect::<Result<Vec<_>, _>>()
        .expect("every parquet batch decodes");
    assert!(
        !parquet_batches.is_empty(),
        "the file report delivered rows"
    );
    let parquet_rows: usize = parquet_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(
        parquet_rows, expected_rows,
        "the file report delivered every pre- and post-mutation row"
    );
    for batch in &parquet_batches {
        assert_eq!(
            batch.schema().fields(),
            parquet_schema.fields(),
            "every file report batch keeps the step-zero fields and field metadata verbatim"
        );
    }

    let callback_batches = sink.lock().expect("sink lock");
    assert_eq!(
        callback_batches.len(),
        expected_callback_batches,
        "the callback received one batch per step across the mutation"
    );
    let callback_rows: usize = callback_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(
        callback_rows, expected_rows,
        "the callback report delivered every pre- and post-mutation row"
    );
    for batch in callback_batches.iter() {
        assert_eq!(
            batch.schema(),
            schema_at_step_zero,
            "the callback report keeps the step-zero Arrow schema verbatim"
        );
    }
}

#[test]
fn reportless_metrics_evolve_across_successive_end_use_changes() {
    let mut dwelling = dwelling(simulation_config("", true));
    common::add_scheduled_load(
        &mut dwelling,
        "Baseline Load",
        400.0,
        BusId::MAIN,
        "Lighting",
    );
    dwelling.step().expect("first step records metrics");
    dwelling
        .add_equipment(scheduled_load(
            &dwelling,
            "MidRun Fan Load",
            1_000.0,
            EndUse::CEILING_FAN,
        ))
        .expect("the ceiling-fan end use joins");
    dwelling.step().expect("the fan accumulates energy");
    dwelling
        .remove_equipment("MidRun Fan Load")
        .expect("the fan leaves after contributing");
    dwelling
        .add_equipment(scheduled_load(
            &dwelling,
            "MidRun Dryer Load",
            2_000.0,
            EndUse::LAUNDRY,
        ))
        .expect("a different new end use joins after the removal");

    let result = dwelling.simulate().expect("the reportless run finishes");
    let metrics = result.metrics.as_ref().expect("metrics were requested");
    assert!(
        metrics.total_energy_kwh.per_end_use["ceiling_fan"] > 0.0,
        "removing the fan must not discard its historical energy"
    );
    assert!(
        metrics.total_energy_kwh.per_end_use["laundry"] > 0.0,
        "the dryer must accumulate through the second evolved plan"
    );
    let sum: f64 = metrics.total_energy_kwh.per_end_use.values().copied().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
        "successive evolved plans preserve the accounting identity: sum={sum}, net={net}"
    );
}

#[test]
fn stale_observation_plan_fails_closed_and_recompiles_after_roster_mutation() {
    let mut dwelling = dwelling(simulation_config(
        "\n[[reports]]\nname = \"memory\"\nselection = { verbosity = 2 }\ndestination = \"memory\"\n",
        false,
    ));
    common::add_scheduled_load(
        &mut dwelling,
        "Baseline Load",
        400.0,
        BusId::MAIN,
        "Lighting",
    );
    dwelling.step().expect("first step records a row");

    let fields = vec!["equipment_power[Baseline Load]".to_string()];
    let stale_plan = dwelling
        .observation_plan(&fields)
        .expect("the pre-mutation plan resolves");
    let mut out = [0.0_f64; 1];
    dwelling
        .observe_into(&stale_plan, &mut out)
        .expect("the pre-mutation plan reads the original load");
    assert_eq!(out[0], 400.0);

    dwelling
        .replace_equipment(
            "Baseline Load",
            scheduled_load(&dwelling, "Baseline Load", 800.0, EndUse::LIGHTING),
        )
        .expect("the replacement joins mid-run");
    let err = dwelling
        .observe_into(&stale_plan, &mut out)
        .expect_err("the stale plan must fail closed against the replaced id");
    let message = err.to_string();
    assert!(
        message.contains("Baseline Load") && message.contains("equipment_power"),
        "the refusal names the field and equipment: {message}"
    );

    dwelling.step().expect("a post-mutation step runs");
    let fresh_plan = dwelling
        .observation_plan(&fields)
        .expect("a recompiled plan resolves against the live roster");
    dwelling
        .observe_into(&fresh_plan, &mut out)
        .expect("the recompiled plan reads the replacement");
    assert_eq!(out[0], 800.0);
}

#[test]
fn checkpoint_round_trips_on_a_matching_evolved_layout_and_refuses_a_divergent_roster() {
    let memory_only = "\n[[reports]]\nname = \"memory\"\nselection = { verbosity = 2 }\ndestination = \"memory\"\n";
    let build_evolved = || {
        let mut dwelling = dwelling(simulation_config(memory_only, true));
        common::add_scheduled_load(
            &mut dwelling,
            "Baseline Load",
            400.0,
            BusId::MAIN,
            "Lighting",
        );
        dwelling
            .step()
            .expect("step before the ceiling-fan load joins");
        dwelling
            .add_equipment(scheduled_load(
                &dwelling,
                "MidRun Fan Load",
                1_000.0,
                EndUse::CEILING_FAN,
            ))
            .expect("the ceiling-fan load joins mid-run");
        dwelling.step().expect("a post-mutation step runs");
        dwelling.step().expect("a second post-mutation step runs");
        dwelling
    };

    let mut continuous = build_evolved();
    let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");

    let mut restored = build_evolved();
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("the checkpoint restores onto the matching evolved layout");
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("restored checkpoint saves"),
        checkpoint,
        "the checkpoint round-trips bitwise on a matching roster and metrics layout"
    );

    let continuous_result = continuous.finish().expect("continuous run finalises");
    let restored_result = restored.finish().expect("restored run finalises");
    assert_eq!(
        restored_result.metrics, continuous_result.metrics,
        "metrics finalise equal after the checkpoint round-trip"
    );

    let mut divergent = build_evolved();
    divergent
        .replace_equipment(
            "MidRun Fan Load",
            scheduled_load(&divergent, "MidRun Fan Load", 1_000.0, EndUse::CEILING_FAN),
        )
        .expect("the replacement joins with a fresh never-reused id");
    let err = divergent
        .load_checkpoint(checkpoint)
        .expect_err("a divergent roster must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("MidRun Fan Load") && message.contains("equipment id mismatch"),
        "the refusal names the divergent equipment and its identity: {message}"
    );
}
