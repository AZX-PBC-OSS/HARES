//! A constant setpoint override replaces the schedule and HPXML setpoint
//! sources (the OD-2 site 6 acceptance), and the dwelling-level setpoint
//! chain records the override in the runtime tier beside the band the
//! unmet load evaluates.
//!
//! The thermostat reads a schedule column, then the HPXML profile, then the
//! config's constant setpoint (`hvac_core.rs` init's "Build setpoint
//! sources: CSV column > daily profile > constant"), so an override of
//! `setpoint.heating_setpoint_c` was accepted and never applied whenever
//! the resolution had stamped a source for the side. The merge
//! (`merged_equipment_config`) removes the matching `*_setpoint_source`
//! when the override sets the constant, so the override is the tier the
//! engine reads.
//!
//! The fixture is `tests/fixtures/hpxml/ochre_samples/base.xml` (heating
//! setpoint 68 F, cooling 78 F, no schedule file: the generated schedule
//! carries no setpoint column, so each side resolves to the HPXML tier),
//! over the Denver TMY3 weather, 24 h at 900 s, no warm-up.

use std::path::PathBuf;

use arrow::array::{Array, Float64Array, RecordBatch};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, StepResult};
use hares_equipment::{EquipmentConfig, EquipmentRegistry, HvacSetpointConfig, IdealHvacConfig};
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_types::{ControlSignal, DRLevel, HaresError, HvacControllerUpdate};
use serde_json::json;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// The named ochre sample over the Denver TMY3 weather with the repo
/// defaults, a 24 h run at 900 s starting 2023-01-15 00:00 UTC-7, no warm-up,
/// one full-verbosity frame report to memory, the dwelling-level overrides
/// and optional `setpoint_deadband_c` as given.
fn dwelling_for_with_deadband(
    hpxml: &str,
    overrides: Option<serde_json::Value>,
    deadband_c: Option<f64>,
) -> Dwelling {
    let deadband = deadband_c.map_or_else(String::new, |d| format!("setpoint_deadband_c = {d}\n"));
    let sim_toml = format!(
        r#"
start_time = "2023-01-15T00:00:00-07:00"
duration = 86400
time_res = 900
warmup = "disabled"
master_seed = 0
{deadband}
[[reports]]
name = "frame"
selection = {{ verbosity = 8 }}
destination = "memory"
"#
    );
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("tests/fixtures/hpxml/ochre_samples")
                .join(hpxml),
        ),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            overrides,
            1,
            None,
        ),
    };
    Dwelling::from_config(config).expect("the dwelling builds")
}

/// The named ochre sample with the given overrides and default deadband.
fn dwelling_for(hpxml: &str, overrides: Option<serde_json::Value>) -> Dwelling {
    dwelling_for_with_deadband(hpxml, overrides, None)
}

/// base.xml with the given overrides.
fn dwelling(overrides: Option<serde_json::Value>) -> Dwelling {
    dwelling_for("base.xml", overrides)
}

/// base.xml with the config's `setpoint_deadband_c` set when given.
fn dwelling_with_deadband(
    overrides: Option<serde_json::Value>,
    deadband_c: Option<f64>,
) -> Dwelling {
    dwelling_for_with_deadband("base.xml", overrides, deadband_c)
}

fn column_values(batches: &[RecordBatch], name: &str) -> Vec<f64> {
    let mut values = Vec::new();
    for batch in batches {
        let Some(position) = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == name)
        else {
            continue;
        };
        let column = batch
            .column(position)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("'{name}' is a float64 column"));
        values.extend(column.iter().map(|v| v.unwrap_or(f64::NAN)));
    }
    values
}

/// The named column's cells as `Option<f64>`, nulls preserved.
fn column_cells(batches: &[RecordBatch], name: &str) -> Vec<Option<f64>> {
    let mut values = Vec::new();
    for batch in batches {
        let Some(position) = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == name)
        else {
            continue;
        };
        let column = batch
            .column(position)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("'{name}' is a float64 column"));
        values.extend((0..column.len()).map(|row| column.is_valid(row).then(|| column.value(row))));
    }
    values
}

/// The override's constant is the heating setpoint on every step: the
/// merge removed the HPXML setpoint source the resolution stamped, so the
/// constant is the tier the engine reads.
#[test]
fn constant_setpoint_override_applies() {
    let mut dwelling = dwelling(Some(json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 25.0}},
    })));
    dwelling.simulate().expect("the run completes");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    let setpoints = column_values(&batches, "Gas Furnace Setpoint (C)");
    assert_eq!(
        setpoints.len(),
        96,
        "one heating setpoint per step of the 24 h run"
    );
    for (step, setpoint) in setpoints.iter().enumerate() {
        assert_eq!(
            *setpoint, 25.0,
            "step {step}: the override's constant must be the heating setpoint"
        );
    }

    let scheduled = column_values(&batches, "Scheduled Heating Setpoint (C)");
    assert_eq!(scheduled.len(), 96, "one schedule-stage value per step");
    for (step, setpoint) in scheduled.iter().enumerate() {
        assert_eq!(
            *setpoint, 25.0,
            "step {step}: the schedule stage reads the override's constant"
        );
    }
}

/// Both sides named by constants whose gap violates the deadband is a
/// construction error: named-constant sides never move, so there is no
/// axis to open the gap on and a silent re-center would run a pair the
/// config did not set while the read-back recorded the constants as the
/// tiers the engine reads. The same both-named rule the control-signal
/// tier raises.
#[test]
fn both_named_constant_deadband_violation_is_a_construction_error() {
    let err = build_err(Some(json!({
        "Gas Furnace": {"setpoint": {
            "heating_setpoint_c": 25.0,
            "cooling_setpoint_c": 24.0,
        }},
    })));
    let message = err.to_string();
    assert!(
        message.contains("'Gas Furnace'"),
        "the error names the equipment: {message}"
    );
    assert!(
        message.contains("heating setpoint 25") && message.contains("cooling setpoint 24"),
        "the error names both constants: {message}"
    );
    assert!(
        message.contains("named constants are never moved"),
        "the error states the rule: {message}"
    );
}

/// A heating override above the surviving cooling tier: the constant is the
/// heating tier and the HPXML profile the surviving cooling tier, and the
/// run delivers heating and cooling on the same steps (the furnace's tiers
/// cross, while the schedule column keeps the air conditioner cooling). The
/// init's static check cannot see the surviving schedule, so the run warns
/// once at the first simultaneous-delivery step, naming the equipment and
/// both tiers, and counts every such step in the run health.
#[test]
fn a_heating_override_across_the_surviving_cooling_tier_warns_once_and_counts() {
    let dir = tempfile::tempdir().expect("temp dir");
    let schedule_path = dir.path().join("schedule.csv");
    let mut csv = String::from(
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,\
         hot_water_clothes_washer,hot_water_dishwasher,cooling_setpoint\n",
    );
    let start = chrono::DateTime::parse_from_rfc3339("2023-01-15T00:00:00-07:00")
        .expect("the start parses");
    for offset_s in (0..96).map(|step| 900 * step as i64) {
        let instant = start + chrono::Duration::seconds(offset_s);
        csv.push_str(&format!("{instant},1.0,0.1,0.1,0.1,0.1,0.1,0.1,68.0\n"));
    }
    std::fs::write(&schedule_path, &csv).expect("the schedule writes");

    let sim_toml = r#"
start_time = "2023-01-15T00:00:00-07:00"
duration = 86400
time_res = 900
warmup = "disabled"
master_seed = 0

[[reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"
"#
    .to_string();
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            Some(json!({
                "Gas Furnace": {"setpoint": {"heating_setpoint_c": 26.0}},
            })),
            1,
            None,
        ),
    };
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    let run = dwelling.simulate().expect("the run completes");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    // The scenario's premise: the crossed tiers deliver heating and cooling
    // on the same steps of the January day.
    let heating = column_values(&batches, "HVAC Heating Delivered (W)");
    let cooling = column_values(&batches, "HVAC Cooling Delivered (W)");
    assert_eq!(heating.len(), 96, "one heating delivery per step");
    let simultaneous = heating
        .iter()
        .zip(cooling.iter())
        .filter(|(h, c)| **h > 0.0 && **c > 0.0)
        .count();
    assert!(
        simultaneous > 0,
        "the scenario's premise: the January day delivers heating and cooling on the \
         same steps, got none"
    );

    // The warnings: each unit whose tiers cross warns once per run,
    // naming the equipment and both tiers. The furnace's surviving
    // cooling tier is the HPXML profile (78 F, 25.5556 C) below the
    // override's 26 C heating tier.
    let cross_tier: Vec<_> = run
        .warnings
        .iter()
        .filter(|w| w.message.contains("below the required deadband"))
        .collect();
    assert!(
        cross_tier.iter().any(|w| w.source.as_ref() == "Gas Furnace"
            && w.message.contains("heating setpoint 26")
            && w.message.contains("cooling setpoint 25.5555")),
        "the furnace's override crosses its surviving HPXML cooling tier: {:?}",
        cross_tier
            .iter()
            .map(|w| (&w.source, &w.message))
            .collect::<Vec<_>>()
    );
    let furnace_warnings = cross_tier
        .iter()
        .filter(|w| w.source.as_ref() == "Gas Furnace")
        .count();
    assert_eq!(
        furnace_warnings, 1,
        "the collision warns once per run for the crossed unit"
    );
    assert!(
        !cross_tier
            .iter()
            .any(|w| w.source.as_ref() == "Air Conditioner"),
        "the air conditioner's non-inverted pair is not a collision: {:?}",
        cross_tier
            .iter()
            .map(|w| (&w.source, &w.message))
            .collect::<Vec<_>>()
    );
    for warning in &cross_tier {
        assert!(
            warning.step_index.is_some(),
            "the warning is stamped with the step it fired in: {warning:?}"
        );
    }

    // The count: every collision step of the crossed unit, exactly once
    // per step. The single-commit control pass resolves the unit's setpoint
    // pair once, so the run counts 96 steps; the former two-pass pipeline
    // double-counted each step.
    assert_eq!(
        run.health.cross_tier_deadband_events, 96,
        "the run health must count the crossed unit once per step (96)"
    );
}

/// The merge-time scan: a surviving schedule whose knowable coldest step
/// sits below the override's heating constant warns at construction,
/// naming both values; a schedule kind whose values the config does not
/// carry (a schedule-file column) leaves the crossing to the runtime's
/// count.
#[test]
fn a_constant_across_the_surviving_schedule_warns_at_construction() {
    let mut dwelling = dwelling(Some(json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 26.0}},
    })));
    let run = dwelling.simulate().expect("the run completes");
    let scanned: Vec<_> = run
        .warnings
        .iter()
        .filter(|w| w.message.contains("crosses the surviving cooling schedule"))
        .collect();
    assert_eq!(scanned.len(), 1, "one scan warning for the furnace");
    let warning = scanned[0];
    assert_eq!(
        warning.source.as_ref(),
        "Gas Furnace",
        "the warning names the equipment in its source"
    );
    let message = warning.message.clone();
    assert!(
        message.contains("26") && message.contains("25.5555"),
        "the warning names both values: {message}"
    );
}

fn build_err(overrides: Option<serde_json::Value>) -> hares_types::HaresError {
    let sim_toml = r#"
start_time = "2023-01-15T00:00:00-07:00"
duration = 86400
time_res = 900
warmup = "disabled"
master_seed = 0

[[reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"
"#
    .to_string();
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: None,
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            overrides,
            1,
            None,
        ),
    };
    match Dwelling::from_config(config) {
        Err(err) => err,
        Ok(_) => panic!("the dwelling must not build"),
    }
}

/// A schedule column's setpoint is no exemption: the override replaces the
/// schedule-file source the same way. The run carries a constant
/// `heating_setpoint` column of 68 F (20 C after the parse's Fahrenheit
/// conversion); the override's 25 C must be the tier the engine reads.
#[test]
fn constant_setpoint_override_replaces_the_schedule_column() {
    let dir = tempfile::tempdir().expect("temp dir");
    let schedule_path = dir.path().join("schedule.csv");
    let mut csv = String::from(
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,\
         hot_water_clothes_washer,hot_water_dishwasher,heating_setpoint\n",
    );
    let start = chrono::DateTime::parse_from_rfc3339("2023-01-15T00:00:00-07:00")
        .expect("the start parses");
    for offset_s in (0..96).map(|step| 900 * step as i64) {
        let instant = start + chrono::Duration::seconds(offset_s);
        csv.push_str(&format!("{instant},1.0,0.1,0.1,0.1,0.1,0.1,0.1,68.0\n"));
    }
    std::fs::write(&schedule_path, &csv).expect("the schedule writes");

    let sim_toml = r#"
start_time = "2023-01-15T00:00:00-07:00"
duration = 86400
time_res = 900
warmup = "disabled"
master_seed = 0

[[reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"
"#
    .to_string();
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(&sim_toml).expect("the config parses"),
            Some(json!({
                "Gas Furnace": {"setpoint": {"heating_setpoint_c": 25.0}},
            })),
            1,
            None,
        ),
    };
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    dwelling.simulate().expect("the run completes");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    let setpoints = column_values(&batches, "Gas Furnace Setpoint (C)");
    assert_eq!(
        setpoints.len(),
        96,
        "one heating setpoint per step of the 24 h run"
    );
    for (step, setpoint) in setpoints.iter().enumerate() {
        assert_eq!(
            *setpoint, 25.0,
            "step {step}: the override must replace the schedule column"
        );
    }
}

/// A split gas furnace and central AC bind the dwelling-level setpoint
/// chain per axis: the heating chain carries the furnace's own setpoint
/// tiers, the cooling chain the AC's. With no override the runtime cells
/// are Arrow null while the scheduled cells carry each unit's resolved
/// setpoint, so a split home records both chains rather than one unit's.
#[test]
fn split_furnace_and_ac_record_their_own_setpoint_chains() {
    let mut dwelling = dwelling(None);
    dwelling.simulate().expect("the run completes");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    let scheduled_heating = column_cells(&batches, "Scheduled Heating Setpoint (C)");
    let scheduled_cooling = column_cells(&batches, "Scheduled Cooling Setpoint (C)");
    let furnace = column_cells(&batches, "Gas Furnace Setpoint (C)");
    let ac = column_cells(&batches, "Air Conditioner Setpoint (C)");
    assert_eq!(scheduled_heating.len(), 96, "one row per step");
    assert_eq!(scheduled_cooling.len(), 96, "one row per step");

    for (step, ((heating, cooling), (furnace, ac))) in scheduled_heating
        .iter()
        .zip(&scheduled_cooling)
        .zip(furnace.iter().zip(&ac))
        .enumerate()
    {
        assert!(
            heating.is_some() && cooling.is_some(),
            "step {step}: both chains are recorded, got {heating:?} and {cooling:?}"
        );
        assert_eq!(
            heating.map(f64::to_bits),
            furnace.map(f64::to_bits),
            "step {step}: the heating chain is the furnace's own setpoint"
        );
        assert_eq!(
            cooling.map(f64::to_bits),
            ac.map(f64::to_bits),
            "step {step}: the cooling chain is the AC's own setpoint"
        );
    }

    for (step, cell) in column_cells(&batches, "Runtime Heating Setpoint (C)")
        .iter()
        .enumerate()
    {
        assert!(
            cell.is_none(),
            "step {step}: no heating override is active, so the runtime cell is null"
        );
    }
    for (step, cell) in column_cells(&batches, "Runtime Cooling Setpoint (C)")
        .iter()
        .enumerate()
    {
        assert!(
            cell.is_none(),
            "step {step}: no cooling override is active, so the runtime cell is null"
        );
    }
}

/// An active runtime override is recorded in the runtime column: the
/// steps before the override are null, the steps after carry the valid
/// `0.0 C` the signal set. A `0.0` override is a real value, distinct from
/// the inactive null.
#[test]
fn an_active_control_override_writes_the_runtime_setpoint() {
    let mut dwelling = dwelling(None);
    dwelling.step().expect("step before the override");
    dwelling.step().expect("second step before the override");
    dwelling
        .apply_control_validated(
            "Gas Furnace",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(0.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .expect("the 0.0 C heating override is valid");
    for _ in 0..4 {
        dwelling.step().expect("step after the override");
    }
    dwelling.finish().expect("finish flushes the frame");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    let runtime = column_cells(&batches, "Runtime Heating Setpoint (C)");
    assert_eq!(runtime.len(), 6, "six recorded steps");
    assert!(
        runtime[0].is_none() && runtime[1].is_none(),
        "the steps before the override carry no runtime value, got {runtime:?}"
    );
    for (step, cell) in runtime.iter().enumerate().skip(2) {
        assert_eq!(
            *cell,
            Some(0.0),
            "step {step}: the active 0.0 C override is a valid 0.0, not null"
        );
    }
}

/// A demand-response offset is recorded in the runtime column: the simple
/// heating rule composes the offset onto the scheduled tier, so a
/// `Moderate` event sheds 1 C and the runtime cell is the scheduled
/// setpoint minus the offset.
#[test]
fn a_demand_response_offset_appears_in_the_runtime_setpoint() {
    let mut dwelling = dwelling(None);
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
    dwelling.step().expect("step with the event");
    dwelling.finish().expect("finish flushes the frame");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();

    let scheduled = column_cells(&batches, "Scheduled Heating Setpoint (C)");
    let runtime = column_cells(&batches, "Runtime Heating Setpoint (C)");
    assert!(runtime[0].is_none(), "no offset before the event");
    assert!(
        runtime[1].is_some(),
        "the event composes a runtime offset, got {:?}",
        runtime[1]
    );
    assert_eq!(
        runtime[1],
        scheduled[1].map(|scheduled| scheduled - 1.0),
        "the runtime tier is the scheduled setpoint minus the moderate offset"
    );
}

/// The signed unmet load is `0.0` inside the active band and the exact
/// signed gap outside it: an override that lifts the heating bound above
/// the indoor temperature records a negative gap, and one that drops the
/// cooling bound below it records a positive gap.
#[test]
fn the_unmet_load_is_zero_inside_the_band_and_signed_outside_it() {
    let indoor_of = |batches: &[RecordBatch]| column_cells(batches, "Temperature - Indoor (C)");

    // Inside the band: the furnace holds the zone inside its resolved band.
    let mut inside = dwelling(None);
    inside.simulate().expect("the run completes");
    let inside_batches: Vec<RecordBatch> = inside.flushed_batches().to_vec();
    let inside_load = column_cells(&inside_batches, "Unmet HVAC Load (C)");
    assert_eq!(inside_load.len(), 96, "one row per step");
    assert!(
        inside_load.contains(&Some(0.0)),
        "a served step inside the band records an exact 0.0"
    );

    // Below the heating bound: the override lifts the bound to 29.5 C, above
    // the zone, so the gap is the zone temperature minus the bound.
    let mut cold = dwelling(None);
    cold.step().expect("step before the override");
    cold.apply_control_validated(
        "Gas Furnace",
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(30.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
        None,
    )
    .expect("the 30 C heating override is valid");
    cold.step().expect("step with the override");
    cold.finish().expect("finish flushes the frame");
    let cold_batches: Vec<RecordBatch> = cold.flushed_batches().to_vec();
    let cold_indoor = indoor_of(&cold_batches);
    let cold_load = column_cells(&cold_batches, "Unmet HVAC Load (C)");
    let expected = cold_indoor[1].expect("the indoor temperature is recorded") - (30.0 - 0.5);
    assert_eq!(
        cold_load[1].map(f64::to_bits),
        Some(expected.to_bits()),
        "the heating breach is the zone temperature minus the widened bound"
    );
    assert!(cold_load[1].expect("a heating breach records a value") < 0.0);

    // Above the cooling bound: the override drops the bound to 5.5 C, below
    // the zone, so the gap is the zone temperature minus the bound. A second
    // override drops the heating bound to 9.5 C so the zone stays inside it
    // and only the cooling gap contributes.
    let mut hot = dwelling(None);
    hot.step().expect("step before the override");
    hot.apply_control_validated(
        "Gas Furnace",
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(10.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
        None,
    )
    .expect("the 10 C heating override is valid");
    hot.apply_control_validated(
        "Air Conditioner",
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(5.0),
            deadband_c: None,
        },
        None,
    )
    .expect("the 5 C cooling override is valid");
    hot.step().expect("step with the override");
    hot.finish().expect("finish flushes the frame");
    let hot_batches: Vec<RecordBatch> = hot.flushed_batches().to_vec();
    let hot_indoor = indoor_of(&hot_batches);
    let hot_load = column_cells(&hot_batches, "Unmet HVAC Load (C)");
    let expected = hot_indoor[1].expect("the indoor temperature is recorded") - (5.0 + 0.5);
    assert_eq!(
        hot_load[1].map(f64::to_bits),
        Some(expected.to_bits()),
        "the cooling breach is the zone temperature minus the widened bound"
    );
    assert!(hot_load[1].expect("a cooling breach records a value") > 0.0);
}

/// The unmet load reads `SimulationConfig.setpoint_deadband_c`, defaulting
/// to `1.0 C`: the same heating breach widens with a wider configured
/// deadband, so the recorded gap moves by exactly half the deadband's
/// increase.
#[test]
fn the_unmet_load_respects_the_configured_deadband() {
    let load_with_deadband = |deadband_c: Option<f64>| -> (f64, f64) {
        let mut dwelling = dwelling_with_deadband(None, deadband_c);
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
        dwelling.step().expect("step with the override");
        dwelling.finish().expect("finish flushes the frame");
        let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();
        let indoor = column_cells(&batches, "Temperature - Indoor (C)")[1]
            .expect("the indoor temperature is recorded");
        let load = column_cells(&batches, "Unmet HVAC Load (C)")[1]
            .expect("the heating breach records a value");
        (indoor, load)
    };

    let (default_indoor, default_load) = load_with_deadband(None);
    assert_eq!(
        default_load.to_bits(),
        (default_indoor - (30.0 - 0.5)).to_bits(),
        "the default deadband is 1.0 C"
    );

    let (wide_indoor, wide_load) = load_with_deadband(Some(4.0));
    assert_eq!(
        wide_load.to_bits(),
        (wide_indoor - (30.0 - 2.0)).to_bits(),
        "the configured deadband widens the band"
    );
}

/// An instance-layer constant setpoint is the tier the engine reads for the
/// targeted unit alone: the resolved model reports the override for
/// `Gas Furnace #2` and leaves its numbered siblings on their resolved
/// sources.
#[test]
fn instance_setpoint_override_updates_only_targeted_unit_readback() {
    let baseline = dwelling_for("base-hvac-multiple.xml", None);
    let dwelling = dwelling_for(
        "base-hvac-multiple.xml",
        Some(json!({"Gas Furnace #2": {"setpoint": {"heating_setpoint_c": 25.0}}})),
    );

    let model = dwelling.resolved_model();
    let targeted = model
        .equipment
        .iter()
        .find(|eq| eq.name == "Gas Furnace #2")
        .expect("the second gas furnace assembles");
    assert_eq!(
        targeted.heating_setpoint,
        Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: 25.0 }),
        "the targeted unit reads the instance-layer constant"
    );
    for sibling in ["Gas Furnace #1", "Gas Furnace #3"] {
        let equipment = model
            .equipment
            .iter()
            .find(|eq| eq.name == sibling)
            .unwrap_or_else(|| panic!("{sibling} assembles"));
        let baseline_equipment = baseline
            .resolved_model()
            .equipment
            .iter()
            .find(|eq| eq.name == sibling)
            .unwrap_or_else(|| panic!("{sibling} assembles in the baseline"));
        assert_eq!(
            equipment.heating_setpoint, baseline_equipment.heating_setpoint,
            "{sibling} keeps its baseline source rather than reading the targeted unit's constant"
        );
    }
}

/// The ResStock `bldg0352714` home: a gas furnace whose HPXML `HVACControl`
/// declares a non-inverted 75 F / 78 F heating/cooling pair (gap ~1.67 C)
/// over its county weather, with no schedule-file setpoint column.
fn bldg0352714_dwelling() -> Dwelling {
    let root = project_root();
    let sim_toml = r#"
start_time = "2018-01-01T00:00:00-08:00"
duration = 86400
time_res = 900
warmup = "disabled"
master_seed = 0

[[reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"
"#;
    let config = DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/resstock/2025.1/bldg0352714/home.xml")),
        schedule: Some(InputSource::Path(
            root.join("tests/fixtures/resstock/2025.1/bldg0352714/in.schedules.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("tests/fixtures/resstock/2025.1/weather/G5300330_2018.csv"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("the config parses"),
            None,
            1,
            None,
        ),
    };
    Dwelling::from_config(config).expect("the bldg0352714 dwelling builds")
}

/// `bldg0352714`'s non-inverted 75 F / 78 F pair must survive HPXML
/// resolution verbatim: the 75 F heating setpoint is the tier the engine
/// reads, with no reconciliation record and no cross-tier warning. The old
/// 2 C floor silently lowered this valid pair to 23.72 C.
#[test]
fn resstock_non_inverted_setpoints_pass_through_verbatim() {
    let mut dwelling = bldg0352714_dwelling();

    let expected_heating_c = hares_physics::units::temperature_f_to_c(75.0);
    let model = dwelling.resolved_model();
    let furnace = model
        .equipment
        .iter()
        .find(|eq| eq.name == "Gas Furnace")
        .expect("the bldg0352714 gas furnace assembles");
    match furnace
        .heating_setpoint
        .as_ref()
        .expect("the furnace reads a heating setpoint")
    {
        hares_input::SetpointSource::Hpxml { weekday_c, .. } => {
            assert!(
                (weekday_c[0] - expected_heating_c).abs() < 1e-9,
                "the 75 F heating setpoint must pass through verbatim, got {} C",
                weekday_c[0]
            );
        }
        other => panic!("expected the HPXML profile source, got {other:?}"),
    }

    let reconciliations = dwelling
        .setpoints_reconciled()
        .get("Gas Furnace")
        .expect("the furnace's reconciliation slot is recorded");
    assert!(
        reconciliations.is_none(),
        "the non-inverted pair must not be reconciled, got {reconciliations:?}"
    );

    let warnings = dwelling.take_warnings();
    assert!(
        !warnings.iter().any(|w| w.source.as_ref() == "Gas Furnace"),
        "the non-inverted pair must raise no construction warning: {warnings:?}"
    );

    // The run reads the same verbatim tier: the furnace's runtime setpoint is
    // the profile's 75 F on the 75 F hours and 69 F on the setback hours, so
    // the fix reaches the engine, not only the resolved read-back.
    dwelling.simulate().expect("the run completes");
    let batches: Vec<RecordBatch> = dwelling.flushed_batches().to_vec();
    let setpoints = column_values(&batches, "Gas Furnace Setpoint (C)");
    assert_eq!(setpoints.len(), 96, "24 h at 900 s");
    for (step, value) in setpoints.iter().enumerate() {
        let hour = (step / 4) % 24;
        let expected_f = if hour == 0 || hour >= 10 { 75.0 } else { 69.0 };
        let expected_c = hares_physics::units::temperature_f_to_c(expected_f);
        assert_eq!(
            value.to_bits(),
            expected_c.to_bits(),
            "step {step} (hour {hour}): the runtime heating setpoint must be the HPXML profile's \
             {expected_f} F verbatim, got {value} C"
        );
    }
}

fn assert_step_bitwise(actual: &StepResult, expected: &StepResult, context: &str) {
    assert_eq!(actual.timestamp, expected.timestamp, "{context}: timestamp");
    for (field, actual, expected) in [
        (
            "net_electric_power_w",
            actual.net_electric_power_w,
            expected.net_electric_power_w,
        ),
        (
            "hvac_heating_w",
            actual.hvac_heating_w,
            expected.hvac_heating_w,
        ),
        (
            "hvac_cooling_w",
            actual.hvac_cooling_w,
            expected.hvac_cooling_w,
        ),
        ("gas_power_w", actual.gas_power_w, expected.gas_power_w),
    ] {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "{context}: {field} differs on bits"
        );
    }
    assert_eq!(
        actual.zone_temperatures_c.len(),
        expected.zone_temperatures_c.len(),
        "{context}: zone count differs"
    );
    for ((actual_zone, actual_temp), (expected_zone, expected_temp)) in actual
        .zone_temperatures_c
        .iter()
        .zip(&expected.zone_temperatures_c)
    {
        assert_eq!(actual_zone, expected_zone, "{context}: zone id differs");
        assert_eq!(
            actual_temp.to_bits(),
            expected_temp.to_bits(),
            "{context}: zone {actual_zone:?} temperature differs on bits"
        );
    }
}

/// A live controller metadata mutation leaves the simulation state, step
/// outputs, and resolved parameters of an otherwise identical twin untouched.
#[test]
fn live_controller_mutation_does_not_perturb_simulation_state() {
    let mut mutated = dwelling(None);
    let mut twin = dwelling(None);
    for step in 0..4 {
        let a = mutated.step().expect("mutated twin steps");
        let b = twin.step().expect("unmutated twin steps");
        assert_step_bitwise(&a, &b, &format!("pre-mutation step {step}"));
    }
    let parameters_before: Vec<_> = mutated
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();

    assert!(
        mutated
            .update_hvac_controller(
                "Gas Furnace",
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    line_voltage_controller: Some(true),
                    remote_dr_addressable: Some(true),
                    ..HvacControllerUpdate::default()
                },
            )
            .expect("the controller update applies")
    );
    let controller = mutated
        .hvac_controller("Gas Furnace")
        .expect("lookup succeeds")
        .expect("the furnace has a controller");
    assert_eq!(controller.smart_thermostat(), Some(true));
    assert_eq!(controller.line_voltage_controller(), Some(true));
    assert_eq!(controller.remote_dr_addressable(), Some(true));
    assert_eq!(controller.deadband_precision_c(), 1.0);
    let entry = mutated
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == "Gas Furnace")
        .expect("the furnace is in the resolved model");
    assert_eq!(entry.hvac_controller, Some(controller));
    let parameters_after: Vec<_> = mutated
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();
    assert_eq!(
        parameters_before, parameters_after,
        "live controller mutation leaves resolved parameters untouched"
    );

    for step in 0..6 {
        let a = mutated.step().expect("mutated dwelling steps");
        let b = twin.step().expect("unmutated twin steps");
        assert_step_bitwise(&a, &b, &format!("post-mutation step {step}"));
    }
}

/// A fleet-wide controller update that any target rejects leaves every HVAC
/// unit's controller and resolved entry untouched.
#[test]
fn update_all_controller_rejects_a_gap_violation_without_partial_mutation() {
    let mut dwelling = dwelling(None);
    let config = EquipmentConfig::from_typed(
        "Ideal HVAC".to_string(),
        "Ideal HVAC".to_string(),
        IdealHvacConfig {
            zone_id: Some(1),
            fraction_heating_load_served: Some(0.0),
            fraction_cooling_load_served: Some(0.0),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(30.0),
                cooling_setpoint_c: Some(35.0),
                ..HvacSetpointConfig::default()
            },
            ..IdealHvacConfig::default()
        },
    )
    .expect("the ideal HVAC config builds");
    let mut ideal = EquipmentRegistry::new()
        .create("Ideal HVAC", config.clone())
        .expect("the ideal HVAC creates");
    ideal
        .init(&config, dwelling.latest_env())
        .expect("the ideal HVAC initializes");
    dwelling
        .add_equipment(ideal)
        .expect("the ideal HVAC joins the dwelling");

    let names: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|eq| eq.hvac_controller().is_some())
        .map(|eq| eq.descriptor().name.clone())
        .collect();
    assert!(
        names.len() >= 3,
        "the dwelling carries the furnace, air conditioner, and ideal unit: {names:?}"
    );
    let before: Vec<_> = names
        .iter()
        .map(|name| {
            let controller = dwelling.hvac_controller(name).expect("lookup succeeds");
            let entry = dwelling
                .resolved_model()
                .equipment
                .iter()
                .find(|entry| entry.name == *name)
                .expect("the unit is in the resolved model")
                .hvac_controller;
            (controller, entry)
        })
        .collect();

    let err = dwelling
        .update_all_hvac_controllers(HvacControllerUpdate {
            deadband_precision_c: Some(10.0),
            ..HvacControllerUpdate::default()
        })
        .expect_err("the ideal unit rejects a band wider than its setpoint gap");
    assert!(matches!(err, HaresError::Control(_)), "{err:?}");
    for (name, (expected_controller, expected_entry)) in names.iter().zip(before) {
        let controller = dwelling.hvac_controller(name).expect("lookup succeeds");
        assert_eq!(controller, expected_controller, "{name}");
        let entry = dwelling
            .resolved_model()
            .equipment
            .iter()
            .find(|entry| entry.name == *name)
            .expect("the unit is in the resolved model")
            .hvac_controller;
        assert_eq!(entry, expected_entry, "{name}");
    }
}
