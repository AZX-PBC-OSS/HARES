//! The assembled 50 Hz international dwelling: the grid-code, electrical
//! service, service-aware sizing, resistance water heater and ZIP/secondary
//! motor override workstreams running together through the real production
//! builders, and the run's replay round-trip.
//!
//! The dwelling is the `base-pv-battery` sample on a declared IEC 230 V
//! single-phase service at 50 Hz, with its central air conditioner's cooling
//! capacity omitted so the builder autosizes it. One scenario configures the
//! PV with the EN 50549-1 grid code and the battery with the AS/NZS 4777.2
//! Region A profile, drives the resistance water heater in simultaneous mode
//! against an explicit IEC branch circuit, and applies a class-level ZIP
//! override through `ParsedDefaults::with_zip_overrides` and a fan
//! `secondary_pf` override on the autosized air conditioner.
//!
//! The replay test's excursion is the declared baseline voltage (0.6 pu,
//! which the DER trips on), because a runtime `set_frequency`/`set_grid_voltage`
//! disturbance is an external input and makes the run non-replayable by the
//! established replay contract; the runtime frequency disturbance is pinned
//! by its own test below, whose replay is deliberately not attempted.

#[path = "../../../tests/support/replay_assertions.rs"]
mod replay_assertions;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hares_core::{Dwelling, DwellingConfig, DwellingSettings, replay};
use hares_input::{
    DefaultsSource, ElectricalService, GridServiceConfig, InputSource, ParsedDefaults,
    SimulationConfig, WeatherInput, ZipOverride,
};
use hares_types::Warning;
use replay_assertions::assert_runs_bitwise_equal;
use serde_json::json;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `base-pv-battery` fixture with the central air conditioner's cooling
/// capacity omitted, written into `dir`: the omitted capacity flags
/// `autosize_cooling`, so the builder autosizes the AC and the `secondary_pf`
/// override must survive the deferred-capacity rebuild. The export stores the
/// temp file's bytes, so the temp tree can be deleted before replay.
fn autosized_pv_battery_hpxml(dir: &Path) -> PathBuf {
    let source = repo_root().join("tests/fixtures/hpxml/ochre_samples/base-pv-battery.xml");
    let text = std::fs::read_to_string(&source).expect("the fixture reads");
    let marker = "<CoolingCapacity>24000.0</CoolingCapacity>";
    assert!(
        text.contains(marker),
        "the fixture declares the AC capacity"
    );
    let patched = text.replace(marker, "");
    let path = dir.join("autosized-pv-battery.xml");
    std::fs::write(&path, patched).expect("the patched HPXML writes");
    path
}

/// The sixteen EN 50549-1 DSO interface-protection fields at a coherent set of
/// thresholds: a 0.6 pu sag sits between UV2 (0.50) and UV1 (0.85), so UV1
/// trips after its 1.5 s clearing time.
fn en_50549_1_overrides() -> serde_json::Value {
    json!({
        "uv1_v": 0.85, "uv1_s": 1.5,
        "uv2_v": 0.50, "uv2_s": 0.2,
        "ov1_v": 1.15, "ov1_s": 1.5,
        "ov2_v": 1.20, "ov2_s": 0.2,
        "uf1_hz": 48.5, "uf1_s": 1.5,
        "uf2_hz": 47.5, "uf2_s": 0.2,
        "of1_hz": 51.5, "of1_s": 1.5,
        "of2_hz": 52.0, "of2_s": 0.2,
    })
}

/// The scenario overrides the assembled dwelling runs under: the EN 50549-1
/// grid code on the PV, the AS/NZS 4777.2 Region A profile on the battery, a
/// simultaneous resistance water heater against an explicit IEC branch
/// circuit, and a fan `secondary_pf` on the autosized air conditioner.
fn assembled_overrides() -> serde_json::Value {
    json!({
        "PV": {
            "der_1547": {
                "grid_code": "en_50549_1",
                "overrides": en_50549_1_overrides(),
            }
        },
        "Battery": {
            "der_1547": {"grid_code": "as_nzs_4777_2_2020_a2_region_a"},
            "bms_mode": "\"Manual\"",
        },
        "Electric Resistance Water Heater": {
            "element_priority_mode": "Simultaneous",
            "heating_capacity_w": 4500.0,
            "branch_circuit": {
                "breaker_a": 16,
                "voltage_v": 230.0,
                "phase_count": 1,
                "continuous_derate": 1.0,
            },
        },
        "Air Conditioner": {"secondary_pf": {"fan": 0.5}},
    })
}

/// The packaged defaults with one class-level ZIP override applied through the
/// replay-native override path.
fn zip_overridden_defaults() -> DefaultsSource {
    let base = DefaultsSource::directory(repo_root().join("python/hares/defaults"));
    let parsed = ParsedDefaults::parse(&base).expect("the packaged defaults parse");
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
    parsed
        .with_zip_overrides(&overrides)
        .expect("the ZIP override applies")
        .record()
        .clone()
}

/// A six-hour midday run on a declared 50 Hz IEC 230 V single-phase service at
/// the given baseline voltage, with metrics and a memory frame report.
fn sim_config(voltage_pu: f64) -> SimulationConfig {
    let mut config = SimulationConfig::from_toml(
        r#"
start_time = "2023-06-01T12:00:00-07:00"
duration = 21600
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
    config.grid = GridServiceConfig {
        frequency_hz: 50.0,
        voltage_pu,
        service: Some(ElectricalService::iec_single_phase_230v()),
        site_export_limit_w: None,
    };
    config
}

/// The assembled dwelling's config: the autosized AC fixture, the ZIP
/// override defaults, the scenario overrides and the declared 50 Hz service.
fn assembled_config(dir: &Path, voltage_pu: f64, overrides: serde_json::Value) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(autosized_pv_battery_hpxml(dir)),
        schedule: Some(InputSource::Path(
            repo_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: zip_overridden_defaults(),
        settings: DwellingSettings::new(sim_config(voltage_pu), Some(overrides), 1, None),
        zone_manifest: None,
    }
}

/// The equipment's telemetry snapshot after a step.
fn equipment_telemetry<'a>(dwelling: &'a Dwelling, class: &str) -> &'a hares_types::Telemetry {
    dwelling
        .latest_env()
        .equipment_telemetry
        .iter()
        .find(|(name, _)| name.contains(class))
        .unwrap_or_else(|| panic!("the {class}'s telemetry snapshot is populated after a step"))
        .1
}

/// The init warning naming the simultaneous-element branch-circuit limit.
fn branch_overload_warning(warnings: &[Warning]) -> Option<&Warning> {
    warnings
        .iter()
        .find(|warning| warning.message.contains("branch-circuit limit"))
}

/// The assembled dwelling builds, autosizes its air conditioner, runs its
/// scenario, and exports a replay that reproduces the run bitwise with no
/// replay blocker: the cross-slice integration proof for the ZIP override,
/// the fan secondary power factor, the explicit IEC branch circuit, the 50 Hz
/// IEC service and both grid-code presets at once.
#[test]
fn assembled_50hz_dwelling_replays_bitwise_with_cross_slice_overrides() {
    let inputs = tempfile::tempdir().expect("the input directory");
    let config = assembled_config(inputs.path(), 0.6, assembled_overrides());
    let expected_zip_replacement = config
        .defaults
        .files
        .get("zip_parameters.toml")
        .expect("the override generates a ZIP replacement")
        .read()
        .expect("the generated replacement reads");
    let mut dwelling = Dwelling::from_config(config).expect("the assembled dwelling builds");

    let lighting = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.descriptor().name.contains("Indoor Lighting"))
        .expect("the assembled dwelling contains indoor lighting");
    let lighting_zip = lighting
        .resolved_zip()
        .expect("indoor lighting publishes its resolved ZIP");
    assert_eq!(
        (
            lighting_zip.zp,
            lighting_zip.ip,
            lighting_zip.pp,
            lighting_zip.pf
        ),
        (0.5, 0.5, 0.0, 0.9),
        "the class override reaches the assembled lighting instance"
    );

    // The explicit IEC branch circuit: 230 V / 16 A / 1-phase / 100% = 3,680 W,
    // below the 9,000 W simultaneous draw, so the init warning surfaces through
    // take_warnings and the run's own record.
    let drained = dwelling.take_warnings();
    let warning = branch_overload_warning(&drained).expect("the branch overload warns at init");
    assert!(
        warning.message.contains("3680 W"),
        "the warning names the explicit IEC limit: {}",
        warning.message
    );

    let result = dwelling.simulate().expect("the run completes");
    assert!(
        result.provenance.replay_blockers.is_empty(),
        "the assembled run is replayable: {:?}",
        result.provenance.replay_blockers
    );
    assert!(
        branch_overload_warning(&result.warnings).is_some(),
        "the init warning is in the run's own record too"
    );

    // The declared 0.6 pu baseline voltage trips both configured DERs: the PV's
    // EN 50549-1 UV1 and the battery's AS/NZS 4777.2 UV1.
    for class in ["PV", "Battery"] {
        let telemetry = equipment_telemetry(&dwelling, class);
        assert_eq!(
            telemetry.get("der1547_tripped"),
            Some(1.0),
            "{class} trips under the 0.6 pu voltage excursion"
        );
    }

    let export = tempfile::tempdir().expect("the export directory");
    result
        .export_replay(export.path())
        .expect("the assembled run exports for replay");
    let stored_zip_replacement = export.path().join("defaults/zip_parameters.toml");
    assert_eq!(
        std::fs::read(&stored_zip_replacement).expect("the stored ZIP replacement reads"),
        expected_zip_replacement,
        "the export stores the generated replacement byte for byte"
    );

    // The export schema stays pinned at 3 (no cross-slice replay schema drift).
    let manifest: toml::Value = toml::from_str(
        &std::fs::read_to_string(export.path().join("replay.toml")).expect("replay.toml reads"),
    )
    .expect("the replay manifest parses");
    assert_eq!(
        manifest["schema_version"].as_integer(),
        Some(3),
        "REPLAY_SCHEMA_VERSION stays 3"
    );

    drop(inputs);
    let replayed = replay::load(export.path(), &repo_root().join("python/hares/defaults"))
        .expect("the assembled export loads after its original HPXML is deleted");
    let replayed_result = replayed
        .build()
        .expect("the replay builds")
        .simulate()
        .expect("the replay runs");

    assert_runs_bitwise_equal(
        &result,
        &replayed_result,
        "assembled 50 Hz replay vs original",
    );
    assert_eq!(
        result.warnings, replayed_result.warnings,
        "the warnings round-trip"
    );
    assert_eq!(
        result.warnings_dropped, replayed_result.warnings_dropped,
        "the dropped-warning count round-trips"
    );

    // The SHA-256 defaults provenance and the generated replacement travel the
    // export's replacement bytes.
    let original_inputs = result
        .provenance
        .inputs
        .as_ref()
        .expect("the run records its inputs");
    let replay_inputs = replayed_result
        .provenance
        .inputs
        .as_ref()
        .expect("the replay records its inputs");
    assert_eq!(
        original_inputs.defaults_files_sha256, replay_inputs.defaults_files_sha256,
        "the defaults digest round-trips"
    );
    assert_eq!(
        original_inputs.defaults_replacements, replay_inputs.defaults_replacements,
        "the replacement records round-trip"
    );
    let replaced: Vec<&str> = original_inputs
        .defaults_replacements
        .iter()
        .map(|(relative, _)| relative.as_str())
        .collect();
    assert_eq!(
        replaced,
        vec!["zip_parameters.toml"],
        "the ZIP override is the run's one defaults replacement"
    );
}

/// The runtime frequency excursion is an external input (so it is not
/// replayable), but the assembled dwelling still resolves both 50 Hz grid
/// codes and trips the PV and the battery on an under-frequency disturbance.
#[test]
fn assembled_50hz_dwelling_trips_under_a_frequency_excursion() {
    let inputs = tempfile::tempdir().expect("the input directory");
    let config = assembled_config(inputs.path(), 1.0, assembled_overrides());
    let mut dwelling = Dwelling::from_config(config).expect("the assembled dwelling builds");
    dwelling.step().expect("the nominal step");
    for class in ["PV", "Battery"] {
        assert_eq!(
            equipment_telemetry(&dwelling, class).get("der1547_tripped"),
            Some(0.0),
            "{class} rides nominal 50.0 Hz"
        );
    }

    // 46.5 Hz crosses both stages of the PV's two-stage EN 50549-1 profile
    // (uf1 48.5, uf2 47.5), so the more severe UF2 label fires; the battery's
    // single-stage AS/NZS 4777.2 profile (uf1 47.0) reports its stage-1 label.
    dwelling
        .set_frequency(46.5)
        .expect("46.5 Hz is in contract");
    dwelling.step().expect("the under-frequency step");
    for (class, expected_reason) in [("PV", 5.0), ("Battery", 6.0)] {
        let telemetry = equipment_telemetry(&dwelling, class);
        assert_eq!(
            telemetry.get("der1547_tripped"),
            Some(1.0),
            "{class} trips on the 46.5 Hz disturbance"
        );
        assert_eq!(
            telemetry.get("der1547_trip_reason"),
            Some(expected_reason),
            "{class} reports its profile's under-frequency label"
        );
    }
}

/// Live electrical-service mutations validate the assembled resistance water
/// heater's branch circuit atomically: a compatible branch-relevant transition
/// commits and surfaces its adequacy warning, an ampacity-only upgrade stays
/// warning-free, and an incompatible transition fails closed.
#[test]
fn assembled_dwelling_validates_live_electrical_service_changes_atomically() {
    let inputs = tempfile::tempdir().expect("the input directory");
    let mut dwelling =
        Dwelling::from_config(assembled_config(inputs.path(), 1.0, assembled_overrides()))
            .expect("the assembled dwelling builds");
    let init_warnings = dwelling.take_warnings();
    assert!(
        branch_overload_warning(&init_warnings).is_some(),
        "the assembled IEC branch overload is reported at init"
    );
    let resolved_warnings_before = dwelling.resolved_model().warnings.clone();

    dwelling
        .set_electrical_service(ElectricalService::north_america_split_phase())
        .expect("the explicit 230 V branch stays within 5% of the 240 V split-phase voltage");
    let live_warnings = dwelling.take_warnings();
    assert_eq!(
        live_warnings.len(),
        1,
        "a branch-relevant transition surfaces exactly one adequacy warning"
    );
    assert!(
        live_warnings[0].message.contains("3680") || live_warnings[0].message.contains("3,680"),
        "the live warning states the 230 V / 16 A branch limit: {}",
        live_warnings[0].message
    );
    assert_eq!(
        dwelling.resolved_model().warnings,
        resolved_warnings_before,
        "live mutation warnings do not rewrite the assembly-time resolved warnings"
    );

    dwelling
        .upgrade_panel(175, Some(200))
        .expect("ampacity-only upgrade passes branch compatibility");
    assert!(
        dwelling.take_warnings().is_empty(),
        "an ampacity-only upgrade emits zero duplicate adequacy warnings"
    );
    assert_eq!(dwelling.electrical_service().main_breaker_a, Some(175));

    let before = dwelling
        .save_checkpoint()
        .expect("save baseline checkpoint");
    let before_service = dwelling.electrical_service();
    let err = dwelling
        .set_electrical_service(ElectricalService::north_america_three_phase_208v())
        .expect_err("the 230 V branch is outside 5% of both 120 V and 208 V");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("Electric Resistance Water Heater") && err_msg.contains("voltage_v"),
        "the rejection names both the refusing heater and the incompatible branch voltage: {err_msg}"
    );
    assert_eq!(dwelling.electrical_service(), before_service);
    assert_eq!(dwelling.resolved_model().electrical_service, before_service);
    assert_eq!(
        dwelling.save_checkpoint().expect("save after rejection"),
        before,
        "the rejected live mutation leaves the dwelling untouched"
    );
}

/// A checkpoint whose electrical service conflicts with the assembled water
/// heater's retained branch circuit is rejected during restore, rolling the
/// dwelling back bit-for-bit.
#[test]
fn assembled_dwelling_rejects_checkpoint_conflicting_with_the_branch_circuit() {
    let inputs = tempfile::tempdir().expect("the input directory");
    let mut dwelling =
        Dwelling::from_config(assembled_config(inputs.path(), 1.0, assembled_overrides()))
            .expect("the assembled dwelling builds");
    dwelling.step().expect("a step before checkpointing");
    let before = dwelling
        .save_checkpoint()
        .expect("save baseline checkpoint");
    let before_service = dwelling.electrical_service();
    let mut conflicting = before.clone();
    conflicting.electrical.service = ElectricalService::north_america_three_phase_208v().into();

    let err = dwelling
        .load_checkpoint(conflicting)
        .expect_err("the 230 V branch conflicts with the 208Y/120 V checkpoint service");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("Electric Resistance Water Heater") && err_msg.contains("voltage_v"),
        "the restore rejection names both the refusing heater and the branch voltage incompatibility: {err_msg}"
    );
    assert_eq!(dwelling.electrical_service(), before_service);
    assert_eq!(dwelling.resolved_model().electrical_service, before_service);
    assert_eq!(
        dwelling.save_checkpoint().expect("save after rejection"),
        before,
        "the rejected restore leaves equipment, actors and warnings untouched"
    );
}

/// An absent `branch_circuit` on the IEC service raises the
/// unverified-adequacy warning through `take_warnings()` without inventing a
/// numeric limit, and the warning is drained exactly once.
#[test]
fn assembled_50hz_dwelling_warns_when_the_iec_branch_circuit_is_absent() {
    let inputs = tempfile::tempdir().expect("the input directory");
    // Drop the explicit branch circuit; keep the simultaneous element mode.
    let mut overrides = assembled_overrides();
    let wh = overrides
        .get_mut("Electric Resistance Water Heater")
        .and_then(serde_json::Value::as_object_mut)
        .expect("the water heater override is an object");
    wh.remove("branch_circuit");

    let mut dwelling = Dwelling::from_config(assembled_config(inputs.path(), 1.0, overrides))
        .expect("the assembled dwelling builds");
    let warnings = dwelling.take_warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("unverified")),
        "the absent IEC branch circuit warns that adequacy is unverified: {warnings:?}"
    );
    assert!(
        branch_overload_warning(&warnings).is_none(),
        "no numeric branch limit is invented on the IEC service"
    );
    assert!(
        dwelling.take_warnings().is_empty(),
        "the init warning is drained exactly once"
    );
}

/// The fan `secondary_pf` override reaches the autosized air conditioner's
/// typed config: an inapplicable `pump` component is refused at the build,
/// which only the AC's own validation can do. This pins that the
/// deferred-capacity rebuild does not silently drop the override.
#[test]
fn assembled_50hz_dwelling_rejects_an_inapplicable_secondary_pf_on_the_autosized_ac() {
    let inputs = tempfile::tempdir().expect("the input directory");
    let mut overrides = assembled_overrides();
    overrides["Air Conditioner"] = json!({"secondary_pf": {"pump": 0.5}});
    match Dwelling::from_config(assembled_config(inputs.path(), 1.0, overrides)) {
        Ok(_) => panic!("a pump secondary_pf on the autosized AC must fail closed"),
        Err(err) => assert!(
            err.to_string().contains("secondary_pf"),
            "the rejection names the override: {err}"
        ),
    }
}
