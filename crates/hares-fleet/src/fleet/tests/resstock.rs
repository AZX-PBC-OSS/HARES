use super::*;

#[test]
fn weather_filename_matches_dataset_conventions() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        weather_filename_for_building("G0800130", ResStockVersion::V2024_1),
        "G0800130.epw"
    );
    assert_eq!(
        weather_filename_for_building("G0800130", ResStockVersion::V2024_2),
        "G0800130.epw"
    );
    assert_eq!(
        weather_filename_for_building("G0800130", ResStockVersion::V2025_1),
        "G0800130_2018.csv"
    );
}

#[test]
fn test_resolve_weather_path_with_fips_2024_epw() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let building = ResStockBuilding {
        bldg_id: 1,
        upgrade: 0,
        sample_weight: 1.0,
        hpxml_path: PathBuf::from("/data/bldg.zip"),
        schedule_path: PathBuf::from("/data/bldg.zip"),
        weather_path: None,
        weather_fips: Some("G0800130".to_string()),
        characteristics: HashMap::new(),
    };
    let weather_dir = PathBuf::from("/data/weather");
    let result =
        resolve_weather_path_for_building(&building, &weather_dir, ResStockVersion::V2024_2);
    assert_eq!(result, Some(PathBuf::from("/data/weather/G0800130.epw")));
}

#[test]
fn test_resolve_weather_path_with_fips_2025_csv() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let building = ResStockBuilding {
        bldg_id: 2,
        upgrade: 0,
        sample_weight: 1.0,
        hpxml_path: PathBuf::from("/data/bldg.zip"),
        schedule_path: PathBuf::from("/data/bldg.zip"),
        weather_path: None,
        weather_fips: Some("G0800130".to_string()),
        characteristics: HashMap::new(),
    };
    let weather_dir = PathBuf::from("/data/weather");
    let result =
        resolve_weather_path_for_building(&building, &weather_dir, ResStockVersion::V2025_1);
    assert_eq!(
        result,
        Some(PathBuf::from("/data/weather/G0800130_2018.csv"))
    );
}

#[test]
fn test_resolve_weather_path_without_fips_returns_none() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let building = ResStockBuilding {
        bldg_id: 1,
        upgrade: 0,
        sample_weight: 1.0,
        hpxml_path: PathBuf::from("/data/bldg.zip"),
        schedule_path: PathBuf::from("/data/bldg.zip"),
        weather_path: None,
        weather_fips: None,
        characteristics: HashMap::new(),
    };
    let result = resolve_weather_path_for_building(
        &building,
        &PathBuf::from("/data/weather"),
        ResStockVersion::V2024_2,
    );
    assert_eq!(result, None);
}

#[test]
fn path_is_readable_weather_file_rejects_zip() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // Even if the path doesn't exist, a .zip extension should be rejected.
    assert!(!path_is_readable_weather_file(Path::new("something.zip")));
}

#[test]
fn resolve_weather_path_matches_fixture_files() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let fixture_root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/resstock");

    // 2024.2 fixtures use {fips}.epw naming
    {
        let weather_dir = fixture_root.join("2024.2/weather");
        assert!(
            weather_dir.is_dir(),
            "fixture weather directory missing: {weather_dir:?}"
        );
        let building = ResStockBuilding {
            bldg_id: 1,
            upgrade: 0,
            sample_weight: 1.0,
            hpxml_path: PathBuf::from(""),
            schedule_path: PathBuf::from(""),
            weather_path: None,
            weather_fips: Some("G0800050".to_string()),
            characteristics: HashMap::new(),
        };
        let resolved =
            resolve_weather_path_for_building(&building, &weather_dir, ResStockVersion::V2024_2)
                .expect("FIPS should produce a path");
        assert_eq!(
            resolved.file_name().unwrap(),
            std::ffi::OsStr::new("G0800050.epw"),
        );
        assert!(
            resolved.exists(),
            "resolved 2024.2 path does not exist: {resolved:?}"
        );
        assert!(
            path_is_readable_weather_file(&resolved),
            "resolved 2024.2 path is not a readable weather file: {resolved:?}"
        );
    }

    // 2025.1 fixtures use {fips}_2018.csv naming
    {
        let weather_dir = fixture_root.join("2025.1/weather");
        assert!(
            weather_dir.is_dir(),
            "fixture weather directory missing: {weather_dir:?}"
        );
        let building = ResStockBuilding {
            bldg_id: 2,
            upgrade: 0,
            sample_weight: 1.0,
            hpxml_path: PathBuf::from(""),
            schedule_path: PathBuf::from(""),
            weather_path: None,
            weather_fips: Some("G0100590".to_string()),
            characteristics: HashMap::new(),
        };
        let resolved =
            resolve_weather_path_for_building(&building, &weather_dir, ResStockVersion::V2025_1)
                .expect("FIPS should produce a path");
        assert_eq!(
            resolved.file_name().unwrap(),
            std::ffi::OsStr::new("G0100590_2018.csv"),
        );
        assert!(
            resolved.exists(),
            "resolved 2025.1 path does not exist: {resolved:?}"
        );
        assert!(
            path_is_readable_weather_file(&resolved),
            "resolved 2025.1 path is not a readable weather file: {resolved:?}"
        );
    }
}

fn build_hpxml_with_zone(zone: &str) -> String {
    format!(
        r#"<?xml version='1.0' encoding='UTF-8'?>
<HPXML xmlns='http://hpxmlonline.com/2023/09' schemaVersion='4.0'>
  <Building>
<BuildingDetails>
  <ClimateandRiskZones>
    <ClimateZoneIECC>
      <Year>2006</Year>
      <ClimateZone>{}</ClimateZone>
    </ClimateZoneIECC>
    <WeatherStation>
      <SystemIdentifier id='WeatherStation'/>
      <Name>USA_CO_Denver</Name>
    </WeatherStation>
  </ClimateandRiskZones>
</BuildingDetails>
  </Building>
</HPXML>"#,
        zone
    )
}

#[test]
fn test_remap_weather_path_zone_validation() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let dir = tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    write_temp_file(&hpxml_path, &build_hpxml_with_zone("5B"));

    let epw_path = dir.path().join("weather.epw");
    write_temp_file(
        &epw_path,
        "LOCATION,USA_CO_Denver.Intl.AP.725650_TMY3,CO,USA,TMY3,725650,39.83,-104.65,-7.0,1609.0",
    );

    let zone = hares_input::parse_iecc_climate_zone(&hpxml_path);
    assert_eq!(
        zone.as_deref(),
        Some("5B"),
        "should extract IECC climate zone from HPXML"
    );

    let state = hares_input::parse_epw_location_state(&epw_path);
    assert_eq!(
        state.as_deref(),
        Some("CO"),
        "should extract state from EPW LOCATION header"
    );

    assert!(
        iecc_state_zones("CO").contains(&5),
        "Colorado IECC zones should include zone 5"
    );

    assert!(
        !iecc_state_zones("CO").contains(&2),
        "Colorado IECC zones should NOT include zone 2"
    );

    // zone=5B + weather=CO -> valid match
    assert_eq!(
        validate_fleet_building_zone(&hpxml_path, &epw_path, 1),
        ZoneMatchStatus::Match {
            building_zone: "5B".to_string(),
            weather_state: "CO".to_string()
        }
    );

    // zone=2A + weather=CO -> mismatch
    write_temp_file(&hpxml_path, &build_hpxml_with_zone("2A"));
    assert_eq!(
        validate_fleet_building_zone(&hpxml_path, &epw_path, 2),
        ZoneMatchStatus::Mismatch {
            building_zone: "2A".to_string(),
            weather_state: "CO".to_string()
        }
    );

    // Missing zone: the weather station's zone is derived (one IECC
    // resolution path for the dwelling and the fleet), so the derived
    // 5B matches CO and the validation proceeds.
    let no_zone_xml = r#"<?xml version='1.0'?>
<HPXML xmlns='http://hpxmlonline.com/2023/09' schemaVersion='4.0'>
  <Building/>
</HPXML>"#;
    write_temp_file(&hpxml_path, no_zone_xml);
    assert_eq!(
        validate_fleet_building_zone(&hpxml_path, &epw_path, 3),
        ZoneMatchStatus::Match {
            building_zone: "5B".to_string(),
            weather_state: "CO".to_string()
        }
    );

    // A station the OS-HPXML table does not carry derives no zone: skipped.
    let no_wmo_epw = dir.path().join("no-wmo.epw");
    write_temp_file(
        &no_wmo_epw,
        "LOCATION,USA_CO_Unknown,XZ,USA,TMY3,,39.83,-104.65,-7.0,1609.0",
    );
    assert_eq!(
        validate_fleet_building_zone(&hpxml_path, &no_wmo_epw, 5),
        ZoneMatchStatus::Skipped
    );

    // Non-EPW extension -> skipped (state parse returns None)
    let csv_path = dir.path().join("weather.csv");
    write_temp_file(&csv_path, "not,an,epw");
    assert_eq!(
        validate_fleet_building_zone(&hpxml_path, &csv_path, 4),
        ZoneMatchStatus::Skipped
    );
}

/// The 2024.2 metadata schema's one-row parquet (the 2024.2 column
/// names: `building_id`, `sample_weight`, `upgrade`), weight 1.0.
fn write_resstock_parquet_v2024_2(path: &Path, bldg_id: i64) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("building_id", DataType::Int64, false),
        Field::new("sample_weight", DataType::Float64, false),
        Field::new("upgrade", DataType::Int64, false),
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

/// The constructor resolves the committed fixture's extracted layout to
/// real files and the building's own HPXML weather station to the weather
/// file: no file swaps.
#[test]
fn resstock_fleet_reads_the_extracted_layout() {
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
    assert_eq!(fleet.entries.len(), 1);

    let config = &fleet.entries[0].config;
    assert_eq!(
        config.hpxml.path(),
        Some(fixtures.join("bldg0019694/home.xml").as_path())
    );
    assert_eq!(
        config.schedule.as_ref().and_then(|source| source.path()),
        Some(fixtures.join("bldg0019694/in.schedules.csv").as_path())
    );
    let weather = config.weather.path().expect("the weather path resolves");
    assert_eq!(
        weather,
        fixtures.join("weather/G5300330_2018.csv").as_path(),
        "the FIPS read from the building's own HPXML must resolve the weather file"
    );
    assert!(weather.exists(), "the resolved weather file must exist");
}

/// The acceptance: a fleet built from the unpacked dataset fixture builds
/// AND runs a dwelling end to end through the public path, the weather
/// resolved (no file swaps).
#[test]
fn resstock_fleet_builds_and_runs_a_dwelling_with_resolved_weather() {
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
    assert_eq!(fleet.entries.len(), 1);

    let chunk = std::num::NonZeroUsize::new(1).expect("1");
    let result = fleet
        .simulate(
            &crate::fold::FleetReport {
                selection: hares_input::Selection::Verbosity(0),
                frequency: hares_input::Frequency::Hourly,
                health_policy: hares_input::HealthPolicy::default(),
            },
            1,
            chunk,
        )
        .expect("the fixture dwelling must run without a simulation error");
    assert_eq!(result.homes.len(), 1);
    // The fleet's sim config writes no output: the run's metrics are
    // None (no report), and no run warning accompanies that.
    match &result.homes[0].status {
        HomeStatus::Ok => {}
        status => panic!("the dwelling must run to completion, got: {status:?}"),
    }
    assert_eq!(
        result.homes[0].steps, 1440,
        "the default 24 h at the constructor's step"
    );
    assert!(
        result.homes[0].metrics.is_none(),
        "without the metrics request the run's result carries none"
    );
}

/// The dataset-as-distributed shape (zip archives where the extracted
/// building directories belong) is a typed error naming the fix.
#[test]
fn resstock_fleet_rejects_the_dataset_zip() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 19_694);
    fs::write(
        tmp.path().join("bldg0019694.zip"),
        "a zip archive, not the unpacked building",
    )
    .expect("write zip stand-in");

    let err = Fleet::from_resstock(
        &pq,
        tmp.path(),
        tmp.path(),
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect_err("a zip archive is not the unpacked layout");
    let message = err.to_string();
    assert!(
        message.contains("19694"),
        "must name the building: {message}"
    );
    assert!(
        message.contains("unpacked buildings directory"),
        "must name the fix: {message}"
    );
}

// -------------------------------------------------------------------
// B-9's acceptance: the ResStock fleet's year and offset are
// declared, not hardcoded.
// -------------------------------------------------------------------

/// The B-9a fixture's inputs: the three WA homes (G5300330) and their
/// AMY 2018 weather files.
fn fleet3_inputs() -> (PathBuf, PathBuf, PathBuf) {
    let fixtures = resstock_fixtures_root().join("2025.1");
    (
        fixtures.join("metadata_fleet3.parquet"),
        fixtures.clone(),
        fixtures.join("weather"),
    )
}

/// A ResStock fleet on an actual-year (AMY) file runs the weather
/// file's own year at the site's offset: every home of the B-9a
/// fixture starts 2018-01-01T00:00:00-08:00 (Washington, G5300330,
/// the HPXML Site's own UTCOffset) with `weather_year = Actual`,
/// never the removed 2019-01-01 UTC+0 assumption.
#[test]
fn resstock_actual_year_fleet_runs_the_weather_year() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (metadata, buildings, weather) = fleet3_inputs();
    let fleet = Fleet::from_resstock(
        &metadata,
        &buildings,
        &weather,
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("the fleet builds");
    assert_eq!(fleet.entries.len(), 3);
    for entry in &fleet.entries {
        let sim = &entry.config.settings.sim_config;
        assert_eq!(
            sim.start_time,
            FixedOffset::east_opt(-8 * 3600)
                .expect("valid offset")
                .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                .single()
                .expect("valid start"),
            "the home starts the weather file's own year at the site's offset"
        );
        assert_eq!(
            sim.weather_year,
            hares_input::WeatherYear::Actual,
            "the AMY release declares the actual-year rule"
        );
    }
}

/// The constructor's physics profile reaches every home's sim config:
/// `None` resolves to the default Accurate profile, and explicit Accurate
/// or Fast selections are preserved verbatim on every built home.
#[test]
fn resstock_fleet_propagates_the_chosen_physics_profile_to_every_home() {
    use hares_input::PhysicsProfile;

    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (requested, expected) in [
        (None, PhysicsProfile::Accurate),
        (Some(PhysicsProfile::Accurate), PhysicsProfile::Accurate),
        (Some(PhysicsProfile::Fast), PhysicsProfile::Fast),
    ] {
        let (metadata, buildings, weather) = fleet3_inputs();
        let fleet = Fleet::from_resstock(
            &metadata,
            &buildings,
            &weather,
            Some(ResStockVersion::V2025_1),
            None,
            None,
            None,
            &repo_defaults_path(),
            None,
            requested,
        )
        .expect("the fleet builds");
        let configs = fleet.home_configs();
        assert_eq!(configs.len(), 3, "every ResStock home is built");
        for config in configs {
            assert_eq!(
                config.settings.sim_config.physics_profile, expected,
                "requested {requested:?} reaches every home's SimulationConfig"
            );
        }
    }
}

/// A typical-year (TMY3) release has no built-in year: without the
/// year argument the construction is an error naming the argument,
/// raised before any file is read (the metadata path here does not
/// exist, so a metadata read would name the file instead).
#[test]
fn resstock_typical_year_needs_a_year() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (_metadata, buildings, _) = fleet3_inputs();
    let err = Fleet::from_resstock(
        &PathBuf::from(MISSING_ROOT).join("metadata.parquet"),
        &buildings,
        &buildings,
        Some(ResStockVersion::V2024_2),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect_err("a typical-year release without a year is an error");
    let message = err.to_string();
    assert!(
        message.contains("typical_year"),
        "the error must name the argument: {message}"
    );
}

/// A typical-year ResStock fleet's run wraps by day of year (B-1c):
/// the constructor declares `Typical` and the caller's year, and a run
/// longer than the file's year reads Jan 1's records again on the
/// wrapped dates. The home runs the constructor's declared start
/// (2023-01-01 00:00 at the site's offset) over 367 days at the hour
/// step, and the last 24 hours - the steps ending 2024-01-01 01:00 to
/// 2024-01-02 00:00 local - read the file's own Jan 1 records.
#[test]
fn resstock_typical_year_fleet_wraps_by_day_of_year() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    // One home at the metadata's weight 1.0, so the aggregate's
    // weighted mean is the home's own values bit for bit.
    write_resstock_parquet_v2024_2(&pq, 19_694);
    let buildings = resstock_fixtures_root().join("2025.1");
    // The weather: a typical-year EPW at the building's own station
    // name (2024.x resolves `{fips}.epw`).
    let weather_dir = tempdir().expect("weather dir");
    let epw = weather_dir.path().join("G5300330.epw");
    fs::copy(repo_root().join("data/examples/USA_CO_Denver.epw"), &epw)
        .expect("the shared typical-year Denver file copies");

    let mut fleet = Fleet::from_resstock(
        &pq,
        &buildings,
        weather_dir.path(),
        Some(ResStockVersion::V2024_2),
        Some(2023),
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("the typical-year fleet builds with its declared year");
    assert_eq!(fleet.entries.len(), 1);
    assert_eq!(
        fleet.entries[0].config.settings.sim_config.start_time,
        FixedOffset::east_opt(-8 * 3600)
            .expect("valid offset")
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .single()
            .expect("valid start"),
        "the declared year at the site's offset"
    );
    // The wrap run at the hour step (the file's own step): 367 days
    // crosses Dec 31 into Jan 1. The LocalClock alignment labels the
    // hourly rows at the home's own local period starts, so the
    // wrapped Jan 1 rows carry their local labels.
    for entry in &mut fleet.entries {
        entry.config.settings.sim_config.time_res = Duration::hours(1);
        entry.config.settings.sim_config.duration = Duration::days(367);
    }
    let fleet = fleet.with_alignment(crate::fold::Alignment::LocalClock);

    let result = fleet
        .simulate(
            &crate::fold::FleetReport {
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::Hourly,
                health_policy: hares_input::HealthPolicy::default(),
            },
            1,
            chunk(2),
        )
        .expect("the wrap run completes");
    let home = &result.homes[0];
    assert!(
        matches!(home.status, HomeStatus::Ok),
        "the wrap run is clean: {:?}",
        home.status
    );

    // The file's own Jan 1 records, parsed from the same EPW copy.
    let series = hares_input::parse_weather(&epw).expect("the typical file parses");
    let jan1: Vec<f64> = series.dry_bulb_c[..24].to_vec();

    let aggregate = &result.aggregate;
    let time_ms = time_labels_of(aggregate);
    let time_text: Vec<String> = time_ms.iter().map(|&ms| label_text(ms)).collect();
    let dry_bulb = aggregate
        .column(
            aggregate
                .schema()
                .fields()
                .iter()
                .position(|field| field.name() == "Outdoor Dry Bulb (C)")
                .expect("the verbosity-2 aggregate carries the outdoor dry bulb"),
        )
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a Float64 outdoor dry bulb column");
    let len = time_ms.len();
    assert_eq!(len, 367 * 24, "the run's hours, the wrap included");
    assert!(
        (0..len).any(|row| time_text[row].starts_with("2023-12-31T00:00:00")),
        "the run reaches the file's Dec 31 on its local labels"
    );
    // The run covers local 2023-01-01 to 2024-01-03; the wrapped Jan 1
    // is the 24 rows before the last 24 (the wrapped Jan 2).
    assert!(
        time_text[len - 24].starts_with("2024-01-02"),
        "the run crosses the wrapped Jan 1: {:?}",
        time_text[len - 24]
    );
    for (k, expected) in jan1.iter().enumerate() {
        let row = len - 48 + k;
        assert!(
            time_text[row].starts_with("2024-01-01"),
            "row {row} is on the wrapped date: {:?}",
            time_text[row]
        );
        assert_eq!(
            dry_bulb.value(row),
            *expected,
            "the wrapped Jan 1 reads the file's Jan 1 record {k}"
        );
    }
}

/// A building whose weather file cannot be resolved is a fleet
/// construction error: one error naming every unresolved building
/// with its county, not a warned empty path.
#[test]
fn unresolved_resstock_weather_is_an_error() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (metadata, buildings, _) = fleet3_inputs();
    let empty_weather = tempdir().expect("tmp");
    let err = Fleet::from_resstock(
        &metadata,
        &buildings,
        empty_weather.path(),
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect_err("unresolved weather is a construction error");
    let message = err.to_string();
    for building in ["bldg0019694", "bldg0162486", "bldg0352714"] {
        assert!(
            message.contains(building),
            "must name {building}: {message}"
        );
    }
    assert_eq!(
        message.matches(" (county G5300330)").count(),
        3,
        "each building is named with its county: {message}"
    );
}
