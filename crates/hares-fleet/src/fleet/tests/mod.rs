//! Shared fixtures and helpers for the fleet's unit tests, with the
//! domain-grouped test submodules.

use super::batch::*;
use super::resstock::*;
use super::steppable::*;
use super::{
    BatchOutput, BatchStepScratch, FleetError, FleetObservationPlan, HomeStatus, SimError,
    cached_fleet_pool, home_status,
};

use crate::fold::{
    Alignment, FleetReport, FleetResult, HomeFoldAlignment, HomeFoldState, ReducerFeed,
};
use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::dwelling::SiteOffsetResolution;
use hares_core::{
    ActionPlan, Actor, Dwelling, DwellingConfig, DwellingSettings, Provenance, RunHealth,
    RunResult, SimulationEngine, StepResult, WarmupOutcome,
};
use hares_input::{
    DefaultsSource, InputSource, ResStockBuilding, ResStockVersion, SimulationConfig, WeatherInput,
};
use hares_output::reduce::PeriodCalendar;
use hares_types::panic_hook::{self, PanicHookGuard, record_double_panic_prevented};
use hares_types::{ControlCapabilities, ControlSignal, HaresError, PriceSignal};

use hares_control::DispatchRequest;
use hares_types::{
    AcrossHomes, Aggregation, EnumLabels, EnvironmentState, Sampling, Telemetry, TelemetryField,
    Unit, VariableKind,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::num::{NonZeroU32, NonZeroUsize};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use arrow::array::{
    Array, ArrayRef, Float64Array, Int64Array, StringArray, TimestampMillisecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use parquet::arrow::arrow_writer::ArrowWriter;
use tempfile::tempdir;

#[path = "../../../../../tests/support/fixture_start.rs"]
mod fixture_start;

#[path = "../../../../../tests/support/lut_gap_defaults.rs"]
mod lut_gap_defaults;

#[path = "../../../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

mod alignment;
mod batch_stepping;
mod construction;
mod folding;
mod fragments;
mod memory_budget;
mod merge;
mod observation;
mod resstock;
mod sharding;
mod simulate_budget;
mod snapshot;
mod snapshot_budget;
mod stepping;
mod weather_stepping;

/// The parse-count probes (`*_parses_each_unique_input_once`) sample the
/// process-global `parse_counts` and assert exact deltas: the samples
/// assume no sibling construction parses inputs between them. nextest's
/// process isolation gives each probe its own process, where the lock is
/// uncontended; in-process runners (the coverage job's llvm-cov cargo
/// test) execute the tests on shared threads, so every test here holds
/// the lock for its whole body and the samples read the counters alone.
static PARSE_COUNT_EXCLUSIVITY: Mutex<()> = Mutex::new(());

/// The exclusivity locks every test that builds or steps a fleet holds: the
/// coverage build runs the suite in one process on shared threads, the
/// step-handoff allocation witness's accumulator is process-global, and the
/// parse-count measurements assert exact deltas of the process-global parse
/// counters, so a sibling construction or step between samples would corrupt
/// them.
fn exclusive() -> (
    std::sync::MutexGuard<'static, ()>,
    std::sync::MutexGuard<'static, ()>,
) {
    let step = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let parse = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    (step, parse)
}

/// A root no test creates and a non-root user cannot: every path under it
/// is missing, and nothing can be written there.
const MISSING_ROOT: &str = "/nonexistent-hares-fleet-test";

fn write_temp_file(path: &Path, contents: &str) {
    fs::write(path, contents).expect("failed to write temp file");
}

fn build_schedule_csv() -> String {
    // The columns the base fixture's event equipment and wet appliances
    // run on: a schedule file without an appliance's power column is a
    // construction error, and the washer and dishwasher draw their hot
    // water through their hot-water columns. No setpoint column: the
    // base fixture's HPXML declares thermostat setpoints, and a
    // schedule file that carries a setpoint column next to them is the
    // overlap the setpoint rule warns (the OS-HPXML convention), which
    // would degrade the home the fleet status counts.
    [
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,hot_water_clothes_washer,hot_water_dishwasher",
        "2021-01-01T00:00:00-07:00,1.0,0.10,0.10,0.10,0.10,0.10,0.10",
        "2021-01-01T00:15:00-07:00,1.0,0.20,0.20,0.20,0.20,0.20,0.20",
        "2021-01-01T00:30:00-07:00,1.0,0.30,0.30,0.30,0.30,0.30,0.30",
        "2021-01-01T00:45:00-07:00,1.0,0.40,0.40,0.40,0.40,0.40,0.40",
    ]
    .join("\n")
}

fn build_epw_8760() -> String {
    use chrono::{Datelike, Duration, NaiveDate, Timelike};

    let mut lines = vec![
        "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
        "DESIGN CONDITIONS,0".to_string(),
        "GROUND TEMPERATURES,0".to_string(),
        "TYPICAL/EXTREME PERIODS,0".to_string(),
        "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0".to_string(),
        "COMMENTS 1,synthetic".to_string(),
        "COMMENTS 2,synthetic".to_string(),
        "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
    ];

    let start_date = NaiveDate::from_ymd_opt(2021, 1, 1).expect("valid date");
    let start_time = start_date.and_hms_opt(0, 0, 0).expect("valid time");
    for i in 0..8760 {
        let timestamp = start_time + Duration::hours(i as i64);
        let year = timestamp.year();
        let month = timestamp.month();
        let day = timestamp.day();
        let hour = timestamp.hour() + 1;

        let row = [
            year.to_string(),
            month.to_string(),
            day.to_string(),
            hour.to_string(),
            "0".to_string(),
            "A0A0A0A0*0*0*0*0*0*0*0*0*0*0".to_string(),
            "20.0".to_string(),
            "10.0".to_string(),
            "50".to_string(),
            "101325".to_string(),
            "0".to_string(),
            "0".to_string(),
            "300".to_string(),
            "100".to_string(),
            "200".to_string(),
            "50".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "180".to_string(),
            "3.5".to_string(),
            "4".to_string(),
            "4".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        ];
        lines.push(row.join(","));
    }

    lines.join("\n")
}

fn fixture_hpxml_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml")
}

/// The repo's defaults directory with the envelope construction-table
/// gap the corpus homes hit closed to the row the relaxed lookup selected
/// before the table was typed (see `lut_gap_defaults`). These tests
/// exercise the fleet's fold and status mechanics, not the construction
/// table, so a mechanical home must not degrade on a construction warning.
/// Equipment whose schedule source is missing (no schedule column, no
/// HPXML fractions) resolves its default profile there instead of erring.
fn repo_defaults_path() -> PathBuf {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
    lut_gap_defaults::closed_gap_defaults_path(&repo)
}

fn simulation_config(csv_path: PathBuf) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: fixture_start::fixture_start(),
        duration: Duration::hours(1),
        time_res: Duration::minutes(1),
        reports: vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Csv {
                path: csv_path,
                overwrite: false,
            },
        }],
        diagnostics: false,
        metrics: false,
        output_chunk_size: 128,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// Configs whose inputs and outputs all live in `dir`.
fn build_valid_configs(dir: &Path, count: usize) -> Vec<DwellingConfig> {
    let schedule_path = dir.join("schedule.csv");
    let weather_path = dir.join("weather.epw");
    write_temp_file(&schedule_path, &build_schedule_csv());
    write_temp_file(&weather_path, &build_epw_8760());

    (0..count)
        .map(|idx| DwellingConfig {
            hpxml: InputSource::Path(fixture_hpxml_path()),
            schedule: Some(InputSource::Path(schedule_path.clone())),
            weather: WeatherInput::Path(weather_path.clone()),
            defaults: DefaultsSource::directory(repo_defaults_path()),
            settings: DwellingSettings::new(
                simulation_config(dir.join(format!("output-{idx}.csv"))),
                None,
                idx as i64 + 1,
                None,
            ),
            zone_manifest: None,
        })
        .collect()
}

fn short_configs(dir: &Path, count: usize) -> Vec<DwellingConfig> {
    let mut configs = build_valid_configs(dir, count);
    for config in &mut configs {
        config.settings.sim_config.duration = Duration::minutes(30);
        config.settings.sim_config.time_res = Duration::minutes(30);
        config.settings.sim_config.reports.clear();
    }
    configs
}

fn short_report() -> crate::fold::FleetReport {
    crate::fold::FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn degraded_schedule(path: &Path) -> PathBuf {
    let stock = fs::read_to_string(repo_root().join("data/examples/BEopt_example_schedule.csv"))
        .expect("the stock schedule reads");
    let mut out = String::with_capacity(stock.len() + 8 * 8761);
    for (index, line) in stock.lines().enumerate() {
        if index == 0 {
            out.push_str(line);
            out.push_str(",unread_load\n");
        } else {
            out.push_str(line);
            out.push_str(",0.0\n");
        }
    }
    fs::write(path, out).expect("the unread schedule writes");
    path.to_path_buf()
}

fn build_missing_configs(count: usize) -> Vec<DwellingConfig> {
    (0..count)
        .map(|idx| DwellingConfig {
            hpxml: InputSource::Path(Path::new(MISSING_ROOT).join("hpxml.xml")),
            schedule: Some(InputSource::Path(
                Path::new(MISSING_ROOT).join("schedule.csv"),
            )),
            weather: WeatherInput::Path(Path::new(MISSING_ROOT).join("weather.epw")),
            defaults: DefaultsSource::directory(repo_defaults_path()),
            settings: DwellingSettings::new(
                simulation_config(Path::new(MISSING_ROOT).join(format!("output-{idx}.csv"))),
                None,
                idx as i64 + 1,
                None,
            ),
            zone_manifest: None,
        })
        .collect()
}

/// The unit tests' shared schedule and weather files in `dir`.
fn write_fleet_inputs(dir: &Path) {
    write_temp_file(&dir.join("schedule.csv"), &build_schedule_csv());
    write_temp_file(&dir.join("weather.epw"), &build_epw_8760());
}

/// One home of a roster: the sample HPXML at `hpxml`, on the shared
/// schedule, weather, defaults and time grid.
fn roster_home(
    dir: &Path,
    hpxml: PathBuf,
    bldg_id: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let mut settings = DwellingSettings::new(
        simulation_config(dir.join(format!("output-{bldg_id}.csv"))),
        overrides,
        bldg_id,
        None,
    );
    // The roster's reports stay in memory: no home writes a file, so a
    // stepped fleet leaves nothing behind and its homes restore from
    // checkpoints.
    for report in &mut settings.sim_config.reports {
        report.destination = hares_input::Destination::Memory;
    }
    DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(dir.join("schedule.csv"))),
        weather: WeatherInput::Path(dir.join("weather.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings,
        zone_manifest: None,
    }
}

/// The sample HPXML fixtures' directory.
fn sample_fixtures() -> PathBuf {
    repo_root().join("tests/fixtures/hpxml/ochre_samples")
}

/// Builds a fleet from `homes`, asserting every home built.
fn steppable_roster(dir: &Path, homes: Vec<DwellingConfig>) -> SteppableFleet {
    write_fleet_inputs(dir);
    let (fleet, build_errors) =
        SteppableFleet::from_configs(homes, 0).expect("every sample home builds");
    assert!(
        build_errors.is_empty(),
        "every sample home builds: {build_errors:?}"
    );
    fleet
}

/// The battery home's declared management policy: an automatic
/// self-consumption BMS, which seeds the battery management actor the
/// actor-channel tests read.
fn battery_bms_overrides() -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "Battery": {
            "bms_mode": {"SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 1.0,
                "solar_only_charging": false,
                "surplus_deadband_w": 0.0
            }}
        }
    }))
}

/// A mixed roster: dwelling 0 the plain sample, dwelling 1 the PV+battery
/// sample, which publishes a battery management actor and carries the
/// battery and PV equipment the plain home does not.
fn mixed_roster_fleet(dir: &Path) -> SteppableFleet {
    steppable_roster(
        dir,
        vec![
            roster_home(dir, fixture_hpxml_path(), 1, None),
            roster_home(
                dir,
                sample_fixtures().join("base-pv-battery.xml"),
                2,
                battery_bms_overrides(),
            ),
        ],
    )
}

/// Every dwelling's checkpoint as JSON text: the fleet-wide witness that a
/// refused call mutated no dwelling at all.
fn checkpoints(fleet: &SteppableFleet) -> Vec<String> {
    fleet
        .dwellings
        .iter()
        .map(|dwelling| {
            let checkpoint = dwelling.save_checkpoint().expect("the checkpoint saves");
            let value = serde_json::to_value(&checkpoint).expect("the checkpoint is JSON-safe");
            serde_json::to_string(&value).expect("the value serializes")
        })
        .collect()
}

/// The first equipment that accepts a thermostat setpoint, so a queued
/// control reaches real physics.
fn thermostat_name(fleet: &SteppableFleet, index: usize) -> String {
    fleet
        .equipment_descriptors(index)
        .expect("the dwelling exists")
        .into_iter()
        .find(|descriptor| {
            descriptor
                .control_capabilities
                .contains(ControlCapabilities::THERMAL_SETPOINT)
        })
        .expect("the fixture home has a thermostat")
        .name
}

/// The default fleet report for the unit tests: every variable the
/// homes' tier 0 declares, folded to quarter hours.
fn test_report() -> crate::fold::FleetReport {
    crate::fold::FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::Minutes(std::num::NonZeroU32::new(15).expect("15")),
        health_policy: hares_input::HealthPolicy::default(),
    }
}

// -------------------------------------------------------------------
// FL-1's acceptance: the streaming ordered fold.
// -------------------------------------------------------------------

/// The repo root the fixture paths resolve from.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn resstock_fixture(name: &str) -> PathBuf {
    repo_root()
        .join("tests/fixtures/resstock/2025.1")
        .join(name)
}

fn resstock_fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/resstock")
}

fn write_resstock_parquet_v2025(path: &Path, bldg_id: i64) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("building_id", DataType::Int64, false),
        Field::new("weight", DataType::Float64, false),
        Field::new("upgrade_id", DataType::Int64, false),
        Field::new("in.state", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![bldg_id])) as ArrayRef,
            Arc::new(Float64Array::from(vec![1.0])) as ArrayRef,
            Arc::new(Int64Array::from(vec![0])) as ArrayRef,
            Arc::new(StringArray::from(vec!["CO"])) as ArrayRef,
        ],
    )
    .expect("batch");
    let file = std::fs::File::create(path).expect("create parquet");
    let mut writer = ArrowWriter::try_new(file, batch.schema(), None).expect("writer");
    writer.write(&batch).expect("write");
    writer.close().expect("close");
}

/// One home of the same-offset golden fleet: three copies of the
/// bldg0176227 building, one weather county each, all UTC-8, so the
/// homes share one column set and differ in value. The weight rides
/// `with_sample_weights` after construction. The building is the one the
/// manifest carried before its corpus construction warning moved the
/// manifest to a warning-free home; these tests use the closed-gap defaults
/// overlay instead, so their assembled physics is unchanged.
fn golden_fleet_config(bldg_id: i64, weather: &str) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(resstock_fixture("bldg0176227/home.xml")),
        schedule: Some(InputSource::Path(resstock_fixture(
            "bldg0176227/in.schedules.csv",
        ))),
        weather: WeatherInput::Path(resstock_fixture("weather").join(weather)),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: FixedOffset::east_opt(-8 * 3600)
                    .expect("valid offset")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .single()
                    .expect("valid start"),
                duration: Duration::days(2),
                time_res: Duration::seconds(300),
                reports: vec![hares_input::ReportSpec {
                    name: "frame".to_string(),
                    selection: hares_input::Selection::Verbosity(2),
                    frequency: hares_input::Frequency::default(),
                    destination: hares_input::Destination::Memory,
                }],
                diagnostics: false,
                metrics: true,
                output_chunk_size: 10_000,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: hares_input::FirstHour::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::default(),
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    }
}

/// The golden fleet: the same-offset manifest's shape and weights.
fn golden_fleet() -> Fleet {
    Fleet::from_buildings(vec![
        golden_fleet_config(1, "G0600770_2018.csv"),
        golden_fleet_config(2, "G0600650_2018.csv"),
        golden_fleet_config(3, "G0600790_2018.csv"),
    ])
    .expect("the golden homes carry no reserved report or shared destination")
    .with_sample_weights(vec![1.0, 2.5, 0.5])
    .expect("the manifest's weights are finite and non-negative")
}

fn minutes_15() -> FleetReport {
    FleetReport {
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Minutes(std::num::NonZeroU32::new(15).expect("15")),
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn chunk(size: usize) -> NonZeroUsize {
    NonZeroUsize::new(size).expect("nonzero chunk size")
}

/// Compares two record batches column by column, floats on bits.
fn assert_batches_bitwise_equal(left: &RecordBatch, right: &RecordBatch, label: &str) {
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
            "{label}: column {} ({}) differs",
            left.schema_ref().field(slot).name(),
            slot
        );
    }
}

/// The fleet aggregate's `Time` labels, in milliseconds: the column
/// is a naive `Timestamp(Millisecond, None)` (B-12).
fn time_labels_of(batch: &RecordBatch) -> Vec<i64> {
    let values = batch
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMillisecondArray>()
        .expect("a Timestamp Time column");
    (0..values.len()).map(|row| values.value(row)).collect()
}

/// The local wall clock a naive millisecond label denotes, as text
/// for the label assertions.
fn label_text(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .expect("a representable label")
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

/// A tracing writer capturing formatted events into a shared buffer, so
/// unit tests can assert on tracing emissions on the calling thread.
#[derive(Clone)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
    type Writer = CapturedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapturedLogWriter(Arc::clone(&self.0))
    }
}

struct CapturedLogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flush()
    }
}

/// Run `f` under a capturing tracing subscriber at `max_level` and return
/// the formatted log output emitted on the calling thread.
fn captured_logs(max_level: tracing::Level, f: impl FnOnce()) -> String {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(max_level)
        .with_ansi(false)
        .with_writer(CapturedLog(Arc::clone(&buf)))
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let captured = buf.lock().unwrap_or_else(PoisonError::into_inner).clone();
    String::from_utf8(captured).expect("the log buffer is utf-8")
}
