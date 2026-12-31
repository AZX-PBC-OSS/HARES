//! Equipment parameter overrides reach the typed configs every equipment
//! initialises from.
//!
//! The dwelling-level override map (Python's `overrides=`, the synthetic
//! TOML's `[overrides]`, and `DwellingConfig.overrides`) and a spec's own
//! parameter bag must both land in the typed config the equipment is built
//! from: an override of a typed field changes the equipment's behaviour, an
//! unknown field is an error naming the equipment and field, and a value
//! the typed schema rejects fails the build at the point the override is
//! applied, before any equipment init runs.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::actors::{BatteryManagementActor, BmsParams};
use hares_core::{Dwelling, DwellingConfig};
use hares_types::{BmsMode, ControlSignal, GridExportRule, OperatingMode, telemetry_keys as tk};
use serde_json::{Value, json};

#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

fn config(hpxml: &Path, overrides: Option<Value>, start_hour: u32) -> DwellingConfig {
    let start_time = hvac_assembled::fixture_start::denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 1, 15, start_hour, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None, // No schedule file: the generated schedule is the test's condition.
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time,
                duration: Duration::hours(24),
                time_res: Duration::seconds(3600),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
                setpoint_deadband_c: None,
                master_seed: 0,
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
            overrides,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

fn step_n(dwelling: &mut Dwelling, n: usize) -> Vec<f64> {
    (0..n)
        .map(|_| {
            dwelling
                .step()
                .expect("the run must step without an error")
                .net_electric_power_w
        })
        .collect()
}

fn net_electric_for(overrides: Option<Value>, hpxml: &str, steps: usize) -> Vec<f64> {
    let mut dwelling = Dwelling::from_config(config(&fixture(hpxml), overrides, 10))
        .expect("the dwelling must build");
    step_n(&mut dwelling, steps)
}

/// Every warning the build raised, construction-time warnings included.
fn build_warnings(dwelling: &mut Dwelling) -> Vec<String> {
    let mut messages: Vec<String> = dwelling
        .warnings
        .run_record()
        .0
        .iter()
        .map(|w| w.message.clone())
        .collect();
    messages.extend(dwelling.take_warnings().into_iter().map(|w| w.message));
    messages
}

#[test]
fn pv_capacity_kw_override_changes_generation() {
    let baseline = net_electric_for(None, "base-pv.xml", 4);
    let enlarged = net_electric_for(
        Some(json!({"PV": {"capacity_w": 9000.0}})),
        "base-pv.xml",
        4,
    );

    assert!(
        baseline != enlarged,
        "a PV capacity override of 9 kW must change the run against the \
         5 kW baseline; net electric baseline {baseline:?} vs override {enlarged:?}"
    );
}

#[test]
fn pv_dc_ac_ratio_warning_reaches_the_dwelling_drain_and_resolved_model() {
    // The override gives both PV systems a 3 kW inverter. The 4 kW system
    // stays inside the typical band; the 1.5 kW system reaches ratio 0.50
    // and must produce the only ratio warning.
    let mut dwelling = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"inverter_capacity_w": 3000.0}})),
        10,
    ))
    .expect("the dwelling must build");

    let snapshot: Vec<_> = dwelling
        .resolved_model()
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("DC/AC ratio"))
        .cloned()
        .collect();
    assert_eq!(
        snapshot.len(),
        1,
        "the resolved model must carry exactly one ratio warning: {snapshot:?}"
    );
    assert_eq!(snapshot[0].source.as_ref(), "PV #2");
    assert_eq!(snapshot[0].step_index, None);
    assert!(snapshot[0].message.contains("0.50"));

    let drained: Vec<_> = dwelling
        .take_warnings()
        .into_iter()
        .filter(|warning| warning.message.contains("DC/AC ratio"))
        .collect();
    assert_eq!(
        drained.len(),
        1,
        "the dwelling drain must carry exactly one ratio warning: {drained:?}"
    );
    assert_eq!(drained[0], snapshot[0]);
}

/// The HPXML PV defaults leave the inverter capacity unset so every
/// dwelling-level override recomputes the effective active rating: a
/// `capacity_w` override scales the derived `pv_watts` rating, an explicit
/// `inverter_capacity_w` overrides it, and an `inverter_model` override
/// changes the DC:AC ratio the rating derives from.
#[test]
fn hpxml_pv_overrides_recompute_the_effective_inverter_rating() {
    let rating = |dwelling: &Dwelling, name: &str| {
        resolved_equipment(dwelling, name)
            .inverter_capacity_va
            .unwrap_or_else(|| panic!("{name} reports its effective active rating"))
    };
    let close = |actual: f64, expected: f64, label: &str| {
        assert!(
            (actual - expected).abs() < 1e-9,
            "{label}: expected {expected} W, got {actual} W"
        );
    };

    let baseline =
        Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10)).expect("baseline builds");
    close(rating(&baseline, "PV #1"), 4000.0 / 1.10, "baseline PV #1");
    close(rating(&baseline, "PV #2"), 1500.0 / 1.10, "baseline PV #2");

    let capacity_scaled = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #1": {"capacity_w": 9000.0}})),
        10,
    ))
    .expect("capacity override builds");
    close(
        rating(&capacity_scaled, "PV #1"),
        9000.0 / 1.10,
        "capacity override PV #1",
    );
    close(
        rating(&capacity_scaled, "PV #2"),
        1500.0 / 1.10,
        "capacity override preserves PV #2",
    );

    let explicit_inverter = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #1": {"inverter_capacity_w": 3000.0}})),
        10,
    ))
    .expect("inverter capacity override builds");
    close(
        rating(&explicit_inverter, "PV #1"),
        3000.0,
        "explicit inverter capacity PV #1",
    );

    let model_overridden = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #1": {
            "inverter_model": {
                "model": "pv_watts",
                "nominal_efficiency": 0.95,
                "dc_ac_ratio": 1.25
            }
        }})),
        10,
    ))
    .expect("inverter model override builds");
    close(
        rating(&model_overridden, "PV #1"),
        4000.0 / 1.25,
        "inverter model override PV #1",
    );
}

#[test]
fn pv_shading_override_reduces_generation_through_the_dwelling() {
    let baseline = net_electric_for(None, "base-pv.xml", 4);
    let shaded = net_electric_for(
        Some(json!({"PV": {"shading": {"model": "fixed", "annual_fraction": 0.5}}})),
        "base-pv.xml",
        4,
    );

    assert!(
        baseline != shaded,
        "a typed shading override must reach the stepped PV generation; \
         baseline {baseline:?} vs shaded {shaded:?}"
    );
    // Net electric power is load minus generation, so less PV generation
    // raises it across the run.
    let baseline_total: f64 = baseline.iter().sum();
    let shaded_total: f64 = shaded.iter().sum();
    assert!(
        shaded_total > baseline_total,
        "shading must reduce PV generation and raise net electric power; \
         baseline total {baseline_total} vs shaded total {shaded_total}"
    );
}

#[test]
fn pv_orientation_override_builds_and_changes_generation() {
    let baseline = net_electric_for(None, "base-pv.xml", 4);
    let mut dwelling = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"tilt_deg": 35.0}})),
        10,
    ))
    .expect("a PV tilt_deg override crossing a surface bucket must build");

    let pv_orientations: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_orientations())
        .collect();
    assert!(
        !pv_orientations.is_empty(),
        "base-pv.xml must assemble PV orientations"
    );
    assert!(
        pv_orientations
            .iter()
            .all(|o| (o.tilt_deg - 35.0).abs() < 1e-9),
        "every PV orientation must reflect the 35 deg override, got {pv_orientations:?}"
    );
    for orientation in &pv_orientations {
        let expected_id = orientation.surface_id;
        assert!(
            dwelling
                .environment
                .surface_geometry()
                .iter()
                .any(|s| s.surface_id == expected_id && (s.tilt_deg - 35.0).abs() < 1e-9),
            "environment must register the post-override surface {expected_id} at 35 deg"
        );
    }

    let tilted = step_n(&mut dwelling, 4);
    assert!(
        baseline != tilted,
        "a PV tilt_deg override of 35 deg must change generation against the \
         20 deg baseline; net electric baseline {baseline:?} vs override {tilted:?}"
    );
}

#[test]
fn pv_orientation_override_drives_roof_attachment() {
    // base-pv.xml's Roof1 has pitch 6/12 (~26.6 deg, omnidirectional) and both
    // PV arrays are 20.0 deg (within the 10 deg tilt tolerance). Overriding
    // tilt_deg to 45.0 deg moves both arrays 18.4 deg away from Roof1, so
    // automatic roof attachment must read the post-override tilt and leave
    // Roof1 unattached rather than attaching from the pre-override 20 deg tilt.
    let mut dwelling = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"tilt_deg": 45.0}})),
        10,
    ))
    .expect("a PV tilt_deg override outside roof tolerance must still build");

    let roof_tilt = (6.0_f64 / 12.0).atan().to_degrees();
    let roof_id = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|s| s.omni_directional && s.area_m2 > 50.0 && (s.tilt_deg - roof_tilt).abs() < 1.0)
        .expect("base-pv.xml must register Roof1")
        .surface_id;

    let attached: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_roof_attachments())
        .collect();
    assert!(
        attached.is_empty(),
        "45 deg overridden PVs must not auto-attach to the 26.6 deg roof, got {attached:?}"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof_id),
        None,
        "unattached PVs must leave Roof1 unshaded"
    );

    let warnings = build_warnings(&mut dwelling);
    assert!(
        warnings.iter().any(|w| w.contains("attaches to no roof")),
        "expected an unattached-roof warning for the 45 deg override, got {warnings:?}"
    );
}

/// An explicit `attached_boundary_id` override takes control of the roof
/// binding: an explicit binding attaches to the named roof even when the
/// overridden tilt no longer matches it, and an explicit `null` detaches.
/// Neither warns that no roof matched, and the detached case proves the
/// guard checks the override layer key rather than the merged value (a
/// `null` merges to `None`, indistinguishable from an absent key).
#[test]
fn pv_explicit_attached_boundary_id_override_skips_auto_attachment() {
    let baseline =
        Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10)).expect("baseline builds");
    let roof_boundary_id = baseline
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_roof_attachments())
        .map(|(boundary_id, _)| boundary_id)
        .next()
        .expect("base-pv.xml auto-attaches its PVs to Roof1");

    // An explicit binding at a tilt outside Roof1's tolerance still attaches
    // to the named roof, with coverage and no no-roof warning.
    let mut bound = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"tilt_deg": 45.0, "attached_boundary_id": roof_boundary_id}})),
        10,
    ))
    .expect("an explicit attached_boundary_id override must build");
    let attachments: Vec<_> = bound
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_roof_attachments())
        .collect();
    assert!(
        !attachments.is_empty() && attachments.iter().all(|(id, _)| *id == roof_boundary_id),
        "explicit binding must attach to roof {roof_boundary_id}, got {attachments:?}"
    );
    assert!(
        bound
            .environment
            .pv_roof_coverage(roof_boundary_id)
            .is_some(),
        "an explicitly bound PV must shade its named roof"
    );
    assert!(
        !build_warnings(&mut bound)
            .iter()
            .any(|w| w.contains("attaches to no roof")),
        "an explicitly bound PV must not warn that it attaches to no roof"
    );

    // An explicit `null` detaches at both a matching and a non-matching tilt,
    // and neither warns.
    for overrides in [
        json!({"PV": {"attached_boundary_id": null}}),
        json!({"PV": {"tilt_deg": 45.0, "attached_boundary_id": null}}),
    ] {
        let mut detached =
            Dwelling::from_config(config(&fixture("base-pv.xml"), Some(overrides), 10))
                .expect("an explicit null attachment override must build");
        let attachments: Vec<_> = detached
            .equipment()
            .iter()
            .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
            .flat_map(|eq| eq.pv_roof_attachments())
            .collect();
        assert!(
            attachments.is_empty(),
            "an explicit null attachment must leave the PV detached, got {attachments:?}"
        );
        assert_eq!(
            detached.environment.pv_roof_coverage(roof_boundary_id),
            None,
            "a detached PV must leave Roof1 unshaded"
        );
        assert!(
            !build_warnings(&mut detached)
                .iter()
                .any(|w| w.contains("attaches to no roof")),
            "an explicit null attachment must not warn that it attaches to no roof"
        );
    }
}

/// The spec-level typed override channel has the same explicit-null
/// detachment semantics as the dwelling-level map. Landing the override on
/// the typed payload must not turn `null` into a conflicting attachment.
#[test]
fn pv_spec_level_null_attachment_override_detaches_without_warning() {
    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-pv.xml"),
        None,
        10,
    ))
    .expect("the base PV blueprint builds");
    let mut spec = blueprint
        .remove_equipment("PV #1")
        .expect("the spec is available for a typed override");
    let other = blueprint
        .remove_equipment("PV #2")
        .expect("the second spec is available to preserve assembly order");
    spec.typed_overrides
        .insert("attached_boundary_id".to_string(), Value::Null);
    blueprint
        .add_equipment_spec(spec)
        .expect("the typed null override is schema-valid");
    blueprint
        .add_equipment_spec(other)
        .expect("the unmodified second PV rejoins in its original order");

    let mut dwelling = blueprint
        .build()
        .expect("an explicit spec-level null attachment must detach, not fail the build");
    let attachments = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .expect("the overridden PV assembles")
        .pv_roof_attachments();
    assert!(
        attachments.is_empty(),
        "explicit null leaves no roof attachment"
    );
    assert!(
        !build_warnings(&mut dwelling)
            .iter()
            .any(|message| message.contains("PV #1") && message.contains("attaches to no roof")),
        "an explicitly detached PV must not emit an automatic-attachment warning"
    );
}

/// A typed spec's own roof binding is explicit configuration, not an
/// automatic-attachment candidate. It remains authoritative without a
/// contradictory no-roof warning when its orientation is outside the
/// automatic matcher's tolerance.
#[test]
fn pv_typed_config_attachment_skips_auto_attachment() {
    let baseline =
        Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10)).expect("baseline builds");
    let roof_boundary_id = baseline
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_roof_attachments())
        .map(|(boundary_id, _)| boundary_id)
        .next()
        .expect("base-pv.xml auto-attaches its PVs to Roof1");

    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-pv.xml"),
        None,
        10,
    ))
    .expect("the base PV blueprint builds");
    let mut spec = blueprint
        .remove_equipment("PV #1")
        .expect("the PV spec is available");
    let other = blueprint
        .remove_equipment("PV #2")
        .expect("the second spec is available to preserve assembly order");
    let mut typed = spec
        .typed_config
        .as_ref()
        .expect("the PV spec carries typed config")
        .require_typed::<hares_equipment::PvConfig>("PV")
        .expect("the typed PV config reads");
    typed.tilt_deg = Some(45.0);
    typed.attached_boundary_id = Some(roof_boundary_id);
    let owner = spec
        .instance_name
        .clone()
        .unwrap_or_else(|| spec.name.clone());
    spec.typed_config = Some(
        hares_equipment::EquipmentConfig::from_typed(owner, "PV".to_string(), typed)
            .expect("the explicitly attached typed PV config builds"),
    );
    blueprint
        .add_equipment_spec(spec)
        .expect("the explicitly attached PV spec rejoins");
    blueprint
        .add_equipment_spec(other)
        .expect("the unmodified second PV rejoins in its original order");

    let mut dwelling = blueprint
        .build()
        .expect("an explicit typed-config roof attachment must build");
    let pv = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .expect("the explicitly attached PV assembles");
    assert_eq!(
        pv.pv_roof_attachments(),
        vec![(roof_boundary_id, 4000.0)],
        "the typed config's roof binding must survive assembly"
    );
    assert!(
        dwelling
            .environment
            .pv_roof_coverage(roof_boundary_id)
            .is_some(),
        "the explicitly bound PV shades its named roof"
    );
    assert!(
        !build_warnings(&mut dwelling)
            .iter()
            .any(|message| message.contains("PV #1") && message.contains("attaches to no roof")),
        "an explicitly bound PV must not emit a contradictory no-roof warning"
    );
}

/// An attachment override names a roof boundary, not an arbitrary envelope
/// surface. A wall must be rejected rather than silently shaded as if it
/// were the roof the configuration contract describes.
#[test]
fn pv_attached_boundary_override_rejects_a_wall() {
    let baseline =
        Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10)).expect("baseline builds");
    let wall_id = baseline
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| (surface.tilt_deg - 90.0).abs() < 1e-9)
        .expect("base-pv.xml carries a vertical wall")
        .surface_id;

    let err = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"attached_boundary_id": wall_id}})),
        10,
    ))
    .err()
    .expect("a wall is not a valid PV roof attachment");

    assert!(
        err.to_string().contains("not a roof"),
        "the error must identify the non-roof attachment, got: {err}"
    );
}

/// A single-element `arrays` override is still a multi-array config: each
/// array's own `attached_boundary_id` (absent here) attaches it, so
/// automatic attachment must not run and must not warn, even though
/// `array_orientations` yields one orientation that would otherwise match
/// no roof at the overridden 45 deg tilt.
#[test]
fn pv_single_element_arrays_override_skips_auto_attachment() {
    let mut dwelling = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {
            "capacity_w": 5500.0,
            "arrays": [{"capacity_w": 5500.0, "tilt_deg": 45.0, "azimuth_deg": 180.0}]
        }})),
        10,
    ))
    .expect("a single-element arrays override must build");

    let roof_tilt = (6.0_f64 / 12.0).atan().to_degrees();
    let roof_id = dwelling
        .environment
        .surface_geometry()
        .iter()
        .find(|s| s.omni_directional && s.area_m2 > 50.0 && (s.tilt_deg - roof_tilt).abs() < 1.0)
        .expect("base-pv.xml must register Roof1")
        .surface_id;

    let attachments: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.descriptor().end_use == hares_types::EndUse::PV)
        .flat_map(|eq| eq.pv_roof_attachments())
        .collect();
    assert!(
        attachments.is_empty(),
        "a multi-array PV must not auto-attach, got {attachments:?}"
    );
    assert_eq!(
        dwelling.environment.pv_roof_coverage(roof_id),
        None,
        "an unattached multi-array PV must leave Roof1 unshaded"
    );
    assert!(
        !build_warnings(&mut dwelling)
            .iter()
            .any(|w| w.contains("attaches to no roof")),
        "a multi-array PV must not warn that it attaches to no roof"
    );
}

#[test]
fn pv_capacity_override_over_roof_area_reports_assembly_roof_diagnostic() {
    // base-pv.xml's Roof1 is ~140.2 m^2 (~29.4 kW ceiling at 2 m^2 / 420 W).
    // Overriding PV capacity to 50 kW per array (100 kW total on Roof1) must
    // fail in register_pv_roof_shading with the rich assembly diagnostic
    // naming Roof1 rather than passing pre-override 5.5 kW and falling through
    // to the generic runtime coverage check.
    let err = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"capacity_w": 50_000.0}})),
        10,
    ))
    .err()
    .expect("over-subscribed post-override PV roof coverage must fail the build");

    let msg = err.to_string();
    assert!(
        msg.contains("Roof1"),
        "expected assembly roof-shading diagnostic naming Roof1, got: {msg}"
    );
}

#[test]
fn water_heater_setpoint_override_changes_behaviour() {
    let baseline = net_electric_for(None, "base.xml", 24);
    let hotter = net_electric_for(
        Some(json!({"Electric Resistance Water Heater": {"setpoint_c": 60.0}})),
        "base.xml",
        24,
    );

    assert!(
        baseline != hotter,
        "a water-heater setpoint override of 60 C must change the run \
         against the default setpoint; baseline {baseline:?} vs override {hotter:?}"
    );
}

/// The live resolved `setpoint_c` of the named dwelling equipment.
fn live_setpoint_c(dwelling: &Dwelling, name: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|e| e.descriptor().name == name)
        .expect("the named equipment is in the dwelling")
        .resolved_parameters()
        .iter()
        .find(|p| p.name == "setpoint_c")
        .map(|p| p.value)
        .expect("setpoint_c is a resolved parameter")
}

/// The live dwelling thermal pipeline runs `update_control` twice per step
/// (Step 1c and Step 2a); the setpoint ramp must still advance exactly once
/// per `Dwelling::step`, and a `thermal_release()` must ramp back once per
/// step. The test reads the live equipment, not the build-time resolved
/// model.
#[test]
fn water_heater_setpoint_ramp_rate_advances_once_per_dwelling_step() {
    let overrides = json!({
        "Electric Resistance Water Heater": {
            "setpoint_c": 50.0,
            "max_setpoint_ramp_rate_c_per_min": 6.0,
        }
    });
    let mut cfg = config(&fixture("base.xml"), Some(overrides), 10);
    cfg.settings.sim_config.time_res = Duration::seconds(60);
    let mut dwelling = Dwelling::from_config(cfg).expect("the dwelling must build");

    let name = "Electric Resistance Water Heater";
    assert_eq!(live_setpoint_c(&dwelling, name), 50.0);

    dwelling.apply_control(
        name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(70.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );
    for expected in [56.0, 62.0, 68.0, 70.0] {
        dwelling.step().expect("the run must step");
        assert_eq!(
            live_setpoint_c(&dwelling, name),
            expected,
            "the ramp must advance exactly one 6 C step per dwelling step"
        );
    }

    // Start another upward ramp, then release before reaching its target.
    dwelling.apply_control(
        name,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(80.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
    );
    dwelling.step().expect("the run must step");
    assert_eq!(live_setpoint_c(&dwelling, name), 76.0);

    // Releasing mid-ramp returns the target at once and ramps the setpoint
    // back down one step at a time.
    dwelling.apply_control(name, ControlSignal::thermal_release());
    for expected in [70.0, 64.0, 58.0, 52.0, 50.0] {
        dwelling.step().expect("the run must step");
        assert_eq!(
            live_setpoint_c(&dwelling, name),
            expected,
            "the release must ramp back exactly one 6 C step per dwelling step"
        );
    }
}

/// The maximum SOC the BMS actor's telemetry reports over a full-day run
/// with the given overrides.
fn max_observed_soc(overrides: Option<Value>, csv: &PathBuf) -> f64 {
    let mut cfg = config(&fixture("base-battery.xml"), overrides, 10);
    cfg.settings.sim_config.reports = vec![hares_input::ReportSpec {
        name: "frame".to_string(),
        selection: hares_input::Selection::Verbosity(0),
        frequency: hares_input::Frequency::default(),
        destination: hares_input::Destination::Csv {
            path: csv.to_path_buf(),
            overwrite: false,
        },
    }];
    hares_core::SimulationEngine::new()
        .run(cfg)
        .expect("the engine run must succeed");
    let contents = std::fs::read_to_string(csv).expect("read output CSV");
    let header: Vec<&str> = contents
        .lines()
        .next()
        .expect("header")
        .split(',')
        .collect();
    let soc_col = header
        .iter()
        .position(|c| *c == "actor:BatteryManagementActor:Battery:soc")
        .unwrap_or_else(|| panic!("BMS soc column missing; header: {header:?}"));
    contents
        .lines()
        .skip(1)
        .filter_map(|l| l.split(',').nth(soc_col))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .fold(0.0_f64, f64::max)
}

#[test]
fn battery_control_override_makes_the_pack_cycle() {
    let bms_mode = json!({"SelfConsumption": {
        "min_soc": 0.1,
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }});
    // The legacy spelling serializes the mode object into a JSON string;
    // the typed spelling carries the object itself. Both are declared
    // controls that seed the pack's management actor.
    for (spelling, overrides) in [
        (
            "stringified",
            json!({"Battery": {"bms_mode": bms_mode.to_string()}}),
        ),
        ("typed object", json!({"Battery": {"bms_mode": bms_mode}})),
    ] {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cycling = max_observed_soc(Some(overrides), &tmp.path().join("cycling.csv"));

        assert!(
            cycling > 0.0,
            "a SelfConsumption control override ({spelling}) must seed the pack's \
             management actor and cycle the battery, got max observed soc {cycling}"
        );
    }
}

#[test]
fn dehumidifier_invalid_override_value_fails_the_build() {
    let overrides = json!({"Dehumidifier": {"capacity_liters_per_day": "lots"}});
    let err = Dwelling::from_config(config(
        &fixture("base-appliances-dehumidifier.xml"),
        Some(overrides),
        10,
    ))
    .err()
    .expect(
        "an override value the typed schema rejects must fail the build, \
        not skip the equipment with a warning",
    );

    let msg = err.to_string();
    assert!(
        msg.contains("Dehumidifier"),
        "the error must name the equipment, got: {msg}"
    );
    assert!(
        msg.contains("capacity_liters_per_day"),
        "the error must name the field, got: {msg}"
    );
}

#[test]
fn blueprint_added_pv_applies_the_spec_bag_override() {
    fn pv_generation_w(bag_capacity_kw: f64) -> f64 {
        let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
            &fixture("base.xml"),
            None,
            10,
        ))
        .expect("blueprint");
        let typed_cfg = hares_equipment::PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w: 5000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            mount_location: hares_equipment::PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            inverter_capacity_va: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: None,
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        };
        let mut parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable PV config")
            .as_object()
            .cloned()
            .expect("PV config object");
        parameters.insert("capacity_w".to_string(), json!(bag_capacity_kw * 1000.0));
        let mut typed_overrides = serde_json::Map::new();
        typed_overrides.insert("capacity_w".to_string(), json!(bag_capacity_kw * 1000.0));
        let spec = hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "PV".to_string(),
            fuel_type: hares_types::FuelType::Electric,
            parameters,
            typed_overrides,
            zip_params: None,
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "PV".to_string(),
                    "PV".to_string(),
                    typed_cfg,
                )
                .expect("typed PV config"),
            ),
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
        };
        blueprint.add_equipment_spec(spec).expect("add PV spec");
        let mut dwelling = blueprint.build().expect("the dwelling must build");
        dwelling.step().expect("the run must step");
        let pv = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "PV")
            .expect("the assembled dwelling must contain the added PV");
        match &pv.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Generation(kw)) => *kw,
            other => panic!("a midday PV step must publish a generation flow, got {other:?}"),
        }
    }

    let mirrored = pv_generation_w(5.0);
    let overridden = pv_generation_w(9.0);

    assert!(
        overridden > mirrored,
        "the spec bag's capacity override must reach the typed config the PV \
         initialises from and raise its own generation (5 kW fleet value {} \
         against the 9 kW override {})",
        mirrored,
        overridden
    );
}

// An HPXML battery whose control cannot be resolved is a construction
// error naming the input, not a silent default control. HPXML has no
// battery-control element, and OCHRE resolves a battery's control per
// step from a control signal or its schedule
// (ochre/Equipment/Generator.py:27, ochre/Equipment/Battery.py:205),
// never from HPXML, so an uncontrolled battery seeds no management
// actor and idles for the whole run while looking configured. The
// declared routes are the battery override's `bms_mode` (`"Manual"`
// included: the battery follows commands) and a `BatteryManagement`
// actor targeting the battery.
const MANUAL_BMS_MODE: &str = "\"Manual\"";

#[test]
fn battery_without_declared_control_is_a_construction_error() {
    let err = Dwelling::from_config(config(&fixture("base-battery.xml"), None, 10))
        .err()
        .expect("a battery with no declared control must fail the build");

    let msg = err.to_string();
    assert!(
        msg.contains("Battery1"),
        "the error must name the battery's HPXML SystemIdentifier, got: {msg}"
    );
    assert!(
        msg.contains("base-battery.xml"),
        "the error must name the input document, got: {msg}"
    );
    assert!(
        msg.contains("bms_mode"),
        "the error must name the declaration the input is missing, got: {msg}"
    );
    assert!(
        msg.contains("Dwelling::add_actor"),
        "the error must name the programmatic actor route (which joins a \
         built dwelling, not a failing from_config), got: {msg}"
    );
    assert!(
        msg.contains("\"SelfConsumption\""),
        "the error must name the typed mode object route, got: {msg}"
    );
}

#[test]
fn explicit_manual_battery_builds() {
    // The legacy double-encoded spelling and the bare variant identifier
    // are both declared controls: the battery follows commands, so no BMS
    // channel may report for it.
    for bms_mode in [MANUAL_BMS_MODE, "Manual"] {
        let overrides = json!({ "Battery": { "bms_mode": bms_mode } });
        let mut dwelling =
            Dwelling::from_config(config(&fixture("base-battery.xml"), Some(overrides), 10))
                .unwrap_or_else(|e| {
                    panic!("an explicitly declared Manual battery ({bms_mode}) must build: {e}")
                });
        dwelling
            .step()
            .expect("the declared control must step without an error");
        let soc = bms_observed_soc(&dwelling);
        assert_eq!(
            soc, 0.0,
            "a declared Manual battery seeds no management actor of its own: it \
             follows commands, so no BMS channel may report for it"
        );
    }
}

#[test]
fn bms_actor_counts_as_declared_control() {
    // The registered-actor route: a battery joined to a built dwelling and
    // driven by a BatteryManagement actor needs no bms_mode declaration,
    // because the actor is the control.
    let mut dwelling = Dwelling::from_config(config(&fixture("base.xml"), None, 10))
        .expect("the base dwelling must build");

    let battery_cfg: hares_equipment::BatteryConfig = serde_json::from_value(json!({
        "capacity_j": 13.5 * 3.6e6,
        "max_charge_w": 5000.0,
        "max_discharge_w": 5000.0,
    }))
    .expect("minimal BatteryConfig");
    let eq_config = hares_equipment::EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        battery_cfg,
    )
    .expect("typed battery config");
    let mut battery = hares_equipment::EquipmentRegistry::new()
        .create("Battery", eq_config.clone())
        .expect("create the battery");
    battery
        .init(&eq_config, dwelling.latest_env())
        .expect("init the battery");
    dwelling
        .add_equipment(battery)
        .expect("the battery joins the built dwelling");

    dwelling
        .add_actor(Box::new(BatteryManagementActor::new(
            "Battery",
            BmsParams {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.1,
                    max_soc: 1.0,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: GridExportRule::Unrestricted,
                max_charge_w: 5.0,
                max_discharge_w: 5.0,
                price_schedule: None,
                steps_per_day: 24,
                min_dwell_steps: 0,
            },
        )))
        .expect("the actor targeting the battery must attach");

    for _ in 0..6 {
        dwelling.step().expect("the run must step");
    }
    let soc = bms_observed_soc(&dwelling);
    assert!(
        soc > 0.0 && soc < 0.5,
        "the actor must drive the battery from its declared initial SOC \
         (self-consumption discharges into the load), got soc = {soc}"
    );
}

fn bms_observed_soc(dwelling: &Dwelling) -> f64 {
    dwelling
        .telemetry()
        .unwrap()
        .actor_telemetry
        .get("BatteryManagementActor:Battery")
        .and_then(|channels| channels.get("soc"))
        .copied()
        .unwrap_or(0.0)
}

/// A battery whose typed payload cannot be read fails the build naming the
/// battery, its SystemIdentifier and the input document: the control check
/// reads every battery's merged config before any equipment is constructed,
/// and a payload the schema rejects must surface with the same context the
/// missing-control error carries, not an anonymous deserialization failure.
#[test]
fn unreadable_battery_config_fails_the_build_naming_the_battery() {
    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base.xml"),
        None,
        10,
    ))
    .expect("the base dwelling must plan");
    blueprint
        .add_equipment_spec(hares_input::EquipmentSpec {
            distribution_system_idref: None,
            name: "Battery".to_string(),
            instance_name: Some("House Battery".to_string()),
            fuel_type: hares_types::FuelType::Electric,
            parameters: serde_json::Map::new(),
            typed_overrides: serde_json::Map::new(),
            zip_params: None,
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                "House Battery".to_string(),
                "Battery".to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: "Battery".to_string(),
                    version: 1,
                    data: json!({ "capacity_j": "not a number" }),
                },
            )),
            system_id: Some("BAT-1".to_string()),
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
        })
        .expect("add the battery spec");

    let err = blueprint
        .build()
        .err()
        .expect("an unreadable battery config must fail the build");

    let msg = err.to_string();
    assert!(
        msg.contains("House Battery"),
        "the error must name the battery, got: {msg}"
    );
    assert!(
        msg.contains("BAT-1"),
        "the error must name the battery's SystemIdentifier, got: {msg}"
    );
    assert!(
        msg.contains("base.xml"),
        "the error must name the input document, got: {msg}"
    );
    assert!(
        msg.contains("typed config"),
        "the error must carry the deserialization cause, got: {msg}"
    );
}

/// A control override the schema or the domain rejects fails the build
/// naming the equipment and the offending field, before any equipment is
/// constructed: fail-closed, never a silent default control. A payload
/// the typed deserialization rejects fails at the merge that applied it
/// (naming the equipment key and the field path); a payload that
/// deserializes but is not a valid control fails the control validation
/// with the battery's full HPXML identity.
#[test]
fn battery_override_with_an_invalid_control_fails_the_build() {
    let unknown_variant = json!({"Battery": {"bms_mode": {"NoSuchMode": {"min_soc": 0.1}}}});
    let err = Dwelling::from_config(config(
        &fixture("base-battery.xml"),
        Some(unknown_variant),
        10,
    ))
    .err()
    .expect("an unknown mode variant must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("Battery1") && msg.contains("base-battery.xml"),
        "the error must name the battery's HPXML identity and input, got: {msg}"
    );
    assert!(
        msg.contains("bms_mode") && msg.contains("NoSuchMode"),
        "the error must name the field and the offending variant, got: {msg}"
    );

    // A known variant with a mistyped parameter must retain serde's
    // payload error rather than being misreported as an unknown variant.
    let wrong_nested_type = json!({"Battery": {"bms_mode": {"SelfConsumption": {
        "min_soc": "0.1",
        "max_soc": 1.0,
        "solar_only_charging": false,
        "surplus_deadband_w": 0.0,
    }}}});
    let err = Dwelling::from_config(config(
        &fixture("base-battery.xml"),
        Some(wrong_nested_type),
        10,
    ))
    .err()
    .expect("a mistyped mode parameter must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("Battery1")
            && msg.contains("bms_mode")
            && msg.contains("invalid type")
            && msg.contains("expected f64"),
        "the error must preserve the typed payload's cause, got: {msg}"
    );

    let unknown_rule = json!({"Battery": {"grid_export_rule": "Nonsense"}});
    let err = Dwelling::from_config(config(&fixture("base-battery.xml"), Some(unknown_rule), 10))
        .err()
        .expect("an unknown grid_export_rule must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("Battery1") && msg.contains("grid_export_rule"),
        "the error must name the battery and the field, got: {msg}"
    );

    // A non-string non-object value names no control policy: the typed
    // deserialization rejects it at the merge that applied the override,
    // naming the equipment key and the field path.
    let wrong_type = json!({"Battery": {"bms_mode": 42}});
    let err = Dwelling::from_config(config(&fixture("base-battery.xml"), Some(wrong_type), 10))
        .err()
        .expect("a numeric bms_mode must fail the build");
    let msg = err.to_string();
    assert!(
        msg.contains("'Battery'") && msg.contains("bms_mode"),
        "the error must name the equipment and the field, got: {msg}"
    );
}

/// A bare `grid_export_rule` override is a declared rule: the build
/// succeeds and the rule reaches the battery's init.
#[test]
fn bare_grid_export_rule_override_builds() {
    let overrides = json!({ "Battery": { "bms_mode": "Manual", "grid_export_rule": "Disabled" } });
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base-battery.xml"), Some(overrides), 10))
            .expect("bare control identifiers are declared controls and must build");
    dwelling
        .step()
        .expect("the declared control must step without an error");
}

/// The reserved `electrical_bus_id` override reaches the assembled
/// equipment's declaration through the real dwelling assembly, and the
/// frozen port-slot table the dwelling steps through carries the sub-bus
/// accumulator. This closes the config-to-port-table chain the unit tests
/// cover in pieces: a mis-ordered assembly (ports frozen before init) would
/// leave the declaration on MAIN and the table without the sub-bus.
#[test]
fn electrical_bus_id_override_reaches_the_assembled_equipment_and_ports() {
    let overrides = json!({ "Indoor Lighting": { "electrical_bus_id": 1 } });
    let dwelling = Dwelling::from_config(config(
        &fixture("base-lighting-mixed.xml"),
        Some(overrides),
        10,
    ))
    .expect("a declared bus id must build");

    let configured: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.electrical_bus_id() == hares_types::BusId(1))
        .collect();
    assert_eq!(
        configured.len(),
        1,
        "exactly the overridden lighting load is wired to BusId(1)"
    );
    assert!(
        configured[0]
            .ports()
            .contains(&hares_types::PortDeclaration::electrical_on_bus(
                hares_types::BusId(1)
            )),
        "the override must reach the assembled equipment's declaration"
    );
    assert!(
        dwelling
            .ports
            .electrical_on_bus(hares_types::BusId(1))
            .is_some(),
        "the frozen port-slot table must carry the sub-bus accumulator"
    );
}

/// The typed `backed_buses` override reaches the assembled battery and its
/// roster-frozen topology, so a UPS's output scope is configurable through
/// the same real override path as every other typed field.
#[test]
fn backed_buses_override_reaches_the_assembled_topology() {
    let overrides = json!({
        "Battery": {"bms_mode": "\"Manual\"", "backed_buses": [1]}
    });
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base-battery.xml"), Some(overrides), 10))
            .expect("a declared backed-buses scope must build");

    // The assembly path raises the empty-backed-bus warning for BusId(1).
    assert!(
        dwelling
            .take_warnings()
            .iter()
            .any(|w| w.source.as_ref() == "bus_topology"
                && w.message.contains("no loads attached")),
        "the assembled topology must warn about the empty backed sub-bus"
    );

    let battery = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == hares_types::EndUse::BATTERY)
        .expect("the fixture carries a battery");
    assert_eq!(
        battery.backed_buses(),
        Some(&[hares_types::BusId(1)][..]),
        "the typed override must reach the battery's backed-buses scope"
    );

    dwelling.step().expect("first step");
    assert!(
        dwelling
            .telemetry()
            .expect("telemetry")
            .bus_telemetry
            .iter()
            .any(|entry| entry.bus_id == hares_types::BusId(1)),
        "the topology must consume the scope and report the sub-bus"
    );
}

/// A bypass UPS is a pass-through device with no dispatch policy: an
/// actor-owning control mode is rejected at assembly, while an absent or
/// Manual control is accepted.
#[test]
fn bypass_battery_rejects_an_actor_owning_control() {
    let overrides = json!({
        "Battery": {
            "bypass_mode": true,
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 1.0,
                    "solar_only_charging": false,
                    "surplus_deadband_w": 0.0
                }
            }
        }
    });
    let err = Dwelling::from_config(config(&fixture("base-battery.xml"), Some(overrides), 10))
        .err()
        .expect("a bypass UPS with an actor-owning control must fail the build");
    assert!(
        err.to_string().contains("bypass"),
        "the error must name the bypass constraint, got: {err}"
    );
}

/// A bypass UPS with a Manual control builds and steps.
#[test]
fn bypass_battery_with_a_manual_control_builds() {
    let overrides = json!({
        "Battery": {
            "bypass_mode": true,
            "bms_mode": MANUAL_BMS_MODE,
            "bypass_efficiency": 0.98,
            "bypass_charge_limit_w": 0.0
        }
    });
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base-battery.xml"), Some(overrides), 10))
            .expect("a Manual bypass UPS must build");
    dwelling.step().expect("the bypass UPS must step");
}

/// The resolved model's entry for `name`, or a panic naming the miss.
fn resolved_equipment<'a>(
    dwelling: &'a Dwelling,
    name: &str,
) -> &'a hares_core::resolved::ResolvedEquipment {
    dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|eq| eq.name == name)
        .unwrap_or_else(|| panic!("resolved equipment '{name}' not found"))
}

/// The value of the resolved parameter `key` on the equipment `name`.
fn resolved_param(dwelling: &Dwelling, name: &str, key: &str) -> f64 {
    resolved_equipment(dwelling, name)
        .parameters
        .iter()
        .find(|param| param.name == key)
        .unwrap_or_else(|| panic!("'{name}' carries no resolved parameter '{key}'"))
        .value
}

/// The single front orientation of the PV equipment `name`.
fn pv_orientation(dwelling: &Dwelling, name: &str) -> hares_equipment::PvOrientation {
    let pv = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("PV equipment '{name}' not found"));
    let orientations = pv.pv_orientations();
    assert_eq!(
        orientations.len(),
        1,
        "'{name}' carries one front orientation, got {orientations:?}"
    );
    orientations[0]
}

/// The class and instance override layers compose per spec: the class layer
/// reaches every sibling, the instance layer reaches only its own unit, and
/// the two do not bleed into each other.
#[test]
fn pv_class_and_instance_overrides_layer_and_isolate_siblings() {
    let dwelling = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({
            "PV": {"capacity_w": 9000.0, "tilt_deg": 30.0},
            "PV #2": {"capacity_w": 3000.0, "azimuth_deg": 270.0},
        })),
        10,
    ))
    .expect("the layered PV overrides must build");

    assert_eq!(
        resolved_param(&dwelling, "PV #1", "nameplate_w"),
        9000.0,
        "PV #1 takes the class capacity"
    );
    assert_eq!(
        resolved_param(&dwelling, "PV #2", "nameplate_w"),
        3000.0,
        "PV #2 takes its instance capacity over the class layer"
    );

    let pv1 = pv_orientation(&dwelling, "PV #1");
    assert!(
        (pv1.tilt_deg - 30.0).abs() < 1e-9,
        "class tilt reaches PV #1"
    );
    assert!(
        (pv1.azimuth_deg - 180.0).abs() < 1e-9,
        "PV #1 keeps its own azimuth"
    );
    let pv2 = pv_orientation(&dwelling, "PV #2");
    assert!(
        (pv2.tilt_deg - 30.0).abs() < 1e-9,
        "class tilt reaches PV #2"
    );
    assert!(
        (pv2.azimuth_deg - 270.0).abs() < 1e-9,
        "the instance azimuth reaches PV #2 alone"
    );
}

/// An instance-layer orientation change drives the surface and roof passes
/// for that unit alone: a mismatched `PV #2` warns and detaches while `PV #1`
/// keeps its roof, and an explicit `null` attachment suppresses only `PV #2`'s
/// warning without releasing `PV #1`'s coverage.
#[test]
fn pv_instance_orientation_and_null_attachment_drive_surfaces_and_coverage() {
    let baseline =
        Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10)).expect("baseline builds");
    let (roof_boundary_id, pv1_capacity_w) = baseline
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "PV #1")
        .and_then(|eq| eq.pv_roof_attachments().first().copied())
        .expect("base-pv.xml auto-attaches PV #1 to Roof1");
    let roof_area_m2 = baseline
        .environment
        .surface_geometry()
        .iter()
        .find(|surface| surface.surface_id == roof_boundary_id)
        .expect("Roof1 has registered geometry")
        .area_m2;
    let pv1_only_coverage = pv1_capacity_w * hares_core::COLLECTOR_AREA_PER_W / roof_area_m2;

    let mut mismatched = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #2": {"tilt_deg": 45.0}})),
        10,
    ))
    .expect("an instance tilt outside Roof1's tolerance must build");
    let attached: Vec<String> = mismatched
        .equipment()
        .iter()
        .filter(|eq| !eq.pv_roof_attachments().is_empty())
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    assert_eq!(
        attached,
        vec!["PV #1".to_string()],
        "only PV #1 keeps its automatic roof attachment"
    );
    let warnings = build_warnings(&mut mismatched);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("PV #2") && w.contains("attaches to no roof")),
        "PV #2 must warn that it attaches to no roof: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w.contains("PV #1") && w.contains("attaches to no roof")),
        "PV #1 must not warn: {warnings:?}"
    );
    assert_eq!(
        mismatched.environment.pv_roof_coverage(roof_boundary_id),
        Some(pv1_only_coverage),
        "only PV #1's collector area shades Roof1"
    );

    let mut detached = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #2": {"tilt_deg": 45.0, "attached_boundary_id": null}})),
        10,
    ))
    .expect("an explicit null detaches PV #2 alone");
    assert!(
        detached
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "PV #2")
            .expect("PV #2 assembles")
            .pv_roof_attachments()
            .is_empty(),
        "the explicit null leaves PV #2 detached"
    );
    let warnings = build_warnings(&mut detached);
    assert!(
        !warnings
            .iter()
            .any(|w| w.contains("PV #2") && w.contains("attaches to no roof")),
        "an explicitly detached PV #2 must not warn: {warnings:?}"
    );
    assert_eq!(
        detached.environment.pv_roof_coverage(roof_boundary_id),
        Some(pv1_only_coverage),
        "PV #2's detachment leaves exactly PV #1's coverage"
    );
}

/// A second battery added through the blueprint joins under canonical
/// `Battery #1`/`Battery #2` names before the battery-control pass runs, so an
/// instance-qualified control reaches the added spec even though it joined
/// with its own name; an instance power override reaches one battery, and
/// clearing one battery's control with a terminal `null` fails the build
/// naming that battery.
#[test]
fn blueprint_added_second_battery_accepts_class_and_instance_control() {
    fn add_second_battery(blueprint: &mut hares_core::dwelling::DwellingBlueprintBuilder) {
        let original = blueprint
            .remove_equipment("Battery")
            .expect("the battery is available");
        let mut second = original.clone();
        second.instance_name = Some("House Battery".to_string());
        // A blueprint-added spec has no HPXML SystemIdentifier of its own;
        // the clone must not carry the original's duplicate id.
        second.system_id = None;
        blueprint
            .add_equipment_spec(original)
            .expect("the original battery rejoins");
        blueprint
            .add_equipment_spec(second)
            .expect("the added battery joins with a distinct instance name");
    }

    // Control is declared only by canonical instance key: the added battery
    // must be named `Battery #2` before this pass reads it, and the original
    // `Battery #1`.
    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-battery.xml"),
        Some(json!({
            "Battery": {"max_charge_w": 4000.0},
            "Battery #1": {"bms_mode": "Manual"},
            "Battery #2": {"bms_mode": "Manual", "max_charge_w": 2500.0},
        })),
        10,
    ))
    .expect("the two-battery blueprint plans");
    add_second_battery(&mut blueprint);
    let dwelling = blueprint.build().expect("two controlled batteries build");
    assert_eq!(
        resolved_param(&dwelling, "Battery #1", "power_capacity_w"),
        4000.0,
        "the class power reaches Battery #1"
    );
    assert_eq!(
        resolved_param(&dwelling, "Battery #2", "power_capacity_w"),
        2500.0,
        "the instance power overrides Battery #2"
    );

    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-battery.xml"),
        Some(json!({
            "Battery #1": {"bms_mode": "Manual"},
            "Battery #2": {"bms_mode": null},
        })),
        10,
    ))
    .expect("the two-battery blueprint plans");
    add_second_battery(&mut blueprint);
    let err = blueprint
        .build()
        .err()
        .expect("the battery whose control is cleared must fail the build");
    let message = err.to_string();
    assert!(
        message.contains("Battery #2") && message.contains("no control is declared"),
        "the error must name the uncontrolled instance and its missing control, got: {message}"
    );
}

/// A custom single-instance name is its own override layer above the class:
/// `Garage Battery` composes over the `Battery` class layer for one spec.
#[test]
fn blueprint_custom_single_instance_name_layers_over_its_class() {
    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-battery.xml"),
        Some(json!({
            "Battery": {"bms_mode": "Manual", "max_charge_w": 4000.0},
            "Garage Battery": {"max_charge_w": 2500.0},
        })),
        10,
    ))
    .expect("the blueprint plans");
    let mut battery = blueprint
        .remove_equipment("Battery")
        .expect("the battery is available");
    battery.instance_name = Some("Garage Battery".to_string());
    blueprint
        .add_equipment_spec(battery)
        .expect("the renamed battery rejoins");
    let dwelling = blueprint
        .build()
        .expect("a custom single-instance name builds");
    assert_eq!(
        resolved_param(&dwelling, "Garage Battery", "power_capacity_w"),
        2500.0,
        "the instance layer must win over the class layer for a custom name"
    );
}

/// A blueprint that removes `PV #1` leaves `PV #2` targetable by its actual
/// instance name (matched by effective name, not a presumed ordinal) and
/// makes `PV #1` an unknown key.
#[test]
fn removed_first_pv_leaves_the_survivor_targetable_by_its_instance_name() {
    let build =
        |overrides: Value| {
            let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(
                config(&fixture("base-pv.xml"), Some(overrides), 10),
            )
            .expect("the PV blueprint plans");
            blueprint
                .remove_equipment("PV #1")
                .expect("PV #1 is available");
            blueprint.build()
        };

    let dwelling = build(json!({"PV #2": {"capacity_w": 2500.0}}))
        .expect("the surviving PV #2 is targetable by its instance name");
    assert_eq!(
        resolved_param(&dwelling, "PV #2", "nameplate_w"),
        2500.0,
        "the instance override reaches the non-contiguous survivor"
    );

    let err = build(json!({"PV #1": {"capacity_w": 2500.0}}))
        .err()
        .expect("PV #1 no longer names any equipment");
    assert!(
        err.to_string()
            .contains("unknown equipment override key 'PV #1'"),
        "the error must name the unknown key, got: {err}"
    );
}

/// Assembled target validation fails closed: an unknown instance ordinal lists
/// the overridable names, a reserved `equipment_id` on an instance names the
/// instance and its source, and a spec named after a reserved or another
/// class's key is rejected rather than silently shadowed.
#[test]
fn unknown_reserved_and_colliding_instance_overrides_fail_before_construction() {
    let err = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #3": {"capacity_w": 1000.0}})),
        10,
    ))
    .err()
    .expect("PV #3 does not exist");
    let message = err.to_string();
    assert!(
        message.contains("unknown equipment override key 'PV #3'"),
        "the error must name the unknown key, got: {message}"
    );
    assert!(
        message.contains("PV, PV #1, PV #2"),
        "the error must list the sorted, deduplicated overridable names, got: {message}"
    );

    let err = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV #2": {"equipment_id": 99}})),
        10,
    ))
    .err()
    .expect("equipment_id is reserved");
    let message = err.to_string();
    assert!(
        message.contains("PV #2") && message.contains("equipment_id"),
        "the error must name the instance and the reserved key, got: {message}"
    );

    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-battery.xml"),
        Some(json!({"all": {"bms_mode": "Manual"}})),
        10,
    ))
    .expect("the blueprint plans");
    let mut battery = blueprint
        .remove_equipment("Battery")
        .expect("the battery is available");
    battery.instance_name = Some("all".to_string());
    blueprint
        .add_equipment_spec(battery)
        .expect("the renamed battery rejoins");
    let err = blueprint
        .build()
        .err()
        .expect("a reserved-name collision fails closed");
    assert!(
        err.to_string().contains("reserved override key"),
        "the error must name the reserved-key collision, got: {err}"
    );

    let mut blueprint = hares_core::dwelling::DwellingBlueprintBuilder::from_config(config(
        &fixture("base-pv-battery.xml"),
        Some(json!({
            "Battery": {"bms_mode": "Manual"},
            "PV": {},
        })),
        10,
    ))
    .expect("the blueprint plans");
    let mut battery = blueprint
        .remove_equipment("Battery")
        .expect("the battery is available");
    battery.instance_name = Some("PV".to_string());
    blueprint
        .add_equipment_spec(battery)
        .expect("the renamed battery rejoins");
    let err = blueprint
        .build()
        .err()
        .expect("a cross-class collision fails closed");
    assert!(
        err.to_string()
            .contains("ambiguous across multiple targets"),
        "the error must name the ambiguity, got: {err}"
    );
}

/// A PV whose `mount_location` override moves it off the roof detaches from
/// every roof with no shading and no attachment warning; an explicit `roof`
/// override attaches it again.
#[test]
fn pv_mount_location_override_switches_between_roof_and_ground() {
    let roof = Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10))
        .expect("the roof-mounted baseline builds");
    assert!(
        roof.equipment()
            .iter()
            .any(|eq| !eq.pv_roof_attachments().is_empty()),
        "the baseline PV attaches to the roof"
    );

    let mut ground = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"mount_location": "ground"}})),
        10,
    ))
    .expect("a ground-mounted PV builds");
    assert!(
        ground
            .equipment()
            .iter()
            .all(|eq| eq.pv_roof_attachments().is_empty()),
        "the ground mount detaches every array"
    );
    assert!(
        !build_warnings(&mut ground)
            .iter()
            .any(|message| message.contains("attaches to no roof")),
        "a ground mount must not warn that it attaches to no roof"
    );

    let ground_dir = tempfile::tempdir().expect("temp dir for the ground-mounted HPXML");
    let ground_path = ground_dir.path().join("ground-pv.xml");
    let ground_xml = std::fs::read_to_string(fixture("base-pv.xml"))
        .expect("the base PV fixture reads")
        .replace("<Location>roof</Location>", "<Location>ground</Location>");
    std::fs::write(&ground_path, ground_xml).expect("the ground-mounted HPXML writes");
    let back = Dwelling::from_config(config(
        &ground_path,
        Some(json!({"PV": {"mount_location": "roof"}})),
        10,
    ))
    .expect("an HPXML ground mount overridden back to roof builds");
    assert!(
        back.equipment()
            .iter()
            .any(|eq| !eq.pv_roof_attachments().is_empty()),
        "an explicit roof override re-enables attachment for an HPXML ground mount"
    );
}

/// A non-roof mount paired with an explicit roof attachment is a
/// contradiction: the build fails naming the mount location, the attachment,
/// and both remedies.
#[test]
fn pv_non_roof_mount_with_a_roof_attachment_is_a_contradiction() {
    let baseline = Dwelling::from_config(config(&fixture("base-pv.xml"), None, 10))
        .expect("the baseline builds");
    let roof_id = baseline
        .equipment()
        .iter()
        .flat_map(|eq| eq.pv_roof_attachments())
        .map(|(boundary_id, _)| boundary_id)
        .next()
        .expect("the baseline PV attaches to the roof");

    for location in ["ground", "other"] {
        let err = Dwelling::from_config(config(
            &fixture("base-pv.xml"),
            Some(json!({"PV": {"mount_location": location, "attached_boundary_id": roof_id}})),
            10,
        ))
        .err()
        .expect("a non-roof mount with a roof attachment must fail the build");
        let message = err.to_string();
        assert!(
            message.contains("mount_location")
                && message.contains("attached_boundary_id")
                && message.contains(location),
            "the error names the contradiction and both remedies, got: {message}"
        );
    }
}

/// A `mount_location: null` override fails closed rather than silently
/// reverting a ground-mounted array to roof attachment.
#[test]
fn pv_mount_location_null_fails_the_build() {
    let err = Dwelling::from_config(config(
        &fixture("base-pv.xml"),
        Some(json!({"PV": {"mount_location": null}})),
        10,
    ))
    .err()
    .expect("a null mount_location must fail the build");
    let message = err.to_string();
    assert!(
        message.contains("mount_location") || message.contains("PV"),
        "the error names the mount location or the PV config, got: {message}"
    );
}

/// A hybrid battery's nested `dc_pv` mount location governs its array's roof
/// attachment: `ground` detaches it with no warning, and a non-roof mount
/// with an explicit roof attachment fails closed.
#[test]
fn hybrid_battery_dc_pv_ground_mount_detaches_and_contradiction_fails() {
    let hybrid = |mount_location: Option<&str>, attached_boundary_id: Option<u32>| {
        let mut dc_pv = serde_json::Map::new();
        dc_pv.insert("capacity_w".to_string(), json!(4000.0));
        dc_pv.insert("tilt_deg".to_string(), json!(20.0));
        dc_pv.insert("azimuth_deg".to_string(), json!(180.0));
        if let Some(location) = mount_location {
            dc_pv.insert("mount_location".to_string(), json!(location));
        }
        if let Some(boundary_id) = attached_boundary_id {
            dc_pv.insert("attached_boundary_id".to_string(), json!(boundary_id));
        }
        Dwelling::from_config(config(
            &fixture("base-battery.xml"),
            Some(json!({
                "Battery": {
                    "bms_mode": "\"Manual\"",
                    "dc_pv": dc_pv,
                    "inverter_ac_limit_w": 5000.0,
                }
            })),
            10,
        ))
    };

    let baseline = hybrid(None, None).expect("the roof-mounted hybrid builds");
    let roof_id = baseline
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .and_then(|eq| eq.pv_roof_attachments().first().copied())
        .map(|(boundary_id, _)| boundary_id)
        .expect("the hybrid array attaches to the roof");

    let mut ground = hybrid(Some("ground"), None).expect("a ground-mounted hybrid builds");
    assert!(
        ground
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Battery")
            .expect("the battery assembles")
            .pv_roof_attachments()
            .is_empty(),
        "the ground mount detaches the hybrid array"
    );
    assert!(
        !build_warnings(&mut ground)
            .iter()
            .any(|message| message.contains("attaches to no roof")),
        "a ground-mounted hybrid array must not warn"
    );

    let err = hybrid(Some("ground"), Some(roof_id))
        .err()
        .expect("a ground mount with a roof attachment must fail the build");
    let message = err.to_string();
    assert!(
        message.contains("mount_location") && message.contains("attached_boundary_id"),
        "the error names the contradiction, got: {message}"
    );
}

// --- Shared blower design airflow resolution through assembled Dwellings ---

/// Force `name` into `mode` through the production control surface and step
/// the dwelling once, returning the equipment's published fan power [W].
fn forced_fan_power_w(dwelling: &mut Dwelling, name: &str, mode: OperatingMode) -> f64 {
    dwelling
        .apply_control_validated(name, ControlSignal::ModeOverride { mode }, None)
        .unwrap_or_else(|err| panic!("{name} accepts a mode override: {err}"));
    dwelling.step().expect("the dwelling steps");
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries '{name}'"))
        .telemetry()
        .get(tk::FAN_KW)
        .unwrap_or_else(|| panic!("'{name}' publishes fan power"))
}

fn heat_pump_xml(
    id: &str,
    heating_capacity_btuh: Option<f64>,
    cooling_capacity_btuh: f64,
    fraction: f64,
    fan_power_w: f64,
) -> String {
    let heating_capacity = heating_capacity_btuh
        .map(|value| format!("<HeatingCapacity>{value}</HeatingCapacity>"))
        .unwrap_or_default();
    format!(
        r#"<HeatPump>
             <SystemIdentifier id="{id}"/>
             <HeatPumpType>air-to-air</HeatPumpType>
             <HeatPumpFuel>electricity</HeatPumpFuel>
             {heating_capacity}
             <CoolingCapacity>{cooling_capacity_btuh}</CoolingCapacity>
             <CompressorType>single stage</CompressorType>
             <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
             <SensibleHeatFraction>0.73</SensibleHeatFraction>
             <BackupType>integrated</BackupType>
             <BackupSystemFuel>electricity</BackupSystemFuel>
             <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
             <BackupHeatingCapacity>120000.0</BackupHeatingCapacity>
             <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
             <FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>
             <extension><FanPowerWatts>{fan_power_w}</FanPowerWatts></extension>
           </HeatPump>"#
    )
}

fn single_heat_pump_hpxml(
    heating_capacity_btuh: Option<f64>,
    cooling_capacity_btuh: f64,
    fan_power_w: f64,
) -> String {
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>{}"#,
            heat_pump_xml(
                "HeatPump1",
                heating_capacity_btuh,
                cooling_capacity_btuh,
                1.0,
                fan_power_w
            )
        ),
        68.0,
        78.0,
    ))
}

fn furnace_xml(
    id: &str,
    distribution: Option<&str>,
    fraction: f64,
    airflow_cfm: f64,
    fan_power_w: f64,
) -> String {
    let distribution = distribution
        .map(|id| format!(r#"<DistributionSystem idref="{id}"/>"#))
        .unwrap_or_default();
    format!(
        r#"<HeatingSystem>
             <SystemIdentifier id="{id}"/>
             {distribution}
             <HeatingSystemType><Furnace/></HeatingSystemType>
             <HeatingSystemFuel>natural gas</HeatingSystemFuel>
             <HeatingCapacity>30000.0</HeatingCapacity>
             <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
             <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
             <extension>
               <HeatingAirflowCFM>{airflow_cfm}</HeatingAirflowCFM>
               <FanPowerWattsPerCFM>{}</FanPowerWattsPerCFM>
             </extension>
           </HeatingSystem>"#,
        fan_power_w / airflow_cfm
    )
}

fn central_ac_xml(
    id: &str,
    distribution: Option<&str>,
    fraction: f64,
    airflow_cfm: f64,
    capacity_btuh: f64,
) -> String {
    let distribution = distribution
        .map(|id| format!(r#"<DistributionSystem idref="{id}"/>"#))
        .unwrap_or_default();
    format!(
        r#"<CoolingSystem>
             <SystemIdentifier id="{id}"/>
             {distribution}
             <CoolingSystemType>central air conditioner</CoolingSystemType>
             <CoolingSystemFuel>electricity</CoolingSystemFuel>
             <CoolingCapacity>{capacity_btuh}</CoolingCapacity>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>15.0</Value></AnnualCoolingEfficiency>
             <FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>
             <extension><CoolingAirflowCFM>{airflow_cfm}</CoolingAirflowCFM></extension>
           </CoolingSystem>"#
    )
}

fn furnace_and_ac_hpxml(
    furnace_distribution: Option<&str>,
    ac_distribution: Option<&str>,
    furnace_airflow_cfm: f64,
    ac_airflow_cfm: f64,
) -> String {
    let furnace = furnace_xml(
        "Furnace1",
        furnace_distribution,
        1.0,
        furnace_airflow_cfm,
        400.0,
    );
    let ac = central_ac_xml("AC1", ac_distribution, 1.0, ac_airflow_cfm, 60000.0);
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="Furnace1"/>
                 <PrimaryCoolingSystem idref="AC1"/>
               </PrimarySystems>{furnace}{ac}"#
        ),
        68.0,
        78.0,
    ))
}

#[test]
fn paired_heat_pump_resolves_shared_design_airflow_and_preserves_explicit_override() {
    let heat_w = 12_000.0 / hares_physics::constants::BTU_PER_HR_PER_W;
    let hpxml = single_heat_pump_hpxml(Some(12_000.0), 24_000.0, 400.0);

    let (_dir, mut paired) = hvac_assembled::build(&hpxml, 15.0);
    let fan_w = forced_fan_power_w(&mut paired, "ASHP Heater", OperatingMode::HeatingHP);
    assert!(
        (fan_w - 100.0).abs() < 1e-6,
        "the heater must run against the cooler's larger shared design airflow: \
         expected 100 W, got {fan_w} W"
    );

    let own_max = heat_w
        * (400.0 * hares_physics::constants::CFM_TO_M3_S / hares_physics::constants::W_PER_TON);
    let override_root = json!({"ASHP Heater": {"design_airflow_m3_s": own_max}});
    let (_override_dir, mut explicit) =
        hvac_assembled::build_with_overrides(&hpxml, 15.0, override_root);
    let fan_w = forced_fan_power_w(&mut explicit, "ASHP Heater", OperatingMode::HeatingHP);
    assert!(
        (fan_w - 400.0).abs() < 1e-6,
        "an explicit design airflow must preserve the heater's linear driven fan: \
         expected 400 W, got {fan_w} W"
    );
}

#[test]
fn paired_heat_pump_design_airflow_tracks_post_override_capacity() {
    let hpxml = single_heat_pump_hpxml(Some(12_000.0), 12_000.0, 400.0);
    let (_dir, mut baseline) = hvac_assembled::build(&hpxml, 15.0);
    let baseline_fan = forced_fan_power_w(&mut baseline, "ASHP Heater", OperatingMode::HeatingHP);
    assert!(
        (baseline_fan - 400.0).abs() < 1e-6,
        "equal capacities keep the heater at its own design point: got {baseline_fan} W"
    );

    let cooler_w = 24_000.0 / hares_physics::constants::BTU_PER_HR_PER_W;
    let overrides = json!({"ASHP Cooler": {"cooling_capacity_w": cooler_w}});
    let (_override_dir, mut overridden) =
        hvac_assembled::build_with_overrides(&hpxml, 15.0, overrides);
    let fan_w = forced_fan_power_w(&mut overridden, "ASHP Heater", OperatingMode::HeatingHP);
    assert!(
        (fan_w - 100.0).abs() < 1e-6,
        "the shared design airflow must resolve after the cooling capacity override: \
         expected 100 W, got {fan_w} W"
    );
}

#[test]
fn paired_heat_pump_design_airflow_resolves_after_autosizing() {
    let hpxml = single_heat_pump_hpxml(None, 24_000.0, 400.0);
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 15.0);
    let heat_w = resolved_param(&dwelling, "ASHP Heater", "rated_capacity_w");
    let cool_w = resolved_param(&dwelling, "ASHP Cooler", "rated_capacity_w");
    let shared_ratio = heat_w / heat_w.max(cool_w);
    let expected_fan_w = 400.0 * shared_ratio * shared_ratio;
    let fan_w = forced_fan_power_w(&mut dwelling, "ASHP Heater", OperatingMode::HeatingHP);
    assert!(
        (fan_w - expected_fan_w).abs() < 1e-6,
        "an autosized heat pump's shared design airflow must use the final capacities: \
         expected {expected_fan_w} W, got {fan_w} W"
    );
}

#[test]
fn furnace_and_central_ac_share_design_airflow_only_through_distribution_idref() {
    let paired_hpxml = furnace_and_ac_hpxml(Some("DIST1"), Some("DIST1"), 1000.0, 2000.0);
    let economizer_override = json!({
        "Air Conditioner": {
            "economizer": {
                "changeover_setpoint_c": 10.0,
                "damper": {
                    "minimum_oa_flow_m3_s": 0.0,
                    "design_oa_flow_m3_s": 10.0
                }
            }
        }
    });
    let (_paired_dir, mut paired) =
        hvac_assembled::build_with_overrides(&paired_hpxml, 15.0, economizer_override);
    let paired_fan = forced_fan_power_w(&mut paired, "Gas Furnace", OperatingMode::Heating);
    assert!(
        (paired_fan - 100.0).abs() < 1e-6,
        "the furnace must share the larger central AC design airflow and ignore backup capacity \
         and economizer OA flow: expected 100 W, got {paired_fan} W"
    );

    let unpaired_hpxml = furnace_and_ac_hpxml(None, None, 1000.0, 2000.0);
    let (_unpaired_dir, mut unpaired) = hvac_assembled::build(&unpaired_hpxml, 15.0);
    let unpaired_fan = forced_fan_power_w(&mut unpaired, "Gas Furnace", OperatingMode::Heating);
    assert!(
        (unpaired_fan - 400.0).abs() < 1e-6,
        "without a shared distribution reference the furnace keeps its own design airflow: \
         expected 400 W, got {unpaired_fan} W"
    );
}

#[test]
fn two_heat_pumps_in_one_zone_resolve_independent_design_airflows() {
    let hpxml = hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        &format!(
            r#"<PrimarySystems>
                 <PrimaryHeatingSystem idref="HeatPump1"/>
                 <PrimaryCoolingSystem idref="HeatPump1"/>
               </PrimarySystems>{}{}"#,
            heat_pump_xml("HeatPump1", Some(12_000.0), 24_000.0, 0.5, 400.0),
            heat_pump_xml("HeatPump2", Some(24_000.0), 36_000.0, 0.5, 400.0),
        ),
        68.0,
        78.0,
    ));
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 15.0);
    let heater_fan_and_plr =
        |dwelling: &mut Dwelling, name: &str, other: &str, mode: OperatingMode| -> (f64, f64) {
            for (target, mode) in [(name, mode), (other, OperatingMode::Off)] {
                dwelling
                    .apply_control_validated(target, ControlSignal::ModeOverride { mode }, None)
                    .unwrap_or_else(|err| panic!("{target} accepts mode {mode:?}: {err}"));
                dwelling
                    .apply_control_validated(
                        target,
                        ControlSignal::ThermalSetpoint {
                            heating_setpoint_c: Some(30.0),
                            cooling_setpoint_c: Some(35.0),
                            deadband_c: None,
                        },
                        None,
                    )
                    .unwrap_or_else(|err| panic!("{target} accepts setpoint: {err}"));
            }
            dwelling.step().expect("the dwelling steps");
            let eq = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == name)
                .unwrap_or_else(|| panic!("the dwelling carries '{name}'"));
            (
                eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0),
                eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap_or(0.0),
            )
        };
    let (first_fan, first_plr) = heater_fan_and_plr(
        &mut dwelling,
        "ASHP Heater #1",
        "ASHP Heater #2",
        OperatingMode::HeatingHP,
    );
    assert!(
        first_plr > 0.0,
        "fixture: the first heat pump must carry a positive load request"
    );
    let expected_first = 400.0 * (12.0 / 24.0) * (12.0 / 24.0) * first_plr;
    assert!(
        (first_fan - expected_first).abs() < 1e-5,
        "the first heat pump must not inherit the second heat pump's design airflow: \
         expected {expected_first} W, got {first_fan} W"
    );

    let (second_fan, second_plr) = heater_fan_and_plr(
        &mut dwelling,
        "ASHP Heater #2",
        "ASHP Heater #1",
        OperatingMode::HeatingHP,
    );
    assert!(
        second_plr > 0.0,
        "fixture: the second heat pump must carry a positive load request"
    );
    let expected_second = 400.0 * (24.0 / 36.0) * (24.0 / 36.0) * second_plr;
    assert!(
        (second_fan - expected_second).abs() < 1e-5,
        "the second heat pump must not inherit the first heat pump's design airflow: \
         expected {expected_second} W, got {second_fan} W"
    );
}

#[test]
fn two_furnace_and_ac_pairs_in_one_zone_resolve_independent_design_airflows() {
    let furnace1 = furnace_xml("Furnace1", Some("DIST1"), 0.5, 1000.0, 400.0);
    let furnace2 = furnace_xml("Furnace2", Some("DIST2"), 0.5, 1000.0, 400.0);
    let ac1 = central_ac_xml("AC1", Some("DIST1"), 0.5, 2000.0, 60000.0);
    let ac2 = central_ac_xml("AC2", Some("DIST2"), 0.5, 3000.0, 90000.0);
    let hpxml = hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        &format!(
            r#"<PrimarySystems><PrimaryHeatingSystem idref="Furnace1"/><PrimaryCoolingSystem idref="AC1"/></PrimarySystems>{furnace1}{furnace2}{ac1}{ac2}"#
        ),
        68.0,
        78.0,
    ));
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 15.0);
    let furnace_fan_and_duty = |dwelling: &mut Dwelling, name: &str, other: &str| -> (f64, f64) {
        for (target, mode) in [(name, OperatingMode::Heating), (other, OperatingMode::Off)] {
            dwelling
                .apply_control_validated(target, ControlSignal::ModeOverride { mode }, None)
                .unwrap_or_else(|err| panic!("{target} accepts mode {mode:?}: {err}"));
            dwelling
                .apply_control_validated(
                    target,
                    ControlSignal::ThermalSetpoint {
                        heating_setpoint_c: Some(30.0),
                        cooling_setpoint_c: Some(35.0),
                        deadband_c: None,
                    },
                    None,
                )
                .unwrap_or_else(|err| panic!("{target} accepts setpoint: {err}"));
        }
        dwelling.step().expect("the dwelling steps");
        let eq = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == name)
            .unwrap_or_else(|| panic!("the dwelling carries '{name}'"));
        (
            eq.telemetry().get(tk::FAN_KW).unwrap_or(0.0),
            eq.telemetry().get(tk::DUTY_CYCLE).unwrap_or(0.0),
        )
    };
    let (first_fan, first_duty) =
        furnace_fan_and_duty(&mut dwelling, "Gas Furnace #1", "Gas Furnace #2");
    assert!(
        first_duty > 0.0,
        "fixture: the first furnace must carry a positive duty"
    );
    let expected_first = 400.0 * (1000.0 / 2000.0) * (1000.0 / 2000.0) * first_duty;
    assert!(
        (first_fan - expected_first).abs() < 1e-6,
        "the first furnace must use its own pair's design airflow: expected {expected_first}, got {first_fan}"
    );

    let (second_fan, second_duty) =
        furnace_fan_and_duty(&mut dwelling, "Gas Furnace #2", "Gas Furnace #1");
    assert!(
        second_duty > 0.0,
        "fixture: the second furnace must carry a positive duty"
    );
    let expected_second = 400.0 * (1000.0 / 3000.0) * (1000.0 / 3000.0) * second_duty;
    assert!(
        (second_fan - expected_second).abs() < 1e-6,
        "the second furnace must use its own pair's design airflow: expected {expected_second}, got {second_fan}"
    );
}
