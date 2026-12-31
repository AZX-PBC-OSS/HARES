use super::*;

/// The ordered-merge differential: the streaming fold's aggregate is
/// the same bits whether the fold crosses the chunk barrier between
/// every home or runs one chunk, at the golden fleet's scale and at a
/// 12-home scale the barrier actually stresses (six crossings).
#[test]
fn fleet_fold_matches_collect_then_aggregate() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let collected = fleet
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the golden fleet runs");
    let streamed = fleet
        .simulate(&minutes_15(), 1, chunk(1))
        .expect("the golden fleet runs");

    assert_eq!(
        collected.aggregate.num_rows(),
        192,
        "two days of quarter hours"
    );
    assert_eq!(
        collected.covered_weight.num_rows(),
        192,
        "the covered weight carries the same periods"
    );
    assert_batches_bitwise_equal(
        &collected.aggregate,
        &streamed.aggregate,
        "the golden fleet's aggregate",
    );
    assert_batches_bitwise_equal(
        &collected.covered_weight,
        &streamed.covered_weight,
        "the golden fleet's covered weight",
    );
    assert_batches_bitwise_equal(
        &collected.homes_table(),
        &streamed.homes_table(),
        "the golden fleet's homes table",
    );
    assert_eq!(collected.coverage, streamed.coverage);
    assert_eq!(collected.n_succeeded, streamed.n_succeeded);
    assert_eq!(collected.peak_live_home_results, 3);
    assert_eq!(streamed.peak_live_home_results, 1);
    assert_eq!(collected.n_succeeded, 3, "every golden home folds");

    // The 12-home scale: distinct weights, six chunk crossings at
    // chunk size 2, compared against the one-chunk fold on bits.
    let weights: Vec<f64> = (1..=12).map(f64::from).collect();
    let homes: Vec<DwellingConfig> = (1..=12)
        .map(|idx| {
            golden_fleet_config(
                i64::try_from(idx).expect("home index"),
                [
                    "G0600770_2018.csv",
                    "G0600650_2018.csv",
                    "G0600790_2018.csv",
                ][idx % 3],
            )
        })
        .collect();
    let fleet = Fleet::from_buildings(homes)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(weights)
        .expect("the weights are finite and non-negative");
    let collected = fleet
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the 12-home fleet runs");
    let streamed = fleet
        .simulate(&minutes_15(), 1, chunk(2))
        .expect("the 12-home fleet runs");
    assert_batches_bitwise_equal(
        &collected.aggregate,
        &streamed.aggregate,
        "the 12-home fleet's aggregate",
    );
    assert_batches_bitwise_equal(
        &collected.covered_weight,
        &streamed.covered_weight,
        "the 12-home fleet's covered weight",
    );
}

/// One fleet result across every thread count and chunk size: the
/// aggregate, the covered weight, the homes table and the coverage,
/// compared column by column with the floats on bits.
#[test]
fn fleet_result_identical_across_threads_and_chunks() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let reference = fleet
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the golden fleet runs");
    for &n_threads in [1usize, 2, 8].iter() {
        for &size in [1usize, 2, 64].iter() {
            let result = fleet
                .simulate(&minutes_15(), n_threads, chunk(size))
                .expect("the golden fleet runs");
            assert_batches_bitwise_equal(
                &reference.aggregate,
                &result.aggregate,
                &format!("aggregate at {n_threads} threads, chunk {size}"),
            );
            assert_batches_bitwise_equal(
                &reference.covered_weight,
                &result.covered_weight,
                &format!("covered weight at {n_threads} threads, chunk {size}"),
            );
            assert_batches_bitwise_equal(
                &reference.homes_table(),
                &result.homes_table(),
                &format!("homes at {n_threads} threads, chunk {size}"),
            );
            assert_eq!(
                reference.coverage, result.coverage,
                "coverage at {n_threads} threads, chunk {size}"
            );
            assert_eq!(reference.n_succeeded, result.n_succeeded);
        }
    }
}

/// The memory bound's own read: the peak number of home results held
/// at once is the chunk size.
#[test]
fn fleet_peak_live_home_results_bounded_by_chunk() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    for (size, expected) in [(1usize, 1usize), (2, 2)] {
        let result = fleet
            .simulate(&minutes_15(), 2, chunk(size))
            .expect("the golden fleet runs");
        assert_eq!(result.peak_live_home_results, expected, "chunk size {size}");
    }
}

/// Reusing one fleet for another simulation repeats the complete result:
/// the benchmark hoists the fleet rather than rebuilding it per iteration,
/// so no invocation-scoped state may leak into the next run.
#[test]
fn fleet_reuse_repeats_the_same_result() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let report = minutes_15();

    let first = fleet
        .simulate(&report, 2, chunk(64))
        .expect("the first run executes");
    let second = fleet
        .simulate(&report, 2, chunk(64))
        .expect("the reused fleet runs again");

    assert_eq!(first.aggregate, second.aggregate);
    assert_eq!(first.covered_weight, second.covered_weight);
    assert_eq!(first.homes, second.homes);
    assert_eq!(first.coverage, second.coverage);
    assert_eq!(first.n_succeeded, second.n_succeeded);
    assert_eq!(first.peak_live_home_results, second.peak_live_home_results);
}

/// The pool cache's identity contract: the same thread count returns
/// the same process-wide pool, a different count its own. A deleted
/// cache fails the pointer equality; a cache keyed by anything else
/// fails the second half.
#[test]
fn fleet_pools_are_cached_per_thread_count() {
    let pool_a = cached_fleet_pool(2).expect("the two-thread pool builds");
    let pool_b = cached_fleet_pool(2).expect("the cached two-thread pool returns");
    assert!(
        std::sync::Arc::ptr_eq(&pool_a, &pool_b),
        "the same thread count must return the same pool"
    );
    let pool_c = cached_fleet_pool(3).expect("the three-thread pool builds");
    assert!(
        !std::sync::Arc::ptr_eq(&pool_a, &pool_c),
        "a different thread count must build its own pool"
    );
}

/// The cache is the simulate path's pool source: the first call with
/// a fresh thread count pays the worker threads' spawn allocations
/// on the calling thread (the counting allocator's counter), the
/// second call's cache hit pays none, and the runs themselves are
/// the same work on the same fleet. At the parent (a pool built per
/// call) the two windows were equal and this pin failed; the cache
/// is what makes the second window smaller. The count is one no
/// other test in this binary names, so the first call is the
/// cache's first fill even when the binary runs its tests in one
/// process.
#[test]
fn the_second_simulate_pays_no_pool_spawn() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let report = minutes_15();

    let before = hares_types::alloc_count::thread_allocations()
        .expect("the fleet test binary installs the counting allocator");
    fleet
        .simulate(&report, 7, chunk(64))
        .expect("the first run executes");
    let after_first = hares_types::alloc_count::thread_allocations()
        .expect("the counting allocator is installed");

    fleet
        .simulate(&report, 7, chunk(64))
        .expect("the second run executes");
    let after_second = hares_types::alloc_count::thread_allocations()
        .expect("the counting allocator is installed");

    let first = after_first - before;
    let second = after_second - after_first;
    assert!(
        second < first,
        "the second simulate's calling-thread allocations ({second}) must be \
         strictly below the first's ({first}): the first pays the pool's \
         worker spawns, the second must hit the cache"
    );
}

/// The aggregate's columns are the first folded home's own report
/// schema: every column after Time has the name and the unit metadata
/// of the variable of that name in the first home's Timestep memory
/// report of the same selection, and the covered weight carries the
/// same names in the same order.
#[test]
fn fleet_aggregate_columns_match_home_report_schema() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // The first home's own Timestep memory report of the same
    // selection, run standalone.
    let mut home_config = golden_fleet_config(1, "G0600770_2018.csv");
    home_config.settings.sim_config.reports = vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Timestep,
        destination: hares_input::Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(home_config).expect("the home builds");
    let engine = SimulationEngine::new();
    let sim_config = dwelling.sim_config().clone();
    let result = engine
        .run_dwelling(&mut dwelling, &sim_config)
        .expect("the home runs");
    let report = result
        .reports
        .iter()
        .find(|report| report.name == "frame")
        .expect("the memory report ran");
    let schema = report
        .batches()
        .first()
        .expect("the memory report retained batches")
        .schema();

    let fleet = golden_fleet();
    let fleet_result = fleet
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the golden fleet runs");
    let aggregate = &fleet_result.aggregate;

    assert_eq!(
        aggregate.num_columns(),
        schema.fields().len(),
        "Time plus every variable of the home's own report"
    );
    for slot in 1..aggregate.num_columns() {
        let fleet_field = aggregate.schema_ref().field(slot);
        let home_field = schema.field(slot);
        assert_eq!(fleet_field.name(), home_field.name(), "column {slot} name");
        assert_eq!(
            fleet_field.metadata().get("unit"),
            home_field.metadata().get("unit"),
            "column {} ({}) unit metadata",
            fleet_field.name(),
            slot
        );
        assert_eq!(
            *fleet_field.data_type(),
            arrow::datatypes::DataType::Float64,
            "column {} type",
            fleet_field.name()
        );
    }
    for slot in 0..fleet_result.covered_weight.num_columns() {
        assert_eq!(
            fleet_result.covered_weight.schema_ref().field(slot).name(),
            aggregate.schema_ref().field(slot).name(),
            "the covered weight's column {slot} names the same variable"
        );
    }
}

/// Fifteen-minute periods reduce one-minute steps: each power cell
/// equals `a*w_a + b*w_b` where `a` and `b` are the two homes' own
/// period means, added in step order and divided once by 15.
#[test]
fn fleet_minutes_15_reduces_one_minute_steps() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let examples = repo_root().join("data/examples");
    let home = |bldg_id: i64, schedule: PathBuf| DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(schedule)),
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
                start_time: fixture_start::fixture_start(),
                duration: Duration::hours(2),
                time_res: Duration::minutes(1),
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

    // Each home's own Timestep memory report, for the hand-computed
    // period means; the fleet homes carry no own reports. The probes
    // run at the fleet homes' building ids: the random streams
    // partition by seed and building id.
    let standalone = |bldg_id: i64, schedule: PathBuf| {
        let mut config = home(bldg_id, schedule);
        config.settings.sim_config.reports = vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(2),
            frequency: hares_input::Frequency::Timestep,
            destination: hares_input::Destination::Memory,
        }];
        let mut dwelling = Dwelling::from_config(config).expect("the home builds");
        let engine = SimulationEngine::new();
        let sim_config = dwelling.sim_config().clone();
        let result = engine
            .run_dwelling(&mut dwelling, &sim_config)
            .expect("the home runs");
        let batches: Vec<RecordBatch> = result
            .reports
            .iter()
            .flat_map(|report| report.batches().to_vec())
            .collect();
        // Per quarter hour: the mean of the fifteen step values, added
        // in step order and divided once by 15.
        let power_slot = batches
            .first()
            .expect("the memory report recorded")
            .schema_ref()
            .fields()
            .iter()
            .position(|field| field.name() == "Total Electric Power (kW)")
            .expect("the power column exists at tier 2");
        let mut means = Vec::new();
        let mut steps: Vec<f64> = Vec::new();
        for batch in &batches {
            let values = batch
                .column(power_slot)
                .as_any()
                .downcast_ref::<arrow::array::Float64Array>()
                .expect("a Float64 column");
            for row in 0..batch.num_rows() {
                steps.push(values.value(row));
                if steps.len() == 15 {
                    let sum = steps.iter().sum::<f64>();
                    means.push(sum / 15.0);
                    steps.clear();
                }
            }
        }
        means
    };
    let stock = examples.join("BEopt_example_schedule.csv");
    let a = standalone(1, stock.clone());
    // Same schedule, different building id: the random streams
    // partition by seed and building id, so the profiles differ, and
    // a swapped home or weight cannot pass. The bldg0112631 schedule
    // this probe once used carries unmapped-column warnings, which
    // would degrade the home out of the fold.
    let b = standalone(2, stock.clone());
    assert_eq!(a.len(), 8, "two hours of quarter hours");
    assert!(
        a.iter().zip(&b).any(|(a, b)| a.to_bits() != b.to_bits()),
        "the two homes' load profiles differ, so a swapped home or weight cannot pass"
    );

    let fleet = Fleet::from_buildings(vec![home(1, stock.clone()), home(2, stock)])
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, 3.0])
        .expect("the weights are finite and non-negative");
    let result = fleet
        .simulate(
            &FleetReport {
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::Minutes(
                    std::num::NonZeroU32::new(15).expect("15"),
                ),
                health_policy: hares_input::HealthPolicy::default(),
            },
            1,
            chunk(64),
        )
        .expect("the fleet runs");

    let aggregate = &result.aggregate;
    assert_eq!(aggregate.num_rows(), 8);
    let power_slot = aggregate
        .schema_ref()
        .fields()
        .iter()
        .position(|field| field.name() == "Total Electric Power (kW)")
        .expect("the power column folded");
    let values = aggregate
        .column(power_slot)
        .as_any()
        .downcast_ref::<arrow::array::Float64Array>()
        .expect("a Float64 column");
    for row in 0..8 {
        let expected = a[row] * 1.0 + b[row] * 3.0;
        assert_eq!(
            values.value(row).to_bits(),
            expected.to_bits(),
            "row {row}: the weighted sum of the homes' period means"
        );
    }
}

/// A Named selection keeps the names the home declares: the
/// aggregate's and the covered weight's columns are Time plus those
/// two variables, and the daily frequency gives two rows.
#[test]
fn fleet_report_selects_columns_and_frequency() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = golden_fleet();
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec![
            "Total Electric Power (kW)".to_string(),
            "Temperature - Indoor (C)".to_string(),
        ]),
        frequency: hares_input::Frequency::Daily,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the golden fleet runs");
    for table in [&result.aggregate, &result.covered_weight] {
        let names: Vec<String> = table
            .schema_ref()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect();
        assert_eq!(
            names,
            vec![
                "Time".to_string(),
                "Total Electric Power (kW)".to_string(),
                "Temperature - Indoor (C)".to_string(),
            ],
            "the selection's two variables, in order"
        );
        assert_eq!(table.num_rows(), 2, "two days at the daily frequency");
    }
}

/// A variable a home does not declare is not applicable to it: the
/// home neither fails nor folds a value for it.
#[test]
fn selection_missing_from_some_homes_does_not_fail_them() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    write_temp_file(&dir.path().join("schedule.csv"), &build_schedule_csv());
    write_temp_file(&dir.path().join("weather.epw"), &build_epw_8760());
    let fixtures = repo_root().join("tests/fixtures/hpxml/ochre_samples");
    let battery_home = DwellingConfig {
        hpxml: InputSource::Path(fixtures.join("base-battery.xml")),
        schedule: Some(InputSource::Path(dir.path().join("schedule.csv"))),
        weather: WeatherInput::Path(dir.path().join("weather.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            simulation_config(dir.path().join("battery.csv")),
            Some(serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}})),
            2,
            None,
        ),
        zone_manifest: None,
    };
    // A battery variable's name, from the battery home's own catalogue.
    let catalogue = Dwelling::from_config(battery_home.clone())
        .expect("the battery home builds")
        .catalogue();
    let battery_variable = catalogue
        .variables()
        .iter()
        .map(|def| def.name.to_string())
        .find(|name| name.contains("Battery"))
        .expect("the battery home declares battery variables");
    let plain_home = DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(dir.path().join("schedule.csv"))),
        weather: WeatherInput::Path(dir.path().join("weather.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            simulation_config(dir.path().join("plain.csv")),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    };

    let fleet = Fleet::from_buildings(vec![plain_home, battery_home])
        .expect("the homes carry no reserved report or shared destination");
    let report = FleetReport {
        selection: hares_input::Selection::Named(vec![
            battery_variable.clone(),
            "Total Electric Power (kW)".to_string(),
        ]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("neither home fails on the missing name");
    assert_eq!(result.n_succeeded, 2, "both homes succeed");
    for home in &result.homes {
        assert!(
            !matches!(home.status, HomeStatus::Failed(_)),
            "a name the home does not declare must not fail it: {:?}",
            home.status
        );
    }
}

/// A selection name no home declares, and a pattern that matches
/// nothing in any home, are the unmatched-selection error.
#[test]
fn selection_matching_no_home_is_an_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 2))
        .expect("the configs carry no reserved report or shared destination");

    let named = FleetReport {
        selection: hares_input::Selection::Named(vec!["No Such Variable (kW)".to_string()]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let err = fleet
        .simulate(&named, 1, chunk(64))
        .expect_err("no home declares the name");
    assert!(
        matches!(err, FleetError::UnmatchedSelection { ref names } if names == &vec!["No Such Variable (kW)".to_string()]),
        "the error names the unmatched selection: {err}"
    );

    let pattern = FleetReport {
        selection: hares_input::Selection::Pattern("NoSuchVariable*".to_string()),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let err = fleet
        .simulate(&pattern, 1, chunk(64))
        .expect_err("the pattern matches nothing");
    assert!(
        matches!(err, FleetError::UnmatchedSelection { ref names } if names.first().map(String::as_str) == Some("NoSuchVariable*")),
        "the error names the unmatched pattern: {err}"
    );
}

/// One home requests the run metrics and one does not: the homes
/// table's metrics columns ride (any home's request adds them), and
/// the home without the request reads null in both.
#[test]
fn mixed_metrics_homes_keep_the_columns_and_read_null() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut configs = vec![
        golden_fleet_config(1, "G0600770_2018.csv"),
        golden_fleet_config(2, "G0600650_2018.csv"),
    ];
    configs[1].settings.sim_config.metrics = false;
    let fleet = Fleet::from_buildings(configs)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, 1.0])
        .expect("the weights are finite and non-negative");
    let result = fleet
        .simulate(&minutes_15(), 1, chunk(64))
        .expect("the fleet runs");
    assert!(
        result.homes[0].metrics.is_some(),
        "the first home requested metrics"
    );
    assert!(
        result.homes[1].metrics.is_none(),
        "the second home did not request them"
    );

    let table = result.homes_table();
    let names: Vec<&str> = table
        .schema_ref()
        .fields()
        .iter()
        .map(|field| field.name().as_str())
        .collect();
    assert!(
        names.contains(&"total_energy_kwh") && names.contains(&"peak_power_kw"),
        "the metrics columns ride: {names:?}"
    );
    let energy = table
        .column(
            names
                .iter()
                .position(|n| *n == "total_energy_kwh")
                .expect("named"),
        )
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a Float64 column");
    let peak = table
        .column(
            names
                .iter()
                .position(|n| *n == "peak_power_kw")
                .expect("named"),
        )
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a Float64 column");
    assert!(
        !energy.is_null(0) && !peak.is_null(0),
        "the requesting home carries both"
    );
    assert!(
        energy.is_null(1) && peak.is_null(1),
        "the other home reads null"
    );
}

// -------------------------------------------------------------------
// A flagged or degraded home is never a success: the acceptance.
// -------------------------------------------------------------------

/// The fleet selection's status and reason columns read off the homes
/// table, the one surface both the old and the new classification
/// spell.
fn table_string_column(table: &RecordBatch, name: &str) -> Vec<Option<String>> {
    let slot = table
        .schema_ref()
        .fields()
        .iter()
        .position(|field| field.name() == name)
        .unwrap_or_else(|| panic!("no {name} column"));
    let values = table
        .column(slot)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("a Utf8 column");
    (0..values.len())
        .map(|row| (!values.is_null(row)).then(|| values.value(row).to_string()))
        .collect()
}

fn table_float_column(table: &RecordBatch, name: &str) -> Vec<Option<f64>> {
    let slot = table
        .schema_ref()
        .fields()
        .iter()
        .position(|field| field.name() == name)
        .unwrap_or_else(|| panic!("no {name} column"));
    let values = table
        .column(slot)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a Float64 column");
    (0..values.len())
        .map(|row| (!values.is_null(row)).then(|| values.value(row)))
        .collect()
}

/// The stock schedule with one added column `unread_load` (every value
/// 0.0), which no mapping reads: the run carries the unmapped-column
/// `Warning`. Written under `dir` so the stock file is untouched.
fn schedule_with_unread_column(dir: &Path) -> PathBuf {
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
    let dest = dir.join("unread_load_schedule.csv");
    fs::write(&dest, out).expect("the schedule copy writes");
    dest
}

/// The unread-load acceptance fleet: the base fixture at 24 h and
/// 900 s, the first home on the stock schedule and the second on the
/// unread-load copy, weights 1 and 2, folded at the hour.
fn fl2_fleet(unread_schedule: &Path, metrics: bool) -> Fleet {
    let home = |bldg_id: i64, schedule: &Path| DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(schedule.to_path_buf())),
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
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
                start_time: fixture_start::fixture_start(),
                duration: Duration::hours(24),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics,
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
    Fleet::from_buildings(vec![
        home(
            1,
            &repo_root().join("data/examples/BEopt_example_schedule.csv"),
        ),
        home(2, unread_schedule),
    ])
    .expect("the homes carry no reserved report or shared destination")
    .with_sample_weights(vec![1.0, 2.0])
    .expect("the weights are finite and non-negative")
}

fn report_24h_hourly() -> crate::fold::FleetReport {
    crate::fold::FleetReport {
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    }
}

/// The clean home's own hourly period means of the power column, run
/// standalone at the fleet home's building id, seed and inputs: the
/// Timestep memory report grouped four 900 s steps to the hour, the
/// mean dividing once, in bucket order.
fn standalone_hourly_power_means(bldg_id: i64, schedule: &Path) -> Vec<f64> {
    let mut config = DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(schedule.to_path_buf())),
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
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
                start_time: fixture_start::fixture_start(),
                duration: Duration::hours(24),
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
    config.settings.sim_config.reports = vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Timestep,
        destination: hares_input::Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(config).expect("the home builds");
    let engine = SimulationEngine::new();
    let sim_config = dwelling.sim_config().clone();
    let result = engine
        .run_dwelling(&mut dwelling, &sim_config)
        .expect("the home runs");
    let batches: Vec<RecordBatch> = result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect();
    let power_slot = batches
        .first()
        .expect("the memory report recorded")
        .schema_ref()
        .fields()
        .iter()
        .position(|field| field.name() == "Total Electric Power (kW)")
        .expect("the power column exists at tier 2");
    let mut means = Vec::new();
    let mut steps: Vec<f64> = Vec::new();
    for batch in &batches {
        let values = batch
            .column(power_slot)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a Float64 column");
        for row in 0..batch.num_rows() {
            steps.push(values.value(row));
            if steps.len() == 4 {
                means.push(steps.iter().sum::<f64>() / 4.0);
                steps.clear();
            }
        }
    }
    means
}

/// A home that finishes with a warning is never a fleet success: the
/// warned home is degraded with its reason naming the event, its
/// weight sits outside weight_ok, it counts out of n_succeeded, and
/// it enters no cell of the aggregate or the covered weight.
#[test]
fn flagged_home_is_not_counted_as_success() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let unread = schedule_with_unread_column(dir.path());
    let fleet = fl2_fleet(&unread, false);

    let result = fleet
        .simulate(&report_24h_hourly(), 1, chunk(64))
        .expect("the fleet runs");
    assert_eq!(result.homes.len(), 2);

    // The canary: the stock home is ok, so a warning the fixture
    // carries fails here, naming it.
    let table = result.homes_table();
    let statuses = table_string_column(&table, "status");
    let reasons = table_string_column(&table, "reason");
    assert_eq!(statuses[0].as_deref(), Some("ok"), "the stock home is ok");
    assert_eq!(
        statuses[1].as_deref(),
        Some("degraded"),
        "the warned home is not a success"
    );
    let reason = reasons[1]
        .as_deref()
        .expect("the degraded home names its reason");
    assert!(
        reason.contains("unread_load"),
        "the reason names the event: {reason}"
    );

    // The success count is the ok homes alone, and the degraded
    // home's weight sits outside weight_ok.
    assert_eq!(result.n_succeeded, 1);
    assert_eq!(result.coverage.weight_ok, 1.0);

    // The degraded home enters no cell: the covered weight is the
    // clean home's 1.0 in every produced cell. A column no home
    // produced (the unmet-load column no producer claims) is
    // uncovered in every row.
    assert_eq!(result.aggregate.num_rows(), 24, "24 hourly periods");
    for slot in 1..result.covered_weight.num_columns() {
        let weights = table_float_column(
            &result.covered_weight,
            result.covered_weight.schema_ref().field(slot).name(),
        );
        if weights.iter().all(Option::is_none) {
            continue;
        }
        for (row, weight) in weights.iter().enumerate() {
            let weight = weight.expect("every produced cell is covered by the clean home");
            if weight == 0.0 {
                // No home produced the variable here (the unmet-load
                // column no producer claims): the covered weight's
                // honest zero.
                continue;
            }
            assert_eq!(
                weight.to_bits(),
                1.0_f64.to_bits(),
                "row {row}: only the clean home's weight"
            );
        }
    }

    // Every aggregate cell is the clean home's own period value: the
    // power column equals its standalone hourly means on bits.
    let means = standalone_hourly_power_means(
        1,
        &repo_root().join("data/examples/BEopt_example_schedule.csv"),
    );
    assert_eq!(means.len(), 24);
    let power = table_float_column(&result.aggregate, "Total Electric Power (kW)");
    for (row, mean) in means.iter().enumerate() {
        let cell = power[row].expect("the cell is covered");
        assert_eq!(
            cell.to_bits(),
            mean.to_bits(),
            "row {row}: the clean home's period value alone"
        );
    }
}

/// The one classification: clean health with no warning and a
/// disabled or converged warm-up is `Ok`; each health counter alone,
/// an unconverged warm-up alone and one warning alone are each
/// `Degraded` with a reason naming that event; an error, a
/// `HealthPolicyViolation` included, is `Failed` naming it.
#[test]
fn home_status_follows_health_and_warnings() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let run = |health: RunHealth, warnings: Vec<hares_types::Warning>| RunResult {
        reports: Vec::new(),
        metrics: None,
        health,
        warnings,
        warnings_dropped: 0,
        capability_flags: hares_core::CapabilityFlags {
            version: hares_core::MODEL_METADATA_VERSION,
            ground_coupling_iso13370_slab: false,
            ground_coupling_iso13370_foundation_wall: false,
            envelope_rc_split: false,
            envelope_band_limited_ladder: false,
            hvac_load_to_setpoint: false,
        },
        model_validity: hares_core::ModelValidity {
            version: hares_core::MODEL_METADATA_VERSION,
            scope: hares_core::ModelValidityScope::NotApplicable,
            corrections: Vec::new(),
        },
        provenance: Provenance {
            build: hares_core::BuildInfo::get(),
            catalogue_digest: [0; 32],
            settings: DwellingSettings::new(
                simulation_config(PathBuf::from("unused.csv")),
                None,
                1,
                None,
            ),
            site_utc_offset_s: 0,
            equipment: Vec::new(),
            inputs: None,
            tariff: None,
            script: None,
            replay_blockers: Vec::new(),
            weather_tick_override: false,
        },
    };
    let status = |run: &RunResult| home_status(&Ok(run.clone()));

    // Clean health, no warning, the warm-up disabled: Ok.
    assert_eq!(
        status(&run(RunHealth::default(), Vec::new())),
        HomeStatus::Ok
    );

    // A converged warm-up is not an event.
    let converged = RunHealth {
        warmup: WarmupOutcome::Ran {
            days_run: 2,
            converged: true,
            residuals: None,
        },
        ..RunHealth::default()
    };
    assert_eq!(status(&run(converged, Vec::new())), HomeStatus::Ok);

    // Each non-zero health counter alone is Degraded naming it, the
    // run's every counter through the one enumeration: a new counter
    // the enumeration misses cannot classify as Ok here.
    let counters = [
        "port_rollbacks",
        "rejected_control_signals",
        "clamped_actions",
        "curve_index_clamps",
        "fluid_payload_absences",
        "evicted_actors",
        "cross_tier_deadband_events",
        "ideal_capacity_unsolved_steps",
    ];
    for name in counters {
        let mut health = RunHealth::default();
        match name {
            "port_rollbacks" => health.port_rollbacks = 1,
            "rejected_control_signals" => health.rejected_control_signals = 1,
            "clamped_actions" => health.clamped_actions = 1,
            "curve_index_clamps" => health.curve_index_clamps = 1,
            "fluid_payload_absences" => health.fluid_payload_absences = 1,
            "evicted_actors" => health.evicted_actors = 1,
            "cross_tier_deadband_events" => health.cross_tier_deadband_events = 1,
            "ideal_capacity_unsolved_steps" => health.ideal_capacity_unsolved_steps = 1,
            other => panic!("no such counter: {other}"),
        }
        match status(&run(health, Vec::new())) {
            HomeStatus::Degraded(reason) => assert!(
                reason.contains(name) && reason.contains('1'),
                "the reason names the counter and its count: {reason}"
            ),
            other => panic!("{name} alone must be degraded, got {other:?}"),
        }
    }

    // An unconverged warm-up alone is Degraded naming it.
    let unconverged = RunHealth {
        warmup: WarmupOutcome::Ran {
            days_run: 5,
            converged: false,
            residuals: None,
        },
        ..RunHealth::default()
    };
    match status(&run(unconverged, Vec::new())) {
        HomeStatus::Degraded(reason) => assert!(
            reason.contains("warm-up"),
            "the reason names the warm-up: {reason}"
        ),
        other => panic!("an unconverged warm-up must be degraded, got {other:?}"),
    }

    // One warning alone is Degraded naming it.
    let warning = hares_types::Warning::new("schedule", "the unmapped column");
    match status(&run(RunHealth::default(), vec![warning])) {
        HomeStatus::Degraded(reason) => assert!(
            reason.contains("schedule") && reason.contains("the unmapped column"),
            "the reason names the warning: {reason}"
        ),
        other => panic!("a warning must be degraded, got {other:?}"),
    }

    // A run error is Failed with the error.
    let err = HaresError::Simulation("the run failed".to_string());
    match home_status(&Err(err)) {
        HomeStatus::Failed(reason) => {
            assert!(reason.contains("the run failed"), "{reason}");
        }
        other => panic!("an error must be failed, got {other:?}"),
    }

    // A health-policy violation is Failed naming it.
    let violation = HaresError::HealthPolicyViolation {
        event: hares_types::HealthEvent::ClampedAction,
        step_index: Some(7),
        origin: "the equipment".to_string(),
        count: 1,
        limit: 0,
    };
    match home_status(&Err(violation)) {
        HomeStatus::Failed(reason) => {
            assert!(
                reason.contains("health policy") && reason.contains("the equipment"),
                "the failure names the violation: {reason}"
            );
        }
        other => panic!("a policy violation must be failed, got {other:?}"),
    }
}

/// The battery fleet: the plain home and the battery home over the
/// committed fixtures, at 24 h and 900 s, the battery declaring the
/// `Manual` control its test requires. The plain home is entry 1 at
/// weight 3, the battery home entry 2 at weight 1; the battery
/// variable's name comes from the battery home's own catalogue.
fn battery_fleet(order_battery_first: bool, metrics: bool) -> (Fleet, String) {
    let examples = repo_root().join("data/examples");
    let fixtures = repo_root().join("tests/fixtures/hpxml/ochre_samples");
    let home =
        |bldg_id: i64, hpxml: PathBuf, overrides: Option<serde_json::Value>| DwellingConfig {
            hpxml: InputSource::Path(hpxml),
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
                    start_time: fixture_start::fixture_start(),
                    duration: Duration::hours(24),
                    time_res: Duration::seconds(900),
                    reports: Vec::new(),
                    diagnostics: false,
                    metrics,
                    output_chunk_size: 10_000,
                    setpoint_deadband_c: None,
                    master_seed: 0,
                    civil_timezone: None,
                    site_location: hares_input::SiteLocationOverride::default(),
                    max_consecutive_step_failures:
                        hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                    health_policy: hares_input::HealthPolicy::default(),
                    first_hour_interpolation: hares_input::FirstHour::default(),
                    weather_year: hares_input::WeatherYear::default(),
                    warmup: hares_input::Warmup::Disabled,
                    strict_envelope_lut: false,
                    physics_profile: hares_input::PhysicsProfile::default(),
                },
                overrides,
                bldg_id,
                None,
            ),
            zone_manifest: None,
        };
    let plain = home(1, fixtures.join("base.xml"), None);
    let battery = home(
        2,
        fixtures.join("base-battery.xml"),
        Some(serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}})),
    );
    let battery_variable = Dwelling::from_config(battery.clone())
        .expect("the battery home builds")
        .catalogue()
        .variables()
        .iter()
        .map(|def| def.name.to_string())
        .find(|name| name.contains("Battery"))
        .expect("the battery home declares battery variables");
    let configs = if order_battery_first {
        // The battery home is entry 1 at weight 1, the plain home
        // entry 2 at weight 3.
        Fleet::from_buildings(vec![battery, plain])
            .expect("the homes carry no reserved report or shared destination")
            .with_sample_weights(vec![1.0, 3.0])
            .expect("the weights are finite and non-negative")
    } else {
        Fleet::from_buildings(vec![plain, battery])
            .expect("the homes carry no reserved report or shared destination")
            .with_sample_weights(vec![3.0, 1.0])
            .expect("the weights are finite and non-negative")
    };
    (configs, battery_variable)
}

/// A home whose restricted selection holds no variable is ok and
/// uncovered: it folds nothing, keeps periods_folded 0, and counts in
/// weight_ok and n_succeeded; the aggregate's rows are the folding
/// home's, the battery column's covered weight its weight alone.
#[test]
fn home_with_no_selected_variable_is_ok_and_uncovered() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (fleet, battery_variable) = battery_fleet(false, false);
    let report = crate::fold::FleetReport {
        selection: hares_input::Selection::Named(vec![battery_variable]),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");

    // The plain home is ok and uncovered; the battery home folds.
    assert_eq!(result.homes[0].status, HomeStatus::Ok);
    assert_eq!(result.homes[0].periods_folded, 0);
    assert_eq!(result.homes[1].status, HomeStatus::Ok);
    assert_eq!(result.homes[1].periods_folded, 24);
    assert_eq!(result.coverage.weight_ok, 4.0);
    assert_eq!(result.n_succeeded, 2);

    // The aggregate: the battery home's 24 hourly rows, its column's
    // covered weight 1 in each.
    assert_eq!(result.aggregate.num_rows(), 24);
    let weight_name = result.covered_weight.schema_ref().field(1).name().clone();
    let weights = table_float_column(&result.covered_weight, &weight_name);
    for (row, weight) in weights.iter().enumerate() {
        assert_eq!(
            weight.expect("covered").to_bits(),
            1.0_f64.to_bits(),
            "row {row}: the battery home's weight alone"
        );
    }
}

/// One standalone home's hourly period table: per variable column,
/// the period value in bucket order, by the column's over-time rule
/// (the four 900 s steps summed or meaned as the rule says), the
/// column names alongside.
fn standalone_home_hourly(config: &DwellingConfig) -> (Vec<String>, Vec<Vec<Option<f64>>>) {
    let mut config = config.clone();
    config.settings.sim_config.reports = vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Timestep,
        destination: hares_input::Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(config).expect("the home builds");
    let engine = SimulationEngine::new();
    let sim_config = dwelling.sim_config().clone();
    let result = engine
        .run_dwelling(&mut dwelling, &sim_config)
        .expect("the home runs");
    let batches: Vec<RecordBatch> = result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect();
    let schema = batches
        .first()
        .expect("the memory report recorded")
        .schema_ref()
        .clone();
    let names: Vec<String> = schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| field.name().clone())
        .collect();
    let over_time: Vec<hares_types::Aggregation> = schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| {
            crate::fold::field_fleet_rules(field)
                .expect("the schema builder writes the kind tag")
                .0
                .aggregation
        })
        .collect();
    // Null-aware period building, the reducer's own rule: a null cell
    // (a variable no step produced: the unmet-load column no
    // producer claims) contributes to neither the sum nor the valid
    // count, the period closes on the row count (four rows to the
    // hour), a Sum period sums the valid steps, a Mean divides by the
    // valid count, and a period with no valid step is null.
    let mut columns: Vec<Vec<Option<f64>>> = names.iter().map(|_| Vec::new()).collect();
    let mut sums = vec![0.0; names.len()];
    let mut counts = vec![0_u32; names.len()];
    let mut rows_in_bucket = 0_usize;
    for batch in &batches {
        for row in 0..batch.num_rows() {
            for (slot, _) in columns.iter().enumerate() {
                let values = batch
                    .column(slot + 1)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("a Float64 column");
                if !values.is_null(row) {
                    sums[slot] += values.value(row);
                    counts[slot] += 1;
                }
            }
            rows_in_bucket += 1;
            if rows_in_bucket == 4 {
                for (slot, column) in columns.iter_mut().enumerate() {
                    // This helper's periods carry Sum and Mean rules
                    // only: a Mode column reaches the fleet's fold
                    // through the reducer's own mode rule upstream,
                    // not through this helper.
                    let reduced = match over_time[slot] {
                        hares_types::Aggregation::Sum if counts[slot] > 0 => Some(sums[slot]),
                        hares_types::Aggregation::Mean if counts[slot] > 0 => {
                            Some(sums[slot] / f64::from(counts[slot]))
                        }
                        _ => None,
                    };
                    column.push(reduced);
                    sums[slot] = 0.0;
                    counts[slot] = 0;
                }
                rows_in_bucket = 0;
            }
        }
    }
    (names, columns)
}

/// The battery home and the plain home aggregate together: the
/// aggregate's columns are the union of the two homes' variables,
/// each battery variable's cell the battery home's period value with
/// covered weight 1 (the plain home contributes neither value nor
/// weight to a variable it does not declare), and every shared
/// variable the combination of both homes' period values by the rule
/// in force.
#[test]
fn battery_home_and_plain_home_aggregate_together() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (fleet, _battery_variable) = battery_fleet(true, false);
    let report = crate::fold::FleetReport {
        selection: hares_input::Selection::Verbosity(2),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");

    // Both homes are ok (the canary), both fold.
    for home in &result.homes {
        assert_eq!(home.status, HomeStatus::Ok, "{}", home.bldg_id);
    }
    assert_eq!(result.coverage.weight_ok, 4.0);
    assert_eq!(result.n_succeeded, 2);
    assert!(result.aggregate.num_rows() > 0, "a non-empty aggregate");

    // The two homes' standalone hourly tables: the source of the
    // hand-computed cells.
    let examples = repo_root().join("data/examples");
    let fixtures = repo_root().join("tests/fixtures/hpxml/ochre_samples");
    let plain_config = DwellingConfig {
        hpxml: InputSource::Path(fixtures.join("base.xml")),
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
                start_time: fixture_start::fixture_start(),
                duration: Duration::hours(24),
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
            1,
            None,
        ),
        zone_manifest: None,
    };
    let battery_config = DwellingConfig {
        hpxml: InputSource::Path(fixtures.join("base-battery.xml")),
        settings: DwellingSettings {
            overrides: Some(serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}})),
            bldg_id: 2,
            ..plain_config.settings.clone()
        },
        ..plain_config.clone()
    };
    let (plain_names, plain_columns) = standalone_home_hourly(&plain_config);
    let (battery_names, battery_columns) = standalone_home_hourly(&battery_config);

    // The union's first appearance is the battery home's schema (it
    // is entry 1 and declares the superset), then the plain home's
    // extras, if any.
    let aggregate_names: Vec<String> = result
        .aggregate
        .schema_ref()
        .fields()
        .iter()
        .skip(1)
        .map(|field| field.name().clone())
        .collect();
    for name in &plain_names {
        assert!(
            battery_names.contains(name),
            "the battery home declares the plain home's {name}"
        );
    }
    for (position, name) in aggregate_names.iter().enumerate() {
        let expected = battery_names
            .iter()
            .position(|candidate| candidate == name)
            .unwrap_or_else(|| {
                plain_names
                    .iter()
                    .position(|candidate| candidate == name)
                    .expect("the union holds only the homes' variables")
            });
        assert_eq!(
            position, expected,
            "{name}: the union keeps the first appearance's position"
        );
    }

    // Every cell of every column, on bits: a battery-only variable
    // carries the battery home's value with covered weight 1; a
    // shared variable the weighted combination by its rule, with the
    // two homes' covered weight 4. A column no home produced (the
    // unmet-load column no producer claims) is null in the aggregate
    // and uncovered in every row.
    let rows = result.aggregate.num_rows();
    for (slot, name) in aggregate_names.iter().enumerate() {
        let battery_only = !plain_names.contains(name);
        let battery_slot = battery_names
            .iter()
            .position(|candidate| candidate == name)
            .expect("the battery home declares the column");
        let plain_slot = plain_names.iter().position(|candidate| candidate == name);
        let battery = &battery_columns[battery_slot];
        let field = result.aggregate.schema_ref().field(slot + 1);
        let across = crate::fold::field_fleet_rules(field)
            .expect("the schema builder writes the kind tag")
            .1;
        let aggregate_column = table_float_column(&result.aggregate, name);
        let weight_column = table_float_column(&result.covered_weight, name);
        for row in 0..rows {
            let weight = weight_column[row];
            let Some(weight) = weight else {
                assert_eq!(
                    aggregate_column[row], None,
                    "{name} row {row}: an uncovered cell's aggregate is null"
                );
                continue;
            };
            if weight == 0.0 {
                // No home produced the variable here (the unmet-load
                // column no producer claims): the aggregate cell is
                // null and the covered weight is its honest zero.
                assert_eq!(
                    aggregate_column[row], None,
                    "{name} row {row}: a zero-covered cell's aggregate is null"
                );
                continue;
            }
            if battery_only {
                assert_eq!(
                    weight.to_bits(),
                    1.0_f64.to_bits(),
                    "{name} row {row}: the battery home's weight alone"
                );
                assert_eq!(
                    aggregate_column[row].expect("covered").to_bits(),
                    battery[row]
                        .expect("the battery home's period value")
                        .to_bits(),
                    "{name} row {row}: the battery home's period value"
                );
            } else {
                let plain = &plain_columns[plain_slot.expect("the plain home declares it")];
                let plain = plain[row]
                    .unwrap_or_else(|| panic!("{name} row {row}: the plain home's period value"));
                let battery = battery[row]
                    .unwrap_or_else(|| panic!("{name} row {row}: the battery home's period value"));
                let expected = match across {
                    hares_types::AcrossHomes::Sum => plain * 3.0 + battery,
                    hares_types::AcrossHomes::Mean => (plain * 3.0 + battery) / 4.0,
                };
                assert_eq!(
                    weight.to_bits(),
                    4.0_f64.to_bits(),
                    "{name} row {row}: both homes' weights"
                );
                assert_eq!(
                    aggregate_column[row].expect("covered").to_bits(),
                    expected.to_bits(),
                    "{name} row {row}: the weighted combination"
                );
            }
        }
    }
}

/// The fleet's run metrics ride the homes' own request: with it, the
/// aggregate is non-empty and every home's metrics are non-zero; the
/// degraded home's included. Without it, the homes table carries no
/// metrics columns.
#[test]
fn default_fleet_produces_aggregate_and_metrics() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let unread = schedule_with_unread_column(dir.path());

    {
        let fleet = fl2_fleet(&unread, true);
        let result = fleet
            .simulate(&report_24h_hourly(), 1, chunk(64))
            .expect("the fleet runs");
        assert!(result.aggregate.num_rows() > 0, "a non-empty aggregate");
        for home in &result.homes {
            let metrics = home
                .metrics
                .as_ref()
                .expect("the home's config requested metrics");
            assert!(
                metrics.total_energy_kwh.net_energy_kwh != 0.0,
                "home {}'s metrics are non-zero",
                home.bldg_id
            );
        }
        let table = result.homes_table();
        let names: Vec<String> = table
            .schema_ref()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect();
        assert!(names.contains(&"total_energy_kwh".to_string()));
    }

    let fleet = fl2_fleet(&unread, false);
    let result = fleet
        .simulate(&report_24h_hourly(), 1, chunk(64))
        .expect("the fleet runs");
    let names: Vec<String> = result
        .homes_table()
        .schema_ref()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    assert!(
        !names.contains(&"total_energy_kwh".to_string()),
        "no home requested metrics: the homes table carries none"
    );
}

/// A fleet whose every home is degraded has no covered ok weight: the
/// NoCoveredWeight error carries the counts per status and the full
/// homes table, so every home's status and reason survive the error.
#[test]
fn zero_ok_weight_raises() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let unread = schedule_with_unread_column(dir.path());
    let home = |bldg_id: i64| DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(unread.clone())),
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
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
                start_time: fixture_start::fixture_start(),
                duration: Duration::hours(24),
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
    let fleet = Fleet::from_buildings(vec![home(1), home(2)])
        .expect("the homes carry no reserved report or shared destination");

    let err = fleet
        .simulate(&report_24h_hourly(), 1, chunk(64))
        .expect_err("no home is ok: the ok weight is zero");
    let message = err.to_string();
    assert!(
        message.contains("0 ok") && message.contains("2 degraded") && message.contains("0 failed"),
        "the message names the counts: {message}"
    );
    match err {
        FleetError::NoCoveredWeight {
            ok,
            degraded,
            failed,
            homes,
        } => {
            assert_eq!((ok, degraded, failed), (0, 2, 0));
            let ids = homes
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("an Int64 bldg_id column");
            let statuses = table_string_column(&homes, "status");
            let reasons = table_string_column(&homes, "reason");
            assert_eq!(ids.value(0), 1);
            assert_eq!(ids.value(1), 2);
            for row in 0..2 {
                assert_eq!(statuses[row].as_deref(), Some("degraded"));
                let reason = reasons[row]
                    .as_deref()
                    .expect("the degraded home names its reason");
                assert!(
                    reason.contains("unread_load"),
                    "the reason names the event: {reason}"
                );
            }
        }
        other => panic!("expected NoCoveredWeight, got {other:?}"),
    }
}

// -------------------------------------------------------------------
// The fleet's Enum columns fold by Mode in both stages: the
// acceptance.
// -------------------------------------------------------------------

/// One home of the `fleet_same_offset_300s` manifest's shape as a config:
/// the manifest's sim config (2 days at 300 s from local midnight
/// 2018-01-01 -08:00, warm-up disabled, the manifest's metrics request)
/// and its empty override map, on the bldg0176227 building the manifest
/// carried before its corpus construction warning moved the manifest to a
/// warning-free home. These tests use the closed-gap defaults overlay, so
/// their assembled physics is unchanged.
fn fleet_same_offset_config(bldg_id: i64, weather: &str) -> DwellingConfig {
    let root = repo_root();
    DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/resstock/2025.1/bldg0176227/home.xml")),
        schedule: Some(InputSource::Path(
            root.join("tests/fixtures/resstock/2025.1/bldg0176227/in.schedules.csv"),
        )),
        weather: WeatherInput::Path(
            root.join(format!("tests/fixtures/resstock/2025.1/weather/{weather}")),
        ),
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
                start_time: chrono::DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00")
                    .expect("the manifest's start"),
                duration: Duration::seconds(172800),
                time_res: Duration::seconds(300),
                reports: Vec::new(),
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
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            Some(serde_json::json!({})),
            bldg_id,
            None,
        ),
        zone_manifest: None,
    }
}

/// The mode probe: an actor declaring a three-label Enum variable and
/// publishing a scripted code each step. The first 15-minute
/// period's three 300 s steps report codes 0, 2 and 2, so the
/// period's declared reduction is 2, the most frequent code, never
/// the mean (4/3, which is no code).
struct ModeProbeActor {
    steps: u64,
    telemetry: Telemetry,
}

impl ModeProbeActor {
    const NAME: &str = "mode_probe";
    const COLUMN: &str = "actor:mode_probe:mode";

    const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::full(
        "mode",
        Unit::Code,
        VariableKind::Enum {
            labels: EnumLabels::Static(&["a", "b", "c"]),
        },
        Aggregation::Mode,
        Sampling::InstantAtEnd,
        "the mode probe's scripted code",
    )];

    fn code(steps: u64) -> f64 {
        match steps {
            1 => 0.0,
            2 | 3 => 2.0,
            _ => 0.0,
        }
    }
}

impl Actor for ModeProbeActor {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {
        self.steps += 1;
        self.telemetry.set("mode", Self::code(self.steps));
    }
}

/// The per-home stage: the home's fleet reducer takes Mode over time
/// for an Enum variable, as its declaration says. The probe's first
/// period reports codes 0, 2 and 2 over its three steps; the reduced
/// period is 2, the most frequent code with the tie to the lowest,
/// never the mean 4/3.
#[test]
fn home_mode_over_time_is_the_most_frequent_code() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut config = fleet_same_offset_config(1, "G0600770_2018.csv");
    // Verbosity(0): the actor registers after construction, so the
    // report cannot name the probe's column; the actor columns ride
    // every verbosity tier, and the run resolves the tier after the
    // actor is in the catalogue.
    config
        .settings
        .sim_config
        .reports
        .push(hares_input::ReportSpec {
            name: "fleet".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::Timestep,
            destination: hares_input::Destination::Callback,
        });
    let mut dwelling = Dwelling::from_config(config.clone()).expect("the home builds");
    dwelling
        .add_actor(Box::new(ModeProbeActor {
            steps: 0,
            telemetry: Telemetry::from_fields(ModeProbeActor::OUTPUT_VARIABLES),
        }))
        .expect("the probe actor registers");
    let state = Arc::new(Mutex::new(HomeFoldState::new(&HomeFoldAlignment {
        frequency: hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        step_ms: 300_000,
        calendar: PeriodCalendar::home(),
        key_offset_s: 0,
        instant_aligned: false,
    })));
    dwelling
        .attach_callback("fleet", Box::new(ReducerFeed::new(state.clone())))
        .expect("the callback attaches");

    let engine = SimulationEngine::new();
    engine
        .run_dwelling(&mut dwelling, &config.settings.sim_config)
        .expect("the home runs");

    let (table, fields) = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .finish();
    let slot = fields
        .iter()
        .position(|field| field.name() == ModeProbeActor::COLUMN)
        .expect("the probe column folds");
    let (_, values) = table.iter().next().expect("periods reduced");
    assert_eq!(
        values[slot],
        Some(2.0),
        "the first period's value is the most frequent code of 0, 2, 2, \
         not the mean 4/3"
    );
}

/// The code with the greatest summed weight, ties to the lowest code:
/// the test's own weighted Mode, computed independently of the fold's.
fn weighted_mode(counts: &[f64]) -> usize {
    let mut best = 0usize;
    let mut best_count = counts.first().copied().unwrap_or(0.0);
    for (code, &count) in counts.iter().enumerate().skip(1) {
        if count > best_count {
            best = code;
            best_count = count;
        }
    }
    best
}

/// The across-homes stage: the fleet's Enum columns fold to the code
/// with the greatest summed weight over the homes' period codes, each
/// home's code the most frequent code of its own steps in the period
/// by the declared rules, ties to the lowest code, nulls ignored. The
/// selection holds equipment Enum columns, and every Enum column's
/// every period folds to that combination on bits; at the mean the
/// cells read non-codes instead.
#[test]
fn fleet_enum_cells_follow_mode() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let weathers = [
        "G0600770_2018.csv",
        "G0600650_2018.csv",
        "G0600790_2018.csv",
    ];
    let weights = [1.0, 2.5, 0.5];
    let configs: Vec<DwellingConfig> = weathers
        .iter()
        .enumerate()
        .map(|(index, weather)| fleet_same_offset_config(index as i64 + 1, weather))
        .collect();

    // The Enum columns the verbosity-3 selection holds and their
    // label counts, from a home's catalogue: the declared kinds the
    // fold must follow.
    let enum_labels: BTreeMap<String, usize> = {
        let dwelling = Dwelling::from_config(configs[0].clone()).expect("the home builds");
        let names = hares_output::resolve_selection(
            &hares_input::Selection::Verbosity(3),
            &dwelling.catalogue(),
        )
        .expect("the tier resolves");
        names
            .iter()
            .filter_map(|name| match dwelling.catalogue().resolve(name) {
                Some(def) => match &def.kind {
                    VariableKind::Enum { labels } => Some((def.name.to_string(), labels.len())),
                    _ => None,
                },
                None => None,
            })
            .collect()
    };
    assert!(
        !enum_labels.is_empty(),
        "the selection holds at least one Enum variable: the equipment modes"
    );

    // Each home's own Timestep Memory run, reduced to period codes by
    // the declared rules: the source of the expected cells.
    let home_codes: Vec<BTreeMap<String, Vec<Option<f64>>>> = configs
        .iter()
        .map(|config| home_period_codes(config, &enum_labels))
        .collect();

    let fleet = Fleet::from_buildings(configs)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(weights.to_vec())
        .expect("the weights are finite and non-negative");
    let report = crate::fold::FleetReport {
        selection: hares_input::Selection::Verbosity(3),
        frequency: hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");
    assert_eq!(result.aggregate.num_rows(), 192, "48 h at 15 minutes");

    for (name, labels) in &enum_labels {
        let cells = table_float_column(&result.aggregate, name);
        let weight_cells = table_float_column(&result.covered_weight, name);
        assert_eq!(cells.len(), 192, "{name}: one cell per period");
        for period in 0..cells.len() {
            let mut counts = vec![0.0; *labels];
            let mut voted = 0.0;
            for (home, codes) in home_codes.iter().enumerate() {
                if let Some(code) = codes[name][period] {
                    counts[code as usize] += weights[home];
                    voted += weights[home];
                }
            }
            let Some(cell) = cells[period] else {
                assert_eq!(
                    voted, 0.0,
                    "{name} period {period}: a null cell has no vote behind it"
                );
                continue;
            };
            let expected = weighted_mode(&counts) as f64;
            assert_eq!(
                cell.to_bits(),
                expected.to_bits(),
                "{name} period {period}: the cell is the weighted Mode of the homes' \
                 period codes, not their mean"
            );
            assert_eq!(
                weight_cells[period]
                    .unwrap_or_else(|| panic!("{name} period {period}"))
                    .to_bits(),
                voted.to_bits(),
                "{name} period {period}: the covered weight is the voting homes' weight"
            );
        }
    }
}

/// The count probe: an actor declaring a count quantity summed over
/// time and publishing a scripted count each step. The first
/// 15-minute period's three 300 s steps report 1, 2 and 3, so the
/// period's declared reduction is 6, the sum, never the mean 2.
struct CountProbeActor {
    steps: u64,
    telemetry: Telemetry,
}

impl CountProbeActor {
    const NAME: &str = "count_probe";
    const COLUMN: &str = "actor:count_probe:count";

    const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::step_count(
        "count",
        "the count probe's per-step count",
    )];

    fn count(steps: u64) -> f64 {
        match steps {
            1 => 1.0,
            2 => 2.0,
            3 => 3.0,
            _ => 0.0,
        }
    }
}

impl Actor for CountProbeActor {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {
        self.steps += 1;
        self.telemetry.set("count", Self::count(self.steps));
    }
}

/// The per-home stage: the home's fleet reducer takes the declared
/// over-time rule, so a quantity declared `Sum` sums over time. The
/// probe's first 15-minute period reports counts 1, 2 and 3 over its
/// three 300 s steps; the reduced period is 6, the declared sum,
/// never the mean 2.
#[test]
fn home_reducer_sums_a_quantity_declared_sum() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut config = fleet_same_offset_config(1, "G0600770_2018.csv");
    // Verbosity(0): the actor registers after construction, so the
    // report cannot name the probe's column; the actor columns ride
    // every verbosity tier, and the run resolves the tier after the
    // actor is in the catalogue.
    config
        .settings
        .sim_config
        .reports
        .push(hares_input::ReportSpec {
            name: "fleet".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::Timestep,
            destination: hares_input::Destination::Callback,
        });
    let mut dwelling = Dwelling::from_config(config.clone()).expect("the home builds");
    dwelling
        .add_actor(Box::new(CountProbeActor {
            steps: 0,
            telemetry: Telemetry::from_fields(CountProbeActor::OUTPUT_VARIABLES),
        }))
        .expect("the probe actor registers");
    let state = Arc::new(Mutex::new(HomeFoldState::new(&HomeFoldAlignment {
        frequency: hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        step_ms: 300_000,
        calendar: PeriodCalendar::home(),
        key_offset_s: 0,
        instant_aligned: false,
    })));
    dwelling
        .attach_callback("fleet", Box::new(ReducerFeed::new(state.clone())))
        .expect("the callback attaches");

    let engine = SimulationEngine::new();
    engine
        .run_dwelling(&mut dwelling, &config.settings.sim_config)
        .expect("the home runs");

    let (table, fields) = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .finish();
    let slot = fields
        .iter()
        .position(|field| field.name() == CountProbeActor::COLUMN)
        .expect("the probe column folds");
    let (_, values) = table.iter().next().expect("periods reduced");
    assert_eq!(
        values[slot],
        Some(6.0),
        "the first period's value is the declared sum 1 + 2 + 3, not the mean 2"
    );
}

/// The across-homes rule a variable's declared kind folds by: energy
/// and power the weighted sum, temperature, ratio and state the
/// weighted mean, a quantity its declared across-homes rule; `None`
/// for an enum, whose across-homes fold is the weighted Mode.
fn declared_across_homes(kind: &VariableKind) -> Option<hares_types::AcrossHomes> {
    match kind {
        VariableKind::Energy | VariableKind::Power => Some(hares_types::AcrossHomes::Sum),
        VariableKind::Temperature | VariableKind::Ratio | VariableKind::State => {
            Some(hares_types::AcrossHomes::Mean)
        }
        VariableKind::Quantity { across_homes } => Some(*across_homes),
        VariableKind::Enum { .. } => None,
    }
}

/// The run both declared-kind fold tests measure: the same-offset
/// golden homes' inputs at 15-minute frequency, the selection naming
/// every verbosity-8 variable the homes declare plus the three
/// weather channels no tier preset carries. The weather channels are
/// where the unit-keyed tables and the declared kinds disagree for
/// these homes: the outdoor pressure (kPa), the outdoor humidity
/// ratio (kg/kg, a ratio) and the wind speed (m/s) are intensive
/// quantities declared to average across homes, which the unit-keyed
/// fallback sums; the tier-8 columns' declared rules (energy and
/// power summing, temperature, ratio, state and the dimensionless
/// quantities meaning, the enums in Mode) agree with the unit-keyed
/// ones, so the run carries the pinned columns beside the moving
/// ones.
fn declared_kinds_selection() -> (Vec<DwellingConfig>, hares_input::Selection) {
    let weathers = [
        "G0600770_2018.csv",
        "G0600650_2018.csv",
        "G0600790_2018.csv",
    ];
    let configs: Vec<DwellingConfig> = weathers
        .iter()
        .enumerate()
        .map(|(index, weather)| fleet_same_offset_config(index as i64 + 1, weather))
        .collect();
    let catalogue = Dwelling::from_config(configs[0].clone())
        .expect("the home builds")
        .catalogue()
        .clone();
    let mut names =
        hares_output::resolve_selection(&hares_input::Selection::Verbosity(8), &catalogue)
            .expect("the tier resolves");
    for channel in [
        "Outdoor Pressure (kPa)",
        "Outdoor Humidity Ratio (kg/kg)",
        "Wind Speed (m/s)",
    ] {
        assert!(
            catalogue.resolve(channel).is_some(),
            "{channel} is a catalogue variable of the home"
        );
        names.push(channel.to_string());
    }
    (configs, hares_input::Selection::Named(names))
}

/// The fleet's cells follow the declared kinds. The test first asserts
/// that the selection holds at least one ratio and one intensive
/// quantity (the outdoor humidity ratio, the wind speed and the
/// outdoor pressure among them). For every aggregate variable that is
/// not an enum and every period, the cell equals the declared
/// combination of the three homes' period values, each computed from
/// that home's own Timestep Memory report by the declared time rule,
/// added in entry order and compared on bits. The enum variables are
/// excluded: their across-homes fold is the weighted Mode, whose own
/// tests carry it.
#[test]
fn fleet_cells_follow_declared_kinds() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let weights = [1.0, 2.5, 0.5];
    let (configs, selection) = declared_kinds_selection();

    // The declared kinds the selection holds, from a home's catalogue:
    // the kinds the fold must follow.
    let catalogue = Dwelling::from_config(configs[0].clone())
        .expect("the home builds")
        .catalogue()
        .clone();
    let names = hares_output::resolve_selection(&selection, &catalogue).expect("the names resolve");
    let mut ratios = 0_usize;
    let mut intensive = 0_usize;
    for name in &names {
        match &catalogue.resolve(name).expect("a catalogue variable").kind {
            VariableKind::Ratio => ratios += 1,
            VariableKind::Quantity {
                across_homes: hares_types::AcrossHomes::Mean,
            } => intensive += 1,
            _ => {}
        }
    }
    assert!(
        ratios >= 1,
        "the selection holds at least one Ratio variable: the outdoor \
         humidity ratio and the runtime fractions"
    );
    assert!(
        intensive >= 1,
        "the selection holds at least one intensive Quantity: the wind \
         speed, the outdoor pressure and the minimum on and off times"
    );

    // Each home's own Timestep Memory run, reduced to period values
    // by the declared rules: the source of the expected cells.
    let home_values: Vec<BTreeMap<String, Vec<Option<f64>>>> = configs
        .iter()
        .map(|config| home_period_values(config, &selection))
        .collect();

    let fleet = Fleet::from_buildings(configs)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(weights.to_vec())
        .expect("the weights are finite and non-negative");
    let report = crate::fold::FleetReport {
        selection,
        frequency: hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");
    assert_eq!(result.aggregate.num_rows(), 192, "48 h at 15 minutes");

    for slot in 1..result.aggregate.num_columns() {
        let name = result.aggregate.schema_ref().field(slot).name().clone();
        let def = catalogue
            .resolve(&name)
            .unwrap_or_else(|| panic!("{name} is a catalogue variable"));
        let Some(across) = declared_across_homes(&def.kind) else {
            continue;
        };
        let cells = table_float_column(&result.aggregate, &name);
        let weight_cells = table_float_column(&result.covered_weight, &name);
        assert_eq!(cells.len(), 192, "{name}: one cell per period");
        for period in 0..cells.len() {
            let mut sum = 0.0;
            let mut weight = 0.0;
            for (home, values) in home_values.iter().enumerate() {
                if let Some(value) = values[&name][period] {
                    sum += value * weights[home];
                    weight += weights[home];
                }
            }
            match cells[period] {
                None => assert_eq!(
                    weight, 0.0,
                    "{name} period {period}: a null cell has no weight behind it"
                ),
                Some(cell) => {
                    let expected = match across {
                        hares_types::AcrossHomes::Sum => sum,
                        hares_types::AcrossHomes::Mean => sum / weight,
                    };
                    assert_eq!(
                        cell.to_bits(),
                        expected.to_bits(),
                        "{name} period {period}: the cell is the declared combination of \
                         the homes' period values"
                    );
                }
            }
            assert_eq!(
                weight_cells[period]
                    .unwrap_or_else(|| panic!("{name} period {period}"))
                    .to_bits(),
                weight.to_bits(),
                "{name} period {period}: the covered weight is the covered homes' weight"
            );
        }
    }
}

/// The ratio and state cells are weighted means: in the same run,
/// every ratio and state cell lies between the smallest and largest
/// of the homes' period values, which a weighted sum of humidity
/// ratios or of binary states is not. A period whose cell no home
/// covers is null.
#[test]
fn fleet_ratio_and_state_are_weighted_means() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let weights = [1.0, 2.5, 0.5];
    let (configs, selection) = declared_kinds_selection();

    let catalogue = Dwelling::from_config(configs[0].clone())
        .expect("the home builds")
        .catalogue()
        .clone();
    let home_values: Vec<BTreeMap<String, Vec<Option<f64>>>> = configs
        .iter()
        .map(|config| home_period_values(config, &selection))
        .collect();

    let fleet = Fleet::from_buildings(configs)
        .expect("the homes carry no reserved report or shared destination")
        .with_sample_weights(weights.to_vec())
        .expect("the weights are finite and non-negative");
    let report = crate::fold::FleetReport {
        selection,
        frequency: hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs");

    let mut checked = 0_usize;
    for slot in 1..result.aggregate.num_columns() {
        let name = result.aggregate.schema_ref().field(slot).name().clone();
        let kind = &catalogue
            .resolve(&name)
            .unwrap_or_else(|| panic!("{name} is a catalogue variable"))
            .kind;
        match kind {
            VariableKind::Ratio | VariableKind::State => {}
            _ => continue,
        }
        let cells = table_float_column(&result.aggregate, &name);
        for period in 0..cells.len() {
            let home_period: Vec<f64> = home_values
                .iter()
                .filter_map(|values| values[&name][period])
                .collect();
            let Some(cell) = cells[period] else {
                assert!(
                    home_period.is_empty(),
                    "{name} period {period}: a covered cell is not null"
                );
                continue;
            };
            let smallest = home_period.iter().copied().fold(f64::INFINITY, f64::min);
            let largest = home_period
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                smallest <= cell && cell <= largest,
                "{name} period {period}: the cell {cell} lies between the homes' period \
                 values [{smallest}, {largest}]"
            );
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "the run holds at least one ratio or state cell to check"
    );
}

/// One home's period values per column: the home run standalone with
/// a Timestep Memory report of the given selection, the batches
/// reduced onto the report frequency by the declared rules (the
/// reporting reducer, fed each column's catalogue declaration), each
/// column's period value its declared reduction, null where no step
/// reported.
fn home_period_values(
    config: &DwellingConfig,
    selection: &hares_input::Selection,
) -> BTreeMap<String, Vec<Option<f64>>> {
    use hares_output::reduce::{PeriodReducer, TimeRule};

    let mut run_config = config.clone();
    run_config
        .settings
        .sim_config
        .reports
        .push(hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: selection.clone(),
            frequency: hares_input::Frequency::Timestep,
            destination: hares_input::Destination::Memory,
        });
    let mut dwelling = Dwelling::from_config(run_config).expect("the home builds");
    let catalogue = dwelling.catalogue().clone();
    let engine = SimulationEngine::new();
    let sim_config = dwelling.sim_config().clone();
    let result = engine
        .run_dwelling(&mut dwelling, &sim_config)
        .expect("the home runs");
    let batches: Vec<RecordBatch> = result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect();
    let schema = batches
        .first()
        .expect("the memory report recorded")
        .schema_ref()
        .clone();
    let rules: Vec<TimeRule> = schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| {
            let def = catalogue
                .resolve(field.name())
                .unwrap_or_else(|| panic!("{} is a catalogue variable", field.name()));
            TimeRule::from_variable(def)
        })
        .collect();
    let mut reducer = PeriodReducer::new(
        hares_input::Frequency::Minutes(NonZeroU32::new(15).expect("15 divides 60")),
        PeriodCalendar::home(),
        rules,
    )
    .expect("the reducer builds");
    let mut rows: Vec<(Vec<f64>, Vec<u32>)> = Vec::new();
    for batch in &batches {
        reducer
            .push_batch(batch, &mut |row| {
                rows.push((row.values.to_vec(), row.valid_steps.to_vec()));
            })
            .expect("the batches reduce");
    }
    reducer.finish(&mut |row| {
        rows.push((row.values.to_vec(), row.valid_steps.to_vec()));
    });

    let mut values: BTreeMap<String, Vec<Option<f64>>> = schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| (field.name().clone(), Vec::new()))
        .collect();
    for (name, slots) in values.iter_mut() {
        let slot = schema
            .fields()
            .iter()
            .position(|field| field.name() == name)
            .expect("the column is in the home's report");
        *slots = rows
            .iter()
            .map(|(row_values, valid)| (valid[slot - 1] > 0).then_some(row_values[slot - 1]))
            .collect();
    }
    values
}

/// One home's period codes per Enum column: the period values of the
/// named columns, each the most frequent code of the home's own steps
/// in the period by the declared rules, ties to the lowest, null
/// where no step reported.
fn home_period_codes(
    config: &DwellingConfig,
    enum_labels: &BTreeMap<String, usize>,
) -> BTreeMap<String, Vec<Option<f64>>> {
    let all = home_period_values(config, &hares_input::Selection::Verbosity(3));
    enum_labels
        .keys()
        .map(|name| {
            let values = all
                .get(name)
                .unwrap_or_else(|| panic!("{name} is in the home's report"))
                .clone();
            (name.clone(), values)
        })
        .collect()
}

/// The frequency and price overrides reach every dwelling: the
/// frequency override composes beside each home's voltage override
/// (never overwritten), and the fleet's price signal lands on every
/// home exactly as the single dwelling's own `set_price_signal`.
#[test]
fn frequency_and_price_overrides_apply_to_every_dwelling() {
    let _step_exclusive = FLEET_STEP_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 2)
            .expect("build the fleet");
    assert!(build_errors.is_empty());

    // The frequency: a per-dwelling override, an all-dwellings
    // override, and the out-of-band rejection.
    fleet
        .set_frequency(1, 59.3)
        .expect("an in-band frequency for dwelling 1");
    assert_eq!(fleet.dwellings[1].grid_frequency_override_hz(), Some(59.3));
    assert_eq!(fleet.dwellings[0].grid_frequency_override_hz(), None);
    fleet
        .set_frequency_all(59.8)
        .expect("an in-band frequency everywhere");
    for (index, dwelling) in fleet.dwellings.iter().enumerate() {
        assert_eq!(
            dwelling.grid_frequency_override_hz(),
            Some(59.8),
            "dwelling {index}: the all-dwellings override reaches every home"
        );
    }
    let err = fleet
        .set_frequency(0, 600.0)
        .expect_err("an out-of-band frequency must be rejected");
    assert!(
        matches!(err, FleetError::InvalidGridFrequency { index: 0, .. }),
        "the rejection is the fleet's typed error: {err}"
    );

    // The price: the fleet-wide signal lands on every home.
    fleet
        .set_price_signal_all(PriceSignal {
            electricity_price: Some(0.42),
            export_price: None,
            ghg_intensity: None,
        })
        .expect("the fleet-wide price signal applies");
    for (index, dwelling) in fleet.dwellings.iter().enumerate() {
        assert_eq!(
            dwelling.price_signal().electricity_price,
            Some(0.42),
            "dwelling {index}: the fleet's price reaches every home"
        );
    }
}
