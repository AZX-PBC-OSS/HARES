//! A 22 kW HPXML `ElectricVehicleCharger` reaches the dwelling's real
//! charging path end to end.
//!
//! The HPXML resolver validates `ChargingPower` against the shared
//! `hares_equipment` AC envelope and emits the rating verbatim; these tests
//! prove that rating survives the real composition (`Dwelling::from_config`
//! -> equipment `init` -> the auto-registered driver's first charging step)
//! rather than only the resolver's own unit tests. They also prove the
//! dwelling-level override merge reaches the initialized EV: an in-envelope
//! override is honored unclamped and an out-of-envelope override fails the
//! build.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingBlueprint, DwellingConfig};

/// The run length and 15-minute step budget. Three days matches the
/// driver's daily-event roll: a single day may legitimately be a
/// non-driving day, and the first charging step is asserted wherever it
/// falls in the window.
const RUN_HOURS: i64 = 72;
const MAX_CHARGE_STEPS: usize = (RUN_HOURS * 4) as usize;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The base sample patched with a 22 kW L2 `ElectricVehicleCharger`. The
/// EV is injected before `</Systems>` so the fixture's own building
/// definition stays the source of geometry, envelope, weather and
/// schedules.
const EV_BLOCK: &str = r#"
        <Vehicles>
          <Vehicle>
            <SystemIdentifier id='Vehicle1'/>
            <VehicleType>
              <BatteryElectricVehicle>
                <Battery>
                  <NominalCapacity>
                    <Units>kWh</Units>
                    <Value>60.0</Value>
                  </NominalCapacity>
                </Battery>
                <ConnectedCharger idref='EVCharger1'/>
              </BatteryElectricVehicle>
            </VehicleType>
          </Vehicle>
        </Vehicles>
        <ElectricVehicleChargers>
          <ElectricVehicleCharger>
            <SystemIdentifier id='EVCharger1'/>
            <ChargingLevel>2</ChargingLevel>
            <ChargingPower>22000.0</ChargingPower>
          </ElectricVehicleCharger>
        </ElectricVehicleChargers>
"#;

/// An EV `PlugLoad`: the published flat-load form of an EV. Its annual
/// energy selects the larger size tier (11.5 kW), so it is distinguishable
/// from the 22 kW detailed charger above.
const EV_PLUG_LOAD_BLOCK: &str = r#"
        <PlugLoad>
          <SystemIdentifier id='PlugLoadEV'/>
          <PlugLoadType>electric vehicle charging</PlugLoadType>
          <Load>
            <Units>kWh/year</Units>
            <Value>1500.0</Value>
          </Load>
        </PlugLoad>
"#;

fn config(hpxml: &Path, overrides: Option<Value>) -> DwellingConfig {
    let start_time = FixedOffset::west_opt(7 * 3600)
        .expect("valid fixture offset")
        .with_ymd_and_hms(2023, 7, 15, 0, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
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
                duration: Duration::hours(RUN_HOURS),
                time_res: Duration::seconds(900),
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

/// Write the base sample with the 22 kW EV injected and build it through the
/// real production entry point. The temp dir outlives the read because
/// `from_config` parses the document during the build.
fn build_dwelling(overrides: Option<Value>) -> Result<Dwelling, hares_types::HaresError> {
    let base_path = project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let xml = std::fs::read_to_string(&base_path).expect("the base sample must be readable");
    let patched = xml.replace("</Systems>", &format!("{EV_BLOCK}</Systems>"));
    assert_ne!(xml, patched, "the base sample must carry a Systems block");

    let dir = tempfile::tempdir().expect("temp dir for the patched sample");
    let hpxml_path = dir.path().join("base-ev.xml");
    std::fs::write(&hpxml_path, &patched).expect("the patched sample must be writable");
    Dwelling::from_config(config(&hpxml_path, overrides))
}

/// Write the base sample with both published EV forms injected (the 22 kW
/// detailed charger and an EV `PlugLoad`, so one document declares both)
/// into `dir`, returning the written path.
fn write_both_ev_forms_hpxml(dir: &Path) -> PathBuf {
    let base_path = project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let xml = std::fs::read_to_string(&base_path).expect("the base sample must be readable");
    let with_charger = xml.replace("</Systems>", &format!("{EV_BLOCK}</Systems>"));
    let patched =
        with_charger.replace("</MiscLoads>", &format!("{EV_PLUG_LOAD_BLOCK}</MiscLoads>"));
    assert_ne!(
        xml, patched,
        "the base sample must carry Systems and MiscLoads blocks"
    );
    let hpxml_path = dir.join("base-both-ev.xml");
    std::fs::write(&hpxml_path, &patched).expect("the patched sample must be writable");
    hpxml_path
}

/// Build the both-EV-forms document through the real production entry point.
fn build_dwelling_with_both_ev_forms(
    overrides: Option<Value>,
) -> Result<Dwelling, hares_types::HaresError> {
    let dir = tempfile::tempdir().expect("temp dir for the patched sample");
    let hpxml_path = write_both_ev_forms_hpxml(dir.path());
    Dwelling::from_config(config(&hpxml_path, overrides))
}

/// The dwelling's registered actor names, read from the published actor
/// telemetry after a step (the observation surface a caller sees).
fn actor_names(dwelling: &Dwelling) -> Vec<String> {
    dwelling
        .telemetry()
        .expect("telemetry")
        .actor_telemetry
        .keys()
        .cloned()
        .collect()
}

fn equipment_by_name<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .map(Box::as_ref)
        .unwrap_or_else(|| panic!("equipment '{name}' must assemble"))
}

fn resolved_parameter(eq: &dyn hares_equipment::Equipment, name: &str) -> f64 {
    eq.resolved_parameters()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} is a resolved parameter"))
        .value
}

/// The equipment's net electric draw [W] for the current step: positive
/// while charging, negative while discharging.
fn equipment_net_power_w(dwelling: &Dwelling, name: &str) -> f64 {
    equipment_by_name(dwelling, name)
        .core_output()
        .flows
        .electric_w
        .map(|p| p.net_consumption_w())
        .expect("the equipment publishes an electric flow every step")
}

fn ev(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    equipment_by_name(dwelling, "EV")
}

fn ev_resolved_parameter(dwelling: &Dwelling, name: &str) -> f64 {
    resolved_parameter(ev(dwelling), name)
}

fn ev_net_power_w(dwelling: &Dwelling) -> f64 {
    equipment_net_power_w(dwelling, "EV")
}

/// Step until the EV first draws positive power, returning that draw. Panics
/// with the observed power trace when the vehicle never charges.
fn first_charging_step_w(dwelling: &mut Dwelling, steps: usize) -> f64 {
    let mut trace = Vec::with_capacity(steps);
    for _ in 0..steps {
        dwelling.step().expect("the wired run steps");
        let power_w = ev_net_power_w(dwelling);
        trace.push(power_w);
        if power_w > 0.0 {
            return power_w;
        }
    }
    panic!("the EV never charged over {steps} steps; net draw trace: {trace:?}");
}

/// An HPXML 22 kW `ElectricVehicleCharger` builds through `Dwelling::from_config`,
/// reports its rating unclamped in `resolved_parameters()`, and charges at
/// exactly 22,000 W on its first charging step.
#[test]
fn hpxml_22kw_electric_vehicle_charges_at_rated_power() {
    let mut dwelling = build_dwelling(None).expect("the 22 kW HPXML EV dwelling must build");

    assert!(
        (ev_resolved_parameter(&dwelling, "max_charging_power_w") - 22_000.0).abs() < 1e-9,
        "the initialized EV must report its 22,000 W rating"
    );

    let first_charge_w = first_charging_step_w(&mut dwelling, MAX_CHARGE_STEPS);
    assert!(
        (first_charge_w - 22_000.0).abs() < 1e-6,
        "the first charging step must draw the 22,000 W rating, got {first_charge_w} W"
    );
}

/// An explicit dwelling-level override reaches the initialized EV: an
/// in-envelope 15 kW rating is honored unclamped (the removed level band
/// would have rewritten an L2 15 kW to 11.5 kW) and the EV charges at it.
#[test]
fn hpxml_ev_override_is_honored_unclamped() {
    let mut dwelling = build_dwelling(Some(json!({"EV": {"max_charging_power_w": 15_000.0}})))
        .expect("the 15 kW EV override must build");

    assert!(
        (ev_resolved_parameter(&dwelling, "max_charging_power_w") - 15_000.0).abs() < 1e-9,
        "the override must reach the initialized EV unclamped"
    );

    let first_charge_w = first_charging_step_w(&mut dwelling, MAX_CHARGE_STEPS);
    assert!(
        (first_charge_w - 15_000.0).abs() < 1e-6,
        "the overridden EV must charge at 15,000 W, got {first_charge_w} W"
    );
}

/// A document declaring both published EV forms assembles two independent
/// EVs, not one. Unlike upstream OpenStudio-HPXML, which keeps the EV plug
/// load and ignores the detailed vehicle when both appear, HARES
/// deliberately preserves both names (`EV` and `Electric Vehicle`) with
/// distinct equipment ids, each carrying its own rating and driver actor.
#[test]
fn hpxml_combined_charger_and_ev_plug_load_assemble_two_independent_evs() {
    let mut dwelling =
        build_dwelling_with_both_ev_forms(None).expect("a document with both EV forms must build");

    let detailed = equipment_by_name(&dwelling, "EV");
    let plug_load = equipment_by_name(&dwelling, "Electric Vehicle");

    assert_ne!(
        detailed.descriptor().id,
        plug_load.descriptor().id,
        "the two EV forms must have distinct equipment ids"
    );
    assert!(
        (resolved_parameter(detailed, "max_charging_power_w") - 22_000.0).abs() < 1e-9,
        "the detailed charger must keep its 22,000 W rating"
    );
    assert!(
        (resolved_parameter(plug_load, "max_charging_power_w") - 11_500.0).abs() < 1e-9,
        "the EV plug load must keep its larger size-tier 11,500 W rating"
    );

    // Both step and charge without colliding: each draws positive power at
    // least once in the window.
    let mut detailed_charged = false;
    let mut plug_load_charged = false;
    for _ in 0..MAX_CHARGE_STEPS {
        dwelling.step().expect("the wired run steps");
        detailed_charged |= equipment_net_power_w(&dwelling, "EV") > 0.0;
        plug_load_charged |= equipment_net_power_w(&dwelling, "Electric Vehicle") > 0.0;
        if detailed_charged && plug_load_charged {
            break;
        }
    }
    assert!(
        detailed_charged,
        "the detailed charger EV must charge at least once"
    );
    assert!(
        plug_load_charged,
        "the EV plug load must charge at least once"
    );
}

/// The `driver_mode: "Manual"` override reaches both published HPXML EV
/// sources end to end: the detailed `ElectricVehicleCharger` (`"EV"`) and
/// the plug-load resolver (`"Electric Vehicle"`) each assemble without a
/// built-in `EvDriver:<name>`, while the same document with no override
/// registers one per EV. The override passes the blueprint's `validate()`
/// read-back and its `build()` assembly; the control builds through the same
/// `Dwelling::from_config` path.
#[test]
fn hpxml_driver_mode_manual_override_assembles_both_ev_forms_without_a_driver() {
    let mut auto = build_dwelling_with_both_ev_forms(None).expect("the default document builds");
    auto.step().expect("the control steps");
    let auto_actors = actor_names(&auto);
    for name in ["EvDriver:EV", "EvDriver:Electric Vehicle"] {
        assert!(
            auto_actors.contains(&name.to_string()),
            "the control document must register '{name}': {auto_actors:?}"
        );
    }

    // The Manual override passes the blueprint's own validation read-back
    // and the real assembly, through the same blueprint.
    let dir = tempfile::tempdir().expect("temp dir for the patched sample");
    let hpxml_path = write_both_ev_forms_hpxml(dir.path());
    let blueprint = DwellingBlueprint::from_config(config(
        &hpxml_path,
        Some(json!({
            "EV": {"driver_mode": "Manual"},
            "Electric Vehicle": {"driver_mode": "Manual"},
        })),
    ))
    .expect("the blueprint builds with the Manual override");
    blueprint
        .validate()
        .expect("the Manual override passes validation");
    let mut manual = blueprint.build().expect("the Manual override assembles");
    manual.step().expect("the Manual document steps");
    let manual_actors = actor_names(&manual);
    for name in ["EvDriver:EV", "EvDriver:Electric Vehicle"] {
        assert!(
            !manual_actors.contains(&name.to_string()),
            "the Manual override must not register '{name}': {manual_actors:?}"
        );
    }
}

/// An out-of-envelope override is rejected when the dwelling builds, naming
/// the field and the shared AC envelope rather than silently clamping.
#[test]
fn hpxml_ev_out_of_envelope_override_fails_the_build() {
    let err = build_dwelling(Some(json!({"EV": {"max_charging_power_w": 50_000.0}})))
        .err()
        .expect("an out-of-envelope EV override must fail the build");

    let msg = err.to_string();
    assert!(
        msg.contains("max_charging_power_w"),
        "the error must name the overridden field, got: {msg}"
    );
    assert!(
        msg.contains(&format!(
            "{} W",
            hares_equipment::EV_AC_MAX_CHARGING_POWER_W
        )),
        "the error must name the shared AC envelope, got: {msg}"
    );
}

/// Non-positive fuel economy overrides fail closed when the dwelling builds
/// rather than letting driving steps dispatch zero or negative energy.
#[test]
fn hpxml_ev_non_positive_fuel_economy_override_fails_the_build() {
    for bad in [0.0, -1.0] {
        let err = build_dwelling(Some(json!({"EV": {"fuel_economy_j_per_m": bad}})))
            .err()
            .unwrap_or_else(|| {
                panic!("fuel_economy_j_per_m={bad} override must fail the dwelling build")
            });
        let msg = err.to_string();
        assert!(
            msg.contains("fuel_economy_j_per_m"),
            "the error must name fuel_economy_j_per_m for {bad}, got: {msg}"
        );
    }
}
