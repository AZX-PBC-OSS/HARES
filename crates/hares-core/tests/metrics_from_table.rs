// The run metrics are computed from any results table: one accumulator,
// fed per step in-run and fed from a Timestep table off the run. The
// table feed resolves its columns through the catalogue and hands the
// same aggregations the run's own feed runs, so a run's own table scores
// the run's metrics on bits.
//
use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, Float64Array, Int64Array, RecordBatch, TimestampMillisecondArray,
};
use arrow::datatypes::{DataType, Field, FieldRef, Schema, TimeUnit};
use chrono::Duration;
use hares_core::{Dwelling, DwellingConfig, RunMetrics};
use hares_input::Frequency;
use hares_output::Catalogue;
use hares_output::columns::{
    RUNTIME_HEATING_SETPOINT_COL, parse_end_use_electric_power_column_key,
};
use hares_output::metrics::{
    HvacCopGuards, MetricsError, Reliability, metrics_from_table, metrics_from_table_with_guards,
};
use hares_output::reduce::{PeriodCalendar, PeriodReducer, TimeRule};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `leap_year_february_900s` inputs: the cz4a_ashp_hpwh HPXML, schedule
/// and weather, start `2024-02-27T00:00:00-07:00`, no warm-up, at 900 s,
/// over 24 h with the metrics request on.
fn sim_toml(reports: &str) -> String {
    format!(
        r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 86400
time_res = 900
metrics = true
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

fn parquet_report(name: &str, verbosity: u8, path: &Path) -> String {
    format!(
        "\n[[reports]]\nname = \"{name}\"\nselection = {{ verbosity = {verbosity} }}\n\
         destination = {{ parquet = {{ path = \"{}\", overwrite = true }} }}\n",
        path.display()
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

/// Runs the leap-year fixture and returns the run's result, its catalogue
/// and the first report's retained batches.
fn run_with_memory_report(
    verbosity: u8,
) -> (Arc<hares_core::RunResult>, Arc<Catalogue>, Vec<RecordBatch>) {
    run_with_memory_report_deadband(verbosity, None)
}

/// The same run with the config's `setpoint_deadband_c` set when given.
fn run_with_memory_report_deadband(
    verbosity: u8,
    deadband: Option<f64>,
) -> (Arc<hares_core::RunResult>, Arc<Catalogue>, Vec<RecordBatch>) {
    let deadband_line = deadband
        .map(|deadband| format!("setpoint_deadband_c = {deadband}\n"))
        .unwrap_or_default();
    let toml = sim_toml(&format!(
        "{deadband_line}{}",
        memory_report("frame", verbosity)
    ));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let catalogue = dwelling.catalogue();
    let result = dwelling.simulate().expect("run completes");
    let batches = result.reports[0].batches().to_vec();
    assert!(!batches.is_empty(), "the memory report retains batches");
    (result, catalogue, batches)
}

/// The same run with the config's seasonal COP guard thresholds set.
fn run_with_memory_report_guards(
    verbosity: u8,
    min_runtime_fraction: f64,
    min_delivered_j: f64,
) -> (Arc<hares_core::RunResult>, Arc<Catalogue>, Vec<RecordBatch>) {
    let guard_lines = format!(
        "metrics_min_hvac_runtime_fraction = {min_runtime_fraction}\n\
         metrics_min_hvac_delivered_j = {min_delivered_j}\n"
    );
    let toml = sim_toml(&format!(
        "{guard_lines}{}",
        memory_report("frame", verbosity)
    ));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let catalogue = dwelling.catalogue();
    let result = dwelling.simulate().expect("run completes");
    let batches = result.reports[0].batches().to_vec();
    assert!(!batches.is_empty(), "the memory report retains batches");
    (result, catalogue, batches)
}

/// Bitwise comparison of two run metrics: every f64 field compared on
/// bits, so a sign-of-zero or payload difference cannot pass.
fn assert_run_metrics_bitwise_equal(a: &RunMetrics, b: &RunMetrics, context: &str) {
    fn bits(v: f64) -> u64 {
        v.to_bits()
    }
    fn opt(v: Option<f64>) -> Option<u64> {
        v.map(bits)
    }
    fn map(m: &BTreeMap<String, f64>) -> BTreeMap<String, u64> {
        m.iter().map(|(k, v)| (k.clone(), bits(*v))).collect()
    }
    fn zone_envelope_bits(loads: &hares_output::metrics::ZoneEnvelopeLoadsKwh) -> [u64; 12] {
        [
            bits(loads.window_solar_kwh),
            bits(loads.window_conduction_kwh),
            bits(loads.opaque_conduction_kwh),
            bits(loads.interior_lwr_kwh),
            bits(loads.infiltration_kwh),
            bits(loads.ventilation_kwh),
            bits(loads.hvac_heating_kwh),
            bits(loads.hvac_cooling_kwh),
            bits(loads.internal_gains_kwh),
            bits(loads.internal_mass_kwh),
            bits(loads.interzone_partition_kwh),
            bits(loads.interzone_sensible_kwh),
        ]
    }
    fn envelope_bits(loads: &hares_output::metrics::EnvelopeComponentLoadsKwh) -> [u64; 11] {
        [
            bits(loads.window_solar_kwh),
            bits(loads.window_conduction_kwh),
            bits(loads.opaque_conduction_kwh),
            bits(loads.internal_mass_kwh),
            bits(loads.interior_lwr_kwh),
            bits(loads.infiltration_kwh),
            bits(loads.ventilation_kwh),
            bits(loads.hvac_heating_kwh),
            bits(loads.hvac_cooling_kwh),
            bits(loads.internal_gains_kwh),
            bits(loads.duct_loss_kwh),
        ]
    }
    let (x, y) = (&a.total_energy_kwh, &b.total_energy_kwh);
    assert_eq!(
        bits(x.net_energy_kwh),
        bits(y.net_energy_kwh),
        "{context}: net_energy_kwh"
    );
    assert_eq!(
        bits(x.gross_consumption_kwh),
        bits(y.gross_consumption_kwh),
        "{context}: gross_consumption_kwh"
    );
    assert_eq!(
        bits(x.gross_pv_generation_kwh),
        bits(y.gross_pv_generation_kwh),
        "{context}: gross_pv_generation_kwh"
    );
    assert_eq!(
        map(&x.per_end_use),
        map(&y.per_end_use),
        "{context}: energy per end use"
    );
    assert_eq!(
        bits(x.duration_hours),
        bits(y.duration_hours),
        "{context}: energy duration"
    );

    let (x, y) = (&a.peak_power_kw, &b.peak_power_kw);
    assert_eq!(
        map(&x.per_end_use),
        map(&y.per_end_use),
        "{context}: peak per end use"
    );
    assert_eq!(
        bits(x.rolling.peak_15min_kw),
        bits(y.rolling.peak_15min_kw),
        "{context}: peak 15min"
    );
    assert_eq!(
        bits(x.rolling.peak_30min_kw),
        bits(y.rolling.peak_30min_kw),
        "{context}: peak 30min"
    );
    assert_eq!(
        bits(x.rolling.peak_60min_kw),
        bits(y.rolling.peak_60min_kw),
        "{context}: peak 60min"
    );

    assert_eq!(
        opt(a.comfort_hours),
        opt(b.comfort_hours),
        "{context}: comfort_hours"
    );
    assert_eq!(
        opt(a.unmet_load_hours),
        opt(b.unmet_load_hours),
        "{context}: unmet_load_hours"
    );
    assert_eq!(
        opt(a.renewable_energy_fraction),
        opt(b.renewable_energy_fraction),
        "{context}: renewable_energy_fraction"
    );
    assert_eq!(
        bits(a.grid_interaction_metrics.peak_import_kw),
        bits(b.grid_interaction_metrics.peak_import_kw),
        "{context}: peak_import_kw"
    );
    assert_eq!(
        bits(a.grid_interaction_metrics.peak_export_kw),
        bits(b.grid_interaction_metrics.peak_export_kw),
        "{context}: peak_export_kw"
    );

    match (&a.envelope_loads_kwh, &b.envelope_loads_kwh) {
        (None, None) => {}
        (Some(x), Some(y)) => {
            assert_eq!(
                envelope_bits(x),
                envelope_bits(y),
                "{context}: envelope loads"
            );
        }
        _ => panic!("{context}: envelope loads present on one side only"),
    }

    let (x, y) = (&a.efficiency, &b.efficiency);
    assert_eq!(
        opt(x.hvac_heating_cop),
        opt(y.hvac_heating_cop),
        "{context}: hvac_heating_cop"
    );
    assert_eq!(
        opt(x.hvac_cooling_cop),
        opt(y.hvac_cooling_cop),
        "{context}: hvac_cooling_cop"
    );
    assert_eq!(
        opt(x.hvac_cooling_seasonal_eer),
        opt(y.hvac_cooling_seasonal_eer),
        "{context}: hvac_cooling_seasonal_eer"
    );
    assert_eq!(
        opt(x.hvac_heating_runtime_fraction),
        opt(y.hvac_heating_runtime_fraction),
        "{context}: hvac_heating_runtime_fraction"
    );
    assert_eq!(
        opt(x.hvac_cooling_runtime_fraction),
        opt(y.hvac_cooling_runtime_fraction),
        "{context}: hvac_cooling_runtime_fraction"
    );
    assert_eq!(
        opt(x.water_heater_cop),
        opt(y.water_heater_cop),
        "{context}: water_heater_cop"
    );
    assert_eq!(
        opt(x.battery_round_trip_efficiency),
        opt(y.battery_round_trip_efficiency),
        "{context}: battery_round_trip_efficiency"
    );

    assert_eq!(
        opt(a.rows_with_partial_setpoint_data_fraction),
        opt(b.rows_with_partial_setpoint_data_fraction),
        "{context}: rows_with_partial_setpoint_data_fraction"
    );
    assert_eq!(
        bits(a.simulation_duration_hours),
        bits(b.simulation_duration_hours),
        "{context}: simulation_duration_hours"
    );
    assert_eq!(a.coverage, b.coverage, "{context}: coverage");
    assert_eq!(
        a.nan_step_count, b.nan_step_count,
        "{context}: nan_step_count"
    );
    assert_eq!(
        a.metrics_reliability, b.metrics_reliability,
        "{context}: metrics_reliability"
    );

    match (&a.gas_energy, &b.gas_energy) {
        (None, None) => {}
        (Some(x), Some(y)) => {
            assert_eq!(
                bits(x.total_therms),
                bits(y.total_therms),
                "{context}: total_therms"
            );
            assert_eq!(
                bits(x.total_kwh_equivalent),
                bits(y.total_kwh_equivalent),
                "{context}: total_kwh_equivalent"
            );
        }
        _ => panic!("{context}: gas energy present on one side only"),
    }

    assert_eq!(
        a.zone_metrics.len(),
        b.zone_metrics.len(),
        "{context}: per-zone metric count"
    );
    for (zone_key, x) in &a.zone_metrics {
        let y = b
            .zone_metrics
            .get(zone_key)
            .unwrap_or_else(|| panic!("{context}: missing metrics for zone '{zone_key}'"));
        assert_eq!(x.zone_key, y.zone_key, "{context}: zone key");
        assert_eq!(x.display_name, y.display_name, "{context}: zone label");
        assert_eq!(
            bits(x.floor_area_m2),
            bits(y.floor_area_m2),
            "{context}: zone floor area"
        );
        assert_eq!(
            x.is_conditioned, y.is_conditioned,
            "{context}: zone conditioning"
        );
        assert_eq!(
            x.served_by_hvac, y.served_by_hvac,
            "{context}: zone HVAC service"
        );
        for (left, right) in [
            (x.mean_temp_c, y.mean_temp_c),
            (x.min_temp_c, y.min_temp_c),
            (x.max_temp_c, y.max_temp_c),
        ] {
            assert_eq!(opt(left), opt(right), "{context}: zone temperature");
        }
        for (left, right) in [
            (x.comfort_hours, y.comfort_hours),
            (x.unmet_load_hours, y.unmet_load_hours),
            (x.unmet_heating_hours, y.unmet_heating_hours),
            (x.unmet_cooling_hours, y.unmet_cooling_hours),
        ] {
            assert_eq!(opt(left), opt(right), "{context}: zone hours");
        }
        match (&x.envelope_loads_kwh, &y.envelope_loads_kwh) {
            (None, None) => {}
            (Some(left), Some(right)) => assert_eq!(
                zone_envelope_bits(left),
                zone_envelope_bits(right),
                "{context}: zone envelope loads"
            ),
            _ => panic!("{context}: zone envelope loads present on one side only"),
        }
    }
    assert_eq!(
        opt(a.worst_zone_unmet_load_hours),
        opt(b.worst_zone_unmet_load_hours),
        "{context}: worst zone unmet hours"
    );
}

/// Reads a published parquet report back into its batches.
fn read_parquet(path: &Path) -> Vec<RecordBatch> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let file = std::fs::File::open(path).expect("the published parquet opens");
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .expect("the parquet reader builds")
        .build()
        .expect("the parquet reader reads");
    reader
        .collect::<Result<Vec<_>, _>>()
        .expect("the parquet batches read")
}

/// The table's batches rebuilt with one value column's type replaced: the
/// rest of the table is untouched.
fn with_column_type(
    batches: &[RecordBatch],
    column: &str,
    replacement: DataType,
) -> Vec<RecordBatch> {
    batches
        .iter()
        .map(|batch| {
            let schema = batch.schema();
            let index = schema
                .fields()
                .iter()
                .position(|field| field.name() == column)
                .unwrap_or_else(|| panic!("{column} is in the table"));
            let values = batch
                .column(index)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("the replaced column is a float column");
            let mut fields: Vec<FieldRef> = schema.fields().to_vec();
            fields[index] = Arc::new(Field::new(column, replacement.clone(), false));
            let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
            columns[index] = match replacement {
                DataType::Int64 => Arc::new(
                    values
                        .iter()
                        .map(|value| value.map(|value| value as i64).unwrap_or(0))
                        .collect::<Int64Array>(),
                ),
                _ => panic!("the test replaces columns with Int64 only"),
            };
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("rebuilt batch")
        })
        .collect()
}

/// The table's batches rebuilt with a `Step Count` column appended: the
/// shape a reduced table's period rows carry.
fn with_step_count_column(batches: &[RecordBatch]) -> Vec<RecordBatch> {
    batches
        .iter()
        .map(|batch| {
            let mut fields: Vec<FieldRef> = batch.schema().fields().to_vec();
            fields.push(Arc::new(Field::new("Step Count", DataType::Int64, false)));
            let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
            columns.push(Arc::new(Int64Array::from(vec![1_i64; batch.num_rows()])));
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("rebuilt batch")
        })
        .collect()
}

/// The run's table reduced to hour periods through the reporting
/// frequency's reducer: what an `Hourly` report's table carries, the
/// period rows one hour apart.
fn hourly_table(batches: &[RecordBatch], catalogue: &Catalogue) -> Vec<RecordBatch> {
    let schema = batches[0].schema();
    let names: Vec<String> = schema
        .fields()
        .iter()
        .skip(1)
        .map(|field| field.name().clone())
        .collect();
    let rules: Vec<TimeRule> = names
        .iter()
        .map(|name| {
            let def = catalogue
                .resolve(name)
                .unwrap_or_else(|| panic!("{name} is a catalogue variable"));
            TimeRule::from_variable(def)
        })
        .collect();
    let mut reducer = PeriodReducer::new(Frequency::Hourly, PeriodCalendar::default(), rules)
        .expect("reducer builds");
    let mut rows: Vec<(i64, Vec<f64>)> = Vec::new();
    let mut emit = |row: hares_output::reduce::PeriodRow<'_>| {
        rows.push((row.start_local_ms, row.values.to_vec()));
    };
    for batch in batches {
        reducer
            .push_batch(batch, &mut emit)
            .expect("the run's rows feed the reducer");
    }
    reducer.finish(&mut emit);

    let mut fields: Vec<FieldRef> = vec![Arc::new(Field::new(
        "Time",
        DataType::Timestamp(TimeUnit::Millisecond, None),
        false,
    ))];
    for name in &names {
        fields.push(Arc::new(Field::new(name, DataType::Float64, true)));
    }
    let mut times = Vec::with_capacity(rows.len());
    let mut columns: Vec<Vec<f64>> = vec![Vec::with_capacity(rows.len()); names.len()];
    for (start_ms, values) in &rows {
        times.push(*start_ms);
        for (column, value) in columns.iter_mut().zip(values.iter()) {
            column.push(*value);
        }
    }
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(TimestampMillisecondArray::from(times))];
    for column in &columns {
        arrays.push(Arc::new(Float64Array::from(column.clone())));
    }
    vec![RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("hourly batch")]
}

/// `metrics_from_table_matches_in_run_metrics`: the run's `Verbosity(8)`
/// memory table scored by the table feed equals the run's own metrics on
/// bits.
#[test]
fn metrics_from_table_matches_in_run_metrics() {
    let (result, catalogue, batches) = run_with_memory_report(8);
    let in_run = result.metrics.as_ref().expect("the run requested metrics");
    assert!(in_run.comfort_hours.is_some());
    assert!(in_run.unmet_load_hours.is_some());
    let has_null_runtime_setpoint = batches.iter().any(|batch| {
        let index = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == RUNTIME_HEATING_SETPOINT_COL)
            .expect("the verbosity-8 table carries the runtime heating chain");
        let values = batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("the runtime heating chain is f64");
        (0..batch.num_rows()).any(|row| values.is_null(row))
    });
    assert!(
        has_null_runtime_setpoint,
        "the parity fixture must exercise null runtime setpoints"
    );

    let from_table = metrics_from_table(&batches, &catalogue, Duration::seconds(900), None)
        .expect("the run's own table scores");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table),
        in_run,
        "the table feed scores the run's own metrics",
    );
}

/// A multi-zone run's own table carries the same roster-frozen zone metadata
/// and per-zone inputs as the live accumulator, so both feeds finalize the
/// same per-zone and area-weighted metrics.
#[test]
fn metrics_from_multi_zone_table_matches_in_run_metrics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multi_zone_table.toml");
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
duration = 7200
output_chunk_size = 64
master_seed = 11
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 8 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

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
    .expect("write multi-zone TOML");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("multi-zone dwelling builds");
    let catalogue = dwelling.catalogue();
    let result = dwelling.simulate().expect("multi-zone run completes");
    let in_run = result.metrics.as_ref().expect("the run requested metrics");
    assert_eq!(in_run.zone_metrics.len(), 3);
    let batches = result.reports[0].batches().to_vec();

    let from_table = metrics_from_table(&batches, &catalogue, Duration::seconds(3600), None)
        .expect("the multi-zone run's own table scores");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table.clone()),
        in_run,
        "the table feed scores the multi-zone run's own metrics",
    );

    let batch = &batches[0];
    let batch_schema = batch.schema();
    let keep: Vec<usize> = (0..batch.num_columns())
        .filter(|&index| {
            let name = batch_schema.field(index).name();
            !(name.starts_with("Scheduled Cooling Setpoint - ")
                || name.starts_with("Runtime Cooling Setpoint - "))
        })
        .collect();
    let heating_only = RecordBatch::try_new(
        Arc::new(Schema::new(
            keep.iter()
                .map(|&index| batch_schema.field(index).clone())
                .collect::<Vec<_>>(),
        )),
        keep.iter()
            .map(|&index| batch.column(index).clone())
            .collect::<Vec<ArrayRef>>(),
    )
    .expect("the heating-only projection builds");
    let err = metrics_from_table(&[heating_only], &catalogue, Duration::seconds(3600), None)
        .expect_err("a dual-axis zone cannot silently lose its cooling telemetry");
    assert!(
        matches!(err, MetricsError::MissingRequiredColumn(_))
            && err.to_string().contains("verbosity 7"),
        "the missing cooling axis is a typed refusal with the verbosity hint: {err}"
    );

    let keep_temperatures: Vec<usize> = (0..batch.num_columns())
        .filter(|&index| {
            !batch_schema
                .field(index)
                .name()
                .starts_with("Temperature - ")
        })
        .collect();
    let without_temperatures = RecordBatch::try_new(
        Arc::new(Schema::new(
            keep_temperatures
                .iter()
                .map(|&index| batch_schema.field(index).clone())
                .collect::<Vec<_>>(),
        )),
        keep_temperatures
            .iter()
            .map(|&index| batch.column(index).clone())
            .collect::<Vec<ArrayRef>>(),
    )
    .expect("the temperature-stripped projection builds");
    let err = metrics_from_table(
        &[without_temperatures],
        &catalogue,
        Duration::seconds(3600),
        None,
    )
    .expect_err("every modelled zone's temperature column is required");
    assert!(
        matches!(err, MetricsError::MissingRequiredColumn(_))
            && err.to_string().contains("verbosity 2"),
        "the missing zone temperature is a typed refusal with the verbosity hint: {err}"
    );

    let variable_json = serde_json::to_string(catalogue.variables())
        .expect("the multi-zone catalogue's variables serialize");
    let defs: Vec<hares_output::VariableDef> =
        serde_json::from_str(&variable_json).expect("the variable JSON parses");
    let without_zone_metadata = hares_output::Catalogue::from_defs(defs)
        .expect("the public variable-only JSON round trip rebuilds the catalogue");
    let err = metrics_from_table(
        &batches,
        &without_zone_metadata,
        Duration::seconds(3600),
        None,
    )
    .expect_err("multi-zone tables cannot silently fall back to the legacy summary");
    assert!(
        matches!(err, MetricsError::MissingRequiredColumn(_)),
        "missing zone metadata is a typed refusal: {err}"
    );

    // A non-finite secondary-zone setpoint cell marks its row partial once.
    let study_heat_index = batch_schema
        .fields()
        .iter()
        .position(|field| field.name() == "Runtime Heating Setpoint - Study (C)")
        .expect("the verbosity-8 table carries the study setpoint column");
    let study_heat = batch
        .column(study_heat_index)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("study setpoint is Float64");
    let mut partial_values: Vec<f64> = (0..study_heat.len())
        .map(|row| study_heat.value(row))
        .collect();
    partial_values[0] = f64::NAN;
    let partial_columns: Vec<ArrayRef> = batch
        .columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            if index == study_heat_index {
                Arc::new(Float64Array::from(partial_values.clone())) as ArrayRef
            } else {
                column.clone()
            }
        })
        .collect();
    let partial_batch = RecordBatch::try_new(batch_schema.clone(), partial_columns)
        .expect("the partial-setpoint batch builds");
    let partial_metrics =
        metrics_from_table(&[partial_batch], &catalogue, Duration::seconds(3600), None)
            .expect("one non-finite secondary-zone setpoint still scores the other axes");
    assert_eq!(
        partial_metrics.rows_with_partial_setpoint_data_fraction,
        Some(0.5)
    );

    // Synthetic non-null legacy setpoint/unmet columns, including a legacy
    // NaN cell, must not affect the scored per-zone metrics or the partial
    // row count: the multi-zone plan ignores the legacy building-level chain.
    let rows = batch.num_rows();
    let legacy_names = [
        "Scheduled Heating Setpoint (C)",
        "Scheduled Cooling Setpoint (C)",
        "Runtime Heating Setpoint (C)",
        "Runtime Cooling Setpoint (C)",
        "Unmet HVAC Load (C)",
    ];
    let legacy_columns: Vec<ArrayRef> = batch
        .columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let name = batch_schema.field(index).name();
            if legacy_names.contains(&name.as_str()) {
                let mut values = vec![999.0; rows];
                if name == "Runtime Heating Setpoint (C)" && rows > 0 {
                    values[0] = f64::NAN;
                }
                Arc::new(Float64Array::from(values)) as ArrayRef
            } else {
                column.clone()
            }
        })
        .collect();
    let legacy_batch = RecordBatch::try_new(batch_schema.clone(), legacy_columns)
        .expect("the legacy-overridden batch builds");
    let legacy_metrics =
        metrics_from_table(&[legacy_batch], &catalogue, Duration::seconds(3600), None)
            .expect("synthetic legacy columns are ignored on a multi-zone table");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(legacy_metrics),
        &RunMetrics::from(from_table),
        "synthetic legacy setpoint/unmet values including NaN must not move the scored per-zone metrics",
    );
}

/// `metrics_from_parquet_file_matches_in_run_metrics`: the same through a
/// parquet report read back from its published file.
#[test]
fn metrics_from_parquet_file_matches_in_run_metrics() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let toml = sim_toml(&parquet_report("frame", 8, &tmp.path().join("out.parquet")));
    let mut dwelling = Dwelling::from_config(dwelling_config(&toml)).expect("dwelling builds");
    let catalogue = dwelling.catalogue();
    let result = dwelling.simulate().expect("run completes");
    let in_run = result.metrics.as_ref().expect("the run requested metrics");

    let batches = read_parquet(&tmp.path().join("out.parquet"));
    assert!(!batches.is_empty(), "the published report holds batches");
    let from_table = metrics_from_table(&batches, &catalogue, Duration::seconds(900), None)
        .expect("the published table scores");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table),
        in_run,
        "the parquet feed scores the run's own metrics",
    );
}

/// `metrics_from_table_matches_in_run_metrics_with_deadband`: the
/// differential with the config's `setpoint_deadband_c` set: the run's
/// own feed and the table feed both carry the constant, and the scores
/// still agree on bits. The run's surface carries the emitted setpoint
/// chain, so the pin also covers the deadband's effect on the comfort and
/// unmet-hour metrics: a table feed without the config's value would fail
/// here.
#[test]
fn metrics_from_table_matches_in_run_metrics_with_deadband() {
    let (result, catalogue, batches) = run_with_memory_report_deadband(8, Some(1.5));
    let in_run = result.metrics.as_ref().expect("the run requested metrics");

    let from_table = metrics_from_table(&batches, &catalogue, Duration::seconds(900), Some(1.5))
        .expect("the run's own table scores");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table),
        in_run,
        "the table feed scores the run's deadband metrics",
    );
}

/// `metrics_from_table_rejects_type_mismatch`: a column whose Arrow type
/// contradicts the catalogue is an error naming it.
#[test]
fn metrics_from_table_rejects_type_mismatch() {
    let (_result, catalogue, batches) = run_with_memory_report(8);
    let mismatched = with_column_type(&batches, "Total Electric Power (kW)", DataType::Int64);

    let err = metrics_from_table(&mismatched, &catalogue, Duration::seconds(900), None)
        .expect_err("a contradicting type is an error");
    let message = err.to_string();
    assert!(
        message.contains("Total Electric Power (kW)"),
        "the error names the column: {message}"
    );
    assert!(
        message.contains("Int64"),
        "the error names the found type: {message}"
    );
    assert!(
        message.contains("catalogue"),
        "the error names the catalogue: {message}"
    );
}

/// The table's batches rebuilt with one `Time` slot nulled: the rest of
/// the table is untouched, the `Time` field made nullable for the rebuild.
fn with_null_time(batches: &[RecordBatch], row: usize) -> Vec<RecordBatch> {
    let mut rows_before = 0usize;
    batches
        .iter()
        .map(|batch| {
            let schema = batch.schema();
            let index = schema
                .fields()
                .iter()
                .position(|field| field.name() == "Time")
                .expect("Time is in the table");
            let times = batch
                .column(index)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .expect("the Time column is a timestamp column");
            let mut fields: Vec<FieldRef> = schema.fields().to_vec();
            fields[index] = Arc::new(Field::new(
                "Time",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ));
            let null_slot = row
                .checked_sub(rows_before)
                .filter(|offset| *offset < batch.num_rows());
            let values: Vec<Option<i64>> = (0..batch.num_rows())
                .map(|r| {
                    if Some(r) == null_slot {
                        None
                    } else {
                        Some(times.value(r))
                    }
                })
                .collect();
            let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
            columns[index] = Arc::new(TimestampMillisecondArray::from(values));
            rows_before += batch.num_rows();
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("rebuilt batch")
        })
        .collect()
}

/// `metrics_from_table_rejects_non_timestep_table`: the same run's table
/// reduced to hour periods, passed with the 900 s step resolution, fails
/// naming the first offending pair of `Time` values; a table carrying a
/// `Step Count` column fails naming that column.
#[test]
fn metrics_from_table_rejects_non_timestep_table() {
    let (_result, catalogue, batches) = run_with_memory_report(2);

    let hourly = hourly_table(&batches, &catalogue);
    let err = metrics_from_table(&hourly, &catalogue, Duration::seconds(900), None)
        .expect_err("an hourly table is not a timestep table at 900 s");
    let message = err.to_string();
    assert!(
        message.contains("2024-02-27 00:00:00") && message.contains("2024-02-27 01:00:00"),
        "the error names the first offending pair of Time values: {message}"
    );

    let stepped = with_step_count_column(&batches);
    let err = metrics_from_table(&stepped, &catalogue, Duration::seconds(900), None)
        .expect_err("a step-count table is not a timestep table");
    let message = err.to_string();
    assert!(
        message.contains("Step Count"),
        "the error names the Step Count column: {message}"
    );
}

/// `metrics_from_table_names_a_null_time`: a null `Time` slot is an
/// error naming the null, not the raw 0-ms slot the value buffer reads.
#[test]
fn metrics_from_table_names_a_null_time() {
    let (_result, catalogue, batches) = run_with_memory_report(2);
    let nulled = with_null_time(&batches, 3);

    let err = metrics_from_table(&nulled, &catalogue, Duration::seconds(900), None)
        .expect_err("a null Time value is an error");
    let message = err.to_string();
    assert!(
        message.contains("a null Time value at row 3"),
        "the error names the null: {message}"
    );
    assert!(
        !message.contains("1970"),
        "the error does not name the raw 0-ms slot: {message}"
    );
}

/// The first batch untouched, the second rebuilt without its last value
/// column: a batch whose schema differs from the first batch's.
fn with_second_batch_missing_last_column(batches: &[RecordBatch]) -> Vec<RecordBatch> {
    batches
        .iter()
        .enumerate()
        .map(|(index, batch)| {
            if index != 1 {
                return batch.clone();
            }
            let schema = batch.schema();
            let last = schema.fields().len() - 1;
            let dropped = schema.field(last).name().clone();
            let fields: Vec<FieldRef> = schema
                .fields()
                .iter()
                .enumerate()
                .filter(|&(position, _)| position != last)
                .map(|(_, field)| field.clone())
                .collect();
            let columns: Vec<ArrayRef> = batch
                .columns()
                .iter()
                .enumerate()
                .filter(|&(position, _)| position != last)
                .map(|(_, column)| column.clone())
                .collect();
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
                .unwrap_or_else(|_| panic!("batch without {dropped} rebuilds"))
        })
        .collect()
}

/// `metrics_from_table_rejects_inconsistent_batches`: a batch whose
/// schema differs from the first batch's is an error naming the batch
/// and the first differing column, before any row is read.
#[test]
fn metrics_from_table_rejects_inconsistent_batches() {
    let (_result, catalogue, batches) = run_with_memory_report(2);
    let dropped = batches[1]
        .schema()
        .field(batches[1].schema().fields().len() - 1)
        .name()
        .clone();
    let divergent = with_second_batch_missing_last_column(&batches);

    let err = metrics_from_table(&divergent, &catalogue, Duration::seconds(900), None)
        .expect_err("a batch off the first batch's schema is an error");
    let message = err.to_string();
    assert!(
        message.contains("batch 1"),
        "the error names the offending batch: {message}"
    );
    assert!(
        message.contains(&dropped),
        "the error names the first differing column: {message}"
    );
}

/// `metrics_from_table_with_guards_matches_in_run_custom_guard_metrics`:
/// the run's own feed and the table feed both carry the same custom guard
/// thresholds, so the seasonal efficiency scores agree on bits even when
/// the thresholds suppress the default COP.
#[test]
fn metrics_from_table_with_guards_matches_in_run_custom_guard_metrics() {
    let guards = HvacCopGuards {
        min_runtime_fraction: 1.0,
        min_delivered_j: 0.0,
    };
    let (result, catalogue, batches) = run_with_memory_report_guards(8, 1.0, 0.0);
    let in_run = result.metrics.as_ref().expect("the run requested metrics");

    let from_table =
        metrics_from_table_with_guards(&batches, &catalogue, Duration::seconds(900), None, guards)
            .expect("the run's own table scores");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table),
        in_run,
        "the table feed carries the run's custom guards",
    );

    // The guard is discriminating: the default thresholds report a heating
    // COP the runtime-fraction guard suppresses.
    let default = metrics_from_table(&batches, &catalogue, Duration::seconds(900), None)
        .expect("the default table scores");
    assert!(
        default.efficiency.hvac_heating_cop.is_some(),
        "the fixture's default heating season clears the default guards"
    );
    assert_eq!(
        in_run.efficiency.hvac_heating_cop, None,
        "a runtime fraction below 1.0 suppresses the heating COP"
    );
}

/// `metrics_from_table_with_guards_rejects_invalid_guards`: a guard
/// threshold outside its bound is a typed refusal before any batch is
/// scanned, including when the table itself is otherwise invalid.
#[test]
fn metrics_from_table_with_guards_rejects_invalid_guards() {
    let (_result, catalogue, batches) = run_with_memory_report(2);
    for guards in [
        HvacCopGuards {
            min_runtime_fraction: 1.5,
            min_delivered_j: 0.0,
        },
        HvacCopGuards {
            min_runtime_fraction: -0.1,
            min_delivered_j: 0.0,
        },
        HvacCopGuards {
            min_runtime_fraction: f64::NAN,
            min_delivered_j: 0.0,
        },
        HvacCopGuards {
            min_runtime_fraction: f64::INFINITY,
            min_delivered_j: 0.0,
        },
        HvacCopGuards {
            min_runtime_fraction: f64::NEG_INFINITY,
            min_delivered_j: 0.0,
        },
        HvacCopGuards {
            min_runtime_fraction: 0.0,
            min_delivered_j: -1.0,
        },
        HvacCopGuards {
            min_runtime_fraction: 0.0,
            min_delivered_j: f64::NAN,
        },
        HvacCopGuards {
            min_runtime_fraction: 0.0,
            min_delivered_j: f64::INFINITY,
        },
        HvacCopGuards {
            min_runtime_fraction: 0.0,
            min_delivered_j: f64::NEG_INFINITY,
        },
    ] {
        let err = metrics_from_table_with_guards(
            &batches,
            &catalogue,
            Duration::seconds(900),
            None,
            guards,
        )
        .expect_err("an invalid guard is a typed refusal");
        assert!(
            matches!(err, MetricsError::InvalidCopGuards(_)),
            "got {err:?}"
        );
    }

    // The guard validates before the table is scanned: an empty table still
    // reports the guard error rather than the empty-table error.
    let err = metrics_from_table_with_guards(
        &[],
        &catalogue,
        Duration::seconds(900),
        None,
        HvacCopGuards {
            min_runtime_fraction: 2.0,
            min_delivered_j: 0.0,
        },
    )
    .expect_err("the guard error precedes the empty-table error");
    assert!(
        matches!(err, MetricsError::InvalidCopGuards(_)),
        "got {err:?}"
    );
}

/// An empty table is an error: no batches, and a schema-only batch, both
/// name the empty table.
#[test]
fn metrics_from_table_rejects_an_empty_table() {
    let (_result, catalogue, batches) = run_with_memory_report(2);

    let err = metrics_from_table(&[], &catalogue, Duration::seconds(900), None)
        .expect_err("no batches is an empty table");
    assert!(
        !err.to_string().is_empty(),
        "the error names the empty table: {err}"
    );

    let schema = batches[0].schema();
    let empty_columns: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|field| match field.data_type() {
            DataType::Timestamp(TimeUnit::Millisecond, None) => {
                let array: TimestampMillisecondArray = Vec::<i64>::new().into();
                Arc::new(array) as ArrayRef
            }
            _ => {
                let array: Float64Array = Vec::<f64>::new().into();
                Arc::new(array) as ArrayRef
            }
        })
        .collect();
    let schema_only =
        RecordBatch::try_new(schema, empty_columns).expect("a schema-only batch builds");
    let err = metrics_from_table(&[schema_only], &catalogue, Duration::seconds(900), None)
        .expect_err("zero rows is an empty table");
    assert!(
        !err.to_string().is_empty(),
        "the error names the empty table: {err}"
    );
}

/// Rebuilds the table's batches with one `Float64` cell replaced by `None`
/// (Arrow null) or a given `Some(value)` (such as `f64::NAN`), marking that
/// field nullable when needed.
fn with_float_cell(
    batches: &[RecordBatch],
    column: &str,
    row: usize,
    replacement: Option<f64>,
) -> Vec<RecordBatch> {
    let mut rows_before = 0usize;
    batches
        .iter()
        .map(|batch| {
            let schema = batch.schema();
            let index = schema
                .fields()
                .iter()
                .position(|field| field.name() == column)
                .unwrap_or_else(|| panic!("{column} is in the table"));
            let array = batch
                .column(index)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("the replaced column is Float64");
            let mut fields: Vec<FieldRef> = schema.fields().to_vec();
            fields[index] = Arc::new(Field::new(column, DataType::Float64, true));
            let target = row
                .checked_sub(rows_before)
                .filter(|offset| *offset < batch.num_rows());
            let values: Vec<Option<f64>> = (0..batch.num_rows())
                .map(|r| {
                    if Some(r) == target {
                        replacement
                    } else if array.is_null(r) {
                        None
                    } else {
                        Some(array.value(r))
                    }
                })
                .collect();
            let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
            columns[index] = Arc::new(Float64Array::from(values));
            rows_before += batch.num_rows();
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("rebuilt batch")
        })
        .collect()
}

/// Null total-power and end-use power cells skip that timestep's energy and
/// degrade `metrics_reliability` through `metrics_from_table`, matching the
/// written-NaN control rather than presenting `Reliable` on under-reported
/// energy totals.
#[test]
fn metrics_from_table_degrades_reliability_on_null_and_nan_power_cells() {
    let (_result, catalogue, batches) = run_with_memory_report(2);
    let baseline = metrics_from_table(&batches, &catalogue, Duration::seconds(900), None)
        .expect("baseline table scores cleanly");
    assert_eq!(baseline.metrics_reliability, Reliability::Reliable);
    assert_eq!(baseline.nan_step_count, 0);

    let total_col = "Total Electric Power (kW)";
    let end_use_col = batches[0]
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().as_str())
        .find(|name| name.ends_with(" End Use Electric Power (kW)"))
        .expect("verbosity 2 table carries an end-use electric power column")
        .to_string();

    // Null total-power cell: skips that row's energy and degrades reliability.
    let null_total_batches = with_float_cell(&batches, total_col, 0, None);
    let null_total = metrics_from_table(
        &null_total_batches,
        &catalogue,
        Duration::seconds(900),
        None,
    )
    .expect("null total-power cell degrades instead of failing");
    assert_eq!(null_total.metrics_reliability, Reliability::Degraded);
    assert_eq!(null_total.nan_step_count, 1);
    assert_eq!(
        null_total.simulation_duration_hours.to_bits(),
        baseline.simulation_duration_hours.to_bits(),
        "duration covers every table row even when one power cell is null"
    );

    // Written-NaN control on the same total-power cell: matches the null
    // case on reliability, skip count, and net energy bits.
    let nan_total_batches = with_float_cell(&batches, total_col, 0, Some(f64::NAN));
    let nan_total =
        metrics_from_table(&nan_total_batches, &catalogue, Duration::seconds(900), None)
            .expect("written NaN total-power cell degrades instead of failing");
    assert_eq!(nan_total.metrics_reliability, Reliability::Degraded);
    assert_eq!(nan_total.nan_step_count, 1);
    assert_eq!(
        null_total.total_energy_kwh.net_energy_kwh.to_bits(),
        nan_total.total_energy_kwh.net_energy_kwh.to_bits(),
        "null and NaN total-power cells skip the exact same row's energy"
    );

    // Null end-use power cell: skips that end-use row and degrades reliability
    // while leaving the premise total intact.
    let null_end_use_batches = with_float_cell(&batches, &end_use_col, 0, None);
    let null_end_use = metrics_from_table(
        &null_end_use_batches,
        &catalogue,
        Duration::seconds(900),
        None,
    )
    .expect("null end-use cell degrades instead of failing");
    assert_eq!(null_end_use.metrics_reliability, Reliability::Degraded);
    assert_eq!(null_end_use.nan_step_count, 1);
    assert_eq!(
        null_end_use.total_energy_kwh.net_energy_kwh.to_bits(),
        baseline.total_energy_kwh.net_energy_kwh.to_bits(),
        "null end-use cell does not alter premise net energy"
    );
}

/// `peak_power_kw.per_end_use` matches the source frame's own
/// `* End Use Electric Power (kW)` column maxima, in kW: the reported peak
/// is the frame's data, so a lost watts-to-kW conversion or a double
/// conversion fails against the table itself.
#[test]
fn metrics_from_table_peak_per_end_use_matches_frame_column_maxima() {
    let (_result, catalogue, batches) = run_with_memory_report(8);
    let metrics = metrics_from_table(&batches, &catalogue, Duration::seconds(900), None)
        .expect("the run's own table scores");

    // The reported keys are exactly the frame's end-use aggregate columns.
    let mut column_peak_kw = BTreeMap::new();
    for batch in &batches {
        for (index, field) in batch.schema().fields().iter().enumerate() {
            let Some(key) = parse_end_use_electric_power_column_key(field.name()) else {
                continue;
            };
            let column = batch
                .column(index)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("the end-use aggregate is f64");
            let max = (0..column.len())
                .filter(|row| !column.is_null(*row))
                .map(|row| column.value(row))
                .filter(|v| v.is_finite())
                .fold(f64::NEG_INFINITY, f64::max);
            column_peak_kw
                .entry(key)
                .and_modify(|peak: &mut f64| *peak = peak.max(max))
                .or_insert(max);
        }
    }
    let expected_keys: BTreeSet<&String> = column_peak_kw.keys().collect();
    assert_eq!(
        expected_keys,
        metrics.peak_power_kw.per_end_use.keys().collect(),
        "the reported end uses are the frame's end-use aggregate columns"
    );

    for (key, expected_kw) in &column_peak_kw {
        let expected_kw = if *expected_kw == f64::NEG_INFINITY {
            0.0
        } else {
            *expected_kw
        };
        let reported_kw = metrics.peak_power_kw.per_end_use[key];
        let relative_gap = if expected_kw == 0.0 {
            (reported_kw - expected_kw).abs()
        } else {
            ((reported_kw - expected_kw) / expected_kw).abs()
        };
        assert!(
            relative_gap <= 1e-12,
            "peak per end use {key}: reported {reported_kw} kW, frame column max {expected_kw} kW"
        );
    }
}

#[test]
fn multi_zone_table_verbosity_contract_refuses_two_and_scores_seven_bitwise() {
    let template = r#"schema_version = 1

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
duration = 7200
output_chunk_size = 64
master_seed = 11
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = VERBOSITY }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6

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
"#;
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |verbosity: u8| {
        let path = dir.path().join(format!("multi_zone_v{verbosity}.toml"));
        std::fs::write(&path, template.replace("VERBOSITY", &verbosity.to_string()))
            .expect("write fixture");
        let mut dwelling = Dwelling::from_toml_config(&path).expect("dwelling builds");
        let catalogue = dwelling.catalogue();
        let result = dwelling.simulate().expect("run completes");
        let in_run = result.metrics.clone().expect("run metrics");
        let batches = result.reports[0].batches().to_vec();
        (catalogue, batches, in_run)
    };

    let (catalogue, batches, _) = run(2);
    let err = metrics_from_table(&batches, &catalogue, Duration::seconds(3600), None)
        .expect_err("a verbosity-2 table lacks the per-zone setpoint columns");
    let message = err.to_string();
    assert!(
        matches!(err, MetricsError::MissingRequiredColumn(_))
            && message.contains("verbosity 7")
            && message.contains("zone")
            && message.contains("conditioned zone 'living'")
            && message.contains("label 'Living'")
            && message.contains("heating"),
        "the refusal names the zone key, label, axis, and minimum verbosity: {message}"
    );

    let (catalogue, batches, in_run) = run(7);
    let from_table = metrics_from_table(&batches, &catalogue, Duration::seconds(3600), None)
        .expect("a verbosity-7 report carries every required zone column");
    assert_run_metrics_bitwise_equal(
        &RunMetrics::from(from_table),
        &in_run,
        "the verbosity-7 table feed scores bit-identically to in-run metrics",
    );
}

#[test]
fn pre_step_removal_of_multi_head_keeps_catalogue_metadata_consistent() {
    let fixture_xml = std::fs::read_to_string(
        repo_root().join("tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"),
    )
    .expect("multi-head fixture reads");
    let manifest = r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4
"#;
    let mut config = dwelling_config(&sim_toml(&memory_report("frame", 8)));
    config.hpxml = InputSource::Text(Arc::from(fixture_xml));
    config.zone_manifest = Some(InputSource::Text(Arc::from(manifest)));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    dwelling
        .remove_equipment("Multi Head Mini Split")
        .expect("pre-step removal succeeds");
    let catalogue = dwelling.catalogue();
    dwelling.step().expect("step succeeds");
    let result = dwelling.finish().expect("finish succeeds");
    let batches = result.reports[0].batches();
    metrics_from_table(batches, catalogue.as_ref(), Duration::seconds(900), None)
        .expect("the run's own verbosity-8 table scores against its catalogue");
}
