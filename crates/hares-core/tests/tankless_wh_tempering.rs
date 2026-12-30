//! End-to-end `TanklessWH` tempered fixture delivery on the assembled
//! dwelling.
//!
//! Builds a real dwelling from an HPXML instantaneous water heater through the
//! production `Dwelling::from_config` assembly path and drives it across a
//! two-week horizon. The default `40.6 C` fixture delivery tempers only the
//! fixture draw, so the hot-side mass it heats is `(T_fix - T_mains) /
//! (T_set - T_mains)` of the mass an untempered `fixture_delivery_temp_c =
//! setpoint_c` override heats: the untempered DHW energy is the analytical
//! `(T_set - T_mains) / (T_fix - T_mains)` times the tempered energy. The
//! standby `parasitic_power_w` override must reach the assembled combustion
//! unit's electrical port.

use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, SimulationConfig};
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_types::telemetry_keys as tk;
use serde_json::json;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

/// The instantaneous water heater the sample resolves in its roster.
const TANKLESS_NAME: &str = "Gas Tankless Water Heater";
/// The shipped default fixture delivery temperature, the value this change
/// introduces for the tankless path.
const DEFAULT_FIXTURE_DELIVERY_TEMP_C: f64 = 40.6;
/// OCHRE's bedroom-indexed standby parasitic for this three-bedroom sample:
/// `5.0 + 60.0 * 0.0397`.
const OCHRE_STANDBY_PARASITIC_W: f64 = 7.382;
/// Two weeks at 900 s, long enough for the sample's fixture draws to fire the
/// burner across a range of mains temperatures.
const HORIZON_STEPS: usize = 14 * 24 * 4;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config() -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 15, 0, 0, 0)
            .single()
            .expect("start"),
        duration: Duration::seconds(900 * HORIZON_STEPS as i64),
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
    }
}

/// The BEopt example schedule with the two wet-appliance hot-water columns
/// zeroed, so every kilogram the water heater draws is the tempered fixture
/// draw. The appliance draw path has its own coverage; isolating it here keeps
/// the fixture-tempering ratio exact instead of a blend with an untempered
/// appliance stream.
fn fixture_only_schedule() -> InputSource {
    let path = project_root().join("data/examples/BEopt_example_schedule.csv");
    let mut reader = csv::Reader::from_path(&path).expect("the BEopt example schedule reads");
    let header = reader.headers().expect("the schedule has a header").clone();
    let appliance_columns: Vec<usize> = header
        .iter()
        .enumerate()
        .filter(|(_, name)| matches!(*name, "hot_water_clothes_washer" | "hot_water_dishwasher"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        appliance_columns.len(),
        2,
        "the schedule carries both wet-appliance hot-water columns"
    );

    let mut writer = csv::Writer::from_writer(Vec::new());
    writer
        .write_record(&header)
        .expect("the schedule header writes");
    for record in reader.records() {
        let mut fields: Vec<String> = record
            .expect("the schedule row reads")
            .iter()
            .map(str::to_string)
            .collect();
        for &index in &appliance_columns {
            fields[index] = "0".to_string();
        }
        writer
            .write_record(&fields)
            .expect("the schedule row writes");
    }
    let bytes = writer.into_inner().expect("the schedule writer flushes");
    let zeroed = String::from_utf8(bytes).expect("the schedule is UTF-8");
    InputSource::Text(zeroed.into())
}

fn tankless_config(overrides: Option<serde_json::Value>) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("vendors/OCHRE/test/OS-HPXML Sample Files/base-dhw-tankless-gas.xml"),
        ),
        schedule: Some(fixture_only_schedule()),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config(), overrides, 1, None),
        zone_manifest: None,
    }
}

fn build(overrides: Option<serde_json::Value>) -> Dwelling {
    Dwelling::from_config(tankless_config(overrides)).expect("the tankless sample dwelling builds")
}

/// The instantaneous water heater's resolved delivery setpoint, the target an
/// untempered override delivers at.
fn tankless_setpoint_c(dwelling: &Dwelling) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type == "Tankless Water Heater")
        .and_then(|eq| {
            eq.resolved_parameters()
                .into_iter()
                .find(|param| param.name == "setpoint_c")
        })
        .map(|param| param.value)
        .expect("the tankless water heater resolves a setpoint")
}

/// One step's tankless telemetry plus the step's mains temperature.
#[derive(Debug, Clone, Copy)]
struct StepObservation {
    thermal_output_w: f64,
    fuel_input_w: f64,
    parasitic_electric_w: f64,
    draw_kg_s: f64,
    mains_temp_c: f64,
}

fn observe(dwelling: &Dwelling) -> StepObservation {
    let env = dwelling.latest_env();
    let telemetry = env
        .equipment_telemetry
        .get(TANKLESS_NAME)
        .expect("the sample's tankless water heater publishes telemetry");
    StepObservation {
        thermal_output_w: telemetry
            .get(tk::THERMAL_OUTPUT_W)
            .expect("thermal output telemetry"),
        fuel_input_w: telemetry
            .get(tk::FUEL_INPUT_W)
            .expect("fuel input telemetry"),
        parasitic_electric_w: telemetry
            .get(tk::PARASITIC_ELECTRIC_W)
            .expect("parasitic electric telemetry"),
        draw_kg_s: telemetry
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("draw flow telemetry"),
        mains_temp_c: env.weather.mains_temp_c,
    }
}

fn run(dwelling: &mut Dwelling, label: &str) -> Vec<StepObservation> {
    let mut observations = Vec::with_capacity(HORIZON_STEPS);
    for step in 0..HORIZON_STEPS {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("{label} step {step} must succeed: {err:?}"));
        observations.push(observe(dwelling));
    }
    observations
}

/// The fixture hot fraction at `40.6 C` delivery, mirroring the shipped
/// `tmv_hot_fraction` contract: the target is always below the setpoint supply
/// here, so it is the plain dilution ratio.
fn fixture_hot_fraction(mains_temp_c: f64, setpoint_c: f64) -> f64 {
    (DEFAULT_FIXTURE_DELIVERY_TEMP_C - mains_temp_c) / (setpoint_c - mains_temp_c)
}

/// The default `40.6 C` fixture delivery heats only the tempered fixture mass,
/// so the untempered override's DHW energy is `1 / hot_fraction` times the
/// tempered energy at every firing step, and the aggregate ratio is the
/// draw-weighted analytical ratio.
#[test]
fn tempered_fixture_delivery_reduces_dhw_energy_by_the_tmv_ratio() {
    let mut tempered = build(None);
    let setpoint_c = tankless_setpoint_c(&tempered);
    assert!(
        setpoint_c > DEFAULT_FIXTURE_DELIVERY_TEMP_C,
        "the sample setpoint {setpoint_c} C must sit above the {DEFAULT_FIXTURE_DELIVERY_TEMP_C} C \
         fixture delivery for tempering to dilute"
    );
    let tempered_obs = run(&mut tempered, "tempered");

    let untempered_override = json!({
        TANKLESS_NAME: { "fixture_delivery_temp_c": setpoint_c }
    });
    let mut untempered = build(Some(untempered_override));
    let untempered_obs = run(&mut untempered, "untempered");

    let mut firing_steps = 0usize;
    let mut tempered_fuel_j = 0.0;
    let mut untempered_fuel_j = 0.0;
    let mut expected_untempered_fuel_j = 0.0;
    for (step, (tempered, untempered)) in tempered_obs.iter().zip(&untempered_obs).enumerate() {
        assert!(
            (tempered.draw_kg_s - untempered.draw_kg_s).abs() <= 1e-15,
            "step {step}: both runs must draw the same fixture mass; tempered {} kg/s, \
             untempered {} kg/s",
            tempered.draw_kg_s,
            untempered.draw_kg_s
        );
        if tempered.thermal_output_w <= 0.0 {
            assert_eq!(
                untempered.thermal_output_w, 0.0,
                "step {step}: a step with no tempered heat must also add no untempered heat"
            );
            continue;
        }

        firing_steps += 1;
        let hot_fraction = fixture_hot_fraction(tempered.mains_temp_c, setpoint_c);
        assert!(
            hot_fraction > 0.0 && hot_fraction < 1.0,
            "step {step}: the fixture hot fraction must be a real dilution; got {hot_fraction}"
        );
        let expected_untempered_w = tempered.thermal_output_w / hot_fraction;
        let relative =
            (untempered.thermal_output_w - expected_untempered_w).abs() / expected_untempered_w;
        assert!(
            relative < 1e-9,
            "step {step}: untempered heat {} W must be the tempered {} W over the {hot_fraction} \
             hot fraction ({} W); relative {relative}",
            untempered.thermal_output_w,
            tempered.thermal_output_w,
            expected_untempered_w
        );

        tempered_fuel_j += tempered.fuel_input_w * 900.0;
        untempered_fuel_j += untempered.fuel_input_w * 900.0;
        expected_untempered_fuel_j += (tempered.fuel_input_w / hot_fraction) * 900.0;
    }

    assert!(
        firing_steps > 0,
        "the two-week horizon must contain at least one fixture draw that fires the burner"
    );
    let aggregate_relative =
        (untempered_fuel_j - expected_untempered_fuel_j).abs() / expected_untempered_fuel_j;
    assert!(
        aggregate_relative < 1e-9,
        "the untempered DHW fuel energy {untempered_fuel_j} J must equal the analytical \
         {expected_untempered_fuel_j} J; relative {aggregate_relative}"
    );
    assert!(
        untempered_fuel_j > tempered_fuel_j,
        "untempered delivery must burn more fuel than tempered: {untempered_fuel_j} J vs \
         {tempered_fuel_j} J"
    );
}

/// The standby `parasitic_power_w` override reaches the assembled combustion
/// unit's electrical port: the resolved OCHRE bedroom-indexed default stands
/// when absent, and an explicit override replaces it on every step.
#[test]
fn standby_parasitic_power_override_reaches_the_assembled_unit() {
    let mut default_dwelling = build(None);
    let default_obs = run(&mut default_dwelling, "default parasitic");
    for (step, obs) in default_obs.iter().enumerate() {
        assert!(
            (obs.parasitic_electric_w - OCHRE_STANDBY_PARASITIC_W).abs() < 1e-12,
            "step {step}: the resolved OCHRE standby parasitic must be \
             {OCHRE_STANDBY_PARASITIC_W} W; got {} W",
            obs.parasitic_electric_w
        );
    }

    let overridden = json!({
        TANKLESS_NAME: { "parasitic_power_w": 2.5 }
    });
    let mut override_dwelling = build(Some(overridden));
    let override_obs = run(&mut override_dwelling, "overridden parasitic");
    for (step, obs) in override_obs.iter().enumerate() {
        assert!(
            (obs.parasitic_electric_w - 2.5).abs() < 1e-12,
            "step {step}: the parasitic override must reach the unit; got {} W",
            obs.parasitic_electric_w
        );
    }
}
