//! The pre-registered Fast-vs-Accurate validation harness: J-1 metric
//! units, Corpus A/B/C discovery and fingerprinting, declared-envelope I/O,
//! short paired integration and Corpus D invariants on committed fixtures,
//! and the ignored annual paired A/B/C release/manual gate.

#[path = "profile_validation/corpus.rs"]
mod corpus;
#[path = "profile_validation/envelope.rs"]
mod envelope;
#[path = "profile_validation/metrics.rs"]
mod metrics;

#[path = "bestest/cases.rs"]
mod bestest_cases;
#[path = "bestest/reference_bands.rs"]
mod reference_bands;

#[path = "bestest/a3/data.rs"]
#[expect(
    dead_code,
    reason = "reuses the pinned A3 tables and helpers as one module; not every pinned provenance constant is read by the diagnostics"
)]
mod a3_data;
#[path = "bestest/a3/metric.rs"]
mod a3_metric;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Datelike, Duration, FixedOffset, TimeZone, Timelike};
use hares_core::{
    Dwelling, DwellingConfig, DwellingSettings, ResolvedPhysics, ResolvedPhysicsProfile, RunResult,
    SimulationConfig, StepResult,
};
use hares_input::{
    DefaultsSource, Destination, Frequency, HpxmlDataPatches, InputSource, PhysicsProfile,
    ReportSpec, Selection, SiteLocationOverride, Warmup, WarmupConfig, WeatherInput, WeatherYear,
    parse_weather_station_fips,
};
use hares_physics::GAS_THERMS_PER_HOUR_TO_W;

use crate::corpus::{CorpusCHome, CorpusRoots};
use crate::envelope::{
    A3FastDistanceSummary, A3RangeDistance, A3TimeSeriesDistance, BestestBandDistance,
    CorpusCDistributionSummary, CorpusCHomeDiagnosticSummary, CorpusFingerprints, Envelope,
    EnvelopeDiagnostics, FixtureDiagnosticSummary, NzertfMeasuredBaseline,
    parse_nzertf_measured_baseline,
};
use crate::metrics::{
    CorpusCHomePair, FixtureKind, FixtureMetrics, Metering, ObservedMaxAbsError, ProfileRun,
    ReportedDiagnostics, StepSample,
};

const ANNUAL_DURATION_S: i64 = 365 * 86_400;
const HOURLY_S: i64 = 3_600;
const SHORT_WINDOW_START: &str = "2023-01-06T00:00:00-07:00";
const SHORT_WINDOW_DURATION_S: i64 = 48 * 3_600;
const NZERTF_START_TIME: &str = "2001-01-01T00:00:00-05:00";

struct SimulatedProfile {
    label: String,
    run: ProfileRun,
    resolved_physics: ResolvedPhysics,
    result: Arc<RunResult>,
}

fn repo_root() -> PathBuf {
    corpus::repo_root()
}

fn defaults_dir() -> PathBuf {
    repo_root().join("python/hares/defaults")
}

fn memory_report_spec(verbosity: u8) -> ReportSpec {
    ReportSpec {
        name: "frame".to_string(),
        selection: Selection::Verbosity(verbosity),
        frequency: Frequency::default(),
        destination: Destination::Memory,
    }
}

fn resolved_profile_label(profile: PhysicsProfile) -> ResolvedPhysicsProfile {
    match profile {
        PhysicsProfile::Accurate => ResolvedPhysicsProfile::Accurate,
        PhysicsProfile::Fast => ResolvedPhysicsProfile::Fast,
    }
}

fn assert_resolved_physics_with_window_eligibility(
    profile: PhysicsProfile,
    physics: &ResolvedPhysics,
    has_eligible_windows: bool,
    context: &str,
) {
    use hares_core::{
        InteriorConvectionModel, InteriorLongwaveModel, WindowInteriorConvectionModel,
    };
    assert_eq!(
        physics.profile,
        resolved_profile_label(profile),
        "{context}: resolved profile must match the requested profile"
    );
    match profile {
        PhysicsProfile::Accurate => {
            assert_eq!(
                physics.interior_longwave,
                InteriorLongwaveModel::StarMeshExactT4,
                "{context}: Accurate must read back exact-T^4 interior longwave"
            );
            assert_eq!(
                physics.interior_convection,
                InteriorConvectionModel::TarpPerStep,
                "{context}: Accurate must read back per-step TARP interior convection"
            );
            let expected_window_model = if has_eligible_windows {
                WindowInteriorConvectionModel::Iso15099
            } else {
                WindowInteriorConvectionModel::StaticUFactorFilm
            };
            assert_eq!(
                physics.window_interior_convection, expected_window_model,
                "{context}: Accurate must read back ISO 15099 where windows are eligible and the static fallback where none are"
            );
        }
        PhysicsProfile::Fast => {
            assert_eq!(
                physics.interior_longwave,
                InteriorLongwaveModel::StarMeshLinearized293K,
                "{context}: Fast must read back linearized interior longwave"
            );
            assert_eq!(
                physics.interior_convection,
                InteriorConvectionModel::AshraeSimpleFrozen,
                "{context}: Fast must read back frozen ASHRAE Simple interior films"
            );
            assert_eq!(
                physics.window_interior_convection,
                WindowInteriorConvectionModel::StaticUFactorFilm,
                "{context}: Fast must read back static window interior film"
            );
        }
    }
}

fn assert_resolved_physics(profile: PhysicsProfile, physics: &ResolvedPhysics, context: &str) {
    assert_resolved_physics_with_window_eligibility(profile, physics, true, context);
}

fn reported_diagnostics(result: &RunResult) -> Option<ReportedDiagnostics> {
    let run_metrics = result.metrics.as_ref()?;
    let mut component_loads_kwh = BTreeMap::new();
    if let Some(loads) = &run_metrics.envelope_loads_kwh {
        for (name, value) in [
            ("window_solar_kwh", loads.window_solar_kwh),
            ("window_conduction_kwh", loads.window_conduction_kwh),
            ("opaque_conduction_kwh", loads.opaque_conduction_kwh),
            ("interior_lwr_kwh", loads.interior_lwr_kwh),
            ("infiltration_kwh", loads.infiltration_kwh),
            ("ventilation_kwh", loads.ventilation_kwh),
            ("hvac_heating_kwh", loads.hvac_heating_kwh),
            ("hvac_cooling_kwh", loads.hvac_cooling_kwh),
            ("internal_gains_kwh", loads.internal_gains_kwh),
            ("duct_loss_kwh", loads.duct_loss_kwh),
            ("internal_mass_kwh", loads.internal_mass_kwh),
        ] {
            component_loads_kwh.insert(name.to_string(), value);
        }
    }
    Some(ReportedDiagnostics {
        peak_power_kw: Some(run_metrics.grid_interaction_metrics.peak_import_kw),
        comfort_hours: run_metrics.comfort_hours,
        unmet_load_hours: run_metrics.unmet_load_hours,
        component_loads_kwh,
    })
}

fn zone_names_and_order(
    dwelling: &Dwelling,
) -> (Vec<String>, BTreeMap<hares_types::ZoneId, usize>) {
    let zones = &dwelling.resolved_model().zones;
    let names = zones.iter().map(|zone| zone.name.clone()).collect();
    let order = zones
        .iter()
        .enumerate()
        .map(|(index, zone)| (zone.id, index))
        .collect();
    (names, order)
}

fn sample_from_step(
    step: &StepResult,
    duration_s: f64,
    zone_order: &BTreeMap<hares_types::ZoneId, usize>,
    zone_count: usize,
) -> StepSample {
    let mut zone_temperatures_c = vec![f64::NAN; zone_count];
    for (zone_id, temperature) in &step.zone_temperatures_c {
        if let Some(&index) = zone_order.get(zone_id) {
            zone_temperatures_c[index] = *temperature;
        }
    }
    StepSample {
        timestamp_s: step.timestamp.and_utc().timestamp(),
        duration_s,
        zone_temperatures_c,
        hvac_heating_power_w: step.hvac_heating_w,
        hvac_cooling_power_w: step.hvac_cooling_w,
        total_electric_power_kw: 0.0,
        pv_power_kw: 0.0,
        gas_power_w: 0.0,
    }
}

fn memory_batches(result: &RunResult) -> Vec<RecordBatch> {
    let report = result
        .reports
        .iter()
        .find(|report| report.name == "frame")
        .unwrap_or_else(|| panic!("the run must record the memory 'frame' report"));
    let batches = report.batches();
    assert!(
        !batches.is_empty(),
        "the memory frame report must deliver at least one batch"
    );
    batches.to_vec()
}

fn read_report_column(
    batches: &[RecordBatch],
    column: &str,
) -> Result<Option<Vec<Option<f64>>>, String> {
    let schema = batches[0].schema();
    let Some(field_index) = schema.index_of(column).ok() else {
        return Ok(None);
    };
    if schema.field(field_index).data_type() != &DataType::Float64 {
        return Err(format!(
            "report column {column:?} is not Float64: {:?}",
            schema.field(field_index).data_type()
        ));
    }
    let mut values = Vec::new();
    for batch in batches {
        let index = batch
            .schema()
            .index_of(column)
            .map_err(|err| format!("batch lacks column {column:?}: {err}"))?;
        let array = batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| format!("column {column:?} is not a Float64Array"))?;
        for row in 0..array.len() {
            values.push(array.is_valid(row).then(|| array.value(row)));
        }
    }
    Ok(Some(values))
}

fn optional_zero_finite_column(
    column: Option<Vec<Option<f64>>>,
    column_name: &str,
    rows: usize,
    label: &str,
) -> Vec<f64> {
    let Some(values) = column else {
        return vec![0.0; rows];
    };
    assert_eq!(
        values.len(),
        rows,
        "{label}: column {column_name:?} has {} rows for {rows} steps",
        values.len()
    );
    values
        .into_iter()
        .enumerate()
        .map(|(row, value)| {
            let value = value
                .unwrap_or_else(|| panic!("{label}: column {column_name:?} row {row} is null"));
            assert!(
                value.is_finite(),
                "{label}: column {column_name:?} row {row} is non-finite: {value}"
            );
            value
        })
        .collect()
}

fn rewrite_bestest_toml(
    fixture_path: &Path,
    profile: PhysicsProfile,
    start_time: &str,
    duration_s: i64,
    time_res_s: i64,
    disable_warmup: bool,
) -> String {
    let original = fs::read_to_string(fixture_path)
        .unwrap_or_else(|err| panic!("read BESTEST fixture {}: {err}", fixture_path.display()));
    let weather_abs = repo_root()
        .join("data/examples/USA_CO_Denver.epw")
        .canonicalize()
        .expect("the Denver EPW exists");
    let rewritten = original.replace(
        "../../../data/examples/USA_CO_Denver.epw",
        &weather_abs.display().to_string(),
    );
    let mut lines: Vec<String> = rewritten.lines().map(str::to_owned).collect();
    let header_index = lines
        .iter()
        .position(|line| line.trim() == "[simulation]")
        .expect("the BESTEST fixture declares a [simulation] table");
    let table_end = lines[header_index + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map(|offset| header_index + 1 + offset)
        .unwrap_or(lines.len());

    let set_line = |lines: &mut Vec<String>, key: &str, value: String| {
        let existing = lines[header_index + 1..table_end]
            .iter()
            .position(|line| line.trim_start().starts_with(&format!("{key} =")))
            .map(|offset| header_index + 1 + offset);
        let rendered = format!("{key} = {value}");
        match existing {
            Some(index) => lines[index] = rendered,
            None => lines.insert(header_index + 1, rendered),
        }
    };
    set_line(&mut lines, "start_time", format!("\"{start_time}\""));
    set_line(&mut lines, "time_res", time_res_s.to_string());
    set_line(&mut lines, "duration", duration_s.to_string());
    set_line(&mut lines, "physics_profile", format!("\"{profile}\""));
    set_line(&mut lines, "metrics", "true".to_string());
    if disable_warmup {
        set_line(&mut lines, "warmup", "\"disabled\"".to_string());
    }
    let mut output = lines.join("\n");
    output.push('\n');
    output
}

fn build_bestest_dwelling(
    fixture_path: &Path,
    profile: PhysicsProfile,
    start_time: &str,
    duration_s: i64,
    time_res_s: i64,
    disable_warmup: bool,
) -> Dwelling {
    let toml = rewrite_bestest_toml(
        fixture_path,
        profile,
        start_time,
        duration_s,
        time_res_s,
        disable_warmup,
    );
    let mut file = tempfile::Builder::new()
        .suffix(".toml")
        .tempfile()
        .expect("create temporary BESTEST TOML");
    std::io::Write::write_all(&mut file, toml.as_bytes()).expect("write temporary BESTEST TOML");
    let dwelling =
        Dwelling::from_toml_config_with_reports(file.path(), Some(vec![memory_report_spec(4)]))
            .unwrap_or_else(|err| {
                panic!(
                    "build BESTEST fixture {} as {profile}: {err}",
                    fixture_path.display()
                )
            });
    let resolved = dwelling.resolved_model();
    assert_resolved_physics_with_window_eligibility(
        profile,
        &resolved.physics,
        !resolved.windows.is_empty(),
        "BESTEST build",
    );
    dwelling
}

fn apply_report_metering(result: &RunResult, label: &str, samples: &mut [StepSample]) -> Metering {
    let batches = memory_batches(result);
    let rows = samples.len();
    let electric_column =
        read_report_column(&batches, "Total Electric Power (kW)").expect("read electric column");
    let gas_column =
        read_report_column(&batches, "Total Gas Power (therms/hour)").expect("read gas column");
    let metering = Metering {
        electric: electric_column.is_some(),
        gas: gas_column.is_some(),
    };
    let electric =
        optional_zero_finite_column(electric_column, "Total Electric Power (kW)", rows, label);
    let gas_therms_per_hour =
        optional_zero_finite_column(gas_column, "Total Gas Power (therms/hour)", rows, label);
    let pv = optional_zero_finite_column(
        read_report_column(&batches, "PV End Use Electric Power (kW)").expect("read PV column"),
        "PV End Use Electric Power (kW)",
        rows,
        label,
    );
    for (index, sample) in samples.iter_mut().enumerate() {
        sample.total_electric_power_kw = electric[index];
        sample.pv_power_kw = pv[index];
        sample.gas_power_w = gas_therms_per_hour[index] * GAS_THERMS_PER_HOUR_TO_W;
    }
    metering
}

#[allow(clippy::too_many_arguments)]
fn run_bestest_profile(
    case_id: &str,
    fixture_path: &Path,
    profile: PhysicsProfile,
    start_time: &str,
    duration_s: i64,
    time_res_s: i64,
    disable_warmup: bool,
) -> SimulatedProfile {
    let mut dwelling = build_bestest_dwelling(
        fixture_path,
        profile,
        start_time,
        duration_s,
        time_res_s,
        disable_warmup,
    );
    let resolved_physics = dwelling.resolved_model().physics;
    let (zones, zone_order) = zone_names_and_order(&dwelling);
    let steps = dwelling.clock.total_steps();
    let mut samples = Vec::with_capacity(steps as usize);
    for _ in 0..steps {
        let step = dwelling
            .step()
            .unwrap_or_else(|err| panic!("BESTEST case {case_id} {profile} step failed: {err}"));
        samples.push(sample_from_step(
            &step,
            time_res_s as f64,
            &zone_order,
            zones.len(),
        ));
    }
    let result = dwelling
        .finish()
        .unwrap_or_else(|err| panic!("BESTEST case {case_id} {profile} finish failed: {err}"));
    let metering = apply_report_metering(
        &result,
        &format!("bestest/{case_id}/{profile}"),
        &mut samples,
    );
    let run = ProfileRun {
        zones,
        metering,
        samples,
        diagnostics: reported_diagnostics(&result),
    };
    SimulatedProfile {
        label: format!("bestest/{case_id}/{profile}"),
        run,
        resolved_physics,
        result,
    }
}

struct HpxmlRunRequest<'a> {
    label: &'a str,
    hpxml: &'a Path,
    schedule: Option<&'a Path>,
    weather: &'a Path,
    bldg_id: i64,
    profile: PhysicsProfile,
    start_time: DateTime<FixedOffset>,
    duration_s: i64,
    time_res_s: i64,
    weather_year: WeatherYear,
    civil_timezone: Option<&'a str>,
    patches: Option<HpxmlDataPatches>,
    warmup: Warmup,
}

fn build_hpxml_dwelling(request: &HpxmlRunRequest<'_>) -> Dwelling {
    let sim_config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: request.start_time,
        duration: Duration::seconds(request.duration_s),
        time_res: Duration::seconds(request.time_res_s),
        reports: vec![memory_report_spec(4)],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: request.civil_timezone.map(str::to_string),
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: request.weather_year,
        warmup: request.warmup,
        strict_envelope_lut: false,
        physics_profile: request.profile,
    };
    let config = DwellingConfig {
        hpxml: InputSource::Path(request.hpxml.to_path_buf()),
        schedule: request
            .schedule
            .map(|path| InputSource::Path(path.to_path_buf())),
        weather: WeatherInput::Path(request.weather.to_path_buf()),
        defaults: DefaultsSource::directory(defaults_dir()),
        settings: DwellingSettings::new(sim_config, None, request.bldg_id, request.patches.clone()),
        zone_manifest: None,
    };
    let dwelling = Dwelling::from_config(config)
        .unwrap_or_else(|err| panic!("{}: build dwelling: {err}", request.label));
    let resolved = dwelling.resolved_model();
    assert_resolved_physics_with_window_eligibility(
        request.profile,
        &resolved.physics,
        !resolved.windows.is_empty(),
        request.label,
    );
    dwelling
}

fn run_hpxml_profile(request: &HpxmlRunRequest<'_>) -> SimulatedProfile {
    let mut dwelling = build_hpxml_dwelling(request);
    let resolved_physics = dwelling.resolved_model().physics;
    let (zones, zone_order) = zone_names_and_order(&dwelling);
    let steps = dwelling.clock.total_steps();
    let mut samples = Vec::with_capacity(steps as usize);
    for _ in 0..steps {
        let step = dwelling
            .step()
            .unwrap_or_else(|err| panic!("{}: step failed: {err}", request.label));
        samples.push(sample_from_step(
            &step,
            request.time_res_s as f64,
            &zone_order,
            zones.len(),
        ));
    }
    let result = dwelling
        .finish()
        .unwrap_or_else(|err| panic!("{}: finish failed: {err}", request.label));
    let metering = apply_report_metering(&result, request.label, &mut samples);
    assert!(
        metering.electric || metering.gas,
        "{}: HPXML report lacks both electric and gas meter columns; the delivered-energy fallback is only for synthetic IdealHVAC fixtures",
        request.label
    );
    let run = ProfileRun {
        zones,
        metering,
        samples,
        diagnostics: reported_diagnostics(&result),
    };
    SimulatedProfile {
        label: request.label.to_string(),
        run,
        resolved_physics,
        result,
    }
}

fn resstock_start_time(hpxml: &Path, weather: &Path) -> DateTime<FixedOffset> {
    let offset = hares_core::dwelling::site_offset_from_inputs(
        &InputSource::Path(hpxml.to_path_buf()),
        &WeatherInput::Path(weather.to_path_buf()),
        &SiteLocationOverride::default(),
    )
    .unwrap_or_else(|err| panic!("resolve site offset for {}: {err}", hpxml.display()));
    let series = hares_input::parse_weather_with_location(weather, 0.0, 0.0, 0.0, 0.0)
        .unwrap_or_else(|err| panic!("read weather file {}: {err}", weather.display()));
    let year = series.file_year().unwrap_or_else(|| {
        panic!(
            "weather file {} carries no dated records for the actual-year start",
            weather.display()
        )
    });
    offset
        .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
        .single()
        .expect("January 1 midnight is a valid local start time")
}

fn assert_profile_runs_bitwise_equal(left: &ProfileRun, right: &ProfileRun, context: &str) {
    assert_eq!(left.zones, right.zones, "{context}: zones");
    assert_eq!(left.metering, right.metering, "{context}: metering");
    assert_eq!(
        left.samples.len(),
        right.samples.len(),
        "{context}: sample count"
    );
    for (index, (a, b)) in left.samples.iter().zip(&right.samples).enumerate() {
        assert_eq!(
            a.timestamp_s, b.timestamp_s,
            "{context}: step {index} timestamp"
        );
        assert_eq!(
            a.duration_s.to_bits(),
            b.duration_s.to_bits(),
            "{context}: step {index} duration"
        );
        assert_eq!(
            a.zone_temperatures_c.len(),
            b.zone_temperatures_c.len(),
            "{context}: step {index} zone count"
        );
        for (zone, (ta, tb)) in a
            .zone_temperatures_c
            .iter()
            .zip(&b.zone_temperatures_c)
            .enumerate()
        {
            assert_eq!(
                ta.to_bits(),
                tb.to_bits(),
                "{context}: step {index} zone {zone} temperature"
            );
        }
        for (name, va, vb) in [
            (
                "hvac_heating_power_w",
                a.hvac_heating_power_w,
                b.hvac_heating_power_w,
            ),
            (
                "hvac_cooling_power_w",
                a.hvac_cooling_power_w,
                b.hvac_cooling_power_w,
            ),
            (
                "total_electric_power_kw",
                a.total_electric_power_kw,
                b.total_electric_power_kw,
            ),
            ("pv_power_kw", a.pv_power_kw, b.pv_power_kw),
            ("gas_power_w", a.gas_power_w, b.gas_power_w),
        ] {
            assert_eq!(va.to_bits(), vb.to_bits(), "{context}: step {index} {name}");
        }
    }
}

fn assert_corpus_d_invariants(simulated: &SimulatedProfile) {
    let context = &simulated.label;
    assert!(
        simulated.result.metrics.is_some(),
        "{context}: run metrics must be requested"
    );
    for (index, sample) in simulated.run.samples.iter().enumerate() {
        assert_eq!(
            sample.zone_temperatures_c.len(),
            simulated.run.zones.len(),
            "{context}: step {index} zone temperature count"
        );
        for (zone, &temperature) in sample.zone_temperatures_c.iter().enumerate() {
            assert!(
                temperature.is_finite() && (-50.0..80.0).contains(&temperature),
                "{context}: step {index} zone {zone} temperature {temperature} C outside bounds"
            );
        }
        for (name, value) in [
            ("duration_s", sample.duration_s),
            ("hvac_heating_power_w", sample.hvac_heating_power_w),
            ("hvac_cooling_power_w", sample.hvac_cooling_power_w),
            ("total_electric_power_kw", sample.total_electric_power_kw),
            ("pv_power_kw", sample.pv_power_kw),
            ("gas_power_w", sample.gas_power_w),
        ] {
            assert!(
                value.is_finite(),
                "{context}: step {index} {name} is non-finite"
            );
        }
    }
    let closure = &simulated.result.health.energy_closure.system;
    assert!(
        closure.residual_wh.is_finite(),
        "{context}: energy closure residual must be finite"
    );
    assert!(
        closure.residual_wh.abs() <= 1.0e-3 + 1.0e-6 * closure.tolerance_gross_wh.abs(),
        "{context}: energy closure residual {} Wh exceeds tolerance gross {} Wh",
        closure.residual_wh,
        closure.tolerance_gross_wh
    );
    let degradation = simulated.result.health.degradation_events();
    assert!(
        degradation.is_empty(),
        "{context}: run reported degradation events: {degradation:?}"
    );
}

#[test]
fn short_paired_bestest_600_and_600ff_extract_j1_metrics_and_corpus_d_invariants() {
    let fixtures = [
        ("600", FixtureKind::Conditioned),
        ("600ff", FixtureKind::FreeFloat),
    ];
    for (case_id, kind) in fixtures {
        let fixture_path = repo_root().join(format!("tests/fixtures/bestest/{case_id}.toml"));
        let accurate = run_bestest_profile(
            case_id,
            &fixture_path,
            PhysicsProfile::Accurate,
            SHORT_WINDOW_START,
            SHORT_WINDOW_DURATION_S,
            HOURLY_S,
            true,
        );
        let fast = run_bestest_profile(
            case_id,
            &fixture_path,
            PhysicsProfile::Fast,
            SHORT_WINDOW_START,
            SHORT_WINDOW_DURATION_S,
            HOURLY_S,
            true,
        );
        assert_resolved_physics(
            PhysicsProfile::Accurate,
            &accurate.resolved_physics,
            &accurate.label,
        );
        assert_resolved_physics(PhysicsProfile::Fast, &fast.resolved_physics, &fast.label);
        assert_corpus_d_invariants(&accurate);
        assert_corpus_d_invariants(&fast);

        let fixture_metrics = metrics::evaluate_fixture(case_id, kind, &accurate.run, &fast.run)
            .unwrap_or_else(|err| panic!("case {case_id} J-1 evaluation failed: {err}"));
        assert!(!fixture_metrics.zone_temp_rmse.is_empty());
        for zone in &fixture_metrics.zone_temp_rmse {
            assert!(zone.rmse_k.is_finite() && zone.rmse_k >= 0.0);
        }
        match kind {
            FixtureKind::Conditioned => {
                let load_mbe = fixture_metrics
                    .load_mbe
                    .as_ref()
                    .expect("conditioned load MBE");
                assert_eq!(load_mbe.len(), 2);
                assert!(load_mbe.iter().all(|check| check.ratio.is_finite()));
                let delivered = fixture_metrics
                    .delivered_energy
                    .as_ref()
                    .expect("conditioned delivered energy");
                assert_eq!(delivered.len(), 2);
                assert!(delivered.iter().all(|check| check.ratio.is_finite()));
            }
            FixtureKind::FreeFloat => {
                assert!(fixture_metrics.load_mbe.is_none());
                assert!(fixture_metrics.delivered_energy.is_none());
                let free_float = fixture_metrics
                    .free_float
                    .as_ref()
                    .expect("free-float metrics are present");
                assert!(
                    free_float.passed,
                    "free-float short-window deltas within bounds"
                );
                let summary = metrics::summarize_run(&fast.run).expect("fast summary");
                assert_eq!(summary.heating_kwh, 0.0);
                assert_eq!(summary.cooling_kwh, 0.0);
            }
        }
        if kind == FixtureKind::Conditioned {
            let ab = metrics::evaluate_ab_corpus(&[fixture_metrics])
                .unwrap_or_else(|err| panic!("case {case_id} corpus evaluation failed: {err}"));
            assert_eq!(ab.fixture_count, 1);
            assert!(
                ab.observed_max_abs_error
                    .hourly_zone_temp_rmse_k
                    .is_finite()
            );
        }
    }
}

#[test]
fn bestest_present_meter_columns_govern_site_energy() {
    let fixture_path = repo_root().join("tests/fixtures/bestest/600.toml");
    let accurate = run_bestest_profile(
        "600",
        &fixture_path,
        PhysicsProfile::Accurate,
        SHORT_WINDOW_START,
        SHORT_WINDOW_DURATION_S,
        HOURLY_S,
        true,
    );
    let batches = memory_batches(&accurate.result);
    for column in ["Total Electric Power (kW)", "Total Gas Power (therms/hour)"] {
        assert!(
            read_report_column(&batches, column)
                .expect("read BESTEST meter column")
                .is_some(),
            "BESTEST report must expose the present meter column {column:?}"
        );
    }

    let run_metrics = accurate
        .result
        .metrics
        .as_ref()
        .expect("BESTEST run metrics");
    let expected_site = run_metrics.total_energy_kwh.gross_consumption_kwh
        + run_metrics
            .gas_energy
            .as_ref()
            .map_or(0.0, |gas| gas.total_kwh_equivalent);
    let actual_site = metrics::summarize_run(&accurate.run)
        .expect("BESTEST summary")
        .site_energy_kwh;
    assert!(
        (actual_site - expected_site).abs() <= 1e-6 * expected_site.max(1.0),
        "present meter columns require gross+gas site energy {expected_site}, not the IdealHVAC fallback {actual_site}"
    );
}

#[test]
fn short_paired_resstock_2025_fixture_extracts_j1_metrics_and_corpus_d_invariants() {
    let bldg_dir = repo_root().join("tests/fixtures/resstock/2025.1/bldg0000002");
    let hpxml = bldg_dir.join("home.xml");
    let schedule = bldg_dir.join("in.schedules.csv");
    let fips = parse_weather_station_fips(&hpxml)
        .unwrap_or_else(|err| panic!("read ResStock weather station {}: {err}", hpxml.display()));
    let weather = repo_root()
        .join("tests/fixtures/resstock/2025.1/weather")
        .join(format!("{fips}_2018.csv"));
    assert!(weather.is_file(), "committed ResStock weather {weather:?}");
    let start_time = resstock_start_time(&hpxml, &weather);
    let accurate_request = HpxmlRunRequest {
        label: "resstock-2025.1-bldg0000002/accurate",
        hpxml: &hpxml,
        schedule: Some(&schedule),
        weather: &weather,
        bldg_id: 2,
        profile: PhysicsProfile::Accurate,
        start_time,
        duration_s: SHORT_WINDOW_DURATION_S,
        time_res_s: HOURLY_S,
        weather_year: WeatherYear::Actual,
        civil_timezone: None,
        patches: None,
        warmup: Warmup::Disabled,
    };
    let fast_request = HpxmlRunRequest {
        profile: PhysicsProfile::Fast,
        label: "resstock-2025.1-bldg0000002/fast",
        patches: accurate_request.patches.clone(),
        ..accurate_request
    };
    let accurate = run_hpxml_profile(&accurate_request);
    let fast = run_hpxml_profile(&fast_request);
    assert_resolved_physics(
        PhysicsProfile::Accurate,
        &accurate.resolved_physics,
        &accurate.label,
    );
    assert_resolved_physics(PhysicsProfile::Fast, &fast.resolved_physics, &fast.label);
    assert_corpus_d_invariants(&accurate);
    assert_corpus_d_invariants(&fast);
    let summary = metrics::summarize_run(&accurate.run).expect("ResStock summary");
    assert!(
        summary.site_energy_kwh > 0.0,
        "ResStock fixture must draw meter energy"
    );
    let run_metrics = accurate
        .result
        .metrics
        .as_ref()
        .expect("ResStock run metrics");
    let expected_site = run_metrics.total_energy_kwh.gross_consumption_kwh
        + run_metrics
            .gas_energy
            .as_ref()
            .map_or(0.0, |gas| gas.total_kwh_equivalent);
    assert!(
        (summary.site_energy_kwh - expected_site).abs() <= 1e-6 * expected_site.max(1.0),
        "ResStock site energy {} must match run metrics gross+gas {}",
        summary.site_energy_kwh,
        expected_site
    );
    let fixture_metrics = metrics::evaluate_fixture(
        "resstock-2025.1-bldg0000002",
        FixtureKind::Conditioned,
        &accurate.run,
        &fast.run,
    )
    .expect("ResStock J-1 metrics extract");
    let load_mbe = fixture_metrics.load_mbe.expect("conditioned metrics");
    assert!(load_mbe.iter().all(|check| check.ratio.is_finite()));
    let diagnostics = accurate
        .run
        .diagnostics
        .as_ref()
        .expect("reported diagnostics present");
    assert!(diagnostics.peak_power_kw.is_some_and(f64::is_finite));
    assert!(diagnostics.comfort_hours.is_some_and(f64::is_finite));
    assert!(diagnostics.unmet_load_hours.is_some_and(f64::is_finite));
    assert!(
        !diagnostics.component_loads_kwh.is_empty(),
        "ResStock short run must report envelope component loads"
    );
}

#[test]
fn short_bestest_runs_are_thread_deterministic_bitwise() {
    let fixture_path = repo_root().join("tests/fixtures/bestest/600.toml");
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| {
            run_bestest_profile(
                "600",
                &fixture_path,
                PhysicsProfile::Accurate,
                SHORT_WINDOW_START,
                SHORT_WINDOW_DURATION_S,
                HOURLY_S,
                true,
            )
        });
        let right = scope.spawn(|| {
            run_bestest_profile(
                "600",
                &fixture_path,
                PhysicsProfile::Accurate,
                SHORT_WINDOW_START,
                SHORT_WINDOW_DURATION_S,
                HOURLY_S,
                true,
            )
        });
        (
            left.join().expect("left thread completes"),
            right.join().expect("right thread completes"),
        )
    });
    assert_profile_runs_bitwise_equal(&left.run, &right.run, "thread determinism");
}

fn assert_step_results_bitwise_equal(left: &StepResult, right: &StepResult, context: &str) {
    assert_eq!(left.timestamp, right.timestamp, "{context}: timestamp");
    for (name, a, b) in [
        (
            "net_electric_power_w",
            left.net_electric_power_w,
            right.net_electric_power_w,
        ),
        ("hvac_heating_w", left.hvac_heating_w, right.hvac_heating_w),
        ("hvac_cooling_w", left.hvac_cooling_w, right.hvac_cooling_w),
        ("gas_power_w", left.gas_power_w, right.gas_power_w),
    ] {
        assert_eq!(a.to_bits(), b.to_bits(), "{context}: {name}");
    }
    assert_eq!(
        left.zone_temperatures_c.len(),
        right.zone_temperatures_c.len(),
        "{context}: zone count"
    );
    for ((a_zone, a_temp), (b_zone, b_temp)) in left
        .zone_temperatures_c
        .iter()
        .zip(&right.zone_temperatures_c)
    {
        assert_eq!(a_zone, b_zone, "{context}: zone id");
        assert_eq!(
            a_temp.to_bits(),
            b_temp.to_bits(),
            "{context}: zone temperature"
        );
    }
}

#[test]
fn short_bestest_checkpoint_restore_continues_bitwise_on_both_profiles() {
    let fixture_path = repo_root().join("tests/fixtures/bestest/600.toml");
    let half_steps = 24u64;
    let total_steps = 48u64;
    for profile in [PhysicsProfile::Accurate, PhysicsProfile::Fast] {
        let mut continuous = build_bestest_dwelling(
            &fixture_path,
            profile,
            SHORT_WINDOW_START,
            SHORT_WINDOW_DURATION_S,
            HOURLY_S,
            true,
        );
        let mut continuous_steps = Vec::new();
        for _ in 0..total_steps {
            continuous_steps.push(continuous.step().expect("continuous step"));
        }

        let mut interrupted = build_bestest_dwelling(
            &fixture_path,
            profile,
            SHORT_WINDOW_START,
            SHORT_WINDOW_DURATION_S,
            HOURLY_S,
            true,
        );
        for _ in 0..half_steps {
            interrupted.step().expect("pre-checkpoint step");
        }
        let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
        let mut resumed = build_bestest_dwelling(
            &fixture_path,
            profile,
            SHORT_WINDOW_START,
            SHORT_WINDOW_DURATION_S,
            HOURLY_S,
            true,
        );
        resumed
            .load_checkpoint(checkpoint)
            .expect("checkpoint restores");
        for step_index in half_steps..total_steps {
            let step = resumed.step().expect("resumed step");
            assert_step_results_bitwise_equal(
                &step,
                &continuous_steps[step_index as usize],
                &format!("{profile} resumed step {step_index}"),
            );
        }
    }
}

fn bestest_case(case_id: &str) -> bestest_cases::BestestCase {
    bestest_cases::core_cases()
        .into_iter()
        .chain(bestest_cases::extended_cases())
        .chain(bestest_cases::in_depth_cases())
        .find(|case| case.id.eq_ignore_ascii_case(case_id))
        .unwrap_or_else(|| panic!("BESTEST case {case_id} is in the registry"))
}

fn b8_metric_value(summary: &metrics::RunSummary, metric: reference_bands::BestestMetric) -> f64 {
    use reference_bands::BestestMetric::*;
    match metric {
        PeakZoneTempC => summary
            .peak_zone_temp_c
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max),
        MinZoneTempC => summary
            .min_zone_temp_c
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min),
        AnnualHeatingLoadKwh | AnnualHeatingEnergyKwh => summary.heating_kwh,
        AnnualCoolingLoadKwh => summary.cooling_kwh,
    }
}

fn b8_diagnostics(
    case_id: &str,
    accurate: &metrics::RunSummary,
    fast: &metrics::RunSummary,
) -> Vec<BestestBandDistance> {
    let mut records = Vec::new();
    for band in reference_bands::core_reference_bands(case_id) {
        let accurate_value = b8_metric_value(accurate, band.metric);
        let fast_value = b8_metric_value(fast, band.metric);
        let distance = |value: f64| {
            if band.contains(value) {
                0.0
            } else if value < band.min {
                value - band.min
            } else {
                value - band.max
            }
        };
        let accurate_distance = distance(accurate_value);
        let fast_distance = distance(fast_value);
        eprintln!(
            "[B8] case={case_id} metric={} accurate={accurate_value:.6} fast={fast_value:.6} band=[{:.3}, {:.3}] accurate_distance={accurate_distance:+.6} fast_distance={fast_distance:+.6}",
            band.metric, band.min, band.max,
        );
        records.push(BestestBandDistance {
            case_id: case_id.to_string(),
            metric: band.metric.to_string(),
            accurate_value,
            fast_value,
            band_min: band.min,
            band_max: band.max,
            accurate_distance,
            fast_distance,
        });
    }
    records
}

#[derive(Debug, Clone, Copy)]
struct A3RunComputation {
    heating_kwh: f64,
    cooling_kwh: f64,
    hourly: [Option<[f64; 24]>; 2],
}

impl A3RunComputation {
    fn load(self, metric: a3_data::A3Metric) -> f64 {
        match metric {
            a3_data::A3Metric::AnnualHeatingKwh => self.heating_kwh,
            a3_data::A3Metric::AnnualCoolingKwh => self.cooling_kwh,
        }
    }
}

const A3_DATES: [a3_data::A3Date; 2] = [a3_data::A3Date::February1, a3_data::A3Date::July14];

fn compute_a3_run(run: &ProfileRun) -> A3RunComputation {
    let summary = metrics::summarize_run(run).expect("A3 summary");
    let mut hourly = [None; 2];
    for sample in &run.samples {
        let timestamp = DateTime::from_timestamp(sample.timestamp_s, 0)
            .expect("sample timestamp is a valid wall-clock instant");
        let signed_load_kwh = (sample.hvac_heating_power_w - sample.hvac_cooling_power_w.abs())
            / 1_000.0
            * sample.duration_s
            / 3_600.0;
        let end_seconds = i64::from(timestamp.hour()) * 3_600
            + i64::from(timestamp.minute()) * 60
            + i64::from(timestamp.second())
            + sample.duration_s.round() as i64;
        // A step's signed load lands in the hour it ends in: the hour-ending
        // bucket 1..=24 the A3 representative curves use, with subhourly
        // steps accumulating into the hour their end falls in.
        let bucket = (end_seconds - 1) / 3_600 + 1;
        assert!(
            (1..=24).contains(&bucket),
            "A3 hourly bucket must be in 1..=24, got {bucket}"
        );
        let date = timestamp.date_naive();
        for (slot, a3_date) in hourly.iter_mut().zip(A3_DATES) {
            let (month, day) = a3_date.month_day();
            if date.month() == month && date.day() == day {
                slot.get_or_insert([0.0; 24])[(bucket - 1) as usize] += signed_load_kwh;
            }
        }
    }
    A3RunComputation {
        heating_kwh: summary.heating_kwh,
        cooling_kwh: summary.cooling_kwh,
        hourly,
    }
}

#[test]
fn a3_run_accumulates_subhourly_steps_into_their_hour_ending_bucket() {
    let start = DateTime::parse_from_rfc3339("2023-02-01T07:00:00Z")
        .expect("the February recovery date parses")
        .timestamp();
    let samples = (0..4)
        .map(|step| StepSample {
            timestamp_s: start + step * 900,
            duration_s: 900.0,
            zone_temperatures_c: vec![20.0],
            hvac_heating_power_w: 1_000.0,
            hvac_cooling_power_w: 0.0,
            total_electric_power_kw: 0.0,
            pv_power_kw: 0.0,
            gas_power_w: 0.0,
        })
        .collect();
    let run = ProfileRun {
        zones: vec!["Indoor".to_string()],
        metering: Metering::ABSENT,
        samples,
        diagnostics: None,
    };

    let computed = compute_a3_run(&run);
    let february = computed.hourly[0].expect("February 1 has hourly loads");
    assert_eq!(february[7], 1.0, "07:00-08:00 is hour-ending bucket 8");
    assert_eq!(
        february.iter().sum::<f64>(),
        1.0,
        "the four 900 s steps land in that one bucket without duplication or loss"
    );
    assert!(computed.hourly[1].is_none(), "July 14 was not simulated");
}

fn a3_diagnostics(label: &str, runs: &BTreeMap<&str, A3RunComputation>) -> A3FastDistanceSummary {
    let single_values = a3_data::LOW_MASS_SINGLE_VALUE_RANGES
        .iter()
        .chain(a3_data::HIGH_MASS_SINGLE_VALUE_RANGES);
    let mut evaluated = 0usize;
    let mut within = 0usize;
    let mut range_cases = Vec::new();
    for range in single_values {
        let (Some(minuend), Some(subtrahend)) =
            (runs.get(range.minuend), runs.get(range.subtrahend))
        else {
            continue;
        };
        let value = if range.minuend == range.subtrahend {
            minuend.load(range.metric)
        } else {
            minuend.load(range.metric) - subtrahend.load(range.metric)
        };
        let inside = value >= range.min_kwh && value <= range.max_kwh;
        evaluated += 1;
        within += usize::from(inside);
        if !inside {
            eprintln!(
                "[A3] {label} range={} metric={} value={value:.6} limits=[{:.3}, {:.3}] OUT",
                range.range_case,
                range.metric.column_name(),
                range.min_kwh,
                range.max_kwh
            );
        }
        range_cases.push(A3RangeDistance {
            range_case: range.range_case.to_string(),
            metric: range.metric.column_name().to_string(),
            value_kwh: value,
            min_kwh: range.min_kwh,
            max_kwh: range.max_kwh,
            distance_kwh: if inside {
                0.0
            } else if value < range.min_kwh {
                value - range.min_kwh
            } else {
                value - range.max_kwh
            },
        });
    }
    eprintln!(
        "[A3] {label} single-value range cases: {within}/{evaluated} within (incomplete submission never conforms; counts are diagnostics only)"
    );
    let limits = a3_data::LOW_MASS_TIME_SERIES_LIMITS
        .iter()
        .chain(a3_data::HIGH_MASS_TIME_SERIES_LIMITS);
    let mut ts_evaluated = 0usize;
    let mut ts_within = 0usize;
    let mut time_series = Vec::new();
    for limit in limits {
        let Some(run) = runs.get(limit.case_id) else {
            continue;
        };
        for (date_index, date) in A3_DATES.into_iter().enumerate() {
            let Some(reference) = a3_data::representative_curve(limit.case_id, date) else {
                continue;
            };
            let Some(observed) = run.hourly[date_index] else {
                continue;
            };
            let Ok(pearson) = a3_metric::pearson(&observed, &reference) else {
                continue;
            };
            let Ok(rmse) = a3_metric::rmse(&observed, &reference) else {
                continue;
            };
            let rmse_limit = match date {
                a3_data::A3Date::February1 => Some(limit.max_rmse_feb1_kwh),
                a3_data::A3Date::July14 => limit.max_rmse_jul14_kwh,
            };
            let Some(rmse_limit) = rmse_limit else {
                continue;
            };
            let inside = pearson > limit.min_pearson && rmse < rmse_limit;
            ts_evaluated += 1;
            ts_within += usize::from(inside);
            if !inside {
                eprintln!(
                    "[A3] {label} time-series case={} date={} r={pearson:.6} rmse={rmse:.6} limits=[r>{:.3}, rmse<{:.4}] OUT",
                    limit.case_id,
                    date.name(),
                    limit.min_pearson,
                    rmse_limit
                );
            }
            time_series.push(A3TimeSeriesDistance {
                case_id: limit.case_id.to_string(),
                date: date.name().to_string(),
                pearson,
                min_pearson: limit.min_pearson,
                rmse_kwh: rmse,
                max_rmse_kwh: rmse_limit,
                inside,
            });
        }
    }
    eprintln!(
        "[A3] {label} time-series range cases: {ts_within}/{ts_evaluated} within (diagnostic only)"
    );
    A3FastDistanceSummary {
        single_value_within: within,
        single_value_evaluated: evaluated,
        time_series_within: ts_within,
        time_series_evaluated: ts_evaluated,
        range_cases,
        time_series,
    }
}

#[test]
fn a3_absolute_rows_use_the_case_load_instead_of_self_subtraction() {
    let runs = BTreeMap::from([(
        "600",
        A3RunComputation {
            heating_kwh: 4000.0,
            cooling_kwh: 6000.0,
            hourly: [None, None],
        },
    )]);

    let summary = a3_diagnostics("fast", &runs);

    assert_eq!(summary.single_value_evaluated, 2);
    assert_eq!(summary.single_value_within, 2);
    for (metric, expected) in [
        ("annual_heating_kwh", 4000.0),
        ("annual_cooling_kwh", 6000.0),
    ] {
        let record = summary
            .range_cases
            .iter()
            .find(|record| record.range_case == "Case 600" && record.metric == metric)
            .unwrap_or_else(|| panic!("missing Case 600 {metric} record"));
        assert_eq!(record.value_kwh, expected);
        assert_eq!(record.distance_kwh, 0.0);
    }
}

fn merge_observed_errors(
    ab: &ObservedMaxAbsError,
    corpus_c: &ObservedMaxAbsError,
) -> ObservedMaxAbsError {
    ObservedMaxAbsError {
        hourly_load_mbe_abs: ab.hourly_load_mbe_abs,
        hourly_zone_temp_rmse_k: ab.hourly_zone_temp_rmse_k,
        free_float_peak_delta_k: ab.free_float_peak_delta_k,
        free_float_min_delta_k: ab.free_float_min_delta_k,
        delivered_energy_ratio: ab.delivered_energy_ratio,
        delivered_energy_active_median: ab.delivered_energy_active_median,
        corpus_c_delivered_median: corpus_c.corpus_c_delivered_median,
        corpus_c_delivered_p95: corpus_c.corpus_c_delivered_p95,
        corpus_c_site_median: corpus_c.corpus_c_site_median,
        corpus_c_pooled_temp_rmse_c: corpus_c.corpus_c_pooled_temp_rmse_c,
    }
}

fn optional_adapter_baseline() -> Option<NzertfMeasuredBaseline> {
    let path = std::env::var_os("HARES_NZERTF_MEASURED_JSON")?;
    let path = PathBuf::from(path);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read NZERTF measured JSON {}: {err}", path.display()));
    Some(
        parse_nzertf_measured_baseline(&text)
            .unwrap_or_else(|err| panic!("parse NZERTF measured JSON {}: {err}", path.display())),
    )
}

#[test]
fn committed_declared_envelope_validates_fingerprints_baseline_diagnostics_and_verdict() {
    let path = repo_root().join("tests/fixtures/profile-validation/fast-envelope.json");
    let envelope = Envelope::load(&path)
        .unwrap_or_else(|err| panic!("load committed envelope {}: {err}", path.display()));
    envelope
        .validate_committed()
        .unwrap_or_else(|err| panic!("committed envelope {}: {err}", path.display()));

    assert_eq!(
        envelope.profile_contract_version,
        envelope::PROFILE_CONTRACT_VERSION
    );
    assert_eq!(
        envelope.corpus_a_etna_disposition.status,
        envelope::ETNA_PENDING_STATUS
    );
    assert_eq!(
        envelope.corpus_fingerprints.nist_measured.len(),
        envelope::REQUIRED_NIST_MEASURED_KEYS.len()
    );
    for key in envelope::REQUIRED_NIST_MEASURED_KEYS {
        let hash = envelope
            .corpus_fingerprints
            .nist_measured
            .get(key)
            .unwrap_or_else(|| panic!("committed envelope lacks NIST hash {key}"));
        assert_eq!(hash.len(), 64, "{key} must be a SHA-256 digest");
    }

    let baseline = envelope
        .nzertf_measured_baseline
        .as_ref()
        .expect("committed envelope carries the NZERTF measured baseline");
    assert_eq!(
        baseline
            .years
            .iter()
            .map(|year| year.study_year)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    for year in &baseline.years {
        for profile in ["accurate", "fast"] {
            let record = year
                .profiles
                .get(profile)
                .unwrap_or_else(|| panic!("year {} lacks profile {profile}", year.study_year));
            for mask in [&record.sensor_clean, &record.anomaly_excluded] {
                assert!(
                    mask.indoor_air_temperature_20_probe_rmse_c.is_finite()
                        && mask.indoor_air_temperature_20_probe_rmse_c >= 0.0
                );
                assert!(mask.whole_home.contains_key("net_elec"));
                assert!(mask.whole_home.contains_key("gross_elec"));
                for channel in ["hvac", "dhw", "base", "pv", "indoor_temp_c"] {
                    assert!(
                        mask.sub_meters.contains_key(channel),
                        "year {} profile {profile} lacks sub-meter {channel}",
                        year.study_year
                    );
                }
            }
        }
    }

    let diagnostics = envelope
        .diagnostics
        .as_ref()
        .expect("committed envelope carries the per-corpus diagnostics summary");
    assert_eq!(diagnostics.corpus_c.home_count, corpus::CORPUS_C_HOME_COUNT);
    assert_eq!(
        diagnostics.corpus_c.per_home.len(),
        corpus::CORPUS_C_HOME_COUNT
    );
    assert!(
        !diagnostics.corpus_a_bestest.is_empty(),
        "Corpus A B8 diagnostics must be present"
    );
    assert!(
        !diagnostics.corpus_a_a3.range_cases.is_empty()
            && !diagnostics.corpus_a_a3.time_series.is_empty(),
        "Corpus A A3 diagnostics must be present"
    );
    assert!(
        !diagnostics.corpus_ab_fixtures.is_empty(),
        "Corpus A/B non-blocking fixture diagnostics must be present"
    );
    assert!(
        diagnostics.corpus_ab_fixtures.iter().any(
            |fixture| fixture.fixture_id == "600" && fixture.diagnostics.monthly_gl14.is_some()
        ),
        "annual fixture diagnostics must carry GL14 monthly NMBE/CV(RMSE)"
    );

    let observed = &envelope.observed_max_abs_error;
    let exceeded: Vec<&str> = [
        (
            "hourly_load_mbe_abs",
            observed.hourly_load_mbe_abs,
            metrics::ceilings::HOURLY_LOAD_MBE,
        ),
        (
            "hourly_zone_temp_rmse_k",
            observed.hourly_zone_temp_rmse_k,
            metrics::ceilings::HOURLY_ZONE_TEMP_RMSE_K,
        ),
        (
            "free_float_peak_delta_k",
            observed.free_float_peak_delta_k,
            metrics::ceilings::FREE_FLOAT_PEAK_DELTA_K,
        ),
        (
            "free_float_min_delta_k",
            observed.free_float_min_delta_k,
            metrics::ceilings::FREE_FLOAT_MIN_DELTA_K,
        ),
        (
            "delivered_energy_ratio",
            observed.delivered_energy_ratio,
            metrics::ceilings::DELIVERED_ENERGY_RATIO,
        ),
        (
            "delivered_energy_active_median",
            observed.delivered_energy_active_median,
            metrics::ceilings::DELIVERED_ENERGY_ACTIVE_MEDIAN,
        ),
        (
            "corpus_c_delivered_median",
            observed.corpus_c_delivered_median,
            metrics::ceilings::CORPUS_C_DELIVERED_MEDIAN,
        ),
        (
            "corpus_c_delivered_p95",
            observed.corpus_c_delivered_p95,
            metrics::ceilings::CORPUS_C_DELIVERED_P95,
        ),
        (
            "corpus_c_site_median",
            observed.corpus_c_site_median,
            metrics::ceilings::CORPUS_C_SITE_MEDIAN,
        ),
        (
            "corpus_c_pooled_temp_rmse_c",
            observed.corpus_c_pooled_temp_rmse_c,
            metrics::ceilings::CORPUS_C_POOLED_TEMP_RMSE_C,
        ),
    ]
    .into_iter()
    .filter_map(|(metric, value, ceiling)| (value > ceiling).then_some(metric))
    .collect();
    let verdict = &envelope.pre_registered_ceilings_verdict;
    assert_eq!(
        verdict.passed,
        exceeded.is_empty(),
        "recorded verdict must match the observed errors against the pre-registered ceilings"
    );
    assert_eq!(verdict.failures.is_empty(), verdict.passed);
    for metric in exceeded {
        assert!(
            verdict
                .failures
                .iter()
                .any(|failure| failure.starts_with(metric)),
            "failing verdict must name the exceeded metric {metric}"
        );
    }
}

fn committed_envelope_path() -> PathBuf {
    repo_root().join("tests/fixtures/profile-validation/fast-envelope.json")
}

#[test]
#[ignore = "host frozen-corpus discovery check; requires the external HARES_CALIBRATION_SYSTEM and HARES_CACHE_DIR corpora"]
fn frozen_host_corpora_discover_and_fingerprint() {
    let manifest = corpus::load_manifest().expect("committed corpus manifest loads");
    let roots = CorpusRoots::from_env().expect("corpus roots resolve");
    let discovered =
        corpus::DiscoveredCorpora::discover(&manifest, &roots).expect("frozen corpora discover");
    let fingerprints = discovered.fingerprints();
    assert_eq!(discovered.a.cases.len(), 10);
    assert_eq!(discovered.b.years.len(), 2);
    assert_eq!(discovered.c.homes.len(), 62);
    assert_eq!(fingerprints.nist_measured.len(), 4);
    assert_eq!(fingerprints.corpus_a.len(), 64);
    assert_eq!(fingerprints.corpus_b.len(), 64);
    assert_eq!(fingerprints.corpus_c.len(), 64);
    let envelope_path = committed_envelope_path();
    let envelope = Envelope::load(&envelope_path)
        .unwrap_or_else(|err| panic!("load committed envelope {}: {err}", envelope_path.display()));
    envelope
        .validate_against_corpus(&fingerprints)
        .unwrap_or_else(|err| {
            panic!(
                "host corpus fingerprints do not match committed envelope {}: {err}",
                envelope_path.display()
            )
        });
    eprintln!(
        "[corpus] discovered Corpus A cases={} Corpus B years={} Corpus C homes={} nist_files={} fingerprints a={} b={} c={}",
        discovered.a.cases.len(),
        discovered.b.years.len(),
        discovered.c.homes.len(),
        fingerprints.nist_measured.len(),
        fingerprints.corpus_a,
        fingerprints.corpus_b,
        fingerprints.corpus_c
    );
}

#[test]
#[ignore = "release/manual full annual A/B/C paired gate; run with cargo test --release -p hares-core --test profile_validation -- --ignored --nocapture"]
fn annual_paired_abc_validation_gate() {
    let manifest = corpus::load_manifest().expect("committed corpus manifest loads");
    let roots = CorpusRoots::from_env().expect("corpus roots resolve");
    let discovered =
        corpus::DiscoveredCorpora::discover(&manifest, &roots).expect("frozen corpora discover");
    let fingerprints: CorpusFingerprints = discovered.fingerprints();
    eprintln!(
        "[corpus] ETNA disposition: status={} owner={} reason={}",
        discovered.a.etna_disposition.status,
        discovered.a.etna_disposition.owner_path,
        discovered.a.etna_disposition.reason
    );

    // Corpus A: the ten active BESTEST fixtures, annual paired runs, B8 and A3 diagnostics.
    let mut a_fixtures: Vec<FixtureMetrics> = Vec::new();
    let mut accurate_a3 = BTreeMap::new();
    let mut fast_a3 = BTreeMap::new();
    let mut bestest_diagnostics: Vec<BestestBandDistance> = Vec::new();
    for case in &discovered.a.cases {
        let registry_case = bestest_case(&case.id);
        let fixture_path = registry_case.fixture_path();
        let timestep_s = registry_case.timestep_seconds;
        let accurate = run_bestest_profile(
            &case.id,
            &fixture_path,
            PhysicsProfile::Accurate,
            "2023-01-01T00:00:00-07:00",
            ANNUAL_DURATION_S,
            timestep_s,
            false,
        );
        let fast = run_bestest_profile(
            &case.id,
            &fixture_path,
            PhysicsProfile::Fast,
            "2023-01-01T00:00:00-07:00",
            ANNUAL_DURATION_S,
            timestep_s,
            false,
        );
        let accurate_summary = metrics::summarize_run(&accurate.run).expect("accurate summary");
        let fast_summary = metrics::summarize_run(&fast.run).expect("fast summary");
        bestest_diagnostics.extend(b8_diagnostics(
            registry_case.id,
            &accurate_summary,
            &fast_summary,
        ));
        accurate_a3.insert(registry_case.id, compute_a3_run(&accurate.run));
        fast_a3.insert(registry_case.id, compute_a3_run(&fast.run));
        let kind = if case.free_float {
            FixtureKind::FreeFloat
        } else {
            FixtureKind::Conditioned
        };
        let fixture_metrics = metrics::evaluate_fixture(&case.id, kind, &accurate.run, &fast.run)
            .unwrap_or_else(|err| panic!("Corpus A case {} J-1 evaluation: {err}", case.id));
        eprintln!(
            "[J-1][Corpus A] case={} kind={kind:?} zone_rmse_max_k={:.6} load_mbe={:?} delivered={:?}",
            case.id,
            fixture_metrics
                .zone_temp_rmse
                .iter()
                .map(|zone| zone.rmse_k)
                .fold(0.0_f64, f64::max),
            fixture_metrics
                .load_mbe
                .as_ref()
                .map(|checks| checks.iter().map(|check| check.ratio).collect::<Vec<_>>()),
            fixture_metrics
                .delivered_energy
                .as_ref()
                .map(|checks| checks.iter().map(|check| check.ratio).collect::<Vec<_>>())
        );
        a_fixtures.push(fixture_metrics);
    }
    let _accurate_a3_diagnostics = a3_diagnostics("accurate", &accurate_a3);
    let fast_a3_diagnostics = a3_diagnostics("fast", &fast_a3);

    // Corpus B: NZERTF Year 1 and Year 2 paired runs with the pinned NIST measured inputs.
    let nzertf_start = DateTime::parse_from_rfc3339(NZERTF_START_TIME)
        .expect("NZERTF start time parses")
        .with_timezone(&FixedOffset::east_opt(-5 * 3_600).expect("fixed EST offset"));
    let warmup = Warmup::Converge(WarmupConfig {
        max_days: 40,
        ..WarmupConfig::default()
    });
    let mut b_fixtures: Vec<FixtureMetrics> = Vec::new();
    for year in &discovered.b.years {
        let accurate_label = format!("nzertf/year{}", year.study_year);
        let fast_label = format!("nzertf/year{}/fast", year.study_year);
        let accurate_request = HpxmlRunRequest {
            label: &accurate_label,
            hpxml: &year.hpxml,
            schedule: Some(&year.schedule),
            weather: &year.weather,
            bldg_id: i64::from(year.study_year),
            profile: PhysicsProfile::Accurate,
            start_time: nzertf_start,
            duration_s: ANNUAL_DURATION_S,
            time_res_s: HOURLY_S,
            weather_year: WeatherYear::Typical,
            civil_timezone: Some("America/New_York"),
            patches: None,
            warmup,
        };
        let accurate = run_hpxml_profile(&accurate_request);
        let fast_request = HpxmlRunRequest {
            profile: PhysicsProfile::Fast,
            label: &fast_label,
            ..accurate_request
        };
        let fast = run_hpxml_profile(&fast_request);
        let fixture_metrics = metrics::evaluate_fixture(
            &format!("nzertf_year{}", year.study_year),
            FixtureKind::Conditioned,
            &accurate.run,
            &fast.run,
        )
        .unwrap_or_else(|err| panic!("Corpus B year {} J-1 evaluation: {err}", year.study_year));
        eprintln!(
            "[J-1][Corpus B] year={} zone_rmse_max_k={:.6} site_accurate={:.3} site_fast={:.3} load_mbe={:?} delivered={:?}",
            year.study_year,
            fixture_metrics
                .zone_temp_rmse
                .iter()
                .map(|zone| zone.rmse_k)
                .fold(0.0_f64, f64::max),
            fixture_metrics.diagnostics.site_energy_kwh[0],
            fixture_metrics.diagnostics.site_energy_kwh[1],
            fixture_metrics
                .load_mbe
                .as_ref()
                .map(|checks| checks.iter().map(|check| check.ratio).collect::<Vec<_>>()),
            fixture_metrics
                .delivered_energy
                .as_ref()
                .map(|checks| checks.iter().map(|check| check.ratio).collect::<Vec<_>>())
        );
        b_fixtures.push(fixture_metrics);
    }

    // Corpus C: the exact 42-home ResStock 2025.1 Tier 1B corpus.
    let tier1_homes: Vec<&CorpusCHome> = manifest
        .corpus_c
        .tier1b
        .homes
        .iter()
        .map(|entry| {
            let key = corpus::bldg_key(entry.bldg_id);
            discovered
                .c
                .homes
                .iter()
                .find(|home| home.bldg_id == entry.bldg_id)
                .unwrap_or_else(|| panic!("Corpus C home {key} is discovered"))
        })
        .collect();
    assert_eq!(
        tier1_homes.len(),
        corpus::CORPUS_C_HOME_COUNT,
        "Corpus C must evaluate exactly 42 Tier 1B homes"
    );
    let mut corpus_c_pairs = Vec::with_capacity(corpus::CORPUS_C_HOME_COUNT);
    for home in tier1_homes {
        let start_time = resstock_start_time(&home.hpxml, &home.weather);
        let patches = HpxmlDataPatches {
            number_of_bedrooms: home.bedrooms,
        };
        let accurate_label = format!("resstock/{}/accurate", corpus::bldg_key(home.bldg_id));
        let fast_label = format!("resstock/{}/fast", corpus::bldg_key(home.bldg_id));
        let accurate_request = HpxmlRunRequest {
            label: &accurate_label,
            hpxml: &home.hpxml,
            schedule: Some(&home.schedule),
            weather: &home.weather,
            bldg_id: home.bldg_id,
            profile: PhysicsProfile::Accurate,
            start_time,
            duration_s: ANNUAL_DURATION_S,
            time_res_s: HOURLY_S,
            weather_year: WeatherYear::Actual,
            civil_timezone: None,
            patches: Some(patches.clone()),
            warmup,
        };
        let accurate = run_hpxml_profile(&accurate_request);
        let fast_request = HpxmlRunRequest {
            profile: PhysicsProfile::Fast,
            label: &fast_label,
            ..accurate_request
        };
        let fast = run_hpxml_profile(&fast_request);
        corpus_c_pairs.push(CorpusCHomePair {
            home_id: home.bldg_id,
            accurate: accurate.run,
            fast: fast.run,
        });
    }
    let corpus_c = metrics::evaluate_corpus_c(&corpus_c_pairs).expect("Corpus C J-1 evaluation");
    for home in &corpus_c.diagnostics {
        eprintln!(
            "[J-1][Corpus C] bldg={} pooled_rmse_c={:.6} site=[{:.3}, {:.3}] delivered=[{:.3}, {:.3}] hourly_load_mbe={:?} hourly_load_rmse_kwh={:?} near_zero_end_use_ratios={:?}",
            home.home_id,
            home.pooled_rmse_c,
            home.site_energy_kwh[0],
            home.site_energy_kwh[1],
            home.delivered_energy_kwh[0],
            home.delivered_energy_kwh[1],
            home.hourly_load_mbe,
            home.hourly_load_rmse_kwh,
            home.near_zero_end_use_ratios
        );
    }
    eprintln!(
        "[J-1][Corpus C] homes={} delivered_median={:.6} delivered_p95={:.6} site_median={:.6} pooled_rmse_c={:.6} per_home_rmse_p95_c={:.6}",
        corpus_c.home_count,
        corpus_c.delivered_median,
        corpus_c.delivered_p95,
        corpus_c.site_median,
        corpus_c.pooled_temp_rmse_c,
        corpus_c.per_home_rmse_p95_c
    );

    let mut ab_fixtures = a_fixtures;
    ab_fixtures.extend(b_fixtures);
    let ab = metrics::evaluate_ab_corpus(&ab_fixtures).expect("Corpus A/B evaluation");
    eprintln!(
        "[J-1][Corpus A/B] fixtures={} conditioned={} free_float={} active_channels={} active_median={:.6}",
        ab.fixture_count,
        ab.conditioned_count,
        ab.free_float_count,
        ab.active_channel_count,
        ab.active_median_delivered_ratio
    );
    for fixture in &ab_fixtures {
        let diagnostics = &fixture.diagnostics;
        eprintln!(
            "[J-1][Corpus A/B diagnostics] fixture={} monthly_gl14={:?} peak_electric_power_kw={:?} comfort_hours={:?} unmet_load_hours={:?} component_loads_kwh={:?} delivered_kwh={:?} site_energy_kwh={:?}",
            fixture.id,
            diagnostics.monthly_gl14,
            diagnostics.peak_electric_power_kw,
            diagnostics.comfort_hours,
            diagnostics.unmet_load_hours,
            diagnostics.component_loads_kwh,
            diagnostics.delivered_kwh,
            diagnostics.site_energy_kwh,
        );
    }
    for failure in &ab.failures {
        eprintln!("[J-1][FAIL] {failure}");
    }
    for failure in &corpus_c.failures {
        eprintln!("[J-1][FAIL] {failure}");
    }

    let mut failures = ab.failures.clone();
    failures.extend(corpus_c.failures.iter().cloned());
    let observed =
        merge_observed_errors(&ab.observed_max_abs_error, &corpus_c.observed_max_abs_error);
    let baseline = optional_adapter_baseline();
    let corpus_c_diagnostics = CorpusCDistributionSummary {
        home_count: corpus_c.home_count,
        delivered_median: corpus_c.delivered_median,
        delivered_p95: corpus_c.delivered_p95,
        site_median: corpus_c.site_median,
        pooled_temp_rmse_c: corpus_c.pooled_temp_rmse_c,
        per_home_rmse_p95_c: corpus_c.per_home_rmse_p95_c,
        per_home: corpus_c
            .diagnostics
            .iter()
            .zip(&corpus_c.delivered_ratios)
            .zip(&corpus_c.site_ratios)
            .map(
                |((home, delivered_ratio), site_ratio)| CorpusCHomeDiagnosticSummary {
                    bldg_id: home.home_id,
                    pooled_rmse_c: home.pooled_rmse_c,
                    delivered_ratio: *delivered_ratio,
                    site_ratio: *site_ratio,
                    site_energy_accurate_kwh: home.site_energy_kwh[0],
                    site_energy_fast_kwh: home.site_energy_kwh[1],
                    delivered_energy_accurate_kwh: home.delivered_energy_kwh[0],
                    delivered_energy_fast_kwh: home.delivered_energy_kwh[1],
                    hourly_load_mbe: home.hourly_load_mbe,
                    hourly_load_rmse_kwh: home.hourly_load_rmse_kwh,
                },
            )
            .collect(),
    };
    let diagnostics = EnvelopeDiagnostics {
        corpus_a_bestest: bestest_diagnostics,
        corpus_a_a3: fast_a3_diagnostics,
        corpus_ab_fixtures: ab_fixtures
            .iter()
            .map(|fixture| FixtureDiagnosticSummary {
                fixture_id: fixture.id.clone(),
                diagnostics: fixture.diagnostics.clone(),
            })
            .collect(),
        corpus_c: corpus_c_diagnostics,
    };
    let candidate = Envelope::from_measured(
        fingerprints,
        discovered.a.etna_disposition.clone(),
        observed,
        failures.clone(),
        baseline,
        Some(diagnostics),
    )
    .expect("measured envelope builds and validates");
    let out_path = std::env::var_os("HARES_PROFILE_ENVELOPE_OUT").map(PathBuf::from);
    let pinned_path = std::env::var_os("HARES_PROFILE_ENVELOPE_PINNED")
        .map(PathBuf::from)
        .unwrap_or_else(committed_envelope_path);
    candidate
        .save_and_verify(out_path.as_deref(), Some(pinned_path.as_path()))
        .unwrap_or_else(|err| panic!("save or verify the measured envelope: {err}"));
    if let Some(out_path) = out_path {
        eprintln!("[envelope] wrote {}", out_path.display());
    }
    eprintln!(
        "[envelope] candidate within pinned {}",
        pinned_path.display()
    );

    assert!(
        failures.is_empty(),
        "pre-registered J-1 ceiling failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
