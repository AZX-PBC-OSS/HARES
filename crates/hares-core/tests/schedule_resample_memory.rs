//! The schedule resample's memory, counted by the allocation-accounting
//! counters.
//!
//! This test binary installs the workspace's shared counting allocator (a
//! separate binary because `#[global_allocator]` applies to the whole test
//! executable). The workload is the resample the fleet runs per dwelling: a
//! 15-minute, 16-column ResStock schedule CSV (35040 rows) taken to the
//! fleet's 1-minute step, then the per-dwelling clones the environment builds
//! share through `Arc` pointers. The counters' byte channel pins the schedule
//! table's net growth; the value pin asserts the zero-order hold every
//! representation must preserve bitwise. The same counters cover repeated
//! same-step actual-year weather requests, which must hit the resample cache.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration};
use hares_core::{
    DwellingBlueprint, DwellingConfig, DwellingSettings, EnvironmentInitOptions,
    EnvironmentManager, SimulationConfig,
};
use hares_input::{
    ColumnAggregation, DataPeriod, DefaultsSource, FirstHour, InputSource, NaturalVentilation,
    ParsedWeather, RecordLabel, ScheduleColumn, ScheduleDiversity, ScheduleTimeSeries,
    ScheduleTimestampOrigin, UnavailableKind, UnavailablePeriod, WeatherDstDates, WeatherInput,
    WeatherMeta, WeatherTimeSeries, WeatherYear, parse_schedule_csv,
};
use hares_types::UnavailablePeriodState;
use hares_types::alloc_count::{CountingAllocator, thread_alloc_bytes, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// The 15-minute, 16-column ResStock schedule the fleet fixtures ship and
/// resamples per dwelling.
fn resstock_schedule() -> ScheduleTimeSeries {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/resstock/2025.1/bldg0000006/in.schedules.csv");
    parse_schedule_csv(&path, &[], None, None).expect("the ResStock schedule CSV parses")
}

/// The net live bytes and the allocation calls the closure makes on this
/// thread.
fn measured<T>(f: impl FnOnce() -> T) -> (i64, u64, T) {
    let bytes_before = thread_alloc_bytes().expect("the counting allocator is installed");
    let calls_before = thread_allocations().expect("the counting allocator is installed");
    let out = f();
    (
        thread_alloc_bytes().expect("the counting allocator is installed") - bytes_before,
        thread_allocations().expect("the counting allocator is installed") - calls_before,
        out,
    )
}

/// The per-step values the environment's division indexing reads from the
/// resampled series: row `i / (the resampled rows' step / the sim step)` --
/// the zero-order hold of the source row the step falls in. The derivation is
/// the environment's own (`compute_schedule_idx`'s row read); asserting it
/// against the source table directly pins the value identity that holds
/// whatever representation the resampled series uses.
fn assert_zero_order_hold(
    source: &ScheduleTimeSeries,
    resampled: &ScheduleTimeSeries,
    sim_step_secs: u32,
) {
    let source_factor = source.source_step_secs / sim_step_secs;
    let read_factor = (resampled.source_step_secs / sim_step_secs).max(1);
    let per_step_rows = resampled.timestamps.len() * read_factor as usize;
    assert_eq!(
        per_step_rows,
        source.timestamps.len() * source_factor as usize,
        "the resampled series must span the source's per-step row count"
    );
    for (col_idx, column) in resampled.columns.iter().enumerate() {
        for step in 0..per_step_rows {
            let read = column.get(step / read_factor as usize);
            let expected = source.columns[col_idx].get(step / source_factor as usize);
            assert_eq!(
                read.to_bits(),
                expected.to_bits(),
                "column {col_idx} step {step}: the resampled series must be the \
                 source's zero-order hold, bitwise"
            );
        }
    }
}

#[test]
fn resample_holds_the_source_resolution_not_an_expanded_copy() {
    let (parse_bytes, parse_calls, source) = measured(resstock_schedule);
    assert_eq!(source.source_step_secs, 900);
    assert_eq!(source.timestamps.len(), 35_040);
    assert_eq!(source.columns.len(), 16);
    println!("parse: {parse_bytes} bytes, {parse_calls} calls");

    let (resample_bytes, resample_calls, resampled) = measured(|| source.resample(60).unwrap());
    println!(
        "resample 900s -> 60s: {resample_bytes} bytes, {resample_calls} calls, \
         {} rows x {} columns, per-row timestamp {} bytes",
        resampled.timestamps.len(),
        resampled.columns.len(),
        std::mem::size_of::<DateTime<chrono::FixedOffset>>(),
    );

    // On the compact sharing branch, resampled must share timestamps and every
    // column directly with source by pointer rather than deep-copying them.
    assert!(
        Arc::ptr_eq(&source.timestamps, &resampled.timestamps),
        "the compact resample shares the source timestamps by pointer"
    );
    assert_eq!(source.columns.len(), resampled.columns.len());
    for (col, (src, dst)) in source.columns.iter().zip(&resampled.columns).enumerate() {
        assert!(
            src.shares_storage_with(dst),
            "the compact resample shares source column {col} by pointer"
        );
    }

    // The held source rows cost about the table itself; the pin allows twice
    // that so the counter's own overhead cannot flake. A materialised 1-minute
    // expansion would be four times the columns, well past the pin.
    let source_table_bytes = (source.timestamps.len() * source.columns.len() * 8
        + source.timestamps.len() * std::mem::size_of::<DateTime<chrono::FixedOffset>>())
        as i64;
    let expanded_bytes = source.timestamps.len() as i64 * 4 * source.columns.len() as i64 * 8;
    assert!(
        resample_bytes < 2 * source_table_bytes,
        "the resample must hold the source-resolution rows rather than materialise \
         the expanded copy: measured {resample_bytes} bytes for a \
         ~{source_table_bytes}-byte table (an expansion would be ~{expanded_bytes} bytes)"
    );

    // Ten clones of the resampled series share the rows and columns by
    // pointer: the per-dwelling cost is the clone's own name, index and
    // handle tables.
    let (clone_bytes, clone_calls, clones) =
        measured(|| (0..10).map(|_| resampled.clone()).collect::<Vec<_>>());
    println!(
        "10 clones of the resampled series: {clone_bytes} bytes, {clone_calls} calls; \
         per clone {} bytes",
        clone_bytes / 10,
    );
    for (i, clone) in clones.iter().enumerate() {
        assert!(
            Arc::ptr_eq(&resampled.timestamps, &clone.timestamps),
            "resampled clone {i} shares the timestamps"
        );
        assert_eq!(resampled.columns.len(), clone.columns.len());
        for (col, (a, b)) in resampled.columns.iter().zip(&clone.columns).enumerate() {
            assert!(
                a.shares_storage_with(b),
                "resampled clone {i} shares column {col}"
            );
        }
    }
    drop(clones);
    assert!(
        clone_bytes < 64 * 1024,
        "10 resampled clones must share the rows and columns by pointer: measured \
         {clone_bytes} net bytes"
    );

    assert_zero_order_hold(&source, &resampled, 60);
}

/// Ten clones of the parsed 15-minute ResStock schedule share the timestamps
/// and every column by pointer: the net allocation is the clones' own name,
/// index and handle tables, not a second copy of the schedule table.
#[test]
fn cloning_a_parsed_schedule_shares_every_row_and_column() {
    let source = resstock_schedule();
    let (clone_bytes, clone_calls, clones) =
        measured(|| (0..10).map(|_| source.clone()).collect::<Vec<_>>());
    println!(
        "10 clones of the parsed schedule: {clone_bytes} bytes, {clone_calls} calls, \
         {} rows x {} columns",
        source.timestamps.len(),
        source.columns.len(),
    );
    let table_bytes = (source.timestamps.len() * source.columns.len() * 8
        + source.timestamps.len() * std::mem::size_of::<DateTime<chrono::FixedOffset>>())
        as i64;
    assert!(
        clone_bytes < 64 * 1024,
        "10 clones must share the rows and columns by pointer: measured \
         {clone_bytes} net bytes; a deep copy of the {table_bytes}-byte table \
         would be ~{} bytes",
        table_bytes * 10
    );
    for (i, clone) in clones.iter().enumerate() {
        assert!(
            Arc::ptr_eq(&source.timestamps, &clone.timestamps),
            "clone {i} shares the timestamps"
        );
        assert_eq!(source.columns.len(), clone.columns.len());
        for (col, (a, b)) in source.columns.iter().zip(&clone.columns).enumerate() {
            assert!(a.shares_storage_with(b), "clone {i} shares column {col}");
        }
    }
}

#[test]
fn a_stamp_unaligned_to_its_own_step_still_expands() {
    // An hourly schedule stamped on the half hour: a row's sub-steps spill
    // into the next civil hour, and the unavailable-period flags read
    // hour-of-day per row, so the compact hold cannot represent the
    // per-sub-step zeroing the periods apply. The resample falls back to the
    // materialised expansion -- the pre-change behaviour, exactly.
    let start = DateTime::parse_from_rfc3339("2021-01-01T00:30:00-07:00")
        .expect("a valid offset timestamp");
    let source = ScheduleTimeSeries {
        timestamps: Arc::new(
            (0..48)
                .map(|i| start + chrono::Duration::hours(i as i64))
                .collect(),
        ),
        column_names: vec!["occupants".to_string()],
        columns: vec![ScheduleColumn::from_values(
            (0..48).map(|i| f64::from(i) / 48.0).collect(),
        )],
        column_index: [("occupants".to_string(), 0_usize)].into_iter().collect(),
        source_step_secs: 3600,
        column_aggregations: vec![ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    };

    let resampled = source.resample(900).expect("upsample should work");
    // The expansion materialised: one row per 15-minute step, each source
    // value repeated four times.
    assert_eq!(resampled.timestamps.len(), 48 * 4);
    assert_eq!(resampled.source_step_secs, 900);
    assert_zero_order_hold(&source, &resampled, 900);
}

/// Repeated actual-year requests at the file's own step reuse the cached
/// series without rebuilding the dated-record index on every call.
#[test]
fn same_step_actual_weather_cache_hits_allocate_nothing() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/examples/USA_CO_Denver.epw");
    let weather = ParsedWeather::parse(&WeatherInput::Path(path)).expect("the weather parses");
    let start = chrono::NaiveDate::from_ymd_opt(2023, 1, 1)
        .expect("the date exists")
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists");
    let first = weather
        .resampled(3600, FirstHour::Hour24, start, WeatherYear::Actual)
        .expect("the actual-year series resolves");
    assert!(Arc::ptr_eq(
        &weather.series().expect("file weather"),
        &first
    ));

    let (_, calls, ()) = measured(|| {
        for _ in 0..3 {
            let series = weather
                .resampled(3600, FirstHour::Hour24, start, WeatherYear::Actual)
                .expect("the cached actual-year series resolves");
            assert!(Arc::ptr_eq(
                &weather.series().expect("file weather"),
                &series
            ));
        }
    });
    assert_eq!(
        calls, 0,
        "same-step cache hits must not rebuild the actual-year record index"
    );
}

/// One day of 1-minute weather, already at the manager's step so the
/// allocation comparison does not include a weather resample.
fn minute_weather() -> WeatherTimeSeries {
    let rows = 24 * 60;
    WeatherTimeSeries {
        meta: WeatherMeta {
            location: "Test".to_string(),
            latitude: 40.0,
            longitude: -105.0,
            timezone_offset_h: -7.0,
            elevation_m: 1600.0,
            wf_allows_leap_years: true,
            source_step_secs: 60,
            record_label: RecordLabel::IntervalEnd,
            stamp_convention: hares_input::StampConvention::Standard,
            data_period: DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: hares_input::PressureSource::Explicit,
            timezone_source: hares_input::WeatherTimezoneSource::Explicit,
        },
        design_conditions: None,
        stamps: Vec::new(),
        dry_bulb_c: vec![20.0; rows],
        dew_point_c: vec![10.0; rows],
        rel_humidity_pct: vec![50.0; rows],
        pressure_kpa: vec![101.325; rows],
        ghi_w_m2: vec![0.0; rows],
        dni_w_m2: vec![0.0; rows],
        dhi_w_m2: vec![0.0; rows],
        wind_speed_m_s: vec![1.0; rows],
        wind_dir_deg: vec![180.0; rows],
        opaque_sky_cover: vec![0.0; rows],
        horizontal_infrared_w_m2: vec![250.0; rows],
        sky_temp_c: vec![0.0; rows],
        ground_temp_c: vec![10.0; rows],
        liquid_precip_m: vec![0.0; rows],
        surface_albedo: None,
    }
}

/// The real manager's per-dwelling flag storage stays at the schedule's
/// source resolution. Two otherwise identical constructions differ only
/// by one unavailable period, and both managers stay live, so their net
/// allocation difference isolates the flags from the shared setup. A
/// per-step expansion over the 15x resample costs far more than this pin.
#[test]
fn unavailable_flags_hold_the_source_resolution_not_the_step_resolution() {
    let source = resstock_schedule();
    let weather = minute_weather();
    let start = DateTime::parse_from_rfc3339("2018-01-01T00:00:00-07:00").expect("start");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
    let plain_building = hares_input::parse_hpxml(&fixture).expect("the base HPXML parses");
    let mut period_building = plain_building.clone();
    period_building.unavailable_periods = vec![UnavailablePeriod {
        kind: UnavailableKind::Vacancy,
        begin_month: 1,
        begin_day: 1,
        begin_hour: 0,
        end_month: 1,
        end_day: 2,
        end_hour: 0,
        natural_ventilation: NaturalVentilation::RegularSchedule,
    }];
    let manager = |building| {
        EnvironmentManager::new_with_options(
            weather.clone(),
            source.clone(),
            building,
            std::time::Duration::from_secs(60),
            start,
            EnvironmentInitOptions {
                horizon_steps: Some(1),
                ..EnvironmentInitOptions::default()
            },
        )
        .expect("the manager builds")
    };

    let (plain_bytes, _, _plain_manager) = measured(|| manager(&plain_building));
    let (period_bytes, _, _period_manager) = measured(|| manager(&period_building));
    let flag_bytes = period_bytes - plain_bytes;
    let source_flag_bytes =
        source.timestamps.len() as i64 * std::mem::size_of::<UnavailablePeriodState>() as i64;
    println!(
        "manager unavailable flags: {flag_bytes} bytes; source rows: ~{source_flag_bytes} bytes"
    );
    assert!(flag_bytes > 0, "the declared period allocates its flags");
    assert!(
        flag_bytes < 2 * source_flag_bytes,
        "the manager must retain source-row flags, not the 15x per-step expansion: \
         measured {flag_bytes} bytes against ~{source_flag_bytes} source-row bytes"
    );
}

/// A full-year dt = 1 s build keeps the weather grid lazy and under 50 MiB,
/// selects the 4-slot x 900-row lazy forcing blocks instead of a 1.76 GB
/// eager table, and generates the default schedule at its compact 3600 s
/// source resolution.
#[test]
fn full_year_one_second_build_is_compact_lazy_and_bounded() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = repo.join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let weather_path = repo.join("data/examples/USA_CO_Denver.epw");
    let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("start parses");

    let (weather_bytes, _, grid) = measured(|| {
        let weather = ParsedWeather::parse(&WeatherInput::Path(weather_path.clone()))
            .expect("weather parses");
        let error = weather
            .resampled(
                1,
                FirstHour::Hour24,
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect_err("the explicit eager hatch fails closed over 64 MiB");
        assert!(
            error.to_string().contains("64 MiB"),
            "the eager hatch names its limit: {error}"
        );
        weather
            .resampled_grid(
                1,
                FirstHour::Hour24,
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the lazy grid resolves")
    });
    assert!(grid.is_hourly_blocks());
    println!("full-year 1 s weather grid: {weather_bytes} bytes");
    assert!(
        weather_bytes < 50 * 1024 * 1024,
        "the full-year 1 s weather grid must stay under 50 MiB, measured {weather_bytes}"
    );

    let sim_config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: ScheduleDiversity::Off,
        start_time: start,
        duration: Duration::days(365),
        time_res: Duration::seconds(1),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    };
    let config = DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: None,
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(repo.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    };
    let blueprint = DwellingBlueprint::from_config(config).expect("the full-year blueprint builds");
    assert!(
        blueprint
            .resampled_weather()
            .expect("file weather")
            .is_hourly_blocks()
    );
    let (dwelling_bytes, _, mut dwelling) =
        measured(|| blueprint.build().expect("the dwelling builds"));
    println!("full-year 1 s dwelling build: {dwelling_bytes} bytes");
    let blocks = dwelling
        .environment
        .forcing_blocks()
        .expect("a full-year 1 s horizon selects the lazy forcing blocks");
    assert!(
        dwelling.environment.forcing_table().is_none(),
        "the eager forcing table is not retained above the 32 MiB limit"
    );
    assert_eq!(blocks.max_retained_rows(), 4 * 900);
    assert_eq!(
        dwelling.environment.schedule_upsample_factor(),
        3600,
        "the generated default schedule stays at its compact 3600 s source"
    );
    for _ in 0..3 {
        dwelling.step().expect("a 1 s step succeeds");
    }
    let second = blueprint.build().expect("the second dwelling builds");
    assert!(
        Arc::ptr_eq(
            dwelling
                .environment
                .forcing_blocks()
                .expect("lazy forcing blocks"),
            second
                .environment
                .forcing_blocks()
                .expect("lazy forcing blocks"),
        ),
        "two dwellings on one grid share the lazy forcing blocks"
    );
}
