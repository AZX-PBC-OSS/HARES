//! The end-use rollup classifies equipment by its typed end use, never by
//! its name string.
//!
//! The rollup's three surfaces all read the typed
//! `EquipmentDescriptor::end_use` through the catalogue: the end-use
//! aggregate columns the schema carries, the per-equipment accumulation
//! `record_step` writes into them, and the run metrics' per-end-use
//! energy and peak. The name classifiers they replace
//! (`equipment_name_to_end_use`, `is_ev`, `is_hvac_or_wh` and kin) matched
//! literal names or substrings, so an instance-qualified name
//! (`"PV #1"`) fell to `EndUse::OTHER` and a name that merely contains an
//! end-use word (`"Television"`, `"Pool Heater"`) was misgrouped.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::record_batch::RecordBatch;
use hares_core::{Dwelling, DwellingConfig, RunResult};
use hares_equipment::Equipment;

mod common;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The run the entry's acceptance list names: the HPXML fixture with
/// `tests/fixtures/weather/test_location.epw`, from
/// 2023-01-01T00:00:00-07:00 for 2 days at 3600 s, warm-up disabled, with
/// a Timestep memory report of the verbosity-8 selection (the only
/// selection that holds every name-gated column).
///
/// The schedule is `data/examples/BEopt_example_schedule.csv`; both
/// fixtures assemble with it as it stands, so the entry's "added as a
/// constant 0.5" column list is empty for them.
fn run_fixture(hpxml_name: &str) -> Arc<RunResult> {
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("tests/fixtures/hpxml/ochre_samples")
                .join(hpxml_name),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/weather/test_location.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(
                "start_time = \"2023-01-01T00:00:00-07:00\"\n\
                 duration = 172800\n\
                 time_res = 3600\n\
                 warmup = \"disabled\"\n\
                 output_chunk_size = 64\n\
                 \n\
                 [[reports]]\n\
                 name = \"frame\"\n\
                 selection = { verbosity = 8 }\n\
                 destination = \"memory\"\n",
            )
            .expect("the acceptance run's config parses"),
            None,
            100,
            None,
        ),
        zone_manifest: None,
    };
    let mut dwelling =
        Dwelling::from_config(config).unwrap_or_else(|err| panic!("assemble {hpxml_name}: {err}"));
    dwelling
        .simulate()
        .unwrap_or_else(|err| panic!("run {hpxml_name}: {err}"))
}

/// The named report's batches, flattened to one (column name, values) map
/// over the run's rows.
fn report_columns(result: &RunResult) -> Vec<(String, Vec<f64>)> {
    batches_columns(result.reports[0].batches())
}

/// The named report's batches, flattened to one (column name, values) map.
fn batches_columns(batches: &[RecordBatch]) -> Vec<(String, Vec<f64>)> {
    assert!(!batches.is_empty(), "the memory report retains batches");
    let schema = batches[0].schema();
    let mut columns: Vec<(String, Vec<f64>)> = schema
        .fields()
        .iter()
        .filter(|f| f.name() != "Time")
        .map(|f| (f.name().clone(), Vec::new()))
        .collect();
    for batch in batches {
        for (name, values) in &mut columns {
            let array = batch
                .column_by_name(name)
                .and_then(|a| a.as_any().downcast_ref::<Float64Array>())
                .unwrap_or_else(|| panic!("column '{name}' is a Float64 array"));
            for row in 0..batch.num_rows() {
                values.push(if array.is_null(row) {
                    f64::NAN
                } else {
                    array.value(row)
                });
            }
        }
    }
    columns
}

/// `instance_qualified_equipment_rolls_up_by_typed_end_use`:
/// `tests/fixtures/hpxml/ochre_samples/base-pv.xml` declares two PV
/// systems (`PVSystem1`, `PVSystem2`), built as `"PV #1"` and `"PV #2"`;
/// both roll up under `EndUse::PV` and the PV end-use column equals their
/// sum.
#[test]
fn instance_qualified_equipment_rolls_up_by_typed_end_use() {
    let result = run_fixture("base-pv.xml");
    let columns = report_columns(&result);
    let column = |name: &str| -> Vec<f64> {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the schema carries '{name}'"))
            .1
            .clone()
    };
    let pv1 = column("PV #1 Electric Power (kW)");
    let pv2 = column("PV #2 Electric Power (kW)");
    let pv_aggregate = column("PV End Use Electric Power (kW)");
    assert_eq!(pv1.len(), pv_aggregate.len());
    for row in 0..pv_aggregate.len() {
        let expected = pv1[row] + pv2[row];
        assert_eq!(
            pv_aggregate[row], expected,
            "row {row}: the PV end-use aggregate must equal the two PV systems' sum"
        );
    }
    // And the Other aggregate carries none of their power: the two
    // systems are the fixture's only PV equipment, and no other
    // equipment's typed end use is PV.
}

/// `pool_and_hot_tub_heaters_are_not_hvac`:
/// `tests/fixtures/hpxml/ochre_samples/base-misc-loads-large-uncommon.xml`
/// (a pool with a gas-fired heater, `Pool1Heater`, and a hot tub with an
/// electric resistance heater, `HotTub1Heater`): each heater rolls up
/// under its own end use and has no HVAC columns.
#[test]
fn pool_and_hot_tub_heaters_are_not_hvac() {
    let result = run_fixture("base-misc-loads-large-uncommon.xml");
    let columns = report_columns(&result);
    let names: BTreeSet<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();

    // Each heater's own end-use aggregate exists.
    for aggregate in [
        "Pool Heater End Use Electric Power (kW)",
        "Spa Heater End Use Electric Power (kW)",
    ] {
        assert!(
            names.contains(aggregate),
            "the schema carries the '{aggregate}' aggregate"
        );
    }
    // And neither heater carries the HVAC family's columns: the family
    // follows the typed end use, not the "heater" substring.
    let hvac_suffixes = [
        "Setpoint (C)",
        "Capacity (W)",
        "COP (-)",
        "Speed (-)",
        "Main Power (kW)",
        "Fan Power (kW)",
        "Runtime Fraction (-)",
        "Supply Temperature (C)",
        "Return Temperature (C)",
        "Compressor Power (W)",
        "Min On Time (s)",
        "Min Off Time (s)",
    ];
    for heater in ["Pool Heater", "Spa Heater"] {
        for suffix in hvac_suffixes {
            let column = format!("{heater} {suffix}");
            assert!(
                !names.contains(column.as_str()),
                "'{column}' must not exist: the heater is not HVAC by its typed end use"
            );
        }
    }
}

// `misleadingly_named_equipment_classifies_by_its_descriptor`: a unit
// test over the catalogue builder lives in
// `end_use_rollup_catalogue.rs` (it references the typed catalogue
// input's fields, so it is a compile RED at the parent); this file's
// tests run at the parent.

/// A propane furnace's fuel joins the same totals as every other combustion
/// device on both the public step result and the recorded gas meters.
#[test]
fn non_gas_combustion_furnace_closes_step_and_frame_gas_totals() {
    let mut dwelling = build_dwelling_with_overrides(
        "base.xml",
        serde_json::json!({"Gas Furnace": {"fuel_type": "Propane"}}),
        false,
        "verbosity = 8",
    );
    let mut saw_furnace_fuel = false;
    for _ in 0..12 {
        let step = dwelling.step().expect("the propane dwelling steps");
        let furnace_fuel_w = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Gas Furnace")
            .and_then(|eq| eq.core_output().flows.fuel_w)
            .map_or(0.0, |fuel| {
                assert_eq!(fuel.fuel_type, hares_types::FuelType::Propane);
                fuel.consumption_w
            });
        if furnace_fuel_w > 0.0 {
            saw_furnace_fuel = true;
            let equipment_fuel_w: f64 = dwelling
                .equipment()
                .iter()
                .map(|eq| {
                    eq.core_output()
                        .flows
                        .fuel_w
                        .map_or(0.0, |fuel| fuel.consumption_w)
                })
                .sum();
            assert!(
                (step.gas_power_w - equipment_fuel_w).abs() < 1e-9,
                "the step's total gas power {} W must include the propane furnace \
                 and equal all equipment fuel input {equipment_fuel_w} W",
                step.gas_power_w
            );
            break;
        }
    }
    assert!(
        saw_furnace_fuel,
        "the winter fixture must fire its propane furnace"
    );

    let result = dwelling.finish().expect("the propane run finishes");
    let columns = report_columns(&result);
    let total_name = "Total Gas Power (therms/hour)";
    let total = columns
        .iter()
        .find(|(name, _)| name == total_name)
        .expect("the frame carries the total gas meter")
        .1
        .as_slice();
    let instance_columns: Vec<&[f64]> = columns
        .iter()
        .filter(|(name, _)| name.ends_with(" Gas Power (therms/hour)") && name != total_name)
        .map(|(_, values)| values.as_slice())
        .collect();
    assert!(
        instance_columns
            .iter()
            .any(|values| values.iter().any(|value| *value > 0.0)),
        "the frame must exercise a firing combustion device"
    );
    for (row, actual) in total.iter().copied().enumerate() {
        let expected: f64 = instance_columns.iter().map(|values| values[row]).sum();
        assert!(
            (actual - expected).abs() < 1e-9 + 1e-9 * expected.abs(),
            "row {row}: total gas {actual} must equal the combustion-instance sum {expected}"
        );
    }
}

/// A dual-fuel heat pump keeps `FuelType::Electric` on its primary descriptor
/// (so ZIP and end-use classification stay electric) while declaring
/// `CoreCapabilities::FUEL` for its combustion backup. Both gas and non-gas
/// combustion backups must emit a per-equipment gas column and reconcile
/// exactly with `Total Gas Power (therms/hour)` on every row.
#[test]
fn dual_fuel_heat_pump_backup_reconciles_step_and_frame_gas_totals() {
    for (fuel_label, expected_fuel) in [
        ("Gas", hares_types::FuelType::Gas),
        ("Propane", hares_types::FuelType::Propane),
    ] {
        let config = DwellingConfig {
            hpxml: InputSource::Path(
                project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml"),
            ),
            schedule: Some(InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: WeatherInput::Path(
                project_root().join("tests/fixtures/weather/test_location.epw"),
            ),
            defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
            settings: DwellingSettings::new(
                hares_input::SimulationConfig::from_toml(
                    "start_time = \"2023-01-01T00:00:00-07:00\"\n\
                     duration = 86400\n\
                     time_res = 3600\n\
                     warmup = \"disabled\"\n\
                     output_chunk_size = 64\n\
                     \n\
                     [[reports]]\n\
                     name = \"frame\"\n\
                     selection = { verbosity = 8 }\n\
                     destination = \"memory\"\n",
                )
                .expect("the dual-fuel config parses"),
                Some(serde_json::json!({
                    "ASHP Heater": {
                        "backup_fuel": fuel_label,
                        "hp_lockout_temp_c": 15.0,
                        "er_lockout_temp_c": 20.0
                    }
                })),
                100,
                None,
            ),
            zone_manifest: None,
        };
        let mut dwelling = Dwelling::from_config(config)
            .unwrap_or_else(|err| panic!("assemble dual-fuel ({fuel_label}): {err}"));

        let heater_desc = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "ASHP Heater")
            .expect("ASHP Heater must be present")
            .descriptor();
        assert_eq!(
            heater_desc.fuel,
            hares_types::FuelType::Electric,
            "{fuel_label}: dual-fuel heat pump must keep primary Electric descriptor fuel"
        );
        assert!(
            heater_desc
                .core_capabilities
                .contains(hares_types::CoreCapabilities::FUEL),
            "{fuel_label}: dual-fuel heat pump must declare CoreCapabilities::FUEL"
        );

        let mut saw_backup_fuel = false;
        for _ in 0..24 {
            let step = dwelling.step().expect("the dual-fuel dwelling steps");
            let heater_fuel_w = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == "ASHP Heater")
                .and_then(|eq| eq.core_output().flows.fuel_w)
                .map_or(0.0, |fuel| {
                    assert_eq!(fuel.fuel_type, expected_fuel);
                    fuel.consumption_w
                });
            let equipment_fuel_w: f64 = dwelling
                .equipment()
                .iter()
                .map(|eq| {
                    eq.core_output()
                        .flows
                        .fuel_w
                        .map_or(0.0, |fuel| fuel.consumption_w)
                })
                .sum();
            assert!(
                (step.gas_power_w - equipment_fuel_w).abs() < 1e-9,
                "{fuel_label}: step total gas {} W must equal equipment fuel sum {equipment_fuel_w} W",
                step.gas_power_w
            );
            if heater_fuel_w > 0.0 {
                saw_backup_fuel = true;
            }
        }
        assert!(
            saw_backup_fuel,
            "{fuel_label}: winter lockout must fire the dual-fuel combustion backup"
        );

        let result = dwelling.finish().expect("the dual-fuel run finishes");
        let columns = report_columns(&result);
        let total_name = "Total Gas Power (therms/hour)";
        let heater_col_name = "ASHP Heater Gas Power (therms/hour)";
        let total = columns
            .iter()
            .find(|(name, _)| name == total_name)
            .expect("the frame carries the total gas meter")
            .1
            .as_slice();
        let heater_gas = columns
            .iter()
            .find(|(name, _)| name == heater_col_name)
            .unwrap_or_else(|| panic!("{fuel_label}: frame must emit '{heater_col_name}'"))
            .1
            .as_slice();
        assert!(
            heater_gas.iter().any(|value| *value > 0.0),
            "{fuel_label}: '{heater_col_name}' must carry nonzero backup fuel draw"
        );
        let instance_columns: Vec<&[f64]> = columns
            .iter()
            .filter(|(name, _)| name.ends_with(" Gas Power (therms/hour)") && name != total_name)
            .map(|(_, values)| values.as_slice())
            .collect();
        for (row, actual) in total.iter().copied().enumerate() {
            let expected: f64 = instance_columns.iter().map(|values| values[row]).sum();
            assert!(
                (actual - expected).abs() < 1e-9 + 1e-9 * expected.abs(),
                "{fuel_label} row {row}: total gas {actual} must equal equipment gas sum {expected}"
            );
        }
    }
}

/// The hybrid battery override: a DC array that attaches to the sample's
/// roof under self-consumption control.
fn hybrid_battery_override() -> serde_json::Value {
    serde_json::json!({
        "Battery": {
            "bms_mode": {
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 0.95,
                    "solar_only_charging": false
                }
            },
            "dc_pv": {
                "capacity_w": 6000.0,
                "tilt_deg": 20.0,
                "azimuth_deg": 180.0
            },
            "inverter_ac_limit_w": 5000.0,
            // Start empty so a round-trip metric counts only charged energy.
            "initial_soc": 0.0,
            "min_soc": 0.0
        }
    })
}

/// The hybrid-only acceptance dwelling: the base-battery sample (no
/// standalone PV) with the hybrid override, metrics requested when asked,
/// and the same verbosity-8 memory report the other fixtures use.
fn build_hybrid_dwelling(overrides: serde_json::Value, metrics: bool) -> Dwelling {
    build_hybrid_dwelling_with_selection(overrides, metrics, "verbosity = 8")
}

fn build_hybrid_dwelling_with_selection(
    overrides: serde_json::Value,
    metrics: bool,
    selection: &str,
) -> Dwelling {
    build_dwelling_with_overrides("base-battery.xml", overrides, metrics, selection)
}

fn build_dwelling_with_overrides(
    hpxml_name: &str,
    overrides: serde_json::Value,
    metrics: bool,
    selection: &str,
) -> Dwelling {
    let config = DwellingConfig {
        hpxml: InputSource::Path(
            project_root()
                .join("tests/fixtures/hpxml/ochre_samples")
                .join(hpxml_name),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/weather/test_location.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(&format!(
                "start_time = \"2023-01-01T00:00:00-07:00\"\n\
                 duration = 172800\n\
                 time_res = 3600\n\
                 warmup = \"disabled\"\n\
                 output_chunk_size = 64\n\
                 metrics = {metrics}\n\
                 \n\
                 [[reports]]\n\
                 name = \"frame\"\n\
                 selection = {{ {selection} }}\n\
                 destination = \"memory\"\n"
            ))
            .expect("the hybrid run's config parses"),
            Some(overrides),
            100,
            None,
        ),
        zone_manifest: None,
    };
    Dwelling::from_config(config).expect("assemble the hybrid dwelling")
}

fn run_hybrid_fixture(overrides: serde_json::Value, metrics: bool) -> Arc<RunResult> {
    let mut dwelling = build_hybrid_dwelling(overrides, metrics);
    dwelling.simulate().expect("run the hybrid dwelling")
}

/// A controlled solar round trip: the empty pack can charge at its initial
/// temperature, has no auxiliary or ohmic losses, and finishes empty. The
/// detached, oversized array guarantees an above-load surplus.
fn solar_round_trip_override() -> serde_json::Value {
    let mut overrides = hybrid_battery_override();
    overrides["Battery"]["bms_mode"]["SelfConsumption"]["min_soc"] = serde_json::json!(0.0);
    overrides["Battery"]["standby_power_w"] = serde_json::json!(0.0);
    overrides["Battery"]["initial_cell_temp_c"] = serde_json::json!(25.0);
    overrides["Battery"]["cell_ua_w_per_k"] = serde_json::json!(0.0);
    overrides["Battery"]["cell_resistance_ohm"] = serde_json::json!(0.0);
    overrides["Battery"]["dc_dc_efficiency"] = serde_json::json!(0.98);
    overrides["Battery"]["discharge_efficiency"] = serde_json::json!(0.9);
    overrides["Battery"]["dc_pv"]["capacity_w"] = serde_json::json!(20_000.0);
    overrides["Battery"]["dc_pv"]["attached_boundary_id"] = serde_json::Value::Null;
    overrides["Battery"]["inverter_ac_limit_w"] = serde_json::json!(20_000.0);
    overrides
}

/// A controlled hybrid battery initialized against the live dwelling, with
/// the same solar array sized for the base-pv fixture rather than the
/// base-battery fixture.
fn controlled_hybrid_battery(dwelling: &Dwelling) -> Box<dyn Equipment> {
    let mut battery_config = solar_round_trip_override()["Battery"].clone();
    battery_config["capacity_j"] = serde_json::json!(36_000_000.0);
    battery_config["max_charge_w"] = serde_json::json!(5000.0);
    battery_config["max_discharge_w"] = serde_json::json!(5000.0);
    battery_config["initial_cell_temp_c"] = serde_json::json!(20.0);
    battery_config["standby_power_w"] = serde_json::json!(0.0);
    let config = hares_equipment::EquipmentConfig::from_typed(
        "Battery".to_string(),
        "Battery".to_string(),
        serde_json::from_value::<hares_equipment::BatteryConfig>(battery_config)
            .expect("hybrid config"),
    )
    .expect("typed hybrid config");
    let mut hybrid = hares_equipment::battery::Battery::new(config.clone());
    hares_equipment::Equipment::init(&mut hybrid, &config, &dwelling.latest_env().clone())
        .expect("init hybrid");
    Box::new(hybrid)
}

/// The base-pv fixture frozen on its first step, then given the hybrid
/// battery and stepped into solar charging. Returns the report columns and
/// the finished result (which carries metrics when requested).
fn run_frozen_pv_roster_after_hybrid_join(
    metrics: bool,
) -> (Vec<(String, Vec<f64>)>, Arc<RunResult>) {
    let mut dwelling = build_dwelling_with_overrides(
        "base-pv.xml",
        serde_json::json!({}),
        metrics,
        "verbosity = 8",
    );
    dwelling.step().expect("the PV dwelling freezes its schema");
    let hybrid = controlled_hybrid_battery(&dwelling);
    dwelling
        .add_equipment(hybrid)
        .expect("the hybrid joins the frozen PV roster");
    let mut saw_dc_charge = false;
    for _ in 0..12 {
        dwelling.step().expect("the expanded dwelling steps");
        saw_dc_charge |= battery_attribution(&dwelling)
            .is_some_and(|attribution| attribution.dc_pv_to_battery_w > 0.0);
    }
    assert!(saw_dc_charge, "the fixture must exercise the DC-charge leg");
    assert_eq!(dwelling.health().port_rollbacks, 0);
    let result = dwelling.finish().expect("the expanded run finishes");
    (report_columns(&result), result)
}

/// A hybrid-only dwelling (no standalone PV) emits the PV end-use column,
/// populates it with the array's utilized solar, conserves the end-use
/// summation against the premise electric total, and reports a physical
/// battery round-trip efficiency when the pack charges from DC solar.
#[test]
fn hybrid_only_dwelling_books_balanced_pv_and_battery_end_use() {
    let mut dwelling = build_hybrid_dwelling(solar_round_trip_override(), true);
    for _ in 0..42 {
        dwelling.step().expect("the hybrid dwelling steps");
    }
    // Self-consumption serves local load without exporting the pack. Drain
    // the remaining charge explicitly so the round-trip metric compares a
    // complete charge/discharge cycle rather than energy left in the pack.
    for _ in 42..48 {
        // Reassert the external override above the actor's scheduled policy
        // on each remaining step.
        dwelling
            .apply_control_validated(
                "Battery",
                hares_types::ControlSignal::PowerSetpoint {
                    active_power_w: -20_000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                Some(hares_control::PriorityTier::Safety),
            )
            .expect("the explicit final discharge is accepted");
        dwelling.step().expect("the final discharge steps");
    }
    let result = dwelling.finish().expect("finish the hybrid dwelling");
    let final_soc = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .and_then(|eq| eq.telemetry().get("soc"))
        .expect("the hybrid publishes SOC");
    assert!(
        final_soc.abs() < 1e-12,
        "the controlled round trip must finish empty, got SOC {final_soc}"
    );
    let columns = report_columns(&result);
    let column = |name: &str| -> Vec<f64> {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the schema carries '{name}'"))
            .1
            .clone()
    };

    // The PV end-use column exists only because the hybrid produced it, and
    // it carries the array's utilized solar (negative = generation).
    let pv_end_use = column("PV End Use Electric Power (kW)");
    assert!(
        pv_end_use.iter().any(|v| *v < -1e-9),
        "the PV end-use column must carry the hybrid's utilized solar"
    );
    let battery_end_use = column("Battery End Use Electric Power (kW)");
    assert!(
        battery_end_use.iter().any(|v| *v > 1e-9),
        "the Battery end-use column must carry the solar charging the balanced booking adds"
    );

    // The end-use aggregates conserve the premise electric total: the
    // balanced internal transfer cancels rather than distorting it.
    let total = column("Total Electric Power (kW)");
    let end_use_names: Vec<&str> = columns
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| n.ends_with(" End Use Electric Power (kW)"))
        .collect();
    assert!(
        end_use_names.len() >= 2,
        "the hybrid home carries at least the Battery and PV end-use columns: {end_use_names:?}"
    );
    let end_use_columns: Vec<Vec<f64>> = end_use_names.iter().map(|name| column(name)).collect();
    for (row, &total_row) in total.iter().enumerate() {
        let sum: f64 = end_use_columns.iter().map(|values| values[row]).sum();
        assert!(
            (sum - total_row).abs() < 1e-9,
            "row {row}: the end-use sum {sum} must equal the premise total {total_row}"
        );
    }

    // The DC charge joins the denominator, so the booked solar round trip
    // includes both the DC/DC and discharge efficiencies.
    let metrics = result.metrics.as_ref().expect("the run requested metrics");
    let rte = metrics
        .efficiency
        .battery_round_trip_efficiency
        .expect("the pack charged and discharged across the run");
    let expected = 0.98 * 0.9;
    assert!(
        (rte - expected).abs() < 1e-12,
        "the solar round trip must include DC/DC and discharge efficiencies: \
         expected {expected}, got {rte}"
    );
}

/// A report may select the hybrid's PV aggregate without selecting the
/// Battery aggregate. The PV binding still carries the array's utilized solar.
#[test]
fn hybrid_pv_end_use_populates_without_the_battery_column_selected() {
    let mut dwelling = build_hybrid_dwelling_with_selection(
        hybrid_battery_override(),
        false,
        "named = [\"PV End Use Electric Power (kW)\"]",
    );
    for _ in 0..12 {
        dwelling.step().expect("the hybrid dwelling steps");
    }
    dwelling.finish().expect("the hybrid run finishes");

    let columns = batches_columns(dwelling.flushed_batches());
    assert_eq!(
        columns.len(),
        1,
        "the report selected only the PV aggregate"
    );
    assert!(
        columns[0].0 == "PV End Use Electric Power (kW)"
            && columns[0].1.iter().any(|value| *value < -1e-9),
        "the selected PV aggregate must carry the hybrid's utilized solar"
    );
}

/// Selecting PV beside the premise total retains the hidden Battery producer
/// too, so the balanced booking and both public columns match the full report.
#[test]
fn hybrid_pv_and_total_selection_preserves_producer_values() {
    let full = run_hybrid_fixture(solar_round_trip_override(), false);
    let full_columns = report_columns(&full);
    let mut selected = build_hybrid_dwelling_with_selection(
        solar_round_trip_override(),
        false,
        "named = [\"PV End Use Electric Power (kW)\", \"Total Electric Power (kW)\"]",
    );
    let selected = selected.simulate().expect("the selected report runs");
    let selected_columns = report_columns(&selected);
    assert_eq!(selected_columns.len(), 2);
    for name in [
        "PV End Use Electric Power (kW)",
        "Total Electric Power (kW)",
    ] {
        let expected = &full_columns
            .iter()
            .find(|(column, _)| column == name)
            .expect("the full report carries the column")
            .1;
        let actual = &selected_columns
            .iter()
            .find(|(column, _)| column == name)
            .expect("the selected report carries the column")
            .1;
        for (row, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "row {row}: selecting PV and Total changed '{name}'"
            );
        }
    }
}

/// Selecting only the Battery aggregate must not change its values: the PV
/// counterpart of the balanced internal transfer is a producer dependency,
/// even when no report projects it.
#[test]
fn hybrid_battery_end_use_is_independent_of_pv_column_selection() {
    let full = run_hybrid_fixture(solar_round_trip_override(), false);
    let full_columns = report_columns(&full);
    let expected = &full_columns
        .iter()
        .find(|(name, _)| name == "Battery End Use Electric Power (kW)")
        .expect("the full report carries the Battery aggregate")
        .1;

    let mut selected = build_hybrid_dwelling_with_selection(
        solar_round_trip_override(),
        false,
        "named = [\"Battery End Use Electric Power (kW)\"]",
    );
    let selected = selected.simulate().expect("the selected report runs");
    let selected_columns = report_columns(&selected);
    assert_eq!(selected_columns.len(), 1);
    assert_eq!(selected_columns[0].0, "Battery End Use Electric Power (kW)");
    assert!(
        selected_columns[0].1.iter().any(|value| *value > 1e-9),
        "the selected Battery aggregate must retain DC solar charging"
    );
    for (row, (&actual, &expected)) in selected_columns[0].1.iter().zip(expected).enumerate() {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "row {row}: selecting only the Battery aggregate changed its value"
        );
    }
}

/// Selecting Total Electric Power and Battery without PV keeps the full
/// report's Battery producer values across a later roster update: a fresh
/// union's hidden PV dependency remains a producer input, not a
/// frozen-schema omission to repair.
#[test]
fn hybrid_total_and_battery_selection_preserves_producer_values_across_roster_updates() {
    let run = |selection: &str| {
        let mut dwelling =
            build_hybrid_dwelling_with_selection(solar_round_trip_override(), false, selection);
        dwelling.step().expect("the fresh hybrid schema freezes");
        let replacement = controlled_hybrid_battery(&dwelling);
        dwelling
            .replace_equipment("Battery", replacement)
            .expect("the hybrid replacement joins after recording started");
        dwelling.simulate().expect("the hybrid report runs")
    };
    let full = run("verbosity = 8");
    let full_columns = report_columns(&full);
    let selected =
        run("named = [\"Total Electric Power (kW)\", \"Battery End Use Electric Power (kW)\"]");
    let selected_columns = report_columns(&selected);
    assert_eq!(selected_columns.len(), 2);
    for name in [
        "Total Electric Power (kW)",
        "Battery End Use Electric Power (kW)",
    ] {
        let expected = &full_columns
            .iter()
            .find(|(column, _)| column == name)
            .expect("the full report carries the column")
            .1;
        let actual = &selected_columns
            .iter()
            .find(|(column, _)| column == name)
            .expect("the selected report carries the column")
            .1;
        for (row, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "row {row}: selecting Total and Battery changed '{name}'"
            );
        }
    }
}

/// The hybrid battery's attribution as it stood at the end of the last
/// completed step.
fn battery_attribution(dwelling: &Dwelling) -> Option<hares_equipment::EquipmentPowerAttribution> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .and_then(|eq| eq.power_attribution())
}

/// The electrical summary the actors read attributes the hybrid's flows: the
/// array's AC-equivalent generation reaches the observed-PV channel even
/// though the home carries no standalone PV equipment, and the grid-facing
/// battery power is the hybrid's `primary_ac_w` rather than its net
/// consumption (which the DC PV leg drags negative while the array
/// generates).
#[test]
fn hybrid_battery_attributes_flows_to_the_electrical_summary() {
    let mut overrides = hybrid_battery_override();
    overrides["Battery"]["inverter_efficiency"] = serde_json::json!(0.91);
    let mut dwelling = build_hybrid_dwelling(overrides, false);
    // The summary lags one step and the run starts before sunrise: step
    // until the hybrid's solar reaches the observation, then compare the
    // summary against the attribution captured before that step.
    let mut verified = false;
    for _ in 0..24 {
        let attribution_before = battery_attribution(&dwelling);
        dwelling.step().expect("the hybrid dwelling steps");
        let summary = &dwelling.latest_env().electrical;
        if summary.actual_pv_w <= 0.0 {
            continue;
        }
        let attribution = attribution_before
            .expect("the hybrid reported its attribution at the prior step's end");
        assert_eq!(
            summary.battery_power_w.to_bits(),
            attribution.primary_ac_w.to_bits(),
            "the summary's battery power is the hybrid's grid-facing AC flow"
        );
        assert_eq!(
            summary.actual_pv_w, summary.pv_generation_w,
            "the hybrid reports the same observed PV on both channels"
        );
        let expected_pv_w =
            attribution.dc_pv_ac_generation_w + attribution.dc_pv_to_battery_w * 0.91;
        assert_eq!(
            summary.actual_pv_w.to_bits(),
            expected_pv_w.to_bits(),
            "observed PV includes AC delivery and DC solar charging at the configured inverter efficiency"
        );
        assert!(
            summary.base_load_w.is_finite() && summary.base_load_w > 0.0,
            "the base load stays the non-dispatchable AC load, got {}",
            summary.base_load_w
        );
        verified = true;
        break;
    }
    assert!(
        verified,
        "the hybrid's DC solar must reach the observed-PV channel within a day"
    );
}

/// A hybrid battery that joins after recording has begun has no PV end-use
/// column in the frozen schema: its booking falls back to its net
/// consumption, so the end-use sum still conserves the premise total rather
/// than over-booking the Battery column alone.
#[test]
fn hybrid_joined_after_freeze_keeps_the_end_use_sum_balanced() {
    // Freeze the schema without a hybrid: an AC battery dwelling with a
    // memory report, stepped once.
    let mut dwelling = build_hybrid_dwelling(
        serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}}),
        false,
    );
    dwelling.step().expect("the AC dwelling freezes its schema");

    // The hybrid is built and initialised in its own dwelling, then moved in.
    let mut donor = build_hybrid_dwelling(hybrid_battery_override(), false);
    let hybrid = donor
        .remove_equipment("Battery")
        .expect("the donor's hybrid battery removes");
    dwelling
        .replace_equipment("Battery", hybrid)
        .expect("the hybrid replaces the AC battery");

    // Step into the array's production, then flush the tail batch.
    for _ in 0..12 {
        dwelling.step().expect("the replaced dwelling steps");
    }
    dwelling.finish().expect("the replaced run finishes");
    let columns = batches_columns(dwelling.flushed_batches());
    assert!(
        !columns
            .iter()
            .any(|(name, _)| name == "PV End Use Electric Power (kW)"),
        "the frozen schema carries no PV end-use column"
    );
    let column = |name: &str| -> &[f64] {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the frozen schema carries '{name}'"))
            .1
            .as_slice()
    };
    let total = column("Total Electric Power (kW)");
    let end_use_columns: Vec<&[f64]> = columns
        .iter()
        .filter(|(n, _)| n.ends_with(" End Use Electric Power (kW)"))
        .map(|(_, values)| values.as_slice())
        .collect();
    assert!(!end_use_columns.is_empty());
    for (row, &total_row) in total.iter().enumerate() {
        let sum: f64 = end_use_columns.iter().map(|values| values[row]).sum();
        assert!(
            (sum - total_row).abs() < 1e-9,
            "row {row}: the frozen-schema end-use sum {sum} must equal the premise total {total_row}"
        );
    }
}

/// Metrics may append the hybrid's balancing PV producer without adding it
/// to the frozen public report. The visible Battery aggregate must retain
/// its net-consumption fallback so the report's own end-use sum still matches
/// its premise total, while the full hidden row gives metrics both legs.
#[test]
fn hybrid_metrics_extension_preserves_the_frozen_report_end_use_balance() {
    let mut dwelling = build_hybrid_dwelling(
        serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}}),
        true,
    );
    dwelling.step().expect("the AC dwelling freezes its schema");

    let mut donor = build_hybrid_dwelling(hybrid_battery_override(), false);
    let hybrid = donor
        .remove_equipment("Battery")
        .expect("the donor's hybrid battery removes");
    dwelling
        .replace_equipment("Battery", hybrid)
        .expect("the hybrid replaces the AC battery");
    for _ in 0..12 {
        dwelling.step().expect("the replaced dwelling steps");
    }
    let result = dwelling.finish().expect("the replaced run finishes");

    let columns = batches_columns(dwelling.flushed_batches());
    assert!(
        !columns
            .iter()
            .any(|(name, _)| name == "PV End Use Electric Power (kW)"),
        "the public report schema remains frozen without the hidden PV producer"
    );
    let column = |name: &str| -> &[f64] {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the frozen schema carries '{name}'"))
            .1
            .as_slice()
    };
    let total = column("Total Electric Power (kW)");
    let end_use_columns: Vec<&[f64]> = columns
        .iter()
        .filter(|(n, _)| n.ends_with(" End Use Electric Power (kW)"))
        .map(|(_, values)| values.as_slice())
        .collect();
    for (row, &total_row) in total.iter().enumerate() {
        let sum: f64 = end_use_columns.iter().map(|values| values[row]).sum();
        assert!(
            (sum - total_row).abs() < 1e-9,
            "row {row}: the frozen report's end-use sum {sum} must equal its premise total {total_row}"
        );
    }

    let metrics = result.metrics.as_ref().expect("the run requested metrics");
    assert!(
        metrics.total_energy_kwh.per_end_use["pv"] < 0.0,
        "the hidden metrics row carries the hybrid's PV generation"
    );
    let sum: f64 = metrics.total_energy_kwh.per_end_use.values().copied().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() < 1e-9,
        "the evolved metrics end-use sum {sum} must equal net energy {net}"
    );
}

/// Single-aggregate reports over a standalone-PV/AC-battery home keep the
/// same public values with or without metrics when the battery becomes a
/// hybrid. Metrics already carry both counterparts in the hidden union, so
/// the replacement must not silently select different visible semantics.
#[test]
fn frozen_single_aggregate_reports_are_independent_of_metrics_after_hybrid_replacement() {
    let run = |metrics: bool, selection: &str| {
        let mut dwelling = build_dwelling_with_overrides(
            "base-pv-battery.xml",
            serde_json::json!({"Battery": {"bms_mode": "\"Manual\""}}),
            metrics,
            selection,
        );
        dwelling.step().expect("the AC dwelling freezes its schema");
        let hybrid = controlled_hybrid_battery(&dwelling);
        dwelling
            .replace_equipment("Battery", hybrid)
            .expect("the hybrid replaces the AC battery");
        let mut saw_dc_charge = false;
        for _ in 0..12 {
            dwelling.step().expect("the replaced dwelling steps");
            saw_dc_charge |= battery_attribution(&dwelling)
                .is_some_and(|attribution| attribution.dc_pv_to_battery_w > 0.0);
        }
        assert!(saw_dc_charge, "the fixture exercises the DC-charge leg");
        let result = dwelling.finish().expect("the replaced run finishes");
        (batches_columns(dwelling.flushed_batches()), result)
    };

    for selection in [
        "named = [\"PV End Use Electric Power (kW)\", \"Total Electric Power (kW)\"]",
        "named = [\"Battery End Use Electric Power (kW)\"]",
    ] {
        let (without_metrics, _) = run(false, selection);
        let (with_metrics, result) = run(true, selection);
        assert_eq!(without_metrics.len(), with_metrics.len());
        for ((name, without), (other_name, with)) in without_metrics.iter().zip(&with_metrics) {
            assert_eq!(name, other_name);
            for (row, (&without, &with)) in without.iter().zip(with).enumerate() {
                let same = (without.is_nan() && with.is_nan())
                    || (without - with).abs() <= 1e-12 * without.abs().max(1.0);
                assert!(
                    same,
                    "row {row}: enabling metrics changed frozen column '{name}' from {without} to {with}"
                );
            }
        }
        let metrics = result.metrics.as_ref().expect("the run requested metrics");
        let sum: f64 = metrics.total_energy_kwh.per_end_use.values().copied().sum();
        let net = metrics.total_energy_kwh.net_energy_kwh;
        assert!(
            (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
            "the hidden metrics row remains balanced: sum={sum}, net={net}"
        );
    }
}

/// A hybrid added after recording began cannot book its internal transfer
/// when the frozen schema has standalone PV but no Battery aggregate: the
/// negative PV leg would otherwise be unbalanced and double-count the solar.
#[test]
fn hybrid_added_to_a_frozen_pv_schema_does_not_unbalance_the_pv_aggregate() {
    let mut dwelling =
        build_dwelling_with_overrides("base-pv.xml", serde_json::json!({}), false, "verbosity = 8");
    dwelling.step().expect("the PV dwelling freezes its schema");
    let hybrid = controlled_hybrid_battery(&dwelling);
    dwelling
        .add_equipment(hybrid)
        .expect("the hybrid joins the frozen PV roster");

    let mut saw_dc_charge = false;
    for _ in 0..12 {
        dwelling.step().expect("the expanded dwelling steps");
        saw_dc_charge |= battery_attribution(&dwelling)
            .is_some_and(|attribution| attribution.dc_pv_to_battery_w > 0.0);
    }
    assert!(
        saw_dc_charge,
        "the fixture must exercise the unbalanced DC-charge leg"
    );
    assert_eq!(dwelling.health().port_rollbacks, 0);
    dwelling.finish().expect("the expanded run finishes");
    let columns = batches_columns(dwelling.flushed_batches());
    assert!(
        columns
            .iter()
            .any(|(name, _)| name == "PV End Use Electric Power (kW)"),
        "the frozen schema retains its standalone-PV aggregate"
    );
    assert!(
        !columns
            .iter()
            .any(|(name, _)| name == "Battery End Use Electric Power (kW)"),
        "the added hybrid has no Battery aggregate in the frozen schema"
    );
    let column = |name: &str| -> &[f64] {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the frozen schema carries '{name}'"))
            .1
            .as_slice()
    };
    let pv_aggregate = column("PV End Use Electric Power (kW)");
    let pv1 = column("PV #1 Electric Power (kW)");
    let pv2 = column("PV #2 Electric Power (kW)");
    for row in 0..pv_aggregate.len() {
        let standalone_sum = pv1[row] + pv2[row];
        assert!(
            (pv_aggregate[row] - standalone_sum).abs() < 1e-9,
            "row {row}: the PV aggregate {} must retain only the standalone arrays' {standalone_sum}; \
             the hybrid's DC charge has no Battery counterpart in this frozen schema",
            pv_aggregate[row]
        );
    }
}

/// When metrics append the hybrid's previously absent Battery aggregate to
/// the hidden union of a frozen standalone-PV schema, the public PV
/// aggregate still equals the standalone arrays' sum and matches the
/// metrics-disabled report, while the evolved metrics close their end-use
/// identity.
#[test]
fn hybrid_added_to_frozen_pv_schema_with_metrics_preserves_public_pv_and_metrics_identity() {
    let (columns_without_metrics, _) = run_frozen_pv_roster_after_hybrid_join(false);
    let (columns_with_metrics, result) = run_frozen_pv_roster_after_hybrid_join(true);

    assert_eq!(columns_without_metrics.len(), columns_with_metrics.len());
    for ((name_false, values_false), (name_true, values_true)) in
        columns_without_metrics.iter().zip(&columns_with_metrics)
    {
        assert_eq!(name_false, name_true);
        assert_eq!(values_false.len(), values_true.len());
        for (row, (&without, &with)) in values_false.iter().zip(values_true).enumerate() {
            let same = (without.is_nan() && with.is_nan())
                || (without - with).abs() <= 1e-12 * without.abs().max(1.0);
            assert!(
                same,
                "row {row}: enabling metrics changed public column '{name_true}' from {without} to {with}"
            );
        }
    }

    let columns = columns_with_metrics;
    let column = |name: &str| -> &[f64] {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("the frozen schema carries '{name}'"))
            .1
            .as_slice()
    };
    let pv_aggregate = column("PV End Use Electric Power (kW)");
    let pv1 = column("PV #1 Electric Power (kW)");
    let pv2 = column("PV #2 Electric Power (kW)");
    for row in 0..pv_aggregate.len() {
        let standalone_sum = pv1[row] + pv2[row];
        assert!(
            (pv_aggregate[row] - standalone_sum).abs() <= 1e-9,
            "row {row}: public PV {} must retain only the standalone arrays' {standalone_sum}",
            pv_aggregate[row]
        );
    }
    // The hidden Battery end use contributes its hybrid grid exchange to the
    // premise total, while the frozen public schema has no Battery column to
    // book it into; the full hidden row's accounting identity is checked by
    // the metrics assertions below instead of a public end-use sum.
    assert!(
        columns
            .iter()
            .any(|(name, _)| name.ends_with(" End Use Electric Power (kW)")),
        "the frozen report carries the visible end-use aggregates"
    );

    let metrics = result.metrics.as_ref().expect("the run requested metrics");
    assert!(
        metrics.total_energy_kwh.per_end_use["pv"] < 0.0,
        "the evolved metrics still carry PV generation"
    );
    assert!(
        metrics.total_energy_kwh.per_end_use["battery"] > 0.0,
        "the evolved metrics still carry the hybrid battery charging"
    );
    let sum: f64 = metrics.total_energy_kwh.per_end_use.values().copied().sum();
    let net = metrics.total_energy_kwh.net_energy_kwh;
    assert!(
        (sum - net).abs() <= 1e-9 * net.abs().max(1.0),
        "evolved metrics per_end_use sum {sum} must equal net_energy_kwh {net}"
    );
}

/// The hybrid's electrical summary keeps `base_load_w` the gross
/// non-dispatchable load: the battery's DC PV legs must not leak into it, so
/// an EV's solar tracking compares PV against the true base load rather than
/// a value the hybrid's own generation already reduced.
#[test]
fn hybrid_base_load_stays_the_gross_non_dispatchable_load() {
    let mut dwelling = build_hybrid_dwelling(hybrid_battery_override(), false);
    let mut verified = false;
    for _ in 0..24 {
        let expected_base: f64 = dwelling
            .equipment()
            .iter()
            .filter(|eq| {
                let end_use = &eq.descriptor().end_use;
                end_use != &hares_types::EndUse::BATTERY
                    && end_use != &hares_types::EndUse::EV
                    && end_use != &hares_types::EndUse::PV
            })
            .map(|eq| {
                eq.core_output()
                    .flows
                    .electric_w
                    .map_or(0.0, |e| e.net_consumption_w())
                    .max(0.0)
            })
            .sum();
        dwelling.step().expect("the hybrid dwelling steps");
        let summary = &dwelling.latest_env().electrical;
        if summary.actual_pv_w <= 0.0 {
            continue;
        }
        assert!(
            (summary.base_load_w - expected_base).abs() < 1e-6,
            "the base load must be the gross non-dispatchable load {expected_base}, got {}",
            summary.base_load_w
        );
        verified = true;
        break;
    }
    assert!(verified, "the array must generate within the day");
}

/// The observation vocabulary's per-end-use electric rollup reads the same
/// hybrid DC-PV/Battery split the recorder's aggregate columns book: the
/// balanced internal transfer cancels, so the standard end-use sum equals
/// the premise electric total, while the PV leg stays negative and the
/// Battery leg carries the solar charging.
#[test]
fn observation_end_use_rollup_conserves_the_hybrid_split() {
    let mut dwelling = build_hybrid_dwelling(solar_round_trip_override(), false);
    let end_uses = hares_types::EndUse::STANDARD_END_USES;
    let pv_position = end_uses
        .iter()
        .position(|end_use| *end_use == hares_types::EndUse::PV)
        .expect("PV is a standard end use");
    let battery_position = end_uses
        .iter()
        .position(|end_use| *end_use == hares_types::EndUse::BATTERY)
        .expect("Battery is a standard end use");
    let fields: Vec<String> = end_uses
        .iter()
        .map(|end_use| format!("end_use_electric_w[{}]", end_use.as_str()))
        .collect();
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the end-use fields resolve");
    let mut out = vec![0.0_f64; fields.len()];
    let mut saw_pv_generation = false;
    let mut saw_battery_charge = false;
    for _ in 0..24 {
        dwelling.step().expect("the hybrid dwelling steps");
        dwelling
            .observe_into(&plan, &mut out)
            .expect("the observation read succeeds");
        let total = dwelling
            .telemetry()
            .expect("telemetry builds")
            .total_power_w;
        let sum: f64 = out.iter().sum();
        assert!(
            (sum - total).abs() < 1e-9,
            "the standard end-use sum {sum} must equal the premise total {total}"
        );
        if out[pv_position] < -1e-9 {
            saw_pv_generation = true;
        }
        if out[battery_position] > 1e-9 {
            saw_battery_charge = true;
        }
    }
    assert!(saw_pv_generation, "the array must generate within the day");
    assert!(
        saw_battery_charge,
        "the hybrid must book solar charging to the Battery leg"
    );
}

/// A live Portable Heater books its electric input and internal-gain heat
/// under `PLUG_LOADS`, leaving the HVAC seasonal-efficiency electric and
/// delivered-heat denominators unchanged.
#[test]
fn portable_heater_books_plug_loads_and_leaves_hvac_denominators_unchanged() {
    let overrides = serde_json::json!({
        "Gas Furnace": {"fraction_load_served": 0.0},
        "Air Conditioner": {"fraction_load_served": 0.0},
    });
    let mut dwelling = build_dwelling_with_overrides("base.xml", overrides, true, "verbosity = 8");
    let mut spec =
        common::sample_equipment_spec("Portable Heater", "Portable Heater", serde_json::json!({}));
    spec.parameters
        .insert("initial_on".into(), serde_json::json!(true));
    spec.parameters
        .insert("rated_power_w".into(), serde_json::json!(1500.0));
    spec.parameters
        .insert("radiant_fraction".into(), serde_json::json!(0.25));
    dwelling
        .add_equipment_spec(spec)
        .expect("portable heater adds live");

    let result = dwelling
        .simulate()
        .expect("the portable-heater run completes");
    let columns = report_columns(&result);
    let column = |name: &str| -> Vec<f64> {
        columns
            .iter()
            .find(|(column_name, _)| column_name == name)
            .unwrap_or_else(|| panic!("the schema carries '{name}'"))
            .1
            .clone()
    };
    let portable = column("Portable Heater Electric Power (kW)");
    let plug_loads = column("Plug Loads End Use Electric Power (kW)");
    let hvac_electric = column("HVAC Heating End Use Electric Power (kW)");
    let hvac_delivered = column("HVAC Heating Delivered (W)");

    let mut active_rows = 0usize;
    for row in 0..portable.len() {
        assert_eq!(
            portable[row], 1.5,
            "row {row}: the 1.5 kW element draws its rated power at nominal voltage"
        );
        assert!(
            plug_loads[row] >= portable[row] - 1e-9,
            "row {row}: the Plug Loads aggregate includes the portable heater"
        );
        assert_eq!(
            hvac_electric[row], 0.0,
            "row {row}: the portable heater is not HVAC electric input"
        );
        assert_eq!(
            hvac_delivered[row], 0.0,
            "row {row}: the portable heater internal gain is not HVAC delivered heat"
        );
        active_rows += 1;
    }
    assert!(active_rows > 0, "the run carries rows");

    let metrics = result.metrics.as_ref().expect("metrics requested");
    let plug_energy = metrics
        .total_energy_kwh
        .per_end_use
        .get("plug_loads")
        .copied()
        .unwrap_or(0.0);
    assert!(
        plug_energy > 0.0,
        "the portable heater's energy books under Plug Loads: {plug_energy}"
    );
    assert!(
        metrics.efficiency.hvac_heating_cop.is_none(),
        "portable heater heat must not populate the HVAC heating COP numerator"
    );
    assert!(
        metrics.efficiency.hvac_cooling_cop.is_none(),
        "portable heater input must not populate an HVAC cooling denominator"
    );
}
