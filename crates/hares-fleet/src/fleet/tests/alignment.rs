use super::*;

/// Run `f` under a DEBUG-level capturing subscriber and return the log
/// text. The pre-pass emits its diagnostics serially on the calling
/// thread, so the thread-local subscriber captures them; a worker
/// thread's events would not be captured, which is the point: the
/// pre-pass's workers emit nothing.
fn captured_debug(f: impl FnOnce()) -> String {
    captured_logs(tracing::Level::DEBUG, f)
}

/// Two identical homes at different UTC offsets (one site override),
/// starting at the same instant, the fleet declaring the `Instant`
/// alignment at UTC: the homes reduce on the declared offset's period
/// boundaries and the fold's periods align on the instant, so the
/// aggregate is the full common grid (no intersection loss) and the
/// covered weight is the two homes' weight sum in every cell, on
/// bits. At `+00:00` the labels are that instant's UTC wall clock,
/// naive, the same instants the undeclared single-offset fleet
/// labels in the homes' local wall clock (B-12).
#[test]
fn cross_offset_homes_align_on_the_start_instant() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let examples = repo_root().join("data/examples");
    let config = |bldg_id: i64,
                  start: chrono::DateTime<FixedOffset>,
                  forced: hares_input::SiteLocationOverride| {
        DwellingConfig {
            hpxml: InputSource::Path(fixture_hpxml_path()),
            schedule: Some(InputSource::Path(
                examples.join("BEopt_example_schedule.csv"),
            )),
            weather: WeatherInput::Path(examples.join("USA_CO_Denver.Intl.AP.725650_TMY3.epw")),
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
                    start_time: start,
                    duration: Duration::hours(2),
                    time_res: Duration::seconds(900),
                    reports: Vec::new(),
                    diagnostics: false,
                    metrics: false,
                    output_chunk_size: 10_000,
                    setpoint_deadband_c: None,
                    master_seed: 0,
                    civil_timezone: None,
                    site_location: forced,
                    max_consecutive_step_failures:
                        hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                    health_policy: hares_input::HealthPolicy::default(),
                    first_hour_interpolation: hares_input::FirstHour::default(),
                    weather_year: hares_input::WeatherYear::default(),
                    warmup: hares_input::Warmup::Disabled,
                    strict_envelope_lut: false,
                    physics_profile: hares_input::PhysicsProfile::default(),
                },
                None,
                bldg_id,
                None,
            ),
            zone_manifest: None,
        }
    };
    // The Denver weather resolves UTC-7, and the second home's site
    // override forces UTC-5. The start instants are equal: local
    // midnight at -07:00 is 02:00 local at -05:00, so the two homes'
    // naive local clocks differ by the two hours their offsets do.
    let utc_minus_7 = FixedOffset::west_opt(7 * 3600).expect("valid offset");
    let utc_minus_5 = FixedOffset::west_opt(5 * 3600).expect("valid offset");
    let start_a = utc_minus_7
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("valid start");
    let start_b = utc_minus_5
        .with_ymd_and_hms(2021, 1, 1, 2, 0, 0)
        .single()
        .expect("valid start");
    assert_eq!(start_a, start_b, "the two starts name one instant");
    let forced = hares_input::SiteLocationOverride {
        utc_offset_h: Some(-5.0),
        ..hares_input::SiteLocationOverride::default()
    };
    let fleet = Fleet::from_buildings(vec![
        config(1, start_a, hares_input::SiteLocationOverride::default()),
        config(2, start_b, forced),
    ])
    .expect("the homes carry no reserved report or shared destination")
    .with_sample_weights(vec![1.0, 1.0])
    .expect("the weights are finite and non-negative")
    .with_alignment(Alignment::Instant(
        FixedOffset::east_opt(0).expect("a zero offset is representable"),
    ));

    let report = FleetReport {
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "both homes run: {:?}",
            home.status
        );
        assert_eq!(home.periods_folded, 2, "every home folds both hours");
    }
    assert_eq!(
        result.aggregate.num_rows(),
        2,
        "the homes' hour rows align on the instant: no intersection loss"
    );
    let times_ms = time_labels_of(&result.aggregate);
    assert_eq!(times_ms[0], naive_ms(2021, 1, 1, 7, 0));
    assert_eq!(times_ms[1], naive_ms(2021, 1, 1, 8, 0));
    for slot in 1..result.covered_weight.num_columns() {
        let weights = result
            .covered_weight
            .column(slot)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a Float64 covered weight column");
        // A column no home produced (the unmet-load column no
        // producer claims) is uncovered in every row; every produced
        // hour carries both homes' weight.
        let column_name = result.covered_weight.schema_ref().field(slot).name();
        let uncovered = weights.null_count() == weights.len();
        for row in 0..2 {
            assert!(
                uncovered || !weights.is_null(row),
                "row {row}: every produced hour of {column_name} is fully covered"
            );
            if !uncovered && weights.value(row) != 0.0 {
                assert_eq!(
                    weights.value(row).to_bits(),
                    2.0_f64.to_bits(),
                    "row {row}: the two homes' weights"
                );
            }
        }
    }
}

// -------------------------------------------------------------------
// The declared time alignment's acceptance.
// -------------------------------------------------------------------

/// One home of the mixed-offset fleet: the `fleet_mixed_offset`
/// manifest's homes (bldg 2 at UTC-5, bldg 4 at UTC-6, bldg 176227 at
/// UTC-8), weight 1.0, 7 d at 3600 s, each starting at its local
/// `2018-01-01T00:00` unless `local_start_hour` moves it.
fn mixed_offset_config(
    bldg_id: i64,
    home: &str,
    weather: &str,
    local_start_hour: u32,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(resstock_fixture(&format!("{home}/home.xml"))),
        schedule: Some(InputSource::Path(resstock_fixture(&format!(
            "{home}/in.schedules.csv"
        )))),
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
                start_time: FixedOffset::east_opt(0)
                    .expect("valid offset")
                    .with_ymd_and_hms(2018, 1, 1, local_start_hour, 0, 0)
                    .single()
                    .expect("valid start"),
                duration: Duration::days(7),
                time_res: Duration::seconds(3600),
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

/// The mixed-offset fleet: the manifest's three homes and weights.
fn mixed_offset_fleet(start_hours: [u32; 3]) -> Fleet {
    Fleet::from_buildings(vec![
        mixed_offset_config(2, "bldg0000002", "G0900090_2018.csv", start_hours[0]),
        mixed_offset_config(4, "bldg0000004", "G4803030_2018.csv", start_hours[1]),
        mixed_offset_config(176227, "bldg0176227", "G0600770_2018.csv", start_hours[2]),
    ])
    .expect("the manifest's homes carry no reserved report or shared destination")
    .with_sample_weights(vec![1.0, 1.0, 1.0])
    .expect("the manifest's weights are finite and non-negative")
}

fn hourly_named_common() -> FleetReport {
    FleetReport {
        selection: hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

fn daily_named_common() -> FleetReport {
    FleetReport {
        selection: hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
        frequency: hares_input::Frequency::Daily,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

/// The naive millisecond label of a local wall clock.
fn naive_ms(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, m, d)
        .expect("a date")
        .and_hms_opt(h, min, 0)
        .expect("a time")
        .and_utc()
        .timestamp_millis()
}

/// The fleet tables' `hares:utc_offset_s` metadata: the offset (or
/// the declared reference zone) the labels carry, absent under
/// `LocalClock` (each home's own wall clock).
fn offset_metadata_of(batch: &RecordBatch) -> Option<i32> {
    batch
        .schema_ref()
        .metadata()
        .get("hares:utc_offset_s")
        .map(|value| value.parse::<i32>().expect("an offset in seconds"))
}

/// A fleet whose homes span more than one UTC offset and declares no
/// alignment fails before any home runs, naming the distinct offsets.
#[test]
fn mixed_offset_fleet_requires_declared_alignment() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = mixed_offset_fleet([0, 0, 0]).with_progress(move |_, _| {
        panic!("no home ran: the progress callback must stay silent");
    });
    let err = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect_err("a mixed-offset fleet without a declared alignment fails");
    assert!(
        matches!(
            &err,
            FleetError::AlignmentRequired { offsets_s }
                if offsets_s == &vec![-18000, -21600, -28800]
        ),
        "got: {err:?}"
    );
}

/// The pre-pass's site offset equals the offset the built dwelling
/// runs at: the same resolution reads the same inputs.
#[test]
fn site_offset_pre_pass_matches_built_dwellings() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (bldg_id, home, weather) in [
        (2, "bldg0000002", "G0900090_2018.csv"),
        (4, "bldg0000004", "G4803030_2018.csv"),
        (176227, "bldg0176227", "G0600770_2018.csv"),
    ] {
        let config = mixed_offset_config(bldg_id, home, weather, 0);
        let offset = hares_core::dwelling::site_offset(&config).expect("the site resolves");
        let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
        assert_eq!(
            offset.local_minus_utc(),
            dwelling.clock.start_time.offset().local_minus_utc(),
            "home {bldg_id}: the pre-pass and the built dwelling agree"
        );
    }
}

/// The pre-pass reads only the site and the weather header: a config
/// whose schedule and defaults are missing and whose weather file
/// carries the header line only resolves the same offset.
#[test]
fn site_offset_pre_pass_reads_only_the_site_and_the_weather_header() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = mixed_offset_config(2, "bldg0000002", "G0900090_2018.csv", 0);
    let expected = hares_core::dwelling::site_offset(&config).expect("the site resolves");

    let dir = tempdir().expect("temp dir");
    let weather_path = dir.path().join("G0900090_2018.csv");
    let original =
        std::fs::read_to_string(config.weather.path().expect("the weather path resolves"))
            .expect("weather read");
    let header = original.lines().next().expect("a header line");
    write_temp_file(&weather_path, header);

    let stripped = DwellingConfig {
        weather: WeatherInput::Path(weather_path.clone()),
        schedule: Some(InputSource::Path(dir.path().join("missing_schedule.csv"))),
        defaults: DefaultsSource::directory(dir.path().join("missing_defaults")),
        ..config
    };
    let offset = hares_core::dwelling::site_offset(&stripped)
        .expect("the header-only inputs resolve the same site");
    assert_eq!(
        offset.local_minus_utc(),
        expected.local_minus_utc(),
        "the pre-pass never reads a schedule, a defaults tree or a weather row"
    );
}

/// Homes whose start instants are equal cover the same steps of every
/// reference period: the aligned fold carries every period at full
/// covered weight, labelled at the declared offset.
#[test]
fn instant_alignment_of_one_start_instant_covers_every_period() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // 03:00 local at UTC-5, 02:00 at UTC-6 and 00:00 at UTC-8 are one
    // instant (08:00Z).
    let fleet = mixed_offset_fleet([3, 2, 0]).with_alignment(Alignment::Instant(
        FixedOffset::west_opt(8 * 3600).expect("valid offset"),
    ));
    let result = fleet
        .simulate(&daily_named_common(), 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "every home runs: {:?}",
            home.status
        );
    }
    let times = time_labels_of(&result.aggregate);
    let expected: Vec<i64> = (0..7)
        .map(|day| naive_ms(2018, 1, 1 + day as u32, 0, 0))
        .collect();
    assert_eq!(
        times, expected,
        "the labels are the declared offset's wall clock's midnights, naive"
    );
    for slot in 1..result.covered_weight.num_columns() {
        let weights = result
            .covered_weight
            .column(slot)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a Float64 covered weight column");
        for row in 0..times.len() {
            assert_eq!(
                weights.value(row).to_bits(),
                3.0_f64.to_bits(),
                "row {row}: every home covers every reference hour at full weight"
            );
        }
    }
}

/// A start instant off the declared offset's step grid is the grid
/// check's error, naming the home.
#[test]
fn instant_start_off_the_reference_step_grid_is_an_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut configs = vec![
        mixed_offset_config(2, "bldg0000002", "G0900090_2018.csv", 3),
        mixed_offset_config(4, "bldg0000004", "G4803030_2018.csv", 2),
        mixed_offset_config(176227, "bldg0176227", "G0600770_2018.csv", 0),
    ];
    // Break the UTC-8 home's start to 00:30 local: its start instant
    // lands a half hour off the declared offset's step grid.
    configs[2].settings.sim_config.start_time = FixedOffset::west_opt(8 * 3600)
        .expect("valid offset")
        .with_ymd_and_hms(2018, 1, 1, 0, 30, 0)
        .single()
        .expect("valid start");
    let fleet = Fleet::from_buildings(configs)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, 1.0, 1.0])
        .expect("the weights are finite and non-negative")
        .with_alignment(Alignment::Instant(
            FixedOffset::west_opt(8 * 3600).expect("valid offset"),
        ));
    let err = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect_err("a start off the reference step grid fails");
    assert!(
        matches!(&err, FleetError::HeterogeneousTimeGrid { bldg_id } if *bldg_id == 176227),
        "got: {err:?}"
    );
}

/// `LocalClock` aligns the rows by the naive local period start the
/// homes share, labelled by that wall clock as a naive `Timestamp`
/// (B-12): no offset applies, so the schema records none.
#[test]
fn local_clock_labels_are_shared_naive_local_time() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = mixed_offset_fleet([0, 0, 0]).with_alignment(Alignment::LocalClock);
    let result = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "every home runs: {:?}",
            home.status
        );
    }
    let time_field = result.aggregate.schema_ref().field(0).clone();
    assert_eq!(
        time_field.data_type(),
        &DataType::Timestamp(TimeUnit::Millisecond, None)
    );
    assert_eq!(
        time_labels_of(&result.aggregate).first().expect("a row"),
        &naive_ms(2018, 1, 1, 0, 0),
        "the first row is the homes' shared local midnight, naive"
    );
    assert_eq!(
        offset_metadata_of(&result.aggregate),
        None,
        "each home's own wall clock: no single offset to record"
    );
    for slot in 1..result.covered_weight.num_columns() {
        let weights = result
            .covered_weight
            .column(slot)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a Float64 covered weight column");
        for row in 0..result.aggregate.num_rows() {
            assert_eq!(
                weights.value(row).to_bits(),
                3.0_f64.to_bits(),
                "row {row}: every home covers the shared local hour at full weight"
            );
        }
    }
}

/// `Instant` buckets on the declared offset's reference boundaries:
/// the homes' edge periods at the run's ends are partial for the homes
/// that do not cover them whole, and fold at the reduced covered
/// weight. The labels are the reference zone's wall clock, naive
/// `Timestamp` (B-12).
#[test]
fn instant_alignment_buckets_on_reference_boundaries() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // The homes start at their local midnights: instants 05:00Z (UTC-5),
    // 06:00Z (UTC-6) and 08:00Z (UTC-8) - 22:00, 23:00 and 01:00 on the
    // -07:00 reference clock.
    let fleet = mixed_offset_fleet([0, 0, 0]).with_alignment(Alignment::Instant(
        FixedOffset::west_opt(7 * 3600).expect("valid offset"),
    ));
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec!["Total Electric Power (kW)".to_string()]),
        frequency: hares_input::Frequency::Daily,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");
    let labels = time_labels_of(&result.aggregate);
    let expected: Vec<i64> = (0..7)
        .map(|day| naive_ms(2018, 1, 1 + day as u32, 0, 0))
        .collect();
    assert_eq!(
        labels, expected,
        "the labels are the reference wall clock's midnights, naive"
    );
    assert_eq!(
        offset_metadata_of(&result.aggregate),
        Some(-7 * 3600),
        "the metadata names the declared reference zone"
    );
    let weights = result
        .covered_weight
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a Float64 covered weight column");
    let expected: [f64; 7] = [2.0, 3.0, 3.0, 3.0, 3.0, 3.0, 1.0];
    for (row, &want) in expected.iter().enumerate() {
        assert_eq!(
            weights.value(row).to_bits(),
            want.to_bits(),
            "row {row}: the partial homes fold no weight"
        );
    }
}

/// Declaring `Instant(+00:00)` keeps the undeclared single-offset
/// fleet's numbers bitwise and names the same instants: the number
/// columns are bitwise equal, both `Time` columns are naive
/// `Timestamp`s, and the undeclared fleet's label (the homes' local
/// wall clock) is the declared label (the +00:00 reference wall
/// clock) shifted by the homes' offset (B-12's local labels: FL-4's
/// bitwise label equality is gone, the instant equality stays). The
/// `fleet_mixed_offset` golden under its declared `Instant(+00:00)`
/// is the compare-all gate.
#[test]
fn instant_utc_equals_todays_output() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let undeclared = golden_fleet()
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the fleet runs");
    let declared = golden_fleet()
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("a zero offset is representable"),
        ))
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the fleet runs");
    for (label, left, right) in [
        ("the aggregate", &undeclared.aggregate, &declared.aggregate),
        (
            "the covered weight",
            &undeclared.covered_weight,
            &declared.covered_weight,
        ),
    ] {
        assert_eq!(left.num_rows(), right.num_rows(), "{label}: row count");
        for slot in 1..left.num_columns() {
            assert_eq!(
                left.schema_ref().field(slot),
                right.schema_ref().field(slot),
                "{label}: column {slot} field"
            );
            assert_eq!(
                left.column(slot).to_data(),
                right.column(slot).to_data(),
                "{label}: column {} differs",
                left.schema_ref().field(slot).name()
            );
        }
    }
    assert_batches_bitwise_equal(
        &undeclared.homes_table(),
        &declared.homes_table(),
        "the homes table",
    );
    let home_offset_ms = i64::from(golden_fleet_offset_s()) * 1000;
    for (label, undeclared_ms, declared_ms) in [
        (
            "the aggregate",
            time_labels_of(&undeclared.aggregate),
            time_labels_of(&declared.aggregate),
        ),
        (
            "the covered weight",
            time_labels_of(&undeclared.covered_weight),
            time_labels_of(&declared.covered_weight),
        ),
    ] {
        assert_eq!(
            undeclared_ms.first().expect("a row"),
            &naive_ms(2018, 1, 1, 0, 0),
            "{label}: the undeclared fleet labels its homes' local midnight (UTC-8)"
        );
        assert_eq!(
            declared_ms.first().expect("a row"),
            &naive_ms(2018, 1, 1, 8, 0),
            "{label}: the declared +00:00 label is the same instant's UTC wall clock"
        );
        assert_eq!(
            declared_ms.len(),
            undeclared_ms.len(),
            "{label}: the same rows"
        );
        for (local, utc) in undeclared_ms.iter().zip(&declared_ms) {
            assert_eq!(
                utc - local,
                -home_offset_ms,
                "{label}: the labels differ by the homes' offset, the instants equal"
            );
        }
    }
    assert_eq!(
        offset_metadata_of(&undeclared.aggregate),
        Some(golden_fleet_offset_s()),
        "the undeclared fleet's metadata names the homes' shared offset"
    );
    assert_eq!(
        offset_metadata_of(&declared.aggregate),
        Some(0),
        "the declared fleet's metadata names the +00:00 reference zone"
    );
}

/// The golden fleet's homes' shared site offset: UTC-8.
fn golden_fleet_offset_s() -> i32 {
    -8 * 3600
}

// -------------------------------------------------------------------
// B-12: the fleet's labels in local site time.
// -------------------------------------------------------------------

/// One UTC-5 home of the single-offset acceptance fleet.
fn single_offset_config(bldg_id: i64, home: &str, weather: &str) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(resstock_fixture(&format!("{home}/home.xml"))),
        schedule: Some(InputSource::Path(resstock_fixture(&format!(
            "{home}/in.schedules.csv"
        )))),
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
                start_time: FixedOffset::west_opt(5 * 3600)
                    .expect("valid offset")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .single()
                    .expect("valid start"),
                duration: Duration::days(2),
                time_res: Duration::seconds(3600),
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

/// A single-offset fleet's rows are labelled in the homes' local
/// time: a naive `Timestamp(Millisecond, None)` at each period's
/// start, the UTC-5 homes' local midnight first, with the schema
/// metadata recording the offset (B-12).
#[test]
fn single_offset_fleet_is_labelled_in_local_time() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = Fleet::from_buildings(vec![
        single_offset_config(2, "bldg0000002", "G0900090_2018.csv"),
        single_offset_config(17, "bldg0000017", "G0900010_2018.csv"),
        single_offset_config(3, "bldg0000003", "G2500170_2018.csv"),
    ])
    .expect("the homes carry no reserved report or shared destination")
    .with_sample_weights(vec![1.0, 1.0, 1.0])
    .expect("the weights are finite and non-negative");
    let result = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "every home runs: {:?}",
            home.status
        );
    }
    assert_eq!(result.aggregate.num_rows(), 48, "2 days at 3600 s, hourly");
    let time_field = result.aggregate.schema_ref().field(0).clone();
    assert_eq!(
        time_field.data_type(),
        &DataType::Timestamp(TimeUnit::Millisecond, None),
        "the Time column is a naive millisecond Timestamp, not FL-4's Utf8"
    );
    let labels = time_labels_of(&result.aggregate);
    assert_eq!(
        labels.first().expect("a row"),
        &naive_ms(2018, 1, 1, 0, 0),
        "the first row is the homes' local midnight, naive"
    );
    assert_ne!(
        labels.first().expect("a row"),
        &naive_ms(2018, 1, 1, 5, 0),
        "not FL-4's UTC rendering of the same instant (05:00Z)"
    );
    assert_eq!(
        labels.last().expect("a row"),
        &naive_ms(2018, 1, 2, 23, 0),
        "the last row is the second day's last local hour"
    );
    assert_eq!(
        offset_metadata_of(&result.aggregate),
        Some(-5 * 3600),
        "the schema metadata records the homes' shared offset"
    );
}

/// A mixed-offset fleet declared `Instant` with reference zone UTC-6
/// labels in the reference zone's wall clock: the homes start at
/// their own local midnights (the manifest's naive start read in
/// each home's offset), so in reference time the UTC-5 home starts
/// at 2017-12-31 23:00, the UTC-6 home at 00:00 and the UTC-8 home
/// at 02:00, and the rows are the periods every folded home has a
/// row for: the first row is 2018-01-01 02:00, naive (B-12).
#[test]
fn instant_fleet_is_labelled_in_the_reference_zone() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = mixed_offset_fleet([0, 0, 0]).with_alignment(Alignment::Instant(
        FixedOffset::west_opt(6 * 3600).expect("valid offset"),
    ));
    let result = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "every home runs: {:?}",
            home.status
        );
    }
    let labels = time_labels_of(&result.aggregate);
    assert_eq!(
        labels.first().expect("a row"),
        &naive_ms(2018, 1, 1, 2, 0),
        "the first row every home covers is the UTC-8 home's first reference hour"
    );
    assert_ne!(
        labels.first().expect("a row"),
        &naive_ms(2018, 1, 1, 0, 0),
        "not the homes' local midnight: the label is the reference zone's"
    );
    // The labels continue hourly on the reference clock.
    for (row, label) in labels.iter().enumerate().skip(1).take(4) {
        assert_eq!(
            label,
            &(naive_ms(2018, 1, 1, 2, 0) + i64::try_from(row).expect("a row") * 3_600_000),
            "row {row}: the reference hours continue"
        );
    }
    assert_eq!(
        offset_metadata_of(&result.aggregate),
        Some(-6 * 3600),
        "the schema metadata names the declared reference zone"
    );
}

/// A mixed-offset fleet declared `LocalClock` labels every row by
/// the local wall-clock time each folded home's step in that row
/// starts at: the homes start at their own local midnights and run
/// the same resolution, so the labels are the shared wall clock's
/// hourly sequence, a naive `Timestamp` (B-12), not FL-4's text.
#[test]
fn local_clock_fleet_is_labelled_by_local_wall_clock() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = mixed_offset_fleet([0, 0, 0]).with_alignment(Alignment::LocalClock);
    let result = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect("the fleet runs");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "every home runs: {:?}",
            home.status
        );
    }
    let time_field = result.aggregate.schema_ref().field(0).clone();
    assert_eq!(
        time_field.data_type(),
        &DataType::Timestamp(TimeUnit::Millisecond, None),
        "the Time column is a Timestamp, not FL-4's Utf8 text"
    );
    // Every home starts at its local midnight (the naive start read
    // in the home's own offset) and steps hourly, so the wall clock
    // each home's step in row j starts at is 2018-01-01T00:00 + j h.
    let labels = time_labels_of(&result.aggregate);
    assert_eq!(labels.len(), 168, "7 days at 3600 s, hourly");
    for (row, label) in labels.iter().enumerate() {
        let expected = naive_ms(2018, 1, 1, 0, 0) + i64::try_from(row).expect("a row") * 3_600_000;
        assert_eq!(
            label, &expected,
            "row {row}: the label is each home's step's local wall clock"
        );
    }
}

/// Two homes whose naive local starts differ, no alignment declared:
/// the single-offset grid check fails before any home runs.
#[test]
fn heterogeneous_time_grid_is_an_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let examples = repo_root().join("data/examples");
    let config = |bldg_id: i64, start: DateTime<FixedOffset>| DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(
            examples.join("BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(examples.join("USA_CO_Denver.Intl.AP.725650_TMY3.epw")),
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
                start_time: start,
                duration: Duration::hours(2),
                time_res: Duration::seconds(900),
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
                first_hour_interpolation: hares_input::FirstHour::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    };
    let offset = FixedOffset::west_opt(7 * 3600).expect("valid offset");
    let fleet = Fleet::from_buildings(vec![
        config(
            1,
            offset
                .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
                .single()
                .expect("valid start"),
        ),
        config(
            2,
            offset
                .with_ymd_and_hms(2021, 1, 1, 1, 0, 0)
                .single()
                .expect("valid start"),
        ),
    ])
    .expect("the homes carry no reserved report or shared destination");
    let fleet = fleet.with_progress(move |_, _| {
        panic!("no home ran: the progress callback must stay silent");
    });
    let err = fleet
        .simulate(&hourly_named_common(), 1, chunk(64))
        .expect_err("a differing naive local start fails the grid check");
    assert!(
        matches!(&err, FleetError::HeterogeneousTimeGrid { bldg_id } if *bldg_id == 2),
        "got: {err:?}"
    );
}

/// The pre-pass's site and weather-header reads are cached per unique
/// source: three homes that share one HPXML and one weather file read
/// each header once, not once per home, and the reads never count as
/// full parses.
#[test]
fn site_offset_pre_pass_reads_each_shared_header_once() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 3))
        .expect("the configs carry no reserved report or shared destination");
    let before = hares_input::parse_counts::parse_counts();
    let result = fleet
        .simulate(&test_report(), 0, chunk(3))
        .expect("the fleet runs");
    let after = hares_input::parse_counts::parse_counts();
    for home in &result.homes {
        assert_eq!(
            home.status,
            HomeStatus::Ok,
            "no home errors: {:?}",
            home.status
        );
    }
    assert_eq!(
        after.site_reads - before.site_reads,
        1,
        "three homes share one HPXML: the pre-pass reads its site once"
    );
    assert_eq!(
        after.weather_meta_reads - before.weather_meta_reads,
        1,
        "three homes share one weather file: the pre-pass reads its header once"
    );
    assert_eq!(
        after.hpxml - before.hpxml,
        1,
        "the pre-pass's site read is not a full HPXML parse"
    );
    assert_eq!(
        after.weather - before.weather,
        1,
        "the pre-pass's header read is not a full weather parse"
    );
}

/// Distinct weather headers read once each: the golden fleet's three
/// homes share one HPXML but name three weather files, so the pre-pass
/// reads three headers and one site.
#[test]
fn site_offset_pre_pass_reads_each_distinct_weather_header_once() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let before = hares_input::parse_counts::parse_counts();
    let result = fleet
        .simulate(&minutes_15(), 0, chunk(2))
        .expect("the golden fleet runs");
    let after = hares_input::parse_counts::parse_counts();
    assert_eq!(result.homes.len(), 3);
    assert_eq!(
        after.weather_meta_reads - before.weather_meta_reads,
        3,
        "three distinct weather files: the pre-pass reads three headers"
    );
    assert_eq!(
        after.site_reads - before.site_reads,
        1,
        "the three homes share one HPXML: the pre-pass reads its site once"
    );
}

/// The pre-pass emits each home's diagnostics serially in entry order,
/// including the resolved-location announce before an invalid offset's
/// failure, at every supported test pool width.
#[test]
fn site_offset_pre_pass_emits_diagnostics_in_entry_order() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let missing_hpxml = dir.path().join("missing-home.xml");
    let mut missing = mixed_offset_config(4, "bldg0000004", "G4803030_2018.csv", 0);
    missing.settings.bldg_id = 40;
    let mut invalid_offset = mixed_offset_config(4, "bldg0000004", "G4803030_2018.csv", 0);
    invalid_offset
        .settings
        .sim_config
        .site_location
        .utc_offset_h = Some(24.0);
    let fleet = Fleet::from_buildings(vec![
        mixed_offset_config(2, "bldg0000002", "G0900090_2018.csv", 0),
        DwellingConfig {
            hpxml: InputSource::Path(missing_hpxml),
            ..missing
        },
        invalid_offset,
        mixed_offset_config(176227, "bldg0176227", "G0600770_2018.csv", 0),
    ])
    .expect("the configs carry no reserved report or shared destination");
    for n_threads in [1, 2, 8] {
        let pool = cached_fleet_pool(n_threads).expect("the fleet pool builds");
        let captured = pool.install(|| {
            captured_debug(|| {
                let cache = hares_input::SiteMetaCache::new();
                let offsets = fleet.resolve_site_offsets(|entry| {
                    hares_core::dwelling::site_offset_cached_with_diagnostics(
                        &cache,
                        &entry.config.hpxml,
                        &entry.config.weather,
                        &entry.config.settings.sim_config.site_location,
                    )
                });
                assert_eq!(
                    offsets,
                    vec![
                        Some(FixedOffset::east_opt(-5 * 3600).expect("UTC-5")),
                        None,
                        None,
                        Some(FixedOffset::east_opt(-8 * 3600).expect("UTC-8")),
                    ],
                    "the pre-pass resolves the valid homes and leaves both failures unresolved"
                );
            })
        });
        let first = captured.find("UTC-5h").expect("home 0's announce");
        let missing = captured
            .find("could not resolve the home")
            .expect("home 1's failure");
        let invalid = captured.find("UTC+24h").expect("home 2's announce");
        let invalid_failure = captured[invalid..]
            .find("could not resolve the home")
            .map(|position| invalid + position)
            .expect("home 2's failure follows its announce");
        let third = captured[invalid_failure..]
            .find("UTC-8h")
            .map(|position| invalid_failure + position)
            .expect("home 3's announce");
        assert!(
            first < missing,
            "home 0's diagnostics precede home 1's failure at {n_threads} threads"
        );
        assert!(
            missing < invalid && invalid < invalid_failure && invalid_failure < third,
            "both failures and their diagnostics retain entry order at {n_threads} threads"
        );
    }
}

/// The pre-pass resumes the lowest-index panic after the entries before
/// it have emitted, and never reaches the entries after it: the
/// serially reachable prefix, exactly as a serial pre-pass would unwind.
#[test]
fn site_offset_pre_pass_resumes_the_lowest_index_panic_after_the_prefix() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _panic_hook = PanicHookGuard::new();
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 3))
        .expect("the configs carry no reserved report or shared destination");
    for n_threads in [1, 2, 8] {
        let pool = cached_fleet_pool(n_threads).expect("the fleet pool builds");
        let captured = pool.install(|| {
            captured_debug(|| {
                let caught = panic::catch_unwind(AssertUnwindSafe(|| {
                    fleet.resolve_site_offsets(|entry| {
                        let bldg_id = entry.config.settings.bldg_id;
                        match bldg_id {
                            2 => panic!("injected pre-pass panic (first)"),
                            3 => panic!("injected pre-pass panic (second)"),
                            _ => SiteOffsetResolution {
                                offset: Ok(FixedOffset::east_opt(0).expect("UTC")),
                                diagnostics: vec![hares_input::SiteDiagnostic::Resolved(
                                    hares_input::SiteLocation {
                                        latitude_deg: bldg_id as f64,
                                        longitude_deg: 0.0,
                                        elevation_m: 0.0,
                                        utc_offset_h: 0.0,
                                        latitude_source: hares_input::FieldSource::Hpxml,
                                        longitude_source: hares_input::FieldSource::Hpxml,
                                        elevation_source: hares_input::FieldSource::Hpxml,
                                        utc_offset_source: hares_input::FieldSource::Hpxml,
                                    },
                                )],
                            },
                        }
                    })
                }));
                let payload = caught.expect_err("the pre-pass resumes the injected panic");
                let message = panic_hook::panic_payload_to_string(payload);
                assert!(
                    message.contains("injected pre-pass panic (first)"),
                    "the lowest-index panic's payload resumes at {n_threads} threads, got: {message}"
                );
                assert!(
                    !message.contains("(second)"),
                    "the higher-index panic does not resume at {n_threads} threads, got: {message}"
                );
            })
        });
        assert!(
            captured.contains("lat=1.0000"),
            "entry 0 emitted before the panic at {n_threads} threads, got: {captured}"
        );
        assert!(
            !captured.contains("lat=3.0000"),
            "no entry after the panic emitted at {n_threads} threads, got: {captured}"
        );
    }
}

#[test]
fn check_time_grid_floors_common_window_on_declared_offset_calendar() {
    use super::super::time_grid::check_time_grid;

    let entry = |start: chrono::DateTime<FixedOffset>, offset: FixedOffset, duration, time_res| {
        let mut config = short_configs(tempdir().expect("temp dir").path(), 1)
            .pop()
            .expect("config");
        config.settings.sim_config.start_time = start;
        config.settings.sim_config.duration = duration;
        config.settings.sim_config.time_res = time_res;
        config.settings.sim_config.reports.clear();
        (entry_with(config), offset)
    };
    fn entry_with(config: DwellingConfig) -> FleetEntry {
        FleetEntry {
            config,
            sample_weight: 1.0,
        }
    }

    let west7 = FixedOffset::west_opt(7 * 3600).expect("offset");
    let daily_start = west7
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("start");
    let (config, offset) = entry(daily_start, west7, Duration::hours(24), Duration::hours(1));
    check_time_grid(
        &[config],
        &[Some(offset)],
        Some(Alignment::Instant(west7)),
        hares_input::Frequency::Daily,
    )
    .expect("a -07:00 local day contains its whole reference period");

    let shifted_start = west7
        .with_ymd_and_hms(2021, 1, 1, 1, 0, 0)
        .single()
        .expect("start");
    let (config, offset) = entry(
        shifted_start,
        west7,
        Duration::hours(24),
        Duration::hours(1),
    );
    assert!(matches!(
        check_time_grid(
            &[config],
            &[Some(offset)],
            Some(Alignment::Instant(west7)),
            hares_input::Frequency::Daily,
        ),
        Err(FleetError::HeterogeneousTimeGrid { .. })
    ));

    let east530 = FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("offset");
    let hourly_start = east530
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("start");
    let (config, offset) = entry(
        hourly_start,
        east530,
        Duration::hours(1),
        Duration::hours(1),
    );
    check_time_grid(
        &[config],
        &[Some(offset)],
        Some(Alignment::Instant(east530)),
        hares_input::Frequency::Hourly,
    )
    .expect("a +05:30 local hour contains its whole reference period");
}

#[test]
fn extreme_instant_start_fails_closed_in_check_time_grid() {
    let west7 = FixedOffset::west_opt(7 * 3600).expect("offset");
    let start = west7
        .with_ymd_and_hms(262_142, 1, 1, 0, 0, 0)
        .single()
        .expect("valid start at max chrono year");
    let dir = tempdir().expect("temp dir");
    let mut config = short_configs(dir.path(), 1).pop().expect("config");
    config.settings.sim_config.start_time = start;
    config.settings.sim_config.reports.clear();
    let fleet = Fleet::from_buildings(vec![config])
        .expect("fleet")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("offset"),
        ));
    let report = FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::Annual,
        health_policy: hares_input::HealthPolicy::default(),
    };
    match fleet.simulate(&report, 1, chunk(1)) {
        Err(FleetError::HeterogeneousTimeGrid { .. }) => {}
        Err(other) => panic!("expected a fail-closed grid error, got {other:?}"),
        Ok(_) => panic!("an extreme start instant must be rejected"),
    }
}
