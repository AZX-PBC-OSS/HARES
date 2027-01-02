//! Shared fixtures for the assembled fleet end-to-end tests.

#![allow(dead_code)]

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use arrow::record_batch::RecordBatch;
use hares_core::{DwellingConfig, DwellingSettings, SimulationConfig, StepResult};
use hares_fleet::{FleetReport, HomeStatus, MemoryBudget, SimError};
use hares_input::{DefaultsSource, Frequency, HealthPolicy, InputSource, Selection, WeatherInput};
use hares_types::ZoneId;

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// One short Fast-profile home over the committed BEopt example fixture, with
/// no own reports so the fleet report is the only report stream.
pub fn home_config(bldg_id: i64, metrics: bool) -> DwellingConfig {
    let root = repo_root();
    let mut sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2019-01-01T00:00:00-07:00"
duration = 3600
time_res = 900
warmup = "disabled"
physics_profile = "fast"
"#,
    )
    .expect("the assembled fixture TOML parses");
    sim_config.reports.clear();
    sim_config.metrics = metrics;
    DwellingConfig {
        hpxml: InputSource::Path(root.join("data/examples/BEopt_example.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, bldg_id, None),
        zone_manifest: None,
    }
}

pub fn home_configs(count: usize) -> Vec<DwellingConfig> {
    (0..count)
        .map(|index| home_config(index as i64 + 1, index == 0))
        .collect()
}

pub fn chunk(size: usize) -> NonZeroUsize {
    NonZeroUsize::new(size).expect("the chunk size is positive")
}

pub fn budget(max_bytes: u64) -> MemoryBudget {
    MemoryBudget::new(NonZeroU64::new(max_bytes).expect("the budget is positive"))
}

pub fn tiny_budget() -> MemoryBudget {
    budget(1)
}

pub fn hourly_report() -> FleetReport {
    FleetReport {
        selection: Selection::Verbosity(0),
        frequency: Frequency::Hourly,
        health_policy: HealthPolicy::default(),
    }
}

#[derive(Debug, PartialEq)]
pub enum StepBits {
    Ok(StepResultBits),
    Failed(String),
}

#[derive(Debug, PartialEq)]
pub struct StepResultBits {
    timestamp: chrono::NaiveDateTime,
    net_electric_power_w: u64,
    hvac_heating_w: u64,
    hvac_cooling_w: u64,
    gas_power_w: u64,
    zone_temperatures_c: Vec<(ZoneId, u64)>,
}

pub fn step_bits(result: &StepResult) -> StepResultBits {
    StepResultBits {
        timestamp: result.timestamp,
        net_electric_power_w: result.net_electric_power_w.to_bits(),
        hvac_heating_w: result.hvac_heating_w.to_bits(),
        hvac_cooling_w: result.hvac_cooling_w.to_bits(),
        gas_power_w: result.gas_power_w.to_bits(),
        zone_temperatures_c: result
            .zone_temperatures_c
            .iter()
            .map(|(zone, value)| (*zone, value.to_bits()))
            .collect(),
    }
}

pub fn step_batch_bits(results: Vec<std::result::Result<StepResult, SimError>>) -> Vec<StepBits> {
    results
        .into_iter()
        .map(|result| match result {
            Ok(result) => StepBits::Ok(step_bits(&result)),
            Err(err) => StepBits::Failed(err.to_string()),
        })
        .collect()
}

pub fn assert_batches_bitwise_equal(left: &RecordBatch, right: &RecordBatch, label: &str) {
    assert_eq!(
        left.num_columns(),
        right.num_columns(),
        "{label}: column count"
    );
    assert_eq!(left.num_rows(), right.num_rows(), "{label}: row count");
    for (slot, (a, b)) in left.columns().iter().zip(right.columns()).enumerate() {
        assert_eq!(
            left.schema_ref().field(slot),
            right.schema_ref().field(slot),
            "{label}: column {slot} field"
        );
        assert_eq!(
            a.to_data(),
            b.to_data(),
            "{label}: column {} ({slot}) differs",
            left.schema_ref().field(slot).name()
        );
    }
}

pub fn expected_fragment_files() -> Vec<String> {
    [
        "aggregate.arrow",
        "covered_weight.arrow",
        "fields.arrow",
        "homes.arrow",
        "manifest.json",
        "periods.arrow",
        "values.arrow",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

pub fn fragment_entries(directory: &std::path::Path) -> Vec<String> {
    let mut entries: Vec<String> = std::fs::read_dir(directory)
        .unwrap_or_else(|err| panic!("read {}: {err}", directory.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    entries.sort();
    entries
}

pub fn assert_merged_matches(
    merged: &hares_fleet::FleetMergedResult,
    reference: &hares_fleet::FleetResult,
    label: &str,
) {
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
