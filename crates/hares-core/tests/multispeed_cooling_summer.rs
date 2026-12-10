//! The assembled multi-speed mini-split cooler in summer.
//!
//! The committed ResStock `bldg0000006` dwelling (Miami, a variable-speed
//! mini-split cooler) is built through the real `Dwelling::from_config`
//! entry point and stepped through a July window. The test reads the
//! cooler's own published telemetry, not an internal config field, and
//! pins these claims the assembled resolver-to-equipment path must hold:
//!
//! - the cooler delivers real summer cooling, so the run exercises the
//!   cooling physics rather than idling;
//! - the variable-speed part-load factor falls below one on part-load
//!   steps and reaches the committed `plf_min` floor (0.48015), so the
//!   restored per-stage PLF curve is loaded and evaluated rather than
//!   masked to one;
//! - delivered capacity and COP follow the committed MSHP temperature
//!   curves rather than the central-AC fallback pair; and
//! - `RunHealth::curve_index_clamps` stays zero, so every per-stage
//!   curve lookup stays in bounds. A truncated multi-stage curve set
//!   (more than the broadcast pair but fewer than the stage count) is
//!   the regression this pins.

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_input::{
    DefaultsSource, InputSource, SimulationConfig, SiteLocationOverride, WeatherInput,
};
use hares_types::telemetry_keys as tk;
use hares_types::{ControlSignal, EndUse, Telemetry};
use std::path::PathBuf;

/// The committed MSHP cooler defaults' lowest part-load floor for the
/// `13.0 SEER` mini-split row (`python/hares/defaults/hvac_cooling/MSHP
/// Cooler.csv`, `min_plf`).
const MSHP_COOLER_PLF_FLOOR: f64 = 0.48015;

/// The step length of the window, in hours: the 900 s integration step.
const STEP_HOURS: f64 = 0.25;

/// The fixture's 16,874 Btu/h rated cooling capacity in watts.
const RATED_CAPACITY_W: f64 = 16_874.0 * 0.293_071_07;
const STAGE_COPS: [f64; 4] = [3.611863346, 3.344915289, 3.077967231, 2.811019174];
const MSHP_CAPACITY_CURVE: [f64; 6] = [
    1.008993522,
    0.006512749,
    0.0,
    0.003917566,
    -0.000222647,
    0.0,
];
const MSHP_EIR_CURVE: [f64; 6] = [
    0.429214442,
    -0.003604842,
    0.00004578,
    0.026490876,
    -0.000159212,
    -0.000159063,
];
const CENTRAL_CAPACITY_CURVE: [f64; 6] = [1.5509, -0.07505, 0.0031, 0.0024, -0.00005, -0.00043];
const CENTRAL_EIR_CURVE: [f64; 6] = [-0.30428, 0.11805, -0.00342, -0.00626, 0.0007, -0.00047];

struct ExpectedCurveOutcomes {
    mshp_capacity_ratio: f64,
    central_capacity_ratio: f64,
    mshp_cop: f64,
    central_cop: f64,
}

fn evaluate_curve(coeffs: &[f64; 6], entering_wb_c: f64, outdoor_db_c: f64) -> f64 {
    hares_physics::biquadratic::biquadratic(
        coeffs,
        entering_wb_c.clamp(13.88, 23.88),
        outdoor_db_c.clamp(18.33, 51.66),
    )
}

/// Evaluate both the committed MSHP curves and the central-AC fallback at one
/// set of entering conditions. Comparing the two candidates avoids turning an
/// approximate fan-heat model into a brittle exact-value oracle.
fn expected_curve_outcomes(
    dwelling: &Dwelling,
    env: &hares_types::EnvironmentState,
    telemetry: &Telemetry,
) -> ExpectedCurveOutcomes {
    let zone_id = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .and_then(|eq| eq.descriptor().zone)
        .expect("the cooler declares its served zone");
    let zone = env
        .zones
        .iter()
        .find(|zone| zone.id == zone_id)
        .expect("the served zone is in the environment");
    let entering_wb_c = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
        zone.temperature_c,
        zone.humidity_ratio,
        env.weather.pressure_pa(),
    );
    let outdoor_db_c = env.weather.outdoor_temp_c;
    let speed_index = telemetry.get(tk::SPEED_INDEX).unwrap_or(0.0) as usize;
    let speed_frac = telemetry.get(tk::SPEED_FRAC).unwrap_or(0.0);
    let high_index = (speed_index + 1).min(STAGE_COPS.len() - 1);
    let stage_eir = (1.0 / STAGE_COPS[speed_index]) * (1.0 - speed_frac)
        + (1.0 / STAGE_COPS[high_index]) * speed_frac;
    let plf = telemetry.get(tk::PART_LOAD_FACTOR).unwrap_or(1.0);
    let expected_cop =
        |curve| plf / (stage_eir * evaluate_curve(curve, entering_wb_c, outdoor_db_c));
    ExpectedCurveOutcomes {
        mshp_capacity_ratio: evaluate_curve(&MSHP_CAPACITY_CURVE, entering_wb_c, outdoor_db_c)
            .max(0.0),
        central_capacity_ratio: evaluate_curve(
            &CENTRAL_CAPACITY_CURVE,
            entering_wb_c,
            outdoor_db_c,
        )
        .max(0.0),
        mshp_cop: expected_cop(&MSHP_EIR_CURVE),
        central_cop: expected_cop(&CENTRAL_EIR_CURVE),
    }
}

fn relative_error(actual: f64, expected: f64) -> f64 {
    (actual - expected).abs() / expected.abs()
}

fn assert_mshp_eir_curve(
    dwelling: &Dwelling,
    env: &hares_types::EnvironmentState,
    telemetry: &Telemetry,
    step: u64,
) {
    let expected = expected_curve_outcomes(dwelling, env, telemetry);
    let actual_cop = telemetry
        .get(tk::COP)
        .unwrap_or_else(|| panic!("step {step}: a cooling step must publish COP"));
    let mshp_error = relative_error(actual_cop, expected.mshp_cop);
    let central_error = relative_error(actual_cop, expected.central_cop);
    assert!(
        mshp_error < central_error,
        "step {step}: COP must select the committed MSHP EIR curve over the central-AC \
         fallback: MSHP expected {} (error {mshp_error}), central expected {} \
         (error {central_error}), got {actual_cop}",
        expected.mshp_cop,
        expected.central_cop,
    );
}

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The committed Miami mini-split dwelling at a July window, 900 s steps.
///
/// The weather station is the fixture's own (`G1200860`), so the run reads
/// the same climate the HPXML declares; the schedule is the fixture's own.
fn summer_mshp_dwelling() -> Dwelling {
    let bldg_dir = project_root().join("tests/fixtures/resstock/2025.1/bldg0000006");
    let config = DwellingConfig {
        hpxml: InputSource::Path(bldg_dir.join("home.xml")),
        schedule: Some(InputSource::Path(bldg_dir.join("in.schedules.csv"))),
        weather: WeatherInput::Path(
            project_root().join("tests/fixtures/resstock/2025.1/weather/G1200860_2018.csv"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(
            SimulationConfig {
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: FixedOffset::west_opt(5 * 3600)
                    .expect("UTC-5 is a valid offset")
                    .with_ymd_and_hms(2018, 7, 15, 0, 0, 0)
                    .unwrap(),
                duration: Duration::days(5),
                time_res: Duration::seconds(900),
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
            },
            None,
            100,
            None,
        ),
    };
    Dwelling::from_config(config).expect("the committed bldg0000006 dwelling must build")
}

/// The dwelling's cooler telemetry on a cooling step, by its declared end
/// use rather than its name string.
fn cooler_telemetry(dwelling: &Dwelling, step: u64) -> &Telemetry {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .unwrap_or_else(|| panic!("step {step}: the dwelling must carry its cooling equipment"))
        .telemetry()
}

/// The summer run of the committed four-speed mini-split cooler delivers
/// its cooling with the resolver's per-stage curves loaded and the
/// variable-speed part-load factor evaluated, and records no curve-index
/// clamps.
#[test]
fn summer_mini_split_cooling_runs_restored_stage_curves_and_active_part_load() {
    let mut dwelling = summer_mshp_dwelling();
    let total_steps = dwelling.clock.total_steps();

    let mut cooling_steps = 0u64;
    let mut part_load_steps = 0u64;
    let mut total_cooling_wh = 0.0_f64;
    let mut min_plf = f64::INFINITY;
    let mut used_speeds = std::collections::BTreeSet::new();

    for step in 0..total_steps {
        let step_env = dwelling.latest_env().clone();
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("summer step {step} must succeed: {err:?}"));
        if result.hvac_cooling_w <= 1e-6 {
            continue;
        }
        cooling_steps += 1;
        total_cooling_wh += result.hvac_cooling_w * STEP_HOURS;

        let telemetry = cooler_telemetry(&dwelling, step);
        let plf = telemetry.get(tk::PART_LOAD_FACTOR).unwrap_or_else(|| {
            panic!("step {step}: a cooling step must publish its part-load factor")
        });
        let speed = telemetry
            .get(tk::SPEED_INDEX)
            .unwrap_or_else(|| panic!("step {step}: a cooling step must publish its speed index"));
        if cooling_steps == 1 {
            assert_mshp_eir_curve(&dwelling, &step_env, telemetry, step);
        }
        assert!(
            plf.is_finite() && plf <= 1.0 + 1e-12,
            "step {step}: the part-load factor must stay at or below one, got {plf}"
        );
        assert!(
            plf >= MSHP_COOLER_PLF_FLOOR - 1e-12,
            "step {step}: the part-load factor must respect the committed plf_min floor \
             {MSHP_COOLER_PLF_FLOOR}, got {plf}"
        );
        min_plf = min_plf.min(plf);
        if plf < 1.0 - 1e-9 {
            part_load_steps += 1;
        }
        used_speeds.insert(speed as i64);
    }

    assert!(
        cooling_steps >= 100,
        "a July window in Miami must run the cooler on many steps, got {cooling_steps} of {total_steps}"
    );
    assert!(
        total_cooling_wh > 1_000.0,
        "the summer window must deliver real cooling energy, got {total_cooling_wh:.1} Wh"
    );
    assert!(
        part_load_steps > 0,
        "the variable-speed part-load factor must be evaluated below one on part-load \
         steps, so the per-stage PLF curve is active rather than masked to one"
    );
    assert!(
        (min_plf - MSHP_COOLER_PLF_FLOOR).abs() < 1e-9,
        "the part-load factor must reach the committed plf_min floor {MSHP_COOLER_PLF_FLOOR}, \
         got {min_plf}"
    );
    assert!(
        used_speeds.len() >= 2,
        "the multi-speed ladder must run more than one stage, got speeds {used_speeds:?}"
    );
    assert_eq!(
        dwelling.health().curve_index_clamps,
        0,
        "every per-stage curve lookup must stay in bounds: a truncated multi-stage \
         curve set (past the broadcast pair, short of the stage count) clamps"
    );
}

/// A small external capacity limit makes the restored capacity curve directly
/// observable: every summer call reaches the limit, whose value is the top
/// stage's rated capacity times the committed MSHP temperature curve. The
/// central-AC fallback curve would produce a different delivered ceiling.
#[test]
fn summer_capacity_limit_uses_the_restored_mshp_capacity_curve() {
    const CAPACITY_FRACTION: f64 = 0.0001;
    let mut dwelling = summer_mshp_dwelling();
    let cooler_name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().end_use == EndUse::HVAC_COOLING)
        .map(|eq| eq.descriptor().name.clone())
        .expect("the dwelling names its cooler");
    dwelling
        .apply_control_validated(
            &cooler_name,
            ControlSignal::MaxCapacityFraction {
                fraction: CAPACITY_FRACTION,
            },
            None,
        )
        .expect("the cooler accepts the external capacity limit");

    for step in 0..dwelling.clock.total_steps() {
        let step_env = dwelling.latest_env().clone();
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("capacity-limited summer step {step} failed: {err:?}"));
        if result.hvac_cooling_w <= 1e-6 {
            continue;
        }
        let telemetry = cooler_telemetry(&dwelling, step);
        let expected = expected_curve_outcomes(&dwelling, &step_env, telemetry);
        let startup_multiplier = telemetry.get(tk::STARTUP_MULTIPLIER).unwrap_or(1.0);
        let expected_gross_w = |capacity_ratio| {
            RATED_CAPACITY_W * capacity_ratio * CAPACITY_FRACTION * startup_multiplier
        };
        let mshp_expected_w = expected_gross_w(expected.mshp_capacity_ratio);
        let central_expected_w = expected_gross_w(expected.central_capacity_ratio);
        let actual_gross_w = telemetry.get(tk::COIL_SENSIBLE_COOLING_W).unwrap_or(0.0)
            + telemetry.get(tk::COIL_LATENT_COOLING_W).unwrap_or(0.0);
        let mshp_error = relative_error(actual_gross_w, mshp_expected_w);
        let central_error = relative_error(actual_gross_w, central_expected_w);
        assert!(
            mshp_error < central_error,
            "step {step}: the capacity ceiling must select the committed MSHP capacity curve \
             over the central-AC fallback: MSHP expected {mshp_expected_w} W \
             (error {mshp_error}), central expected {central_expected_w} W \
             (error {central_error}), got {actual_gross_w} W"
        );
        assert_eq!(dwelling.health().curve_index_clamps, 0);
        return;
    }
    panic!("the July window must contain a capacity-limited cooling step");
}
