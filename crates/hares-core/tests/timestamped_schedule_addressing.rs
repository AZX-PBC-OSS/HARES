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
    WarmupOutcome,
};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_physics::units::temperature_f_to_c;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;
use denver_offset::denver_offset;
#[path = "../../../tests/support/tracing_capture.rs"]
mod tracing_capture;
use tracing_capture::WarningCapture;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture() -> PathBuf {
    project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn denver_start() -> DateTime<FixedOffset> {
    denver_offset()
        .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
        .single()
        .expect("a valid start")
}

/// Noon before a Feb 29 the typical-year clock skips, so a full warm-up
/// replay crosses the skipped date.
fn start_before_skipped_leap_day() -> DateTime<FixedOffset> {
    denver_offset()
        .with_ymd_and_hms(2024, 2, 28, 12, 0, 0)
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
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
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

    // Channel 3: a successful validate() carries the assembled warnings as
    // caller-readable values on the returned model, with no tracing
    // subscriber installed.
    let blueprint = DwellingBlueprint::from_config(config.clone()).expect("the blueprint builds");
    let model = blueprint.validate().expect("the blueprint validates");
    assert_eq!(
        coverage_warnings(&model.warnings).len(),
        1,
        "validate()'s Ok path returns the coverage warning on the model, got {:?}",
        model.warnings
    );

    // Channel 4: the same validate() also emits the assembled warnings
    // through tracing, the additional log signal.
    let blueprint = DwellingBlueprint::from_config(config).expect("the blueprint builds");
    let subscriber = WarningCapture::new("the schedule covers");
    {
        let guard = subscriber.install();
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

/// A sub-day run with warm-up enabled replays the full first 24-hour day,
/// so an explicit schedule that covers the production duration (1 h) but not
/// the warm-up day (2 h < 24 h) must emit a `schedule` coverage warning
/// naming the 24-hour end instant.
#[test]
fn sub_day_run_with_warmup_warns_when_schedule_does_not_cover_warmup_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = denver_start();
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(2)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "",
    ))
    .expect("the dwelling builds");

    assert!(
        matches!(
            dwelling.health().warmup,
            WarmupOutcome::Ran { days_run, .. } if days_run >= 1
        ),
        "default warm-up must run at least one 24-hour day, got {:?}",
        dwelling.health().warmup
    );

    dwelling.simulate().expect("the 1-hour run completes");
    let warnings = dwelling.take_warnings();
    let coverage = coverage_warnings(&warnings);
    assert_eq!(
        coverage.len(),
        1,
        "a 1-hour run with warm-up enabled over a 2-hour explicit schedule \
         must emit one schedule coverage warning, got {warnings:?}"
    );
    let warmup_end = (start + Duration::hours(24)).to_string();
    assert!(
        coverage[0].message.contains("missing end coverage")
            && coverage[0].message.contains(&warmup_end),
        "the warning must report the uncovered 24-hour warm-up window ending at {warmup_end}: {}",
        coverage[0].message
    );
}

/// Warm-up executes its own full day's steps even when the typical-year
/// clock skips Feb 29 inside the replay. The production horizon's reduced
/// step count must not cut that replay short.
#[test]
fn warmup_runs_across_a_skipped_leap_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = start_before_skipped_leap_day();
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(48)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "",
    ))
    .expect("warm-up completes its full replay across the skipped date");

    assert!(
        matches!(dwelling.health().warmup, WarmupOutcome::Ran { days_run, .. } if days_run >= 1),
        "default warm-up must run at least one day, got {:?}",
        dwelling.health().warmup
    );
    dwelling.simulate().expect("the 1-hour run completes");
    assert!(
        coverage_warnings(&dwelling.take_warnings()).is_empty(),
        "the 48-row schedule covers both production and the mapped warm-up replay"
    );
}

/// Warm-up replays the same mapped first day whatever the production
/// horizon: a 1-hour run and a 24-hour run over the same February start,
/// weather and schedule replay identical steps, so their first production
/// rows must match column for column. A clock that cannot advance the
/// replay's full day rejects the first step beyond its configured end.
#[test]
fn sub_day_warmup_replay_matches_a_longer_run_over_the_same_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = start_before_skipped_leap_day();
    let home = home_without_hvac_control(dir.path());
    // The 48 rows cover the production day and the replay's mapped end
    // (March 1 noon, past the skipped Feb 29), so no coverage warning
    // fires on either run.
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(48)),
    );

    let mut short = Dwelling::from_config(config(home.clone(), schedule.clone(), start, 1, ""))
        .expect("the 1-hour dwelling builds");
    let mut long = Dwelling::from_config(config(home, schedule, start, 24, ""))
        .expect("the 24-hour dwelling builds");

    // Both premises must hold or the comparison below is vacuous: warm-up
    // ran in both builds, and both runs recorded rows to compare.
    for (label, dwelling) in [("1 h", &short), ("24 h", &long)] {
        assert!(
            matches!(dwelling.health().warmup, WarmupOutcome::Ran { .. }),
            "the {label} run must run default warm-up, got {:?}",
            dwelling.health().warmup
        );
    }
    short.simulate().expect("the 1-hour run completes");
    long.simulate().expect("the 24-hour run completes");

    let short_batches = short.flushed_batches().to_vec();
    let long_batches = long.flushed_batches().to_vec();
    let short_first = short_batches.first().expect("the 1-hour run records rows");
    let long_first = long_batches.first().expect("the 24-hour run records rows");
    assert!(
        !short_first.schema().fields().is_empty(),
        "the comparison must cover a non-empty verbosity-7 schema"
    );
    assert_eq!(
        short_first.schema().fields().len(),
        long_first.schema().fields().len(),
        "both runs record the same verbosity-7 frame schema"
    );

    let mut differing: Vec<String> = Vec::new();
    for (i, field) in short_first.schema().fields().iter().enumerate() {
        assert_eq!(
            field.name(),
            long_first.schema().field(i).name(),
            "both runs record the same verbosity-7 frame schema"
        );
        let short_row0 = short_first.column(i).slice(0, 1);
        let long_row0 = long_first.column(i).slice(0, 1);
        if short_row0.to_data() != long_row0.to_data() {
            differing.push(field.name().clone());
        }
    }
    assert!(
        differing.is_empty(),
        "the two runs replay the same day, so the first production row must \
         match column for column; {} of {} columns differ: {differing:?}",
        differing.len(),
        short_first.schema().fields().len()
    );
}

/// A typical-year clock skips Feb 29, but warm-up still executes a full
/// day's steps. A sub-day run starting before that skip needs coverage through
/// the skipped day's mapped end, not merely through start + 24 h.
#[test]
fn warmup_coverage_accounts_for_a_skipped_leap_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = start_before_skipped_leap_day();
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(24)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "",
    ))
    .expect("the dwelling builds");

    assert!(
        matches!(dwelling.health().warmup, WarmupOutcome::Ran { days_run, .. } if days_run >= 1),
        "default warm-up must run at least one day, got {:?}",
        dwelling.health().warmup
    );
    dwelling.simulate().expect("the 1-hour run completes");
    let warnings = dwelling.take_warnings();
    let coverage = coverage_warnings(&warnings);
    assert_eq!(
        coverage.len(),
        1,
        "the 24-row schedule does not cover warm-up's mapped reads through March 1, \
         got {warnings:?}"
    );
    let mapped_warmup_end = (start + Duration::hours(48)).to_string();
    assert!(
        coverage[0].message.contains("missing end coverage")
            && coverage[0].message.contains(&mapped_warmup_end),
        "the warning names the warm-up end after the skipped Feb 29, {mapped_warmup_end}: {}",
        coverage[0].message
    );
}

/// A skipped day that starts exactly when the replay ends is outside the
/// replay's half-open reads. The one-past clock position maps to March 1,
/// but the last actual read is February 28's final row, so a 24-row schedule
/// is sufficient and must not acquire a false coverage warning.
#[test]
fn warmup_coverage_excludes_a_skipped_day_that_begins_at_replay_end() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = denver_offset()
        .with_ymd_and_hms(2024, 2, 28, 0, 0, 0)
        .single()
        .expect("a valid start");
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(24)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "",
    ))
    .expect("the dwelling builds");

    assert!(
        matches!(dwelling.health().warmup, WarmupOutcome::Ran { .. }),
        "the boundary run must execute its warm-up replay, got {:?}",
        dwelling.health().warmup
    );
    dwelling.simulate().expect("the 1-hour run completes");
    assert!(
        coverage_warnings(&dwelling.take_warnings()).is_empty(),
        "the replay reads only February 28, which the 24-row schedule covers"
    );
}

/// The same sub-day run over the same short schedule with warm-up disabled:
/// the checked span stays the production duration, so a 2-hour schedule
/// covering a 1-hour run emits no coverage warning.
#[test]
fn sub_day_run_without_warmup_emits_no_coverage_warning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = denver_start();
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(2)),
    );
    let mut dwelling = Dwelling::from_config(config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "warmup = \"disabled\"",
    ))
    .expect("the dwelling builds");

    assert_eq!(
        dwelling.health().warmup,
        WarmupOutcome::Disabled,
        "the run must run with warm-up disabled"
    );

    dwelling.simulate().expect("the 1-hour run completes");
    let warnings = dwelling.take_warnings();
    assert!(
        coverage_warnings(&warnings).is_empty(),
        "a 2-hour schedule covers a 1-hour run without warm-up, got {warnings:?}"
    );
}

/// Over typical weather without Feb 29, a 48-hour run starting at
/// 2024-02-28T00:00 skips Feb 29 and simulates only Feb 28's 24 hours.
/// A 24-row explicit schedule covering every actual read must not emit a
/// spurious coverage warning, whether warm-up is disabled or enabled.
#[test]
fn production_coverage_follows_mapped_reads_across_skipped_leap_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = home_without_hvac_control(dir.path());
    let start = denver_offset()
        .with_ymd_and_hms(2024, 2, 28, 0, 0, 0)
        .single()
        .expect("a valid start");
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(24)),
    );

    for (label, warmup) in [("disabled", "warmup = \"disabled\""), ("enabled", "")] {
        let mut dwelling =
            Dwelling::from_config(config(home.clone(), schedule.clone(), start, 48, warmup))
                .expect("the dwelling builds");
        if label == "enabled" {
            assert!(
                matches!(dwelling.health().warmup, WarmupOutcome::Ran { .. }),
                "default warm-up must run, got {:?}",
                dwelling.health().warmup
            );
        }
        dwelling.simulate().expect("the run completes");
        let batches = dwelling.flushed_batches();
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(
            rows, 96,
            "skipping Feb 29 simulates only Feb 28's 96 quarter-hour steps ({label})"
        );
        let warnings = dwelling.take_warnings();
        assert!(
            coverage_warnings(&warnings).is_empty(),
            "a 24-row schedule covering every mapped read must not warn uncovered \
             with warm-up {label}, got {warnings:?}"
        );
    }
}

/// Starting just after midnight makes the replay's final step land on the
/// skipped Feb 29. The mapped replay end must widen the assembly clock enough
/// to hold all 96 replay steps rather than rejecting the step beyond the raw
/// horizon.
#[test]
fn warmup_replay_clock_holds_full_day_across_partial_skipped_leap_day() {
    let dir = tempfile::tempdir().expect("temp dir");
    let start = denver_offset()
        .with_ymd_and_hms(2024, 2, 28, 0, 20, 0)
        .single()
        .expect("a valid start");
    let schedule = write_schedule(
        dir.path(),
        &timestamped_csv(start, Duration::hours(1), Some(48)),
    );
    let mut run_config = config(
        home_without_hvac_control(dir.path()),
        schedule,
        start,
        1,
        "",
    );
    run_config.settings.sim_config.duration = Duration::minutes(30);
    let mut dwelling = Dwelling::from_config(run_config)
        .expect("the build's warm-up must execute its complete replay");

    assert!(
        matches!(dwelling.health().warmup, WarmupOutcome::Ran { .. }),
        "the partial skipped-day replay must run, got {:?}",
        dwelling.health().warmup
    );
    dwelling.simulate().expect("the production run completes");
    assert!(
        coverage_warnings(&dwelling.take_warnings()).is_empty(),
        "the 48-row schedule covers the replay and production reads"
    );
}
