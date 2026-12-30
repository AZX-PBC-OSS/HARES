//! The surface-independent forcing is computed once per parsed-weather
//! handle and time grid and shared across the dwellings built from that
//! handle.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::{Array, Float64Array, RecordBatch};
use arrow::compute::concat_batches;
use chrono::{DateTime, Duration};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings, FORCE_PER_STEP_FORCING,
    SimulationConfig,
};

/// The forcing counters this file probes (`FORCING_TABLES_LIVE`,
/// `FORCING_COMPUTATIONS`) are process-global, and the probes' assertions
/// assume no sibling construction or drop runs between their samples.
/// nextest runs each test in its own process, where the lock is
/// uncontended; in-process runners (plain `cargo test`, the coverage
/// job's llvm-cov run) execute the tests on shared threads, so every
/// test here holds the lock for its whole body and the samples read the
/// counters alone.
static COUNTER_EXCLUSIVITY: Mutex<()> = Mutex::new(());

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a() -> PathBuf {
    repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn canonical_weather() -> PathBuf {
    repo_root().join("data/examples/USA_CO_Denver.epw")
}

/// A `FixedOffset` parsed from an RFC 3339 string: the offset travels with
/// the instant, which is what the site-offset tests need.
fn start_at(rfc3339: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(rfc3339).expect("start time")
}

fn sim_config(
    start_time: DateTime<chrono::FixedOffset>,
    days: i64,
    time_res_s: i64,
    civil_timezone: Option<&str>,
) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::days(days),
        time_res: Duration::seconds(time_res_s),
        reports: vec![hares_input::ReportSpec {
            name: "frame".to_owned(),
            selection: hares_input::Selection::Verbosity(2),
            frequency: Default::default(),
            destination: hares_input::Destination::Memory,
        }],
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: civil_timezone.map(str::to_owned),
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

fn cz4a_config(
    start_time: DateTime<chrono::FixedOffset>,
    days: i64,
    warmup_s: Option<u64>,
    civil_timezone: Option<&str>,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(canonical_weather()),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            // The warm-up rides the sim config's warmup field: on for the
            // callers that pass a day count, disabled for the rest.
            sim_config: {
                let mut sim = sim_config(start_time, days, 900, civil_timezone);
                if warmup_s.is_some() {
                    sim.warmup = hares_input::Warmup::default();
                }
                sim
            },
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// Runs one dwelling twice, once with the shared forcing table and once
/// with the per-step computation, and returns both runs' memory frames.
fn table_and_per_step_frames(config: DwellingConfig) -> (RecordBatch, RecordBatch) {
    let table_run = run_frame(&config);

    FORCE_PER_STEP_FORCING.store(true, Ordering::SeqCst);
    let per_step_run =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_frame(&config)));
    FORCE_PER_STEP_FORCING.store(false, Ordering::SeqCst);
    (table_run, per_step_run.expect("per-step run"))
}

fn run_frame(config: &DwellingConfig) -> RecordBatch {
    let mut dwelling = Dwelling::from_config(config.clone()).expect("build");
    run_frame_from_dwelling(&mut dwelling)
}

/// Runs one already-built dwelling and returns its concatenated memory
/// frames: the frame the cache's eviction tests compare.
fn run_frame_from_dwelling(dwelling: &mut Dwelling) -> RecordBatch {
    let result = dwelling.simulate().expect("run");
    let batches: Vec<_> = result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect();
    let schema = batches.first().expect("the run recorded rows").schema();
    concat_batches(&schema, &batches).expect("batches of one run share a schema")
}

/// Asserts every column of `actual` equals `expected` bitwise; `Float64`
/// columns compare bit patterns so a `-0.0`/`0.0` or NaN-payload change is
/// a difference, not an equality.
fn assert_frames_bitwise_equal(expected: &RecordBatch, actual: &RecordBatch, context: &str) {
    assert_eq!(
        expected.schema(),
        actual.schema(),
        "{context}: column sets differ"
    );
    assert_eq!(
        expected.num_rows(),
        actual.num_rows(),
        "{context}: row counts differ"
    );
    for (field, (want, got)) in expected
        .schema()
        .fields()
        .iter()
        .zip(expected.columns().iter().zip(actual.columns()))
    {
        let name = field.name();
        match (
            want.as_any().downcast_ref::<Float64Array>(),
            got.as_any().downcast_ref::<Float64Array>(),
        ) {
            (Some(want), Some(got)) => {
                assert_eq!(
                    want.nulls(),
                    got.nulls(),
                    "{context}: column '{name}': null masks differ"
                );
                for (row, (w, g)) in want.values().iter().zip(got.values()).enumerate() {
                    assert_eq!(
                        w.to_bits(),
                        g.to_bits(),
                        "{context}: column '{name}' row {row}: {w} vs {g}"
                    );
                }
            }
            _ => assert_eq!(
                want.to_data(),
                got.to_data(),
                "{context}: column '{name}' differs"
            ),
        }
    }
}

/// One set of shared cz4a handles: the weather, schedule, defaults and
/// HPXML parsed once, shared by every blueprint the tests build from them.
struct SharedCz4a {
    weather: Arc<hares_input::ParsedWeather>,
    schedule: Arc<hares_input::ParsedSchedule>,
    defaults: Arc<hares_input::ParsedDefaults>,
    hpxml: Arc<hares_input::ParsedHpxml>,
}

impl SharedCz4a {
    fn new() -> Self {
        let weather = Arc::new(
            hares_input::ParsedWeather::parse(
                &hares_input::WeatherInput::Path(canonical_weather()),
            )
            .expect("weather parses"),
        );
        let schedule = Arc::new(
            hares_input::ParsedSchedule::parse(
                &hares_input::InputSource::Path(cz4a().join("schedule.csv")),
                Some(weather.meta()),
            )
            .expect("schedule parses"),
        );
        let defaults = Arc::new(
            hares_input::ParsedDefaults::parse(&hares_input::DefaultsSource::directory(
                repo_root().join("python/hares/defaults"),
            ))
            .expect("defaults load"),
        );
        let hpxml = Arc::new(
            hares_input::ParsedHpxml::parse(&hares_input::InputSource::Path(
                cz4a().join("building.xml"),
            ))
            .expect("hpxml parses"),
        );
        Self {
            weather,
            schedule,
            defaults,
            hpxml,
        }
    }

    /// A blueprint over the shared handles with the settings given: the
    /// construction whose forcing resolution the tests measure.
    fn blueprint(&self, settings: DwellingSettings) -> Arc<DwellingBlueprint> {
        let inputs = hares_input::ParsedInputs::from_handles(
            Arc::clone(&self.hpxml),
            Some(Arc::clone(&self.schedule)),
            Arc::clone(&self.weather),
            Arc::clone(&self.defaults),
            None,
        )
        .expect("the shared inputs assemble");
        hares_core::DwellingBlueprintBuilder::new(inputs, settings)
            .expect("the builder builds")
            .freeze()
            .expect("the blueprint freezes")
    }
}

/// The cz4a settings at the start and duration given.
fn cz4a_settings(start_time: DateTime<chrono::FixedOffset>, days: i64) -> DwellingSettings {
    DwellingSettings {
        sim_config: sim_config(start_time, days, 900, None),
        overrides: None,
        bldg_id: 1,
        patches: None,
    }
}

/// `forcing_computed_once_per_weather_and_time_grid`: three dwellings built
/// from one parsed-weather handle on one time grid step ten steps each; the
/// forcing computation counter moves by one (the table resolved once on the
/// handle), not by the thirty per-step computations the duplicated path
/// performs.
#[test]
fn forcing_computed_once_per_weather_and_time_grid() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);

    let shared = SharedCz4a::new();
    let blueprint = shared.blueprint(cz4a_settings(start_at("2024-02-27T00:00:00-07:00"), 1));
    let mut dwellings = Vec::new();
    for _ in 1..=3 {
        dwellings.push(blueprint.build().expect("build"));
    }
    for dwelling in &mut dwellings {
        for _ in 0..10 {
            dwelling.step().expect("step");
        }
    }

    let after = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);
    let computations = after - before;
    assert_eq!(
        computations, 1,
        "the forcing must be computed once for the three dwellings on one \
         weather file and time grid, got {computations} computations"
    );
}

/// `forcing_table_run_equals_uncached_run`: the cz4a fixtures run with the
/// shared table and with the per-step computation give bitwise-equal
/// frames: the leap-day window, the weather-wrap window, and the two-day
/// warm-up variant. The windows are the fixtures' shapes at reduced
/// durations so the debug test build stays inside its timeout; the
/// full-duration bitwise proof is the golden compare's own.
#[test]
fn forcing_table_run_equals_uncached_run() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let cases = [
        ("leap day", "2024-02-27T00:00:00-07:00", 5, Some(604_800)),
        (
            "weather wrap",
            "2023-12-30T00:00:00-07:00",
            4,
            Some(604_800),
        ),
        (
            "two-day warm-up",
            "2023-01-15T00:00:00-07:00",
            1,
            Some(172_800),
        ),
    ];
    for (name, start, days, warmup_s) in cases {
        let config = cz4a_config(start_at(start), days, warmup_s, None);
        let (with_table, per_step) = table_and_per_step_frames(config);
        assert_frames_bitwise_equal(&per_step, &with_table, name);
    }
}

/// The DST fixture's shape: a run across a spring-forward transition with a
/// civil timezone keeps the shared table on standard time and gives
/// bitwise-equal frames both ways.
#[test]
fn forcing_table_run_equals_uncached_run_across_dst() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = cz4a_config(
        start_at("2023-03-10T00:00:00-07:00"),
        4,
        Some(604_800),
        Some("America/Denver"),
    );
    let (with_table, per_step) = table_and_per_step_frames(config);
    assert_frames_bitwise_equal(&per_step, &with_table, "dst");
}

/// The consumer run shape: a ResStock home with an equipment override and
/// no warm-up, one day at 900 s, bitwise-equal frames both ways.
#[test]
fn forcing_table_run_equals_uncached_run_consumer_shape() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = resstock_config_at_step(900);
    let (with_table, per_step) = table_and_per_step_frames(config);
    assert_frames_bitwise_equal(&per_step, &with_table, "consumer shape");
}

/// The same elevation-derived ResStock shape at the direct, interpolate and
/// downsample layouts: the eager forcing table and the
/// `FORCE_PER_STEP_FORCING` path agree bitwise at 3600 s, 900 s and 7200 s,
/// so the site-resolved pressure enters both paths identically.
#[test]
fn forcing_table_run_equals_uncached_run_resstock_across_layouts() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (name, step_s) in [
        ("direct", 3600i64),
        ("interpolate", 900),
        ("downsample", 7200),
    ] {
        let (with_table, per_step) = table_and_per_step_frames(resstock_config_at_step(step_s));
        assert_frames_bitwise_equal(&per_step, &with_table, name);
    }
}

/// The ResStock consumer shape at the given step: one home, one day, an
/// equipment override and no warm-up.
fn resstock_config_at_step(step_s: i64) -> DwellingConfig {
    DwellingConfig {
        hpxml: hares_input::InputSource::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/bldg0176227/home.xml"),
        ),
        schedule: Some(hares_input::InputSource::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/bldg0176227/in.schedules.csv"),
        )),
        weather: hares_input::WeatherInput::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
        ),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(start_at("2018-01-01T00:00:00-08:00"), 1, step_s, None),
            overrides: Some(serde_json::json!({"Gas Water Heater": {"ua_w_per_k": 2.0}})),
            bldg_id: 176_227,
            patches: None,
        },
        zone_manifest: None,
    }
}

fn subhourly_config(
    start: &str,
    days: i64,
    weather_year: hares_input::WeatherYear,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(
            repo_root().join("tests/fixtures/weather/psm3_15min_2019.csv"),
        ),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: {
                let mut sim = sim_config(start_at(start), days, 900, None);
                sim.weather_year = weather_year;
                sim
            },
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// A cz4a run over the 15-minute PSM3 weather fixture at its own 900 s
/// step: the four records of one hour are distinct, so the consecutive
/// record cache must key on the source interval, not the hour. A cache
/// keyed on the hour would alias the four records and drift the table's
/// rows from the per-step computation.
#[test]
fn forcing_table_run_equals_uncached_run_subhourly() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = subhourly_config(
        "2019-06-01T00:00:00-07:00",
        1,
        hares_input::WeatherYear::Typical,
    );
    let (with_table, per_step) = table_and_per_step_frames(config);
    assert_frames_bitwise_equal(&per_step, &with_table, "subhourly typical");
}

/// The same sub-hourly file read under the actual-year rule: the run
/// crosses a midnight, so the cache must key on the calendar date as well
/// as the source interval. The table equals the per-step computation
/// bitwise.
#[test]
fn forcing_table_run_equals_uncached_run_subhourly_actual_year() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = subhourly_config(
        "2019-06-01T00:00:00-07:00",
        2,
        hares_input::WeatherYear::Actual,
    );
    let (with_table, per_step) = table_and_per_step_frames(config);
    assert_frames_bitwise_equal(&per_step, &with_table, "subhourly actual");
}

/// An actual-year run whose file lacks an interior day fails the
/// forcing-table build, naming the missing step and keeping the underlying
/// cause: the record lookup's error propagates immediately and is never
/// cached, so a gap in the middle of the run cannot be masked by the
/// previous step's record.
#[test]
fn actual_year_interior_missing_record_fails_the_forcing_build() {
    use chrono::{NaiveDateTime, Timelike};

    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let source = repo_root().join("tests/fixtures/weather/G0600770_restamped_2020.csv");
    let text = std::fs::read_to_string(&source).expect("the fixture reads");
    let gap_date = chrono::NaiveDate::from_ymd_opt(2020, 6, 15).expect("a real date");
    // The CSV's rows are hour-ending, so a row stamped midnight belongs to
    // the previous day's hour 24; the gap removes the records effective on
    // the gap date, its first slot included.
    let gapped: String = text
        .lines()
        .filter(|line| {
            let Some(stamp) = line.split(',').next() else {
                return true;
            };
            let Ok(dt) = NaiveDateTime::parse_from_str(stamp.trim(), "%Y-%m-%d %H:%M:%S") else {
                return true;
            };
            let effective = if dt.hour() == 0 {
                dt.date() - chrono::Days::new(1)
            } else {
                dt.date()
            };
            effective != gap_date
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        gapped.lines().count() < text.lines().count(),
        "the gap removes the day's records"
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let weather = dir.path().join("gapped_2020.csv");
    std::fs::write(&weather, gapped).expect("write the gapped weather");

    let config = DwellingConfig {
        hpxml: hares_input::InputSource::Path(cz4a().join("building.xml")),
        schedule: Some(hares_input::InputSource::Path(cz4a().join("schedule.csv"))),
        weather: hares_input::WeatherInput::Path(weather),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: {
                let mut sim = sim_config(start_at("2020-06-13T00:00:00-07:00"), 4, 900, None);
                sim.weather_year = hares_input::WeatherYear::Actual;
                sim
            },
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    };
    let err = match Dwelling::from_config(config) {
        Ok(_) => panic!("the interior gap must fail the build"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("2020-06-15 00:00:00"),
        "the error names the first missing step: {message}"
    );
    assert!(
        message.contains("weather read failed"),
        "the error keeps the underlying cause: {message}"
    );
}

/// `forcing_key_differs_by_first_hour`: two blueprints over one
/// parsed-weather handle that differ only in the first-hour rule hold
/// different tables on that handle: the rule changes which records the
/// run's first hour's steps read.
#[test]
fn forcing_key_differs_by_first_hour() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let shared = SharedCz4a::new();
    let mut first_settings = cz4a_settings(start_at("2024-02-27T00:00:00-07:00"), 1);
    let mut second_settings = first_settings.clone();
    first_settings.sim_config.first_hour_interpolation = hares_input::FirstHour::Hour24;
    second_settings.sim_config.first_hour_interpolation = hares_input::FirstHour::Hour1;

    let first = shared.blueprint(first_settings).build().expect("build");
    let second = shared.blueprint(second_settings).build().expect("build");

    let first_key = first.environment.forcing_key().clone();
    let second_key = second.environment.forcing_key().clone();
    assert_ne!(
        first_key, second_key,
        "two first-hour rules on one weather file must key differently"
    );
    let first_table = first.environment.forcing_table().expect("table").clone();
    let second_table = second.environment.forcing_table().expect("table").clone();
    assert!(
        !std::sync::Arc::ptr_eq(&first_table, &second_table),
        "different keys must not share a table"
    );
}

/// `forcing_table_shared_across_dst_rules`: two blueprints over one
/// parsed-weather handle that differ only in their daylight-saving rule (an
/// explicit civil timezone versus none) read one `Arc<ForcingTable>`. The
/// forcing is local standard time, so a DST rule is never a key input.
#[test]
fn forcing_table_shared_across_dst_rules() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let shared = SharedCz4a::new();
    let standard = shared
        .blueprint(cz4a_settings(start_at("2023-07-01T00:00:00-07:00"), 1))
        .build()
        .expect("build");
    let mut civil_settings = cz4a_settings(start_at("2023-07-01T00:00:00-07:00"), 1);
    civil_settings.sim_config.civil_timezone = Some("America/Denver".to_string());
    let civil = shared.blueprint(civil_settings).build().expect("build");

    assert_eq!(
        standard.environment.forcing_key(),
        civil.environment.forcing_key(),
        "the forcing keys must be equal across DST rules"
    );
    let standard_table = standard.environment.forcing_table().expect("table").clone();
    let civil_table = civil.environment.forcing_table().expect("table").clone();
    assert!(
        Arc::ptr_eq(&standard_table, &civil_table),
        "a DST rule must not key the forcing table: both runs share one"
    );
}

/// `forcing_key_differs_by_start_date`: two blueprints over one
/// parsed-weather handle that differ only in start date produce different
/// keys and different tables on that handle.
#[test]
fn forcing_key_differs_by_start_date() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let shared = SharedCz4a::new();
    let first = shared
        .blueprint(cz4a_settings(start_at("2024-02-27T00:00:00-07:00"), 1))
        .build()
        .expect("build");
    let second = shared
        .blueprint(cz4a_settings(start_at("2024-03-27T00:00:00-07:00"), 1))
        .build()
        .expect("build");

    let first_key = first.environment.forcing_key().clone();
    let second_key = second.environment.forcing_key().clone();
    assert_ne!(
        first_key, second_key,
        "two start dates on one weather file must key differently"
    );
    let first_table = first.environment.forcing_table().expect("table").clone();
    let second_table = second.environment.forcing_table().expect("table").clone();
    assert!(
        !std::sync::Arc::ptr_eq(&first_table, &second_table),
        "different keys must not share a table"
    );
}

/// `forcing_key_differs_by_utc_offset_at_equal_instant`: two blueprints
/// over one parsed-weather handle whose start instants are equal but whose
/// site offsets differ get different keys and different tables on that
/// handle, and each frame equals its per-step run bitwise; a second pair
/// sharing the naive local start at two offsets keys the same except in
/// the offset field, and their tables differ in the solar position rows.
#[test]
fn forcing_key_differs_by_utc_offset_at_equal_instant() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let shared = SharedCz4a::new();
    let settings_at_offset = |offset_h: f64, start: &str| {
        let mut settings = cz4a_settings(start_at(start), 2);
        settings.sim_config.site_location = hares_input::SiteLocationOverride {
            utc_offset_h: Some(offset_h),
            ..hares_input::SiteLocationOverride::default()
        };
        settings
    };

    // The same instant, two offsets: 2023-01-01T00:00:00-07:00 and
    // 2023-01-01T02:00:00-05:00 are the same moment.
    let west = shared
        .blueprint(settings_at_offset(-7.0, "2023-01-01T00:00:00-07:00"))
        .build()
        .expect("build");
    let mountain = shared
        .blueprint(settings_at_offset(-5.0, "2023-01-01T02:00:00-05:00"))
        .build()
        .expect("build");
    assert_ne!(
        west.environment.forcing_key(),
        mountain.environment.forcing_key(),
        "the same instant at two resolved offsets must key differently"
    );
    assert_ne!(
        west.environment.forcing_key().local_start,
        mountain.environment.forcing_key().local_start,
        "the same instant at two offsets has different local wall clocks"
    );
    let west_table = west.environment.forcing_table().expect("table").clone();
    let mountain_table = mountain.environment.forcing_table().expect("table").clone();
    assert!(
        !std::sync::Arc::ptr_eq(&west_table, &mountain_table),
        "different keys must not share a table"
    );

    // Each offset's run equals its per-step run bitwise.
    let config_at_offset = |offset_h: f64, start: &str| {
        let mut config = cz4a_config(start_at(start), 2, None, None);
        config.settings.sim_config.site_location = hares_input::SiteLocationOverride {
            utc_offset_h: Some(offset_h),
            ..hares_input::SiteLocationOverride::default()
        };
        config
    };
    let (west_with_table, west_per_step) =
        table_and_per_step_frames(config_at_offset(-7.0, "2023-01-01T00:00:00-07:00"));
    assert_frames_bitwise_equal(&west_per_step, &west_with_table, "west of the instant pair");
    let (east_with_table, east_per_step) =
        table_and_per_step_frames(config_at_offset(-5.0, "2023-01-01T02:00:00-05:00"));
    assert_frames_bitwise_equal(&east_per_step, &east_with_table, "east of the instant pair");

    // The same naive local start, two offsets: two instants two hours
    // apart, whose keys differ only in the offset field.
    let west = shared
        .blueprint(settings_at_offset(-7.0, "2023-01-01T00:00:00-07:00"))
        .build()
        .expect("build");
    let east = shared
        .blueprint(settings_at_offset(-5.0, "2023-01-01T00:00:00-07:00"))
        .build()
        .expect("build");
    let west_key = west.environment.forcing_key().clone();
    let east_key = east.environment.forcing_key().clone();
    assert_ne!(west_key.utc_offset_secs, east_key.utc_offset_secs);
    assert_eq!(
        west_key.local_start, east_key.local_start,
        "the pair shares the naive local start"
    );
    let rest_of_west = ForcingKeyFields::of(&west_key);
    let rest_of_east = ForcingKeyFields::of(&east_key);
    assert_eq!(
        rest_of_west, rest_of_east,
        "the keys differ only in the offset field"
    );

    // The instants differ, so the solar position rows differ.
    let west_table = west.environment.forcing_table().expect("table").clone();
    let east_table = east.environment.forcing_table().expect("table").clone();
    assert!(
        !std::sync::Arc::ptr_eq(&west_table, &east_table),
        "different offsets must not share a table"
    );
    assert_ne!(
        west_table.row(12).solar_azimuth_deg,
        east_table.row(12).solar_azimuth_deg,
        "two instants two hours apart sit at different solar azimuths"
    );
}

/// The projection of a `ForcingKey` onto every field but the UTC offset,
/// for the differ-only-in-offset assertion.
#[derive(Debug, PartialEq, Eq)]
struct ForcingKeyFields {
    time_res_secs: u32,
    local_start: chrono::NaiveDateTime,
    horizon_steps: u64,
    latitude_bits: u64,
    longitude_bits: u64,
    elevation_bits: u64,
}

impl ForcingKeyFields {
    fn of(key: &hares_input::ForcingKey) -> Self {
        Self {
            time_res_secs: key.time_res_secs,
            local_start: key.local_start,
            horizon_steps: key.horizon_steps,
            latitude_bits: key.latitude_bits,
            longitude_bits: key.longitude_bits,
            elevation_bits: key.elevation_bits,
        }
    }
}

/// `blueprints_from_different_hpxml_share_forcing`: two runs whose HPXML
/// differs (one with PV, one without) over one parsed-weather handle hold
/// the same forcing table.
#[test]
fn blueprints_from_different_hpxml_share_forcing() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let inputs = SharedInputs::new();
    let weather = Arc::new(
        hares_input::ParsedWeather::parse(&hares_input::WeatherInput::Path(
            inputs.dir.path().join("weather.epw"),
        ))
        .expect("weather parses"),
    );
    let schedule = Arc::new(
        hares_input::ParsedSchedule::parse(
            &hares_input::InputSource::Path(inputs.dir.path().join("schedule.csv")),
            Some(weather.meta()),
        )
        .expect("schedule parses"),
    );
    let defaults = Arc::new(
        hares_input::ParsedDefaults::parse(&hares_input::DefaultsSource::directory(
            repo_root().join("python/hares/defaults"),
        ))
        .expect("defaults load"),
    );
    let settings = DwellingSettings {
        sim_config: sim_config(start_at("2023-01-01T00:00:00-07:00"), 1, 900, None),
        overrides: None,
        bldg_id: 1,
        patches: None,
    };

    let blueprint_for = |hpxml_path: &Path| {
        let hpxml = Arc::new(
            hares_input::ParsedHpxml::parse(&hares_input::InputSource::Path(
                hpxml_path.to_path_buf(),
            ))
            .expect("hpxml parses"),
        );
        let parsed = hares_input::ParsedInputs::from_handles(
            hpxml,
            Some(Arc::clone(&schedule)),
            Arc::clone(&weather),
            Arc::clone(&defaults),
            None,
        )
        .expect("the shared inputs assemble");
        hares_core::DwellingBlueprintBuilder::new(parsed, settings.clone())
            .expect("the builder builds")
            .freeze()
            .expect("the blueprint freezes")
    };

    let base = blueprint_for(&repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
        .build()
        .expect("build");
    let pv = blueprint_for(&repo_root().join("tests/fixtures/hpxml/ochre_samples/base-pv.xml"))
        .build()
        .expect("build");

    let base_table = base.environment.forcing_table().expect("table").clone();
    let pv_table = pv.environment.forcing_table().expect("table").clone();
    assert!(
        std::sync::Arc::ptr_eq(&base_table, &pv_table),
        "two HPXMLs over one weather handle on one grid share the forcing table"
    );
}

/// `azimuth_change_shares_the_table`: two HPXMLs that differ only in a
/// wall's azimuth, built over one parsed-weather handle, share one table
/// and produce different frames, each bitwise equal to its per-step run.
#[test]
fn azimuth_change_shares_the_table() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let inputs = SharedInputs::new();
    let base_xml = repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let original = std::fs::read_to_string(&base_xml).expect("read base.xml");
    let turned = original.replacen("<Azimuth>0</Azimuth>", "<Azimuth>90</Azimuth>", 1);
    assert_ne!(original, turned, "the fixture has a wall azimuth to turn");
    let turned_path = inputs.dir.path().join("turned.xml");
    std::fs::write(&turned_path, &turned).expect("write the turned HPXML");

    let weather = Arc::new(
        hares_input::ParsedWeather::parse(&hares_input::WeatherInput::Path(
            inputs.dir.path().join("weather.epw"),
        ))
        .expect("weather parses"),
    );
    let schedule = Arc::new(
        hares_input::ParsedSchedule::parse(
            &hares_input::InputSource::Path(inputs.dir.path().join("schedule.csv")),
            Some(weather.meta()),
        )
        .expect("schedule parses"),
    );
    let defaults = Arc::new(
        hares_input::ParsedDefaults::parse(&hares_input::DefaultsSource::directory(
            repo_root().join("python/hares/defaults"),
        ))
        .expect("defaults load"),
    );
    let settings = DwellingSettings {
        sim_config: sim_config(start_at("2023-01-01T00:00:00-07:00"), 1, 900, None),
        overrides: None,
        bldg_id: 1,
        patches: None,
    };
    let blueprint_for = |hpxml_path: &Path| {
        let hpxml = Arc::new(
            hares_input::ParsedHpxml::parse(&hares_input::InputSource::Path(
                hpxml_path.to_path_buf(),
            ))
            .expect("hpxml parses"),
        );
        let parsed = hares_input::ParsedInputs::from_handles(
            hpxml,
            Some(Arc::clone(&schedule)),
            Arc::clone(&weather),
            Arc::clone(&defaults),
            None,
        )
        .expect("the shared inputs assemble");
        hares_core::DwellingBlueprintBuilder::new(parsed, settings.clone())
            .expect("the builder builds")
            .freeze()
            .expect("the blueprint freezes")
    };

    let straight = blueprint_for(&base_xml).build().expect("build");
    let turned = blueprint_for(&turned_path).build().expect("build");

    let straight_table = straight.environment.forcing_table().expect("table").clone();
    let turned_table = turned.environment.forcing_table().expect("table").clone();
    assert!(
        std::sync::Arc::ptr_eq(&straight_table, &turned_table),
        "an azimuth change is geometry, never a forcing key input: one table"
    );

    // Each azimuth's frame equals its per-step run bitwise, and the two
    // azimuths' frames differ.
    let (straight_with_table, straight_per_step) =
        table_and_per_step_frames(base_config(&base_xml, &inputs));
    assert_frames_bitwise_equal(&straight_per_step, &straight_with_table, "straight");
    let (turned_with_table, turned_per_step) =
        table_and_per_step_frames(base_config(&turned_path, &inputs));
    assert_frames_bitwise_equal(&turned_per_step, &turned_with_table, "turned");
    assert_ne!(straight_with_table.num_rows(), 0, "both runs record rows");
    assert_batches_differ(
        &straight_with_table,
        &turned_with_table,
        "the azimuths' frames",
    );
}

/// Asserts two frames differ somewhere in their f64 columns: two runs that
/// must not coincide do.
fn assert_batches_differ(a: &RecordBatch, b: &RecordBatch, context: &str) {
    assert_eq!(a.schema(), b.schema(), "{context}: schemas");
    assert_eq!(a.num_rows(), b.num_rows(), "{context}: row counts");
    let mut any_difference = false;
    for (left, right) in a.columns().iter().zip(b.columns()) {
        if let (Some(l), Some(r)) = (
            left.as_any().downcast_ref::<Float64Array>(),
            right.as_any().downcast_ref::<Float64Array>(),
        ) {
            for (w, g) in l.values().iter().zip(r.values()) {
                if w.to_bits() != g.to_bits() {
                    any_difference = true;
                }
            }
        }
    }
    assert!(any_difference, "{context}: the frames must differ");
}

/// One temp directory holding the synthetic weather and schedule both
/// runs of a differential read: the same file, so the same content
/// identity.
struct SharedInputs {
    dir: tempfile::TempDir,
}

impl SharedInputs {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("schedule.csv"), build_schedule_csv())
            .expect("write schedule");
        std::fs::write(dir.path().join("weather.epw"), build_epw_8760()).expect("write weather");
        Self { dir }
    }
}

/// The base fixture's config over the shared synthetic weather and
/// schedule.
fn base_config(hpxml_path: &Path, inputs: &SharedInputs) -> DwellingConfig {
    DwellingConfig {
        hpxml: hares_input::InputSource::Path(hpxml_path.to_path_buf()),
        schedule: Some(hares_input::InputSource::Path(
            inputs.dir.path().join("schedule.csv"),
        )),
        weather: hares_input::WeatherInput::Path(inputs.dir.path().join("weather.epw")),
        defaults: hares_input::DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(start_at("2023-01-01T00:00:00-07:00"), 1, 900, None),
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// The schedule columns the base fixture's event equipment and wet
/// appliances run on. The setpoint column is read in the OS-HPXML
/// Fahrenheit convention, so its values are Fahrenheit: these resolve to
/// the 20.0-21.5 C heating setpoints the column states.
fn build_schedule_csv() -> String {
    [
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,hot_water_clothes_washer,hot_water_dishwasher,heating_setpoint",
        "2021-01-01T00:00:00-07:00,1.0,0.10,0.10,0.10,0.10,0.10,0.10,68.0",
        "2021-01-01T00:15:00-07:00,1.0,0.20,0.20,0.20,0.20,0.20,0.20,68.9",
        "2021-01-01T00:30:00-07:00,1.0,0.30,0.30,0.30,0.30,0.30,0.30,69.8",
        "2021-01-01T00:45:00-07:00,1.0,0.40,0.40,0.40,0.40,0.40,0.40,70.7",
    ]
    .join("\n")
}

/// A synthetic annual EPW whose solar values make the solar position and
/// the per-surface irradiance matter. `variant` shifts the dry bulb and
/// dew point, so two variants are two distinct weather contents.
fn build_epw_8760() -> String {
    build_epw_8760_variant(0)
}

fn build_epw_8760_variant(variant: i32) -> String {
    use chrono::{Datelike, NaiveDate, Timelike};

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
            (10.0 + f64::from(variant) * 0.25).to_string(),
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

/// `dropped_dwellings_drop_their_forcing_tables`: the forcing tables are
/// the parsed-weather handles' own state, so a dwelling's construction
/// resolves its table once (one computation), the dwellings built from one
/// handle share it, and dropping the dwellings and their handles drops the
/// tables: the live-table count returns to its baseline. N distinct
/// weather contents, each constructed and dropped, leave no table behind:
/// the live count during holds exactly one table per live handle, and
/// after the drops exactly none.
#[test]
fn dropped_dwellings_drop_their_forcing_tables() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    const DISTINCT_WEATHERS: usize = 40;

    let before_live = hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed);
    let before_computations = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);

    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("schedule.csv"), build_schedule_csv()).expect("write schedule");

    let mut dwellings = Vec::new();
    for variant in 0..DISTINCT_WEATHERS {
        let weather_path = dir.path().join(format!("weather_{variant}.epw"));
        std::fs::write(&weather_path, build_epw_8760_variant(variant as i32))
            .expect("write weather");
        let config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                dir.path().join("schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(weather_path.clone()),
            defaults: hares_input::DefaultsSource::directory(
                repo_root().join("python/hares/defaults"),
            ),
            settings: DwellingSettings {
                sim_config: sim_config(start_at("2023-01-01T00:00:00-07:00"), 1, 900, None),
                overrides: None,
                bldg_id: i64::try_from(variant + 1).unwrap_or(1),
                patches: None,
            },
            zone_manifest: None,
        };
        dwellings.push(Dwelling::from_config(config).expect("build"));
    }

    let during_live = hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed);
    assert_eq!(
        during_live,
        before_live + DISTINCT_WEATHERS as u64,
        "one table per live handle while the dwellings are held, got {} \
         live tables for {DISTINCT_WEATHERS} live dwellings",
        during_live - before_live,
    );

    drop(dwellings);

    let after_live = hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed);
    assert_eq!(
        after_live,
        before_live,
        "dropped dwellings must drop their forcing tables with them; {} \
         tables stayed resident",
        after_live - before_live,
    );
    let after_computations = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);
    assert_eq!(
        after_computations,
        before_computations + DISTINCT_WEATHERS as u64,
        "one computation per distinct weather content, got {}",
        after_computations - before_computations,
    );
}

/// A parsed-weather handle for the cz4a fixture: the forcing cache's own
/// state, without the HPXML and defaults a dwelling build also parses.
fn cz4a_weather() -> hares_input::ParsedWeather {
    hares_input::ParsedWeather::parse(&hares_input::WeatherInput::Path(canonical_weather()))
        .expect("weather parses")
}

/// A distinct forcing key per start date: the fixture's grid shape, so the
/// cache tests can address tables directly without building a dwelling.
fn forcing_key_at(start: &str) -> hares_input::ForcingKey {
    let start = start_at(start);
    hares_input::ForcingKey {
        time_res_secs: 900,
        local_start: start.naive_local(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year: hares_input::WeatherYear::default(),
        utc_offset_secs: start.offset().local_minus_utc(),
        horizon_steps: 96,
        latitude_bits: 39.74f64.to_bits(),
        longitude_bits: (-104.99f64).to_bits(),
        elevation_bits: 1609.3f64.to_bits(),
    }
}

/// A distinct forcing key per marker: the fixture's grid shape with the
/// latitude bits varied, so the sweep test can publish many keys.
fn forcing_key_marker(marker: u32) -> hares_input::ForcingKey {
    let mut key = forcing_key_at("2024-02-27T00:00:00-07:00");
    key.latitude_bits = f64::from(marker).to_bits();
    key
}

/// A one-row table tagged by `marker`: the cache tests compare tables by
/// identity and by bits without building a real forcing.
fn tagged_table(marker: f64) -> hares_input::ForcingTable {
    hares_input::ForcingTable::from_rows(vec![hares_input::ForcingRow {
        humidity_ratio: marker,
        wet_bulb_c: marker,
        enthalpy_j_kg: marker,
        day_of_year: 1,
        weather_row_idx: 0,
        solar_altitude_deg: marker,
        solar_azimuth_deg: marker,
        mains_temp_c: marker,
        #[cfg(feature = "observe")]
        raw_day_of_year: 1,
        #[cfg(feature = "observe")]
        utc_day_of_year: 1,
    }])
}

/// The cache retains a table after the only dwelling that used it drops:
/// a second dwelling on the same grid reuses the retained table instead of
/// recomputing the forcing.
#[test]
fn forcing_cache_reuses_a_key_after_the_dwelling_drops() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);

    let shared = SharedCz4a::new();
    let settings = cz4a_settings(start_at("2024-02-27T00:00:00-07:00"), 1);
    drop(
        shared
            .blueprint(settings.clone())
            .build()
            .expect("the first dwelling"),
    );
    let second = shared
        .blueprint(settings)
        .build()
        .expect("the second dwelling");

    let after = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);
    assert_eq!(
        after - before,
        1,
        "the retained table serves the reuse, so the forcing is computed once"
    );
    drop(second);
}

/// Reusing a key makes it most recently used: once the caller drops its
/// own handle, the retained table survives the next capacity eviction.
#[test]
fn forcing_cache_reuse_promotes_a_key_before_capacity_eviction() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let weather = cz4a_weather();
    let reused_key = forcing_key_at("2024-02-27T00:00:00-07:00");
    let reused = weather
        .forcing_table(&reused_key, || Ok(tagged_table(1.0)))
        .expect("the reused table");
    for marker in 1..4u32 {
        drop(
            weather
                .forcing_table(&forcing_key_marker(marker), || Ok(tagged_table(2.0)))
                .expect("a filler table"),
        );
    }

    let promoted = weather
        .forcing_table(&reused_key, || Ok(tagged_table(9.0)))
        .expect("the cache hit");
    assert!(Arc::ptr_eq(&reused, &promoted));
    drop(reused);
    drop(promoted);

    // The fifth distinct key evicts the least recently used filler, not the
    // reused key. Only the cache's strong reference keeps that table alive.
    drop(
        weather
            .forcing_table(&forcing_key_marker(4), || Ok(tagged_table(2.0)))
            .expect("the capacity-evicting table"),
    );
    let retained = weather
        .forcing_table(&reused_key, || Ok(tagged_table(9.0)))
        .expect("the retained table");
    assert_eq!(
        retained.row(0).humidity_ratio.to_bits(),
        1.0f64.to_bits(),
        "the cache hit promoted the key instead of leaving it oldest"
    );
}

/// The strong retention is bounded: more than four distinct keys on one
/// handle leave at most four tables resident after the dwellings drop, and
/// dropping the handle releases the rest.
#[test]
fn forcing_cache_bounds_strong_retention_and_releases_on_handle_drop() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before_live = hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed);

    let shared = SharedCz4a::new();
    let mut dwellings = Vec::new();
    for day in 0..6u32 {
        let start = format!("2024-02-{:02}T00:00:00-07:00", 20 + day);
        dwellings.push(
            shared
                .blueprint(cz4a_settings(start_at(&start), 1))
                .build()
                .expect("build"),
        );
    }
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before_live,
        6,
        "one table per distinct key while the dwellings are held"
    );

    drop(dwellings);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before_live,
        4,
        "the cache retains at most four tables once the dwellings drop"
    );

    drop(shared);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed) - before_live,
        0,
        "dropping the handle releases every table it retained"
    );
}

/// A table that fell out of the recent set is still served while its owner
/// holds it: the cache upgrades the weak entry rather than rebuilding.
#[test]
fn forcing_cache_serves_a_table_evicted_from_recent() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let weather = cz4a_weather();
    let held_key = forcing_key_at("2024-02-27T00:00:00-07:00");
    let held = weather
        .forcing_table(&held_key, || Ok(tagged_table(1.0)))
        .expect("the held table");
    for day in 0..4u32 {
        let key = forcing_key_at(&format!("2024-03-{:02}T00:00:00-07:00", 1 + day));
        weather
            .forcing_table(&key, || Ok(tagged_table(2.0)))
            .expect("a filler table");
    }

    // The held table fell out of the recent set, but the caller's `Arc`
    // keeps it alive: the cache serves it rather than calling `build`.
    let again = weather
        .forcing_table(&held_key, || Ok(tagged_table(9.0)))
        .expect("the held table again");
    assert!(
        Arc::ptr_eq(&held, &again),
        "the cache serves the still-owned table instead of rebuilding"
    );
}

/// With no owner left, a table that fell out of the recent set rebuilds on
/// the next request: the dead weak entry is replaced by the caller's build.
#[test]
fn forcing_cache_rebuilds_a_dead_weak_entry() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let weather = cz4a_weather();
    let held_key = forcing_key_at("2024-02-27T00:00:00-07:00");
    let held = weather
        .forcing_table(&held_key, || Ok(tagged_table(1.0)))
        .expect("the held table");
    for day in 0..4u32 {
        let key = forcing_key_at(&format!("2024-03-{:02}T00:00:00-07:00", 1 + day));
        weather
            .forcing_table(&key, || Ok(tagged_table(2.0)))
            .expect("a filler table");
    }
    drop(held);

    let rebuilt = weather
        .forcing_table(&held_key, || Ok(tagged_table(3.0)))
        .expect("the rebuild");
    assert_eq!(
        rebuilt.row(0).humidity_ratio.to_bits(),
        3.0f64.to_bits(),
        "the dead weak entry rebuilds from the caller's build"
    );
}

/// The cache's periodic sweep of dead entries runs without disturbing a
/// live table: a table built before the sweep is still served without a
/// rebuild once the sweep has fired.
#[test]
fn forcing_cache_sweep_does_not_disturb_live_tables() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let weather = cz4a_weather();
    let held_key = forcing_key_at("2024-02-27T00:00:00-07:00");
    let held = weather
        .forcing_table(&held_key, || Ok(tagged_table(1.0)))
        .expect("the held table");
    // Publish well past the sweep interval, dropping each table so its
    // entry is dead when the sweep runs.
    for marker in 0..70u32 {
        drop(
            weather
                .forcing_table(&forcing_key_marker(marker), || Ok(tagged_table(2.0)))
                .expect("a filler table"),
        );
    }

    let again = weather
        .forcing_table(&held_key, || Ok(tagged_table(9.0)))
        .expect("the held table after the sweep");
    assert!(
        Arc::ptr_eq(&held, &again),
        "the sweep must not disturb a live table"
    );
}

/// Eight concurrent callers of one key build it once: the first is the
/// leader and the rest wait, so the forcing computation counter moves by
/// exactly one and every caller shares the leader's table.
#[test]
fn forcing_cache_concurrent_same_key_builds_once() {
    use std::sync::Barrier;

    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);

    let weather = cz4a_weather();
    let key = forcing_key_at("2024-02-27T00:00:00-07:00");
    let builds = std::sync::atomic::AtomicUsize::new(0);
    let start = Barrier::new(8);
    let tables: Vec<Arc<hares_input::ForcingTable>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    weather
                        .forcing_table(&key, || {
                            builds.fetch_add(1, Ordering::SeqCst);
                            Ok(tagged_table(1.0))
                        })
                        .expect("the table")
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("join"))
            .collect()
    });

    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "eight concurrent callers of one key run the build once"
    );
    assert_eq!(
        hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed) - before,
        1,
        "one computation per published table, not one per waiter"
    );
    for table in &tables[1..] {
        assert!(
            Arc::ptr_eq(&tables[0], table),
            "every caller shares the leader's table"
        );
    }
}

/// Cloning a `ForcingTable` balances `FORCING_TABLES_LIVE`: constructing
/// and cloning raises the live count by two, and dropping both tables
/// returns the count to its baseline.
#[test]
fn forcing_table_clone_keeps_live_count_balanced() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let before_live = hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed);

    let original = tagged_table(1.0);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed),
        before_live + 1,
        "from_rows increments FORCING_TABLES_LIVE by one"
    );

    let cloned = original.clone();
    assert_eq!(cloned, original);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed),
        before_live + 2,
        "cloning a ForcingTable increments FORCING_TABLES_LIVE by one"
    );

    drop(cloned);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed),
        before_live + 1,
        "dropping the clone decrements FORCING_TABLES_LIVE by one"
    );

    drop(original);
    assert_eq!(
        hares_input::FORCING_TABLES_LIVE.load(Ordering::Relaxed),
        before_live,
        "dropping both tables returns FORCING_TABLES_LIVE to baseline"
    );
}

/// A dwelling's table that the cache evicted from its recent set still
/// produces bitwise-identical output: the dwelling's own `Arc` owns the
/// table, so eviction cannot change or drop it.
#[test]
fn forcing_table_evicted_from_recent_still_runs_bitwise_identically() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let shared = SharedCz4a::new();
    let mut held = shared
        .blueprint(cz4a_settings(start_at("2024-02-27T00:00:00-07:00"), 1))
        .build()
        .expect("the held dwelling");
    let held_table = held
        .environment
        .forcing_table()
        .expect("the held table")
        .clone();

    // Fill the cache past its capacity so the held key falls out of the
    // recent set.
    for day in 0..4u32 {
        let start = format!("2024-03-{:02}T00:00:00-07:00", 1 + day);
        drop(
            shared
                .blueprint(cz4a_settings(start_at(&start), 1))
                .build()
                .expect("a filler dwelling"),
        );
    }
    assert!(
        Arc::ptr_eq(
            held.environment.forcing_table().expect("the held table"),
            &held_table
        ),
        "the dwelling still holds its table after the eviction"
    );

    let table_frame = run_frame_from_dwelling(&mut held);
    let config = cz4a_config(start_at("2024-02-27T00:00:00-07:00"), 1, None, None);
    FORCE_PER_STEP_FORCING.store(true, Ordering::SeqCst);
    let per_step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_frame(&config)));
    FORCE_PER_STEP_FORCING.store(false, Ordering::SeqCst);
    assert_frames_bitwise_equal(
        &per_step.expect("the per-step run"),
        &table_frame,
        "an evicted-from-recent held table",
    );
}

/// Lazy grid construction performs no forcing computation. Each completed
/// block counts once, cache hits do not count again, and advancing to a new
/// block counts that block alone.
#[test]
fn lazy_forcing_counts_completed_blocks_not_grid_construction() {
    let _counter_exclusive = COUNTER_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let shared = SharedCz4a::new();
    let before = hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed);
    let schedule = shared
        .schedule
        .schedule()
        .resample(1)
        .expect("the schedule resamples");
    let building = shared.hpxml.building();
    let manager = hares_core::EnvironmentManager::new_with_options(
        shared
            .weather
            .series()
            .expect("file weather")
            .as_ref()
            .clone(),
        schedule,
        &building,
        std::time::Duration::from_secs(1),
        start_at("2024-02-27T00:00:00-07:00"),
        hares_core::EnvironmentInitOptions {
            horizon_steps: Some(7 * 86_400),
            ..hares_core::EnvironmentInitOptions::default()
        },
    )
    .expect("the lazy manager builds");
    assert_eq!(
        hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed) - before,
        0,
        "constructing a lazy grid computes no rows"
    );

    let blocks = manager
        .forcing_blocks()
        .expect("the seven-day one-second horizon selects lazy forcing");
    blocks.row_at(0).expect("the first block builds");
    blocks.row_at(0).expect("the first block cache hits");
    assert_eq!(
        hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed) - before,
        1,
        "the first block counts once across its initial build and cache hit"
    );
    blocks.row_at(900).expect("the second block builds");
    assert_eq!(
        hares_core::FORCING_COMPUTATIONS.load(Ordering::Relaxed) - before,
        2,
        "the second block adds exactly one computation"
    );
}
