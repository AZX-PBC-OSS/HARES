use super::*;

/// Write one building in the extracted layout the constructor requires:
/// `root/bldg{bldg_id:07}/home.xml` and `in.schedules.csv`. The home.xml
/// carries the `BuildingSummary/Site` (the site's elevation, latitude,
/// longitude and standard-time UTC offset) the fleet's site-offset
/// resolution reads, as the released ResStock HPXML documents do.
fn write_extracted_building(root: &Path, bldg_id: i64, weather_station_name: &str) {
    let dir = root.join(format!("bldg{bldg_id:07}"));
    fs::create_dir_all(&dir).expect("create building dir");
    write_temp_file(
        &dir.join("home.xml"),
        &format!(
            r#"<?xml version='1.0' encoding='UTF-8'?>
<HPXML xmlns='http://hpxmlonline.com/2023/09' schemaVersion='4.0'>
  <Building>
<BuildingDetails>
  <BuildingSummary>
    <Site>
      <Elevation>30.0</Elevation>
      <Latitude>41.77</Latitude>
      <Longitude>-72.69</Longitude>
      <TimeZone>
        <UTCOffset>-5.0</UTCOffset>
      </TimeZone>
    </Site>
  </BuildingSummary>
  <ClimateandRiskZones>
    <WeatherStation>
      <SystemIdentifier id='WeatherStation'/>
      <Name>{weather_station_name}</Name>
    </WeatherStation>
  </ClimateandRiskZones>
</BuildingDetails>
  </Building>
</HPXML>"#
        ),
    );
    write_temp_file(&dir.join("in.schedules.csv"), "occupants\n1\n");
}

/// The extracted building's own HPXML and schedule: a building whose
/// event loads draw stochastically every idle step from the dwelling's
/// master seed.
fn write_stochastic_building(root: &Path, bldg_id: i64) {
    let dir = root.join(format!("bldg{bldg_id:07}"));
    fs::create_dir_all(&dir).expect("create building dir");
    let source = resstock_fixtures_root()
        .join("2025.1")
        .join(format!("bldg{bldg_id:07}"));
    let hpxml =
        fs::read_to_string(source.join("home.xml")).expect("the fixture building's HPXML reads");
    write_temp_file(&dir.join("home.xml"), &hpxml);
    let schedule = fs::read_to_string(source.join("in.schedules.csv"))
        .expect("the fixture building's schedule reads");
    write_temp_file(&dir.join("in.schedules.csv"), &schedule);
}

#[test]
fn simulate_runs_three_dwellings() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 3))
        .expect("the configs carry no reserved report or shared destination");
    let chunk = std::num::NonZeroUsize::new(2).expect("2");
    let result = fleet
        .simulate(&test_report(), 1, chunk)
        .expect("the homes run");

    assert_eq!(result.homes.len(), 3);
    for home in &result.homes {
        assert_eq!(home.status, HomeStatus::Ok, "the fixture homes are clean");
        assert!(home.weight > 0.0);
    }
    assert_eq!(result.n_succeeded, 3);
    assert_eq!(result.peak_live_home_results, 2);
}

#[test]
fn from_buildings_defaults_to_valid_weight() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = Fleet::from_buildings(build_missing_configs(3))
        .expect("the configs carry no reserved report or shared destination");
    let weights: Vec<f64> = fleet.entries.iter().map(|e| e.sample_weight).collect();
    assert_eq!(weights, vec![1.0, 1.0, 1.0]);
}

#[test]
fn with_sample_weights_accepts_zero_and_positive() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fleet = Fleet::from_buildings(build_missing_configs(3))
        .expect("the configs carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, 0.0, 2.5])
        .expect("finite non-negative weights are accepted");
    let weights: Vec<f64> = fleet.entries.iter().map(|e| e.sample_weight).collect();
    assert_eq!(weights, vec![1.0, 0.0, 2.5]);
}

#[test]
fn with_sample_weights_rejects_nan() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let err = Fleet::from_buildings(build_missing_configs(2))
        .expect("the configs carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, f64::NAN])
        .expect_err("NaN weight must be rejected");
    match err {
        FleetError::InvalidSampleWeight { bldg_id, value } => {
            assert_eq!(bldg_id, 2);
            assert!(value.is_nan());
        }
        other => panic!("expected InvalidSampleWeight, got {other:?}"),
    }
}

#[test]
fn with_sample_weights_rejects_negative() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let err = Fleet::from_buildings(build_missing_configs(2))
        .expect("the configs carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0, -3.0])
        .expect_err("negative weight must be rejected");
    match err {
        FleetError::InvalidSampleWeight { bldg_id, value } => {
            assert_eq!(bldg_id, 2);
            assert_eq!(value, -3.0);
        }
        other => panic!("expected InvalidSampleWeight, got {other:?}"),
    }
}

#[test]
fn with_sample_weights_rejects_infinite() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let err = Fleet::from_buildings(build_missing_configs(1))
        .expect("the configs carry no reserved report or shared destination")
        .with_sample_weights(vec![f64::INFINITY])
        .expect_err("infinite weight must be rejected");
    match err {
        FleetError::InvalidSampleWeight { bldg_id, value } => {
            assert_eq!(bldg_id, 1);
            assert!(value.is_infinite());
        }
        other => panic!("expected InvalidSampleWeight, got {other:?}"),
    }
}

#[test]
fn with_sample_weights_rejects_length_mismatch() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let err = Fleet::from_buildings(build_missing_configs(2))
        .expect("the configs carry no reserved report or shared destination")
        .with_sample_weights(vec![1.0])
        .expect_err("length mismatch must be rejected");
    match err {
        FleetError::SampleWeightLengthMismatch { expected, provided } => {
            assert_eq!(expected, 2);
            assert_eq!(provided, 1);
        }
        other => panic!("expected SampleWeightLengthMismatch, got {other:?}"),
    }
}

#[test]
fn panic_in_callback_is_isolated_to_one_result() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let panic_on = 2usize;
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 3))
        .expect("the configs carry no reserved report or shared destination")
        .with_progress(move |done, _total| {
            if done == panic_on {
                panic!("injected callback panic");
            }
        });

    let chunk = std::num::NonZeroUsize::new(1).expect("1");
    let result = fleet
        .simulate(&test_report(), 3, chunk)
        .expect("the fleet completes");
    assert_eq!(result.homes.len(), 3);

    let panicked = result
        .homes
        .iter()
        .filter(|home| matches!(home.status, HomeStatus::Failed(_)))
        .count();

    let success_count = result.n_succeeded;
    assert_eq!(panicked, 1);
    assert_eq!(success_count, 2);
}

#[test]
fn panic_error_message_includes_file_and_line() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let panic_on = 2usize;
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 3))
        .expect("the configs carry no reserved report or shared destination")
        .with_progress(move |done, _total| {
            if done == panic_on {
                panic!("injected callback panic");
            }
        });

    let chunk = std::num::NonZeroUsize::new(1).expect("1");
    let result = fleet
        .simulate(&test_report(), 3, chunk)
        .expect("the fleet completes");
    assert_eq!(result.homes.len(), 3);

    let panic_msg = result
        .homes
        .iter()
        .find_map(|home| match &home.status {
            HomeStatus::Failed(message) => Some(message.clone()),
            _ => None,
        })
        .expect("one home should carry the panic");

    // Verifies the end-to-end chain: PanicHookGuard (installed in calling thread)
    // -> custom hook fires in Rayon worker -> thread-local PANIC_INFO populated
    // -> catch_unwind captures payload -> panic_payload_to_string enriches with file:line.
    // The panic originates in this test file, so the enriched location names it.
    let location = file!();
    assert!(
        panic_msg.contains(&format!("{location}:")),
        "panic message should contain file:line location enrichment, got: {panic_msg}"
    );
}

/// How long the progress rendezvous waits for a second worker before
/// declaring the run serialized.
const PROGRESS_RENDEZVOUS_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// The bounded rendezvous `thread_count_configuration_and_global_pool_path_work`
/// uses to prove two distinct Rayon workers run the progress callback at
/// once: the first callback to arrive waits for a peer, the second records
/// the overlap and releases both. The wait is bounded so a serialized run
/// (a regression) fails the witness on timeout instead of hanging, and one
/// timeout disarms it so the remaining homes run without waiting. Every
/// callback also records its thread so the single-thread run can assert one.
struct ProgressRendezvous {
    armed: AtomicBool,
    overlapped: AtomicBool,
    inside: Mutex<HashSet<thread::ThreadId>>,
    gate: Condvar,
    seen: Mutex<HashSet<thread::ThreadId>>,
}

impl ProgressRendezvous {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            overlapped: AtomicBool::new(false),
            inside: Mutex::new(HashSet::new()),
            gate: Condvar::new(),
            seen: Mutex::new(HashSet::new()),
        }
    }

    fn arm(&self) {
        self.overlapped.store(false, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    fn seen_threads(&self) -> usize {
        self.seen.lock().expect("lock seen threads").len()
    }

    fn overlapped(&self) -> bool {
        self.overlapped.load(Ordering::SeqCst)
    }

    fn record(&self) {
        let id = thread::current().id();
        self.seen.lock().expect("lock seen threads").insert(id);
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let mut inside = self.inside.lock().expect("lock inside threads");
        inside.insert(id);
        if inside.len() >= 2 {
            self.overlapped.store(true, Ordering::SeqCst);
            self.armed.store(false, Ordering::SeqCst);
            self.gate.notify_all();
            inside.remove(&id);
            return;
        }
        let deadline = Instant::now() + PROGRESS_RENDEZVOUS_TIMEOUT;
        while inside.len() < 2 && self.armed.load(Ordering::SeqCst) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.armed.store(false, Ordering::SeqCst);
                self.gate.notify_all();
                break;
            }
            let (guard, _) = self
                .gate
                .wait_timeout(inside, remaining)
                .expect("lock inside threads");
            inside = guard;
        }
        inside.remove(&id);
        self.gate.notify_all();
    }
}

#[test]
fn thread_count_configuration_and_global_pool_path_work() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    // Keep each unit of work non-trivial so Rayon has time to
    // schedule across workers: the homes run one real hour each. An
    // all-failed fleet is the NoCoveredWeight error, so the thread
    // assertions run over valid homes, whose file destinations
    // overwrite: the test reruns the same fleet into one directory.
    let dir = tempdir().expect("temp dir");
    let mut configs = build_valid_configs(dir.path(), 64);
    for config in &mut configs {
        for spec in &mut config.settings.sim_config.reports {
            if let hares_input::Destination::Csv { overwrite, .. } = &mut spec.destination {
                *overwrite = true;
            }
        }
    }
    let rendezvous = Arc::new(ProgressRendezvous::new());
    let rendezvous_cb = Arc::clone(&rendezvous);
    let fleet = Fleet::from_buildings(configs)
        .expect("the configs carry no reserved report or shared destination")
        .with_progress(move |_done, _total| rendezvous_cb.record());

    let chunk = std::num::NonZeroUsize::new(8).expect("8");
    let report = test_report();

    let sequential = fleet
        .simulate(&report, 1, chunk)
        .expect("the fleet completes");
    assert_eq!(sequential.homes.len(), 64);
    assert_eq!(
        rendezvous.seen_threads(),
        1,
        "n_threads=1 must run every home on one worker thread"
    );

    // The parallel run's exact witness: two workers must be inside the
    // progress callback at once. The rendezvous only completes then, so
    // a serialized run (a regression) times out and the assertion fails
    // rather than the test sleeping and hoping.
    rendezvous.arm();
    let parallel = fleet
        .simulate(&report, 4, chunk)
        .expect("the fleet completes");
    assert_eq!(parallel.homes.len(), 64);
    assert!(
        rendezvous.overlapped(),
        "n_threads=4 must run the progress callback on at least two worker \
         threads at once; the rendezvous timed out, so the run was serialized"
    );

    let global_pool = fleet
        .simulate(&report, 0, chunk)
        .expect("the fleet completes");
    assert_eq!(global_pool.homes.len(), 64);
}

#[test]
fn progress_callback_is_invoked_and_can_lock_shared_state() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let progress_count = Arc::new(AtomicUsize::new(0));
    let progress_count_cb = Arc::clone(&progress_count);
    let lock = Arc::new(Mutex::new(()));
    let lock_cb = Arc::clone(&lock);

    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(build_valid_configs(dir.path(), 8))
        .expect("the configs carry no reserved report or shared destination")
        .with_progress(move |_done, _total| {
            let _guard = lock_cb.lock().expect("lock in callback");
            progress_count_cb.fetch_add(1, Ordering::Relaxed);
        });

    let chunk = std::num::NonZeroUsize::new(2).expect("2");
    let _ = fleet
        .simulate(&test_report(), 2, chunk)
        .expect("the fleet completes");
    assert!(progress_count.load(Ordering::Relaxed) > 0);
}

/// The constructor's report counts the parsed buildings, the built
/// dwellings and the resolved weather files of one build.
#[test]
fn fleet_report_counts_the_resstock_construction() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 19_694);
    let fixtures = resstock_fixtures_root().join("2025.1");

    let fleet = Fleet::from_resstock(
        &pq,
        &fixtures,
        &fixtures.join("weather"),
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("fleet construction");

    let report = fleet
        .build_report()
        .expect("a ResStock build records its report");
    assert_eq!(report.buildings_parsed, 1, "one metadata row");
    assert_eq!(report.dwellings_built, 1, "one built dwelling");
    assert_eq!(
        report.weather_resolved, 1,
        "the building's HPXML station resolves the weather file"
    );
    assert_eq!(report.weather_failed, 0);
}

/// A fleet built from explicit configs parses no metadata and resolves
/// no weather files, so it carries no construction report.
#[test]
fn from_buildings_carries_no_construction_report() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let config = DwellingConfig {
        hpxml: InputSource::Path(PathBuf::from("no.xml")),
        schedule: None,
        weather: WeatherInput::Path(PathBuf::from("no.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            resstock_sim_config(
                Duration::hours(24),
                FixedOffset::east_opt(0)
                    .expect("valid offset")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .single()
                    .expect("valid start"),
                hares_input::WeatherYear::Actual,
                0,
                hares_input::PhysicsProfile::default(),
            ),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    };
    let fleet = Fleet::from_buildings(vec![config])
        .expect("the configs carry no reserved report or shared destination");
    assert!(fleet.build_report().is_none());
    assert_eq!(fleet.bldg_ids(), vec![1], "the identities stay readable");
}

#[test]
fn from_resstock_default_duration() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 1);
    write_extracted_building(tmp.path(), 1, "G0900090");
    // The building's weather resolves against the committed weather
    // directory: the constructor requires every building's weather
    // file to resolve and read.
    let weather = resstock_fixtures_root().join("2025.1/weather");

    let fleet = Fleet::from_resstock(
        &pq,
        tmp.path(),
        &weather,
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("fleet construction");

    assert!(
        !fleet.entries.is_empty(),
        "fleet should have at least one entry"
    );
    for entry in &fleet.entries {
        assert_eq!(
            entry.config.settings.sim_config.duration,
            Duration::hours(24),
            "default duration should be 24 hours"
        );
    }
}

/// The ResStock constructor's `defaults_path` reaches every dwelling it
/// configures, built through the public path: the committed fixture
/// building's own HPXML, schedule and weather, with no swapped-in files.
/// The constructor's defaults argument is required: the dwelling's
/// config records the directory given, and the dwelling builds on it.
#[test]
fn from_resstock_passes_the_defaults_directory_to_each_dwelling() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    // bldg0019694 is a committed fixture building whose weather station
    // (G5300330) has a fixture weather file.
    write_resstock_parquet_v2025(&pq, 19_694);
    let fixtures = resstock_fixtures_root().join("2025.1");
    let defaults = repo_defaults_path();

    let fleet = Fleet::from_resstock(
        &pq,
        &fixtures,
        &fixtures.join("weather"),
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &defaults,
        None,
        None,
    )
    .expect("fleet construction");
    assert_eq!(fleet.entries.len(), 1);

    let with_defaults = fleet.entries[0].config.clone();
    assert_eq!(
        with_defaults.defaults.base, defaults,
        "the constructor passes its defaults directory to every dwelling"
    );
    if let Err(err) = Dwelling::from_config(with_defaults) {
        panic!("a dwelling given the defaults directory must build, got: {err}");
    }
}

#[test]
fn from_resstock_with_custom_duration() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 1);
    write_extracted_building(tmp.path(), 1, "G0900090");
    let weather = resstock_fixtures_root().join("2025.1/weather");

    let fleet = Fleet::from_resstock(
        &pq,
        tmp.path(),
        &weather,
        Some(ResStockVersion::V2025_1),
        None,
        None,
        Some(Duration::days(365)),
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("fleet construction");

    assert!(
        !fleet.entries.is_empty(),
        "fleet should have at least one entry"
    );
    for entry in &fleet.entries {
        assert_eq!(
            entry.config.settings.sim_config.duration,
            Duration::days(365),
            "custom duration should be {d} days",
            d = 365
        );
    }
}

/// A stochastic fleet home's inputs: one building whose event loads
/// draw stochastically every idle step, the fleet's own fixtures for
/// the weather the station name resolves to.
fn stochastic_fleet() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 19_694);
    write_stochastic_building(tmp.path(), 19_694);
    (tmp, pq)
}

/// The caller's seed reaches every home's sim config, and the build
/// report names the seed the fleet runs under: `None` keeps the
/// documented default (0, the value the per-home derivations used
/// before the parameter existed), `Some(seed)` is the caller's.
#[test]
fn from_resstock_seed_reaches_the_configs_and_the_report() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (tmp, pq) = stochastic_fleet();
    let weather = resstock_fixtures_root().join("2025.1/weather");
    let defaults = repo_defaults_path();
    let build = |seed: Option<u64>| {
        Fleet::from_resstock(
            &pq,
            tmp.path(),
            &weather,
            Some(ResStockVersion::V2025_1),
            None,
            None,
            None,
            &defaults,
            seed,
            None,
        )
        .expect("fleet construction")
    };

    let caller = build(Some(9_2026));
    assert_eq!(
        caller
            .home_configs()
            .iter()
            .map(|config| config.settings.sim_config.master_seed)
            .collect::<Vec<_>>(),
        vec![9_2026],
        "the caller's seed is every home's master seed"
    );
    assert_eq!(
        caller
            .build_report()
            .expect("a ResStock build records it")
            .master_seed,
        9_2026,
        "the build report names the seed the fleet runs under"
    );

    let defaulted = build(None);
    assert_eq!(
        defaulted
            .home_configs()
            .iter()
            .map(|config| config.settings.sim_config.master_seed)
            .collect::<Vec<_>>(),
        vec![0],
        "None keeps the documented default master seed"
    );
    assert_eq!(
        defaulted
            .build_report()
            .expect("a ResStock build records it")
            .master_seed,
        0,
        "the build report names the default seed"
    );
}

/// Two fleets built with different caller seeds draw different
/// stochastic series, and the same seed rebuilds the same series:
/// the fleet's stochastic interior answers to the caller. (Before the
/// parameter existed every fleet ran the hardcoded default seed, and
/// no caller could vary a draw.)
#[test]
fn from_resstock_seed_partitions_the_stochastic_draws() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (tmp, pq) = stochastic_fleet();
    let weather = resstock_fixtures_root().join("2025.1/weather");
    let defaults = repo_defaults_path();
    let build = |seed: Option<u64>| {
        Fleet::from_resstock(
            &pq,
            tmp.path(),
            &weather,
            Some(ResStockVersion::V2025_1),
            None,
            None,
            None,
            &defaults,
            seed,
            None,
        )
        .expect("fleet construction")
    };
    let run = |fleet: &Fleet| {
        // This test isolates the master seed's partitioning of the stochastic
        // draws; warm-up is orthogonal here. The unified 60 s cooling control
        // holds the cooling setpoint inside the thermostat deadband, and this
        // fixture's repeated-day warm-up limit-cycles near the turn-off edge,
        // so the seed comparison runs with warm-up disabled on the same
        // seeded configs the ResStock constructor built.
        let configs = fleet
            .home_configs()
            .into_iter()
            .map(|mut config| {
                config.settings.sim_config.warmup = hares_input::Warmup::Disabled;
                config
            })
            .collect();
        let fleet = Fleet::from_buildings(configs).expect("the seeded configs carry unique homes");
        fleet
            .simulate(
                &crate::fold::FleetReport {
                    selection: hares_input::Selection::Verbosity(2),
                    frequency: hares_input::Frequency::Minutes(
                        std::num::NonZeroU32::new(1).expect("1"),
                    ),
                    health_policy: hares_input::HealthPolicy::default(),
                },
                1,
                std::num::NonZeroUsize::new(1).expect("1"),
            )
            .expect("the fleet runs")
    };
    let power = |result: &FleetResult| {
        let slot = result
            .aggregate
            .schema_ref()
            .fields()
            .iter()
            .position(|field| field.name() == "Total Electric Power (kW)")
            .expect("the power column folds at tier 2");
        let column = result
            .aggregate
            .column(slot)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("a Float64 column");
        (0..column.len())
            .map(|row| column.value(row))
            .collect::<Vec<_>>()
    };

    let fleet_seven = build(Some(7));
    let fleet_nine = build(Some(9));
    let fleet_seven_again = build(Some(7));

    let seven = power(&run(&fleet_seven));
    let nine = power(&run(&fleet_nine));
    let seven_repeat = power(&run(&fleet_seven_again));

    assert_eq!(
        seven.len(),
        1440,
        "the default 24 h at the constructor's step"
    );
    assert!(
        seven.iter().any(|value| value != &0.0),
        "the stochastic home draws power in some step, the series is not vacuous"
    );
    assert!(
        seven
            .iter()
            .zip(&seven_repeat)
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "the same seed rebuilds the same series bitwise"
    );
    assert!(
        seven
            .iter()
            .zip(&nine)
            .any(|(a, b)| a.to_bits() != b.to_bits()),
        "two different caller seeds draw different series"
    );
}

/// Two homes whose file destinations resolve to the same path are
/// rejected at construction, both building ids named.
#[test]
fn fleet_homes_with_same_file_destination_are_rejected() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let shared = dir.path().join("shared.parquet");
    let report_for = |bldg_id: i64| DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: None,
        weather: WeatherInput::Path(dir.path().join("weather.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                reports: vec![hares_input::ReportSpec {
                    name: format!("report-{bldg_id}"),
                    selection: hares_input::Selection::Verbosity(0),
                    frequency: hares_input::Frequency::default(),
                    destination: hares_input::Destination::Parquet {
                        path: shared.clone(),
                        overwrite: false,
                    },
                }],
                ..simulation_config(dir.path().join(format!("unused-{bldg_id}.csv")))
            },
            None,
            bldg_id,
            None,
        ),
        zone_manifest: None,
    };
    let err = Fleet::from_buildings(vec![report_for(1), report_for(2)])
        .expect_err("two homes may not write one path");
    assert!(
        matches!(
            err,
            FleetError::DuplicateDestination {
                first: 1,
                second: 2,
                ..
            }
        ),
        "the error names both building ids: {err}"
    );
}

/// A home whose own config carries a report named `fleet` is a
/// construction error naming its building id.
#[test]
fn fleet_home_report_named_fleet_is_rejected() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let mut config = build_valid_configs(dir.path(), 1).remove(0);
    config
        .settings
        .sim_config
        .reports
        .push(hares_input::ReportSpec {
            name: "fleet".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Memory,
        });
    let err = Fleet::from_buildings(vec![config])
        .expect_err("the reserved report name is rejected at construction");
    assert!(
        matches!(err, FleetError::ReservedReportName { bldg_id: 1 }),
        "the error names the building: {err}"
    );
}

/// A home whose own config carries a callback-destination report fails
/// that home at run start, naming the report: the fleet builds its
/// dwellings internally, so nothing can attach the report's callback,
/// and the run refuses a callback report with nothing attached instead
/// of streaming its batches to nowhere. The other homes are unaffected.
#[test]
fn fleet_home_callback_report_fails_that_home_at_run_start() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let mut configs = build_valid_configs(dir.path(), 2);
    configs[1]
        .settings
        .sim_config
        .reports
        .push(hares_input::ReportSpec {
            name: "mine".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Callback,
        });
    let fleet = Fleet::from_buildings(configs)
        .expect("the configs carry no reserved report or shared destination");
    let report = FleetReport {
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::Hourly,
        health_policy: hares_input::HealthPolicy::default(),
    };
    let result = fleet
        .simulate(&report, 1, chunk(64))
        .expect("the fleet runs; the refusal is that home's status");
    assert_eq!(result.homes.len(), 2);
    assert!(
        !matches!(result.homes[0].status, HomeStatus::Failed(_)),
        "the home without the callback report is unaffected: {:?}",
        result.homes[0].status
    );
    match &result.homes[1].status {
        HomeStatus::Failed(reason) => {
            assert!(
                reason.contains("mine") && reason.contains("no callback is attached"),
                "the refusal names the report and the missing attachment: {reason}"
            );
        }
        status => panic!("expected a failed home, got: {status:?}"),
    }
    assert_eq!(result.homes[1].steps, 0, "the home failed at run start");
    assert_eq!(result.n_succeeded, 1, "only the clean home succeeded");
}

/// The many-home construction parses each unique input once at every
/// thread count: three homes sharing one HPXML file, one schedule file,
/// one weather file and one defaults tree produce one parse or load per
/// shared input. The parse counts are the proof instrument
/// (`hares_input::parse_counts`).
#[test]
fn many_home_construction_parses_each_unique_input_once() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for n_threads in [0, 1, 2] {
        let dir = tempdir().expect("temp dir");
        let configs = build_valid_configs(dir.path(), 3);
        let before = hares_input::parse_counts::parse_counts();
        let (fleet, errors) =
            SteppableFleet::from_configs(configs, n_threads).expect("at least one home builds");
        assert!(errors.is_empty(), "no home errors: {errors:?}");
        drop(fleet);
        let after = hares_input::parse_counts::parse_counts();

        assert_eq!(
            after.weather - before.weather,
            1,
            "n_threads={n_threads}: three homes share one weather file: one parse, \
             not one per home"
        );
        assert_eq!(
            after.defaults - before.defaults,
            1,
            "n_threads={n_threads}: three homes share one defaults tree: one load, \
             not one per home"
        );
        assert_eq!(
            after.profiles - before.profiles,
            1,
            "n_threads={n_threads}: three homes share one profile file: one load, \
             not one per home"
        );
        assert_eq!(
            after.hpxml - before.hpxml,
            1,
            "n_threads={n_threads}: the three homes share one HPXML file: one parse, \
             not one per home"
        );
        assert_eq!(
            after.schedule - before.schedule,
            1,
            "n_threads={n_threads}: the three homes share one schedule file: one parse, \
             not one per home"
        );
    }
}

/// The streaming simulate shares the parses the same way: a fleet whose
/// homes share every input parses each unique input once for the whole
/// fleet, not once per home.
#[test]
fn streaming_simulate_parses_each_unique_input_once() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let configs = build_valid_configs(dir.path(), 3);
    let before = hares_input::parse_counts::parse_counts();
    let fleet = Fleet::from_buildings(configs)
        .expect("the configs carry no reserved report or shared destination");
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
        after.weather - before.weather,
        1,
        "three homes share one weather file: one parse, not one per home"
    );
    assert_eq!(
        after.defaults - before.defaults,
        1,
        "three homes share one defaults tree: one load, not one per home"
    );
    assert_eq!(
        after.hpxml - before.hpxml,
        1,
        "the three homes share one HPXML file: one parse, not one per home"
    );
}

/// A fleet built from prepared inputs owns those parses: after the files the
/// handles were parsed from are gone it still builds and steps, bitwise the
/// same as the fleet its configs build.
#[test]
fn steppable_fleet_from_parsed_inputs_reuses_handles_after_source_removal() {
    let (_step_exclusive, _parse_exclusive) = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = build_valid_configs(dir.path(), 2);
    let cache = hares_input::ParsedInputsCache::new();
    let prepared: Vec<PreparedDwelling> = configs
        .iter()
        .map(|config| PreparedDwelling {
            inputs: cache
                .parsed_inputs(
                    &config.hpxml,
                    config.schedule.as_ref(),
                    &config.weather,
                    &config.defaults,
                    Some(
                        config
                            .settings
                            .schedule_generation()
                            .expect("the fixture's timestep is positive"),
                    ),
                )
                .expect("the fixture inputs parse"),
            settings: config.settings.clone(),
        })
        .collect();

    let (mut reference, errors) =
        SteppableFleet::from_configs(configs, 0).expect("the source-built fleet constructs");
    assert!(errors.is_empty(), "every fixture home builds: {errors:?}");

    fs::remove_file(dir.path().join("schedule.csv")).expect("the schedule source is removed");
    fs::remove_file(dir.path().join("weather.epw")).expect("the weather source is removed");
    let (mut fleet, errors) = SteppableFleet::from_parsed_inputs(prepared, 0)
        .expect("the parsed handles build without their sources");

    assert!(errors.is_empty(), "every prepared home builds: {errors:?}");
    let built = fleet.step().expect("the parsed fleet steps");
    let expected = reference.step().expect("the reference fleet steps");
    assert_eq!(built.len(), expected.len());
    for (built, expected) in built.into_iter().zip(expected) {
        let built = built.expect("the prepared home steps");
        let expected = expected.expect("the reference home steps");
        assert_eq!(built.timestamp, expected.timestamp);
        assert_eq!(
            built.net_electric_power_w.to_bits(),
            expected.net_electric_power_w.to_bits(),
            "a prepared home steps exactly like its config's home"
        );
    }
}

/// Sets one config's physics profile.
fn with_profile(
    mut config: DwellingConfig,
    profile: hares_input::PhysicsProfile,
) -> DwellingConfig {
    config.settings.sim_config.physics_profile = profile;
    config
}

/// Parses every config's inputs once and wraps them as prepared homes.
fn prepared_homes(configs: &[DwellingConfig]) -> Vec<PreparedDwelling> {
    let cache = hares_input::ParsedInputsCache::new();
    configs
        .iter()
        .map(|config| PreparedDwelling {
            inputs: cache
                .parsed_inputs(
                    &config.hpxml,
                    config.schedule.as_ref(),
                    &config.weather,
                    &config.defaults,
                    Some(
                        config
                            .settings
                            .schedule_generation()
                            .expect("the fixture's timestep is positive"),
                    ),
                )
                .expect("the fixture inputs parse"),
            settings: config.settings.clone(),
        })
        .collect()
}

/// Asserts the error is `HeterogeneousPhysicsProfiles` matching the expected
/// pair and that its display names both homes and both profiles.
fn assert_heterogeneous_physics_profiles(
    err: FleetError,
    expected: (
        usize,
        i64,
        hares_input::PhysicsProfile,
        usize,
        i64,
        hares_input::PhysicsProfile,
    ),
) {
    let message = err.to_string();
    let (first_index, first_bldg_id, first_profile, second_index, second_bldg_id, second_profile) =
        expected;
    match err {
        FleetError::HeterogeneousPhysicsProfiles {
            first_index: got_first_index,
            first_bldg_id: got_first_bldg_id,
            first_profile: got_first_profile,
            second_index: got_second_index,
            second_bldg_id: got_second_bldg_id,
            second_profile: got_second_profile,
        } => {
            assert_eq!(got_first_index, first_index, "first conflicting index");
            assert_eq!(got_first_bldg_id, first_bldg_id, "first conflicting home");
            assert_eq!(got_first_profile, first_profile, "first profile");
            assert_eq!(got_second_index, second_index, "second conflicting index");
            assert_eq!(
                got_second_bldg_id, second_bldg_id,
                "second conflicting home"
            );
            assert_eq!(got_second_profile, second_profile, "second profile");
        }
        other => panic!("expected HeterogeneousPhysicsProfiles, got {other:?}"),
    }
    for token in [
        format!("index {first_index}"),
        format!("bldg_id {first_bldg_id}"),
        format!("index {second_index}"),
        format!("bldg_id {second_bldg_id}"),
        format!("physics profile '{first_profile}'"),
        format!("physics profile '{second_profile}'"),
    ] {
        assert!(
            message.contains(&token),
            "display names {token:?}: {message}"
        );
    }
}

#[test]
fn fleet_from_buildings_accepts_homogeneous_profiles_and_rejects_mixed() {
    use hares_input::PhysicsProfile;

    let dir = tempdir().expect("temp dir");
    let accurate = Fleet::from_buildings(build_valid_configs(dir.path(), 2))
        .expect("a homogeneous Accurate fleet builds");
    assert_eq!(accurate.len(), 2);
    for config in accurate.home_configs() {
        assert_eq!(
            config.settings.sim_config.physics_profile,
            PhysicsProfile::Accurate
        );
    }

    let fast_dir = tempdir().expect("temp dir");
    let fast = Fleet::from_buildings(
        build_valid_configs(fast_dir.path(), 2)
            .into_iter()
            .map(|config| with_profile(config, PhysicsProfile::Fast))
            .collect(),
    )
    .expect("a homogeneous Fast fleet builds");
    assert_eq!(fast.len(), 2);
    for config in fast.home_configs() {
        assert_eq!(
            config.settings.sim_config.physics_profile,
            PhysicsProfile::Fast
        );
    }

    let mixed_dir = tempdir().expect("temp dir");
    let mut mixed = build_valid_configs(mixed_dir.path(), 2);
    mixed[1].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    let err = Fleet::from_buildings(mixed).expect_err("a mixed-profile fleet is rejected");
    assert_heterogeneous_physics_profiles(
        err,
        (0, 1, PhysicsProfile::Accurate, 1, 2, PhysicsProfile::Fast),
    );
}

#[test]
fn steppable_fleet_from_configs_accepts_homogeneous_profiles_and_rejects_mixed() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let (accurate, errors) = SteppableFleet::from_configs(build_valid_configs(dir.path(), 1), 0)
        .expect("a homogeneous Accurate fleet builds");
    assert!(errors.is_empty());
    assert_eq!(
        accurate.dwellings[0].sim_config().physics_profile,
        PhysicsProfile::Accurate
    );

    let fast_dir = tempdir().expect("temp dir");
    let fast_configs = build_valid_configs(fast_dir.path(), 1)
        .into_iter()
        .map(|config| with_profile(config, PhysicsProfile::Fast))
        .collect();
    let (fast, errors) =
        SteppableFleet::from_configs(fast_configs, 0).expect("a homogeneous Fast fleet builds");
    assert!(errors.is_empty());
    assert_eq!(
        fast.dwellings[0].sim_config().physics_profile,
        PhysicsProfile::Fast
    );

    let mixed_dir = tempdir().expect("temp dir");
    let mut mixed = build_valid_configs(mixed_dir.path(), 2);
    mixed[1].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    for n_threads in [0, 4] {
        let err = SteppableFleet::from_configs(mixed.clone(), n_threads)
            .expect_err("a mixed-profile fleet is rejected");
        assert_heterogeneous_physics_profiles(
            err,
            (0, 1, PhysicsProfile::Accurate, 1, 2, PhysicsProfile::Fast),
        );
    }
}

#[test]
fn steppable_fleet_from_configs_checks_heterogeneity_ahead_of_partial_failures() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let mut valid = build_valid_configs(dir.path(), 2);
    valid[0].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    let mut missing = build_missing_configs(1);
    missing[0].settings.bldg_id = 30;
    missing[0].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    let mut configs = valid;
    configs.extend(missing);

    for n_threads in [0, 4] {
        let err = match SteppableFleet::from_configs(configs.clone(), n_threads) {
            Ok(_) => panic!("attempt should fail"),
            Err(err) => err,
        };
        assert_heterogeneous_physics_profiles(
            err,
            (0, 1, PhysicsProfile::Fast, 1, 2, PhysicsProfile::Accurate),
        );
    }

    // Comparisons use item 0 as the baseline even when that home would fail
    // to build: the profile check happens before any home builds.
    let dir = tempdir().expect("temp dir");
    let mut missing_first = build_missing_configs(1);
    missing_first[0].settings.bldg_id = 30;
    missing_first[0].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    let mut valid = build_valid_configs(dir.path(), 2);
    valid[0].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    let mut configs = missing_first;
    configs.extend(valid);
    let err = SteppableFleet::from_configs(configs, 0)
        .expect_err("the first differing item forms the reported pair");
    assert_heterogeneous_physics_profiles(
        err,
        (0, 30, PhysicsProfile::Fast, 2, 2, PhysicsProfile::Accurate),
    );
}

#[test]
fn steppable_fleet_from_parsed_inputs_accepts_homogeneous_profiles_and_rejects_mixed() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let configs = build_valid_configs(dir.path(), 1);
    let (accurate, errors) = SteppableFleet::from_parsed_inputs(prepared_homes(&configs), 0)
        .expect("a homogeneous Accurate prepared fleet builds");
    assert!(errors.is_empty());
    assert_eq!(
        accurate.dwellings[0].sim_config().physics_profile,
        PhysicsProfile::Accurate
    );

    let fast_dir = tempdir().expect("temp dir");
    let fast_configs: Vec<_> = build_valid_configs(fast_dir.path(), 1)
        .into_iter()
        .map(|config| with_profile(config, PhysicsProfile::Fast))
        .collect();
    let (fast, errors) = SteppableFleet::from_parsed_inputs(prepared_homes(&fast_configs), 0)
        .expect("a homogeneous Fast prepared fleet builds");
    assert!(errors.is_empty());
    assert_eq!(
        fast.dwellings[0].sim_config().physics_profile,
        PhysicsProfile::Fast
    );

    let mixed_dir = tempdir().expect("temp dir");
    let mut mixed = build_valid_configs(mixed_dir.path(), 2);
    mixed[1].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    for n_threads in [0, 4] {
        let err = SteppableFleet::from_parsed_inputs(prepared_homes(&mixed), n_threads)
            .expect_err("a mixed-profile prepared fleet is rejected");
        assert_heterogeneous_physics_profiles(
            err,
            (0, 1, PhysicsProfile::Accurate, 1, 2, PhysicsProfile::Fast),
        );
    }
}

#[test]
fn steppable_fleet_try_from_prepared_homogeneity_beats_preparation_failures() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let mut valid = build_valid_configs(dir.path(), 2);
    // Item 1 parses successfully but would fail blueprint validation. Its
    // prepared settings, not its input settings or eventual build outcome,
    // must supply the first successful profile.
    valid[0].settings.sim_config.grid.voltage_pu = 0.4;
    let mut missing = build_missing_configs(1);
    missing[0].settings.bldg_id = 30;
    missing[0].settings.sim_config.physics_profile = PhysicsProfile::Fast;
    // Item 0 fails preparation; the first two successfully prepared homes are
    // items 1 and 2 with differing profiles.
    let mut items = missing;
    items.extend(valid);

    for n_threads in [0, 4] {
        let cache = hares_input::ParsedInputsCache::new();
        let err = SteppableFleet::try_from_prepared(
            &items,
            n_threads,
            |config| config.settings.bldg_id,
            |config| {
                let inputs = cache.parsed_inputs(
                    &config.hpxml,
                    config.schedule.as_ref(),
                    &config.weather,
                    &config.defaults,
                    Some(config.settings.schedule_generation()?),
                )?;
                let mut settings = config.settings.clone();
                if settings.bldg_id == 1 {
                    settings.sim_config.physics_profile = PhysicsProfile::Fast;
                }
                Ok(PreparedDwelling { inputs, settings })
            },
        )
        .expect_err("a mixed-profile fleet is rejected ahead of preparation and build failures");
        assert_heterogeneous_physics_profiles(
            err,
            (1, 1, PhysicsProfile::Fast, 2, 2, PhysicsProfile::Accurate),
        );
    }
}

#[test]
fn steppable_fleet_try_from_prepared_accepts_homogeneous_profiles_and_keeps_partial_success() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let fast_configs: Vec<_> = build_valid_configs(dir.path(), 2)
        .into_iter()
        .map(|config| with_profile(config, PhysicsProfile::Fast))
        .collect();
    let items: Vec<PreparedDwelling> = prepared_homes(&fast_configs);
    let (fleet, errors) = SteppableFleet::try_from_prepared(
        &items,
        0,
        |home| home.settings.bldg_id,
        |home| {
            Ok(PreparedDwelling {
                inputs: home.inputs.clone(),
                settings: home.settings.clone(),
            })
        },
    )
    .expect("a homogeneous Fast prepared fleet builds");
    assert!(errors.is_empty());
    assert_eq!(fleet.len(), 2);
    for dwelling in &fleet.dwellings {
        assert_eq!(dwelling.sim_config().physics_profile, PhysicsProfile::Fast);
    }

    let mut missing = build_missing_configs(1);
    missing[0].settings.bldg_id = 30;
    missing.extend(fast_configs);
    let cache = hares_input::ParsedInputsCache::new();
    let (partial, errors) = SteppableFleet::try_from_prepared(
        &missing,
        0,
        |config| config.settings.bldg_id,
        |config| {
            let inputs = cache.parsed_inputs(
                &config.hpxml,
                config.schedule.as_ref(),
                &config.weather,
                &config.defaults,
                Some(config.settings.schedule_generation()?),
            )?;
            Ok(PreparedDwelling {
                inputs,
                settings: config.settings.clone(),
            })
        },
    )
    .expect("a homogeneous fleet with one preparation failure keeps partial success");
    assert_eq!(partial.len(), 2);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].bldg_id, 30, "the failing home's identity is kept");
    for dwelling in &partial.dwellings {
        assert_eq!(dwelling.sim_config().physics_profile, PhysicsProfile::Fast);
    }
}
