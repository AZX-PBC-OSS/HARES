// One RunResult, finish() for every run.
//
// These are the RED tests: they are written against the RunResult and
// Dwelling::finish() surface before it exists, so this file does not even
// compile against the parent commit, and every test here fails while the
// surface is missing.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};

mod common;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

use arrow::array::Array;
use arrow::record_batch::RecordBatch;
use hares_control::DispatchRequest;
use hares_control::PriorityTier;
use hares_core::dwelling::{DwellingBlueprint, DwellingBlueprintBuilder};
use hares_core::{
    Actor, Dwelling, DwellingConfig, MODEL_METADATA_VERSION, ModelCorrection, ModelCorrectionState,
    ModelValidityScope, RValueSource, RunResult,
};
use hares_equipment::config::ConfigValue;
use hares_equipment::{Equipment, EquipmentConfig};
use hares_types::{EnvironmentState, HaresError, Telemetry, TelemetryField, Warning};
// The engine-run test is the import's only user, and it exists only under
// debug assertions (the invariant failure it exercises panics in release).
#[cfg(debug_assertions)]
use hares_core::SimulationEngine;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `leap_year_february_900s` inputs: the cz4a_ashp_hpwh HPXML, schedule
/// and weather, start `2024-02-27T00:00:00-07:00`, no warm-up, at 900 s.
fn sim_toml(reports: &str) -> String {
    sim_toml_for(reports, 86400)
}

/// The same inputs over a custom horizon (seconds).
fn sim_toml_for(reports: &str, duration_s: u64) -> String {
    format!(
        r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = {duration_s}
time_res = 900
output_chunk_size = 40
{reports}
"#
    )
}

fn memory_report(name: &str, verbosity: u8) -> String {
    format!(
        "\n[[reports]]\nname = \"{name}\"\nselection = {{ verbosity = {verbosity} }}\ndestination = \"memory\"\n"
    )
}

fn dwelling_config(sim_toml: &str) -> DwellingConfig {
    let home = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    DwellingConfig {
        hpxml: InputSource::Path(home.join("building.xml")),
        schedule: Some(InputSource::Path(home.join("schedule.csv"))),
        weather: WeatherInput::Path(repo_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("sim config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

fn memory_batches(result: &RunResult) -> Vec<RecordBatch> {
    result
        .reports
        .iter()
        .flat_map(|report| report.batches().to_vec())
        .collect()
}

/// Bitwise comparison of two batch lists: same count, same columns, and
/// every f64 value equal on bits.
fn assert_batches_bitwise_equal(a: &[RecordBatch], b: &[RecordBatch], context: &str) {
    assert_eq!(a.len(), b.len(), "{context}: the same batch count");
    for (index, (left, right)) in a.iter().zip(b.iter()).enumerate() {
        assert_eq!(
            left.schema().fields(),
            right.schema().fields(),
            "{context}: batch {index} schemas"
        );
        for (column, (l, r)) in left.columns().iter().zip(right.columns()).enumerate() {
            let name = left.schema().field(column).name().to_string();
            match (
                l.as_any().downcast_ref::<arrow::array::Float64Array>(),
                r.as_any().downcast_ref::<arrow::array::Float64Array>(),
            ) {
                (Some(l), Some(r)) => {
                    assert_eq!(l.len(), r.len(), "{context}: {name} length");
                    for row in 0..l.len() {
                        let lv = if l.is_null(row) {
                            None
                        } else {
                            Some(l.value(row).to_bits())
                        };
                        let rv = if r.is_null(row) {
                            None
                        } else {
                            Some(r.value(row).to_bits())
                        };
                        assert_eq!(lv, rv, "{context}: {name} row {row}");
                    }
                }
                _ => {
                    assert_eq!(l, r, "{context}: {name} values");
                }
            }
        }
    }
}

/// `stepped_run_finish_equals_simulate`: 24 h (96 steps) with
/// `output_chunk_size = 40`, so the last batch is partial, stepped to its
/// end then `finish()`, equals `simulate()` on an identical dwelling field
/// by field (reports on bits, metrics on bits, health, warnings).
#[test]
fn stepped_run_finish_equals_simulate() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut simulated = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let simulated = simulated.simulate().expect("simulate runs");

    let mut stepped = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    for _ in 0..96 {
        stepped.step().expect("step runs");
    }
    let finished = stepped.finish().expect("finish runs");

    assert_batches_bitwise_equal(
        &memory_batches(&simulated),
        &memory_batches(&finished),
        "reports on bits",
    );
    assert_eq!(
        simulated.metrics, finished.metrics,
        "metrics on bits: the same Option<RunMetrics>"
    );
    assert_eq!(simulated.health, finished.health, "health equal");
    assert_eq!(simulated.warnings, finished.warnings, "warnings equal");
    assert_eq!(
        simulated.warnings_dropped, finished.warnings_dropped,
        "dropped counts equal"
    );
    assert_eq!(
        simulated.capability_flags, finished.capability_flags,
        "capability flags equal"
    );
    assert_eq!(
        simulated.model_validity, finished.model_validity,
        "model validity equal"
    );
}

/// `finish_before_end_flushes_partial_batch_and_billing`: the same inputs
/// over 72 h with the flat tariff `tests/fixtures/urdb/flat_rate.json`
/// (`America/Denver`), finished after 50 steps: the `Memory` report holds
/// 50 rows and the billing summary covers those 50 steps.
#[test]
fn finish_before_end_flushes_partial_batch_and_billing() {
    let toml = sim_toml_for(&memory_report("frame", 2), 259200);
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let tariff_json =
        std::fs::read_to_string(repo_root().join("tests/fixtures/urdb/flat_rate.json"))
            .expect("tariff file reads");
    let tariff = hares_tariff::parse_urdb(&tariff_json).expect("tariff parses");
    dwelling
        .set_tariff(tariff, chrono_tz::Tz::America__Denver)
        .expect("tariff attaches");

    for _ in 0..50 {
        dwelling.step().expect("step runs");
    }
    let result = dwelling.finish().expect("finish runs");

    let batches = memory_batches(&result);
    let rows: usize = batches.iter().map(|batch| batch.num_rows()).sum();
    assert_eq!(rows, 50, "the Memory report holds the 50 stepped rows");

    let summaries = dwelling.billing_summaries();
    assert!(
        !summaries.is_empty(),
        "the billing summary covers the 50 steps"
    );
    assert!(
        summaries
            .iter()
            .any(|summary| summary.total_import_kwh > 0.0),
        "the finalised periods carry the 50 steps' energy"
    );
}

/// `finish_is_idempotent_and_returns_the_same_arc` (`Arc::ptr_eq` on the
/// two results).
#[test]
fn finish_is_idempotent_and_returns_the_same_arc() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    dwelling.step().expect("step runs");
    let first = dwelling.finish().expect("finish runs");
    let second = dwelling.finish().expect("second finish runs");
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "finish() returns the same Arc"
    );
}

/// `step_after_finish_is_a_typed_error`.
#[test]
fn step_after_finish_is_a_typed_error() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    dwelling.step().expect("step runs");
    dwelling.finish().expect("finish runs");
    let err = dwelling.step().expect_err("step after finish is an error");
    assert!(
        matches!(err, HaresError::Simulation(_)),
        "the error is typed, got: {err:?}"
    );
}

/// `finish_before_first_step_is_a_typed_error`.
#[test]
fn finish_before_first_step_is_a_typed_error() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let err = dwelling
        .finish()
        .expect_err("finish before the first step is an error");
    assert!(
        matches!(err, HaresError::Simulation(_)),
        "the error is typed, got: {err:?}"
    );
}

/// `take_warnings_returns_only_new_warnings_and_run_result_keeps_all`: a
/// drain returns only the warnings since the previous drain, and the
/// finished run's record holds every warning of the run.
#[test]
fn take_warnings_returns_only_new_warnings_and_run_result_keeps_all() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");

    // The fixture's construction warnings are not the step stream's.
    dwelling.take_warnings();

    // A control signal routed at a target that does not exist rejects the
    // signal and warns, once per step.
    use hares_types::ControlSignal;
    dwelling.step().expect("the first step runs");
    dwelling.apply_control(
        "no such equipment",
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
    dwelling.step().expect("the second step runs");
    let first = dwelling.take_warnings();
    assert_eq!(first.len(), 1, "the first drain holds the one warning");
    dwelling.step().expect("the third step runs");
    let second = dwelling.take_warnings();
    assert!(
        second.is_empty(),
        "the second drain holds only new warnings, got {second:?}"
    );

    let result = dwelling.finish().expect("finish runs");
    // The record keeps every warning of the run: the fixture's
    // construction-time warning (drained above, never un-recorded) and the
    // one rejected-signal warning.
    assert_eq!(
        result
            .warnings
            .iter()
            .filter(|warning| warning.message.contains("no such equipment"))
            .count(),
        1,
        "the run record keeps every warning, not only the undrained ones"
    );
}

/// Load, ventilation, and pool fallbacks travel from HPXML equipment
/// resolution through both public warning sinks, not only the resolver's
/// local warning vector.
#[test]
fn load_ventilation_and_pool_fallbacks_reach_dwelling_and_run_result() {
    let path = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
    let fixture = std::fs::read_to_string(path).expect("fixture readable");
    let xml = fixture
        .replacen(
            "<PlugLoadType>other</PlugLoadType>",
            "<PlugLoadType>gaming console</PlugLoadType>",
            1,
        )
        .replacen(
            "<FanType>exhaust only</FanType>",
            "<FanType>swamp cooler</FanType>",
            1,
        )
        .replacen("              <FanPower>19.95</FanPower>\n", "", 1)
        .replacen(
            "<SystemIdentifier id='Pool'/>\n          <Type>none</Type>",
            "<SystemIdentifier id='Pool'/>\n          <Type>volcanic</Type>",
            1,
        );
    let mut config = dwelling_config(&sim_toml(""));
    config.hpxml = InputSource::Text(xml.into());
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");

    let expected = [
        "gaming console",
        "0.35 W/CFM",
        "defaulting ventilation type to 'hrv'",
        "volcanic",
    ];
    let assert_fallbacks = |warnings: &[Warning]| {
        for needle in expected {
            let matching: Vec<_> = warnings
                .iter()
                .filter(|warning| {
                    warning.source.as_ref() == "hpxml" && warning.message.contains(needle)
                })
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "exactly one structured warning must name {needle}, got {warnings:?}"
            );
            assert_eq!(
                matching[0].step_index, None,
                "the equipment fallback is a construction-time warning"
            );
        }
    };

    assert_fallbacks(&dwelling.take_warnings());
    dwelling.step().expect("a step runs");
    let result = dwelling.finish().expect("finish runs");
    assert_fallbacks(&result.warnings);
}

/// `gym_drain_sees_warnings_past_run_capacity`: a test actor sends one
/// out-of-bounds control signal per step (one rejected-signal warning each)
/// for 1 100 steps of BESTEST 600 at 900 s, with `take_warnings()` called
/// after every step: each drain returns exactly that step's warning, the
/// 1 001st included, and `RunResult.warnings` holds the first 1 000 with
/// `warnings_dropped` 100.
#[test]
fn gym_drain_sees_warnings_past_run_capacity() {
    use hares_types::ControlSignal;

    /// An actor that queues one control signal at a target that exists in
    /// no dwelling every `decide()`: one rejected-signal warning per step.
    struct RejectingActor;

    impl Actor for RejectingActor {
        fn name(&self) -> &str {
            "rejecting-actor"
        }

        fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
            out.push(DispatchRequest {
                target: hares_control::DispatchTarget::ByName(std::sync::Arc::from(
                    "no such equipment",
                )),
                signal: ControlSignal::PowerSetpoint {
                    active_power_w: 1.0000,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                priority: PriorityTier::Schedule,
            });
        }

        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }
    }

    let bestest = repo_root().join("tests/fixtures/bestest/600.toml");
    let mut dwelling = Dwelling::from_toml_config(&bestest).expect("the bestest dwelling builds");
    dwelling
        .add_actor(Box::new(RejectingActor))
        .expect("the actor registers");

    // The fixture's two construction-time envelope warnings are not the
    // step stream's: one drain before the loop leaves every drain inside it
    // exactly that step's rejected-signal warning.
    dwelling.take_warnings();

    for step in 0..1_100 {
        dwelling.step().expect("the step runs");
        let drained = dwelling.take_warnings();
        assert_eq!(
            drained.len(),
            1,
            "step {step}: the drain returns exactly that step's warning, got {:?}",
            drained
                .iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            drained[0].step_index,
            Some(step),
            "step {step}: the warning carries the step it was raised in"
        );
    }

    let result = dwelling.finish().expect("finish runs");
    // The fixture's declared rural site type silences the former
    // construction-time site-type warning (the synthetic building names no
    // facility type for the default to read), so the actor's 1 100
    // rejected-signal warnings start the record: it keeps its first 1 000
    // and counts 100 dropped past it. The per-step drains above are the
    // pinned semantics: every step's warning reached its step's drain, the
    // 1 001st included.
    assert_eq!(
        result.warnings.len(),
        1_000,
        "the run record holds its first 1 000 warnings"
    );
    assert_eq!(result.warnings_dropped, 100, "the drop count is the rest");
}

/// `engine_run_preserves_invariant_violation_type` (through the engine
/// seam): an
/// `InvariantViolation { check_name: "thermal_balance" }` from the run
/// reaches the engine's caller as that value.
#[test]
#[cfg(debug_assertions)]
fn engine_run_preserves_invariant_violation_type() {
    use std::fs;

    // The thermal-invariant wiring test's synthetic RC dwelling.
    const TOML: &str = r#"building_id = 999

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 3600
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 30.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

internal_gains_w = 200.0
internal_gains_constant = true
internal_gains_sensible_fraction = 1.0
internal_gains_radiant_fraction = 0.3

[[boundaries]]
id = "test-wall"
boundary_type = "Wall"
area_m2 = 48.0

[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.5
density_kg_m3 = 1000.0
specific_heat_j_kg_k = 1000.0

[[boundaries]]
id = "test-floor"
boundary_type = "Floor"
area_m2 = 48.0

[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.5
density_kg_m3 = 1000.0
specific_heat_j_kg_k = 1000.0

[schedule]
occupancy = 0.0
occupants_present = false
"#;

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("dwelling.toml");
    fs::write(&path, TOML).expect("write toml");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("dwelling builds");
    dwelling.set_thermal_invariant_failure_for_test();

    let sim_config = dwelling.sim_config().clone();
    let err = SimulationEngine::new()
        .run_dwelling(&mut dwelling, &sim_config)
        .expect_err("the invariant violation reaches the engine's caller");
    match &err {
        HaresError::InvariantViolation { check_name, .. } if check_name == "thermal_balance" => {}
        other => panic!("expected InvariantViolation(thermal_balance), got {other:?}"),
    }
}

/// `provenance_carries_equipment_zone_mapping`: for the leap-year inputs,
/// `Provenance.equipment` holds one entry per equipment whose `zone`,
/// `zone_type`, `ocv_source` and `notes` equal the preamble lines the
/// pinned `diagnostics_cz4a.csv` header recorded.
#[test]
fn provenance_carries_equipment_zone_mapping() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    dwelling.step().expect("step runs");
    let result = dwelling.finish().expect("finish runs");

    let pin = repo_root().join("crates/hares-core/tests/fixtures/diagnostics_cz4a.csv");
    let pin = std::fs::read_to_string(pin).expect("the pinned diagnostics CSV reads");
    let pinned_zone_lines: Vec<&str> = pin
        .lines()
        .filter(|line| line.starts_with("# eq zone_id: "))
        .collect();
    let pinned_cop_lines: Vec<&str> = pin
        .lines()
        .filter(|line| line.starts_with("# eq cop_"))
        .collect();

    assert_eq!(
        result.provenance.equipment.len(),
        dwelling.equipment().len(),
        "one entry per equipment"
    );
    // The pinned preamble carried one zone line per equipment that names a
    // zone (zoneless equipment had no line to write).
    let zoned = result
        .provenance
        .equipment
        .iter()
        .filter(|entry| entry.zone.is_some())
        .count();
    assert_eq!(
        zoned,
        pinned_zone_lines.len(),
        "one zone line per zoned equipment, matching the pinned preamble"
    );
    for entry in &result.provenance.equipment {
        let Some(zone) = entry.zone else {
            continue;
        };
        let zone_line = format!("# eq zone_id: {} -> ZoneId({})", entry.name, zone.0);
        let zone_line = match &entry.zone_type {
            Some(zone_type) => format!("{zone_line}, zone_type={zone_type}"),
            None => zone_line,
        };
        assert!(
            pinned_zone_lines.iter().any(|line| *line == zone_line),
            "the entry's zone line '{zone_line}' is in the pinned preamble"
        );
    }

    // The pinned cop lines are the heat pump water heater's notes.
    let hpwh = result
        .provenance
        .equipment
        .iter()
        .find(|entry| entry.name == "Heat Pump Water Heater")
        .expect("the heat pump water heater is in the provenance");
    assert_eq!(
        hpwh.zone_type.as_deref(),
        Some("living space"),
        "the zone type equals the pinned preamble's"
    );
    let note_lines: Vec<String> = hpwh.notes.clone();
    for pinned in &pinned_cop_lines {
        assert!(
            note_lines.iter().any(|line| line == pinned),
            "the pinned line '{pinned}' is among the HPWH's notes"
        );
    }
}

/// `provenance_records_callback_destination_marker`: a run with a `Callback`
/// report (the test callback attached) records `Destination::Callback`
/// for that report in `Provenance.config.reports`.
#[test]
fn provenance_records_callback_destination_marker() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CountingCallback {
        deliveries: StdArc<AtomicU64>,
    }

    impl hares_output::callback::BatchCallback for CountingCallback {
        fn on_batch(
            &mut self,
            _context: &hares_output::callback::BatchContext,
            _batch: &RecordBatch,
        ) -> Result<(), hares_output::callback::CallbackError> {
            self.deliveries.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    dwelling
        .attach_callback(
            "frame",
            Box::new(CountingCallback {
                deliveries: StdArc::new(AtomicU64::new(0)),
            }),
        )
        .expect("the callback attaches");
    dwelling.step().expect("step runs");
    let result = dwelling.finish().expect("finish runs");

    let frame = result
        .provenance
        .settings
        .sim_config
        .reports
        .iter()
        .find(|report| report.name == "frame")
        .expect("the report is in the recorded config");
    assert!(
        matches!(frame.destination, hares_input::Destination::Callback),
        "the recorded config's report carries the callback marker, got: {:?}",
        frame.destination
    );
}

/// A construction-time warning (the tariff parse warning) is in the run
/// record with its source, and the run's `warnings_dropped` starts at 0.
#[test]
fn run_result_warnings_carry_sources() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    use hares_tariff::ElectricTariff;
    let tariff = ElectricTariff {
        parse_warnings: vec!["test tariff parse warning".to_string()],
        ..ElectricTariff::default()
    };
    dwelling
        .set_tariff(tariff, chrono_tz::Tz::UTC)
        .expect("set_tariff with a parse warning succeeds");
    dwelling.step().expect("step runs");
    let result = dwelling.finish().expect("finish runs");
    assert!(
        result
            .warnings
            .iter()
            .any(|warning: &Warning| warning.message.contains("test tariff parse warning")),
        "the run record carries the construction-time warning: {:?}",
        result.warnings
    );
    assert_eq!(result.warnings_dropped, 0);
    let _ = StdDuration::ZERO;
}

/// A finished dwelling that loads a mid-run checkpoint is not stuck: the
/// restore replaces all of a run's state, the finished-run latch included,
/// so the dwelling steps again and its `finish()` returns the restored
/// run's own result, never the pre-restore Arc.
#[test]
fn finished_dwelling_loads_a_mid_run_checkpoint_and_finishes_anew() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    for _ in 0..10 {
        dwelling.step().expect("step runs");
    }
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");
    for _ in 10..96 {
        dwelling.step().expect("step runs");
    }
    let stale = dwelling.finish().expect("finish runs");
    assert!(
        dwelling.step().is_err(),
        "precondition: the finished latch holds before the restore"
    );

    dwelling
        .load_checkpoint(checkpoint)
        .expect("a finished dwelling loads a mid-run checkpoint");
    dwelling
        .step()
        .expect("the restored dwelling steps: the latch is gone");
    for _ in 11..96 {
        dwelling.step().expect("step runs");
    }
    let fresh = dwelling.finish().expect("finish after the restore runs");
    assert!(
        !std::sync::Arc::ptr_eq(&stale, &fresh),
        "finish() after the restore returns the restored run's own result, not the stale Arc"
    );
}

/// The same rule for the partial prior-segment restore: a finished
/// dwelling accepts `restore_building_state`, resets its `Memory` recorders
/// cleanly, steps again from the segment start and finalises its own result.
#[test]
fn finished_dwelling_restores_building_state_and_finishes_anew() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    for _ in 0..10 {
        dwelling.step().expect("step runs");
    }
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");
    for _ in 10..96 {
        dwelling.step().expect("step runs");
    }
    let stale = dwelling.finish().expect("finish runs");

    dwelling
        .restore_building_state(&checkpoint)
        .expect("a finished dwelling accepts the building-state restore");
    dwelling
        .step()
        .expect("the restored dwelling steps: the latch is gone");
    for _ in 1..96 {
        dwelling.step().expect("step runs");
    }
    let fresh = dwelling.finish().expect("finish after the restore runs");
    assert!(
        !std::sync::Arc::ptr_eq(&stale, &fresh),
        "finish() after the restore returns the re-run's own result, not the stale Arc"
    );

    let stale_report = &stale.reports[0];
    let fresh_report = &fresh.reports[0];
    let fresh_batch_rows: usize = fresh_report.batches().iter().map(|b| b.num_rows()).sum();
    assert_eq!(
        fresh_report.rows, 96,
        "the re-run's result must report the re-run's 96 rows"
    );
    assert_eq!(
        fresh_batch_rows, 96,
        "the re-run's result must carry the re-run's 96 rows of batches"
    );
    // 96 rows at output_chunk_size = 40 produce 3 batches (40 + 40 + 16).
    assert_eq!(fresh_report.batches().len(), 3);
    assert_eq!(fresh_report.batches_delivered, 3);
    // Starting step 0 from step 10's thermal state produces different step-0
    // temperatures/loads than the initial run, confirming the fresh batches
    // hold newly recorded rerun rows rather than the stale pre-restore batches.
    assert_ne!(
        stale_report.batches(),
        fresh_report.batches(),
        "the re-run's batches must carry fresh data from the restored state, not stale batches"
    );
}

/// A finished dwelling with a file-backed report refuses
/// `restore_building_state` before mutating any state: the finished latch,
/// cached `RunResult`, and published Parquet file remain intact.
#[test]
fn finished_file_backed_dwelling_rejects_restore_building_state_without_mutating() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let path = tmp.path().join("published.parquet");
    let report = format!(
        "\n[[reports]]\nname = \"disk\"\nselection = {{ verbosity = 2 }}\ndestination = {{ parquet = {{ path = {:?}, overwrite = false }} }}\n",
        path.to_string_lossy()
    );
    let toml = sim_toml(&report);
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    for _ in 0..10 {
        dwelling.step().expect("step runs");
    }
    let checkpoint = dwelling.save_checkpoint().expect("save checkpoint");
    for _ in 10..96 {
        dwelling.step().expect("step runs");
    }
    let finished = dwelling.finish().expect("finish runs");
    let published_bytes = std::fs::read(&path).expect("published parquet reads");

    let err = dwelling
        .restore_building_state(&checkpoint)
        .expect_err("a finished file-backed dwelling must reject restore_building_state");
    assert!(
        matches!(err, HaresError::Io(_)) && err.to_string().contains("disk"),
        "expected an actionable Io error naming the report, got: {err:?}"
    );
    assert!(
        dwelling.step().is_err(),
        "rejected restore must leave the finished latch intact"
    );
    let after = dwelling
        .finish()
        .expect("finish remains idempotent after rejected restore");
    assert!(
        std::sync::Arc::ptr_eq(&finished, &after),
        "rejected restore must keep the original RunResult intact"
    );
    assert_eq!(
        std::fs::read(&path).expect("published parquet reads after refusal"),
        published_bytes,
        "rejected restore must not alter the published file"
    );
}

/// The build identity's digest probe: the one-variable actor the
/// catalogue digest test registers. It declares a single state flag,
/// exposes the telemetry map built from that declaration and dispatches
/// nothing.
struct SingleVariableActor {
    telemetry: Telemetry,
}

const DIGEST_PROBE_VARIABLES: &[TelemetryField] = &[TelemetryField::state_flag(
    "digest_probe_flag",
    "one declared variable for the catalogue digest probe",
)];

impl SingleVariableActor {
    fn new() -> Self {
        Self {
            telemetry: Telemetry::from_fields(DIGEST_PROBE_VARIABLES),
        }
    }
}

impl Actor for SingleVariableActor {
    fn name(&self) -> &str {
        "digest_probe"
    }

    fn output_variables(&self) -> &[TelemetryField] {
        DIGEST_PROBE_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        Some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}
}

/// Decodes the 64 lowercase hex chars of a catalogue digest into the 32
/// bytes the provenance field records.
fn hex_digest_bytes(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64, "the digest is 64 hex chars: {hex}");
    let value = |c: u8| -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            other => panic!("the digest is lowercase hex: {other}"),
        }
    };
    let bytes = hex.as_bytes();
    let mut digest = [0u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = (value(bytes[index * 2]) << 4) | value(bytes[index * 2 + 1]);
    }
    digest
}

/// `provenance_carries_build_identity`: a finished run's provenance
/// records the build identity (equal field for field to the compile-time
/// record) and the catalogue's digest (the hex the catalogue's digest
/// prints, decoded).
#[test]
fn provenance_carries_build_identity() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let result = dwelling.simulate().expect("the run finishes");

    let info = hares_core::BuildInfo::get();
    let build = &result.provenance.build;
    assert_eq!(build.version, info.version);
    assert_eq!(build.commit, info.commit);
    assert_eq!(build.dirty, info.dirty);
    assert_eq!(build.profile, info.profile);
    assert_eq!(build.features, info.features);
    assert_eq!(build.rustc, info.rustc);

    assert_eq!(
        result.provenance.catalogue_digest,
        hex_digest_bytes(&dwelling.catalogue().digest()),
        "the provenance digest is the catalogue's digest"
    );
}

/// `provenance_digest_equals_schema_metadata`: the provenance digest,
/// hex-encoded, equals the report schema's `hares:catalogue_digest`
/// metadata.
#[test]
fn provenance_digest_equals_schema_metadata() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let result = dwelling.simulate().expect("the run finishes");

    let batch = result.reports[0]
        .batches()
        .first()
        .expect("the memory report holds batches");
    let schema = batch.schema();
    let metadata = schema
        .metadata
        .get("hares:catalogue_digest")
        .expect("the schema carries the catalogue digest metadata");
    let hex: String = result
        .provenance
        .catalogue_digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(hex, *metadata);
}

#[test]
fn provenance_digest_equals_frozen_report_schema_metadata_after_live_mutation() {
    let toml = format!(
        "metrics = true\n{}",
        sim_toml_for(&memory_report("frame", 3), 7200)
    );
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    common::add_scheduled_load(
        &mut dwelling,
        "Baseline Load",
        400.0,
        hares_types::BusId::MAIN,
        "Lighting",
    );
    dwelling
        .step()
        .expect("first step freezes the report schema");
    common::add_scheduled_load(
        &mut dwelling,
        "MidRun Load",
        250.0,
        hares_types::BusId::MAIN,
        "Lighting",
    );

    let result = dwelling.simulate().expect("the run finishes");
    let batch = result.reports[0]
        .batches()
        .first()
        .expect("the memory report holds batches");
    let metadata = batch
        .schema()
        .metadata()
        .get("hares:catalogue_digest")
        .expect("the schema carries the catalogue digest metadata")
        .clone();
    let hex: String = result
        .provenance
        .catalogue_digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        hex, metadata,
        "provenance catalogue digest must equal the frozen report schema metadata after a live mutation"
    );
}

/// `two_runs_carry_the_same_build_identity`: two runs of one build record
/// the same identity, field for field.
#[test]
fn two_runs_carry_the_same_build_identity() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut first = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let mut second = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let first = first.simulate().expect("the run finishes");
    let second = second.simulate().expect("the run finishes");
    assert_eq!(first.provenance.build, second.provenance.build);
    assert_eq!(
        first.provenance.catalogue_digest, second.provenance.catalogue_digest,
        "one catalogue per input set: the digests equal too"
    );
}

/// `catalogue_digest_changes_when_a_variable_is_added`: a test actor
/// declaring one variable moves the run's catalogue digest.
#[test]
fn catalogue_digest_changes_when_a_variable_is_added() {
    let toml = sim_toml(&memory_report("frame", 2));
    let mut plain = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let plain = plain.simulate().expect("the run finishes");

    let mut extended = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    extended
        .add_actor(Box::new(SingleVariableActor::new()))
        .expect("the actor registers");
    let extended = extended.simulate().expect("the run finishes");

    assert_ne!(
        plain.provenance.catalogue_digest, extended.provenance.catalogue_digest,
        "the declared variable is a catalogue change"
    );
}

/// `catalogue_digest_equal_for_two_builds_of_one_blueprint`: two builds of
/// one blueprint record the same catalogue digest.
#[test]
fn catalogue_digest_equal_for_two_builds_of_one_blueprint() {
    let toml = sim_toml(&memory_report("frame", 2));
    let first = DwellingBlueprint::from_config(dwelling_config(&toml))
        .expect("blueprint")
        .build()
        .expect("the dwelling builds");
    let second = DwellingBlueprint::from_config(dwelling_config(&toml))
        .expect("blueprint")
        .build()
        .expect("the dwelling builds");
    assert_eq!(first.catalogue().digest(), second.catalogue().digest());
}

/// An initialized event load carrying `name` and `class`, with a constant
/// (never-starting) event schedule and no zone gains. `class` decides
/// whether its init finds ZIP coefficients: a class outside the ZIP table
/// falls back to constant power and warns.
fn event_load_with_class(name: &str, class: &str, env: &EnvironmentState) -> Box<dyn Equipment> {
    use hares_equipment::event_load::EventBasedLoad;
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    raw.insert("event_window_source".to_string(), "constant".into());
    raw.insert("event_probability_source".to_string(), "constant".into());
    raw.insert("event_probability_constant".to_string(), 0.0.into());
    raw.insert("active_power_w".to_string(), 1000.0.into());
    raw.insert("active_duration_s".to_string(), 60.0.into());
    raw.insert("cooldown_duration_s".to_string(), 60.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
    raw.insert("latent_gain_fraction".to_string(), 0.0.into());
    let config = EquipmentConfig::raw(name.to_string(), class.to_string(), raw).with_rng_stream(
        hares_types::rng::RngStream::event_load(hares_types::rng::dwelling_seed(0, 1), name),
    );
    let mut eq = EventBasedLoad::new(config.clone());
    eq.init(&config, env).expect("init the event load");
    Box::new(eq)
}

/// The load-equipment constant-power fallback is raised during init; the
/// dwelling drains it after assembly, so it reaches both public warning
/// sinks.
#[test]
fn load_equipment_init_warning_reaches_dwelling_and_run_result() {
    use hares_input::EquipmentSpec;
    let parameters = serde_json::json!({
        "active_power_w": 1000.0,
        "active_duration_s": 60.0,
        "cooldown_duration_s": 60.0,
        "event_window_source": "constant",
        "event_probability_source": "constant",
        "event_probability_constant": 0.0,
        "sensible_gain_fraction": 0.0,
        "latent_gain_fraction": 0.0,
    });
    let mut blueprint =
        DwellingBlueprintBuilder::from_config(dwelling_config(&sim_toml(""))).expect("blueprint");
    blueprint
        .add_equipment_spec(EquipmentSpec {
            distribution_system_idref: None,
            name: "Microwave".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: parameters.as_object().expect("object").clone(),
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
        })
        .expect("add the microwave spec");
    let mut dwelling = blueprint.build().expect("dwelling builds");

    let assert_init_warning = |warnings: &[Warning]| {
        let matching: Vec<_> = warnings
            .iter()
            .filter(|warning| {
                warning.source.as_ref() == "Microwave"
                    && warning.message.contains("ZIP coefficients")
            })
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "exactly one load-equipment init warning, got {warnings:?}"
        );
        assert_eq!(
            matching[0].step_index, None,
            "the load-equipment fallback is a construction-time warning"
        );
    };
    assert_init_warning(&dwelling.take_warnings());
    dwelling.step().expect("a step runs");
    let result = dwelling.finish().expect("finish runs");
    assert_init_warning(&result.warnings);
}

/// `Dwelling::add_equipment` drains an accepted candidate's init warnings
/// into the dwelling's warning log.
#[test]
fn add_equipment_delivers_load_init_warning() {
    let mut dwelling =
        Dwelling::from_config(dwelling_config(&sim_toml(""))).expect("dwelling builds");
    let env = dwelling.latest_env().clone();
    dwelling
        .add_equipment(event_load_with_class(
            "Added Event Load",
            "EventBasedLoad",
            &env,
        ))
        .expect("add the event load");

    let warnings = dwelling.take_warnings();
    let matching: Vec<_> = warnings
        .iter()
        .filter(|warning| {
            warning.source.as_ref() == "Added Event Load"
                && warning.message.contains("ZIP coefficients")
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "the added load's init warning reaches the dwelling log, got {warnings:?}"
    );
}

/// `Dwelling::replace_equipment` drains the replacement's init warnings into
/// the dwelling's warning log.
#[test]
fn replace_equipment_delivers_load_init_warning() {
    let mut dwelling =
        Dwelling::from_config(dwelling_config(&sim_toml(""))).expect("dwelling builds");
    let env = dwelling.latest_env().clone();
    // A class-default ZIP row leaves the first load warning-free.
    dwelling
        .add_equipment(event_load_with_class("Swapped Load", "Cooking Range", &env))
        .expect("add the first load");
    dwelling.take_warnings();

    let replacement = event_load_with_class("Swapped Load", "EventBasedLoad", &env);
    dwelling
        .replace_equipment("Swapped Load", replacement)
        .expect("replace the load");

    let warnings = dwelling.take_warnings();
    let matching: Vec<_> = warnings
        .iter()
        .filter(|warning| {
            warning.source.as_ref() == "Swapped Load"
                && warning.message.contains("ZIP coefficients")
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "the replacement's init warning reaches the dwelling log, got {warnings:?}"
    );
}

/// A rejected candidate's init warning travels on the
/// `HaresError::RejectedEquipment` error and never leaks into the dwelling's
/// warning log: the candidate never joined the dwelling.
#[test]
fn rejected_load_carries_its_init_warning_without_leaking_it() {
    let mut dwelling =
        Dwelling::from_config(dwelling_config(&sim_toml(""))).expect("dwelling builds");
    let env = dwelling.latest_env().clone();
    dwelling
        .add_equipment(event_load_with_class(
            "Duplicate Load",
            "Cooking Range",
            &env,
        ))
        .expect("add the first load");
    dwelling.take_warnings();

    let candidate = event_load_with_class("Duplicate Load", "EventBasedLoad", &env);
    let err = dwelling
        .add_equipment(candidate)
        .expect_err("a duplicate name must be rejected");
    match err {
        HaresError::RejectedEquipment { warnings, .. } => {
            let matching: Vec<_> = warnings
                .iter()
                .filter(|message| message.contains("ZIP coefficients"))
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "exactly one candidate init warning rides on the error, got {warnings:?}"
            );
            assert!(
                matching[0].starts_with("Duplicate Load: "),
                "the error warning retains the candidate's source, got {}",
                matching[0]
            );
        }
        other => panic!("expected RejectedEquipment, got: {other:?}"),
    }
    let leaked: Vec<_> = dwelling
        .take_warnings()
        .into_iter()
        .filter(|warning| warning.message.contains("ZIP coefficients"))
        .collect();
    assert!(
        leaked.is_empty(),
        "a rejected candidate's warning must not leak into the dwelling log, got {leaked:?}"
    );
}

// ---------------------------------------------------------------------------
// Model metadata: capability_flags and model_validity follow the run's
// resolved model configuration.
// ---------------------------------------------------------------------------

/// A thin wood layer: one diurnal RC sub-layer, so neither the split rule
/// nor the ladder reduction engages.
const THIN_LAYER: (f64, f64, f64, f64) = (0.01, 0.140, 530.0, 900.0);
/// A 0.1 m concrete layer: three sub-layers, so the split engages below the
/// five-node ladder cap.
const MEDIUM_CONCRETE_LAYER: (f64, f64, f64, f64) = (0.1, 1.13, 1400.0, 1000.0);
/// A 0.3 m concrete layer: seven sub-layers, past the five-node cap.
const THICK_CONCRETE_LAYER: (f64, f64, f64, f64) = (0.3, 1.13, 1400.0, 1000.0);
/// A 0.6 m concrete layer: the same-zone zero-flux cut keeps half, leaving a
/// 0.3 m kept fin whose split count still exceeds the five-node cap.
const SAME_ZONE_THICK_CONCRETE_LAYER: (f64, f64, f64, f64) = (0.6, 1.13, 1400.0, 1000.0);

/// One synthetic boundary table with no material layers.
fn bare_boundary(id: &str, boundary_type: &str, area_m2: f64, exterior_zone: &str) -> String {
    format!(
        r#"[[boundaries]]
id = "{id}"
boundary_type = "{boundary_type}"
area_m2 = {area_m2}
exterior_zone = "{exterior_zone}"
"#
    )
}

/// One synthetic boundary table with a single material layer.
fn layered_boundary(
    id: &str,
    boundary_type: &str,
    area_m2: f64,
    exterior_zone: &str,
    layer: (f64, f64, f64, f64),
) -> String {
    let (thickness_m, conductivity_w_m_k, density_kg_m3, specific_heat_j_kg_k) = layer;
    format!(
        r#"[[boundaries]]
id = "{id}"
boundary_type = "{boundary_type}"
area_m2 = {area_m2}
exterior_zone = "{exterior_zone}"

[[boundaries.material_layers]]
thickness_m = {thickness_m}
conductivity_w_m_k = {conductivity_w_m_k}
density_kg_m3 = {density_kg_m3}
specific_heat_j_kg_k = {specific_heat_j_kg_k}
"#
    )
}

/// A one-step synthetic run with `warmup = "disabled"`, the given step
/// length, equipment name and explicit boundary tables.
fn synthetic_model_run(time_res: u64, equipment_name: &str, boundaries: &[String]) -> RunResult {
    let boundaries = boundaries.join("\n");
    let toml = format!(
        r#"building_id = 1

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = {time_res}
duration = {time_res}
output_chunk_size = 100
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "{equipment_name}"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
occupants_present = false

{boundaries}
"#
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("model_metadata.toml");
    std::fs::write(&path, toml).expect("write the synthetic TOML");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("the synthetic dwelling builds");
    let result = dwelling.simulate().expect("the synthetic run simulates");
    (*result).clone()
}

/// The ochre base fixture over the Denver weather and BEopt schedule, the
/// repo's defaults tree and a one-step simulation config.
fn base_xml_config(sim_toml: &str) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(repo_root().join("tests/fixtures/hpxml/ochre_samples/base.xml")),
        schedule: Some(InputSource::Path(
            repo_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            hares_input::SimulationConfig::from_toml(sim_toml).expect("sim config parses"),
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

fn correction_state(result: &RunResult, correction: ModelCorrection) -> ModelCorrectionState {
    result
        .model_validity
        .corrections
        .iter()
        .find(|entry| entry.correction == correction)
        .unwrap_or_else(|| panic!("the model validity reports {correction:?}"))
        .state
}

#[test]
fn all_applicable_model_corrections_active_yield_full_validity_scope() {
    let boundaries = [
        layered_boundary("wall", "Wall", 24.0, "Outdoor", THICK_CONCRETE_LAYER),
        bare_boundary("slab", "Slab", 48.0, "Ground"),
    ];
    let result = synthetic_model_run(900, "IdealHvac", &boundaries);

    assert_eq!(result.capability_flags.version, MODEL_METADATA_VERSION);
    assert_eq!(result.model_validity.version, MODEL_METADATA_VERSION);
    assert!(
        result.capability_flags.ground_coupling_iso13370_slab,
        "the slab resolves through the corrected ground coupling"
    );
    assert!(
        !result
            .capability_flags
            .ground_coupling_iso13370_foundation_wall,
        "the dwelling has no foundation wall"
    );
    assert!(
        result.capability_flags.envelope_rc_split,
        "the 0.3 m concrete wall splits into multiple diurnal sub-layers"
    );
    assert!(
        result.capability_flags.envelope_band_limited_ladder,
        "the 0.3 m concrete wall resolves past the five-node cap"
    );
    assert!(
        result.capability_flags.hvac_load_to_setpoint,
        "Ideal HVAC auto at 900 s runs load-to-setpoint"
    );
    assert_eq!(result.model_validity.scope, ModelValidityScope::Full);
    assert_eq!(
        result
            .model_validity
            .corrections
            .iter()
            .map(|entry| entry.correction)
            .collect::<Vec<_>>(),
        ModelCorrection::ALL.to_vec(),
        "every correction is reported in canonical order"
    );
    for entry in &result.model_validity.corrections {
        let expected = if entry.correction == ModelCorrection::GroundCouplingIso13370FoundationWall
        {
            ModelCorrectionState::NotApplicable
        } else {
            ModelCorrectionState::Active
        };
        assert_eq!(
            entry.state, expected,
            "{:?} has the expected state",
            entry.correction
        );
    }
}

#[test]
fn no_applicable_model_corrections_yield_not_applicable_validity_scope() {
    let result = synthetic_model_run(
        900,
        "None",
        &[
            bare_boundary("wall", "Wall", 24.0, "Outdoor"),
            bare_boundary("roof", "Roof", 48.0, "Outdoor"),
            bare_boundary("floor", "Floor", 48.0, "Outdoor"),
        ],
    );

    assert_eq!(
        result.capability_flags,
        hares_core::CapabilityFlags {
            version: MODEL_METADATA_VERSION,
            ground_coupling_iso13370_slab: false,
            ground_coupling_iso13370_foundation_wall: false,
            envelope_rc_split: false,
            envelope_band_limited_ladder: false,
            hvac_load_to_setpoint: false,
        }
    );
    assert_eq!(
        result.model_validity.scope,
        ModelValidityScope::NotApplicable
    );
    assert!(
        result
            .model_validity
            .corrections
            .iter()
            .all(|entry| entry.state == ModelCorrectionState::NotApplicable),
        "a massless wall and no HVAC leave every correction without an applicable surface"
    );
}

#[test]
fn ground_coupling_flags_follow_the_resolved_boundary_paths() {
    let without_ground = synthetic_model_run(
        900,
        "None",
        &[
            layered_boundary("wall", "Wall", 24.0, "Outdoor", THIN_LAYER),
            layered_boundary("floor", "Floor", 48.0, "Ground", THIN_LAYER),
        ],
    );
    assert!(
        !without_ground
            .capability_flags
            .ground_coupling_iso13370_slab
    );
    assert!(
        !without_ground
            .capability_flags
            .ground_coupling_iso13370_foundation_wall
    );
    assert_eq!(
        correction_state(&without_ground, ModelCorrection::GroundCouplingIso13370Slab),
        ModelCorrectionState::NotApplicable
    );
    assert_eq!(
        correction_state(
            &without_ground,
            ModelCorrection::GroundCouplingIso13370FoundationWall
        ),
        ModelCorrectionState::NotApplicable
    );

    let with_slab = synthetic_model_run(
        900,
        "None",
        &[
            layered_boundary("wall", "Wall", 24.0, "Outdoor", THIN_LAYER),
            bare_boundary("slab", "Slab", 48.0, "Ground"),
        ],
    );
    assert!(with_slab.capability_flags.ground_coupling_iso13370_slab);
    assert!(
        !with_slab
            .capability_flags
            .ground_coupling_iso13370_foundation_wall
    );
    assert_eq!(
        correction_state(&with_slab, ModelCorrection::GroundCouplingIso13370Slab),
        ModelCorrectionState::Active
    );
    assert_eq!(
        correction_state(
            &with_slab,
            ModelCorrection::GroundCouplingIso13370FoundationWall
        ),
        ModelCorrectionState::NotApplicable
    );

    let above_grade_wall = synthetic_model_run(
        900,
        "None",
        &[
            layered_boundary("wall", "FoundationWall", 12.0, "Outdoor", THIN_LAYER),
            layered_boundary("floor", "Floor", 48.0, "Ground", THIN_LAYER),
        ],
    );
    assert!(
        !above_grade_wall
            .capability_flags
            .ground_coupling_iso13370_slab
    );
    assert!(
        !above_grade_wall
            .capability_flags
            .ground_coupling_iso13370_foundation_wall
    );
    assert_eq!(
        correction_state(
            &above_grade_wall,
            ModelCorrection::GroundCouplingIso13370FoundationWall
        ),
        ModelCorrectionState::Inactive,
        "an above-grade foundation wall has the surface but not a corrected ground path"
    );

    // The ochre base fixture's slab and below-grade foundation wall resolve
    // through the 2D Kiva ground domains.
    let toml = "start_time = \"2024-01-01T00:00:00-07:00\"\nduration = 900\ntime_res = 900\noutput_chunk_size = 40\nwarmup = \"disabled\"\n";
    let mut base = Dwelling::from_config(base_xml_config(toml)).expect("base dwelling builds");
    assert!(
        base.resolved_model()
            .boundaries
            .iter()
            .any(|boundary| boundary.r_source == RValueSource::KivaSlab),
        "the base fixture's slab resolves through the 2D Kiva ground domain"
    );
    assert!(
        base.resolved_model()
            .boundaries
            .iter()
            .any(|boundary| boundary.r_source == RValueSource::KivaFoundationWall),
        "the base fixture's foundation wall resolves through the 2D Kiva ground domain"
    );
    let base_result = base.simulate().expect("the one-step base run simulates");
    assert!(
        base_result.capability_flags.ground_coupling_iso13370_slab,
        "the base fixture has a slab taking the corrected ground path"
    );
    assert!(
        base_result
            .capability_flags
            .ground_coupling_iso13370_foundation_wall,
        "the base fixture's below-grade foundation wall takes the corrected ground path"
    );
    assert_eq!(
        correction_state(
            &base_result,
            ModelCorrection::GroundCouplingIso13370FoundationWall
        ),
        ModelCorrectionState::Active
    );
}

#[test]
fn envelope_flags_follow_the_resolved_layer_resolution() {
    let wall_and_floor = |layer| {
        [
            layered_boundary("wall", "Wall", 24.0, "Outdoor", layer),
            layered_boundary("floor", "Floor", 48.0, "Ground", THIN_LAYER),
        ]
    };

    let thin = synthetic_model_run(900, "None", &wall_and_floor(THIN_LAYER));
    assert!(!thin.capability_flags.envelope_rc_split);
    assert!(!thin.capability_flags.envelope_band_limited_ladder);
    assert_eq!(
        correction_state(&thin, ModelCorrection::EnvelopeRcSplit),
        ModelCorrectionState::Inactive,
        "thin capacitive layers exist but none splits"
    );
    assert_eq!(
        correction_state(&thin, ModelCorrection::EnvelopeBandLimitedLadder),
        ModelCorrectionState::Inactive,
        "two-faced capacitive layers exist but none reaches the cap"
    );
    assert_eq!(thin.model_validity.scope, ModelValidityScope::Partial);

    let medium = synthetic_model_run(900, "None", &wall_and_floor(MEDIUM_CONCRETE_LAYER));
    assert!(medium.capability_flags.envelope_rc_split);
    assert!(!medium.capability_flags.envelope_band_limited_ladder);
    assert_eq!(
        correction_state(&medium, ModelCorrection::EnvelopeRcSplit),
        ModelCorrectionState::Active
    );
    assert_eq!(
        correction_state(&medium, ModelCorrection::EnvelopeBandLimitedLadder),
        ModelCorrectionState::Inactive
    );

    let thick = synthetic_model_run(900, "None", &wall_and_floor(THICK_CONCRETE_LAYER));
    assert!(thick.capability_flags.envelope_rc_split);
    assert!(thick.capability_flags.envelope_band_limited_ladder);
    assert_eq!(
        correction_state(&thick, ModelCorrection::EnvelopeRcSplit),
        ModelCorrectionState::Active
    );
    assert_eq!(
        correction_state(&thick, ModelCorrection::EnvelopeBandLimitedLadder),
        ModelCorrectionState::Active
    );
    assert_eq!(
        thick.model_validity.scope,
        ModelValidityScope::Full,
        "both applicable envelope corrections are active"
    );
}

#[test]
fn same_zone_material_layer_splits_without_claiming_the_two_faced_ladder() {
    let boundaries = [
        layered_boundary(
            "party",
            "Wall",
            24.0,
            "Conditioned",
            SAME_ZONE_THICK_CONCRETE_LAYER,
        ),
        bare_boundary("roof", "Roof", 48.0, "Outdoor"),
        bare_boundary("floor", "Floor", 48.0, "Outdoor"),
    ];
    let result = synthetic_model_run(900, "None", &boundaries);

    assert!(
        result.capability_flags.envelope_rc_split,
        "the kept 0.3 m same-zone concrete fin splits into multiple diurnal sub-layers"
    );
    assert!(
        !result.capability_flags.envelope_band_limited_ladder,
        "a same-zone fin never condenses to the two-faced band-limited ladder"
    );
    assert_eq!(
        correction_state(&result, ModelCorrection::EnvelopeRcSplit),
        ModelCorrectionState::Active
    );
    assert_eq!(
        correction_state(&result, ModelCorrection::EnvelopeBandLimitedLadder),
        ModelCorrectionState::NotApplicable,
        "no two-faced capacitive surface exists in the run"
    );
}

#[test]
fn envelope_flags_do_not_claim_reduction_for_two_faced_lut_layers() {
    let toml = "start_time = \"2024-01-01T00:00:00-07:00\"\nduration = 900\ntime_res = 900\noutput_chunk_size = 40\nwarmup = \"disabled\"\n";
    let xml = std::fs::read_to_string(
        repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml"),
    )
    .expect("the cz4a HPXML reads")
    .replace(
        "<AreaFraction>1.0</AreaFraction>",
        "<AreaFraction>0.0</AreaFraction>",
    )
    .replace(
        "<AreaFraction dataSource='software'>0.4</AreaFraction>",
        "<AreaFraction dataSource='software'>0.0</AreaFraction>",
    );
    let mut config = dwelling_config(toml);
    config.hpxml = InputSource::Text(xml.into());
    config.settings.overrides =
        Some(serde_json::json!({"envelope": {"opaque_r_scale": 10.0, "thermal_mass_scale": 1.0}}));
    let mut dwelling = Dwelling::from_config(config).expect("cz4a dwelling builds");
    assert!(
        dwelling
            .resolved_model()
            .boundaries
            .iter()
            .all(|boundary| !boundary.same_zone),
        "the fixture isolates two-faced boundaries"
    );
    assert!(
        dwelling.resolved_model().boundaries.iter().any(|boundary| {
            !boundary.same_zone
                && boundary.rc_path == hares_envelope::boundary_rc::RCPath::Precomputed
                && boundary.layers.iter().any(|layer| {
                    hares_envelope::boundary_rc::resolves_to_band_limited_ladder(
                        layer.r_m2k_w,
                        layer.c_j_m2k,
                    )
                })
        }),
        "the scaled fixture has a two-faced LUT layer past the material-path reduction threshold"
    );

    let result = dwelling
        .simulate()
        .expect("the one-step base run simulates");

    assert!(
        !result.capability_flags.envelope_rc_split,
        "the two-faced precomputed LUT path retains its supplied layer discretization"
    );
    assert!(
        !result.capability_flags.envelope_band_limited_ladder,
        "the two-faced precomputed LUT path keeps its layers unsplit and never builds a ladder"
    );
}

#[test]
fn hvac_load_to_setpoint_flag_follows_the_equipment_configuration() {
    let thick_wall_and_floor = [
        layered_boundary("wall", "Wall", 24.0, "Outdoor", THICK_CONCRETE_LAYER),
        layered_boundary("floor", "Floor", 48.0, "Ground", THIN_LAYER),
    ];

    let no_hvac = synthetic_model_run(900, "None", &thick_wall_and_floor);
    assert!(!no_hvac.capability_flags.hvac_load_to_setpoint);
    assert_eq!(
        correction_state(&no_hvac, ModelCorrection::HvacLoadToSetpoint),
        ModelCorrectionState::NotApplicable
    );

    let ideal_fine = synthetic_model_run(60, "IdealHvac", &thick_wall_and_floor);
    assert!(
        !ideal_fine.capability_flags.hvac_load_to_setpoint,
        "Ideal HVAC auto at 60 s on a fixed-speed unit takes the non-ideal path"
    );
    assert_eq!(
        correction_state(&ideal_fine, ModelCorrection::HvacLoadToSetpoint),
        ModelCorrectionState::Inactive
    );

    let ideal_coarse = synthetic_model_run(900, "IdealHvac", &thick_wall_and_floor);
    assert!(
        ideal_coarse.capability_flags.hvac_load_to_setpoint,
        "Ideal HVAC auto at 900 s runs load-to-setpoint"
    );
    assert_eq!(
        correction_state(&ideal_coarse, ModelCorrection::HvacLoadToSetpoint),
        ModelCorrectionState::Active
    );

    // The cz4a fixture's real air-source heat pump runs the corrected law
    // below the retired 300 s threshold as well as at 900 s.
    let toml = "start_time = \"2024-02-27T00:00:00-07:00\"\nduration = 300\ntime_res = 60\noutput_chunk_size = 40\nwarmup = \"disabled\"\n";
    let mut dwelling = Dwelling::from_config(dwelling_config(toml)).expect("dwelling builds");
    let result = dwelling.simulate().expect("the 60 s run simulates");
    assert!(
        result.capability_flags.hvac_load_to_setpoint,
        "a real HVAC class runs load-to-setpoint at a 60 s step"
    );
    assert_eq!(
        correction_state(&result, ModelCorrection::HvacLoadToSetpoint),
        ModelCorrectionState::Active
    );
}

#[test]
fn model_metadata_serialises_versioned_names_in_canonical_order() {
    let boundaries = [
        layered_boundary("wall", "Wall", 24.0, "Outdoor", THICK_CONCRETE_LAYER),
        bare_boundary("slab", "Slab", 48.0, "Ground"),
    ];
    let result = synthetic_model_run(900, "IdealHvac", &boundaries);
    let flags = serde_json::to_value(&result.capability_flags).expect("flags serialize");
    assert_eq!(flags["version"], 1);
    assert_eq!(flags["ground_coupling_iso13370_slab"], true);
    assert_eq!(flags["ground_coupling_iso13370_foundation_wall"], false);
    assert_eq!(flags["envelope_rc_split"], true);
    assert_eq!(flags["envelope_band_limited_ladder"], true);
    assert_eq!(flags["hvac_load_to_setpoint"], true);
    let validity = serde_json::to_value(&result.model_validity).expect("validity serializes");
    assert_eq!(validity["version"], 1);
    assert_eq!(validity["scope"], "full");
    let corrections = validity["corrections"]
        .as_array()
        .expect("the corrections array");
    assert_eq!(corrections.len(), ModelCorrection::ALL.len());
    for (entry, correction) in corrections.iter().zip(ModelCorrection::ALL) {
        assert_eq!(entry["correction"], correction.as_str());
        let expected_state = if correction == ModelCorrection::GroundCouplingIso13370FoundationWall
        {
            "not_applicable"
        } else {
            "active"
        };
        assert_eq!(entry["state"], expected_state);
        assert_eq!(
            serde_json::to_value(correction).expect("correction serializes"),
            serde_json::json!(correction.as_str()),
            "the serde spelling and the Python read-back string agree"
        );
    }
    for state in [
        ModelCorrectionState::Active,
        ModelCorrectionState::Inactive,
        ModelCorrectionState::NotApplicable,
    ] {
        assert_eq!(
            serde_json::to_value(state).expect("state serializes"),
            serde_json::json!(state.as_str())
        );
    }
    for scope in [
        ModelValidityScope::Full,
        ModelValidityScope::Partial,
        ModelValidityScope::NotApplicable,
    ] {
        assert_eq!(
            serde_json::to_value(scope).expect("scope serializes"),
            serde_json::json!(scope.as_str())
        );
    }
    // Existing RunResult fields remain populated beside the metadata.
    assert_eq!(
        result.provenance.build.version,
        hares_core::BuildInfo::get().version
    );
    assert_eq!(result.warnings_dropped, 0);
    assert!(result.metrics.is_none(), "metrics were not requested");
}
