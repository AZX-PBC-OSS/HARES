//! The parsed-input sharing acceptance tests: parsed inputs (the HPXML
//! documents, the weather files, the schedules, the defaults) are parsed
//! once and shared immutably (Arc) across the dwellings built from them,
//! as paths or as content.

use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::{Array, Float64Array, RecordBatch};
use arrow::datatypes::DataType;
use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingBlueprintBuilder, DwellingConfig, DwellingSettings,
};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs,
    ParsedSchedule, ParsedWeather, ReportSpec, Selection, SimulationConfig, SiteLocationOverride,
    WeatherFormat, WeatherInput,
};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn site_offset() -> FixedOffset {
    FixedOffset::east_opt(-7 * 3600).expect("offset")
}

fn sim_config(start_time: DateTime<FixedOffset>, duration_s: i64, step_s: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration: Duration::seconds(duration_s),
        time_res: Duration::seconds(step_s),
        reports: vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: Destination::Memory,
        }],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The parity fixture's config at the given step: one HPXML, one schedule,
/// one weather file, the repo's defaults tree.
fn cz4a_config_at_step(
    start: DateTime<FixedOffset>,
    duration_s: i64,
    step_s: i64,
) -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(start, duration_s, step_s),
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

/// The parity fixture's config at the 900 s consumer step.
fn cz4a_config(start: DateTime<FixedOffset>, duration_s: i64) -> DwellingConfig {
    cz4a_config_at_step(start, duration_s, 900)
}

fn start_at() -> DateTime<FixedOffset> {
    site_offset()
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("start")
}

fn run_and_collect(dwelling: &mut Dwelling) -> Vec<RecordBatch> {
    dwelling.simulate().expect("the run completes");
    dwelling.flushed_batches().to_vec()
}

/// Every column of every batch compared exactly: float64 columns by their
/// bit patterns (so a sign flip or a payload difference cannot hide), and
/// every other array by Arrow's value and null equality.
fn assert_frames_bitwise_equal(a: &[RecordBatch], b: &[RecordBatch], context: &str) {
    assert_eq!(a.len(), b.len(), "{context}: batch count");
    for (batch_index, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        assert_eq!(
            x.schema(),
            y.schema(),
            "{context}: batch {batch_index} schema"
        );
        assert_eq!(
            x.num_rows(),
            y.num_rows(),
            "{context}: batch {batch_index} rows"
        );
        assert_eq!(
            x.num_columns(),
            y.num_columns(),
            "{context}: batch {batch_index} columns"
        );
        for (col, (cx, cy)) in x.columns().iter().zip(y.columns()).enumerate() {
            assert_eq!(
                cx.data_type(),
                cy.data_type(),
                "{context}: batch {batch_index} column {col} type"
            );
            match cx.data_type() {
                DataType::Float64 => {
                    let xa = cx
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("f64 column");
                    let ya = cy
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("f64 column");
                    for row in 0..x.num_rows() {
                        assert_eq!(
                            xa.is_null(row),
                            ya.is_null(row),
                            "{context}: batch {batch_index} column {col} row {row} null"
                        );
                        if !xa.is_null(row) {
                            assert_eq!(
                                xa.value(row).to_bits(),
                                ya.value(row).to_bits(),
                                "{context}: batch {batch_index} column {col} row {row} bits"
                            );
                        }
                    }
                }
                _ => assert!(cx == cy, "{context}: batch {batch_index} column {col}"),
            }
        }
    }
}

/// Every value of the frame column named `column`, across the batches.
fn frame_column(frames: &[RecordBatch], column: &str) -> Vec<f64> {
    let mut values = Vec::new();
    for batch in frames {
        let index = batch
            .schema()
            .index_of(column)
            .unwrap_or_else(|_| panic!("the frame carries the '{column}' column"));
        let array = batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("the frame power column is float64");
        values.extend(array.iter().flatten());
    }
    values
}

/// Whether some column is a lazy derived column over a materialized source
/// column: it holds no backing vector of its own (`capacity` is `None`) and
/// shares a materialized column's allocation by pointer.
fn schedule_has_lazy_column_over_source(schedule: &hares_input::ScheduleTimeSeries) -> bool {
    schedule.columns.iter().enumerate().any(|(i, column)| {
        column.capacity().is_none()
            && schedule.columns.iter().enumerate().any(|(j, source)| {
                i != j && source.capacity().is_some() && column.shares_storage_with(source)
            })
    })
}

/// Two dwellings built from one `Arc<DwellingBlueprint>` produce
/// bitwise-equal runs: the build clones the blueprint's rng and equipment
/// specs and shares every parsed input.
#[test]
fn blueprint_build_is_repeatable() {
    let blueprint = DwellingBlueprint::from_config(cz4a_config(start_at(), 86_400))
        .expect("the blueprint builds");
    let mut d1 = blueprint.build().expect("the first build");
    let mut d2 = blueprint.build().expect("the second build");
    let f1 = run_and_collect(&mut d1);
    let f2 = run_and_collect(&mut d2);
    assert!(!f1.is_empty(), "the run produced frames");
    assert_frames_bitwise_equal(&f1, &f2, "two builds of one blueprint");
}

/// Both dwellings hold the same parsed-input handles (`Arc::ptr_eq`), so
/// no input was parsed twice.
#[test]
fn builds_share_parsed_inputs() {
    let blueprint = DwellingBlueprint::from_config(cz4a_config(start_at(), 3600))
        .expect("the blueprint builds");
    let d1 = blueprint.build().expect("the first build");
    let d2 = blueprint.build().expect("the second build");

    let i1 = d1.blueprint().inputs();
    let i2 = d2.blueprint().inputs();
    assert!(Arc::ptr_eq(&i1.hpxml, &i2.hpxml), "one HPXML parse");
    assert!(Arc::ptr_eq(&i1.weather, &i2.weather), "one weather parse");
    assert!(
        Arc::ptr_eq(&i1.schedule, &i2.schedule),
        "one schedule parse"
    );
    assert!(Arc::ptr_eq(&i1.defaults, &i2.defaults), "one defaults load");
}

/// Two dwellings built from one blueprint share the schedule table's
/// timestamps and every untouched column by pointer: the per-dwelling
/// build clones the series cheaply and only detaches a column a write
/// touches. The fixture declares no unavailable periods, so the build's
/// assembly leaves every original column shared.
#[test]
fn blueprint_dwellings_share_schedule_columns_and_timestamps() {
    let blueprint = DwellingBlueprint::from_config(cz4a_config(start_at(), 3600))
        .expect("the blueprint builds");
    let d1 = blueprint.build().expect("the first build");
    let d2 = blueprint.build().expect("the second build");
    let shared = blueprint.resampled_schedule();
    let s1 = d1.environment.schedule();
    let s2 = d2.environment.schedule();

    assert!(
        Arc::ptr_eq(&s1.timestamps, &shared.timestamps),
        "a build shares the blueprint's timestamps"
    );
    assert!(
        Arc::ptr_eq(&s1.timestamps, &s2.timestamps),
        "sibling dwellings share the timestamps"
    );
    assert!(
        s1.columns.len() >= shared.columns.len(),
        "the build keeps the blueprint's columns"
    );
    for (col, shared_col) in shared.columns.iter().enumerate() {
        assert!(
            s1.columns[col].shares_storage_with(shared_col),
            "dwelling 1 shares column {col} with the blueprint"
        );
        assert!(
            s1.columns[col].shares_storage_with(&s2.columns[col]),
            "sibling dwellings share column {col}"
        );
    }
}

/// Blueprints from different HPXML documents, built over one shared
/// weather handle and one shared schedule handle, hold the same weather
/// `Arc` and the same resampled-series `Arc`, and each one's run is
/// bitwise the run of a blueprint that parsed its own inputs.
#[test]
fn blueprints_from_different_hpxml_share_weather() {
    let weather_path = project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
    let schedule_path = project_root().join("data/examples/BEopt_example_schedule.csv");
    let defaults_dir = project_root().join("python/hares/defaults");
    let weather = Arc::new(
        ParsedWeather::parse(&WeatherInput::Path(weather_path.clone())).expect("weather parses"),
    );
    let defaults = Arc::new(
        ParsedDefaults::parse(&DefaultsSource::directory(defaults_dir.clone()))
            .expect("defaults load"),
    );
    let schedule = Arc::new(
        ParsedSchedule::parse(
            &InputSource::Path(schedule_path.clone()),
            Some(weather.meta()),
        )
        .expect("schedule parses"),
    );

    let start = start_at();
    let settings_for = |bldg_id: i64| DwellingSettings {
        sim_config: sim_config(start, 6 * 3600, 900),
        overrides: None,
        bldg_id,
        patches: None,
    };

    let mut shared_blueprints = Vec::new();
    for (name, bldg_id) in [("base.xml", 1), ("base-pv.xml", 2)] {
        let hpxml = Arc::new(
            ParsedHpxml::parse(&InputSource::Path(
                project_root()
                    .join("tests/fixtures/hpxml/ochre_samples")
                    .join(name),
            ))
            .expect("hpxml parses"),
        );
        let inputs = ParsedInputs::from_handles(
            hpxml,
            Some(Arc::clone(&schedule)),
            Arc::clone(&weather),
            Arc::clone(&defaults),
            None,
        )
        .expect("the shared inputs assemble");
        let builder = DwellingBlueprintBuilder::new(inputs, settings_for(bldg_id))
            .expect("the builder builds");
        shared_blueprints.push(builder.freeze().expect("the blueprint freezes"));
    }

    // The shared handles: both blueprints hold the caller's weather handle
    // and the same resampled series.
    assert!(
        Arc::ptr_eq(
            &shared_blueprints[0].inputs().weather,
            &shared_blueprints[1].inputs().weather
        ),
        "one weather parse"
    );
    assert!(
        Arc::ptr_eq(
            &shared_blueprints[0]
                .resampled_weather()
                .expect("file weather"),
            &shared_blueprints[1]
                .resampled_weather()
                .expect("file weather")
        ),
        "one resampled series"
    );

    // The runs match the own-inputs parses bitwise.
    for (blueprint, name, bldg_id) in [
        (Arc::clone(&shared_blueprints[0]), "base.xml", 1),
        (Arc::clone(&shared_blueprints[1]), "base-pv.xml", 2),
    ] {
        let own = DwellingBlueprint::from_config(DwellingConfig {
            hpxml: InputSource::Path(
                project_root()
                    .join("tests/fixtures/hpxml/ochre_samples")
                    .join(name),
            ),
            schedule: Some(InputSource::Path(schedule_path.clone())),
            weather: WeatherInput::Path(weather_path.clone()),
            defaults: DefaultsSource::directory(defaults_dir.clone()),
            settings: settings_for(bldg_id),
            zone_manifest: None,
        })
        .expect("the own-inputs blueprint builds");

        let mut d_shared = blueprint.build().expect("the shared build");
        let mut d_own = own.build().expect("the own build");
        let f_shared = run_and_collect(&mut d_shared);
        let f_own = run_and_collect(&mut d_own);
        assert_frames_bitwise_equal(
            &f_shared,
            &f_own,
            &format!("{name}: shared weather vs own parse"),
        );
    }
}

/// At the weather file's own hourly step the blueprint reuses the parsed
/// series' allocation instead of resampling it, records the parse's single
/// read with its resolved format, and builds its derived power columns
/// lazily over the parsed fraction columns.
#[test]
fn hourly_blueprint_reuses_the_parsed_weather_and_shares_derived_columns() {
    let blueprint = DwellingBlueprint::from_config(cz4a_config_at_step(start_at(), 3600, 3600))
        .expect("the blueprint builds");

    let resampled = blueprint.resampled_weather().expect("file weather");
    assert!(
        resampled
            .materialized_series()
            .is_some_and(|series| Arc::ptr_eq(
                &blueprint.inputs().weather.series().expect("file weather"),
                series
            )),
        "a same-step resample reuses the parsed weather series' allocation"
    );

    let records = blueprint
        .input_records()
        .expect("the config's parse read its files");
    assert_eq!(
        records.weather_format,
        WeatherFormat::Epw,
        "the single read records the detected weather format"
    );
    assert!(
        records.schedule.is_some(),
        "the parse records the schedule file it read"
    );

    let dwelling = blueprint.build().expect("the build");
    assert!(
        schedule_has_lazy_column_over_source(dwelling.environment.schedule()),
        "a lazy derived column shares its source fraction column's allocation"
    );
}

/// The assembled sub-hourly event-heavy run: one blueprint builds both
/// dwellings, the first run uninterrupted and the second checkpointed
/// mid-run and resumed in a fresh build. The runs' frames are bitwise equal,
/// the event appliances replay their compact triples, the derived power
/// columns are lazy over the parsed fraction columns, and the run reads the
/// precomputed forcing table.
#[test]
fn subhourly_event_run_resumes_bitwise_from_a_checkpoint() {
    let blueprint = DwellingBlueprint::from_config(cz4a_config_at_step(start_at(), 24 * 3600, 300))
        .expect("the blueprint builds");

    let mut continuous = blueprint.build().expect("the continuous build");
    assert!(
        continuous.environment.forcing_table().is_some(),
        "the assembled run reads a precomputed forcing table"
    );
    assert!(
        schedule_has_lazy_column_over_source(continuous.environment.schedule()),
        "the resolved schedule carries lazy derived columns over its source columns"
    );

    // A mid-run checkpoint: the interrupted build steps to the checkpoint,
    // a fresh build of the same blueprint restores it, and the resumed run
    // continues to the horizon.
    let checkpoint_step = 210usize;
    let mut interrupted = blueprint.build().expect("the interrupted build");
    for _ in 0..checkpoint_step {
        interrupted.step().expect("step before the checkpoint");
    }
    let checkpoint = interrupted.save_checkpoint().expect("the checkpoint saves");
    let mut resumed = blueprint.build().expect("the resumed build");
    resumed
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");

    let continuous_frames = run_and_collect(&mut continuous);
    let resumed_frames = run_and_collect(&mut resumed);
    assert!(!continuous_frames.is_empty(), "the run produced frames");
    assert_frames_bitwise_equal(&continuous_frames, &resumed_frames, "resumed run");

    // The dishwasher's event window replays through the compact triples:
    // the resolver emits no expanded event series, so a nonzero event power
    // in the frame is the compact path's replay.
    let dishwasher_power = frame_column(&continuous_frames, "Dishwasher Electric Power (kW)");
    assert!(
        dishwasher_power.iter().any(|&power| power > 0.0),
        "the event appliance replayed a nonzero event load"
    );
    assert!(
        dishwasher_power[checkpoint_step] > 0.0,
        "the checkpoint restores immediately before a step inside the dishwasher event"
    );
}

/// An `event_power_w_series` override applied through `DwellingConfig.overrides`
/// drives the event appliance replay even when the schedule resolver injects
/// compact event triples for the same equipment.
#[test]
fn event_power_w_series_override_drives_event_appliance_replay() {
    let baseline = DwellingBlueprint::from_config(cz4a_config_at_step(start_at(), 24 * 3600, 300))
        .expect("baseline blueprint");
    let mut baseline_run = baseline.build().expect("baseline build");
    let baseline_power = frame_column(
        &run_and_collect(&mut baseline_run),
        "Dishwasher Electric Power (kW)",
    );
    assert!(
        baseline_power.iter().any(|&power| power > 0.0),
        "the schedule-derived replay powers the dishwasher"
    );

    let mut overridden_config = cz4a_config_at_step(start_at(), 24 * 3600, 300);
    overridden_config.settings.overrides = Some(serde_json::json!({
        "Dishwasher": { "event_power_w_series": vec![5000.0; 288] }
    }));
    let overridden = DwellingBlueprint::from_config(overridden_config)
        .expect("the override is accepted by the schema and merge");
    let mut overridden_run = overridden.build().expect("overridden build");
    let overridden_power = frame_column(
        &run_and_collect(&mut overridden_run),
        "Dishwasher Electric Power (kW)",
    );

    assert!(
        overridden_power.iter().any(|&power| power > 4.0),
        "the event_power_w_series override must drive the dishwasher replay; got max {} kW",
        overridden_power.iter().copied().fold(f64::MIN, f64::max)
    );
}

/// HPXML, weather and schedule given as content, and defaults given as the
/// repository directory with `envelope/Envelope Materials.csv` replaced by
/// edited content, produce a run bitwise equal to a run from paths with
/// that file edited in a copied directory.
#[test]
fn content_source_run_equals_path_source_run() {
    let fixture = project_root().join("tests/fixtures/resstock/2025.1/bldg0176227");
    let weather_path =
        project_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
    let materials_fixture =
        project_root().join("tests/fixtures/golden/consumer_shape_envelope_materials.csv");

    let hpxml_text = std::fs::read_to_string(fixture.join("home.xml")).expect("the home xml reads");
    let schedule_text =
        std::fs::read_to_string(fixture.join("in.schedules.csv")).expect("the schedule reads");
    let weather_text = std::fs::read_to_string(&weather_path).expect("the weather reads");
    let materials_text =
        std::fs::read_to_string(&materials_fixture).expect("the replacement materials read");

    // The path side: a copied defaults tree with the replacement file
    // edited on disk, the frame_golden tool's own recipe.
    let copied = tempfile::tempdir().expect("temp dir");
    copy_tree(&project_root().join("python/hares/defaults"), copied.path());
    std::fs::copy(
        &materials_fixture,
        copied.path().join("envelope/Envelope Materials.csv"),
    )
    .expect("the replacement copies");

    let start = FixedOffset::east_opt(-8 * 3600)
        .expect("offset")
        .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
        .single()
        .expect("start");
    let settings = DwellingSettings::new(sim_config(start, 24 * 3600, 900), None, 176_227, None);

    let mut content_dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Text(hpxml_text.into()),
        schedule: Some(InputSource::Text(schedule_text.into())),
        weather: WeatherInput::Text {
            content: weather_text.into(),
            format: WeatherFormat::ResStockCsv,
        },
        defaults: DefaultsSource {
            base: project_root().join("python/hares/defaults"),
            files: [(
                "envelope/Envelope Materials.csv".to_string(),
                InputSource::Text(materials_text.clone().into()),
            )]
            .into_iter()
            .collect(),
        },
        settings: settings.clone(),
        zone_manifest: None,
    })
    .expect("the content config builds");

    let mut path_dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(fixture.join("home.xml")),
        schedule: Some(InputSource::Path(fixture.join("in.schedules.csv"))),
        weather: WeatherInput::Path(weather_path.clone()),
        defaults: DefaultsSource::directory(copied.path().to_path_buf()),
        settings,
        zone_manifest: None,
    })
    .expect("the path config builds");

    let f_content = run_and_collect(&mut content_dwelling);
    let f_path = run_and_collect(&mut path_dwelling);
    assert!(!f_content.is_empty(), "the content run produced frames");
    assert_frames_bitwise_equal(&f_content, &f_path, "content sources vs path sources");
}

/// Replacing an unknown defaults file is an error naming the known files.
#[test]
fn unknown_defaults_file_is_an_error() {
    let parsed = ParsedDefaults::parse(&DefaultsSource::directory(
        project_root().join("python/hares/defaults"),
    ))
    .expect("the repo defaults load");
    let err = parsed
        .with_file(
            "no-such-directory/no-such-file.csv",
            InputSource::Text("x".into()),
        )
        .expect_err("an unknown relative path is an error");
    let message = err.to_string();
    assert!(
        message.contains("no-such-directory/no-such-file.csv"),
        "the error names the unknown path: {message}"
    );
    assert!(
        message.contains("zip_parameters.toml"),
        "the error names the known files: {message}"
    );
}

/// The fleet's site-offset pre-pass reads content sources from memory: a
/// config whose HPXML and weather are content resolves the same offset the
/// path form resolves.
#[test]
fn site_offset_reads_content_sources() {
    let fixture = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let path_config = cz4a_config(start_at(), 3600);
    let content_config = DwellingConfig {
        hpxml: InputSource::Text(
            std::fs::read_to_string(fixture.join("building.xml"))
                .expect("the home xml reads")
                .into(),
        ),
        schedule: None,
        weather: WeatherInput::Text {
            content: std::fs::read_to_string(
                project_root().join("data/examples/USA_CO_Denver.epw"),
            )
            .expect("the weather reads")
            .into(),
            format: WeatherFormat::Epw,
        },
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: path_config.settings.clone(),
        zone_manifest: None,
    };
    let from_paths =
        hares_core::dwelling::site_offset(&path_config).expect("the path offset resolves");
    let from_content =
        hares_core::dwelling::site_offset(&content_config).expect("the content offset resolves");
    assert_eq!(
        from_paths, from_content,
        "the direct resolver reads content from memory"
    );

    let cache = hares_input::SiteMetaCache::new();
    let cached_path = hares_core::dwelling::site_offset_cached_with_diagnostics(
        &cache,
        &path_config.hpxml,
        &path_config.weather,
        &path_config.settings.sim_config.site_location,
    );
    let cached_content = hares_core::dwelling::site_offset_cached_with_diagnostics(
        &cache,
        &content_config.hpxml,
        &content_config.weather,
        &content_config.settings.sim_config.site_location,
    );
    assert_eq!(
        cached_path.offset.expect("the cached path offset resolves"),
        from_paths
    );
    assert_eq!(
        cached_content
            .offset
            .expect("the cached content offset resolves"),
        from_content
    );
    assert_eq!(
        cached_path.diagnostics, cached_content.diagnostics,
        "path and content sources produce the same typed diagnostics"
    );
}

/// A three-dwelling fleet over one shared ResStock weather handle with three
/// resolved elevations (`0.0 m`, `1609.344 m`, `1609.344 m`): the raw and
/// resampled series are shared across all three, the forcing tables differ
/// across differing elevations and share across equal ones, and each
/// dwelling's run evaluates at its own resolved ISA pressure with no cross
/// contamination.
#[test]
fn multi_elevation_fleet_shares_weather_and_isolates_forcing_tables() {
    let resstock = project_root().join("tests/fixtures/resstock/2025.1");
    let hpxml_path = resstock.join("bldg0176227/home.xml");
    let schedule_path = resstock.join("bldg0176227/in.schedules.csv");
    let weather_path = resstock.join("weather/G0600770_2018.csv");

    let weather =
        Arc::new(ParsedWeather::parse(&WeatherInput::Path(weather_path)).expect("weather parses"));
    let hpxml = Arc::new(ParsedHpxml::parse(&InputSource::Path(hpxml_path)).expect("hpxml parses"));
    let schedule = Arc::new(
        ParsedSchedule::parse(&InputSource::Path(schedule_path), Some(weather.meta()))
            .expect("schedule parses"),
    );
    let defaults = Arc::new(
        ParsedDefaults::parse(&DefaultsSource::directory(
            project_root().join("python/hares/defaults"),
        ))
        .expect("defaults load"),
    );

    let elevations_m = [0.0, 1609.344, 1609.344];
    let mut dwellings = Vec::new();
    for (index, elevation_m) in elevations_m.iter().enumerate() {
        let inputs = ParsedInputs::from_handles(
            Arc::clone(&hpxml),
            Some(Arc::clone(&schedule)),
            Arc::clone(&weather),
            Arc::clone(&defaults),
            None,
        )
        .expect("the shared inputs assemble");
        let mut sim = sim_config(
            DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("start time"),
            86_400,
            900,
        );
        sim.site_location = SiteLocationOverride {
            elevation_m: Some(*elevation_m),
            ..SiteLocationOverride::default()
        };
        let settings = DwellingSettings {
            sim_config: sim,
            overrides: None,
            bldg_id: i64::try_from(index + 1).expect("id"),
            patches: None,
        };
        dwellings.push(
            DwellingBlueprintBuilder::new(inputs, settings)
                .expect("the builder builds")
                .freeze()
                .expect("the blueprint freezes")
                .build()
                .expect("the dwelling builds"),
        );
    }

    // The shared handles: one raw parse and one resampled series across all
    // three dwellings.
    for pair in dwellings.windows(2) {
        assert!(
            Arc::ptr_eq(
                &pair[0].blueprint().inputs().weather,
                &pair[1].blueprint().inputs().weather
            ),
            "one weather parse across the fleet"
        );
        assert!(
            Arc::ptr_eq(
                &pair[0]
                    .blueprint()
                    .resampled_weather()
                    .expect("file weather"),
                &pair[1]
                    .blueprint()
                    .resampled_weather()
                    .expect("file weather")
            ),
            "one resampled series across the fleet"
        );
    }

    // The forcing tables: differing elevations must not share, equal ones
    // must.
    let tables: Vec<_> = dwellings
        .iter()
        .map(|dwelling| {
            dwelling
                .environment
                .forcing_table()
                .expect("the table built")
        })
        .collect();
    assert!(
        !Arc::ptr_eq(tables[0], tables[1]),
        "differing elevations must not share a forcing table"
    );
    assert!(
        Arc::ptr_eq(tables[1], tables[2]),
        "equal elevations must share a forcing table"
    );

    // Zero cross contamination: each dwelling evaluates at its own resolved
    // ISA pressure.
    for (dwelling, elevation_m) in dwellings.iter().zip(elevations_m) {
        assert_eq!(
            dwelling.latest_env().weather.pressure_kpa.to_bits(),
            hares_physics::air_properties::standard_pressure_kpa(elevation_m).to_bits(),
            "the dwelling at {elevation_m} m must evaluate at its own ISA pressure"
        );
    }
}

fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).expect("the source dir reads") {
        let entry = entry.expect("the entry reads");
        let target = dst.join(entry.file_name());
        if entry.file_type().expect("the type reads").is_dir() {
            std::fs::create_dir_all(&target).expect("the dir creates");
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("the file copies");
        }
    }
}
