//! The run metrics' comfort and unmet hours through real `Dwelling` runs:
//! the setpoint chain the recording layer writes feeds the same
//! validity-aware accumulator the table feed runs, so a real run's comfort
//! and unmet hours are the thermostat band's, with no capacity, power, or
//! delivery gate.
//!
//! The roster cases run the parity fixtures (a gas furnace with a central
//! AC, an electric baseboard with a central AC, and a gas boiler with a
//! room AC); the band cases run synthetic dwellings, where a disabled
//! sentinel (`-999.0` heating, `+999.0` cooling) switches an axis off, a
//! heating-only home records a null cooling chain, and the two axes score
//! independently.

use std::path::{Path, PathBuf};

use hares_core::{Dwelling, DwellingConfig, DwellingSettings, RunMetrics};
use hares_input::{DefaultsSource, InputSource, WeatherInput};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// A parity fixture over the repo defaults with the metrics request on.
fn parity_metrics_dwelling(fixture: &str, sim_toml: &str) -> Dwelling {
    parity_metrics_dwelling_with_overrides(fixture, sim_toml, None)
}

/// The same parity fixture with dwelling-level equipment overrides.
fn parity_metrics_dwelling_with_overrides(
    fixture: &str,
    sim_toml: &str,
    overrides: Option<serde_json::Value>,
) -> Dwelling {
    let root = repo_root().join("tests/fixtures/parity").join(fixture);
    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(root.join("weather.epw")),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("the config parses"),
            overrides,
            1,
            None,
        ),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("the dwelling builds")
}

/// The metrics request on, 12 h at 900 s, no warm-up.
fn metrics_sim_toml() -> String {
    r#"
start_time = "2023-01-01T00:00:00-07:00"
duration = 43200
time_res = 900
warmup = "disabled"
metrics = true
master_seed = 0
"#
    .to_string()
}

fn run_metrics(mut dwelling: Dwelling) -> RunMetrics {
    let result = dwelling.simulate().expect("the run completes");
    result
        .metrics
        .as_ref()
        .expect("the run requested metrics")
        .clone()
}

/// The synthetic TOML's one-dwelling body, with the parameters each band
/// test varies.
struct Synthetic {
    equipment_name: &'static str,
    heating_c: f64,
    cooling_c: f64,
    heating_schedule_c: Option<Vec<f64>>,
    cooling_schedule_c: Option<Vec<f64>>,
    outdoor_temp_c: f64,
    duration_s: u64,
    include_setpoints: bool,
}

impl Synthetic {
    /// A dual-axis ideal HVAC over a moderate outdoor temperature.
    fn ideal_hvac() -> Self {
        Self {
            equipment_name: "IdealHvac",
            heating_c: 20.0,
            cooling_c: 24.0,
            heating_schedule_c: None,
            cooling_schedule_c: None,
            outdoor_temp_c: 12.0,
            duration_s: 7200,
            include_setpoints: true,
        }
    }

    fn body(&self) -> String {
        let schedule = |values: &Option<Vec<f64>>| {
            values.as_ref().map(|values| {
                values
                    .iter()
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        };
        let heating_schedule = schedule(&self.heating_schedule_c)
            .map(|values| format!("heating_schedule_c = [{values}]\n"))
            .unwrap_or_default();
        let cooling_schedule = schedule(&self.cooling_schedule_c)
            .map(|values| format!("cooling_schedule_c = [{values}]\n"))
            .unwrap_or_default();
        let setpoints = if self.include_setpoints {
            format!(
                "[setpoints]\nheating_c = {}\ncooling_c = {}\n{heating_schedule}{cooling_schedule}",
                self.heating_c, self.cooling_c
            )
        } else {
            String::new()
        };
        format!(
            r#"building_id = 1

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 900
duration = {}
metrics = true
output_chunk_size = 64
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "{}"

{setpoints}
[weather]
outdoor_temp_c = {}
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
            self.duration_s, self.equipment_name, self.outdoor_temp_c,
        )
    }
}

/// Builds a synthetic dwelling with the metrics request on.
fn synthetic_dwelling(synthetic: &Synthetic) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("synthetic.toml");
    std::fs::write(&path, synthetic.body()).expect("the TOML writes");
    Dwelling::from_toml_config(Path::new(&path)).expect("the dwelling builds")
}

/// Runs a synthetic dwelling with the metrics request on and returns the
/// finished run's metrics.
fn run_synthetic_metrics(synthetic: &Synthetic) -> RunMetrics {
    run_metrics(synthetic_dwelling(synthetic))
}

/// The `ochre_samples/base.xml` dwelling (a gas furnace and a central AC)
/// over the Denver TMY3 weather, 24 h at 900 s, no warm-up, with the
/// metrics request on and the dwelling-level overrides as given.
fn base_xml_metrics_dwelling(overrides: Option<serde_json::Value>) -> Dwelling {
    let sim_toml = r#"
start_time = "2023-01-15T00:00:00-07:00"
duration = 86400
time_res = 900
warmup = "disabled"
metrics = true
master_seed = 0
"#;
    let config = DwellingConfig {
        hpxml: InputSource::Path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml")),
        schedule: None,
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("the config parses"),
            overrides,
            1,
            None,
        ),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("the dwelling builds")
}

/// A split gas furnace and central AC hold their band: the run reports
/// non-null comfort and unmet hours that together fit the run's duration.
#[test]
fn a_split_furnace_and_ac_run_reports_comfort_and_unmet_hours() {
    let metrics = run_metrics(parity_metrics_dwelling(
        "cz2a_gas_furnace_ac_res_wh",
        &metrics_sim_toml(),
    ));

    let comfort = metrics.comfort_hours.expect("comfort hours are present");
    let unmet = metrics.unmet_load_hours.expect("unmet hours are present");
    assert!(comfort > 0.0, "the furnace holds the band for some steps");
    assert!(unmet >= 0.0);
    assert!(
        (comfort + unmet - 12.0).abs() < 1e-9,
        "comfort {comfort} + unmet {unmet} must account for the 12 h run"
    );
    assert_eq!(
        metrics.rows_with_partial_setpoint_data_fraction,
        Some(0.0),
        "a real run writes finite setpoints every step"
    );
}

/// An electric baseboard and a central AC score the same band: the
/// baseboard's heating tiers are real setpoints, not missing data.
#[test]
fn a_baseboard_run_scores_its_band() {
    let metrics = run_metrics(parity_metrics_dwelling(
        "cz6b_resistance_res_wh",
        &metrics_sim_toml(),
    ));

    let comfort = metrics.comfort_hours.expect("comfort hours");
    let unmet = metrics.unmet_load_hours.expect("unmet hours");
    assert!(
        (comfort + unmet - 12.0).abs() < 1e-9,
        "comfort {comfort} + unmet {unmet} must account for the 12 h run"
    );
    assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
}

/// A gas boiler and a room AC score the same band through the generated
/// schedule (no schedule file): the boiler's heating tiers are real
/// setpoints.
#[test]
fn a_boiler_run_scores_its_band() {
    let sim_toml = r#"
start_time = "2018-01-05T00:00:00-05:00"
duration = 259200
time_res = 3600
warmup = "disabled"
metrics = true
master_seed = 0
"#;
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/bldg0000002/home.xml"),
        ),
        schedule: None,
        weather: WeatherInput::Path(
            repo_root().join("tests/fixtures/resstock/2025.1/weather/G0900090_2018.csv"),
        ),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("the config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    };
    let metrics = run_metrics(Dwelling::from_config(config).expect("the dwelling builds"));

    let comfort = metrics.comfort_hours.expect("comfort hours");
    let unmet = metrics.unmet_load_hours.expect("unmet hours");
    assert!(
        (comfort + unmet - 72.0).abs() < 1e-9,
        "comfort {comfort} + unmet {unmet} must account for the 72 h run"
    );
}

/// A dual-axis ideal HVAC holds its band exactly, so every step is
/// comfortable and none is unmet.
#[test]
fn an_ideal_hvac_run_holds_the_band() {
    let metrics = run_synthetic_metrics(&Synthetic::ideal_hvac());

    assert_eq!(metrics.comfort_hours, Some(2.0));
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
}

/// A heating-only effective band (the cooling axis disabled) still scores:
/// a single active axis is a real band, not missing data.
#[test]
fn a_heating_only_band_scores_alone() {
    use hares_physics::constants::COOLING_DISABLED_SETPOINT_C;

    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.cooling_schedule_c = Some(vec![COOLING_DISABLED_SETPOINT_C; 24]);
    let metrics = run_synthetic_metrics(&synthetic);

    assert_eq!(
        metrics.comfort_hours,
        Some(2.0),
        "the heating axis alone scores every step"
    );
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
    assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
}

/// A cooling-only effective band (the heating axis disabled) still scores.
#[test]
fn a_cooling_only_band_scores_alone() {
    use hares_physics::constants::HEATING_DISABLED_SETPOINT_C;

    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.heating_schedule_c = Some(vec![HEATING_DISABLED_SETPOINT_C; 24]);
    let metrics = run_synthetic_metrics(&synthetic);

    assert_eq!(
        metrics.comfort_hours,
        Some(2.0),
        "the cooling axis alone scores every step"
    );
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
    assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
}

/// A heating-only home (no cooling system at all) records a null cooling
/// chain and still scores its heating band: the unserved axis is not
/// partial data.
#[test]
fn a_heating_only_home_scores_its_heating_band() {
    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.equipment_name = "Furnace";
    synthetic.include_setpoints = false;
    let metrics = run_synthetic_metrics(&synthetic);

    assert_eq!(
        metrics.comfort_hours,
        Some(2.0),
        "the heating axis alone scores every step"
    );
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
    assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
}

/// Every axis disabled is not a free-floating home: the run wrote finite
/// disabled sentinels, so the metrics report `Some(0.0)`, distinct from a
/// no-HVAC run's `None`.
#[test]
fn an_all_disabled_band_reports_zero_hours_not_none() {
    use hares_physics::constants::{COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C};

    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.heating_schedule_c = Some(vec![HEATING_DISABLED_SETPOINT_C; 24]);
    synthetic.cooling_schedule_c = Some(vec![COOLING_DISABLED_SETPOINT_C; 24]);
    let metrics = run_synthetic_metrics(&synthetic);

    assert_eq!(metrics.comfort_hours, Some(0.0));
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
    assert_eq!(metrics.rows_with_partial_setpoint_data_fraction, Some(0.0));
}

/// A home with no HVAC writes no setpoint value at all, so the comfort and
/// unmet metrics are `None` rather than a fabricated band.
#[test]
fn a_no_hvac_run_reports_none_hours() {
    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.equipment_name = "None";
    let metrics = run_synthetic_metrics(&synthetic);

    assert_eq!(metrics.comfort_hours, None);
    assert_eq!(metrics.unmet_load_hours, None);
}

/// An unreachable setpoint records unmet hours: a furnace held to a 30 C
/// heating setpoint cannot hold the widened 29.5 C bound in a Denver
/// January, so the run reports unmet hours even though no capacity, power,
/// or delivery gate is consulted. The old capacity gate would have forced
/// this to zero.
#[test]
fn an_unreachable_setpoint_records_unmet_hours() {
    let overrides = serde_json::json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 30.0}},
    });
    let metrics = run_metrics(base_xml_metrics_dwelling(Some(overrides)));

    let unmet = metrics.unmet_load_hours.expect("unmet hours are present");
    assert!(
        unmet > 0.0,
        "a setpoint the furnace cannot hold must record unmet hours, got {unmet}"
    );
}

/// A valid 0 C runtime override is a real heating bound, not a null that
/// falls back to the scheduled tier. The scheduled 30 C band would become
/// unmet as the unheated zone cools, while the runtime 0 C bound stays
/// comfortable throughout the run.
#[test]
fn a_zero_runtime_setpoint_drives_the_metrics() {
    use hares_types::ControlSignal;

    let mut synthetic = Synthetic::ideal_hvac();
    synthetic.heating_c = 30.0;
    synthetic.cooling_c = 40.0;
    synthetic.duration_s = 86400;
    let mut dwelling = synthetic_dwelling(&synthetic);
    dwelling.step().expect("step before the override");
    dwelling
        .apply_control_validated(
            "Ideal HVAC",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(0.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the 0 C heating override is valid");
    for _ in 0..95 {
        dwelling.step().expect("step with the override");
    }
    let result = dwelling.finish().expect("finish flushes the frame");
    let metrics = result.metrics.as_ref().expect("the run requested metrics");

    assert_eq!(metrics.simulation_duration_hours, 24.0);
    assert_eq!(metrics.comfort_hours, Some(24.0));
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
}

/// A demand-response offset reaches the metrics through the runtime tier.
/// The furnace holds the offset 19 C band; reading the scheduled 20 C tier
/// instead would report the cooler zone as unmet.
#[test]
fn a_demand_response_offset_drives_the_metrics() {
    use hares_types::{ControlSignal, DRLevel};

    let mut dwelling = base_xml_metrics_dwelling(None);
    dwelling.step().expect("step before the event");
    dwelling
        .apply_control_validated(
            "Gas Furnace",
            ControlSignal::DemandResponse {
                level: DRLevel::Moderate,
                duration_s: None,
            },
            None,
        )
        .expect("the moderate event is valid");
    for _ in 0..95 {
        dwelling.step().expect("step with the event");
    }
    let result = dwelling.finish().expect("finish flushes the frame");
    let metrics = result.metrics.as_ref().expect("the run requested metrics");

    assert_eq!(metrics.simulation_duration_hours, 24.0);
    assert_eq!(metrics.comfort_hours, Some(24.0));
    assert_eq!(metrics.unmet_load_hours, Some(0.0));
}

/// A utility blackout does not suppress unmet hours behind a power or
/// capacity gate: the zone still misses its heating band while the furnace
/// is unable to serve it.
#[test]
fn a_blackout_records_unmet_hours() {
    let utility_up = run_metrics(base_xml_metrics_dwelling(None));
    let mut dwelling = base_xml_metrics_dwelling(None);
    dwelling.set_grid_voltage(0.0).expect("utility outage");
    let blackout = run_metrics(dwelling);

    let utility_up_unmet = utility_up
        .unmet_load_hours
        .expect("unmet hours are present");
    let blackout_unmet = blackout.unmet_load_hours.expect("unmet hours are present");
    assert!(
        blackout_unmet > utility_up_unmet,
        "the blackout must add unmet heating hours: utility up {utility_up_unmet}, \
         blackout {blackout_unmet}"
    );
}

/// An outdoor-temperature lockout does not hide unmet hours behind an
/// equipment-delivery gate. With both the heat pump and its resistance
/// backup locked out, the zone misses the band by more than the served run.
#[test]
fn an_equipment_lockout_records_unmet_hours() {
    let served = run_metrics(parity_metrics_dwelling(
        "cz4a_ashp_hpwh",
        &metrics_sim_toml(),
    ));
    let locked_out = run_metrics(parity_metrics_dwelling_with_overrides(
        "cz4a_ashp_hpwh",
        &metrics_sim_toml(),
        Some(serde_json::json!({
            "ASHP Heater": {
                "hp_lockout_temp_c": 100.0,
                "er_lockout_temp_c": -50.0,
            }
        })),
    ));

    let served_unmet = served.unmet_load_hours.expect("unmet hours are present");
    let locked_out_unmet = locked_out
        .unmet_load_hours
        .expect("unmet hours are present");
    assert!(
        locked_out_unmet > served_unmet,
        "the lockout must add unmet hours: served {served_unmet}, locked out {locked_out_unmet}"
    );
}

/// A runtime heating override that lifts the bound above the zone drives the
/// metrics through the runtime tier: the accumulator reads the runtime
/// setpoint the control signal wrote, not the scheduled one.
#[test]
fn a_runtime_setpoint_override_drives_the_metrics() {
    use hares_types::ControlSignal;

    let mut dwelling = base_xml_metrics_dwelling(None);
    dwelling.step().expect("step before the override");
    dwelling
        .apply_control_validated(
            "Gas Furnace",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(30.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the 30 C heating override is valid");
    for _ in 0..8 {
        dwelling.step().expect("step with the override");
    }
    let result = dwelling.finish().expect("finish flushes the frame");
    let metrics = result.metrics.as_ref().expect("the run requested metrics");

    let unmet = metrics.unmet_load_hours.expect("unmet hours are present");
    assert!(
        unmet > 0.0,
        "the 30 C runtime override must record unmet hours, got {unmet}"
    );
}

/// A real multi-zone synthetic run reports per-zone metrics for every modelled
/// zone: conditioned served and unserved zones carry comfort/unmet hours,
/// floating unconditioned rooms carry `None`, and the dwelling summary is the
/// conditioned-floor-area-weighted mean with the worst zone reported.
#[test]
fn multi_zone_run_reports_zone_metrics_and_area_weighted_summary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multi_zone_metrics.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 22.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
display_name = "Study"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 8.0
volume_m3 = 21.6

[[zones]]
key = "attic"
kind = "attic"
conditioning = "conditioned"
display_name = "Attic"
floor_area_m2 = 10.0
volume_m3 = 27.0
heating_setpoint_c = 19.0
cooling_setpoint_c = 25.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.75

[[occupancy]]
zone_key = "study"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 10800
output_chunk_size = 64
master_seed = 11
metrics = true
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 58.0
zone_volume_m3 = 156.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 20.0
dew_point_c = 8.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write multi-zone metrics TOML");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("multi-zone dwelling builds");
    let result = dwelling.simulate().expect("multi-zone run completes");
    let metrics = result.metrics.as_ref().expect("metrics requested");

    assert_eq!(metrics.zone_metrics.len(), 4);
    let living = metrics
        .zone_metrics
        .get("living")
        .expect("living metrics entry");
    assert_eq!(living.display_name, "Living");
    assert_eq!(living.floor_area_m2, 24.0);
    assert!(living.is_conditioned);
    assert!(living.served_by_hvac);
    assert!(living.comfort_hours.is_some());
    assert!(living.unmet_load_hours.is_some());
    assert!(living.min_temp_c <= living.mean_temp_c);
    assert!(living.mean_temp_c <= living.max_temp_c);

    let study = metrics
        .zone_metrics
        .get("study")
        .expect("study metrics entry");
    assert!(study.is_conditioned);
    assert!(!study.served_by_hvac);
    assert!(
        study.comfort_hours.is_some() && study.unmet_load_hours.is_some(),
        "an unserved conditioned zone with declared setpoints still scores its band"
    );
    assert_eq!(
        study.comfort_hours.unwrap() + study.unmet_load_hours.unwrap(),
        metrics.simulation_duration_hours
    );

    let sunroom = metrics
        .zone_metrics
        .get("sunroom")
        .expect("sunroom metrics entry");
    assert!(!sunroom.is_conditioned);
    assert!(!sunroom.served_by_hvac);
    assert_eq!(sunroom.comfort_hours, None);
    assert_eq!(sunroom.unmet_load_hours, None);
    assert_eq!(sunroom.unmet_heating_hours, None);
    assert_eq!(sunroom.unmet_cooling_hours, None);

    let attic = metrics
        .zone_metrics
        .get("attic")
        .expect("attic metrics entry");
    assert!(attic.is_conditioned);
    assert!(!attic.served_by_hvac);
    assert!(
        attic.comfort_hours.is_some() && attic.unmet_load_hours.is_some(),
        "a conditioned non-indoor zone with declared setpoints is eligible for band scoring"
    );

    let expected_comfort = (24.0 * living.comfort_hours.unwrap()
        + 16.0 * study.comfort_hours.unwrap()
        + 10.0 * attic.comfort_hours.unwrap())
        / 50.0;
    let expected_unmet = (24.0 * living.unmet_load_hours.unwrap()
        + 16.0 * study.unmet_load_hours.unwrap()
        + 10.0 * attic.unmet_load_hours.unwrap())
        / 50.0;
    assert!((metrics.comfort_hours.unwrap() - expected_comfort).abs() < 1e-12);
    assert!((metrics.unmet_load_hours.unwrap() - expected_unmet).abs() < 1e-12);
    assert_eq!(
        metrics.worst_zone_unmet_load_hours,
        Some(
            living
                .unmet_load_hours
                .unwrap()
                .max(study.unmet_load_hours.unwrap())
                .max(attic.unmet_load_hours.unwrap())
        )
    );
}
