//! The scheduled ventilation flow's sampling contract: the schedule samples
//! at the step's time.
//!
//! The `[ventilation] flow_schedule_m3_s` table is hour-resolved data. The
//! schedule build expands it to per-step values by the step's START time
//! (the same rule the event-load columns and the environment's schedule-row
//! addressing follow: the row the step reads is the row of the hour its
//! start falls in), so the fan's signal is the hour's value held across the
//! hour's steps at any timestep: a zero-order hold whose boundaries are the
//! step's own start-time hours.
//!
//! The distinguishing case is a step that STRADDLES an hour boundary: a
//! 900 s step starting 17:45 ends at 18:00. Sampling at the step's time (the
//! start) reads the 17:00 hour's value (the fan OFF); sampling at the step's
//! end would read the 18:00 hour's value (the fan ON). The 900 s run pins
//! the start convention on exactly such a step, and the 3600 s and 900 s
//! runs agree hour-bucket for hour-bucket, the invariance's form for the
//! scheduled flow.
//!
//! Vehicle: Case 650's fixture over one simulated day starting 07:00. The
//! day's first eleven hours are the fan's OFF window (0700-1800 per ASHRAE
//! 140-2017 5.2.2.1.5.2.b), the evening and night its ON window
//! (1800-0700). Starting at 07:00 puts the free-float initialization (the
//! outdoor temperature, both setpoint sides disabled at that hour) a full
//! OFF window away from the first ON step, so every ON step's zone-to-
//! outdoor temperature difference is non-zero and the forced-ventilation
//! gain cannot read zero on the fan's account.
//!
//! Fixture-sized by construction: one simulated day per timestep, no annual
//! runs, one dwelling per run.

use std::fs;
use std::path::PathBuf;

use hares_core::Dwelling;

/// The 650 template at a rewritten timestep and a one-day horizon: the EPW
/// path is absolute (the rewritten copy lives in a temp directory one level
/// deeper, the same fix `timestep_sweep` applies), the start moves to 07:00
/// and the warm-up is disabled (the sampling contract is the step's own
/// read, not the converged annual state).
fn day_toml(time_res_s: u64) -> tempfile::NamedTempFile {
    day_toml_with_schedule(time_res_s, None)
}

/// `day_toml`, optionally with the fixture's fan schedule replaced by
/// `schedule` (24 hour-of-day rates), the rewrite the multi-rate witness
/// needs.
fn day_toml_with_schedule(time_res_s: u64, schedule: Option<&[f64]>) -> tempfile::NamedTempFile {
    day_toml_for_case("650", time_res_s, schedule)
}

/// A fixture's one simulated day at a rewritten timestep, start hour and
/// horizon. `schedule` optionally replaces the fixture's fan schedule.
fn day_toml_for_case(
    case_id: &str,
    time_res_s: u64,
    schedule: Option<&[f64]>,
) -> tempfile::NamedTempFile {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = format!("tests/fixtures/bestest/{case_id}.toml");
    let original =
        fs::read_to_string(root.join(&fixture)).unwrap_or_else(|err| panic!("{fixture}: {err}"));
    let original = match schedule {
        Some(rates) => {
            assert_eq!(rates.len(), 24, "the schedule table is hour-resolved");
            let line = format!(
                "flow_schedule_m3_s = [{}]",
                rates
                    .iter()
                    .map(|rate| format!("{rate:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let mut replaced = false;
            let rewritten: Vec<String> = original
                .lines()
                .map(|existing| {
                    if !replaced && existing.trim_start().starts_with("flow_schedule_m3_s =") {
                        replaced = true;
                        line.clone()
                    } else {
                        existing.to_string()
                    }
                })
                .collect();
            assert!(
                replaced,
                "{case_id}.toml must carry the fan schedule line to rewrite"
            );
            rewritten.join("\n")
        }
        None => original,
    };
    let epw_abs = root
        .join("data/examples/USA_CO_Denver.epw")
        .canonicalize()
        .expect("the Denver EPW exists");
    let rewritten = original
        .replace(
            "../../../data/examples/USA_CO_Denver.epw",
            &epw_abs.display().to_string(),
        )
        .replacen(
            "start_time = \"2023-01-01T00:00:00-07:00\"",
            "start_time = \"2023-01-02T07:00:00-07:00\"",
            1,
        )
        .replacen("time_res = 3600", &format!("time_res = {time_res_s}"), 1)
        .replacen(
            "duration = 31536000",
            &format!("duration = {}", 86_400 / time_res_s * time_res_s),
            1,
        );
    assert_ne!(
        rewritten, original,
        "the template's start_time line must be present to be rewritten"
    );
    let tmp = tempfile::Builder::new()
        .suffix(".toml")
        .tempfile()
        .expect("tempfile must be createable");
    std::fs::write(tmp.path(), &rewritten).expect("write to tempfile must succeed");
    tmp
}

/// The forced-ventilation gain per step, in W, over one simulated day. The
/// gain is `rho × flow × cp × (T_out - T_zone)`: exactly zero when the fan's
/// flow is zero, non-zero on an ON step whose temperature difference is
/// non-zero (the start-time choice above guarantees it).
fn ventilation_gains_w(time_res_s: u64) -> Vec<f64> {
    let toml = day_toml(time_res_s);
    let mut dwelling = Dwelling::from_toml_config_with_reports(toml.path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("the {time_res_s} s day builds: {err}"));
    let steps = (86_400 / time_res_s) as usize;
    let mut gains = Vec::with_capacity(steps);
    for _ in 0..steps {
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("the {time_res_s} s day steps: {err}"));
        gains.push(dwelling.thermal_solver().component_gains().ventilation_w);
    }
    assert_eq!(gains.len(), steps);
    gains
}

/// The fan's hour buckets: ON (true) at the step-start hours 18-23 and 0-6,
/// OFF otherwise (ASHRAE 140-2017 5.2.2.1.5.2.b; the standard's "Hour 19
/// through Hour 7" is the hour-ending convention, the intervals
/// [18:00, 19:00) through [06:00, 07:00)).
fn fan_on_at_start_hour(hour: usize) -> bool {
    !(7..=17).contains(&hour)
}

/// The forced-ventilation gains follow the fan's configuration schedule
/// hour-bucket for hour-bucket: an OFF step's gain is exactly zero (the
/// flow is exactly zero), an ON step's is not. A phase slip (sampling at
/// the step's end, or an off-by-one at an hour boundary) moves a step
/// across its bucket and fails the pattern.
fn assert_fan_pattern(gains: &[f64], time_res_s: u64) {
    let steps_per_hour = 3600 / time_res_s;
    let start_hour = 7usize;
    for (step, gain) in gains.iter().enumerate() {
        let hour_of_day = (start_hour + step / steps_per_hour as usize) % 24;
        let on = fan_on_at_start_hour(hour_of_day);
        let label = format!(
            "{time_res_s} s step {step} (start hour {hour_of_day}, fan {})",
            if on { "ON" } else { "OFF" }
        );
        if on {
            assert_ne!(
                *gain, 0.0,
                "{label}: the fan is ON but the forced-ventilation gain is zero"
            );
        } else {
            assert_eq!(
                *gain, 0.0,
                "{label}: the fan is OFF but the forced-ventilation gain is {gain} W"
            );
        }
    }
}

/// The hourly timestep: one step per hour bucket, the fan OFF through the
/// day's first eleven steps (07:00-18:00) and ON through the evening and
/// night (18:00-07:00).
#[test]
fn the_scheduled_fan_follows_its_hours_at_the_hourly_timestep() {
    let gains = ventilation_gains_w(3600);
    assert_eq!(gains.len(), 24);
    assert_fan_pattern(&gains, 3600);
}

/// The 900 s timestep: the same hour buckets, four steps each, and the
/// boundary steps decide the contract: the step starting 17:45 ends at
/// 18:00 and must read OFF (the schedule samples at the step's time), the
/// step starting 18:00 must read ON.
#[test]
fn the_scheduled_fan_follows_its_hours_at_the_900s_timestep() {
    let gains = ventilation_gains_w(900);
    assert_eq!(gains.len(), 96);
    assert_fan_pattern(&gains, 900);
    // The boundary step: 17:45 -> 18:00 is the last OFF step of the day's
    // first OFF window; 18:00 -> 18:15 the first ON step.
    let last_off = 10 * 4 + 3; // hour 17's fourth step
    assert!(!fan_on_at_start_hour(17));
    assert_eq!(gains[last_off], 0.0, "the 17:45 step reads the 17:00 hour");
    assert_ne!(
        gains[last_off + 1],
        0.0,
        "the 18:00 step reads the 18:00 hour"
    );
}

/// A multi-rate fan schedule assembles one discretized model variant per
/// distinct non-zero rate, once per dwelling, and every step's read names one
/// of them: the day crosses both rates (0.2 m3/s in the morning, 0.5 m3/s in
/// the evening), and an unmatched read would be the step's typed error. The
/// higher rate's variant carries the larger folded conductance, so the two
/// assembled models are distinct.
#[test]
fn a_multi_rate_fan_schedule_assembles_one_variant_per_distinct_rate() {
    let schedule: Vec<f64> = (0..24)
        .map(|hour| {
            if (7..=17).contains(&hour) {
                0.0
            } else if hour < 7 {
                0.2
            } else {
                0.5
            }
        })
        .collect();
    let toml = day_toml_with_schedule(3600, Some(&schedule));
    let mut dwelling = Dwelling::from_toml_config_with_reports(toml.path(), Some(Vec::new()))
        .unwrap_or_else(|err| panic!("the multi-rate day builds: {err}"));

    {
        let models = &dwelling.thermal_solver().config().ventilation.flow_models;
        assert_eq!(
            models.len(),
            2,
            "the schedule's two distinct non-zero rates must assemble two \
             variants, got {}",
            models.len()
        );
        let keys: Vec<u64> = models.iter().map(|m| m.flow_m3_s.to_bits()).collect();
        assert_eq!(
            keys,
            vec![0.2_f64.to_bits(), 0.5_f64.to_bits()],
            "the variants must be keyed by the sorted distinct rates"
        );
        assert!(
            models[0].forced_conductance_w_k > 0.0
                && models[1].forced_conductance_w_k > models[0].forced_conductance_w_k,
            "each variant must carry its rate's folded conductance: {} at 0.2 \
             m3/s, {} at 0.5 m3/s",
            models[0].forced_conductance_w_k,
            models[1].forced_conductance_w_k
        );
    }

    // The 24-hour run: every hour's read (both rates and the OFF window)
    // must match a variant, or the step returns the typed error.
    for step in 0..24 {
        dwelling.step().unwrap_or_else(|err| {
            panic!("day step {step}'s scheduled flow must name a variant: {err}")
        });
    }
}

/// ASHRAE 140 Section 7.2.2.1.5: Cases 650 and 950 (the fixtures declare
/// `combination = "additive"`) run their 0.4731 m3/s night-purge fan in
/// addition to the 0.5 ACH infiltration (0.0180 m3/s on the 129.6 m3 zone):
/// the combined airflow on a fan step is 0.4911 m3/s, not the quadrature
/// 0.47344 m3/s. The component conductances sum to the combined airflow
/// conductance, and the step's zone-air balance closes without double
/// counting the discretized fan-flow variant.
#[test]
fn case_650_and_950_additive_night_ventilation_combines_with_infiltration() {
    for case_id in ["650", "950"] {
        let toml = day_toml_for_case(case_id, 3600, None);
        let mut dwelling = Dwelling::from_toml_config_with_reports(toml.path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("case {case_id} day builds: {err}"));
        {
            let ventilation = &dwelling.thermal_solver().config().ventilation;
            assert_eq!(
                ventilation.scheduled_combination,
                hares_envelope::ScheduledVentilationCombination::Additive,
                "case {case_id} must reach the solver with the additive combination"
            );
            assert!(
                ventilation.flow_schedule_col.is_some(),
                "case {case_id} must carry the fan schedule column"
            );
            assert_eq!(
                ventilation.flow_models.len(),
                1,
                "case {case_id} must assemble one variant for 0.4731 m3/s"
            );
        }

        let mut saw_fan_on = false;
        for step in 0..24 {
            dwelling
                .step()
                .unwrap_or_else(|err| panic!("case {case_id} step {step}: {err}"));
            let gains = dwelling.thermal_solver().component_gains();
            assert!(
                gains.zone_air_balance_residual_w.abs() < 1e-9,
                "case {case_id} step {step}: zone-air balance residual {} W",
                gains.zone_air_balance_residual_w
            );
            if gains.forced_vent_m3_s > 0.0 {
                saw_fan_on = true;
                let infiltration = gains.raw_infiltration_m3_s;
                assert!(
                    (infiltration - 0.018).abs() < 1e-12,
                    "case {case_id} step {step}: 0.5 ACH flow is 0.018 m3/s, got {infiltration}"
                );
                assert_eq!(gains.forced_vent_m3_s, 0.4731);
                let combined = gains.total_airflow_m3_s;
                let additive = infiltration + gains.forced_vent_m3_s;
                assert!(
                    (combined - additive).abs() < 1e-12,
                    "case {case_id} step {step}: additive flow {additive} m3/s, got {combined} m3/s"
                );
                assert!(
                    (combined - 0.4911).abs() < 1e-9,
                    "case {case_id} step {step}: combined flow 0.4911 m3/s, got {combined} m3/s"
                );
                let quadrature = (infiltration * infiltration
                    + gains.forced_vent_m3_s * gains.forced_vent_m3_s)
                    .sqrt();
                assert!(
                    (combined - quadrature).abs() > 0.01,
                    "case {case_id} step {step}: must differ from quadrature {quadrature} m3/s"
                );
                let component_gains =
                    gains.infiltration_w + gains.ventilation_w + gains.natural_ventilation_w;
                assert!(
                    (component_gains - gains.combined_airflow_sensible_w).abs() < 1e-6,
                    "case {case_id} step {step}: component sum {component_gains} W vs combined {} W",
                    gains.combined_airflow_sensible_w
                );
            }
        }
        assert!(
            saw_fan_on,
            "case {case_id}: the day must cross a fan-on step"
        );
    }
}
