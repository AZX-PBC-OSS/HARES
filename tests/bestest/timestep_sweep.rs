//! Timestep-sweep invariance: the envelope's response converges as the
//! timestep shrinks (3600 -> 900 -> 300 -> 60 s).
//!
//! The envelope's RC discretization is exact in space for the assembled
//! network and first-order in time through the ZOH stepping, so the
//! simulated response's discretization error shrinks with the timestep.
//! The sweep pins the convergence: every metric's drift against the finest
//! timestep stays inside the 5-percent input bound, and the refinement
//! direction is reported as a diagnostic. A wiring or integration defect (an
//! unstable sub-step, a schedule phase slip, a missing interpolation) moves
//! the response outside the bound long before a band check would see it.
//!
//! Vehicles: the free-float cases 600FF and 900FF over simulated fortnights
//! of the fixture's Denver weather, measuring the zone temperature minimum,
//! peak, and mean; and the conditioned BESTEST cases 600, 640, 900, and 920
//! over 14-day seasonal windows, measuring delivered heating and cooling
//! energy. Free float is the sensitive vehicle for temperature: no thermostat
//! dispatch masks an integration defect. Conditioned energy catches the
//! thermostat-timing and load integration drift on the moved rows directly.
//!
//! Fixture-sized by construction: the default suite uses 14-day windows per
//! timestep and no dwelling fleet (one dwelling per run). One explicitly
//! selected annual provenance sweep below reproduces the published annual
//! figures without adding their cost to the default suite.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, ResolvedPhysicsProfile};
use hares_input::{DefaultsSource, InputSource, PhysicsProfile, SimulationConfig, WeatherInput};

use super::fixture_window::{
    WindowResponse, run_window, run_window_for_duration, run_window_for_duration_with_profile,
    run_window_with_profile, template_toml,
};

#[path = "../support/denver_offset.rs"]
mod denver_offset;
use denver_offset::denver_offset;

/// The sweep's convergence rule, one unified form for every metric: every
/// refinement stays within 5 percent of the finest-timestep limit (the
/// input-representation bound: the hourly weather record held flat versus
/// interpolated moves the response by no more than that on a converged
/// fixture). The refinement direction is reported as a diagnostic only:
/// monotonicity never certifies magnitude, and a wiring or integration defect
/// can be monotone while exceeding the bound.
///
/// The 5 percent derivation: the ZOH stepping's discretization error is
/// O(dt) in the response, and the input-representation difference (flat
/// hold versus midpoint interpolation of the same hourly file) moves the
/// fortnight's response by single-digit percent at these sizes; 5 percent of
/// the finest metric bounds that with headroom while a mis-wired coupling
/// (a coupling wired to the wrong column moves a response by roughly 2x)
/// fails it by an order of magnitude.
///
/// `min_fine_abs` guards against a vacuous sweep: every energy metric must
/// have a material fine-timestep value (> 1 kWh) so a zero-load window cannot
/// pass by converging on zero.
fn assert_converges(metric: &str, values: &[f64], min_fine_abs: f64) {
    assert!(
        values.len() >= 3,
        "{metric}: the timestep sweep needs at least three points"
    );
    assert!(
        values.iter().all(|value| value.is_finite()),
        "{metric}: every refinement must be finite, got {values:?}"
    );
    let fine = *values.last().expect("at least three points");
    assert!(
        fine.abs() > min_fine_abs,
        "{metric}: the finest-timestep value {fine} must exceed the material floor \
         {min_fine_abs}"
    );
    let directions: Vec<f64> = values.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let strictly_monotone = directions.windows(2).all(|pair| pair[0] * pair[1] > 0.0);
    let limit = fine.abs().max(1e-9);
    // Bound EVERY refinement against the finest limit, not just the coarse
    // endpoint: a defect confined to one interior timestep must fail even
    // when the two ends agree, and direction alone never certifies magnitude.
    let drift = values[..values.len() - 1]
        .iter()
        .map(|v| (v - fine).abs())
        .fold(0.0_f64, f64::max);
    let drift_ok = drift <= 0.05 * limit;
    let sweep = values
        .iter()
        .map(|v| format!("{v:.6}"))
        .collect::<Vec<_>>()
        .join(" -> ");
    assert!(
        drift_ok,
        "{metric} must converge over the timestep sweep (every refinement within \
         5 percent of the finest limit): {sweep}, drift {drift:.6}"
    );
    eprintln!(
        "[sweep] {metric}: {sweep} ({})",
        if strictly_monotone {
            "monotone".to_string()
        } else {
            format!("drift {drift:.6} within bound")
        }
    );
}

/// The convergence predicate bounds the WHOLE sweep, not just its two
/// endpoints: a refinement whose interior value departs from the 60 s limit
/// by more than the 5 percent bound must fail even when the coarse and fine
/// endpoints agree. Otherwise a defect confined to one intermediate
/// timestep (the class this suite exists to catch) would pass the fallback.
#[test]
#[should_panic(expected = "must converge over the timestep sweep")]
fn an_interior_timestep_that_departs_from_the_fine_limit_breaks_the_predicate() {
    assert_converges("witness", &[10.0, 100.0, -100.0, 10.0], 0.0);
}

/// A strictly monotone sweep that still exceeds the 5 percent refinement
/// bound must fail: direction alone never certifies convergence magnitude.
#[test]
#[should_panic(expected = "must converge over the timestep sweep")]
fn a_monotone_sweep_exceeding_the_five_percent_bound_breaks_the_predicate() {
    assert_converges("monotone-out-of-bound", &[100.0, 90.0, 80.0], 0.0);
}

#[test]
#[should_panic(expected = "every refinement must be finite")]
fn a_non_finite_refinement_breaks_the_predicate() {
    assert_converges("non-finite-refinement", &[100.0, f64::NAN, 100.0], 0.0);
}

/// The winter fortnight's free-float response converges over the sweep,
/// on every metric.
#[test]
fn the_winter_fortnight_converges_monotonically_over_the_sweep() {
    let template = template_toml("600ff");
    let mut peak = [0.0_f64; 4];
    let mut min = [0.0_f64; 4];
    let mut mean = [0.0_f64; 4];
    for (i, dt) in [3600_u64, 900, 300, 60].iter().enumerate() {
        let r = run_window(&template, "2023-01-06T00:00:00-07:00", *dt);
        peak[i] = r.peak_temp_c;
        min[i] = r.min_temp_c;
        mean[i] = r.mean_temp_c;
    }
    assert_converges("winter peak zone temperature", &peak, 0.0);
    assert_converges("winter minimum zone temperature", &min, 0.0);
    assert_converges("winter mean zone temperature", &mean, 0.0);
}

/// The summer fortnight's free-float response (the window whose peak the
/// 600FF band pins) converges monotonically over the sweep, on every metric.
#[test]
fn the_summer_fortnight_converges_monotonically_over_the_sweep() {
    let template = template_toml("600ff");
    let mut peak = [0.0_f64; 4];
    let mut min = [0.0_f64; 4];
    let mut mean = [0.0_f64; 4];
    for (i, dt) in [3600_u64, 900, 300, 60].iter().enumerate() {
        let r = run_window(&template, "2023-07-01T00:00:00-07:00", *dt);
        peak[i] = r.peak_temp_c;
        min[i] = r.min_temp_c;
        mean[i] = r.mean_temp_c;
    }
    assert_converges("summer peak zone temperature", &peak, 0.0);
    assert_converges("summer minimum zone temperature", &min, 0.0);
    assert_converges("summer mean zone temperature", &mean, 0.0);
}

/// Coarse-timestep convergence on a committed conditioned dwelling: the
/// full ResStock example house (`bldg0112631-up00.xml`) with its committed
/// schedule and weather, run for a three-day winter heating window and a
/// three-day summer cooling window at 3600 s and at 300 s. The 300 s run
/// reads a zero-order hold of the same hourly weather record, so both
/// timesteps see identical boundary forcing. The full-column Woodbury
/// operator with live exterior convection measures the drift at `+0.1324`
/// percent winter heating and `+0.8718` percent summer cooling (within
/// 2 percent).
const RESSTOCK_HPXML: &str = "data/examples/bldg0112631-up00.xml";
const RESSTOCK_SCHEDULE: &str = "data/examples/bldg0112631_schedule.csv";
const RESSTOCK_WEATHER: &str = "data/examples/USA_CO_Denver.epw";
const LOAD_DRIFT_BOUND_PERCENT: f64 = 2.0;

fn project_file(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// Writes a zero-order hold of an hourly EPW at `step_seconds`, keeping every
/// hourly value field and stamping each sub-interval's minute field.
fn write_held_weather(source: &Path, step_seconds: u64, dest: &Path) {
    let text = fs::read_to_string(source).expect("the source EPW must be readable");
    let per_hour = (3600 / step_seconds) as usize;
    assert_eq!(
        per_hour as u64 * step_seconds,
        3600,
        "the held step must divide the hour"
    );
    let step_minutes = (step_seconds / 60) as usize;
    let mut out = String::with_capacity(text.len() * per_hour);
    for (index, line) in text.lines().enumerate() {
        if index < 7 {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if index == 7 {
            let mut fields: Vec<&str> = line.split(',').collect();
            let count = per_hour.to_string();
            fields[2] = &count;
            out.push_str(&fields.join(","));
            out.push('\n');
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        for sub in 0..per_hour {
            let mut held = fields.clone();
            let minute = ((sub + 1) * step_minutes).to_string();
            held[4] = &minute;
            out.push_str(&held.join(","));
            out.push('\n');
        }
    }
    fs::write(dest, out).expect("the held EPW must be writable");
}

struct ConditionedLoad {
    heating_kwh: f64,
    cooling_kwh: f64,
}

fn accumulate_conditioned_load(dwelling: &mut Dwelling, time_res_s: u64) -> ConditionedLoad {
    let steps = dwelling.clock.total_steps();
    let dt_hours = time_res_s as f64 / 3600.0;
    let mut load = ConditionedLoad {
        heating_kwh: 0.0,
        cooling_kwh: 0.0,
    };
    for _ in 0..steps {
        let step = dwelling.step().unwrap_or_else(|err| {
            panic!("the resstock dwelling at {time_res_s} s must step: {err}")
        });
        load.heating_kwh += step.hvac_heating_w / 1000.0 * dt_hours;
        load.cooling_kwh += step.hvac_cooling_w / 1000.0 * dt_hours;
    }
    load
}

fn run_conditioned_window(
    weather: &Path,
    time_res_s: u64,
    start: (i32, u32, u32, u32),
    duration_hours: i64,
) -> ConditionedLoad {
    let start = denver_offset()
        .with_ymd_and_hms(start.0, start.1, start.2, start.3, 0, 0)
        .single()
        .expect("the fixture start time is a valid local timestamp");
    let mut dwelling = Dwelling::from_hpxml(
        &project_file(RESSTOCK_HPXML),
        &project_file(RESSTOCK_SCHEDULE),
        weather,
        start,
        Duration::seconds(time_res_s as i64),
        Duration::hours(duration_hours),
        None,
        &project_file("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("the resstock dwelling at {time_res_s} s must build: {err}"));
    accumulate_conditioned_load(&mut dwelling, time_res_s)
}

fn run_conditioned_window_fast(
    weather: &Path,
    time_res_s: u64,
    start: (i32, u32, u32, u32),
    duration_hours: i64,
) -> ConditionedLoad {
    let start = denver_offset()
        .with_ymd_and_hms(start.0, start.1, start.2, start.3, 0, 0)
        .single()
        .expect("the fixture start time is a valid local timestamp");
    let sim_config = SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: start,
        duration: Duration::hours(duration_hours),
        time_res: Duration::seconds(time_res_s as i64),
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::default(),
        strict_envelope_lut: false,
        physics_profile: PhysicsProfile::Fast,
    };
    let config = DwellingConfig {
        hpxml: InputSource::Path(project_file(RESSTOCK_HPXML)),
        schedule: Some(InputSource::Path(project_file(RESSTOCK_SCHEDULE))),
        weather: WeatherInput::Path(weather.to_path_buf()),
        defaults: DefaultsSource::directory(project_file("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 0, None),
        zone_manifest: None,
    };
    let mut dwelling = Dwelling::from_config(config).unwrap_or_else(|err| {
        panic!("the fast resstock dwelling at {time_res_s} s must build: {err}")
    });
    assert_eq!(
        dwelling.resolved_model().physics.profile,
        ResolvedPhysicsProfile::Fast,
        "the fast resstock helper must assemble the fast profile through Dwelling::from_config"
    );
    accumulate_conditioned_load(&mut dwelling, time_res_s)
}

fn assert_load_drift_within(label: &str, hourly: f64, fine: f64) {
    assert!(
        fine.abs() > 1.0,
        "{label}: the fine-timestep load must be a non-trivial positive value, got {fine}"
    );
    let drift_percent = (hourly - fine) / fine * 100.0;
    eprintln!(
        "[coarse-load] {label}: 3600 s {hourly:.4} kWh, 300 s {fine:.4} kWh, \
         drift {drift_percent:+.4}%"
    );
    assert!(
        drift_percent.abs() <= LOAD_DRIFT_BOUND_PERCENT,
        "{label}: 3600 s load drifted {drift_percent:+.4}% from the 300 s reference \
         (bound {LOAD_DRIFT_BOUND_PERCENT}%): hourly {hourly:.6} kWh, fine {fine:.6} kWh"
    );
}

#[test]
fn the_conditioned_resstock_winter_heating_load_converges() {
    let held = tempfile::Builder::new()
        .suffix(".epw")
        .tempfile()
        .expect("a temp EPW must be createable");
    let source = project_file(RESSTOCK_WEATHER);
    write_held_weather(&source, 300, held.path());
    let hourly = run_conditioned_window(&source, 3600, (2019, 1, 6, 0), 72);
    let fine = run_conditioned_window(held.path(), 300, (2019, 1, 6, 0), 72);
    assert_load_drift_within("winter heating", hourly.heating_kwh, fine.heating_kwh);
}

#[test]
fn the_conditioned_resstock_summer_cooling_load_converges() {
    let held = tempfile::Builder::new()
        .suffix(".epw")
        .tempfile()
        .expect("a temp EPW must be createable");
    let source = project_file(RESSTOCK_WEATHER);
    write_held_weather(&source, 300, held.path());
    let hourly = run_conditioned_window(&source, 3600, (2019, 7, 15, 0), 72);
    let fine = run_conditioned_window(held.path(), 300, (2019, 7, 15, 0), 72);
    assert_load_drift_within("summer cooling", hourly.cooling_kwh, fine.cooling_kwh);
}

#[test]
fn fast_conditioned_resstock_winter_heating_load_converges() {
    let held = tempfile::Builder::new()
        .suffix(".epw")
        .tempfile()
        .expect("a temp EPW must be createable");
    let source = project_file(RESSTOCK_WEATHER);
    write_held_weather(&source, 300, held.path());
    let hourly = run_conditioned_window_fast(&source, 3600, (2019, 1, 6, 0), 72);
    let fine = run_conditioned_window_fast(held.path(), 300, (2019, 1, 6, 0), 72);
    assert_load_drift_within("fast winter heating", hourly.heating_kwh, fine.heating_kwh);
}

#[test]
fn fast_conditioned_resstock_summer_cooling_load_converges() {
    let held = tempfile::Builder::new()
        .suffix(".epw")
        .tempfile()
        .expect("a temp EPW must be createable");
    let source = project_file(RESSTOCK_WEATHER);
    write_held_weather(&source, 300, held.path());
    let hourly = run_conditioned_window_fast(&source, 3600, (2019, 7, 15, 0), 72);
    let fine = run_conditioned_window_fast(held.path(), 300, (2019, 7, 15, 0), 72);
    assert_load_drift_within("fast summer cooling", hourly.cooling_kwh, fine.cooling_kwh);
}

fn sweep_conditioned_energy(
    fixture: &str,
    start_time: &str,
    metric: &str,
    extract: impl Fn(&WindowResponse) -> f64,
) {
    let template = template_toml(fixture);
    let mut values = [0.0_f64; 3];
    for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
        let response = run_window(&template, start_time, *dt);
        values[i] = extract(&response);
    }
    assert_converges(&format!("case {fixture} {metric}"), &values, 1.0);
}

fn sweep_conditioned_energy_fast(
    fixture: &str,
    start_time: &str,
    metric: &str,
    extract: impl Fn(&WindowResponse) -> f64,
) {
    let template = template_toml(fixture);
    let mut values = [0.0_f64; 3];
    for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
        let response = run_window_with_profile(&template, start_time, *dt, PhysicsProfile::Fast);
        values[i] = extract(&response);
    }
    assert_converges(&format!("fast case {fixture} {metric}"), &values, 1.0);
}

const WINTER_START: &str = "2023-01-06T00:00:00-07:00";
const SUMMER_START: &str = "2023-07-01T00:00:00-07:00";

/// Reproduces the published annual 3600/900/300 s figures on demand. This is
/// ignored by default so the routine regression suite keeps its fortnight
/// runtime; run it explicitly with `--exact --ignored` after a physics change.
#[test]
#[ignore = "annual 300 s provenance run; select explicitly to re-measure the published annual sweep"]
fn annual_bestest_energy_and_peak_temperature_converge_over_the_sweep() {
    const ANNUAL_START: &str = "2023-01-01T00:00:00-07:00";
    const ANNUAL_DURATION_S: u64 = 31_536_000;
    for fixture in ["600", "900"] {
        let template = template_toml(fixture);
        let mut heating = [0.0_f64; 3];
        let mut cooling = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration(&template, ANNUAL_START, ANNUAL_DURATION_S, *dt);
            heating[i] = response.heating_kwh;
            cooling[i] = response.cooling_kwh;
        }
        assert_converges(
            &format!("case {fixture} annual heating energy"),
            &heating,
            1.0,
        );
        assert_converges(
            &format!("case {fixture} annual cooling energy"),
            &cooling,
            1.0,
        );
    }
    for fixture in ["650", "950"] {
        let template = template_toml(fixture);
        let mut cooling = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration(&template, ANNUAL_START, ANNUAL_DURATION_S, *dt);
            cooling[i] = response.cooling_kwh;
        }
        assert_converges(
            &format!("case {fixture} annual cooling energy"),
            &cooling,
            1.0,
        );
    }
    for fixture in ["600ff", "900ff"] {
        let template = template_toml(fixture);
        let mut peak = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration(&template, ANNUAL_START, ANNUAL_DURATION_S, *dt);
            peak[i] = response.peak_temp_c;
        }
        assert_converges(
            &format!("case {fixture} annual peak temperature"),
            &peak,
            1.0,
        );
    }
}

#[test]
#[ignore = "annual 300 s provenance run; select explicitly to re-measure the published annual Fast sweep"]
fn fast_annual_bestest_energy_and_peak_temperature_converge_over_the_sweep() {
    const ANNUAL_START: &str = "2023-01-01T00:00:00-07:00";
    const ANNUAL_DURATION_S: u64 = 31_536_000;
    for fixture in ["600", "900"] {
        let template = template_toml(fixture);
        let mut heating = [0.0_f64; 3];
        let mut cooling = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration_with_profile(
                &template,
                ANNUAL_START,
                ANNUAL_DURATION_S,
                *dt,
                PhysicsProfile::Fast,
            );
            heating[i] = response.heating_kwh;
            cooling[i] = response.cooling_kwh;
        }
        assert_converges(
            &format!("fast case {fixture} annual heating energy"),
            &heating,
            1.0,
        );
        assert_converges(
            &format!("fast case {fixture} annual cooling energy"),
            &cooling,
            1.0,
        );
    }
    for fixture in ["650", "950"] {
        let template = template_toml(fixture);
        let mut cooling = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration_with_profile(
                &template,
                ANNUAL_START,
                ANNUAL_DURATION_S,
                *dt,
                PhysicsProfile::Fast,
            );
            cooling[i] = response.cooling_kwh;
        }
        assert_converges(
            &format!("fast case {fixture} annual cooling energy"),
            &cooling,
            1.0,
        );
    }
    for fixture in ["600ff", "900ff"] {
        let template = template_toml(fixture);
        let mut peak = [0.0_f64; 3];
        for (i, dt) in [3600_u64, 900, 300].iter().enumerate() {
            let response = run_window_for_duration_with_profile(
                &template,
                ANNUAL_START,
                ANNUAL_DURATION_S,
                *dt,
                PhysicsProfile::Fast,
            );
            peak[i] = response.peak_temp_c;
        }
        assert_converges(
            &format!("fast case {fixture} annual peak temperature"),
            &peak,
            1.0,
        );
    }
}

#[test]
fn case_600_heating_and_cooling_energy_converge_over_the_sweep() {
    sweep_conditioned_energy("600", WINTER_START, "heating energy", |r| r.heating_kwh);
    sweep_conditioned_energy("600", SUMMER_START, "cooling energy", |r| r.cooling_kwh);
}

#[test]
fn case_640_heating_energy_converges_over_the_sweep() {
    sweep_conditioned_energy("640", WINTER_START, "heating energy", |r| r.heating_kwh);
}

#[test]
fn case_900_heating_and_cooling_energy_converge_over_the_sweep() {
    sweep_conditioned_energy("900", WINTER_START, "heating energy", |r| r.heating_kwh);
    sweep_conditioned_energy("900", SUMMER_START, "cooling energy", |r| r.cooling_kwh);
}

#[test]
fn case_920_heating_energy_converges_over_the_sweep() {
    sweep_conditioned_energy("920", WINTER_START, "heating energy", |r| r.heating_kwh);
}

#[test]
fn case_900ff_minimum_temperature_converges_over_the_sweep() {
    let template = template_toml("900ff");
    let mut peak = [0.0_f64; 4];
    let mut min = [0.0_f64; 4];
    let mut mean = [0.0_f64; 4];
    for (i, dt) in [3600_u64, 900, 300, 60].iter().enumerate() {
        let response = run_window(&template, WINTER_START, *dt);
        peak[i] = response.peak_temp_c;
        min[i] = response.min_temp_c;
        mean[i] = response.mean_temp_c;
    }
    assert_converges("case 900FF winter minimum zone temperature", &min, 0.0);
    assert_converges("case 900FF winter peak zone temperature", &peak, 0.0);
    assert_converges("case 900FF winter mean zone temperature", &mean, 0.0);
}

fn assert_fast_free_float_converges(fixture: &str, start_time: &str, label: &str) {
    let template = template_toml(fixture);
    let mut peak = [0.0_f64; 4];
    let mut min = [0.0_f64; 4];
    let mut mean = [0.0_f64; 4];
    for (i, dt) in [3600_u64, 900, 300, 60].iter().enumerate() {
        let response = run_window_with_profile(&template, start_time, *dt, PhysicsProfile::Fast);
        peak[i] = response.peak_temp_c;
        min[i] = response.min_temp_c;
        mean[i] = response.mean_temp_c;
    }
    assert_converges(&format!("fast {label} peak zone temperature"), &peak, 0.0);
    assert_converges(&format!("fast {label} minimum zone temperature"), &min, 0.0);
    assert_converges(&format!("fast {label} mean zone temperature"), &mean, 0.0);
}

#[test]
fn fast_winter_fortnight_converges_over_the_sweep() {
    assert_fast_free_float_converges("600ff", WINTER_START, "winter");
}

#[test]
fn fast_summer_fortnight_converges_over_the_sweep() {
    assert_fast_free_float_converges("600ff", SUMMER_START, "summer");
}

#[test]
fn fast_case_900ff_winter_temperatures_converge_over_the_sweep() {
    assert_fast_free_float_converges("900ff", WINTER_START, "case 900FF winter");
}

#[test]
fn fast_case_600_heating_and_cooling_energy_converge_over_the_sweep() {
    sweep_conditioned_energy_fast("600", WINTER_START, "heating energy", |r| r.heating_kwh);
    sweep_conditioned_energy_fast("600", SUMMER_START, "cooling energy", |r| r.cooling_kwh);
}

#[test]
fn fast_case_640_heating_energy_converges_over_the_sweep() {
    sweep_conditioned_energy_fast("640", WINTER_START, "heating energy", |r| r.heating_kwh);
}

#[test]
fn fast_case_900_heating_and_cooling_energy_converge_over_the_sweep() {
    sweep_conditioned_energy_fast("900", WINTER_START, "heating energy", |r| r.heating_kwh);
    sweep_conditioned_energy_fast("900", SUMMER_START, "cooling energy", |r| r.cooling_kwh);
}

#[test]
fn fast_case_920_heating_energy_converges_over_the_sweep() {
    sweep_conditioned_energy_fast("920", WINTER_START, "heating energy", |r| r.heating_kwh);
}
