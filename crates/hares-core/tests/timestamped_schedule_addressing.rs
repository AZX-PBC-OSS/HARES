//! End-to-end addressing of explicitly timestamped schedule CSVs through the
//! real `Dwelling` entry point.
//!
//! An explicitly timestamped file is anchored to its own first timestamp, not
//! to Jan 1: a mid-year file reads its row 0 at the run's first step across
//! every downstream end use, a covered file stays free of coverage warnings,
//! and a file that cannot cover the run surfaces one structured `schedule`
//! warning in every channel. Index-only files keep the annual calendar
//! addressing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{Float64Array, RecordBatch};
use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings, RunResult, SimulationEngine,
};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_physics::units::temperature_f_to_c;

#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;
use tracing_capture::WarningCapture;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture() -> PathBuf {
    project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

/// The Denver standard offset the fixture's weather and schedule are written
/// in.
fn denver_offset() -> FixedOffset {
    FixedOffset::west_opt(7 * 3600).expect("UTC-7 offset")
}

fn denver_start() -> DateTime<FixedOffset> {
    denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
        .single()
        .expect("a valid start")
}

/// Distinctive values for every scheduled end use under test. Existing CSV
/// columns are overridden; the others are appended. `(name, row 0, later
/// rows)`: row 0 is the schedule's own first timestamp.
const ROW_VALUES: &[(&str, f64, f64)] = &[
    ("Occupancy (Persons)", 0.5, 0.25),
    ("lighting_interior", 0.5, 0.25),
    ("plug_loads_other", 0.5, 0.25),
    ("hot_water_fixtures", 0.5, 0.25),
    ("heating_setpoint", 60.0, 70.0),
    ("cooling_setpoint", 75.0, 78.0),
    ("clothes_washer", 0.5, 0.25),
    ("hot_water_clothes_washer", 0.5, 0.25),
];

/// The fixture's schedule rewritten with a `timestamp` column in front and
/// [`ROW_VALUES`] applied. At most `max_rows` data rows are written; `None`
/// writes every row.
fn timestamped_csv(
    start: DateTime<FixedOffset>,
    step: Duration,
    max_rows: Option<usize>,
) -> String {
    let base = std::fs::read_to_string(fixture().join("schedule.csv"))
        .expect("the fixture schedule reads");
    let mut lines = base.lines().filter(|line| !line.trim().is_empty());
    let header = lines.next().expect("the fixture schedule has a header");
    let headers: Vec<&str> = header.split(',').collect();
    let appended: Vec<_> = ROW_VALUES
        .iter()
        .filter(|(name, _, _)| !headers.contains(name))
        .collect();
    let mut out = String::from("timestamp,");
    out.push_str(header);
    for (name, _, _) in &appended {
        out.push(',');
        out.push_str(name);
    }
    out.push('\n');
    let rows = max_rows.unwrap_or(usize::MAX);
    for (i, line) in lines.take(rows).enumerate() {
        let stamp = start + step * i as i32;
        out.push_str(&stamp.to_rfc3339());
        for (name, original) in headers.iter().zip(line.split(',')) {
            out.push(',');
            if let Some((_, row_zero, later)) = ROW_VALUES
                .iter()
                .find(|(candidate, _, _)| candidate == name)
            {
                let value = if i == 0 { *row_zero } else { *later };
                out.push_str(&value.to_string());
            } else {
                out.push_str(original);
            }
        }
        for (_, row_zero, later) in appended.iter().copied() {
            let value = if i == 0 { *row_zero } else { *later };
            out.push_str(&format!(",{value}"));
        }
        out.push('\n');
    }
    out
}

/// The fixture's index-only schedule: the same columns, no time column.
fn index_only_csv() -> String {
    std::fs::read_to_string(fixture().join("schedule.csv")).expect("the fixture schedule reads")
}

fn write_schedule(dir: &Path, contents: &str) -> PathBuf {
    let path = dir.join("schedule.csv");
    std::fs::write(&path, contents).expect("the schedule writes");
    path
}

/// The fixture HPXML with its `<HVACControl>` element removed: the home
/// declares no thermostat input, so the setpoint schedule columns are the
/// setpoint source without the HPXML-overlap warning.
fn home_without_hvac_control(dir: &Path) -> PathBuf {
    let original =
        std::fs::read_to_string(fixture().join("building.xml")).expect("the fixture HPXML reads");
    let start = original
        .find("<HVACControl>")
        .expect("the fixture declares an HVACControl");
    let end = original
        .find("</HVACControl>")
        .expect("the HVACControl closes")
        + "</HVACControl>".len();
    let stripped = format!("{}{}", &original[..start], &original[end..]);
    let path = dir.join("building.xml");
    std::fs::write(&path, stripped).expect("the stripped HPXML writes");
    path
}

/// The dwelling config: the fixture's stripped HPXML and the given schedule,
/// a `duration_h` run at 900 s from `start`, and a verbosity-7 memory frame
/// so the scheduled setpoint column is recorded. `warmup` selects the
/// warm-up configuration.
fn config(
    hpxml: PathBuf,
    schedule: PathBuf,
    start: DateTime<FixedOffset>,
    duration_h: i64,
    warmup: &str,
) -> DwellingConfig {
    let sim_toml = format!(
        r#"
start_time = "{start}"
duration = {}
time_res = 900
{warmup}

[[reports]]
name = "frame"
selection = {{ verbosity = 7 }}
destination = "memory"
"#,
        duration_h * 3600
    );
    DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(schedule)),
        weather: WeatherInput::Path(fixture().join("weather.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            None,
            1,
            None,
        ),
    }
}

fn column_values(batches: &[RecordBatch], name: &str) -> Vec<f64> {
    batches
        .first()
        .map(|first| {
            let column = first
                .schema()
                .fields()
                .iter()
                .position(|field| field.name() == name)
                .unwrap_or_else(|| panic!("the schema carries '{name}'"));
            batches
                .iter()
                .flat_map(|batch| {
                    batch
                        .column(column)
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .unwrap_or_else(|| panic!("'{name}' is a float64 column"))
                        .iter()
                        .map(|v| v.unwrap_or(f64::NAN))
                        .collect::<Vec<f64>>()
                })
                .collect::<Vec<f64>>()
        })
        .unwrap_or_default()
}

fn coverage_warnings(warnings: &[hares_types::Warning]) -> Vec<&hares_types::Warning> {
    warnings
        .iter()
        .filter(|warning| {
            warning.source.as_ref() == "schedule" && warning.message.contains("the schedule covers")
        })
        .collect()
}

/// A mid-year timestamped CSV is anchored to its own first timestamp with
/// warm-up enabled: the first step's scheduled heating setpoint is row 0's
/// value, not a rotated Jan 1 row, and no column is reported unread.
#[test]
fn mid_year_timestamped_schedule_reads_row_zero_for_every_end_use() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = home_without_hvac_control(dir.path());
    let start = denver_start();
    // Exactly the production horizon: warm-up replays its first day inside
    // this span, so counting an extra warm-up day would warn incorrectly.
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(48)),
    );

    let mut dwelling =
        Dwelling::from_config(config(home, schedule, start, 48, "")).expect("the dwelling builds");
    dwelling.step().expect("the first step runs");

    // Every named input reaches the real environment payload from row 0.
    // The output assertion below then follows the setpoint through its
    // equipment consumer, while the warning assertion proves every column
    // resolved to its intended end use.
    let schedule = dwelling.blueprint().resampled_schedule();
    let payload = dwelling
        .latest_env()
        .domains
        .schedule
        .get()
        .and_then(|domain| domain.custom_payload.as_ref())
        .expect("the first step publishes its schedule payload");
    for (name, row_zero, _) in ROW_VALUES {
        let column = schedule
            .column_index
            .get(*name)
            .unwrap_or_else(|| panic!("the resampled schedule carries '{name}'"));
        let expected = if matches!(*name, "heating_setpoint" | "cooling_setpoint") {
            temperature_f_to_c(*row_zero)
        } else {
            *row_zero
        };
        assert_eq!(
            payload[*column].to_bits(),
            expected.to_bits(),
            "'{name}' must read row 0 at the first production step"
        );
    }

    dwelling.simulate().expect("the remaining steps complete");

    let warnings = dwelling.take_warnings();
    // The fixture's HPXML carries one unrelated parse note; the schedule
    // addressing must add none: no coverage warning and no unread column.
    let schedule_warnings: Vec<&hares_types::Warning> = warnings
        .iter()
        .filter(|warning| warning.source.as_ref() == "schedule")
        .collect();
    assert!(
        schedule_warnings.is_empty(),
        "a covered mid-year schedule adds no schedule warning, got {schedule_warnings:?}"
    );

    let batches = dwelling.flushed_batches().to_vec();
    let heating = column_values(&batches, "Scheduled Heating Setpoint (C)");
    assert_eq!(heating.len(), 192, "48 h at 900 s");
    assert_eq!(
        heating[0].to_bits(),
        temperature_f_to_c(60.0).to_bits(),
        "step 0 must read the schedule's own row 0 (60 F), got {}",
        heating[0]
    );
    assert_eq!(
        heating[4].to_bits(),
        temperature_f_to_c(70.0).to_bits(),
        "step 4 (the next source hour) must read row 1 (70 F), got {}",
        heating[4]
    );
}

/// A schedule file in the site's own offset covers the run and warns nothing
/// about coverage; the same wall clock in a different offset is flagged with
/// the offset-mismatch hint when the run is not covered.
#[test]
fn denver_offset_matching_covers_the_run_and_mismatch_warns() {
    let start = denver_start();

    // Matching offset: the full year from the run start covers the run.
    let dir = tempfile::tempdir().expect("temp dir");
    let matched = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), None),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        matched,
        start,
        48,
        "warmup = \"disabled\"",
    ))
    .expect("the dwelling builds");
    dwelling.simulate().expect("the run completes");
    assert!(
        coverage_warnings(&dwelling.take_warnings()).is_empty(),
        "an offset-matched schedule covers the run"
    );

    // Mismatched offset: the run's wall clock matches the file's first row but
    // the instant differs, and a two-row file cannot cover the run.
    let mismatched_start = FixedOffset::west_opt(6 * 3600)
        .expect("UTC-6 offset")
        .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
        .single()
        .expect("a valid start");
    let mismatched = write_schedule(
        dir.path(),
        &timestamped_csv(mismatched_start, Duration::hours(1), Some(2)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        mismatched,
        start,
        48,
        "warmup = \"disabled\"",
    ))
    .expect("the dwelling builds");
    dwelling.simulate().expect("the run completes");
    let warnings = dwelling.take_warnings();
    let coverage = coverage_warnings(&warnings);
    assert_eq!(
        coverage.len(),
        1,
        "an uncovered mismatched-offset schedule warns once, got {warnings:?}"
    );
    assert!(
        coverage[0].message.contains("different offset"),
        "the warning carries the offset-mismatch hint: {}",
        coverage[0].message
    );
}

/// An index-only schedule is addressed by the annual calendar and never warns
/// about coverage, whatever the run's year.
#[test]
fn index_only_schedule_in_2023_emits_no_coverage_warning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let schedule = write_schedule(dir.path(), &index_only_csv());
    let start = FixedOffset::west_opt(7 * 3600)
        .expect("UTC-7 offset")
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("a valid start");
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        48,
        "warmup = \"disabled\"",
    ))
    .expect("the dwelling builds");
    dwelling.simulate().expect("the run completes");
    assert!(
        coverage_warnings(&dwelling.take_warnings()).is_empty(),
        "an index-only schedule is addressed by the annual calendar"
    );
}

/// An explicit schedule that cannot cover the run surfaces its one `schedule`
/// warning in the dwelling's drain, the finished run's record, and a
/// successful `validate()`'s `tracing` output.
#[test]
fn uncovered_explicit_schedule_surfaces_the_warning_in_every_channel() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = denver_start();
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(2)),
    );
    let config = config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        48,
        "warmup = \"disabled\"",
    );

    // Channel 1: the dwelling's own drain.
    let mut dwelling = Dwelling::from_config(config.clone()).expect("the dwelling builds");
    dwelling.step().expect("a step runs");
    let drained = dwelling.take_warnings();
    assert_eq!(
        coverage_warnings(&drained).len(),
        1,
        "the dwelling drain carries the coverage warning, got {drained:?}"
    );

    // Channel 2: the finished run's record.
    let result: Arc<RunResult> = SimulationEngine::new()
        .run(config.clone())
        .expect("the run completes");
    assert_eq!(
        coverage_warnings(&result.warnings).len(),
        1,
        "RunResult.warnings carries the coverage warning, got {:?}",
        result.warnings
    );

    // Channel 3: a successful validate() emits the assembled warnings through
    // tracing.
    let blueprint = DwellingBlueprint::from_config(config).expect("the blueprint builds");
    let subscriber = WarningCapture::new("the schedule covers");
    {
        let guard = tracing::subscriber::set_default(subscriber.clone());
        let model = blueprint.validate().expect("the blueprint validates");
        drop(model);
        drop(guard);
    }
    assert_eq!(
        subscriber.count(),
        1,
        "validate()'s Ok path emits exactly one coverage warning through tracing"
    );
}
