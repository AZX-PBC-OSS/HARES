// The replay export: a run's resolved configuration, inputs, seeds and
// build identity, exported so a construction from the export alone
// reproduces the run's frames bitwise.
//
// RED: written against the export surface before it exists, so this file
// does not even compile against the parent commit.

use std::path::{Path, PathBuf};

#[path = "../../../tests/support/replay_assertions.rs"]
mod replay_assertions;

use arrow::record_batch::RecordBatch;
use hares_core::replay;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, RunResult, derive_dwelling_rng, rng};
use hares_input::{
    AnnualClimateSummary, DefaultsSource, ExternalWeatherConfig, FieldSource, GridServiceConfig,
    InputSource, SimulationConfig, SiteLocation, WeatherFormat, WeatherInput, WeatherTick,
};
use hares_types::{GridState, HaresError, ReplayBlocker};
use serde_json::json;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The consumer's inputs (`02-measurement.md` M-2 `consumer_shape_900s`)
/// copied into `dir`: the ResStock home.xml, its schedule, the station
/// weather and the replaced envelope materials file. The config the tests
/// run reads the copies, so the originals can be deleted and a replay
/// still has everything it needs inside the export. `warmup` is the run's
/// own (the warm-up on where the horizon fits a warm-up day, off where it
/// does not).
fn consumer_shape_config(dir: &Path, duration_s: i64, warmup: bool) -> DwellingConfig {
    let fixture = repo_root().join("tests/fixtures/resstock/2025.1/bldg0176227");
    let weather = repo_root().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
    let materials = repo_root().join("tests/fixtures/golden/consumer_shape_envelope_materials.csv");
    std::fs::create_dir_all(dir).expect("the input directory creates");
    std::fs::copy(fixture.join("home.xml"), dir.join("home.xml")).expect("the home xml copies");
    std::fs::copy(
        fixture.join("in.schedules.csv"),
        dir.join("in.schedules.csv"),
    )
    .expect("the schedule copies");
    std::fs::copy(&weather, dir.join("G0600770_2018.csv")).expect("the weather copies");
    std::fs::copy(
        &materials,
        dir.join("consumer_shape_envelope_materials.csv"),
    )
    .expect("the materials copy");

    let sim_config = SimulationConfig::from_toml(&format!(
        r#"
start_time = "2018-01-01T00:00:00-08:00"
duration = {duration_s}
time_res = 900
metrics = true
master_seed = 0
{}

[[reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"
"#,
        if warmup {
            String::new()
        } else {
            String::from("warmup = \"disabled\"")
        }
    ))
    .expect("the sim config parses");

    DwellingConfig {
        hpxml: InputSource::Path(dir.join("home.xml")),
        schedule: Some(InputSource::Path(dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(dir.join("G0600770_2018.csv")),
        defaults: DefaultsSource {
            base: repo_root().join("python/hares/defaults"),
            files: [(
                "envelope/Envelope Materials.csv".to_string(),
                InputSource::Path(dir.join("consumer_shape_envelope_materials.csv")),
            )]
            .into_iter()
            .collect(),
        },
        settings: DwellingSettings::new(
            sim_config,
            Some(json!({ "Gas Water Heater": { "ua_w_per_k": 2.0 } })),
            176_227,
            None,
        ),
        zone_manifest: None,
    }
}

fn run(config: DwellingConfig) -> std::sync::Arc<RunResult> {
    Dwelling::from_config(config)
        .expect("the dwelling builds")
        .simulate()
        .expect("the run completes")
}

use replay_assertions::{
    assert_batches_bitwise_equal, assert_metrics_bitwise_equal, assert_runs_bitwise_equal,
    memory_batches,
};

/// Metric equality alone cannot witness a bit-identical replay: signed zero
/// compares equal under `PartialEq` despite carrying different IEEE-754 bits.
#[test]
fn replay_metric_comparison_distinguishes_signed_zero() {
    use hares_output::metrics::{
        EfficiencyMetrics, GridInteractionMetrics, PeakPowerKw, Reliability, RollingPeakKw,
        SimulationCoverage, TotalEnergyKwh,
    };

    let original = Some(hares_core::RunMetrics {
        total_energy_kwh: TotalEnergyKwh {
            net_energy_kwh: 0.0,
            gross_consumption_kwh: 0.0,
            gross_pv_generation_kwh: 0.0,
            per_end_use: std::collections::BTreeMap::new(),
            duration_hours: 0.0,
        },
        peak_power_kw: PeakPowerKw {
            per_end_use: std::collections::BTreeMap::new(),
            rolling: RollingPeakKw {
                peak_15min_kw: 0.0,
                peak_30min_kw: 0.0,
                peak_60min_kw: 0.0,
            },
        },
        comfort_hours: None,
        unmet_load_hours: None,
        renewable_energy_fraction: None,
        grid_interaction_metrics: GridInteractionMetrics {
            peak_import_kw: 0.0,
            peak_export_kw: 0.0,
        },
        envelope_loads_kwh: None,
        efficiency: EfficiencyMetrics::default(),
        rows_with_partial_setpoint_data_fraction: None,
        simulation_duration_hours: 0.0,
        coverage: SimulationCoverage::PartialYear,
        nan_step_count: 0,
        metrics_reliability: Reliability::Reliable,
        gas_energy: None,
        zone_metrics: std::collections::BTreeMap::new(),
        worst_zone_unmet_load_hours: None,
    });
    let replayed = original.clone().map(|mut metrics| {
        metrics.simulation_duration_hours = -0.0;
        metrics
    });

    let comparison = std::panic::catch_unwind(|| {
        assert_metrics_bitwise_equal(&original, &replayed, "signed-zero witness");
    });
    assert!(
        comparison.is_err(),
        "the replay metric comparison must reject different float bits"
    );
}

/// The export's layout: the files a replay reads are all inside the
/// export directory.
fn exported_file(dir: &Path, relative: &str) -> PathBuf {
    dir.join(relative)
}

/// A script-driven run exports: the run's only replay blocker is the
/// external input the script itself applied, and the export's manifest
/// names the driving script (its declared name and the digest over its
/// content), the run's record of what produced it. The red state at the
/// parent was the carrier's absence: no provenance field held the
/// script and the export refused every external-input run, so a
/// grid-event run could neither name its driver nor leave the engine.
#[test]
fn replay_export_carries_the_driving_script() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling.record_script("grid-event-study", [7u8; 32]);
    dwelling.set_price_signal(hares_types::PriceSignal {
        electricity_price: Some(0.42),
        export_price: None,
        ghg_intensity: None,
    });
    dwelling.step().expect("the scripted step");
    let result = dwelling.finish().expect("the run finishes");

    let script = result
        .provenance
        .script
        .as_ref()
        .expect("the run records its driver");
    assert_eq!(script.name, "grid-event-study");

    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("a script-driven run exports: the script is the input a replay re-runs");

    let toml_text =
        std::fs::read_to_string(exported_file(export.path(), "replay.toml")).expect("replay.toml");
    assert!(
        toml_text.contains("script_name = \"grid-event-study\""),
        "the manifest names the script: {toml_text}"
    );
    // The digest's hex: [7u8; 32] is "07" repeated 32 times.
    assert!(
        toml_text.contains(&format!("script_sha256 = \"{}\"", "07".repeat(32))),
        "the manifest carries the digest: {toml_text}"
    );
}

/// A file-backed weather tick is no more present in the manifest than an
/// external-weather tick. A script tag covers the script's own setter inputs,
/// not a caller's one-shot weather override, so the export must refuse rather
/// than silently dropping that override from the replay.
#[test]
fn replay_export_refuses_a_file_backed_weather_tick_even_with_a_script() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling.record_script("grid-event-study", [7u8; 32]);
    let tick = WeatherTick::new(
        dwelling.current_timestamp_unix_s(),
        5.0,
        0.5,
        0.0,
        0.0,
        0.0,
        2.0,
    );
    dwelling
        .step_with_weather(Some(tick))
        .expect("the tick-driven step");
    dwelling.step().expect("the following file-driven step");
    let result = dwelling.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");

    match result.export_replay(export.path()) {
        Err(HaresError::NotReplayable { blockers }) => {
            assert_eq!(blockers, vec![ReplayBlocker::ExternalInput]);
        }
        other => panic!("a file-backed weather tick must refuse export: {other:?}"),
    }
    assert!(
        export
            .path()
            .read_dir()
            .expect("read export dir")
            .next()
            .is_none(),
        "a refused weather-tick export writes no manifest or inputs"
    );
}

/// The export's admission is not a self-contained replay: the manifest
/// names the driving script, and the script's external inputs are not
/// stored, so a load must refuse by name rather than silently replay the
/// configuration without the scenario's events. The red state at the
/// parent loaded the export and built a run whose provenance carried no
/// script, a different scenario with no signal that it was one.
#[test]
fn replay_load_refuses_a_script_driven_export_naming_the_script() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling.record_script("grid-event-study", [7u8; 32]);
    dwelling.set_price_signal(hares_types::PriceSignal {
        electricity_price: Some(0.42),
        export_price: None,
        ghg_intensity: None,
    });
    dwelling.step().expect("the scripted step");
    let result = dwelling.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("the script-driven export");

    match replay::load(export.path(), &repo_root().join("python/hares/defaults")) {
        Err(HaresError::ReplayDriverScript { name, sha256 }) => {
            assert_eq!(name, "grid-event-study", "the refusal names the driver");
            assert_eq!(sha256, "07".repeat(32), "and carries its digest");
        }
        Ok(_) => panic!("a script-driven export must refuse at load, naming the script"),
        Err(other) => panic!("the refusal is the script's: {other:?}"),
    }
}

/// The refusal's narrowness: a recorded script whose run applied no
/// external input left the export's configuration sufficient, so the
/// export replays exactly and loads. The re-run flag tracks the
/// admission, not the mere presence of a script tag.
#[test]
fn a_script_tag_with_no_external_input_still_replays() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling.record_script("inert-study", [3u8; 32]);
    dwelling.step().expect("the step");
    let result = dwelling.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("a script that applied no external input exports");

    replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("and the export replays exactly, so it loads");
}

/// The admission's narrowness: an untagged run's external input still
/// refuses (the tag is the run's own statement of its driver), and a
/// script tag beside any other blocker refuses too, the script backing
/// only the setter inputs it drove.
#[test]
fn replay_export_refuses_an_untagged_or_otherly_blocked_run() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);

    let mut untagged = Dwelling::from_config(config.clone()).expect("the dwelling builds");
    untagged.set_price_signal(hares_types::PriceSignal {
        electricity_price: Some(0.42),
        export_price: None,
        ghg_intensity: None,
    });
    untagged.step().expect("the step");
    let result = untagged.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");
    match result.export_replay(export.path()) {
        Err(HaresError::NotReplayable { blockers }) => {
            assert_eq!(blockers, vec![ReplayBlocker::ExternalInput])
        }
        other => panic!("an untagged external-input run refuses: {other:?}"),
    }

    let mut tagged_and_restored = Dwelling::from_config(config).expect("the dwelling builds");
    tagged_and_restored.record_script("grid-event-study", [7u8; 32]);
    tagged_and_restored.set_price_signal(hares_types::PriceSignal {
        electricity_price: Some(0.42),
        export_price: None,
        ghg_intensity: None,
    });
    tagged_and_restored.step().expect("the step");
    let checkpoint = tagged_and_restored
        .save_checkpoint()
        .expect("the checkpoint saves");
    tagged_and_restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores");
    let result = tagged_and_restored.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");
    match result.export_replay(export.path()) {
        Err(HaresError::NotReplayable { blockers }) => {
            assert_ne!(
                blockers,
                vec![ReplayBlocker::ExternalInput],
                "the restored state is the script's to name, and the script does not"
            )
        }
        other => panic!("a script tag beside another blocker refuses: {other:?}"),
    }
}

/// `replay_export_reproduces_frame_bitwise`: the inputs copied into a
/// temporary directory, run, export, delete that input directory, replay:
/// every report and the metrics equal the original on bits. The replay
/// constructs from the export alone.
#[test]
fn replay_export_reproduces_frame_bitwise() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 48 * 3600, true);
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    drop(inputs);

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    assert_runs_bitwise_equal(&original, &result, "replay vs original");
}

/// `replay_export_writes_dwelling_settings`: `replay.toml` carries
/// `bldg_id` 176227 and `overrides.json` carries the `Gas Water Heater`
/// override; a run with `HpxmlDataPatches { number_of_bedrooms: Some(3.0) }`
/// round-trips its patch.
#[test]
fn replay_export_writes_dwelling_settings() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    config.settings.patches = Some(hares_input::HpxmlDataPatches {
        number_of_bedrooms: Some(3.0),
    });
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let toml_text =
        std::fs::read_to_string(exported_file(export.path(), "replay.toml")).expect("replay.toml");
    assert!(
        toml_text.contains("176227"),
        "replay.toml carries the bldg_id: {toml_text}"
    );
    let overrides_text = std::fs::read_to_string(exported_file(export.path(), "overrides.json"))
        .expect("overrides.json");
    let overrides: serde_json::Value = serde_json::from_str(&overrides_text).expect("the json");
    assert_eq!(
        overrides["Gas Water Heater"]["ua_w_per_k"],
        json!(2.0),
        "overrides.json carries the override"
    );

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    assert_eq!(
        replayed.config.settings.bldg_id, 176_227,
        "the bldg_id round trips"
    );
    assert_eq!(
        replayed.config.settings.patches,
        Some(hares_input::HpxmlDataPatches {
            number_of_bedrooms: Some(3.0)
        }),
        "the patches round trip"
    );
}

/// `replay_manifest_round_trips_the_declared_grid_service`: a run's
/// `[simulation.grid]` service is written to `replay.toml` and read back
/// unchanged, so a replayed dwelling builds on the same declared service.
#[test]
fn replay_manifest_round_trips_the_declared_grid_service() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    config.settings.sim_config.grid = GridServiceConfig {
        frequency_hz: 50.0,
        voltage_pu: 0.96,
        service: Some(hares_input::ElectricalService::iec_three_phase_400v()),
        site_export_limit_w: None,
    };
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    assert_eq!(
        replayed.config.settings.sim_config.grid,
        GridServiceConfig {
            frequency_hz: 50.0,
            voltage_pu: 0.96,
            service: Some(hares_input::ElectricalService::iec_three_phase_400v()),
            site_export_limit_w: None,
        },
        "the declared grid service round-trips through replay.toml"
    );

    let mut replayed_dwelling = replayed.build().expect("the replayed dwelling builds");
    let expected = GridState {
        voltage_pu: 0.96,
        frequency_hz: 50.0,
        nominal_frequency_hz: 50.0,
        island_bus_voltage_pu: None,
        main_energized_fraction: 1.0,
        sub_buses: Vec::new(),
    };
    assert_eq!(
        replayed_dwelling.latest_env().grid,
        expected,
        "the replayed construction publishes the declared service"
    );
    replayed_dwelling
        .step()
        .expect("the replayed dwelling steps");
    assert_eq!(
        replayed_dwelling.latest_env().grid,
        expected,
        "the replayed construction retains the declared service while stepping"
    );
}

/// `replay_overrides_null_round_trips`: an override map holding a JSON
/// `null` value replays equal (TOML cannot encode it, `overrides.json`
/// carries it).
#[test]
fn replay_overrides_null_round_trips() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    config.settings.overrides = Some(json!({
        "Gas Water Heater": { "ua_w_per_k": 2.0, "pilot_power_w": null },
    }));
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    assert_eq!(
        replayed.config.settings.overrides, original.provenance.settings.overrides,
        "the null-valued override entry round trips"
    );
    assert_runs_bitwise_equal(&original, &result, "null-override replay vs original");
}

/// A replay's raw override JSON may not hide a conflicting soil mode behind
/// a duplicate key. The typed envelope contract rejects parity plus a numeric
/// capacity, so the JSON boundary must reject the duplicate before a map's
/// last-value-wins representation can erase it.
#[test]
fn replay_rejects_duplicate_envelope_soil_capacity_mode_keys() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    config.settings.overrides = Some(json!({
        "envelope": { "soil_capacity_mode": "energyplus_parity" },
    }));
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    std::fs::write(
        exported_file(export.path(), "overrides.json"),
        r#"{
  "envelope": {
    "soil_capacity_mode": "energyplus_parity",
    "soil_capacity_mode": "physical_hpxml",
    "soil_volumetric_heat_capacity_j_m3_k": 8000000.0
  }
}"#,
    )
    .expect("the duplicate-key override writes");

    let Err(err) = replay::load(export.path(), &repo_root().join("python/hares/defaults")) else {
        panic!("a duplicate soil capacity mode must fail the replay load");
    };
    let message = err.to_string();
    assert!(
        message.contains("duplicate") && message.contains("soil_capacity_mode"),
        "the rejection names the duplicate field: {message}"
    );
}

/// Recursive duplicate-key rejection reaches an object nested inside an
/// array: the element walk enters the same map visitor as the root and
/// envelope objects.
#[test]
fn replay_rejects_duplicate_keys_inside_array_elements() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    std::fs::write(
        exported_file(export.path(), "overrides.json"),
        r#"{
  "items": [
    { "nested": { "duplicate_field": 1, "duplicate_field": 2 } }
  ]
}"#,
    )
    .expect("the array-nested duplicate-key override writes");

    let Err(err) = replay::load(export.path(), &repo_root().join("python/hares/defaults")) else {
        panic!("a duplicate key inside an array element must fail the replay load");
    };
    let message = err.to_string();
    assert!(
        message.contains("duplicate") && message.contains("duplicate_field"),
        "the rejection names the duplicate key: {message}"
    );
}

/// `replay_natural_ventilation_override_round_trips`: the reserved
/// `natural_ventilation` override, including explicit JSON `null` cutoffs,
/// exports into `overrides.json` and replays bitwise equal.
#[test]
fn replay_natural_ventilation_override_round_trips() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    config.settings.overrides = Some(json!({
        "natural_ventilation": {
            "mode": "automatic_comfort",
            "max_outdoor_humidity_ratio": null,
            "min_outdoor_temp_c": null,
            "max_outdoor_temp_c": null,
        },
    }));
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    assert_eq!(
        replayed.config.settings.overrides, original.provenance.settings.overrides,
        "the natural-ventilation override round trips"
    );
    assert_runs_bitwise_equal(&original, &result, "natural-ventilation replay vs original");
}

/// `replay_of_text_weather_round_trips`: the cz4a EPW passed as
/// `InputSource::Text` with format EPW exports `weather_format = "epw"`,
/// and the replay's frame equals the original on bits.
#[test]
fn replay_of_text_weather_round_trips() {
    let fixture = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let weather_text = std::fs::read_to_string(repo_root().join("data/examples/USA_CO_Denver.epw"))
        .expect("the epw reads");
    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 900
metrics = true
master_seed = 0

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#,
    )
    .expect("the sim config parses");
    let config = DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Text {
            content: weather_text.into(),
            format: WeatherFormat::Epw,
        },
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    };
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    let toml_text =
        std::fs::read_to_string(exported_file(export.path(), "replay.toml")).expect("replay.toml");
    assert!(
        toml_text.contains("weather_format = \"epw\""),
        "the text weather exports in the format it was parsed as: {toml_text}"
    );

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    assert_runs_bitwise_equal(&original, &result, "text-weather replay vs original");
}

/// `replay_round_trips_zip_class_overrides`: a run whose defaults carried a
/// class-level ZIP override exports and replays bitwise. The generated
/// `zip_parameters.toml` replacement is stored in the export, recorded in
/// the run's defaults provenance, and the replayed frames and metrics equal
/// the original's on bits with no replay blocker.
#[test]
fn replay_round_trips_zip_class_overrides() {
    use hares_input::{ParsedDefaults, ZipOverride};
    use std::collections::BTreeMap;

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 4 * 3600, false);

    // Merge the override onto the consumer shape's own defaults source, so
    // its envelope replacement survives alongside the generated ZIP one.
    let parsed = ParsedDefaults::parse(&config.defaults).expect("the consumer defaults load");
    let overrides = BTreeMap::from([(
        "Indoor Lighting".to_string(),
        ZipOverride {
            zp: Some(0.5),
            ip: Some(0.5),
            pp: Some(0.0),
            pf: Some(0.9),
            ..ZipOverride::default()
        },
    )]);
    let overridden = parsed
        .with_zip_overrides(&overrides)
        .expect("the ZIP override applies");
    config.defaults = overridden.record().clone();

    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    assert!(
        exported_file(export.path(), "defaults/zip_parameters.toml").is_file(),
        "the generated ZIP replacement is stored in the export"
    );

    let inputs = original
        .provenance
        .inputs
        .as_ref()
        .expect("the run records its inputs");
    let replaced: Vec<&str> = inputs
        .defaults_replacements
        .iter()
        .map(|(relative, _)| relative.as_str())
        .collect();
    assert!(
        replaced.contains(&"zip_parameters.toml"),
        "the ZIP replacement is recorded in the defaults provenance: {replaced:?}"
    );

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    assert_runs_bitwise_equal(&original, &result, "ZIP override replay vs original");
    assert_eq!(
        original.warnings, result.warnings,
        "ZIP override replay vs original: the warnings round-trip"
    );
    assert_eq!(
        original.warnings_dropped, result.warnings_dropped,
        "ZIP override replay vs original: the dropped-warning count round-trips"
    );
}

/// `replay_with_attached_tariff_reproduces_billing`: the run with
/// `tests/fixtures/urdb/flat_rate.json` attached in `America/Denver`
/// exports `tariff.json`, and the replay's billing summaries equal the
/// original's on bits.
#[test]
fn replay_with_attached_tariff_reproduces_billing() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut original_dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let tariff_json =
        std::fs::read_to_string(repo_root().join("tests/fixtures/urdb/flat_rate.json"))
            .expect("the tariff file reads");
    let tariff = hares_tariff::parse_urdb(&tariff_json).expect("the tariff parses");
    original_dwelling
        .set_tariff(tariff, chrono_tz::Tz::America__Denver)
        .expect("the tariff attaches");
    let original = original_dwelling.simulate().expect("the run completes");

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    assert!(
        exported_file(export.path(), "tariff.json").is_file(),
        "tariff.json is written"
    );

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let mut replay_dwelling = replayed.build().expect("the replay builds");
    let result = replay_dwelling.simulate().expect("the replay runs");

    assert_billing_summaries_bitwise_equal(
        &original_dwelling,
        &replay_dwelling,
        "tariff replay vs original",
    );
    assert_runs_bitwise_equal(&original, &result, "tariff replay vs original");
}

/// The billing summaries of two dwellings, period by period, on bits:
/// the net bill, the energy, fixed and demand charges, and both energies.
fn assert_billing_summaries_bitwise_equal(original: &Dwelling, replayed: &Dwelling, context: &str) {
    let original_summaries = original.billing_summaries();
    let replay_summaries = replayed.billing_summaries();
    assert_eq!(
        original_summaries.len(),
        replay_summaries.len(),
        "{context}: the same period count"
    );
    for (period, (left, right)) in original_summaries.iter().zip(replay_summaries).enumerate() {
        assert_eq!(
            left.net_bill_usd.to_bits(),
            right.net_bill_usd.to_bits(),
            "{context}: period {period}: the net bill on bits"
        );
        assert_eq!(
            left.energy_charge_usd.to_bits(),
            right.energy_charge_usd.to_bits(),
            "{context}: period {period}: the energy charge on bits"
        );
        assert_eq!(
            left.fixed_charge_usd.to_bits(),
            right.fixed_charge_usd.to_bits(),
            "{context}: period {period}: the fixed charge on bits"
        );
        assert_eq!(
            left.demand_charge_usd.to_bits(),
            right.demand_charge_usd.to_bits(),
            "{context}: period {period}: the demand charge on bits"
        );
        assert_eq!(
            left.total_import_kwh.to_bits(),
            right.total_import_kwh.to_bits(),
            "{context}: period {period}: the import energy on bits"
        );
        assert_eq!(
            left.total_export_kwh.to_bits(),
            right.total_export_kwh.to_bits(),
            "{context}: period {period}: the export energy on bits"
        );
    }
}

/// `replay_of_a_mid_run_tariff_attach_reproduces_billing`: a tariff
/// attached after step 0 exports with the step it attached at, and the
/// replay attaches at that recorded step (the steps before it replay
/// tariff-less): the billing summaries equal the original's on bits, the
/// prorated first period included.
#[test]
fn replay_of_a_mid_run_tariff_attach_reproduces_billing() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut original_dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    for _ in 0..4 {
        original_dwelling.step().expect("the step runs");
    }
    let tariff_json =
        std::fs::read_to_string(repo_root().join("tests/fixtures/urdb/flat_rate.json"))
            .expect("the tariff file reads");
    let tariff = hares_tariff::parse_urdb(&tariff_json).expect("the tariff parses");
    original_dwelling
        .set_tariff(tariff, chrono_tz::Tz::America__Denver)
        .expect("the tariff attaches");
    let original = original_dwelling.simulate().expect("the run completes");

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    let toml_text =
        std::fs::read_to_string(exported_file(export.path(), "replay.toml")).expect("replay.toml");
    assert!(
        toml_text.contains("tariff_attach_step"),
        "the manifest carries the attach step: {toml_text}"
    );

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    assert_eq!(
        replayed
            .tariff
            .as_ref()
            .expect("the tariff round trips")
            .attach_step,
        4,
        "the recorded attach step round trips"
    );
    let mut replay_dwelling = replayed.build().expect("the replay builds");
    let result = replay_dwelling.simulate().expect("the replay runs");

    assert_billing_summaries_bitwise_equal(
        &original_dwelling,
        &replay_dwelling,
        "mid-run attach replay vs original",
    );
    assert_runs_bitwise_equal(&original, &result, "mid-run attach replay vs original");
}

/// `replay_of_a_replaced_tariff_is_refused`: a tariff replaced mid-run
/// closes the outgoing period with the outgoing tariff's accruals through
/// the run's own steps, which no export carries: the export returns
/// `NotReplayable` naming the replacement and writes nothing.
#[test]
fn replay_of_a_replaced_tariff_is_refused() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 4 * 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let flat = hares_tariff::parse_urdb(
        &std::fs::read_to_string(repo_root().join("tests/fixtures/urdb/flat_rate.json"))
            .expect("the flat rate reads"),
    )
    .expect("the flat rate parses");
    dwelling
        .set_tariff(flat, chrono_tz::Tz::America__Denver)
        .expect("the first tariff attaches");
    for _ in 0..4 {
        dwelling.step().expect("the step runs");
    }
    let tou = hares_tariff::parse_urdb(
        &std::fs::read_to_string(repo_root().join("tests/fixtures/urdb/pge_e_tou_c.json"))
            .expect("the tou reads"),
    )
    .expect("the tou parses");
    dwelling
        .set_tariff(tou, chrono_tz::Tz::America__Denver)
        .expect("the replacement attaches");
    let result = dwelling.simulate().expect("the run completes");
    reject_returns(&result, &[ReplayBlocker::TariffReplaced]);
}

/// `replay_export_rejects_an_installed_domain_solver`: a custom domain
/// solver is caller code the run steps with, so the install records the
/// caller-actor blocker and the export refuses.
#[test]
fn replay_export_rejects_an_installed_domain_solver() {
    use hares_types::{DomainId, DomainSolver, DomainUpdate, EnvironmentState, PortSlots};

    struct StubSolver {
        id: DomainId,
    }

    impl DomainSolver for StubSolver {
        fn domain_id(&self) -> DomainId {
            self.id
        }
        fn resolve(
            &mut self,
            _ports: &PortSlots,
            _env: &EnvironmentState,
            _dt: std::time::Duration,
            _out: &mut DomainUpdate,
        ) -> Result<(), HaresError> {
            Ok(())
        }
    }

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling
        .install_domain_solver(Box::new(StubSolver { id: DomainId(42) }))
        .expect("the solver installs");
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    reject_returns(&result, &[ReplayBlocker::CallerActor]);
}

/// `replay_export_rejects_a_caller_actor_added_with_equipment`: the
/// caller actors `add_equipment_with_actors` joins with the equipment
/// are caller-registered actors, so the change records the caller-actor
/// blocker beside the equipment-changed one.
#[test]
fn replay_export_rejects_a_caller_actor_added_with_equipment() {
    use hares_core::actor::Actor;
    use hares_equipment::{Equipment, apply_identity_write};
    use hares_types::{
        ControlCapabilities, CoreOutput, EndUse, EnvironmentState, EquipmentDescriptor,
        EquipmentId, ExecutionStage, FuelType, OperatingMode, PortDeclaration, PortSlots,
        Telemetry, TelemetryField,
    };
    use std::borrow::Cow;

    struct ProbeEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl ProbeEquipment {
        fn new(name: &str) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("ProbeEquipment"),
                    zone: None,
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: hares_types::CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(0),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for ProbeEquipment {
        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }
        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }
        fn set_equipment_id(&mut self, id: EquipmentId) -> hares_equipment::Result<()> {
            apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }
        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }
        fn init(
            &mut self,
            _config: &hares_equipment::EquipmentConfig,
            _env: &EnvironmentState,
        ) -> Result<(), HaresError> {
            Ok(())
        }
        fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
            OperatingMode::On
        }
        fn step(
            &mut self,
            _env: &EnvironmentState,
            _dt: std::time::Duration,
            _ports: &mut PortSlots,
        ) -> Result<(), HaresError> {
            Ok(())
        }
        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }
        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }
        fn save_state(&self) -> Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }
        fn load_state(&mut self, _state: &[u8]) -> Result<(), HaresError> {
            Ok(())
        }
        fn apply_signal(&mut self, _signal: &hares_types::ControlSignal) -> Result<(), HaresError> {
            Ok(())
        }
    }

    struct IdleActor {
        actor_name: String,
    }

    impl Actor for IdleActor {
        fn name(&self) -> &str {
            &self.actor_name
        }
        fn decide(
            &mut self,
            _env: &EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }
    }

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling
        .add_equipment_with_actors(
            Box::new(ProbeEquipment::new("Probe Unit")),
            vec![Box::new(IdleActor {
                actor_name: "Probe Actor".to_string(),
            })],
        )
        .expect("the equipment and its actor join");
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    reject_returns(
        &result,
        &[ReplayBlocker::CallerActor, ReplayBlocker::EquipmentChanged],
    );
}

/// `replay_of_a_callback_report_replays_memory_batches_bitwise`: the
/// export rewrites a report's callback destination to `Memory` (the
/// replay retains what the callback delivered), and the replayed run's
/// retained batches are bitwise the batches the original's callback
/// received.
#[test]
fn replay_of_a_callback_report_replays_memory_batches_bitwise() {
    use hares_output::callback::{BatchCallback, BatchContext, CallbackError};
    use std::sync::{Arc, Mutex};

    struct Collecting {
        batches: Arc<Mutex<Vec<RecordBatch>>>,
    }

    impl BatchCallback for Collecting {
        fn on_batch(
            &mut self,
            _ctx: &BatchContext<'_>,
            batch: &RecordBatch,
        ) -> Result<(), CallbackError> {
            self.batches
                .lock()
                .expect("the sink lock")
                .push(batch.clone());
            Ok(())
        }
    }

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut original_dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let delivered = Arc::new(Mutex::new(Vec::new()));
    original_dwelling
        .attach_callback(
            "frame",
            Box::new(Collecting {
                batches: Arc::clone(&delivered),
            }),
        )
        .expect("the callback attaches");
    let original = original_dwelling.simulate().expect("the run completes");
    assert!(
        !delivered.lock().expect("the sink lock").is_empty(),
        "the callback saw batches"
    );

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");
    let delivered_batches = delivered.lock().expect("the sink lock").clone();
    assert_batches_bitwise_equal(
        &delivered_batches,
        &memory_batches(&result),
        "callback replay vs delivered",
    );
    assert_runs_bitwise_equal(&original, &result, "callback replay vs original");
}

/// `replay_of_a_file_report_replays_the_file_byte_identical`: the export
/// rewrites a file destination to its bare name inside the replay
/// directory, and the replayed run's published file is byte-identical to
/// the original's.
#[test]
fn replay_of_a_file_report_replays_the_file_byte_identical() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let outputs = tempfile::tempdir().expect("the outputs directory");
    let mut config = consumer_shape_config(inputs.path(), 3600, false);
    config.settings.sim_config.reports[0].destination = hares_input::Destination::Csv {
        path: outputs.path().join("frame_output.csv"),
        overwrite: false,
    };
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    let replay_report = replayed
        .config
        .settings
        .sim_config
        .reports
        .first()
        .expect("the report round trips");
    assert_eq!(
        replay_report.destination.path().expect("the file path"),
        &export.path().join("frame.csv"),
        "the bare name resolves inside the export directory"
    );
    replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");

    let original_bytes =
        std::fs::read(outputs.path().join("frame_output.csv")).expect("the original's file reads");
    let replayed_bytes =
        std::fs::read(export.path().join("frame.csv")).expect("the replayed file reads");
    assert_eq!(
        original_bytes, replayed_bytes,
        "the replayed file is byte-identical"
    );
}

/// `replay_records_the_exporting_build`: `Replay.recorded_build` equals
/// the exporting run's `BuildInfo` field for field.
#[test]
fn replay_records_the_exporting_build() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");

    let build = &original.provenance.build;
    let recorded = &replayed.recorded_build;
    assert_eq!(build.version, recorded.version, "the version");
    assert_eq!(build.commit, recorded.commit.as_deref(), "the commit");
    assert_eq!(build.dirty, recorded.dirty, "the dirty flag");
    assert_eq!(build.profile, recorded.profile, "the profile");
    assert_eq!(build.features, recorded.features.as_slice(), "the features");
    assert_eq!(build.rustc, recorded.rustc, "the rustc line");
}

/// `replay_export_fails_if_input_file_changed_since_parse`: the same
/// inputs copied into a temporary directory and run 1 h; one byte is
/// appended to the copied HPXML before `export_replay`, which fails
/// naming that file.
#[test]
fn replay_export_fails_if_input_file_changed_since_parse() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let original = run(config);

    let mut hpxml = std::fs::read(inputs.path().join("home.xml")).expect("the copy reads");
    hpxml.push(b' ');
    std::fs::write(inputs.path().join("home.xml"), &hpxml).expect("the byte appends");

    let export = tempfile::tempdir().expect("the export directory");
    let err = original
        .export_replay(export.path())
        .expect_err("the export of a changed input fails");
    let message = err.to_string();
    assert!(
        message.contains("home.xml"),
        "the error names the changed file: {message}"
    );
}

/// `replay_load_fails_on_a_tampered_stored_input`: an intact export
/// loads; one flipped byte in a stored input afterwards fails the load
/// with a typed error naming the stored file's path and both digests
/// (the manifest's record and the file's own), instead of replaying on
/// silently different inputs.
#[test]
fn replay_load_fails_on_a_tampered_stored_input() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the intact export loads");

    let weather = export.path().join("inputs/weather.csv");
    let mut bytes = std::fs::read(&weather).expect("the stored weather reads");
    bytes[0] ^= 0x01;
    std::fs::write(&weather, &bytes).expect("the byte flips");

    let err = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect_err("the load over a tampered input fails");
    assert!(matches!(err, HaresError::Io(_)), "the typed error: {err:?}");
    let message = err.to_string();
    assert!(
        message.contains("weather.csv"),
        "the error names the stored file's path: {message}"
    );
    let manifest: toml::Value = toml::from_str(
        &std::fs::read_to_string(exported_file(export.path(), "replay.toml")).expect("replay.toml"),
    )
    .expect("the manifest parses");
    let recorded = manifest["inputs"]["weather"]["sha256"]
        .as_str()
        .expect("the manifest records the weather digest");
    assert!(
        message.contains(recorded),
        "the error names the manifest's digest: {message}"
    );
    assert!(
        message.contains("digest"),
        "the error names both digests: {message}"
    );
}

/// `replay_load_fails_on_defaults_digest_mismatch`: an export of the same
/// 1 h run loaded with `defaults_base` a temporary copy of the defaults
/// tree with one byte of a file the load reads changed fails naming the
/// digest mismatch. (The replaced file's own log entry carries the
/// replacement's bytes, so the base tree's copy of it is not what the
/// digest composes; the edited file here is one the digest reads.)
#[test]
fn replay_load_fails_on_defaults_digest_mismatch() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let original = run(config);

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");

    let copied = tempfile::tempdir().expect("the copied defaults directory");
    copy_tree(&repo_root().join("python/hares/defaults"), copied.path());
    let profiles = copied.path().join("Default Schedule Parameters.csv");
    let mut bytes = std::fs::read(&profiles).expect("the profiles read");
    bytes[0] = bytes[0].wrapping_add(1);
    std::fs::write(&profiles, &bytes).expect("the byte changes");

    let err = replay::load(export.path(), copied.path())
        .expect_err("the load over a changed defaults tree fails");
    let message = err.to_string();
    assert!(
        message.contains("digest"),
        "the error names the digest mismatch: {message}"
    );
}

/// A dwelling built with a `ZoneManifest` sidecar refuses replay export:
/// the replay format does not carry the sidecar, so exporting would silently
/// rebuild the unpartitioned legacy building.
#[test]
fn replay_export_rejects_a_zone_manifest_dwelling() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let mut config = consumer_shape_config(inputs.path(), 3600, false);
    config.zone_manifest = Some(InputSource::Text(std::sync::Arc::from(
        "schema_version = 1\n",
    )));
    let result = run(config);
    reject_returns(&result, &[ReplayBlocker::ZoneManifest]);
}

/// `replay_export_rejects_mutated_run`, covering every pre-existing
/// `ReplayBlocker` on the same inputs: a blueprint with one
/// `remove_equipment`, a dwelling with one `remove_equipment` after
/// build, one `add_actor_by_name`, one `apply_control`, one caller-driven
/// warm-up, one `load_checkpoint`; each `export_replay` returns
/// `NotReplayable` naming exactly that category and writes nothing into
/// the directory. (The tariff replacement and the caller actors joined
/// with equipment have their own tests above.)
#[test]
fn replay_export_rejects_mutated_run() {
    // BlueprintEdited: the builder's mutator ran before the freeze.
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let blueprint = {
        let mut config = consumer_shape_config(inputs.path(), 3600, false);
        config.settings.overrides = None;
        let mut builder =
            hares_core::DwellingBlueprintBuilder::from_config(config).expect("the builder builds");
        builder
            .remove_equipment("Gas Water Heater")
            .expect("the spec removes");
        builder.freeze().expect("the blueprint freezes")
    };
    let mut blueprint_dwelling = blueprint.build().expect("the dwelling builds");
    blueprint_dwelling.step().expect("the step runs");
    let blueprint_result = blueprint_dwelling.finish().expect("the finish runs");
    reject_returns(&blueprint_result, &[ReplayBlocker::BlueprintEdited]);

    // EquipmentChanged: the dwelling's own equipment changes after build.
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut equipped = Dwelling::from_config(config).expect("the dwelling builds");
    equipped
        .remove_equipment("Gas Water Heater")
        .expect("the equipment removes");
    equipped.step().expect("the step runs");
    let equipped_result = equipped.finish().expect("the finish runs");
    reject_returns(&equipped_result, &[ReplayBlocker::EquipmentChanged]);

    // CallerActor: an actor registered by the caller.
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut acted = Dwelling::from_config(config).expect("the dwelling builds");
    acted
        .add_actor_by_name(
            &hares_core::ActorRegistry::new(),
            hares_core::ActorConfig::new("occupant", "Occupant"),
        )
        .expect("the actor registers");
    acted.step().expect("the step runs");
    let acted_result = acted.finish().expect("the finish runs");
    reject_returns(&acted_result, &[ReplayBlocker::CallerActor]);

    // ExternalInput: a control signal pushed in by the caller.
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut controlled = Dwelling::from_config(config).expect("the dwelling builds");
    controlled.step().expect("the step runs");
    controlled.apply_control(
        "Gas Water Heater",
        hares_types::ControlSignal::LoadFraction { fraction: 0.5 },
    );
    let controlled_result = controlled.finish().expect("the finish runs");
    reject_returns(&controlled_result, &[ReplayBlocker::ExternalInput]);

    // StateRestored: a caller drove warm-up after the build. Its thermal
    // state is not reconstructible from the exported production config,
    // which had warm-up disabled.
    let config = consumer_shape_config(inputs.path(), 2 * 86_400, false);
    let mut warmed = Dwelling::from_config(config).expect("the dwelling builds");
    warmed
        .run_warmup_converged(&hares_input::WarmupConfig::default())
        .expect("the caller-driven warm-up runs");
    let warmed_result = warmed.simulate().expect("the run completes");
    reject_returns(&warmed_result, &[ReplayBlocker::StateRestored]);

    // StateRestored: a checkpoint loaded.
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut saved = Dwelling::from_config(config).expect("the dwelling builds");
    saved.step().expect("the step runs");
    let checkpoint = saved.save_checkpoint().expect("the checkpoint saves");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut restored = Dwelling::from_config(config).expect("the dwelling builds");
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint loads");
    let restored_result = restored.finish().expect("the finish runs");
    reject_returns(&restored_result, &[ReplayBlocker::StateRestored]);
}

/// A no-op electrical-service mutation records no replay blocker, so an
/// otherwise unmodified run still exports; an effective panel upgrade records
/// `EquipmentChanged` and refuses the export.
#[test]
fn replay_records_equipment_changed_only_for_effective_service_mutations() {
    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    assert_eq!(
        dwelling.electrical_service().main_breaker_a,
        Some(200),
        "the ResStock fixture's HPXML panel supplies the initial breaker"
    );
    let service = dwelling.electrical_service();
    dwelling
        .set_electrical_service(service)
        .expect("the identical service is a no-op");
    dwelling
        .upgrade_panel(200, None)
        .expect("the same breaker and no busbar is a no-op");
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("a no-op mutation leaves the run exportable");

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling
        .upgrade_panel(100, None)
        .expect("the effective downgrade applies");
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    reject_returns(&result, &[ReplayBlocker::EquipmentChanged]);
}

/// A no-op HVAC controller update records no replay blocker, so an
/// otherwise unmodified run still exports; an effective update records
/// `EquipmentChanged` once and refuses the export.
#[test]
fn replay_records_equipment_changed_only_for_effective_controller_mutations() {
    use hares_types::HvacControllerUpdate;

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.hvac_controller().is_some())
        .expect("the fixture carries an HVAC unit")
        .descriptor()
        .name
        .clone();
    let deadband = dwelling
        .hvac_controller(&name)
        .expect("lookup succeeds")
        .expect("the unit has a controller")
        .deadband_precision_c();
    assert!(
        !dwelling
            .update_hvac_controller(
                &name,
                HvacControllerUpdate {
                    deadband_precision_c: Some(deadband),
                    ..HvacControllerUpdate::default()
                },
            )
            .expect("the matching band is a valid no-op"),
        "an update already matching the controller reports no change"
    );
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("a no-op controller update leaves the run exportable");

    let inputs = tempfile::tempdir().expect("the inputs directory");
    let config = consumer_shape_config(inputs.path(), 3600, false);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.hvac_controller().is_some())
        .expect("the fixture carries an HVAC unit")
        .descriptor()
        .name
        .clone();
    let smart = HvacControllerUpdate {
        smart_thermostat: Some(true),
        ..HvacControllerUpdate::default()
    };
    assert!(
        dwelling
            .update_hvac_controller(&name, smart)
            .expect("the effective update applies")
    );
    assert!(
        !dwelling
            .update_hvac_controller(&name, smart)
            .expect("repeating the effective update is a no-op")
    );
    assert!(
        dwelling
            .update_hvac_controller(
                &name,
                HvacControllerUpdate {
                    smart_thermostat: Some(false),
                    ..HvacControllerUpdate::default()
                },
            )
            .expect("a second effective update applies")
    );
    dwelling.step().expect("the step runs");
    let result = dwelling.finish().expect("the finish runs");
    reject_returns(&result, &[ReplayBlocker::EquipmentChanged]);
}

/// The shared rejection pin: the export returns `NotReplayable` naming
/// exactly the given categories, and the directory holds nothing.
fn reject_returns(result: &RunResult, expected: &[ReplayBlocker]) {
    let export = tempfile::tempdir().expect("the export directory");
    let err = result
        .export_replay(export.path())
        .expect_err("a mutated run's export fails");
    match &err {
        HaresError::NotReplayable { blockers } => {
            assert_eq!(blockers, expected, "exactly the recorded categories");
        }
        other => panic!("expected NotReplayable, got: {other:?}"),
    }
    let written: Vec<String> = std::fs::read_dir(export.path())
        .expect("the directory reads")
        .map(|entry| {
            entry
                .expect("the entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        written.is_empty(),
        "a rejected export writes nothing: {written:?}"
    );
}

/// `replay_derivation_chain_reproduces_every_stream`: the r43 review's
/// derivation claim verified end to end. The export carries the master
/// seed (in the config) and the building id; the replay rebuilds every
/// random stream from them the construction derives them (the dwelling's
/// own stream 0, the EV driver's streams from it), and the cz5a EV
/// fixture's replayed frames are bitwise the original's: every derived
/// stream drew the same words.
#[test]
fn replay_derivation_chain_reproduces_every_stream() {
    let fixture = repo_root().join("tests/fixtures/parity/cz5a_ev_charging");
    let inputs = tempfile::tempdir().expect("the inputs directory");
    std::fs::create_dir_all(&inputs).expect("the input directory creates");
    std::fs::copy(
        fixture.join("building.xml"),
        inputs.path().join("building.xml"),
    )
    .expect("the hpxml copies");
    std::fs::copy(
        fixture.join("schedule.csv"),
        inputs.path().join("schedule.csv"),
    )
    .expect("the schedule copies");
    std::fs::copy(
        repo_root().join("data/examples/USA_CO_Denver.epw"),
        inputs.path().join("weather.epw"),
    )
    .expect("the weather copies");

    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2023-01-01T00:00:00-07:00"
duration = 86400
time_res = 900
metrics = true
master_seed = 7

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#,
    )
    .expect("the sim config parses");
    let config = DwellingConfig {
        hpxml: InputSource::Path(inputs.path().join("building.xml")),
        schedule: Some(InputSource::Path(inputs.path().join("schedule.csv"))),
        weather: WeatherInput::Path(inputs.path().join("weather.epw")),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 7, None),
        zone_manifest: None,
    };
    let mut original_dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let original_seed = original_dwelling.rng.get_seed();
    let original_stream = original_dwelling.rng.get_stream();
    let original_words = original_dwelling.rng.get_word_pos();
    let original = original_dwelling.simulate().expect("the run completes");

    let export = tempfile::tempdir().expect("the export directory");
    original
        .export_replay(export.path())
        .expect("the export writes");
    drop(inputs);

    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the export loads");
    // The export alone carries the seed derivation's inputs: the master
    // seed and the building id derive the dwelling's stream the
    // construction does, and the replayed dwelling holds it.
    let master = replayed.config.settings.sim_config.master_seed;
    let bldg_id = replayed.config.settings.bldg_id;
    let derived = derive_dwelling_rng(master, bldg_id);
    assert_eq!(
        original_seed,
        derived.get_seed(),
        "the original dwelling's stream is the (master, bldg_id) derivation"
    );
    assert_eq!(
        original_stream,
        derived.get_stream(),
        "the dwelling's own stream is stream 0"
    );

    let mut replay_dwelling = replayed.build().expect("the replay builds");
    assert_eq!(
        replay_dwelling.rng.get_seed(),
        derived.get_seed(),
        "the replayed dwelling's stream derives from the export's seed alone"
    );
    assert_eq!(
        replay_dwelling.rng.get_word_pos(),
        original_words,
        "the replayed dwelling drew the same words through its build"
    );
    let result = replay_dwelling.simulate().expect("the replay runs");
    assert_runs_bitwise_equal(&original, &result, "ev replay vs original");
}

/// Every defaults file under `dir`, copied recursively (the tree is 138
/// MB; the copy is what the fleet tests' shared-tree pins do).
fn copy_tree(source: &Path, target: &Path) {
    for entry in std::fs::read_dir(source).expect("the source reads") {
        let entry = entry.expect("the entry reads");
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            std::fs::create_dir_all(&destination).expect("the directory creates");
            copy_tree(&path, &destination);
        } else {
            std::fs::copy(&path, &destination).expect("the file copies");
        }
    }
}

#[cfg(test)]
mod construction_pins {
    use super::*;

    /// The rng module's stream constants the derivation notes name: the
    /// dwelling's own stream 0, the EV drivers' streams from 1.
    #[test]
    fn the_derivation_constants_are_the_notes_ones() {
        assert_eq!(rng::RNG_STREAM_DWELLING, 0);
        assert_eq!(rng::RNG_STREAM_EV_DRIVER_BASE, 1);
    }
}

/// A recorded script drives a run's external inputs, but file-free external
/// weather supplies per-step ticks no manifest carries: the export must still
/// refuse it with the external-input blocker instead of writing a manifest
/// whose weather cannot replay.
#[test]
fn external_weather_run_with_script_is_still_not_replayable() {
    let fixture = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2023-01-01T00:00:00-07:00"
duration = 3600
time_res = 3600
master_seed = 0
warmup = "disabled"
"#,
    )
    .expect("the sim config parses");
    let site = SiteLocation {
        latitude_deg: 39.74,
        longitude_deg: -105.0,
        elevation_m: 1609.0,
        utc_offset_h: -7.0,
        latitude_source: FieldSource::CallerOverride,
        longitude_source: FieldSource::CallerOverride,
        elevation_source: FieldSource::CallerOverride,
        utc_offset_source: FieldSource::CallerOverride,
    };
    let external = ExternalWeatherConfig::new(site, AnnualClimateSummary::new(10.0, 12.0, 3.0));
    let mut dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::External(external),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the external dwelling builds");
    dwelling.record_script("external-study", [9u8; 32]);
    let ts = dwelling.current_timestamp_unix_s();
    dwelling
        .step_with_weather(Some(WeatherTick::new(ts, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0)))
        .expect("the external step succeeds");
    let result = dwelling.finish().expect("the run finishes");
    let export = tempfile::tempdir().expect("the export directory");
    let err = result
        .export_replay(export.path())
        .expect_err("external weather cannot export for replay");
    assert!(
        matches!(
            err,
            HaresError::NotReplayable { ref blockers }
                if blockers.contains(&ReplayBlocker::ExternalInput)
        ),
        "the refusal carries the external-input blocker: {err:?}"
    );
}
