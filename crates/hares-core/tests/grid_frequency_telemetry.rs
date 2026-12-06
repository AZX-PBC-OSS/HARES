//! The grid-frequency telemetry surface: `Dwelling::telemetry` publishes
//! the instantaneous and nominal service frequencies, the observation plan
//! resolves both channels with `Unit::Hertz`, and a report selecting
//! `"Grid Frequency (Hz)"` by name records the exact per-step environment
//! frequency (including a runtime `set_frequency` disturbance) with Arrow
//! field unit metadata `"Hz"`.

use std::fs;
use std::path::Path;

use arrow::array::Float64Array;
use hares_core::Dwelling;
use hares_types::Unit;

/// A minimal synthetic-TOML dwelling whose declared grid service is the
/// given frequency and baseline voltage, with a named report selecting the
/// instantaneous grid-frequency column at every step. `output_chunk_size`
/// one flushes each step's row, so a mid-run disturbance lands in the
/// batches the test reads.
fn write_grid_toml(path: &Path, frequency_hz: f64, voltage_pu: f64) {
    let content = format!(
        r#"building_id = 9404

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1
master_seed = 0

[simulation.grid]
frequency_hz = {frequency_hz}
voltage_pu = {voltage_pu}

[[simulation.reports]]
name = "frequency"
selection = {{ named = ["Grid Frequency (Hz)"] }}
frequency = "timestep"
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#
    );
    fs::write(path, content).expect("write synthetic TOML");
}

fn build_dwelling(tag: &str, frequency_hz: f64, voltage_pu: f64) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    write_grid_toml(&toml_path, frequency_hz, voltage_pu);
    Dwelling::from_toml_config(&toml_path).expect("build dwelling")
}

/// `Dwelling::telemetry` publishes the declared service's frequencies on
/// both a 50 Hz and a 60 Hz dwelling, before and after a step, and tracks
/// a runtime disturbance on the instantaneous channel while the nominal
/// stays the declared service frequency.
#[test]
fn telemetry_publishes_the_declared_and_disturbed_frequencies() {
    for (declared_hz, voltage_pu) in [(50.0, 0.96), (60.0, 1.0)] {
        let mut dwelling = build_dwelling("frequency-telemetry", declared_hz, voltage_pu);
        let telemetry = dwelling.telemetry().expect("telemetry builds");
        assert_eq!(
            telemetry.grid_frequency_hz, declared_hz,
            "the instantaneous frequency is the declared service frequency before the first step"
        );
        assert_eq!(
            telemetry.nominal_frequency_hz, declared_hz,
            "the nominal frequency is the declared service frequency before the first step"
        );

        dwelling.step().expect("a nominal step");
        let telemetry = dwelling.telemetry().expect("telemetry builds");
        assert_eq!(telemetry.grid_frequency_hz, declared_hz);
        assert_eq!(telemetry.nominal_frequency_hz, declared_hz);

        // A runtime disturbance moves the instantaneous channel only.
        let disturbed_hz = declared_hz - 1.0;
        dwelling
            .set_frequency(disturbed_hz)
            .expect("an in-band disturbance");
        dwelling.step().expect("the disturbed step");
        let telemetry = dwelling.telemetry().expect("telemetry builds");
        assert_eq!(
            telemetry.grid_frequency_hz, disturbed_hz,
            "the instantaneous frequency tracks the disturbance"
        );
        assert_eq!(
            telemetry.nominal_frequency_hz, declared_hz,
            "the nominal frequency stays the declared service frequency"
        );
    }
}

/// The observation plan resolves both frequency channels and declares
/// `Unit::Hertz` for each, and the live executor reads the same values the
/// telemetry snapshot reports.
#[test]
fn observation_plan_resolves_frequency_channels_with_hertz_unit() {
    let mut dwelling = build_dwelling("frequency-observation", 50.0, 0.96);
    dwelling.step().expect("a nominal step");
    dwelling
        .set_frequency(49.2)
        .expect("an in-band disturbance");
    dwelling.step().expect("the disturbed step");

    let fields = vec![
        "grid_frequency_hz".to_string(),
        "nominal_frequency_hz".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("both frequency channels resolve");
    assert_eq!(
        plan.field_units(),
        vec![Unit::Hertz, Unit::Hertz],
        "both frequency channels carry the hertz unit"
    );

    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the frequency read succeeds");
    assert_eq!(out, vec![49.2, 50.0]);

    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&["grid_frequency_hz", "nominal_frequency_hz"])
        .expect("the snapshot frequency read succeeds");
    assert_eq!(
        snapshot, out,
        "the snapshot and live executors publish the same distinct frequency channels"
    );
}

/// A report selecting `"Grid Frequency (Hz)"` by name records the exact
/// per-step `env.grid.frequency_hz` values, including a runtime
/// disturbance, and its Arrow field declares the `"Hz"` unit.
#[test]
fn named_report_column_records_per_step_frequency_with_hertz_unit() {
    let mut dwelling = build_dwelling("frequency-report", 50.0, 0.96);

    let mut expected: Vec<f64> = Vec::new();
    for _ in 0..3 {
        dwelling.step().expect("a nominal step");
        expected.push(dwelling.latest_env().grid.frequency_hz);
    }
    dwelling
        .set_frequency(49.2)
        .expect("an in-band disturbance");
    for _ in 0..3 {
        dwelling.step().expect("the disturbed step");
        expected.push(dwelling.latest_env().grid.frequency_hz);
    }
    assert_eq!(expected, vec![50.0, 50.0, 50.0, 49.2, 49.2, 49.2]);

    let batches = dwelling.flushed_batches();
    assert!(!batches.is_empty(), "the report retains its flushed rows");
    let schema = batches[0].schema();
    let field = schema
        .field_with_name("Grid Frequency (Hz)")
        .expect("the report schema carries the named frequency column");
    assert_eq!(
        field.metadata().get("unit").map(String::as_str),
        Some("Hz"),
        "the Arrow field carries the declared hertz unit"
    );

    let recorded: Vec<f64> = batches
        .iter()
        .flat_map(|batch| {
            batch
                .column_by_name("Grid Frequency (Hz)")
                .expect("every batch carries the frequency column")
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("the frequency column is f64")
                .iter()
                .map(|value| value.expect("the column is not nullable"))
                .collect::<Vec<f64>>()
        })
        .collect();
    assert_eq!(
        recorded, expected,
        "the recorded frequency column equals the per-step environment frequency"
    );
}
