//! End-to-end GasWH standing-pilot and high-limit safety reproducer on the
//! `cz5a_minisplit_gas_wh` parity fixture.
//!
//! Drives the real HPXML-to-`Dwelling` entry point (the fixture's own
//! building XML, schedule, weather, and defaults, with only the
//! `WaterHeating` extension's `<WaterFixturesUsageMultiplier>` rewritten to
//! zero) through a 14-day horizon and asserts the assembled system's
//! observable behaviour across the unconfigured and explicit standing-pilot
//! low-UA configurations:
//!
//! 1. pure HPXML (no overrides) resolves no standing pilot and keeps the tank
//!    well below `max_tank_temp_c`;
//! 2. an explicit `ua_w_per_k = 0.5 W/K` with no pilot completes cleanly;
//! 3. an explicit `ua_w_per_k = 0.5 W/K` with a `150.0 W` standing pilot
//!    stays bounded by the auto-resetting high-limit cutout (far below the
//!    100 C `tank_temperature_bounds` backstop) and relights the burner and
//!    pilot once appliance draws cool the tank back to the limit.

use std::path::PathBuf;

use chrono::Duration;
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
use hares_types::telemetry_keys as tk;

/// The fixture's gas storage water heater name in the resolved roster.
const GAS_WH_NAME: &str = "Gas Water Heater";
/// The fixture's committed `max_tank_temp_c` default (OCHRE 140 F).
const MAX_TANK_TEMP_C: f64 = 60.0;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir() -> PathBuf {
    project_root().join("tests/fixtures/parity/cz5a_minisplit_gas_wh")
}

/// One step's gas-water-heater telemetry, read from the dwelling's published
/// equipment telemetry after the step.
#[derive(Debug, Clone, Copy)]
struct WhObservation {
    max_tank_node_c: f64,
    pilot_power_w: f64,
    burner_power_w: f64,
    pilot_heat_to_flue_w: f64,
    pilot_heat_to_ambient_w: f64,
    draw_kg_s: f64,
}

fn observe_wh(dwelling: &Dwelling) -> WhObservation {
    let telemetry = dwelling
        .latest_env()
        .equipment_telemetry
        .get(GAS_WH_NAME)
        .expect("the fixture's gas water heater publishes telemetry");
    let mut max_tank_node_c = f64::NEG_INFINITY;
    let mut tank_node_count = 0;
    for index in 0.. {
        match telemetry.get(&tk::tank_node_key(index)) {
            Some(temp) => {
                assert!(temp.is_finite(), "tank node {index} must be finite");
                max_tank_node_c = max_tank_node_c.max(temp);
                tank_node_count += 1;
            }
            None => break,
        }
    }
    assert!(tank_node_count > 0, "tank node telemetry must exist");
    WhObservation {
        max_tank_node_c,
        pilot_power_w: telemetry
            .get(tk::PILOT_POWER_W)
            .expect("pilot power telemetry must exist"),
        burner_power_w: telemetry
            .get(tk::BURNER_POWER_W)
            .expect("burner power telemetry must exist"),
        pilot_heat_to_flue_w: telemetry
            .get(tk::PILOT_HEAT_TO_FLUE_W)
            .expect("pilot flue heat telemetry must exist"),
        pilot_heat_to_ambient_w: telemetry
            .get(tk::PILOT_HEAT_TO_AMBIENT_W)
            .expect("pilot ambient heat telemetry must exist"),
        draw_kg_s: telemetry
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow telemetry must exist"),
    }
}

/// The fixture's own simulation table with its one-hour window replaced by a
/// 14-day zero-fixture-draw horizon at the fixture's own step, and no reports
/// (the test reads in-memory telemetry). The building XML is read from the
/// fixture and its `<WaterFixturesUsageMultiplier>` rewritten to zero, the
/// real HPXML document the dwelling parses.
fn fourteen_day_config(overrides: Option<serde_json::Value>) -> DwellingConfig {
    let fixture = fixture_dir();

    let building_xml =
        std::fs::read_to_string(fixture.join("building.xml")).expect("fixture building XML reads");
    let zero_draw = building_xml.replace(
        "<WaterFixturesUsageMultiplier>1.0</WaterFixturesUsageMultiplier>",
        "<WaterFixturesUsageMultiplier>0.0</WaterFixturesUsageMultiplier>",
    );
    assert_ne!(
        zero_draw, building_xml,
        "the fixture must carry a WaterFixturesUsageMultiplier for the zero-draw rewrite"
    );

    let config_contents =
        std::fs::read_to_string(fixture.join("config.toml")).expect("fixture config reads");
    let config_value: toml::Value =
        toml::from_str(&config_contents).expect("fixture config parses");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("fixture config carries [simulation]");
    let sim_toml = toml::to_string(sim_table).expect("the [simulation] table serializes");
    let mut sim_config =
        SimulationConfig::from_toml(&sim_toml).expect("the fixture simulation config parses");
    sim_config.duration = Duration::days(14);
    sim_config.reports = Vec::new();

    DwellingConfig {
        hpxml: InputSource::Text(zero_draw.into()),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, overrides, 1, None),
        zone_manifest: None,
    }
}

fn load_dwelling(overrides: Option<serde_json::Value>) -> Dwelling {
    let config = fourteen_day_config(overrides);
    Dwelling::from_config(config).expect("the fixture dwelling builds")
}

/// Steps the whole 14-day horizon, asserting every step succeeds (zero
/// invariant violations, including the 100 C `tank_temperature_bounds`
/// backstop), and returns each step's gas-water-heater observation.
fn step_horizon(dwelling: &mut Dwelling, label: &str) -> Vec<WhObservation> {
    let total_steps = dwelling.clock.total_steps();
    let mut observations = Vec::with_capacity(total_steps as usize);
    let mut step_result = hares_core::StepResult::default();
    for step in 0..total_steps {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("{label} step {step} must succeed: {err:?}"));
        observations.push(observe_wh(dwelling));
    }
    observations
}

fn peak_tank_c(observations: &[WhObservation]) -> f64 {
    observations
        .iter()
        .map(|obs| obs.max_tank_node_c)
        .fold(f64::NEG_INFINITY, f64::max)
}

/// The pure-HPXML case: the fixture declares neither a pilot power nor an
/// ignition type, so the resolved standing pilot is off, the tank never
/// reaches the high-limit cutout, and no pilot heat is routed anywhere.
#[test]
fn pure_hpxml_gas_water_heater_runs_without_a_standing_pilot() {
    let mut dwelling = load_dwelling(None);
    let observations = step_horizon(&mut dwelling, "pure HPXML");

    let peak = peak_tank_c(&observations);
    assert!(
        peak < MAX_TANK_TEMP_C,
        "the unconfigured gas water heater must hold the tank below max_tank_temp_c \
         ({MAX_TANK_TEMP_C} C); peak {peak:.3} C"
    );
    for (step, obs) in observations.iter().enumerate() {
        assert_eq!(
            obs.pilot_power_w, 0.0,
            "no standing pilot is configured, so step {step} must draw no pilot power"
        );
        assert_eq!(
            obs.pilot_heat_to_flue_w, 0.0,
            "no standing pilot is configured, so step {step} must route no pilot heat"
        );
        assert_eq!(
            obs.pilot_heat_to_ambient_w, 0.0,
            "the retired pilot ambient channel must stay zero at step {step}"
        );
    }
}

/// The low-UA zero-pilot case: an explicit `ua_w_per_k = 0.5 W/K` with no
/// pilot completes cleanly and keeps the tank well below the cutout.
#[test]
fn low_ua_gas_water_heater_without_a_pilot_runs_cleanly() {
    let mut dwelling = load_dwelling(Some(
        serde_json::json!({"Gas Water Heater": {"ua_w_per_k": 0.5}}),
    ));
    let observations = step_horizon(&mut dwelling, "low-UA zero-pilot");

    let peak = peak_tank_c(&observations);
    assert!(
        peak < MAX_TANK_TEMP_C,
        "a zero-pilot low-UA tank must stay below max_tank_temp_c; peak {peak:.3} C"
    );
    assert!(
        observations.iter().all(|obs| obs.pilot_power_w == 0.0),
        "no standing pilot is configured, so no step may draw pilot power"
    );
}

/// The explicit standing-pilot low-UA case: a `150.0 W` pilot drives the
/// tank to the high-limit cutout, which then cycles the burner and pilot off
/// and back on as appliance draws cool the tank. The tank stays near
/// `max_tank_temp_c` and never approaches the 100 C invariant, and heating
/// demonstrably resumes on draw after the first cutout trip.
#[test]
fn standing_pilot_low_ua_tank_is_bounded_and_resumes_heating_on_draw() {
    let mut dwelling = load_dwelling(Some(serde_json::json!({
        "Gas Water Heater": {"ua_w_per_k": 0.5, "pilot_power_w": 150.0}
    })));
    let observations = step_horizon(&mut dwelling, "standing-pilot low-UA");

    // The pilot genuinely drives the tank to the operating high-limit, and
    // the auto-resetting cutout holds it far below the 100 C backstop.
    let peak = peak_tank_c(&observations);
    assert!(
        peak >= MAX_TANK_TEMP_C - 1.0,
        "the 150 W pilot must drive the low-UA tank to the high-limit cutout \
         ({MAX_TANK_TEMP_C} C); peak {peak:.3} C"
    );
    assert!(
        peak <= MAX_TANK_TEMP_C + 1.0,
        "the cutout must hold the zero-draw tank near max_tank_temp_c \
         ({MAX_TANK_TEMP_C} C); peak {peak:.3} C"
    );
    assert!(
        peak < 100.0,
        "the auto-resetting cutout must keep the low-UA tank far below the 100 C \
         tank_temperature_bounds backstop; peak {peak:.3} C"
    );

    // The pilot is lit at the start, trips off above the limit, and relights
    // once the tank cools back to the limit: the cutout auto-resets rather
    // than latching.
    let first_cutout = observations
        .iter()
        .position(|obs| obs.pilot_power_w == 0.0)
        .expect("the 150 W pilot must drive the low-UA tank to the high-limit cutout");
    assert!(
        first_cutout > 0,
        "the pilot must be lit before the cutout trips"
    );
    assert!(
        observations
            .iter()
            .skip(first_cutout + 1)
            .any(|obs| obs.pilot_power_w > 0.0),
        "the cutout must auto-reset: the pilot must relight once the tank cools"
    );

    // Draws return after the cutout and the burner resumes: heating recovers.
    let first_draw_after_cutout = observations
        .iter()
        .enumerate()
        .skip(first_cutout)
        .find_map(|(index, obs)| (obs.draw_kg_s > 0.0).then_some(index))
        .expect("an appliance draw must cool the tank after the first cutout trip");
    assert!(
        observations
            .iter()
            .skip(first_draw_after_cutout)
            .any(|obs| obs.burner_power_w > 0.0),
        "the burner must resume heating once a draw cools the tank back to the call edge"
    );

    // The configured pilot's uncaptured combustion heat exits via the central
    // flue, never the retired ambient channel.
    assert!(
        observations
            .iter()
            .any(|obs| obs.pilot_heat_to_flue_w > 0.0),
        "the standing pilot's uncaptured heat must report on the flue channel"
    );
    assert!(
        observations
            .iter()
            .all(|obs| obs.pilot_heat_to_ambient_w == 0.0),
        "the retired pilot ambient channel must stay zero"
    );
}
