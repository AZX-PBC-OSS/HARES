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
use hares_core::{Dwelling, DwellingConfig};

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

fn config(hpxml: &Path, overrides: Option<Value>) -> DwellingConfig {
    let start_time = FixedOffset::west_opt(7 * 3600)
        .expect("valid fixture offset")
        .with_ymd_and_hms(2023, 7, 15, 0, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/weather/test_location.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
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
            },
            overrides,
            1,
            None,
        ),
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

fn ev(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "EV")
        .map(Box::as_ref)
        .expect("the HPXML ElectricVehicleCharger must assemble into an EV equipment")
}

fn ev_resolved_parameter(dwelling: &Dwelling, name: &str) -> f64 {
    ev(dwelling)
        .resolved_parameters()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} is a resolved EV parameter"))
        .value
}

/// The EV's net electric draw [W] for the current step: positive while
/// charging, negative while discharging.
fn ev_net_power_w(dwelling: &Dwelling) -> f64 {
    ev(dwelling)
        .core_output()
        .flows
        .electric_w
        .map(|p| p.net_consumption_w())
        .expect("the EV publishes an electric flow every step")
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
