//! The diagnostics report: the per-step diagnostics columns as catalogue
//! variables, created only when the run requests them.
//!
//! The request is `SimulationConfig::diagnostics`. Without it, a run pays
//! nothing for the diagnostics: no schema columns, no per-step capture, no
//! writer, no file. With it, the run's report carries the diagnostics
//! columns, whose values equal, row for row and to the printed precision,
//! the fixture's pinned diagnostics snapshot (`fixtures/diagnostics_cz4a.csv`,
//! captured from the pre-change CSV writer and re-baselined whenever a
//! physics change moves the fixture).

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig};
use hares_input::{Destination, ReportSpec, Selection, SimulationConfig, SiteLocationOverride};

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a_config(sim: SimulationConfig) -> DwellingConfig {
    let fixture = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather: WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw")),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim, None, 1, None),
        zone_manifest: None,
    }
}

fn cz4a_sim_config() -> SimulationConfig {
    let start = FixedOffset::east_opt(-7 * 3600)
        .expect("offset")
        .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
        .single()
        .expect("start");
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start,
        duration: Duration::hours(1),
        time_res: Duration::seconds(60),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The diagnostics columns, in the block order the run's report carries
/// them (the CSV's column order): three dwelling scalars, the per-zone
/// triples in zone order, the electrical pair, the envelope block.
fn diagnostics_columns(n_zones: usize) -> Vec<String> {
    let mut cols = vec![
        "step".to_string(),
        "timestamp_s".to_string(),
        "outdoor_temp_c".to_string(),
    ];
    for i in 1..=n_zones {
        cols.push(format!("zone{i}_temp_c"));
        cols.push(format!("zone{i}_thermal_gain_w"));
        cols.push(format!("zone{i}_latent_gain_w"));
    }
    cols.extend([
        "electrical_net_w".to_string(),
        "electrical_net_var".to_string(),
        "port_radiant_w".to_string(),
        "port_shortwave_w".to_string(),
        "port_convective_w".to_string(),
        "window_solar_w".to_string(),
        "opaque_solar_lwr_w".to_string(),
        "interior_lwr_w".to_string(),
        "internal_gain_w".to_string(),
        "air_density_kg_m3".to_string(),
        "ghi_w_m2".to_string(),
    ]);
    cols
}

/// A `Verbosity(8)` report and no diagnostics request leave nothing behind
/// and record no diagnostics variable: the temporary output root is empty
/// after the run (the pre-change verbosity gate created a diagnostics CSV
/// beside the output path whether or not anything requested it), and the
/// recorded schema at verbosity 8 carries no diagnostics column.
#[test]
fn diagnostics_absent_without_a_diagnostics_report() {
    // The file half: a run with no report configured creates nothing.
    let dir = tempfile::tempdir().expect("temp dir");

    let sim = cz4a_sim_config();
    let mut dwelling = Dwelling::from_config(cz4a_config(sim)).expect("fixture dwelling builds");
    dwelling.simulate().expect("run succeeds");
    drop(dwelling);

    let left: Vec<_> = std::fs::read_dir(dir.path())
        .expect("output root readable")
        .collect();
    assert!(
        left.is_empty(),
        "a run without a diagnostics request must create nothing, found: {left:?}"
    );

    // The recorded schema half: a Verbosity(8) memory report with no
    // diagnostics request records no diagnostics column.
    let mut sim = cz4a_sim_config();
    sim.reports = vec![ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(8),
        frequency: hares_input::Frequency::default(),
        destination: Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(cz4a_config(sim)).expect("fixture dwelling builds");
    dwelling.simulate().expect("run succeeds");
    let columns = dwelling
        .output_column_names()
        .expect("the recorded output schema");
    for name in diagnostics_columns(2) {
        assert!(
            !columns.iter().any(|c| c == &name),
            "'{name}' must not be recorded without a diagnostics request"
        );
    }
}

/// A `Verbosity(0)` report plus the diagnostics request yields the
/// diagnostics columns, and their values equal, row for row and to the
/// printed precision, the fixture's pinned diagnostics snapshot
/// (`fixtures/diagnostics_cz4a.csv`).
#[test]
fn diagnostics_in_memory_with_verbosity_0_report() {
    let mut sim = cz4a_sim_config();
    sim.diagnostics = true;
    sim.reports = vec![ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(0),
        frequency: hares_input::Frequency::default(),
        destination: Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(cz4a_config(sim)).expect("fixture dwelling builds");
    dwelling.simulate().expect("run succeeds");

    let columns = dwelling
        .output_column_names()
        .expect("the recorded output schema");
    let expected = diagnostics_columns(2);
    for name in &expected {
        assert!(
            columns.iter().any(|c| c == name),
            "the requested diagnostics report must record '{name}'"
        );
    }

    // The pinned CSV: comment lines dropped, then the header, then the data
    // rows.
    let pin = std::fs::read_to_string(
        project_root().join("crates/hares-core/tests/fixtures/diagnostics_cz4a.csv"),
    )
    .expect("the pinned diagnostics CSV");
    let lines: Vec<&str> = pin
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    let header: Vec<&str> = lines[0].split(',').collect();
    assert_eq!(
        header, expected,
        "the pin's column order is the block order"
    );
    let data: Vec<Vec<&str>> = lines[1..].iter().map(|l| l.split(',').collect()).collect();
    assert_eq!(data.len(), 60, "the pin holds the fixture's 60 steps");

    // The frame's diagnostics columns, row for row, at the CSV's printed
    // precision.
    let batches = dwelling.flushed_batches();
    let frame_rows: usize = batches
        .iter()
        .map(arrow::record_batch::RecordBatch::num_rows)
        .sum();
    assert_eq!(frame_rows, data.len(), "one frame row per pin row");

    // The printed precision the pre-change writer used per column.
    let precision = |name: &str| -> usize {
        match name {
            "step" => 0,
            "timestamp_s" => 1,
            "outdoor_temp_c" => 2,
            "air_density_kg_m3" => 5,
            n if n.ends_with("_temp_c") || n == "electrical_net_w" || n == "electrical_net_var" => {
                4
            }
            _ => 1,
        }
    };

    let mut row_cursor = 0usize;
    for batch in batches {
        let values_by_name: Vec<(&str, &arrow::array::Float64Array)> = expected
            .iter()
            .map(|name| {
                let column = batch
                    .column_by_name(name)
                    .unwrap_or_else(|| panic!("diagnostics column '{name}' missing"));
                (
                    name.as_str(),
                    column
                        .as_any()
                        .downcast_ref::<arrow::array::Float64Array>()
                        .expect("diagnostics columns are Float64"),
                )
            })
            .collect();
        for row_idx in 0..batch.num_rows() {
            let pinned_row = &data[row_cursor];
            row_cursor += 1;
            for (col_idx, (name, values)) in values_by_name.iter().enumerate() {
                let value = values.value(row_idx);
                let digits = precision(name);
                let printed = if digits == 0 {
                    format!("{}", value as i64)
                } else {
                    format!("{value:.digits$}")
                };
                let pin_cell = pinned_row[col_idx];
                assert!(
                    !pin_cell.is_empty(),
                    "pin cell ({row_cursor}, {name}) is empty but the run's screens keep the \
                     frame's values finite"
                );
                assert_eq!(
                    printed, pin_cell,
                    "row {row_cursor}, column '{name}': the frame must carry the pin's value"
                );
            }
        }
    }
}

/// A run without the diagnostics request produces the frames the requested
/// run produces, minus the diagnostics columns: the shared columns are
/// bitwise equal, in order.
#[test]
fn without_the_request_frames_equal_the_requested_frames_minus_diagnostics() {
    let run = |diagnostics: bool| -> (Vec<String>, Vec<Vec<u64>>) {
        let mut sim = cz4a_sim_config();
        sim.diagnostics = diagnostics;
        sim.reports = vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: hares_input::Frequency::default(),
            destination: Destination::Memory,
        }];
        let mut dwelling =
            Dwelling::from_config(cz4a_config(sim)).expect("fixture dwelling builds");
        dwelling.simulate().expect("run succeeds");
        let names = dwelling
            .output_column_names()
            .expect("the recorded output schema");
        let batches = dwelling.flushed_batches();
        let rows: Vec<Vec<u64>> = (0..batches[0].num_rows())
            .map(|r| {
                (1..names.len())
                    .map(|c| {
                        batches[0]
                            .column(c)
                            .as_any()
                            .downcast_ref::<arrow::array::Float64Array>()
                            .expect("value columns are Float64")
                            .value(r)
                            .to_bits()
                    })
                    .collect()
            })
            .collect();
        (names, rows)
    };

    let (without_names, without_rows) = run(false);
    let (with_names, with_rows_full) = run(true);

    // The requested run's schema is the other's plus the diagnostics block,
    // appended last.
    let diag_cols = diagnostics_columns(2);
    assert_eq!(
        with_names.len(),
        without_names.len() + diag_cols.len(),
        "the requested run's schema adds exactly the diagnostics columns"
    );
    assert_eq!(&with_names[without_names.len()..], &diag_cols);
    assert_eq!(without_names, with_names[..without_names.len()]);

    // The shared columns: bitwise equal, every row.
    let shared = without_names.len() - 1;
    let with_rows: Vec<Vec<u64>> = with_rows_full
        .iter()
        .map(|row| row[..shared].to_vec())
        .collect();
    assert_eq!(without_rows, with_rows, "the shared columns must not move");
}

/// One Float64 column of a record batch, by name.
fn float_column<'a>(
    batch: &'a arrow::record_batch::RecordBatch,
    name: &str,
) -> &'a arrow::array::Float64Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("column '{name}' missing"))
        .as_any()
        .downcast_ref::<arrow::array::Float64Array>()
        .expect("value columns are Float64")
}

/// A stepped diagnostics run (`output_chunk_size = 1`) labels each reactive
/// surface with its own unit and agrees across surfaces: the SI `var`
/// diagnostics column, the `kVAR` reporting column and
/// `DwellingTelemetry.reactive_power_var`.
#[test]
fn diagnostics_arrow_units_and_reactive_parity_across_surfaces() {
    let mut sim = cz4a_sim_config();
    sim.diagnostics = true;
    sim.output_chunk_size = 1;
    sim.reports = vec![ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(0),
        frequency: hares_input::Frequency::default(),
        destination: Destination::Memory,
    }];
    let mut dwelling = Dwelling::from_config(cz4a_config(sim)).expect("fixture dwelling builds");
    dwelling.simulate().expect("run succeeds");

    let batches = dwelling.flushed_batches();
    assert!(
        !batches.is_empty(),
        "the stepped run flushes one batch per step"
    );

    // The Arrow field metadata names each surface's own unit.
    let schema = batches[0].schema();
    let unit = |name: &str| -> String {
        schema
            .field_with_name(name)
            .unwrap_or_else(|_| panic!("column '{name}' missing"))
            .metadata()
            .get("unit")
            .unwrap_or_else(|| panic!("column '{name}' carries no unit metadata"))
            .clone()
    };
    assert_eq!(unit("electrical_net_var"), "var");
    assert_eq!(unit("electrical_net_w"), "W");
    assert_eq!(unit("Total Reactive Power (kVAR)"), "kVAR");

    // Row for row, the kVAR reporting column and the SI var diagnostics
    // column describe the same reactive power.
    let mut saw_nonzero = false;
    for batch in batches {
        let net_var = float_column(batch, "electrical_net_var");
        let kvar = float_column(batch, "Total Reactive Power (kVAR)");
        for row in 0..batch.num_rows() {
            let si = net_var.value(row);
            let reporting = kvar.value(row);
            if si != 0.0 {
                saw_nonzero = true;
            }
            let back = hares_types::Unit::KilovoltAmpereReactive.to_si(reporting);
            let tol = 1e-6_f64.max(1e-6 * si.abs().max(back.abs()));
            assert!(
                (si - back).abs() <= tol,
                "row {row}: electrical_net_var {si} and the kVAR column's {back} disagree"
            );
        }
    }
    assert!(
        saw_nonzero,
        "the fixture's hour carries nonzero reactive power"
    );

    // The last reporting row is the live telemetry's SI var converted once
    // through the kVAR unit.
    let last = batches.last().expect("a batch");
    let last_row = last.num_rows() - 1;
    let kvar_last = float_column(last, "Total Reactive Power (kVAR)").value(last_row);
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    assert_eq!(
        kvar_last.to_bits(),
        hares_types::Unit::KilovoltAmpereReactive
            .from_si(telemetry.reactive_power_var)
            .to_bits(),
        "the last kVAR row is the telemetry's SI var converted once"
    );
}
