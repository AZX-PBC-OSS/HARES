//! Each stochastic event load in a dwelling draws from its own random
//! stream, keyed by the dwelling seed and the load's stable identity.
//!
//! The probes are raw event-load specs with identical parameters (a
//! constant start probability strictly inside (0, 1), so every idle step
//! draws). Each load's per-step on/off pattern is a direct read of its draw
//! sequence; identical configs make any difference between two patterns
//! attributable to the streams alone.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::{Path, PathBuf};

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::dwelling::DwellingBlueprintBuilder;
use hares_core::{Dwelling, DwellingConfig, SimulationConfig};
use hares_types::{ControlSignal, FuelType, HaresError, telemetry_keys as tk};
use serde_json::json;

const PROBE_A: &str = "EventBasedLoad";
const PROBE_B: &str = "Microwave";
const STEPS: usize = 96;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/resstock/2025.1/bldg0000007")
}

fn dwelling_config(hpxml: &Path) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(InputSource::Path(fixture_dir().join("in.schedules.csv"))),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/resstock/2025.1/weather/G1500030_2018.csv"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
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
                start_time: FixedOffset::west_opt(10 * 3600)
                    .expect("UTC-10 offset is valid")
                    .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
                    .unwrap(),
                duration: Duration::days(2),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 7,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile: hares_input::PhysicsProfile::default(),
            },
            None,
            100,
            None,
        ),
        zone_manifest: None,
    }
}

fn probe_spec(class: &str) -> hares_input::EquipmentSpec {
    let parameters = json!({
        "active_power_kw": 1000.0,
        "active_duration_s": 1800.0,
        "cooldown_duration_s": 900.0,
        "event_window_source": "constant",
        "event_probability_source": "constant",
        "event_probability_constant": 0.3,
        "sensible_gain_fraction": 0.0,
    });
    hares_input::EquipmentSpec {
        distribution_system_idref: None,
        name: class.to_string(),
        instance_name: None,
        fuel_type: FuelType::Electric,
        parameters: parameters
            .as_object()
            .expect("probe parameters are an object")
            .clone(),
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: None,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
    }
}

fn try_build_from(
    hpxml: &Path,
    specs: Vec<hares_input::EquipmentSpec>,
) -> Result<Dwelling, HaresError> {
    let mut blueprint =
        DwellingBlueprintBuilder::from_config(dwelling_config(hpxml)).expect("blueprint");
    for spec in specs {
        blueprint.add_equipment_spec(spec).expect("add probe spec");
    }
    blueprint.build()
}

fn try_build(specs: Vec<hares_input::EquipmentSpec>) -> Result<Dwelling, HaresError> {
    try_build_from(&fixture_dir().join("home.xml"), specs)
}

fn build(classes: &[&str]) -> Dwelling {
    try_build(classes.iter().map(|class| probe_spec(class)).collect()).expect("build dwelling")
}

fn named_probe(class: &str, instance_name: &str) -> hares_input::EquipmentSpec {
    hares_input::EquipmentSpec {
        distribution_system_idref: None,
        instance_name: Some(instance_name.to_string()),
        ..probe_spec(class)
    }
}

/// An HPXML microwave carrying `id` as its SystemIdentifier and the probe's
/// event parameters in its extension.
fn hpxml_microwave(id: &str) -> String {
    format!(
        "<Microwave><SystemIdentifier id='{id}'/><extension>\
         <active_power_w>1000.0</active_power_w>\
         <active_duration_s>1800</active_duration_s>\
         <cooldown_duration_s>900</cooldown_duration_s>\
         <event_window_source>constant</event_window_source>\
         <event_probability_source>constant</event_probability_source>\
         <event_probability_constant>0.3</event_probability_constant>\
         <sensible_gain_fraction>0.0</sensible_gain_fraction>\
         <latent_gain_fraction>0.0</latent_gain_fraction>\
         </extension></Microwave>"
    )
}

/// The fixture HPXML with `microwave_ids` added to its appliances.
fn write_hpxml_with_microwaves(dir: &Path, microwave_ids: &[&str]) -> PathBuf {
    let src = std::fs::read_to_string(fixture_dir().join("home.xml")).expect("fixture home.xml");
    let marker = "</Appliances>";
    assert!(src.contains(marker), "fixture must contain {marker}");
    let microwaves: String = microwave_ids.iter().map(|id| hpxml_microwave(id)).collect();
    let stem = microwave_ids.join("_").replace('/', "_");
    let path = dir.join(format!("home_{stem}.xml"));
    std::fs::write(
        &path,
        src.replacen(marker, &format!("{microwaves}{marker}"), 1),
    )
    .expect("write HPXML");
    path
}

fn active_power_w(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("equipment '{name}' missing from the dwelling"))
        .telemetry()
        .get(tk::ACTIVE_POWER_KW)
        .expect("event load publishes active power")
}

fn is_on(dwelling: &Dwelling, name: &str) -> bool {
    active_power_w(dwelling, name) > 0.0
}

const RUNTIME_MULTIPLIER_LOAD: &str = "EventBasedLoad";

#[test]
fn usage_multiplier_dispatches_through_dwelling_and_holds_across_steps() {
    let mut reference = build(&[RUNTIME_MULTIPLIER_LOAD]);
    let mut doubled = build(&[RUNTIME_MULTIPLIER_LOAD]);
    doubled.apply_control(
        RUNTIME_MULTIPLIER_LOAD,
        ControlSignal::UsageMultiplier { multiplier: 2.0 },
    );
    let mut saw_active_event = false;

    for _ in 0..STEPS {
        reference.step().expect("reference step");
        doubled.step().expect("doubled step");
        let reference_w = active_power_w(&reference, RUNTIME_MULTIPLIER_LOAD);
        let doubled_w = active_power_w(&doubled, RUNTIME_MULTIPLIER_LOAD);
        saw_active_event |= reference_w > 0.0;
        assert_eq!(
            doubled_w.to_bits(),
            (reference_w * 2.0).to_bits(),
            "the queued multiplier must scale the current step and persist without redispatch"
        );
    }
    assert!(
        saw_active_event,
        "the fixture must include active events so the scaling assertion is not vacuous"
    );
}

/// Steps `steps` times and returns each named probe's on/off pattern.
fn record(dwelling: &mut Dwelling, names: &[&str], steps: usize) -> Vec<Vec<bool>> {
    let mut patterns = vec![Vec::with_capacity(steps); names.len()];
    for _ in 0..steps {
        dwelling.step().expect("step");
        for (pattern, name) in patterns.iter_mut().zip(names) {
            pattern.push(is_on(dwelling, name));
        }
    }
    patterns
}

#[test]
fn event_loads_draw_from_independent_streams() {
    let both = record(&mut build(&[PROBE_A, PROBE_B]), &[PROBE_A, PROBE_B], STEPS);
    let [a, b] = [&both[0], &both[1]];
    assert!(
        a.contains(&true) && a.contains(&false),
        "probe A must both start and idle within {STEPS} steps"
    );
    assert_ne!(
        a, b,
        "two identically configured event loads must not share a draw sequence"
    );

    let reordered = record(&mut build(&[PROBE_B, PROBE_A]), &[PROBE_A, PROBE_B], STEPS);
    assert_eq!(
        reordered, both,
        "reordering the loads must not change either load's draws"
    );

    let a_alone = record(&mut build(&[PROBE_A]), &[PROBE_A], STEPS);
    assert_eq!(&a_alone[0], a, "removing B must not change A's draws");
    let b_alone = record(&mut build(&[PROBE_B]), &[PROBE_B], STEPS);
    assert_eq!(&b_alone[0], b, "removing A must not change B's draws");
}

#[test]
fn event_load_streams_survive_checkpoint() {
    let names = [PROBE_A, PROBE_B];
    let mut continuous = build(&names);
    record(&mut continuous, &names, STEPS / 2);
    let checkpoint = continuous.save_checkpoint().expect("save checkpoint");
    let expected = record(&mut continuous, &names, STEPS);

    let mut resumed = build(&names);
    resumed
        .load_checkpoint(checkpoint)
        .expect("load checkpoint");
    let actual = record(&mut resumed, &names, STEPS);

    assert!(
        expected.iter().all(|p| p.contains(&true)),
        "both probes must start after the checkpoint"
    );
    assert_eq!(
        actual, expected,
        "a resumed dwelling must continue each event load's stream exactly"
    );
}

/// Instance naming numbers same-class loads by order ("Microwave #1",
/// "#2"), so removing the first renames the second to "Microwave". Its
/// stream is keyed by its HPXML SystemIdentifier id, so its draws stay.
#[test]
fn same_class_hpxml_load_keeps_its_draws_when_a_sibling_is_removed() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let both = write_hpxml_with_microwaves(tmp.path(), &["Microwave-Kitchen", "Microwave-Bar"]);
    let alone = write_hpxml_with_microwaves(tmp.path(), &["Microwave-Bar"]);

    let mut both = try_build_from(&both, Vec::new()).expect("build both microwaves");
    let both = record(&mut both, &["Microwave #1", "Microwave #2"], STEPS);
    assert_ne!(both[0], both[1], "same-class siblings must not share draws");

    let mut alone = try_build_from(&alone, Vec::new()).expect("build the second alone");
    let alone = record(&mut alone, &["Microwave"], STEPS);
    assert_eq!(
        alone[0], both[1],
        "removing a same-class sibling must not change the survivor's draws"
    );
}

/// The reserved stream identities are this assembly's own derivations:
/// the diversity dimensions' prefixed identities and the scenario
/// sampler's. An event load whose identity (its HPXML SystemIdentifier
/// id, else its instance name) names a reserved identity would share
/// that stream's keystream silently, so the build refuses it, naming
/// the identity.
#[test]
fn an_event_load_named_into_a_reserved_stream_identity_is_refused() {
    let tmp = tempfile::tempdir().expect("temp dir");
    for identity in [
        "hares/schedule-diversity/v1/presence-timing",
        "hares/scenario-sampler/v1",
    ] {
        let hpxml = write_hpxml_with_microwaves(tmp.path(), &[identity]);
        let err = match try_build_from(&hpxml, Vec::new()) {
            Ok(_) => panic!(
                "an event load named '{identity}' must not build: the reserved \
                 stream identity's keystream would be shared silently"
            ),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains(identity),
            "the error must name the reserved identity: {err}"
        );
    }
}

/// The blueprint counterpart: callers name same-class loads, instance
/// naming renumbers them by order, and the caller's name keys the stream.
#[test]
fn same_class_named_load_keeps_its_draws_when_a_sibling_is_removed() {
    let first = named_probe(PROBE_A, "Probe One");
    let second = named_probe(PROBE_A, "Probe Two");

    let mut both = try_build(vec![first, second.clone()]).expect("build both probes");
    let both = record(
        &mut both,
        &[&format!("{PROBE_A} #1"), &format!("{PROBE_A} #2")],
        STEPS,
    );
    assert_ne!(both[0], both[1], "same-class siblings must not share draws");

    let mut alone = try_build(vec![second]).expect("build the second probe alone");
    let alone = record(&mut alone, &["Probe Two"], STEPS);
    assert_eq!(
        alone[0], both[1],
        "removing a same-class sibling must not change the survivor's draws"
    );
}

/// An HPXML SystemIdentifier id and a caller's instance name can name the
/// same identity; the two loads would then share a stream, so assembly
/// rejects them instead of telling them apart by order.
#[test]
fn event_loads_sharing_an_identity_are_rejected() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let hpxml = write_hpxml_with_microwaves(tmp.path(), &["Shared"]);
    let err = try_build_from(&hpxml, vec![named_probe(PROBE_A, "Shared")])
        .err()
        .expect("event loads sharing an identity must not build");
    let msg = err.to_string();
    assert!(
        msg.contains("'Microwave'")
            && msg.contains("'Shared'")
            && msg.contains("same random stream"),
        "the rejection must name both loads and the violation, got: {msg}"
    );
}
