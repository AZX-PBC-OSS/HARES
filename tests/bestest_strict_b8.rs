//! The strict Annex B8 band harness: a separately selected annual BESTEST
//! surface that asserts the ASHRAE 140-2023 Annex B8 bands directly, not
//! the drift locks.
//!
//! Selection contract. The drift-lock harness (`bestest` target) keeps
//! every out-of-band metric pinned at its measured baseline so silent
//! movement is impossible; it is explicitly not a conformance claim. This
//! target is the band's own witness: each test asserts the metric against
//! the standard's band. The residual tests are `#[ignore]`d with the reason
//! recorded on the attribute: an always-failing default target would break
//! every unrelated gate run. The residual rows and passing witnesses share
//! that explicit selection so the whole strict surface runs together:
//! `cargo nextest -p hares-core --test bestest_strict_b8 --run-ignored only`.
//! The selection never replaces or weakens the drift locks or the general
//! regression harness: those targets are untouched and keep running.
//!
//! Re-measured after the Section 7 BESTEST conformance corrections (raised
//! floor exposed to outdoor air with zero underside solar and wind, non-leap
//! 2023 8760-step year, underfloor insulation 0/0, Rough roof/wall/floor
//! texture, Table A1-1 site metadata 1650 m / 39.833 / -104.6509): Case 195
//! annual cooling 600.014894 sits inside [592, 712] and is retained as a
//! passing witness. The passing witnesses are Case 195 heating 4069.565270
//! in [3951, 4217], Case 600 cooling 5963.141700 in [5432, 6162], Case 650
//! cooling 4875.746403 in [4186, 4945], Case 920 heating 3500.492378 in
//! [2956, 3607], Case 950 cooling 704.184762 in [586, 707], Case 600FF
//! peak 67.322688 in [62.4, 68.4], and Case 900FF peak 44.826769 in
//! [43.3, 46.0]. Four residuals remain outside their unchanged bands on the
//! conformant tree: Case 600 heating 4514.683196 against the 4504 ceiling,
//! Case 640 heating energy 2814.554242 against the 2682 ceiling, Case 900
//! heating 1824.971037 against the 1814 ceiling, and Case 900FF minimum
//! 0.427186 against the 0.6 floor. The bands are unchanged; each residual
//! is the attribution study's object.
//!
//! Band provenance is the standard's, unchanged: ANSI/ASHRAE 140-2023
//! Annex B8 Tables B8-1, B8-2 and B8-5 (the rows pinned in
//! `bestest/reference_bands.rs`, sourced from the public
//! Std140_TF_Results.pdf report). No band is widened, narrowed, or
//! re-sourced here.

#[path = "bestest/cases.rs"]
mod cases;

#[path = "bestest/reference_bands.rs"]
mod reference_bands;

#[cfg(feature = "experimental-scriptf")]
#[path = "bestest_strict_b8/residual_arms.rs"]
mod residual_arms;
use cases::{BestestCase, extended_cases, in_depth_cases};
use hares_core::Dwelling;
use reference_bands::{BestestMetric, ReferenceBand, core_reference_bands};

/// One strict selection entry: the case, the metric, and the band that
/// metric must sit inside.
struct StrictCheck {
    case_id: &'static str,
    metric: BestestMetric,
}

/// The named strict selection: the currently out-of-band residuals plus the
/// passing witnesses retained in the explicit selection. Every other metric
/// stays with the drift-lock checks and the bands they already run against.
fn strict_checks() -> Vec<StrictCheck> {
    use BestestMetric::*;
    vec![
        StrictCheck {
            case_id: "600",
            metric: AnnualHeatingLoadKwh,
        },
        StrictCheck {
            case_id: "600",
            metric: AnnualCoolingLoadKwh,
        },
        StrictCheck {
            case_id: "640",
            metric: AnnualHeatingEnergyKwh,
        },
        StrictCheck {
            case_id: "900",
            metric: AnnualHeatingLoadKwh,
        },
        StrictCheck {
            case_id: "920",
            metric: AnnualHeatingLoadKwh,
        },
        StrictCheck {
            case_id: "195",
            metric: AnnualHeatingLoadKwh,
        },
        StrictCheck {
            case_id: "650",
            metric: AnnualCoolingLoadKwh,
        },
        StrictCheck {
            case_id: "950",
            metric: AnnualCoolingLoadKwh,
        },
        StrictCheck {
            case_id: "600FF",
            metric: PeakZoneTempC,
        },
        StrictCheck {
            case_id: "900FF",
            metric: PeakZoneTempC,
        },
        StrictCheck {
            case_id: "900FF",
            metric: MinZoneTempC,
        },
        StrictCheck {
            case_id: "195",
            metric: AnnualCoolingLoadKwh,
        },
    ]
}

/// The annual run behind a strict check: the drift-lock harness's own
/// metric definitions (the step loop's HVAC powers and the zone
/// temperature extremes), recorded at full precision.
struct StrictObservation {
    heating_kwh: f64,
    cooling_kwh: f64,
    peak_temp_c: f64,
    min_temp_c: f64,
}

fn run_strict(case: &BestestCase) -> StrictObservation {
    let mut dwelling =
        Dwelling::from_toml_config_with_reports(&case.fixture_path(), Some(Vec::new()))
            .unwrap_or_else(|err| panic!("failed to load BESTEST case {}: {err}", case.id));
    let total_steps = dwelling.clock.total_steps();
    let dt_hours = case.timestep_seconds as f64 / 3600.0;
    let mut heating_kwh = 0.0;
    let mut cooling_kwh = 0.0;
    let mut peak_temp_c = f64::NEG_INFINITY;
    let mut min_temp_c = f64::INFINITY;
    for _ in 0..total_steps {
        let step = dwelling
            .step()
            .unwrap_or_else(|err| panic!("simulation failed for BESTEST case {}: {err}", case.id));
        for (_, temp_c) in &step.zone_temperatures_c {
            peak_temp_c = peak_temp_c.max(*temp_c);
            min_temp_c = min_temp_c.min(*temp_c);
        }
        heating_kwh += step.hvac_heating_w / 1000.0 * dt_hours;
        cooling_kwh += step.hvac_cooling_w / 1000.0 * dt_hours;
    }
    StrictObservation {
        heating_kwh,
        cooling_kwh,
        peak_temp_c,
        min_temp_c,
    }
}

impl StrictObservation {
    fn metric(&self, metric: BestestMetric) -> f64 {
        match metric {
            BestestMetric::AnnualHeatingLoadKwh => self.heating_kwh,
            BestestMetric::AnnualCoolingLoadKwh => self.cooling_kwh,
            BestestMetric::AnnualHeatingEnergyKwh => self.heating_kwh,
            BestestMetric::PeakZoneTempC => self.peak_temp_c,
            BestestMetric::MinZoneTempC => self.min_temp_c,
        }
    }
}

/// The band for the check's own case and metric: the standard's pinned
/// row, found, not re-declared here.
fn band_for(case_id: &str, metric: BestestMetric) -> ReferenceBand {
    let bands = core_reference_bands(case_id);
    assert!(
        !bands.is_empty(),
        "case {case_id} has no pinned reference bands"
    );
    bands
        .into_iter()
        .find(|band| band.metric == metric)
        .unwrap_or_else(|| panic!("case {case_id} pins no band for metric {metric}"))
}

/// Runs one strict check: the annual run, the band containment, and the
/// full-precision print the record reads. The failure message carries the
/// value, the band, and the signed distance so the out-of-band state is
/// the report's own evidence.
fn assert_strict(check: &StrictCheck) {
    let registry: Vec<BestestCase> = cases::core_cases()
        .into_iter()
        .chain(extended_cases())
        .chain(in_depth_cases())
        .collect();
    let case = registry
        .iter()
        .find(|c| c.id == check.case_id)
        .unwrap_or_else(|| panic!("case {} is in the BESTEST case registry", check.case_id));
    let observation = run_strict(case);
    let band = band_for(check.case_id, check.metric);
    let value = observation.metric(check.metric);
    let distance = if band.contains(value) {
        0.0
    } else if value < band.min {
        value - band.min
    } else {
        value - band.max
    };
    eprintln!(
        "[strict-b8] case={} metric={} value={:?} band=[{:?}, {:?}] band_distance={:+.6}",
        check.case_id, check.metric, value, band.min, band.max, distance
    );
    assert!(
        band.contains(value),
        "strict Annex B8: case {} metric {} value {:?} sits outside its band \
         [{:?}, {:?}] by {:+.6}; the residual is the attribution study's \
         object: no band widens and no drift lock moves for it",
        check.case_id,
        check.metric,
        value,
        band.min,
        band.max,
        distance
    );
}

#[ignore = "the strict Annex B8 band selection: this row sits outside its unchanged \
     band on the conformant BESTEST inputs and is the residual-attribution study's \
     measured object; select with --run-ignored only"]
#[test]
fn strict_b8_case_600_annual_heating_load_is_in_band() {
    assert_strict(&strict_checks()[0]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_600_annual_cooling_load_is_in_band() {
    assert_strict(&strict_checks()[1]);
}

#[ignore = "the strict Annex B8 band selection: this row sits outside its unchanged \
     band on the conformant BESTEST inputs and is the residual-attribution study's \
     measured object; select with --run-ignored only"]
#[test]
fn strict_b8_case_640_annual_heating_energy_is_in_band() {
    assert_strict(&strict_checks()[2]);
}

#[ignore = "the strict Annex B8 band selection: this row sits outside its unchanged \
     band on the conformant BESTEST inputs and is the residual-attribution study's \
     measured object; select with --run-ignored only"]
#[test]
fn strict_b8_case_900_annual_heating_load_is_in_band() {
    assert_strict(&strict_checks()[3]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_920_annual_heating_load_is_in_band() {
    assert_strict(&strict_checks()[4]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_195_annual_heating_load_is_in_band() {
    assert_strict(&strict_checks()[5]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_650_annual_cooling_load_is_in_band() {
    assert_strict(&strict_checks()[6]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_950_annual_cooling_load_is_in_band() {
    assert_strict(&strict_checks()[7]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_600ff_peak_zone_temp_is_in_band() {
    assert_strict(&strict_checks()[8]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_900ff_peak_zone_temp_is_in_band() {
    assert_strict(&strict_checks()[9]);
}

#[ignore = "the strict Annex B8 band selection: this row sits outside its unchanged \
     band on the conformant BESTEST inputs and is the residual-attribution study's \
     measured object; select with --run-ignored only"]
#[test]
fn strict_b8_case_900ff_min_zone_temp_is_in_band() {
    assert_strict(&strict_checks()[10]);
}

#[ignore = "the passing strict Annex B8 witness stays in the explicit selection \
     alongside the remaining residuals; select with --run-ignored only"]
#[test]
fn strict_b8_case_195_annual_cooling_load_is_in_band() {
    assert_strict(&strict_checks()[11]);
}

/// The strict selection is exactly the named residuals and passing witnesses
/// the header names. An extra entry would silently grow the strict surface; a
/// missing entry would hide a residual or a passing witness.
#[test]
fn strict_selection_matches_the_named_residual_and_passing_witness_set() {
    use BestestMetric::*;
    let checks = strict_checks();
    let named: Vec<(&str, BestestMetric)> = checks.iter().map(|c| (c.case_id, c.metric)).collect();
    assert_eq!(
        named,
        vec![
            ("600", AnnualHeatingLoadKwh),
            ("600", AnnualCoolingLoadKwh),
            ("640", AnnualHeatingEnergyKwh),
            ("900", AnnualHeatingLoadKwh),
            ("920", AnnualHeatingLoadKwh),
            ("195", AnnualHeatingLoadKwh),
            ("650", AnnualCoolingLoadKwh),
            ("950", AnnualCoolingLoadKwh),
            ("600FF", PeakZoneTempC),
            ("900FF", PeakZoneTempC),
            ("900FF", MinZoneTempC),
            ("195", AnnualCoolingLoadKwh),
        ]
    );
    let six_hundreds: Vec<&StrictCheck> = checks.iter().filter(|c| c.case_id == "600").collect();
    assert_eq!(
        six_hundreds.len(),
        2,
        "case 600 enters with both annual load rows"
    );
    assert_eq!(six_hundreds[0].metric, AnnualHeatingLoadKwh);
    assert_eq!(six_hundreds[1].metric, AnnualCoolingLoadKwh);
}

/// The bands the strict selection asserts are the shared pinned rows: the
/// strict surface reads the same `core_reference_bands` the drift-lock
/// harness and the annual tests read, so the two surfaces can never
/// disagree about what the band is.
#[test]
fn strict_bands_are_the_shared_pinned_rows() {
    for check in strict_checks() {
        let band = band_for(check.case_id, check.metric);
        assert_eq!(
            band.case_id, check.case_id,
            "the pinned band names its own case"
        );
        assert!(band.max > band.min, "the pinned band is non-degenerate");
    }
}
