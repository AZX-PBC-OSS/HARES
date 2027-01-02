//! Env-gated 10k fleet scale measurement: one fresh process per workload.
//!
//! `HARES_FLEET_SCALE_10K_ONCE=1` runs three fresh `current_exe()` children
//! so each workload's process high-water mark belongs to that workload alone:
//! a budgeted streaming 10k accounted-budget run, a sharded 10k fragment
//! production run, and a coordinator-only merge of those fragments. Nothing
//! here asserts a wall-clock or RSS threshold; the printed values are recorded
//! in `docs/fleet-performance-measurements.md`.

use std::collections::BTreeMap;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use hares_core::DwellingConfig;
use hares_fleet::{
    Fleet, FleetMergeOptions, FleetReport, FleetShardPlan, FleetSimulateOptions, FragmentPath,
    MemoryBudget,
};
use hares_input::{Frequency, Selection};
use hares_types::process_memory;

use crate::common;

const HOMES: usize = 10_000;
const SHARDS: usize = 8;
const WORKERS: usize = 8;
const CHUNK_SIZE: usize = 64;
const BUDGET_BYTES: u64 = 512 * 1024 * 1024;
const PHASE_ENV: &str = "HARES_FLEET_SCALE_10K_PHASE";
const FRAGMENT_ROOT_ENV: &str = "HARES_FLEET_SCALE_10K_FRAGMENT_ROOT";

static SCALE_RAN: AtomicBool = AtomicBool::new(false);

/// Whether the 10k scale one-shot mode is requested.
pub fn scale_10k_mode() -> bool {
    std::env::var("HARES_FLEET_SCALE_10K_ONCE").is_ok()
}

/// Runs the requested scale phase once for this process.
pub fn run_scale_once() {
    if SCALE_RAN.swap(true, Ordering::SeqCst) {
        return;
    }
    match std::env::var(PHASE_ENV).ok().as_deref() {
        Some("stream") => run_stream_phase(),
        Some("fragments") => run_fragments_phase(),
        Some("merge") => run_merge_phase(),
        Some(other) => panic!("unknown {PHASE_ENV} value {other:?}"),
        None => run_parent(),
    }
}

fn run_parent() {
    let temp = tempfile::tempdir().expect("scale measurement directory");
    let fragment_root = temp.path().join("fragments");
    let exe = std::env::current_exe().expect("the bench binary's path");
    for phase in ["stream", "fragments", "merge"] {
        let status = Command::new(&exe)
            .env("HARES_FLEET_SCALE_10K_ONCE", "1")
            .env(PHASE_ENV, phase)
            .env(FRAGMENT_ROOT_ENV, &fragment_root)
            .env_remove("HARES_FLEET_CALIBRATE_MATRIX")
            .env_remove("HARES_FLEET_CALIBRATE_CELL")
            .env_remove("HARES_FLEET_FOLD_ONCE")
            .env_remove("HARES_FLEET_SNAPSHOT_ONCE")
            .status()
            .unwrap_or_else(|err| panic!("the {phase} scale child starts: {err}"));
        assert!(status.success(), "the {phase} scale child exits {status}");
    }
}

fn report() -> FleetReport {
    FleetReport {
        selection: Selection::Verbosity(0),
        frequency: Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn budget() -> MemoryBudget {
    MemoryBudget::new(NonZeroU64::new(BUDGET_BYTES).expect("the scale budget is non-zero"))
}

fn peak_rss_label(peak_rss_bytes: Option<u64>) -> String {
    peak_rss_bytes.map_or_else(|| "unavailable".to_string(), |bytes| bytes.to_string())
}

fn chunk() -> NonZeroUsize {
    NonZeroUsize::new(CHUNK_SIZE).expect("the scale chunk size is positive")
}

fn fixture_configs(dir: &Path) -> Vec<DwellingConfig> {
    let schedule_path = common::numbered_path(dir, "scale-schedule", "csv");
    let weather_path = common::numbered_path(dir, "scale-weather", "epw");
    common::write_schedule_csv_days(&schedule_path, 1, 0);
    common::write_weather_epw(&weather_path);
    (0..HOMES)
        .map(|idx| {
            let mut config = common::build_dwelling_config(
                dir,
                idx as i64 + 1,
                schedule_path.clone(),
                weather_path.clone(),
                common::repo_defaults_path(),
                chrono::Duration::days(1),
                common::FAST_ARM.profile,
            );
            config.settings.sim_config.reports.clear();
            config.settings.sim_config.time_res = chrono::Duration::seconds(900);
            config
        })
        .collect()
}

fn fixture_fleet(dir: &Path) -> Fleet {
    Fleet::from_buildings(fixture_configs(dir)).expect("the 10k scale fixture fleet constructs")
}

fn run_stream_phase() {
    let temp = tempfile::tempdir().expect("stream phase directory");
    let fleet = fixture_fleet(temp.path());
    let options = FleetSimulateOptions::new()
        .with_threads(WORKERS)
        .with_chunk_size(chunk())
        .with_memory_budget(budget());
    let started = Instant::now();
    let result = fleet
        .simulate_with_options(&report(), options)
        .expect("the 10k budgeted streaming run fits its budget");
    let wall_ms = started.elapsed().as_millis() as u64;
    assert_eq!(result.homes.len(), HOMES);
    let usage = result.memory_usage();
    assert!(
        usage
            .accounted_bytes
            .saturating_add(usage.fixed_reserve_bytes)
            <= BUDGET_BYTES,
        "the finished accounted usage stays within the declared budget"
    );
    println!(
        "fleet_scale_10k[stream] homes={HOMES} wall_ms={wall_ms} budget_bytes={BUDGET_BYTES} \
         accounted_bytes={} result_bytes={} per_dwelling_charge_bytes={} \
         fixed_reserve_bytes={} workers={WORKERS} chunk_size={CHUNK_SIZE} \
         peak_rss_bytes={}",
        usage.accounted_bytes,
        usage.result_bytes,
        usage.per_dwelling_charge_bytes,
        usage.fixed_reserve_bytes,
        peak_rss_label(usage.process_memory.peak_rss_bytes),
    );
}

fn visit_files(dir: &Path, files: &mut BTreeMap<String, u64>, total: &mut u64) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            visit_files(&path, files, total);
        } else {
            let bytes = path
                .metadata()
                .unwrap_or_else(|err| panic!("metadata {}: {err}", path.display()))
                .len();
            *total = total.saturating_add(bytes);
            let name = path
                .file_name()
                .expect("fragment file name")
                .to_string_lossy()
                .to_string();
            *files.entry(name).or_insert(0) += bytes;
        }
    }
}

fn run_fragments_phase() {
    let root =
        PathBuf::from(std::env::var(FRAGMENT_ROOT_ENV).expect("the parent sets the fragment root"));
    fs::create_dir_all(&root).expect("fragment root directory");
    let temp = tempfile::tempdir().expect("fragments phase directory");
    let fleet = fixture_fleet(temp.path());
    let plan = FleetShardPlan::contiguous(HOMES, SHARDS).expect("the 10k shard plan");
    let options = FleetSimulateOptions::new()
        .with_threads(WORKERS)
        .with_chunk_size(chunk())
        .with_memory_budget(budget());
    let started = Instant::now();
    for spec in plan.ranges() {
        let target = root.join(format!("shard-{}", spec.shard_index()));
        let sliced = fleet.shard(spec).expect("the shard slices the fleet");
        let shard_started = Instant::now();
        let summary = sliced
            .simulate_to_fragment(&report(), &target, Some(spec.clone()), options.clone())
            .expect("the shard publishes its fragment");
        let wall_ms = shard_started.elapsed().as_millis() as u64;
        let values_bytes = fs::metadata(target.join("values.arrow"))
            .expect("the shard's values.arrow exists")
            .len();
        println!(
            "fleet_scale_10k[fragment] shard_index={} homes={} wall_ms={wall_ms} \
             values_arrow_bytes={values_bytes} effective_chunk_size={}",
            spec.shard_index(),
            summary.homes,
            summary.effective_chunk_size,
        );
    }
    let wall_ms = started.elapsed().as_millis() as u64;
    let mut files = BTreeMap::new();
    let mut total_bytes = 0u64;
    visit_files(&root, &mut files, &mut total_bytes);
    let values_bytes = files.get("values.arrow").copied().unwrap_or(0);
    println!(
        "fleet_scale_10k[fragments] shards={SHARDS} homes={HOMES} wall_ms={wall_ms} \
         values_arrow_bytes={values_bytes} total_disk_bytes={total_bytes} \
         peak_rss_bytes={} files={files:?}",
        peak_rss_label(process_memory().peak_rss_bytes),
    );
}

fn run_merge_phase() {
    let root =
        PathBuf::from(std::env::var(FRAGMENT_ROOT_ENV).expect("the parent sets the fragment root"));
    let plan = FleetShardPlan::contiguous(HOMES, SHARDS).expect("the 10k shard plan");
    let fragments: Vec<FragmentPath> = (0..SHARDS)
        .map(|index| FragmentPath(root.join(format!("shard-{index}"))))
        .collect();
    let options = FleetMergeOptions::new().with_memory_budget(budget());
    let started = Instant::now();
    let merged = plan
        .merge_shards(&report(), &fragments, options)
        .expect("the coordinator merges the 10k fragments under budget");
    let wall_ms = started.elapsed().as_millis() as u64;
    assert_eq!(merged.homes.num_rows(), HOMES);
    println!(
        "fleet_scale_10k[merge] shards={SHARDS} homes={} wall_ms={wall_ms} \
         aggregate_rows={} aggregate_columns={} aggregate_bytes={} covered_weight_bytes={} \
         homes_bytes={} budget_bytes={BUDGET_BYTES} peak_rss_bytes={}",
        merged.homes.num_rows(),
        merged.aggregate.num_rows(),
        merged.aggregate.num_columns(),
        merged.aggregate.get_array_memory_size(),
        merged.covered_weight.get_array_memory_size(),
        merged.homes.get_array_memory_size(),
        peak_rss_label(process_memory().peak_rss_bytes),
    );
}
